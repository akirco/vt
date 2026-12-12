use ffmpeg_next::{codec, codec::packet::Packet, format, media};

use crate::playback::pause::PauseGate;
use crate::playback::source::SourceStats;
use crate::playback::watchdog::ReadWatchdog;
use std::{
    sync::{
        Arc, Condvar, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
        mpsc::{Receiver, RecvTimeoutError, SyncSender},
    },
    time::{Duration, Instant},
};

// A packet tagged with its seek epoch: demux stamps the current epoch on read
// and a decode thread drops packets read before a seek but delivered after its
// reset. Without the tag, a packet demux blocked on send would be decoded as
// new-timeline data after the reset.
pub struct TimedPacket {
    pub epoch: u64,
    pub packet: Packet,
}

// EAGAIN from a decoder is backpressure ("not taking packets / no more frames
// yet"), not an error. ffmpeg-next maps AVERROR(EAGAIN) to Error::Other { errno },
// so the check goes through std's errno mapping instead of hard-coded constants.
pub fn is_backpressure(e: &ffmpeg_next::Error) -> bool {
    matches!(
        e,
        ffmpeg_next::Error::Other { errno }
            if std::io::Error::from_raw_os_error(*errno).kind()
                == std::io::ErrorKind::WouldBlock
    )
}

// Decoder errors (excluding EAGAIN backpressure): count them and log the first.
// The video/audio loops used to swallow these (let _), so a corrupt stream or
// failing device showed up as a frozen picture or silence with clean logs.
pub fn note_decode_error(stats: &SourceStats, _tag: &str, _stage: &str, _e: &ffmpeg_next::Error) {
    stats.decode_errors.fetch_add(1, Ordering::Relaxed);
}

// Input-side scheduling shared by the video and audio decode loops: resending
// pending/pending_eof and handling backpressure. The rule "EAGAIN means the
// decoder took no input, retry it verbatim" was written twice and fixed
// separately (dropping it caused corruption/silence and a truncated tail);
// this is the single copy now. It is decoupled from thread-specific state (seek
// decisions, pause, stop, receive_frame draining, resampling): each tick
// advances the input side one step and the state machines stay in their loops.
//
// ffmpeg-next has no common trait for opened decoders (send_packet/send_eof are
// inherent methods reached through Deref), so a minimal trait unifies the two
// decoder types and the test double.
pub trait DecoderInput {
    fn feed_packet(&mut self, tp: &TimedPacket) -> Result<(), ffmpeg_next::Error>;
    fn feed_eof(&mut self) -> Result<(), ffmpeg_next::Error>;
}

impl DecoderInput for codec::decoder::video::Video {
    fn feed_packet(&mut self, tp: &TimedPacket) -> Result<(), ffmpeg_next::Error> {
        self.send_packet(&tp.packet)
    }
    fn feed_eof(&mut self) -> Result<(), ffmpeg_next::Error> {
        self.send_eof()
    }
}

impl DecoderInput for codec::decoder::audio::Audio {
    fn feed_packet(&mut self, tp: &TimedPacket) -> Result<(), ffmpeg_next::Error> {
        self.send_packet(&tp.packet)
    }
    fn feed_eof(&mut self) -> Result<(), ffmpeg_next::Error> {
        self.send_eof()
    }
}

// Result of one tick
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub struct Tick {
    // EOF reached the decoder: take no more packets; the loop ends after draining output
    pub eof: bool,
    // Stuck on EAGAIN this turn: take no new packet (it would be rejected too,
    // wasting one). If the caller got no frame either, sleep 1ms to avoid a
    // 100% CPU spin.
    pub blocked: bool,
    // The new packet was dropped as stale: the caller should return to the top
    // of the loop and re-check stop / seek / pause (matching the old continues).
    pub stale: bool,
}

#[derive(Default)]
pub struct InputFeed {
    // Packet rejected by EAGAIN: send_packet returned EAGAIN because the input
    // buffer is full and the packet was not taken, so retry it verbatim after
    // receiving a frame to free space.
    pending: Option<TimedPacket>,
    // EOF marker rejected by EAGAIN (the channel closed). Without a retry the
    // frames still inside the decoder (B-frame delay) never come out and the
    // tail is truncated.
    pending_eof: bool,
}

impl InputFeed {
    pub fn new() -> Self {
        Self::default()
    }

    // Called after a successful seek reset: the decoder is flushed, so a pending
    // half-read packet/EOF from before the seek is void. Only a failed seek
    // (no flush, read position unchanged) keeps the retry.
    pub fn discard(&mut self) {
        self.pending = None;
        self.pending_eof = false;
    }
}

// Advance the input side one step:
// 1) resend the packet / EOF rejected by EAGAIN last turn;
// 2) if nothing was rejected and EOF is not sent yet, receive a new packet with
//    a bounded 10ms timeout, leaving room to check for seeks so this thread
//    never wedges while demux waits at the ready barrier;
// 3) the channel closed (demux finished): send EOF to flush the decoder.
//
// stale decides whether a received packet is dropped by epoch (read before a
// seek); note receives the stage and error for a send failure (except EAGAIN)
// so it can be counted and logged.
//
// A free function rather than an InputFeed method on purpose: call sites borrow
// several fields of the thread struct at once (feed / rx / decoder / stats), and
// a method receiver would take all of self and conflict.
pub fn feed_tick<D, S, N>(
    feed: &mut InputFeed,
    rx: &Receiver<TimedPacket>,
    decoder: &mut D,
    stale: S,
    mut note: N,
) -> Tick
where
    D: DecoderInput,
    S: Fn(u64) -> bool,
    N: FnMut(&str, &ffmpeg_next::Error),
{
    let mut tick = Tick::default();
    if feed.pending_eof {
        match decoder.feed_eof() {
            Ok(()) => {
                feed.pending_eof = false;
                tick.eof = true;
            }
            Err(e) if is_backpressure(&e) => tick.blocked = true,
            Err(e) => {
                // The input path failed completely: treat EOF as delivered so the
                // loop drains output and ends instead of retrying forever.
                note("send_eof", &e);
                feed.pending_eof = false;
                tick.eof = true;
            }
        }
    } else if let Some(tp) = feed.pending.take() {
        match decoder.feed_packet(&tp) {
            Ok(()) => {}
            Err(e) if is_backpressure(&e) => {
                feed.pending = Some(tp);
                tick.blocked = true;
            }
            Err(e) => note("send_packet", &e),
        }
    }
    if !tick.blocked && !tick.eof {
        match rx.recv_timeout(Duration::from_millis(10)) {
            Ok(tp) => {
                // A packet read before the seek arrived after the reset: drop it
                // by epoch. On a failed seek the floor is not raised and these
                // packets still match the read position, so keep them.
                if stale(tp.epoch) {
                    tick.stale = true;
                    return tick;
                }
                match decoder.feed_packet(&tp) {
                    Ok(()) => {}
                    Err(e) if is_backpressure(&e) => feed.pending = Some(tp),
                    Err(e) => note("send_packet", &e),
                }
            }
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => match decoder.feed_eof() {
                Ok(()) => tick.eof = true,
                Err(e) if is_backpressure(&e) => feed.pending_eof = true,
                Err(e) => {
                    note("send_eof", &e);
                    tick.eof = true;
                }
            },
        }
    }
    tick
}

// Outcome of one seek: published by demux after moving the read position; decode threads use it to decide whether to reset locally.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SeekOutcome {
    // Seek succeeded: the read position moved, so the decoder must reset locally
    // (flush, drain the channel, move the clock to the target); otherwise frames
    // from the old and new timelines mix.
    Reset,
    // Seek failed: the read position did not move (unseekable inputs such as
    // yt-dlp pipes). The decoder must keep its current state and continue: a
    // flush here clears the reference frames, every later frame loses its
    // references (HEVC spams "Could not find ref with POC") and the picture
    // breaks until the next keyframe.
    Failed,
}

// One seek outcome, published by demux and consumed by decode threads
#[derive(Clone, Copy, Debug)]
pub struct SeekDecision {
    pub epoch: u64,
    pub outcome: SeekOutcome,
    // The position actually seeked to (seconds); None on failure
    pub target: Option<f64>,
}

// Cross-thread seek coordination (one per source).
// Roles:
// - main thread request(): write the target, bump the epoch and notify paused
//   decode threads;
// - demux snapshot_new(): see the epoch change -> **move the read position
//   first** (seek the file) -> publish_decision() the outcome -> wait_ready()
//   for every decode thread;
// - decode threads snapshot_decision(): see the outcome -> reset locally
//   (Reset: flush, drain the channel, clear the ring, reset the clock) or keep
//   state (Failed) -> report_ready().
//
// The order matters: on a failed seek the read position did not move, and a
// flush would drop every reference frame so nothing decodes afterwards. Hence
// "seek first, reset after", and no reset when the seek failed.
//
// The ready barrier is tracked per epoch: a new seek mid-flight replaces the
// counts, so demux naturally picks up the latest target next round instead of
// waiting forever.
pub struct SeekCtl {
    // (target, epoch) are updated under one lock so both reads agree
    state: Mutex<SeekState>,
    // Atomic mirror of state.epoch: the hot path only asks "is there a new
    // seek?" -- demux calls snapshot_new once per packet and the video sync loop
    // calls epoch() every 250us, each of which used to take state's Mutex. With
    // the mirror there is no locking when no seek is pending. The mirror is
    // published under the state lock (see request), so it always matches
    // state.epoch and is authoritative; snapshot_new still takes the lock to
    // confirm, and a newer seek only makes it see a newer epoch and target.
    epoch_hint: AtomicU64,
    // Atomic mirror of state.decided: the fast path for decode threads polling the outcome
    decision_hint: AtomicU64,
    // Ready barrier: current epoch, threads reported, threads needed
    ready: Mutex<ReadyState>,
    ready_cond: Condvar,
    // Seek request count (UI and catch-up seeks), for the end-of-source stats
    requests: AtomicU64,
    // Whether the source supports seeking: a yt-dlp pipe is one-way, matroska's
    // Cues index sits at the end and cannot be read through a pipe, so seeking
    // always fails; such sources disable seek in the UI.
    seekable: AtomicBool,
}

struct ReadyState {
    epoch: u64,
    count: usize,
    needed: usize,
}

struct SeekState {
    target: Option<f64>, // latest requested seek target (seconds)
    epoch: u64, // monotonically increasing seek epoch (authoritative; the mirror copies it)
    // Highest epoch whose outcome was published (0 = none yet); the outcome and
    // target are stored together so a decode thread never sees a newer target
    // paired with an older epoch.
    decided: u64,
    decided_outcome: SeekOutcome,
    decided_target: Option<f64>,
}

// Ready-barrier timeout: a crashed decode thread must not hang demux forever
const READY_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

// How many bad packets in a row before giving up on the source. A demuxer can
// usually resync after AVERROR_INVALIDDATA, but an input that keeps returning
// it turns continue into a 100% CPU spin that also refreshes the watchdog
// every round, so the failure never surfaces.
const MAX_INVALID_STREAK: u32 = 100;

impl SeekCtl {
    /// ready_max: decode threads that must report ready (1 video + 1 audio when audio output exists)
    pub fn new(ready_max: usize) -> Self {
        Self {
            state: Mutex::new(SeekState {
                target: None,
                epoch: 0,
                decided: 0,
                decided_outcome: SeekOutcome::Failed,
                decided_target: None,
            }),
            epoch_hint: AtomicU64::new(0),
            decision_hint: AtomicU64::new(0),
            ready: Mutex::new(ReadyState {
                epoch: 0,
                count: 0,
                needed: ready_max,
            }),
            ready_cond: Condvar::new(),
            requests: AtomicU64::new(0),
            seekable: AtomicBool::new(true),
        }
    }

    /// Request a seek to target_sec from the main thread; only the latest target
    /// is kept. Target, epoch and the atomic mirror are updated in one critical
    /// section, so a reader sees either none of them (no new seek) or a matched
    /// epoch and target, never a half-updated state.
    /// A request identical to the current target is ignored: while an arrow key
    /// repeats (~30/s) the displayed frame does not change, every press computes
    /// the same target, and bumping the epoch would make decode threads
    /// flush/clear/rebuild and demux seek to the same place over and over.
    pub fn request(&self, target_sec: f64) {
        self.requests.fetch_add(1, Ordering::Relaxed);
        // A poisoned lock (a panic while held) does not mean corrupt state:
        // recover from the data inside, as audio.rs does. Panicking on poison
        // would abort the process across an FFI boundary.
        let mut g = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if g.target == Some(target_sec) {
            return;
        }
        g.target = Some(target_sec);
        g.epoch += 1;
        // Publish under the lock: otherwise state briefly leads the mirror, the
        // epoch read under the lock disagrees with epoch(), and the atomic fast
        // path keeps taking the lock every round for nothing.
        self.epoch_hint.store(g.epoch, Ordering::Release);
    }

    /// Current seek epoch (read-only, lock-free). Decode threads use it while
    /// waiting on pause and in the sync loop to detect a new seek; it matches
    /// state.epoch, so no lock is needed.
    pub fn epoch(&self) -> u64 {
        self.epoch_hint.load(Ordering::Acquire)
    }

    /// Total seek requests received (for stats)
    pub fn request_count(&self) -> u64 {
        self.requests.load(Ordering::Relaxed)
    }

    /// Poll: local_epoch is the epoch this thread has handled; returns (epoch,
    /// target) when there is a newer one. The fast path reads the atomic mirror
    /// (no lock when no seek), then takes the lock to confirm; target and epoch
    /// are read under that lock so the pair stays consistent.
    pub fn snapshot_new(&self, local_epoch: u64) -> Option<(u64, Option<f64>)> {
        // Fast path: mirror equals the local epoch, so no new seek; no lock.
        if self.epoch() == local_epoch {
            return None;
        }
        let g = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if g.epoch != local_epoch {
            Some((g.epoch, g.target))
        } else {
            None
        }
    }

    /// A decode thread reports ready after its local reset; a new epoch resets the count first.
    pub fn report_ready(&self, epoch: u64) {
        let mut g = self.ready.lock().unwrap_or_else(|e| e.into_inner());
        // Ignore a report for a stale epoch: it would drag g.epoch back and the
        // epoch demux waits for would never arrive (the barrier hangs forever).
        if epoch < g.epoch {
            return;
        }
        if g.epoch != epoch {
            g.epoch = epoch;
            g.count = 0;
        }
        g.count += 1;
        self.ready_cond.notify_all();
    }

    /// Publish the outcome for an epoch after demux moved the read position;
    /// decode threads then reset or keep state. A stale decision (older than the
    /// published one) is ignored.
    pub fn publish_decision(&self, epoch: u64, outcome: SeekOutcome, target: Option<f64>) {
        let mut g = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if epoch < g.decided {
            return;
        }
        g.decided = epoch;
        g.decided_outcome = outcome;
        g.decided_target = target;
        self.decision_hint.store(epoch, Ordering::Release);
    }

    /// Decode threads poll the outcome: local_epoch is the epoch handled here;
    /// returns (epoch, outcome, target) when there is a new one. The fast path
    /// only reads the atomic mirror, so no outcome means no locking.
    pub fn snapshot_decision(&self, local_epoch: u64) -> Option<SeekDecision> {
        if self.decision_hint.load(Ordering::Acquire) <= local_epoch {
            return None;
        }
        let g = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if g.decided > local_epoch {
            Some(SeekDecision {
                epoch: g.decided,
                outcome: g.decided_outcome,
                target: g.decided_target,
            })
        } else {
            None
        }
    }

    /// Whether the source supports seeking. The UI must not seek unseekable sources (yt-dlp pipes).
    pub fn seekable(&self) -> bool {
        self.seekable.load(Ordering::Relaxed)
    }

    /// Set whether the source supports seeking.
    pub fn set_seekable(&self, seekable: bool) {
        self.seekable.store(seekable, Ordering::Relaxed);
    }

    /// A decode thread exited for good (init failure / decode error / panic):
    /// remove it from the ready barrier. Otherwise the next seek makes demux wait
    /// forever for a thread that will never report_ready and the source wedges.
    /// Not idempotent; the caller invokes it once per abnormal-exit path.
    pub fn abandon_decoder(&self) {
        let mut g = self.ready.lock().unwrap_or_else(|e| e.into_inner());
        g.needed = g.needed.saturating_sub(1);
        // The exited thread will not report_ready: advance the ready epoch to the
        // current one, or the epoch demux waits for never arrives (barrier hangs).
        let cur = self.epoch();
        if g.epoch < cur {
            g.epoch = cur;
            g.count = 0;
        }
        self.ready_cond.notify_all();
    }

    /// demux waits until every decode thread is ready for at least this epoch. A
    /// complete ready for a newer epoch (rapid seeks) also satisfies it, so demux
    /// never waits forever.
    ///
    /// Timed: a crashed decode thread or a reverted ready epoch can make the
    /// condition unreachable. demux must then continue "not ready" (a few extra
    /// packets are better than a wedged source). Returns false on timeout.
    pub fn wait_ready(&self, epoch: u64) -> bool {
        self.wait_ready_timeout(epoch, READY_TIMEOUT)
    }

    /// Same as above with an explicit timeout (tests use a short one to stay fast).
    pub fn wait_ready_timeout(&self, epoch: u64, timeout: std::time::Duration) -> bool {
        let deadline = Instant::now() + timeout;
        let mut g = self.ready.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            if g.epoch >= epoch && g.count >= g.needed {
                return true;
            }
            let now = Instant::now();
            if now >= deadline {
                return false;
            }
            // Waiters recover poisoned data too: the notify_all already happened
            // and neither the condvar nor the guarded state is corrupt.
            let (ng, _) = self
                .ready_cond
                .wait_timeout(g, deadline - now)
                .unwrap_or_else(|e| e.into_inner());
            g = ng;
        }
    }
}

// All inputs of the demux thread, in one struct instead of 8 scattered
// arguments (also easier for SourceSession to hold and pass).
pub struct DemuxCtx {
    pub ictx: format::context::Input,
    pub video_index: Option<usize>,
    pub audio_index: Option<usize>,
    pub video_tx: SyncSender<TimedPacket>,
    pub audio_tx: Option<SyncSender<TimedPacket>>,
    pub ctl: Arc<SeekCtl>,
    pub timeline_origin: f64,
    pub stop: Arc<AtomicBool>,
    pub watchdog: Option<ReadWatchdog>,
    // Pause gate: after publishing a seek outcome, wake paused decode threads,
    // or they stay parked and never see it.
    pub paused: Arc<PauseGate>,
    // Stats counters: they separate "read error" from "played to the end".
    pub stats: Option<Arc<SourceStats>>,
}

// Demux thread: reads media packets and routes them by stream type to the video
// and audio decode threads. A single demuxer keeps video and audio from opening
// the network stream twice (m3u8 and friends), halving bandwidth. Channels are
// bounded, so a slow consumer blocks send and throttles download/unpacking to
// playback speed. A seek coordinates all three threads: demux moves the read
// position, publishes the outcome (success/failure), the decoders decide whether
// to reset locally, and only then does demux send packets again. The reverse
// order is fatal: a failed seek leaves the read position alone but a flushed
// decoder has lost its reference frames and nothing decodes afterwards.
//
// Returns a JoinHandle: seek/iteration errors inside demux are warned about in
// place, but a panic (e.g. an unwrap mismatch) is still possible, so the caller
// keeps the handle to join later.
pub fn spawn_demux_thread(ctx: DemuxCtx) -> std::thread::JoinHandle<()> {
    let DemuxCtx {
        mut ictx,
        video_index,
        audio_index,
        video_tx,
        mut audio_tx,
        ctl,
        timeline_origin,
        stop,
        watchdog,
        paused,
        stats,
    } = ctx;
    std::thread::spawn(move || {
        let mut seen = 0u64;
        'source: loop {
            // Source finished (end/window closed/video thread crashed): exit promptly, stop reading.
            if stop.load(Ordering::Relaxed) {
                break 'source;
            }
            // A labelled block keeps the &mut borrow of ictx scoped: only after it
            // ends can ictx be borrowed mutably for a seek. Some((epoch, target))
            // means a seek is due.
            let seek_req = 'read: {
                // Drive av_read_frame directly instead of the packets() iterator:
                // the iterator returns None for both read errors and EOF, so a
                // network drop or corrupt file looks like "played to the end" and
                // the problem is invisible. Packets are allocated per read because
                // they are moved into the channel to the decoders.
                let mut invalid_streak = 0u32;
                loop {
                    if stop.load(Ordering::Relaxed) {
                        break 'source;
                    }
                    if let Some((e, t)) = ctl.snapshot_new(seen) {
                        break 'read Some((e, t));
                    }
                    if let Some(w) = watchdog.as_ref() {
                        w.refresh();
                    }
                    let mut packet = ffmpeg_next::Packet::empty();
                    match packet.read(&mut ictx) {
                        Ok(()) => {
                            invalid_streak = 0;
                            let idx = packet.stream();
                            if Some(idx) == video_index {
                                // Video is required: once its consumer is gone the source has no point.
                                if video_tx
                                    .send(TimedPacket {
                                        epoch: seen,
                                        packet,
                                    })
                                    .is_err()
                                {
                                    break 'source;
                                }
                            } else if Some(idx) == audio_index {
                                // With no audio output/thread (None) drop audio
                                // packets: demux must never block on a channel
                                // nobody consumes.
                                let failed = matches!(
                                    audio_tx.as_ref().map(|tx| tx.send(TimedPacket {
                                        epoch: seen,
                                        packet
                                    })),
                                    Some(Err(_))
                                );
                                if failed {
                                    // The audio decode thread exited: stop audio,
                                    // keep sending video. Do not break the whole
                                    // source as before, or an audio failure would
                                    // also stop the picture.
                                    audio_tx = None;
                                }
                            }
                        }
                        Err(ffmpeg_next::Error::Eof) => break 'read None, // played to the end
                        // One bad packet: skip it and keep reading (the demuxer
                        // resyncs). Not fatal, so it must not end the source; but
                        // a streak means the demuxer cannot advance, hence the cap.
                        Err(ffmpeg_next::Error::InvalidData) => {
                            invalid_streak += 1;
                            if invalid_streak >= MAX_INVALID_STREAK {
                                if let Some(stats) = stats.as_ref() {
                                    stats.read_errors.fetch_add(1, Ordering::Relaxed);
                                }
                                break 'read None;
                            }
                            continue;
                        }
                        // A real read error (network drop, disk error): the error
                        // sticks in AVIOContext (pb->error) and retrying only spins
                        // at 100% CPU, so end the source. It is not EOF, so count
                        // and log it separately or it looks like "played to the end".
                        Err(_) => {
                            if let Some(stats) = stats.as_ref() {
                                stats.read_errors.fetch_add(1, Ordering::Relaxed);
                            }
                            break 'read None;
                        }
                    }
                }
            };
            let Some((e, target)) = seek_req else {
                break 'source;
            };
            seen = e;
            // 1) Move the read position first. avformat_seek_file(stream=-1)
            //    takes **absolute** microsecond timestamps (AV_TIME_BASE): when
            //    the container start_time is not 0 (common for TS/HLS) the origin
            //    must be added back, or every seek is offset by start_time.
            let outcome = match target {
                Some(target_sec) => {
                    if let Some(w) = watchdog.as_ref() {
                        w.refresh();
                    }
                    let ts = seek_timestamp_us(target_sec, timeline_origin);
                    // The search window must have an open lower bound (equivalent
                    // to ffmpeg.c's avformat_seek_file(ic, -1, -INT64_MAX, ts,
                    // ts, 0)). min_ts/max_ts are not a tolerance but a **keyframe
                    // search window**: with a bounded lower bound (ts-250ms)
                    // FFmpeg looks forward for the first keyframe with pts >=
                    // min_ts, landing on the *next* keyframe instead of the
                    // previous one -- up to a whole GOP off (a 10s GOP can be
                    // +10s) and a seek near the end fails outright. With the open
                    // bound FFmpeg falls back to the nearest keyframe <= ts, and
                    // the gap is fixed by rebasing to the actual frame pts.
                    if ictx.seek(ts, seek_range_us(ts)).is_ok() {
                        SeekOutcome::Reset
                    } else {
                        SeekOutcome::Failed
                    }
                }
                // No target: leave the read position and the decoder alone.
                None => SeekOutcome::Failed,
            };
            // 2) Publish the outcome: decode threads reset locally (Reset) or keep state (Failed).
            //    No target on failure: the read position did not move, so the clock must not be reset to it.
            let decided_target = if outcome == SeekOutcome::Reset {
                target
            } else {
                None
            };
            ctl.publish_decision(e, outcome, decided_target);
            // Wake paused decode threads so they see the outcome immediately.
            paused.wake();
            // 3) Wait for the decoders to finish (reset done, or confirmed
            //    unnecessary) before sending again, so post-seek packets never
            //    mix with old ones in the pipeline. On timeout continue anyway: a
            //    crashed decoder can leave the barrier unsatisfiable, and a brief
            //    interleave beats a wedged source.
            ctl.wait_ready(e);
            // Continue 'source: the read position moved; next round reads from it.
        }
        // When the loop ends (EOF/error) the senders drop with the thread, the
        // decoders' recv returns Err and each one flushes and finishes.
    })
}

// Stream info for one source (used to init the decode threads; a struct avoids field mix-ups)
pub struct StreamInfo {
    pub video_index: Option<usize>,
    pub audio_index: Option<usize>,
    pub video_params: Option<codec::parameters::Parameters>,
    pub audio_params: Option<codec::parameters::Parameters>,
    pub video_time_base: Option<ffmpeg_next::Rational>,
    pub disp_w: u32, // display width after SAR correction
    pub disp_h: u32,
    // Timeline origin (seconds): the earliest start_time of the streams. TS/HLS
    // often start at a non-zero value (1.4s), so video PTS and seeks must
    // subtract/add it back, or start, end and seek are all offset.
    pub timeline_origin: f64,
}

// Earliest start_time of the streams as the timeline origin (seconds).
// AV_NOPTS_VALUE and invalid time_bases are ignored; returns 0 when nothing is
// usable (common for MP4).
pub fn timeline_origin(starts: &[(i64, ffmpeg_next::Rational)]) -> f64 {
    let mut origin = f64::INFINITY;
    for &(start, tb) in starts {
        if start == ffmpeg_next::ffi::AV_NOPTS_VALUE || tb.denominator() <= 0 {
            continue;
        }
        let sec = start as f64 * tb.numerator() as f64 / tb.denominator() as f64;
        if sec < origin {
            origin = sec;
        }
    }
    if origin.is_finite() { origin } else { 0.0 }
}

// The UI seeks in zero-based content time while avformat_seek_file wants an
// absolute AV_TIME_BASE timestamp (measured on TS/HLS: seek(12s) lands at
// 12.167, not start+12). One conversion here instead of two copies (and easy to
// unit-test).
pub fn seek_timestamp_us(target_sec: f64, origin_sec: f64) -> i64 {
    ((target_sec + origin_sec) * 1_000_000.0).round() as i64
}

// Keyframe search window for avformat_seek_file. The lower bound must be open
// (i64::MIN): a bounded one makes FFmpeg look forward for the first keyframe at
// or past it, landing on the next keyframe instead of the previous one -- up to
// a GOP off -- and fails outright near the end. The upper bound is the target,
// matching ffmpeg.c's exact -ss.
pub fn seek_range_us(ts: i64) -> std::ops::Range<i64> {
    i64::MIN..ts
}

// Read size and SAR straight from AVCodecParameters instead of opening a
// temporary video decoder just for the display size (it builds a thread pool and
// initialises the codec, noticeable on 4K). Returns None when codecpar reports
// zero size; the caller then falls back to probing the decoder.
fn codecpar_display_size(p: &codec::parameters::Parameters) -> Option<(u32, u32)> {
    unsafe {
        // SAFETY: Parameters holds a valid AVCodecParameters; as_ptr is used only
        // within this call and width/height/sample_aspect_ratio are read-only scalars.
        let par = &*p.as_ptr();
        if par.width <= 0 || par.height <= 0 {
            return None;
        }
        let sar = ffmpeg_next::Rational::from(par.sample_aspect_ratio);
        Some(crate::playback::frame::sar_corrected(
            par.width as u32,
            par.height as u32,
            sar,
        ))
    }
}

// Extract video/audio stream info from an opened demux context for the decode threads
pub fn extract_streams(ictx: &format::context::Input) -> crate::error::Result<StreamInfo> {
    let video_stream = ictx.streams().best(media::Type::Video);
    let audio_stream = ictx.streams().best(media::Type::Audio);
    // `Stream::parameters()` returns owned Parameters; cloning it again would be a wasted allocation
    let video_params = video_stream.as_ref().map(|s| s.parameters());
    let audio_params = audio_stream.as_ref().map(|s| s.parameters());
    let starts: Vec<_> = [video_stream.as_ref(), audio_stream.as_ref()]
        .into_iter()
        .flatten()
        .map(|s| (s.start_time(), s.time_base()))
        .collect();
    let timeline_origin = timeline_origin(&starts);
    let (disp_w, disp_h) = match video_params.as_ref() {
        Some(p) => match codecpar_display_size(p) {
            Some(v) => v,
            None => {
                // A few streams report zero size in codecpar (only the first
                // decoded frame knows), so fall back to a temporary decoder;
                // the normal path no longer opens one just for the size.
                let dec = codec::context::Context::from_parameters(p.clone())?
                    .decoder()
                    .video()?;
                crate::playback::frame::sar_corrected(dec.width(), dec.height(), dec.aspect_ratio())
            }
        },
        None => return Err(crate::error::Error::NoVideoStream),
    };
    Ok(StreamInfo {
        video_index: video_stream.as_ref().map(|s| s.index()),
        audio_index: audio_stream.as_ref().map(|s| s.index()),
        video_params,
        audio_params,
        video_time_base: video_stream.as_ref().map(|s| s.time_base()),
        disp_w,
        disp_h,
        timeline_origin,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    // ===== Test double: a programmable decoder input =====
    // Only the architectural boundary (the FFmpeg decoder) is faked; feed_tick
    // sees the same protocol as a real decoder.
    #[derive(Default)]
    struct FakeDecoder {
        // Epochs of the packets received in order (proves verbatim retries, not drops/mixes)
        packets: Vec<u64>,
        eofs: usize,
        // The next n feeds reject with EAGAIN (simulating a full input buffer)
        block_next: usize,
        // The next n feeds return a non-backpressure error (stream/driver failure)
        fail_next: usize,
    }

    impl FakeDecoder {
        // Simulate AVERROR(EAGAIN) on Linux: ffmpeg-next maps it to
        // Error::Other { errno: EAGAIN } (see the round-trip assertion in error.rs).
        fn eagain() -> ffmpeg_next::Error {
            ffmpeg_next::Error::Other { errno: 11 }
        }

        fn reject(&mut self) -> Option<ffmpeg_next::Error> {
            if self.fail_next > 0 {
                self.fail_next -= 1;
                return Some(ffmpeg_next::Error::InvalidData);
            }
            if self.block_next > 0 {
                self.block_next -= 1;
                return Some(Self::eagain());
            }
            None
        }
    }

    impl DecoderInput for FakeDecoder {
        fn feed_packet(&mut self, tp: &TimedPacket) -> Result<(), ffmpeg_next::Error> {
            match self.reject() {
                Some(e) => Err(e),
                None => {
                    self.packets.push(tp.epoch);
                    Ok(())
                }
            }
        }
        fn feed_eof(&mut self) -> Result<(), ffmpeg_next::Error> {
            match self.reject() {
                Some(e) => Err(e),
                None => {
                    self.eofs += 1;
                    Ok(())
                }
            }
        }
    }

    fn timed(epoch: u64) -> TimedPacket {
        TimedPacket {
            epoch,
            packet: ffmpeg_next::Packet::empty(),
        }
    }

    // A disconnected channel (sender dropped), pre-filled with packets of the given epoch
    fn closed_channel(epochs: &[u64]) -> Receiver<TimedPacket> {
        let (tx, rx) = std::sync::mpsc::channel();
        for &e in epochs {
            tx.send(timed(e)).expect("测试通道刚创建");
        }
        drop(tx);
        rx
    }

    fn never_stale(_: u64) -> bool {
        false
    }

    // Backpressure detection: only AVERROR(EAGAIN) counts. A false positive
    // treats a real error as "retry later" and spins the decode thread forever;
    // a false negative drops packets (corruption/silence).
    #[test]
    fn backpressure_matches_only_eagain() {
        let eagain = ffmpeg_next::Error::Other { errno: 11 };
        assert!(is_backpressure(&eagain), "EAGAIN 必须判为背压");
        // The errno must map to WouldBlock in std so the check works across platforms.
        assert_eq!(
            std::io::Error::from_raw_os_error(11).kind(),
            std::io::ErrorKind::WouldBlock
        );

        // Other codes/types must never be treated as backpressure.
        assert!(!is_backpressure(&ffmpeg_next::Error::Other { errno: 5 })); // EIO
        assert!(!is_backpressure(&ffmpeg_next::Error::InvalidData));
        assert!(!is_backpressure(&ffmpeg_next::Error::Eof));
        assert!(!is_backpressure(&ffmpeg_next::Error::External));
    }

    // A packet rejected by EAGAIN must be resent verbatim (dropping it means
    // corruption/silence), and no new packet may be taken while rejected (it
    // would be rejected too, wasting it).
    #[test]
    fn feed_retries_packet_rejected_by_decoder() {
        let mut feed = InputFeed::new();
        // Packet 1 is rejected twice: once when received, once on the resend.
        let rx = closed_channel(&[1, 2]);
        let mut dec = FakeDecoder {
            block_next: 2,
            ..Default::default()
        };

        // Round 1: packet 1 arrives and is rejected -> stored as pending; not blocked yet.
        let t = feed_tick(&mut feed, &rx, &mut dec, never_stale, |_, _| {});
        assert!(!t.blocked && !t.eof && !t.stale);
        assert!(dec.packets.is_empty(), "被拒的包不能算收到");

        // Round 2: resending packet 1 is rejected again -> blocked (the caller sleeps 1ms).
        let t = feed_tick(&mut feed, &rx, &mut dec, never_stale, |_, _| {});
        assert!(t.blocked);
        assert!(dec.packets.is_empty());

        // Round 3: the resend succeeds (order still 1), only then packet 2 arrives.
        let t = feed_tick(&mut feed, &rx, &mut dec, never_stale, |_, _| {});
        assert!(!t.blocked);
        assert_eq!(dec.packets, vec![1, 2], "重发必须保持原顺序且不丢包");
    }

    // A packet read before a seek arrives after the reset: drop it by epoch before it reaches the decoder.
    #[test]
    fn feed_drops_stale_packets_before_sending() {
        let mut feed = InputFeed::new();
        let rx = closed_channel(&[1, 3]);
        let mut dec = FakeDecoder::default();

        // floor = 3: epoch 1 is stale and must be dropped; the drop returns
        // stale so the caller re-checks stop/seek/pause at the top of the loop.
        let t = feed_tick(&mut feed, &rx, &mut dec, |e| e < 3, |_, _| {});
        assert!(t.stale);
        assert!(dec.packets.is_empty(), "过期包绝不能发进解码器");

        // A packet of the new epoch is delivered normally.
        let t = feed_tick(&mut feed, &rx, &mut dec, |e| e < 3, |_, _| {});
        assert!(!t.stale);
        assert_eq!(dec.packets, vec![3]);
    }

    // Channel closed -> send EOF; an EOF rejected by EAGAIN must be retried, or
    // the frames still inside the decoder (B-frame delay) never come out and the
    // tail is truncated.
    #[test]
    fn feed_sends_eof_on_disconnect_and_retries_it() {
        let rx = closed_channel(&[]);
        let mut feed = InputFeed::new();
        let mut dec = FakeDecoder {
            block_next: 1,
            ..Default::default()
        };

        let t = feed_tick(&mut feed, &rx, &mut dec, never_stale, |_, _| {});
        // Same as the decode loop: EAGAIN on the disconnected branch only records
        // the retry, it does not set blocked (receiving is over, so there is no
        // "must not take new packets" issue).
        assert!(!t.eof && !t.blocked, "EOF 被拒：本轮未送达，记为待重试");
        assert_eq!(dec.eofs, 0);

        let t = feed_tick(&mut feed, &rx, &mut dec, never_stale, |_, _| {});
        assert!(t.eof, "重发成功后本轮标记 EOF 已送达");
        assert_eq!(dec.eofs, 1);
    }

    // Non-backpressure error: drop the packet (no infinite retry) and the count callback must fire.
    #[test]
    fn feed_drops_packet_on_hard_send_error() {
        let mut feed = InputFeed::new();
        let rx = closed_channel(&[1]);
        let mut dec = FakeDecoder {
            fail_next: 1,
            ..Default::default()
        };
        let noted = std::cell::Cell::new(0);

        let t = feed_tick(&mut feed, &rx, &mut dec, never_stale, |stage, _| {
            assert_eq!(stage, "send_packet");
            noted.set(noted.get() + 1);
        });
        assert!(!t.blocked && !t.stale);
        assert_eq!(noted.get(), 1, "硬错误必须报告给调用方计数");
        assert!(dec.packets.is_empty());
    }

    // Non-backpressure error at EOF: treat EOF as delivered to avoid an infinite retry.
    #[test]
    fn feed_treats_hard_eof_error_as_delivered() {
        let rx = closed_channel(&[]);
        let mut feed = InputFeed::new();
        let mut dec = FakeDecoder {
            fail_next: 1,
            ..Default::default()
        };
        let noted = std::cell::Cell::new(0);

        let t = feed_tick(&mut feed, &rx, &mut dec, never_stale, |stage, _| {
            assert_eq!(stage, "send_eof");
            noted.set(noted.get() + 1);
        });
        assert!(t.eof, "坏掉的输入通路不能挡住收尾");
        assert_eq!(noted.get(), 1);
    }

    // A seek reset voids pending input; without a reset pending must be retried.
    #[test]
    fn feed_discard_forgets_pending_input() {
        let mut feed = InputFeed::new();
        let rx = closed_channel(&[1]);
        let mut dec = FakeDecoder {
            block_next: 1,
            ..Default::default()
        };
        // Packet 1 is rejected -> pending
        feed_tick(&mut feed, &rx, &mut dec, never_stale, |_, _| {});
        feed.discard();
        // After the reset: the first round sees the channel closed (rx gone) -> EOF; packet 1 is not resent.
        let t = feed_tick(&mut feed, &rx, &mut dec, never_stale, |_, _| {});
        assert!(t.eof);
        assert!(dec.packets.is_empty(), "复位后旧 pending 包不能重发");
    }

    // Basic flow: request -> demux publishes the outcome -> decode threads report ready.
    #[test]
    fn request_publish_decision_report_ready() {
        let ctl = SeekCtl::new(2);
        assert!(ctl.snapshot_new(0).is_none());
        assert!(ctl.snapshot_decision(0).is_none(), "未发布结果时不应有决定");

        ctl.request(12.5);
        let (e, t) = ctl.snapshot_new(0).expect("应看到新代数");
        assert_eq!(e, 1);
        assert_eq!(t, Some(12.5));

        // demux publishes the outcome after a successful seek; decoders reset on it.
        ctl.publish_decision(e, SeekOutcome::Reset, t);
        let decision = ctl.snapshot_decision(0).expect("应看到处理结果");
        assert_eq!(decision.epoch, e);
        assert_eq!(decision.outcome, SeekOutcome::Reset);
        assert_eq!(decision.target, Some(12.5));

        ctl.report_ready(e);
        ctl.report_ready(e);
        ctl.wait_ready(e); // both threads are ready, so this returns at once
        assert!(
            ctl.snapshot_decision(e).is_none(),
            "已处理过的代数不应重复下发"
        );
    }

    // Seek failure: publish Failed without a target; decoders keep state (no flush).
    #[test]
    fn failed_decision_keeps_target_empty() {
        let ctl = SeekCtl::new(1);
        ctl.request(30.0);
        let (e, _) = ctl.snapshot_new(0).unwrap();
        ctl.publish_decision(e, SeekOutcome::Failed, None);

        let decision = ctl.snapshot_decision(0).expect("应看到处理结果");
        assert_eq!(decision.outcome, SeekOutcome::Failed);
        assert_eq!(decision.target, None);
        // Report ready even on failure, or demux stays stuck at the barrier.
        ctl.report_ready(e);
        ctl.wait_ready(e);
    }

    // Stale outcomes are ignored: an old epoch's result must not apply to a new request.
    #[test]
    fn stale_decision_is_ignored() {
        let ctl = SeekCtl::new(1);
        ctl.request(1.0);
        let (e1, _) = ctl.snapshot_new(0).unwrap();
        ctl.request(2.0);
        let (e2, _) = ctl.snapshot_new(e1).unwrap();

        ctl.publish_decision(e2, SeekOutcome::Reset, Some(2.0));
        // A late old decision must not overwrite the new one.
        ctl.publish_decision(e1, SeekOutcome::Failed, None);

        let decision = ctl.snapshot_decision(0).expect("应看到处理结果");
        assert_eq!(decision.epoch, e2);
        assert_eq!(decision.outcome, SeekOutcome::Reset);
        assert_eq!(decision.target, Some(2.0));
    }

    // Rapid consecutive seeks: waiting on the old epoch must not deadlock; the new epoch supersedes it.
    #[test]
    fn rapid_seek_supersedes_old_target() {
        let ctl = SeekCtl::new(2);

        ctl.request(1.0);
        let (e1, _) = ctl.snapshot_new(0).unwrap();
        ctl.report_ready(e1); // only one thread reported before the next seek

        ctl.request(2.0);
        let (e2, _) = ctl.snapshot_new(e1).unwrap();
        assert_eq!(e2, e1 + 1);

        // Both threads now report ready for the new epoch (report_ready resets counts on change).
        ctl.report_ready(e2);
        ctl.report_ready(e2);

        // Waiting for the old epoch e1 must also pass (e2 readiness covers it).
        ctl.wait_ready(e1);
        ctl.publish_decision(e2, SeekOutcome::Reset, Some(2.0));
        let decision = ctl.snapshot_decision(e1).expect("应看到处理结果");
        assert_eq!(decision.epoch, e2, "旧代数应直接看到最新决定");
    }

    // Polling without a seek returns None and never triggers a spurious reset.
    #[test]
    fn no_seek_snapshot_is_none() {
        let ctl = SeekCtl::new(1);
        assert!(ctl.snapshot_new(0).is_none());
        assert_eq!(ctl.epoch(), 0);
        assert!(ctl.snapshot_decision(0).is_none());
    }

    // Unseekable sources: the flag is readable/writable so the UI can disable seek.
    #[test]
    fn seekable_flag_roundtrip() {
        let ctl = SeekCtl::new(1);
        assert!(ctl.seekable(), "默认可 seek");
        ctl.set_seekable(false);
        assert!(!ctl.seekable());
    }

    // The atomic mirror matches the authoritative state: epoch() is lock-free and never lags state.
    #[test]
    fn epoch_mirror_tracks_state() {
        let ctl = SeekCtl::new(1);
        assert_eq!(ctl.epoch(), 0);

        ctl.request(3.0);
        assert_eq!(ctl.epoch(), 1, "镜像应已发布新代数");
        let (e, _) = ctl.snapshot_new(0).unwrap();
        assert_eq!(e, ctl.epoch());

        ctl.request(4.0);
        assert_eq!(ctl.epoch(), 2);
        // After handling epoch 2 the fast path reports "no new seek".
        assert!(ctl.snapshot_new(2).is_none());
    }

    // Repeated requests for the same target (held arrow key) coalesce: the epoch
    // is not bumped, avoiding repeated flush/clear/rebuild and seeks; different
    // targets still count separately.
    #[test]
    fn duplicate_requests_do_not_bump_epoch() {
        let ctl = SeekCtl::new(1);
        ctl.request(1.0);
        assert_eq!(ctl.epoch(), 1);
        assert_eq!(ctl.snapshot_new(0), Some((1, Some(1.0))));

        ctl.request(1.0);
        ctl.request(1.0);
        assert_eq!(ctl.epoch(), 1, "同一目标不应递增代数");
        assert_eq!(ctl.request_count(), 3, "请求计数照常累加");

        // A new target bumps the epoch and carries the target.
        ctl.request(1.5);
        assert_eq!(ctl.epoch(), 2);
        assert_eq!(ctl.snapshot_new(1), Some((2, Some(1.5))));
    }

    // Atomic fast path plus lock check: under concurrent seeks the (epoch,
    // target) pair must match; "new epoch with old target" must not happen
    // (publishing the mirror before state would break that invariant).
    #[test]
    fn snapshot_pairing_stays_consistent_under_concurrency() {
        const N: u64 = 20_000;
        let ctl = Arc::new(SeekCtl::new(1));
        let writer = {
            let ctl = ctl.clone();
            std::thread::spawn(move || {
                // The target always equals its epoch, making pairing easy to check.
                for e in 1..=N {
                    ctl.request(e as f64);
                }
            })
        };

        let mut seen = 0u64;
        let mut observations = 0u64;
        while seen < N {
            match ctl.snapshot_new(seen) {
                None => {
                    // The fast path reported "no new seek": at that moment the
                    // mirror equalled the local epoch. A newer seek may have
                    // arrived since, so only assert no regression.
                    let now = ctl.epoch();
                    assert!(now >= seen, "代数倒退: {now} < {seen}");
                }
                Some((e, t)) => {
                    assert!(e > seen, "代数必须单调前进: {e} <= {seen}");
                    assert_eq!(t, Some(e as f64), "代数 {e} 配到了错位的目标 {t:?}");
                    seen = e;
                    observations += 1;
                }
            }
        }
        writer.join().unwrap();
        assert!(observations > 0, "应至少观察到一次新代数");
        assert_eq!(ctl.epoch(), N);
    }

    // After a thread exits for good the seek barrier must release, or demux
    // waits forever for a thread that will never report_ready (the real hang
    // after an audio init failure or a video decode error).
    #[test]
    fn abandoned_decoder_unblocks_seek_barrier() {
        let ctl = SeekCtl::new(2);
        ctl.request(1.0);
        let (e, _) = ctl.snapshot_new(0).unwrap();
        ctl.report_ready(e); // only one thread is ready
        ctl.abandon_decoder(); // the other exited for good
        ctl.wait_ready(e); // without the removal this blocks forever
    }

    // A stale ready report must not drag the barrier epoch back, or the epoch
    // demux waits for never arrives (barrier hangs and the source wedges).
    #[test]
    fn stale_ready_report_does_not_rewind_barrier() {
        let ctl = SeekCtl::new(1);
        ctl.request(1.0);
        let (e1, _) = ctl.snapshot_new(0).unwrap();
        ctl.report_ready(e1);
        ctl.request(2.0);
        let (e2, _) = ctl.snapshot_new(e1).unwrap();
        ctl.report_ready(e2);
        // A late report for an old epoch must be ignored; it must not pull the epoch back to e1.
        ctl.report_ready(e1);
        assert!(
            ctl.wait_ready(e2),
            "过期回报不能回退就绪代数，否则屏障永远等不到"
        );
    }

    // The barrier must time out: even with every decoder crashed, demux cannot hang forever.
    #[test]
    fn ready_barrier_times_out_instead_of_hanging() {
        let ctl = SeekCtl::new(2);
        ctl.request(1.0);
        let (e, _) = ctl.snapshot_new(0).unwrap();
        // Nothing reported ready: wait_ready must time out instead of blocking forever.
        let start = Instant::now();
        let ok = ctl.wait_ready_timeout(e, std::time::Duration::from_millis(50));
        assert!(!ok, "没有线程就绪时不应报告成功");
        assert!(
            start.elapsed() < std::time::Duration::from_secs(2),
            "屏障等待必须有上限"
        );
    }

    // The timeline origin is the earliest start_time; NOPTS and invalid
    // time_bases are ignored. Values from a measured MPEG-TS: start_time 1.4s
    // (126000 @ 1/90000).
    #[test]
    fn timeline_origin_uses_earliest_valid_start() {
        let tb = ffmpeg_next::Rational::new(1, 90_000);
        assert_eq!(timeline_origin(&[]), 0.0);
        assert!((timeline_origin(&[(126_000, tb)]) - 1.4).abs() < 1e-9);
        assert!(
            (timeline_origin(&[
                (1_026_000, tb),                        // 11.4s
                (1_024_051, tb),                        // 11.3768s (earlier)
                (ffmpeg_next::ffi::AV_NOPTS_VALUE, tb), // ignored
                (0, ffmpeg_next::Rational::new(1, 0)),  // invalid time_base: ignored
            ]) - 1_024_051.0 / 90_000.0)
                .abs()
                < 1e-9
        );
    }

    // A zero-based seek target must have the container origin added to become the absolute timestamp avformat_seek_file wants.
    #[test]
    fn seek_timestamp_adds_origin() {
        assert_eq!(seek_timestamp_us(2.0, 0.0), 2_000_000);
        assert_eq!(seek_timestamp_us(2.0, 11.376_778), 13_376_778);
    }

    // The keyframe search window needs an open lower bound: min_ts is not a
    // tolerance but the **keyframe search window**. With a bounded lower bound
    // (ts-250ms) FFmpeg looks forward for the first keyframe at or past it,
    // landing on the next keyframe instead of the previous one -- up to a GOP
    // off -- and fails outright near the end, making the seek useless.
    #[test]
    fn seek_range_leaves_lower_bound_open() {
        let r = seek_range_us(2_000_000);
        assert_eq!(r.start, i64::MIN, "下界必须放开，否则会跳到下一个关键帧");
        assert_eq!(
            r.end, 2_000_000,
            "上界取目标本身（与 ffmpeg.c 的 -ss 一致）"
        );
    }
}
