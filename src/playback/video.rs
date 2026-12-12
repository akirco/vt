//! Video decode thread: decodes, picks/drops frames against the master clock
//! and hands YUV frames to the frontend.
//!
//! Unlike [`crate::video`] (the terminal frontend that draws the frames), this only
//! decodes and paces; it knows no terminal or graphics protocol. Audio is in
//! [`crate::playback::audio`].

use crate::error::{Error, Result};
use ffmpeg_next::{
    codec, ffi, filter,
    format::Pixel,
    software::scaling::{context::Context as ScaleContext, flag::Flags as ScaleFlags},
    util::color::{Primaries, Range, Space, TransferCharacteristic},
};
use std::{
    sync::{
        Arc,
        atomic::Ordering,
        mpsc::{self, Receiver, SyncSender},
    },
    time::{Duration, Instant},
};

use crate::playback::{
    clock::MasterClock,
    demux::{
        InputFeed, SeekCtl, SeekOutcome, TimedPacket, feed_tick, is_backpressure, note_decode_error,
    },
    events::FrontendBridge,
    frame::{Message, YuvFrame, is_planar_format, linesize},
    pause::PauseWait,
    source::SourceShared,
};

// Video decode thread: takes packets from the demux channel, decodes and sends
// them to the frontend paced by the master clock. The frontend receives over a
// bounded channel and delivery goes through send_frame: a few retries with a
// wake before each, dropping the frame if the UI has not consumed for a while --
// temporary backpressure without ever blocking forever on the UI (see the note
// on send_frame). Every send (and retry) calls FrontendBridge::wake() and the
// frontend decides what to do with its event loop.
// On seek: flush the decoder, drain the channel, set the clock base to the
// target and report ready; the first frame after the reset is aligned once more
// (the chosen keyframe can differ from the requested point), then normal pacing
// resumes.
pub fn spawn_video_thread(ctx: VideoThreadCtx) -> std::thread::JoinHandle<()> {
    // Keep a copy of tx: on error it sends End to the UI so the source ends
    // cleanly. When VideoThread::new fails ctx is consumed and dropped; without
    // this copy the UI would only see a closed channel (the pump does not exit on
    // that) and the source would hang forever.
    let tx = ctx.tx.clone();
    // Wake the frontend on exit too, or its event loop may stay blocked and never consume End
    let events = ctx.events.clone();
    // Remove this thread from the seek ready barrier when it exits for good, or
    // demux waits in wait_ready for a thread that will never report_ready.
    let ctl = ctx.shared.ctl.clone();
    std::thread::spawn(move || {
        // Only abandon on an abnormal exit (new/run returned Err or panicked);
        // a normal linger end means demux is gone too and no seek can arrive.
        struct AbandonGuard {
            ctl: Arc<SeekCtl>,
            normal: bool,
        }
        impl Drop for AbandonGuard {
            fn drop(&mut self) {
                if !self.normal {
                    self.ctl.abandon_decoder();
                }
            }
        }
        let mut guard = AbandonGuard { ctl, normal: false };

        // Worker errors are not propagated and the join handle is dropped: send
        // an end message on failure, or a decode error (network drop, corrupt
        // file, failed seek reset) just freezes on the last frame.
        if VideoThread::new(ctx).and_then(|t| t.run()).is_err() {
            if tx.send(Message::End).is_ok() {
                events.wake();
            }
        } else {
            guard.normal = true;
        }
    })
}

// All inputs of the video thread, packed once by the main loop to avoid
// scattered-parameter mistakes (the spawn used to take 10 arguments).
pub struct VideoThreadCtx {
    pub tx: SyncSender<Message>,
    pub recycle_rx: Receiver<YuvFrame>,
    pub clock: MasterClock,
    pub shared: Arc<SourceShared>,
    pub video_rx: Receiver<TimedPacket>,
    pub video_parameters: Option<codec::parameters::Parameters>,
    pub video_time_base: Option<ffmpeg_next::Rational>,
    // Whether the source has a usable audio clock (matching session's has_audio):
    // once audio ends the sample clock stops, so the sync wait must give up
    // immediately (see process_frame).
    pub has_audio: bool,
    // Container timeline origin in seconds, for normalising video PTS (see demux::timeline_origin)
    pub timeline_origin: f64,
    // Wake-up hook injected by the frontend (the core knows no GL context)
    pub events: Arc<FrontendBridge>,
}

// Capacity of the conversion output frame pool. Steady state needs 1-2 (UI
// recycling overlaps the next conversion); the margin covers resolutions that
// flip back and forth. Overflow drops the oldest so full-frame buffers cannot
// pile up without bound.
const MAX_CONV_POOL: usize = 4;

// Policy for badly late frames: drop first, then issue a catch-up seek (jump to
// the current audio clock so the gap stops growing); if that still fails after a
// few tries, display late frames (slow motion) so the picture never freezes on
// one frame forever.
enum LateAction {
    Drop,
    CatchUp,
    Display,
}

struct LateFramePolicy {
    // Consecutive dropped late frames
    streak: u32,
    // Catch-up seeks issued so far
    catchups: u32,
    // Catch-up keeps failing: stop dropping and show late frames (slow motion beats a frozen picture)
    display_late: bool,
    last_catchup: Option<Instant>,
}

impl LateFramePolicy {
    fn new() -> Self {
        Self {
            streak: 0,
            catchups: 0,
            display_late: false,
            last_catchup: None,
        }
    }

    // Reset after a seek (the new decode position may be back to normal)
    fn reset(&mut self) {
        *self = Self::new();
    }

    // On time: clear the consecutive-late count
    fn on_time(&mut self) {
        self.streak = 0;
    }

    // late_sec: how many seconds late (positive)
    fn on_late(&mut self, late_sec: f64, now: Instant) -> LateAction {
        const LATE_RECOVER_SEC: f64 = 0.5; // only worth catching up past 0.5s late
        const LATE_STREAK: u32 = 30; // act only after 30 late frames in a row (~0.5-1s)
        const CATCHUP_COOLDOWN: Duration = Duration::from_secs(3);
        const MAX_CATCHUPS: u32 = 3;

        self.streak += 1;
        if self.display_late {
            return LateAction::Display;
        }
        let cooled = self
            .last_catchup
            .is_none_or(|t| now.duration_since(t) >= CATCHUP_COOLDOWN);
        if late_sec >= LATE_RECOVER_SEC && self.streak >= LATE_STREAK && cooled {
            if self.catchups < MAX_CATCHUPS {
                self.catchups += 1;
                self.streak = 0;
                self.last_catchup = Some(now);
                return LateAction::CatchUp;
            }
            // Catch-up cannot save it (decode is persistently slower than real time): stop dropping forever
            self.display_late = true;
            return LateAction::Display;
        }
        LateAction::Drop
    }
}

// Local state of the video decode thread: it used to be a large closure in
// thread::spawn (process_frame and friends); as a struct it becomes plain
// methods that are easier to read and review. Fields map one-to-one to the old
// captures (Cells became plain fields, written through &mut self).
struct VideoThread {
    // None when there is no video track (missing parameters); the decode loop skips it
    decoder: Option<codec::decoder::video::Video>,
    // Input scheduling for the demux channel (shared with audio; see demux::InputFeed)
    feed: InputFeed,
    time_base: Option<ffmpeg_next::Rational>,
    // Container timeline origin in seconds; normalised PTS is the zero-based time the UI and clock use
    timeline_origin: f64,
    // Non-420P output (10-bit, 4:2:2 / 4:4:4, ...) is converted to 420P by
    // swscale so the renderer handles one layout. The converter is created
    // lazily and rebuilt when format or size changes.
    scaler: Option<(ScaleContext, (Pixel, u32, u32))>,
    // HDR/10-bit: converted to YUV420P10LE (keeping bit depth) for the GPU tone map
    scaler10: Option<(ScaleContext, (Pixel, u32, u32))>,
    // HDR (PQ/HLG) -> SDR filter graph, created lazily and cached per input signature
    tonemapper: Tonemapper,
    // Conversion output pool: swscale's output frame ownership goes downstream
    // (display/zero-copy), so the UI returns it here after drawing and the next
    // conversion reuses it, avoiding a full-frame allocation per frame.
    conv_pool: Vec<ffmpeg_next::util::frame::video::Video>,
    // Debug/fallback: AUV_CPU_TONEMAP=1 forces the CPU tone map, for comparing with GPU output
    force_cpu_tonemap: bool,
    // Monotonic fallback when PTS is missing (rawvideo): step by one time_base
    // past the last frame; cleared on a seek reset.
    last_pts: Option<i64>,
    // Seek epoch and the first-frame-after-reset flag
    local_epoch: u64,
    // Minimum acceptable packet epoch: raised after a successful seek (dropping
    // packets read before it); unchanged on failure, because the read position
    // did not move, in-flight packets are still valid and dropping them makes
    // the picture jump.
    packet_epoch_floor: u64,
    just_seeked: bool,
    // First decoded frame: without audio, align the wall clock to its pts (see process_frame)
    first_frame: bool,
    // State machine for badly late frames (see LateFramePolicy)
    late_policy: LateFramePolicy,
    // Whether the decoder is dropping non-reference frames (on while late, restored when caught up)
    decoder_skip: bool,
    // Late pressure: raised/lowered by late/on-time frames so one on-time frame does not clear a streak
    late_pressure: u32,
    // Whether the hardware-download log line was emitted (confirms VAAPI/CUDA output, not a silent fallback)
    hw_download_logged: bool,
    // Hardware backend requested when opening the decoder; None = software. Used to detect FFmpeg's silent fallback on the first frame
    hw_kind: Option<HwKind>,
    hw_fallback_logged: bool,
    tx: SyncSender<Message>,
    recycle_rx: Receiver<YuvFrame>,
    video_rx: Receiver<TimedPacket>,
    clock: MasterClock,
    shared: Arc<SourceShared>,
    has_audio: bool,
    events: Arc<FrontendBridge>,
}

impl VideoThread {
    fn new(ctx: VideoThreadCtx) -> Result<Self> {
        let VideoThreadCtx {
            tx,
            recycle_rx,
            clock,
            shared,
            video_rx,
            video_parameters,
            video_time_base,
            timeline_origin,
            has_audio,
            events,
        } = ctx;
        let (decoder, hw_kind) = match video_parameters {
            Some(params) => {
                let (d, k) = Self::open_decoder(params)?;
                (Some(d), k)
            }
            None => (None, None),
        };
        Ok(Self {
            decoder,
            feed: InputFeed::new(),
            time_base: video_time_base,
            timeline_origin,
            scaler: None,
            scaler10: None,
            tonemapper: Tonemapper::new(),
            conv_pool: Vec::new(),
            force_cpu_tonemap: std::env::var_os("AUV_CPU_TONEMAP").is_some_and(|v| v != "0"),
            last_pts: None,
            local_epoch: 0,
            packet_epoch_floor: 0,
            just_seeked: false,
            first_frame: true,
            late_policy: LateFramePolicy::new(),
            decoder_skip: false,
            late_pressure: 0,
            hw_download_logged: false,
            hw_kind,
            hw_fallback_logged: false,
            tx,
            recycle_rx,
            video_rx,
            clock,
            shared,
            has_audio,
            events,
        })
    }

    // Open the video decoder: try hardware backends in AUV_HWACCEL order; when a
    // device is unavailable, NVDEC does not support the stream or the decoder
    // fails to open, try the next candidate and finally fall back to software.
    // VAAPI frames go zero-copy through EGL/DMABUF when the renderer supports it;
    // otherwise download_hw_frame copies them back into memory for the pipeline.
    fn open_decoder(
        params: codec::parameters::Parameters,
    ) -> Result<(codec::decoder::video::Video, Option<HwKind>)> {
        let candidates = hwaccel_candidates();
        for kind in candidates.iter().copied() {
            if let Ok(decoder) = Self::open_decoder_hw(params.clone(), kind) {
                return Ok((decoder, Some(kind)));
            }
        }
        Ok((Self::open_decoder_software(params)?, None))
    }

    fn open_decoder_software(
        params: codec::parameters::Parameters,
    ) -> Result<codec::decoder::video::Video> {
        let mut ctx = codec::context::Context::from_parameters(params)?;
        // Frame-level multithreaded decoding: count=0 lets FFmpeg pick by CPU.
        // The default Type::None is single-threaded and saturates one core on 4K,
        // dropping frames; frame level (not slice) lets whole frames go downstream.
        let mut threading = codec::threading::Config::kind(codec::threading::Type::Frame);
        threading.count = 0;
        ctx.set_threading(threading);
        Ok(ctx.decoder().video()?)
    }

    fn open_decoder_hw(
        params: codec::parameters::Parameters,
        kind: HwKind,
    ) -> Result<codec::decoder::video::Video> {
        use std::ptr;
        // NVDEC capability pre-check: the generic CUDA hwaccel still "opens
        // successfully" on machines without NVDEC, only to report "Hardware is
        // lacking required capabilities" on the first frame and silently fall
        // back to software. Open a *_cuvid decoder once with the same parameters
        // so FFmpeg runs cuvidGetDecoderCaps before playback and we switch
        // backends immediately on failure.
        if kind == HwKind::Cuda && matches!(cuvid_capability(&params), CuvidCapability::Unsupported)
        {
            return Err(Error::Playback("cuvid capability check failed".to_string()));
        }
        unsafe {
            let mut device: *mut ffi::AVBufferRef = ptr::null_mut();
            let ret = ffi::av_hwdevice_ctx_create(
                &mut device,
                kind.device_type(),
                ptr::null(),
                ptr::null_mut(),
                0,
            );
            if ret < 0 || device.is_null() {
                return Err(Error::Playback(format!(
                    "av_hwdevice_ctx_create({}) failed: {ret}",
                    kind.name()
                )));
            }
            let mut ctx = match codec::context::Context::from_parameters(params) {
                Ok(c) => c,
                Err(e) => {
                    ffi::av_buffer_unref(&mut device);
                    return Err(e.into());
                }
            };
            {
                let p = ctx.as_mut_ptr();
                (*p).hw_device_ctx = device;
                (*p).get_format = Some(kind.get_format());
            }
            let mut threading = codec::threading::Config::kind(codec::threading::Type::Frame);
            threading.count = 0;
            ctx.set_threading(threading);
            // Ownership of hw_device_ctx moved into ctx; ctx Drop releases it if opening fails
            Ok(ctx.decoder().video()?)
        }
    }

    // Main entry: decode loop (with seek resets) -> wait for audio -> send End -> linger
    fn run(mut self) -> Result<()> {
        self.run_decoding()?;
        self.wait_audio_done()?;
        self.linger()?;
        Ok(())
    }

    // Decode loop: when the channel closes after all packets, send_eof drains
    // the frames still inside the decoder (B-frame delay); skipped with no video
    // track.
    fn run_decoding(&mut self) -> Result<()> {
        if self.decoder.is_none() {
            return Ok(());
        }
        // Reused receive target: avcodec_receive_frame unrefs before refilling,
        // so reuse across packets is safe (it used to allocate one per packet).
        let mut target = self.take_recycled();
        loop {
            // Source finished (end/window closed/error): exit the decode loop promptly
            if self.shared.stop.load(Ordering::Relaxed) {
                break;
            }
            // Serve a seek first (a paused thread also returns here): demux has
            // decided -- reset in place on success, keep playing on failure.
            if let Some(decision) = self.shared.ctl.snapshot_decision(self.local_epoch) {
                self.local_epoch = decision.epoch;
                match decision.outcome {
                    SeekOutcome::Reset => {
                        self.reset_for_seek(decision.target);
                        // After a reset the decoder is flushed, so a pending
                        // half-read packet/EOF from before the seek must not be
                        // sent; the Failed branch did not flush and the read
                        // position did not move, so pending is still valid --
                        // dropping it loses a frame (and the reference frames
                        // that follow).
                        self.feed.discard();
                    }
                    // Seek failed: the read position did not move, so leave the
                    // decoder alone. A flush here clears the reference frames and
                    // nothing decodes afterwards (the picture breaks).
                    SeekOutcome::Failed => {
                        self.shared.ctl.report_ready(decision.epoch);
                    }
                }
                continue;
            }
            // Input scheduling (resending packets/EOF rejected by EAGAIN, bounded
            // 10ms receives) lives in demux::feed_tick, exactly as for audio; the
            // seek/frame state stays local. decoder's try happens inside a borrow
            // block: feed / video_rx / decoder / stats each borrow a disjoint
            // field of the same struct.
            let tick = {
                let Some(decoder) = self.decoder.as_mut() else {
                    // The entry guard guarantees it exists; if it is missing, end gracefully instead of panicking
                    return Ok(());
                };
                feed_tick(
                    &mut self.feed,
                    &self.video_rx,
                    decoder,
                    // A packet read before the seek arrived after the reset: drop
                    // it by epoch. On a failed seek the floor is not raised and
                    // these packets still match the read position, so keep them.
                    |epoch| epoch < self.packet_epoch_floor,
                    |stage, e| note_decode_error(&self.shared.stats, "video", stage, e),
                )
            };
            // An old-epoch packet was dropped: go back to the top to re-check stop/seek/pause
            if tick.stale {
                continue;
            }
            // EAGAIN (no more frames this round) and EOF end normally and are not
            // decode errors; anything else (InvalidData / External) is counted and
            // logged. A successful process_frame moves target's pixel ownership
            // into the YuvFrame and installs a new target (recycled or fresh).
            let mut drained = false;
            loop {
                let received = {
                    match self.decoder_mut() {
                        Some(decoder) => decoder.receive_frame(&mut target),
                        None => {
                            return Ok(());
                        }
                    }
                };
                match received {
                    Ok(()) => {
                        drained = true;
                        self.process_frame(&mut target);
                    }
                    Err(e) if is_backpressure(&e) => break,
                    Err(ffmpeg_next::Error::Eof) => break,
                    Err(e) => {
                        note_decode_error(&self.shared.stats, "video", "receive_frame", &e);
                        break;
                    }
                }
            }
            // The decoder still will not accept input and produced no frame this
            // round: sleep briefly, or "retry -> no frame -> retry" spins at 100%.
            if tick.blocked && !drained {
                std::thread::sleep(Duration::from_millis(1));
            }
            // EOF reached the decoder and output is drained: the decode loop ends
            if tick.eof {
                break;
            }
        }
        Ok(())
    }

    // The entry guard in run_decoding guarantees the decoder exists (the whole
    // function returns early without a video track). Option lets the single call
    // site end gracefully without a panic branch in the worker.
    fn decoder_mut(&mut self) -> Option<&mut codec::decoder::video::Video> {
        self.decoder.as_mut()
    }

    // Take a reusable receive target: prefer one recycled by the UI (with its
    // pixel buffer), otherwise a fresh empty frame.
    fn take_recycled(&mut self) -> ffmpeg_next::util::frame::video::Video {
        match self.recycle_rx.try_recv() {
            Ok(f) => *f.into_buf(),
            Err(_) => ffmpeg_next::util::frame::video::Video::empty(),
        }
    }

    // Take back a frame recycled by the UI (keeping the Box for the conversion pool)
    fn take_recycled_box(&mut self) -> Option<Box<ffmpeg_next::util::frame::video::Video>> {
        match self.recycle_rx.try_recv() {
            Ok(f) => Some(f.into_buf()),
            Err(_) => None,
        }
    }

    // Deliver a frame to the UI with backpressure that **never blocks forever**.
    //
    // A blocking tx.send() is unusable: when the window moves to another
    // workspace the compositor stops sending frame callbacks, the UI thread sits
    // in its event loop and stops draining the frame channel, and once it is full
    // this thread blocks in send forever -- while events.wake(), which would wake
    // the UI, must be called by this very thread. The two wait on each other and
    // the process hangs (Hyprland's ANR dialog).
    //
    // Instead: a bounded number of try_send calls, each preceded by a wake (the
    // UI may simply be busy), then drop the frame and move on. Drops only happen
    // when the UI has not consumed for a long time, where the picture is already
    // frozen, so nothing visible is lost; in exchange this thread always returns
    // to the top of the loop to honour stop / seek.
    fn send_frame(&mut self, frame: YuvFrame) -> bool {
        const RETRIES: u32 = 20;
        const RETRY_NAP: Duration = Duration::from_millis(5);
        let mut frame = frame;
        for attempt in 0..RETRIES {
            match self.tx.try_send(Message::Frame(frame)) {
                Ok(()) => {
                    self.events.wake();
                    return true;
                }
                // This function only sends Frame, so Full can only carry Frame; the End arm is just exhaustiveness
                Err(mpsc::TrySendError::Full(Message::Frame(back))) => {
                    frame = back;
                    // The UI may be stuck in a long event: wake it and wait again
                    self.events.wake();
                    if self.shared.stop.load(Ordering::Relaxed) {
                        return false;
                    }
                    if self.shared.ctl.epoch() != self.local_epoch {
                        return false;
                    }
                    if attempt + 1 < RETRIES {
                        std::thread::sleep(RETRY_NAP);
                    }
                }
                // This function only sends Frame, so this is unreachable; for exhaustiveness only
                Err(mpsc::TrySendError::Full(Message::End)) => return false,
                // The receiver is gone: the source is finishing
                Err(mpsc::TrySendError::Disconnected(_)) => return false,
            }
        }
        // The UI has not consumed for ~100ms: drop the frame instead of wedging the decode thread
        self.shared
            .stats
            .late_dropped
            .fetch_add(1, Ordering::Relaxed);
        false
    }

    // Prepare the next target:
    // - direct display: pixel ownership moved to the UI, so target must be new;
    // - conversion path: the decoded frame is only an intermediate still held in
    //   target, and the decoder refills it next round (avcodec_receive_frame
    //   unrefs first, so the buffer is reused with no full-frame allocation); the
    //   frame recycled by the UI is the previous conversion output, returned to
    //   the pool for reuse.
    fn next_target(
        &mut self,
        target: &mut ffmpeg_next::util::frame::video::Video,
        decoded_kept: bool,
    ) {
        if decoded_kept {
            if let Some(recycled) = self.take_recycled_box() {
                Self::push_conv_dst(&mut self.conv_pool, *recycled);
            }
        } else {
            *target = self.take_recycled();
        }
    }

    // Take a reusable conversion output frame. Format and size must match the
    // target: swscale writes by the output frame's own linesize, so a mismatch
    // writes out of bounds.
    //
    // The pool matches exactly on (format, width, height) instead of discarding
    // mismatches: when sources or resolutions change, old-size frames wait for
    // the next conversion of that size instead of reallocating a full buffer.
    // The pool is bounded (see push_conv_dst), so it cannot pile up.
    fn take_conv_dst(
        pool: &mut Vec<ffmpeg_next::util::frame::video::Video>,
        format: Pixel,
        w: u32,
        h: u32,
    ) -> ffmpeg_next::util::frame::video::Video {
        if let Some(index) = pool
            .iter()
            .position(|cand| cand.format() == format && cand.width() == w && cand.height() == h)
        {
            return pool.swap_remove(index);
        }
        let mut dst = ffmpeg_next::util::frame::video::Video::empty();
        unsafe { dst.alloc(format, w, h) };
        dst
    }

    // Return a conversion output frame. Over the cap, drop the oldest: the pool
    // holds full-frame buffers and must not grow without bound when resolutions
    // flip back and forth.
    fn push_conv_dst(
        pool: &mut Vec<ffmpeg_next::util::frame::video::Video>,
        frame: ffmpeg_next::util::frame::video::Video,
    ) {
        if pool.len() >= MAX_CONV_POOL {
            pool.remove(0);
        }
        pool.push(frame);
    }

    // Local seek reset: flush the decoder, drain the channel, clear the PTS
    // fallback, set the first-frame flag, move the clock base to the target and
    // report ready (demux publishes the outcome only after moving the position).
    fn reset_for_seek(&mut self, target: Option<f64>) {
        if let Some(d) = self.decoder.as_mut() {
            d.flush();
        }
        while self.video_rx.try_recv().is_ok() {}
        // The read position moved: every packet from the old epoch is void
        self.packet_epoch_floor = self.local_epoch;
        self.last_pts = None;
        self.just_seeked = true;
        self.late_policy.reset();
        self.late_pressure = 0;
        self.set_decoder_skip(false);
        if let Some(target_sec) = target {
            self.clock.seek_to(target_sec);
        }
        self.shared.ctl.report_ready(self.local_epoch);
    }

    // While persistently late, have the decoder drop non-reference frames
    // outright, saving the "decode then drop" cost; restore once caught up.
    // skip_frame is a runtime AVCodecContext field that FFmpeg reads before
    // decoding each packet, so the decoder need not be reopened.
    fn set_decoder_skip(&mut self, skip: bool) {
        if self.decoder_skip == skip {
            return;
        }
        let Some(decoder) = self.decoder.as_mut() else {
            return;
        };
        unsafe {
            let p = decoder.as_mut_ptr();
            let discard = if skip {
                ffi::AVDiscard::AVDISCARD_NONREF
            } else {
                ffi::AVDiscard::AVDISCARD_DEFAULT
            };
            (*p).skip_frame = discard;
            // At high late pressure skip deblocking too; only while behind, restored when caught up
            (*p).skip_loop_filter = if skip {
                ffi::AVDiscard::AVDISCARD_ALL
            } else {
                ffi::AVDiscard::AVDISCARD_DEFAULT
            };
        }
        self.decoder_skip = skip;
    }

    // Process one decoded frame: pause gate -> PTS -> clock alignment -> sync
    // sleep -> 420P conversion if needed -> zero-copy handoff to the UI. target
    // is the decoder's output frame; on success its ownership moves into the
    // YuvFrame (zero-copy) and a new target is installed.
    fn process_frame(&mut self, target: &mut ffmpeg_next::util::frame::video::Video) {
        // Source is shutting down: skip this frame
        if self.shared.stop.load(Ordering::Relaxed) {
            return;
        }
        self.shared.stats.decoded.fetch_add(1, Ordering::Relaxed);
        // Pause gate: the first frame after a reset skips it (so the seek result
        // shows immediately). A seek notifies, and on waking the epoch change
        // discards this frame; the main loop then performs the reset (still paused).
        if !self.just_seeked {
            // Check for a seek before waiting so a seek returns at once; the
            // periodic re-check covers a notify that fires just before the wait.
            match self.shared.paused.wait_while_paused_for(|| {
                self.shared.stop.load(Ordering::Relaxed)
                    || self.shared.ctl.epoch() != self.local_epoch
            }) {
                PauseWait::Interrupted => return, // seek/teardown interrupted the pause: drop this frame
                PauseWait::Resumed(duration) => self.clock.add_pause_duration(duration),
                PauseWait::NotPaused => {}
            }
        }

        // Fall back to best_effort_timestamp when PTS is missing; otherwise step monotonically from the last frame
        let pts = target
            .pts()
            .or_else(|| target.timestamp())
            .unwrap_or_else(|| self.last_pts.map(|p| p + 1).unwrap_or(0));
        self.last_pts = Some(pts);
        // A bad time_base (zero denominator) is treated as 1s units to avoid a
        // division by zero. Container PTS is absolute (TS/HLS often start at
        // ~1.4s), so the origin must be subtracted, or the first frame waits for
        // start_time and the end never arrives.
        let raw_pts_sec = if let Some(tb) = self.time_base {
            if tb.denominator() > 0 {
                pts as f64 * tb.numerator() as f64 / tb.denominator() as f64
            } else {
                pts as f64
            }
        } else {
            pts as f64
        };
        let video_pts_sec = raw_pts_sec - self.timeline_origin;

        // First frame after a reset: align the clock to its pts, fixing the gap between the keyframe and the request
        if self.just_seeked {
            self.clock.rebase(video_pts_sec);
            self.just_seeked = false;
        }
        // Without audio the clock is the wall clock, running since the session
        // started: open/probe time makes the first frame look late and get
        // dropped (a single-frame image would be black). Align once on frame one.
        if self.first_frame {
            self.first_frame = false;
            if !self.has_audio {
                self.clock.rebase(video_pts_sec);
            }
        }

        let audio_time_sec = self.clock.get_time_sec();
        let diff = video_pts_sec - audio_time_sec;
        // Hybrid sleep: far from the PTS, sleep in long slices (<=50ms so seeks
        // are served); the last ~3ms approaches in 250us steps, removing the
        // periodic micro-stutter from timer overshoot (1ms granularity was
        // measured to increase late frames).
        if diff > 0.005 {
            self.late_policy.on_time();
            self.late_pressure = self.late_pressure.saturating_sub(1);
            if self.late_pressure == 0 {
                self.set_decoder_skip(false);
            }
            let mut last_now = f64::NEG_INFINITY;
            // The last ~1ms spins: each iteration is an atomic read plus a clock
            // read, yielding occasionally so an abnormal path does not busy-wait.
            let mut spins = 0u32;
            loop {
                // shutdown only sets stop, bumping no epoch and waking no
                // thread::sleep. Waiting here for the PTS would time out
                // join_bounded(3s), the main thread would exit first and the
                // background FFmpeg/CUDA cleanup would crash (race PLAN C6).
                if self.shared.stop.load(Ordering::Relaxed) {
                    return;
                }
                // A new seek while waiting abandons this frame at once: the audio
                // thread's reset rewinds the clock (samples cleared), and without
                // this check the loop spins forever, the seek barrier never
                // completes and everything deadlocks.
                if self.shared.ctl.epoch() != self.local_epoch {
                    return;
                }
                let now = self.clock.get_time_sec();
                if now >= video_pts_sec {
                    break;
                }
                // Audio has ended (or its thread exited abnormally): the sample
                // count no longer advances. The clock has taken over the wall
                // clock (see MasterClock::get_time_sec), so time and pacing keep
                // going -- do not exit here unconditionally, or the remaining
                // frames burst out at decode speed and the tail fast-forwards.
                // Only give up when the clock truly stops advancing (the abnormal
                // path failed to take over), or we wait for a time that never
                // comes and the source wedges.
                if self.has_audio && self.shared.audio_state.is_finished() && now <= last_now {
                    break;
                }
                last_now = now;
                let remain = video_pts_sec - now;
                if remain > 0.008 {
                    // Far from the PTS: long sleeps, <=50ms each so seeks are served
                    std::thread::sleep(Duration::from_secs_f64((remain - 0.003).min(0.050)));
                } else if remain > 0.001 {
                    // Approaching the PTS: one sleep down to ~1ms. This used to be
                    // a dozen 250us sleeps, each paying a timer wake (measured
                    // 50-100us overshoot), ~720 per second at 60fps; one sleep
                    // leaves only the spin phase.
                    std::thread::sleep(Duration::from_secs_f64(remain - 0.001));
                } else {
                    // Last ~1ms: spin. The sleep timer granularity is coarser than
                    // the remaining time, so sleeping only overshoots; spinning
                    // makes no syscall and its accuracy depends only on reading
                    // the clock. Yield every 1024 rounds in case the clock stalls.
                    spins = spins.wrapping_add(1);
                    if spins & 0x3ff == 0 {
                        std::thread::yield_now();
                    } else {
                        std::hint::spin_loop();
                    }
                }
            }
        } else if diff < -0.050 {
            // Late: drop for small/short lag; a persistent serious lag triggers a
            // catch-up seek; if that fails, show late frames so the picture never
            // freezes (see LateFramePolicy).
            let action = self.late_policy.on_late(-diff, Instant::now());
            self.late_pressure = (self.late_pressure + 1).min(1000);
            if self.late_pressure >= 6 {
                self.set_decoder_skip(true);
            }
            match action {
                LateAction::Drop => {
                    self.shared
                        .stats
                        .late_dropped
                        .fetch_add(1, Ordering::Relaxed);
                    return;
                }
                LateAction::CatchUp if self.shared.ctl.seekable() => {
                    let seek_target = self.clock.get_time_sec();
                    self.shared.ctl.request(seek_target);
                    // If paused, wake the decode thread to handle the new seek
                    self.shared.paused.wake();
                    self.shared.stats.catchups.fetch_add(1, Ordering::Relaxed);
                    return;
                }
                // Unseekable sources (yt-dlp pipes) cannot catch up: treat as
                // Display and show late frames so the picture never freezes.
                LateAction::CatchUp | LateAction::Display => {}
            }
        } else {
            self.late_policy.on_time();
        }

        // Zero-sized frames (some streams emit them during init) have no plane
        // data: target.data(n) can be a null pointer and slicing is UB, so skip
        // the frame. Check before any DMA-BUF mapping/download so it is not
        // mistaken for an unsupported format.
        if target.width() == 0 || target.height() == 0 {
            return;
        }

        // The decoder declared hardware but produced a software format: the driver/backend is not actually usable
        if self.hw_kind.is_some()
            && !matches!(target.format(), Pixel::VAAPI | Pixel::CUDA)
            && !self.hw_fallback_logged
        {
            self.hw_fallback_logged = true;
            // Feed format selection: this codec "claims support but cannot
            // decode" here, so exclude it when opening yt-dlp sources next time
            // instead of picking it and falling back again. This is the only
            // evidence covering profile-level differences (see the hwdecode module).
            if let Some(decoder) = self.decoder.as_ref() {
                crate::playback::hwdecode::record_fallback(decoder.id());
            }
        }

        // Download VAAPI/CUDA frames into system memory and feed the existing
        // 8/10-bit pipeline (one full-frame copy). Terminal frontends have no EGL
        // import path, so DMA-BUF zero-copy is not an option.
        if matches!(target.format(), Pixel::VAAPI | Pixel::CUDA) {
            if !self.hw_download_logged {
                self.hw_download_logged = true;
            }
            // Prefer a software buffer recycled by the UI, avoiding a download target allocation per frame
            let mut sw = self.take_recycled();
            if download_hw_frame(target, &mut sw) {
                *target = sw;
            } else {
                *target = self.take_recycled();
                return;
            }
        }

        // HDR (PQ/HLG) is tone-mapped to SDR BT.709 by the filter graph; the rest
        // keeps its YUV sampling and bit depth for the frontend's swscale. Only
        // unsupported pixel formats or negative strides are converted to 420P.
        let is_hdr = Tonemapper::is_hdr(target);
        let ready_planar = is_planar_format(target.format())
            && linesize(target, 0) > 0
            && linesize(target, 1) > 0
            && linesize(target, 2) > 0;
        // Common formats after a hardware download: NV12 (8-bit) / P010 (10-bit), two planes
        let ready_nv12 =
            target.format() == Pixel::NV12 && linesize(target, 0) > 0 && linesize(target, 1) > 0;
        let ready_p010 =
            target.format() == Pixel::P010LE && linesize(target, 0) > 0 && linesize(target, 1) > 0;
        // A directly displayed format hands pixel ownership downstream (moved
        // out); a converted one only borrows it -- the frame stays in target and
        // the decoder refills it next round (avcodec_receive_frame unrefs first,
        // reusing the buffer), so steady state allocates no full frame.
        let take_owned = |target: &mut ffmpeg_next::util::frame::video::Video| {
            std::mem::replace(target, ffmpeg_next::util::frame::video::Video::empty())
        };
        let converted: Option<Box<ffmpeg_next::util::frame::video::Video>> =
            if is_hdr && self.force_cpu_tonemap {
                self.tonemapper
                    .convert(target, self.time_base)
                    .map(Box::new)
            } else if is_hdr {
                if ready_p010 || ready_planar || ready_nv12 {
                    Some(Box::new(take_owned(target)))
                } else if let Some(b) = self.scale_to_420p10(target) {
                    Some(b)
                } else {
                    // 10-bit conversion failed: fall back to the CPU tone map (correct colours, slower)
                    self.tonemapper
                        .convert(target, self.time_base)
                        .map(Box::new)
                }
            } else if ready_p010 || ready_nv12 || ready_planar {
                Some(Box::new(take_owned(target)))
            } else {
                self.scale_to_420p(target)
            };
        // On the conversion path the decoded frame was not moved out and stays in target for reuse
        let decoded_kept = !unsafe { target.is_empty() };
        let Some(buf) = converted else {
            // A conversion failure only skips this frame; the decode thread must not die and freeze playback
            self.next_target(target, decoded_kept);
            return;
        };
        let frame_data = YuvFrame::new(buf, video_pts_sec, self.local_epoch);

        // Delivery with backpressure but no infinite blocking (see send_frame):
        // drop frames when the UI is idle for long, so the thread always returns
        // to the top to honour stop / seek.
        let sent = self.send_frame(frame_data);
        // Prepare the next target (new frame for direct display, reuse the
        // decoded frame on the conversion path, recycle frames into the pool).
        self.next_target(target, decoded_kept);
        if sent {
            self.shared.stats.displayed.fetch_add(1, Ordering::Relaxed);
        }
    }

    // HDR/10-bit: convert any format to YUV420P10LE, keeping 10 bits for the GPU
    // tone map. Cached separately from scale_to_420p so 8-bit and 10-bit outputs
    // do not evict each other's converter.
    fn scale_to_420p10(
        &mut self,
        src: &ffmpeg_next::util::frame::video::Video,
    ) -> Option<Box<ffmpeg_next::util::frame::video::Video>> {
        let key = (src.format(), src.width(), src.height());
        if self.scaler10.as_ref().is_none_or(|(_, k)| *k != key) {
            match ScaleContext::get(
                key.0,
                key.1,
                key.2,
                Pixel::YUV420P10LE,
                key.1,
                key.2,
                ScaleFlags::BILINEAR,
            ) {
                Ok(ctx) => self.scaler10 = Some((ctx, key)),
                Err(_) => {
                    return None;
                }
            }
        }
        let mut dst = Self::take_conv_dst(&mut self.conv_pool, Pixel::YUV420P10LE, key.1, key.2);
        // Just guaranteed Some above (cache hit or fresh creation); failures returned early
        let (ctx, _) = self.scaler10.as_mut()?;
        if ctx.run(src, &mut dst).is_err() {
            // A format/size change that keeps failing conversions would freeze the
            // picture with zero stats: count it and log once so it can be found.
            self.shared
                .stats
                .decode_errors
                .fetch_add(1, Ordering::Relaxed);
            return None;
        }
        Some(Box::new(dst))
    }

    // Use swscale to convert any input (any pixel format / negative stride) to
    // 420P with positive strides. The scaler is cached per (format, width,
    // height) and rebuilt on change. None means the conversion failed.
    fn scale_to_420p(
        &mut self,
        src: &ffmpeg_next::util::frame::video::Video,
    ) -> Option<Box<ffmpeg_next::util::frame::video::Video>> {
        let key = (src.format(), src.width(), src.height());
        if self.scaler.as_ref().is_none_or(|(_, k)| *k != key) {
            match ScaleContext::get(
                key.0,
                key.1,
                key.2,
                Pixel::YUV420P,
                key.1,
                key.2,
                ScaleFlags::BILINEAR,
            ) {
                Ok(ctx) => self.scaler = Some((ctx, key)),
                Err(_) => {
                    return None;
                }
            }
        }
        // The output frame comes from the pool: ownership goes downstream
        // (zero-copy), so it cannot be reused in place and only comes back when
        // the UI recycles it. Only a few non-420P / negative-stride streams take
        // this path.
        let mut dst = Self::take_conv_dst(&mut self.conv_pool, Pixel::YUV420P, key.1, key.2);
        // Just guaranteed Some above (cache hit or fresh creation); failures returned early
        let (ctx, _) = self.scaler.as_mut()?;
        if ctx.run(src, &mut dst).is_err() {
            self.shared
                .stats
                .decode_errors
                .fetch_add(1, Ordering::Relaxed);
            return None;
        }
        Some(Box::new(dst))
    }

    // After video ends, wait for audio to finish so its tail is not cut off;
    // park on the condition variable and let the audio thread wake us, avoiding
    // busy polling. Seeks are still served while waiting: if demux sends packets
    // again, drain them (the decode loop is over).
    fn wait_audio_done(&mut self) -> Result<()> {
        // The decode loop is over: accepting a seek now would make demux move the
        // read position and resend packets, but both threads only drop packets in
        // their teardown loops, leaving the user with a playhead stuck at the end
        // that ignores arrow keys. Disable seek explicitly so the UI ignores it.
        self.shared.ctl.set_seekable(false);
        let (done_lock, done_cond) = &*self.shared.done_cond;
        // Poison recovery: a panicking audio thread was already marked finished by ExitGuard
        let mut done_guard = done_lock.lock().unwrap_or_else(|e| e.into_inner());
        // A fixed 5s timeout is wrong: when video is shorter it truncates a
        // legitimate long audio tail, and pausing at the end (the ring not
        // draining) would misjudge. Use a no-progress watchdog instead:
        // - sample count advances -> normal end, refresh the timer;
        // - paused -> samples naturally stop; not a lost thread;
        // - audio output failed -> finish immediately (the ring will not drain);
        // - 5s with no progress at all -> the audio thread is silently gone.
        // A panic/init failure enters Failed and the wait ends below.
        const STALL_TIMEOUT: Duration = Duration::from_secs(5);
        let mut last_samples = self.clock.audio_samples();
        let mut last_progress = Instant::now();
        while !self.shared.audio_state.is_finished() {
            if self.shared.stop.load(Ordering::Relaxed) {
                break;
            }
            if let Some(decision) = self.shared.ctl.snapshot_decision(self.local_epoch) {
                self.local_epoch = decision.epoch;
                while self.video_rx.try_recv().is_ok() {}
                self.shared.ctl.report_ready(decision.epoch);
                // After a seek audio may restart, so restart the timer
                last_samples = self.clock.audio_samples();
                last_progress = Instant::now();
                continue;
            }
            if self.shared.audio_state.is_failed() {
                break;
            }
            let paused = self.shared.paused.is_paused();
            let samples = self.clock.audio_samples();
            if samples != last_samples {
                last_samples = samples;
                last_progress = Instant::now();
            } else if paused {
                // Samples not advancing while paused is expected, not a hang; restart the timer on resume
                last_progress = Instant::now();
            } else if last_progress.elapsed() >= STALL_TIMEOUT {
                break;
            }
            done_guard = done_cond
                .wait_timeout(done_guard, Duration::from_millis(50))
                .unwrap_or_else(|e| e.into_inner())
                .0;
        }
        drop(done_guard);
        if self.tx.send(Message::End).is_ok() {
            self.events.wake();
        }
        Ok(())
    }

    // Lingering: the source is ending but demux may still be alive (a user seek
    // resends packets). Keep the ready barrier from hanging and drop late packets;
    // demux exit (channel closed) ends this.
    fn linger(&mut self) -> Result<()> {
        loop {
            if self.shared.stop.load(Ordering::Relaxed) {
                break;
            }
            if let Some(decision) = self.shared.ctl.snapshot_decision(self.local_epoch) {
                self.local_epoch = decision.epoch;
                while self.video_rx.try_recv().is_ok() {}
                self.shared.ctl.report_ready(decision.epoch);
                continue;
            }
            match self.video_rx.recv_timeout(Duration::from_millis(100)) {
                Ok(_p) => {} // a packet resent after a seek: the decode loop is over, drop it
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
                Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
            }
        }
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum HwKind {
    Cuda,
    Vaapi,
}

impl HwKind {
    fn name(self) -> &'static str {
        match self {
            HwKind::Cuda => "CUDA/NVDEC",
            HwKind::Vaapi => "VAAPI",
        }
    }

    fn device_type(self) -> ffi::AVHWDeviceType {
        match self {
            HwKind::Cuda => ffi::AVHWDeviceType::AV_HWDEVICE_TYPE_CUDA,
            HwKind::Vaapi => ffi::AVHWDeviceType::AV_HWDEVICE_TYPE_VAAPI,
        }
    }

    fn get_format(
        self,
    ) -> unsafe extern "C" fn(
        *mut ffi::AVCodecContext,
        *const ffi::AVPixelFormat,
    ) -> ffi::AVPixelFormat {
        match self {
            HwKind::Cuda => get_format_cuda,
            HwKind::Vaapi => get_format_vaapi,
        }
    }
}

// AUV_HWACCEL: auto (default) = VAAPI -> CUDA/NVDEC; cuda/nvdec, vaapi, 0/none/off.
// Hybrid laptops prefer the iGPU's VAAPI: decoded frames are downloaded to memory
// for the iGPU GL renderer anyway, so using Intel avoids waking the dGPU and
// saves power/heat; pass cuda explicitly to use the dGPU. An explicit cuda still
// tries VAAPI when NVDEC is unavailable or cannot decode the stream.
fn hwaccel_candidates() -> Vec<HwKind> {
    match std::env::var("AUV_HWACCEL").as_deref() {
        Ok("0") | Ok("none") | Ok("off") => Vec::new(),
        Ok("cuda") | Ok("nvdec") => vec![HwKind::Cuda, HwKind::Vaapi],
        Ok("vaapi") => vec![HwKind::Vaapi],
        Ok("auto") | Err(_) => vec![HwKind::Vaapi, HwKind::Cuda],
        Ok(_) => vec![HwKind::Vaapi, HwKind::Cuda],
    }
}

// CUDA/NVDEC capability pre-check result
enum CuvidCapability {
    // The cuvid decoder opens: NVDEC supports this codec/chroma/bit depth
    Supported,
    // FFmpeg has the cuvid decoder but it fails to open (NVDEC unavailable or unsupported format)
    Unsupported,
    // No matching cuvid decoder (FFmpeg built without NVDEC) or parameter
    // conversion failed: no verdict, let the generic CUDA hwaccel try.
    Unknown,
}

// Probe capabilities by opening FFmpeg's *_cuvid decoder on the same stream.
// cuvid init calls cuvidGetDecoderCaps; without NVDEC avcodec_open2 fails
// immediately instead of degrading on the first frame.
fn cuvid_capability(params: &codec::parameters::Parameters) -> CuvidCapability {
    let Some(name) = cuvid_decoder_name(params.id()) else {
        return CuvidCapability::Unknown;
    };
    let Some(codec) = codec::decoder::find_by_name(name) else {
        return CuvidCapability::Unknown;
    };
    let mut ctx = codec::context::Context::new_with_codec(codec);
    unsafe {
        let ret = ffi::avcodec_parameters_to_context(ctx.as_mut_ptr(), params.as_ptr());
        if ret < 0 {
            return CuvidCapability::Unknown;
        }
    }
    match ctx.decoder().video() {
        Ok(_) => CuvidCapability::Supported,
        Err(_) => CuvidCapability::Unsupported,
    }
}

// AVCodecID -> dedicated cuvid decoder name (mpeg1/2 differ from the codec name and need explicit mapping)
fn cuvid_decoder_name(id: codec::Id) -> Option<&'static str> {
    Some(match id {
        codec::Id::H264 => "h264_cuvid",
        codec::Id::HEVC => "hevc_cuvid",
        codec::Id::AV1 => "av1_cuvid",
        codec::Id::VP8 => "vp8_cuvid",
        codec::Id::VP9 => "vp9_cuvid",
        codec::Id::MPEG1VIDEO => "mpeg1_cuvid",
        codec::Id::MPEG2VIDEO => "mpeg2_cuvid",
        codec::Id::MPEG4 => "mpeg4_cuvid",
        codec::Id::VC1 => "vc1_cuvid",
        codec::Id::MJPEG => "mjpeg_cuvid",
        _ => return None,
    })
}

unsafe fn get_format_prefer(
    fmts: *const ffi::AVPixelFormat,
    want: ffi::AVPixelFormat,
) -> ffi::AVPixelFormat {
    unsafe {
        let mut p = fmts;
        while !p.is_null() && *p != ffi::AVPixelFormat::AV_PIX_FMT_NONE {
            if *p == want {
                return *p;
            }
            p = p.add(1);
        }
        if fmts.is_null() {
            ffi::AVPixelFormat::AV_PIX_FMT_NONE
        } else {
            *fmts
        }
    }
}

// Pick the hardware pixel format when offered, otherwise fall back to the first format the decoder lists
unsafe extern "C" fn get_format_vaapi(
    _ctx: *mut ffi::AVCodecContext,
    fmts: *const ffi::AVPixelFormat,
) -> ffi::AVPixelFormat {
    unsafe { get_format_prefer(fmts, ffi::AVPixelFormat::AV_PIX_FMT_VAAPI) }
}

unsafe extern "C" fn get_format_cuda(
    _ctx: *mut ffi::AVCodecContext,
    fmts: *const ffi::AVPixelFormat,
) -> ffi::AVPixelFormat {
    unsafe { get_format_prefer(fmts, ffi::AVPixelFormat::AV_PIX_FMT_CUDA) }
}

// Download a VAAPI/CUDA hardware frame into system memory (usually NV12/P010)
// and copy PTS/colour metadata. dst prefers a software frame recycled by the UI:
// on a format/size match the transfer reuses its buffer instead of allocating;
// otherwise unref it and let FFmpeg allocate.
fn download_hw_frame(
    hw: &ffmpeg_next::util::frame::video::Video,
    dst: &mut ffmpeg_next::util::frame::video::Video,
) -> bool {
    unsafe {
        let mut ret = ffi::av_hwframe_transfer_data(dst.as_mut_ptr(), hw.as_ptr(), 0);
        if ret < 0 {
            ffi::av_frame_unref(dst.as_mut_ptr());
            ret = ffi::av_hwframe_transfer_data(dst.as_mut_ptr(), hw.as_ptr(), 0);
        }
        if ret < 0 {
            return false;
        }
        ffi::av_frame_copy_props(dst.as_mut_ptr(), hw.as_ptr());
        dst.set_width(hw.width());
        dst.set_height(hw.height());
    }
    true
}

// HDR -> SDR converter:
//   zscale(PQ/HLG + BT.2020 -> linear) -> tonemap(hable) -> zscale(-> BT.709) -> yuv420p
// Output is always BT.709 limited YUV420P for the existing render/screenshot paths
// (which only understand SDR). The graph is cached per input (format, size,
// colour info) and rebuilt on change; any failure returns None and the caller
// falls back to plain conversion, so HDR trouble never blocks playback.
struct Tonemapper {
    cached: Option<(filter::Graph, TonemapKey)>,
}

// Input signature of the filter graph (rebuild only when it changes)
#[derive(PartialEq)]
struct TonemapKey {
    format: Pixel,
    width: u32,
    height: u32,
    space: Space,
    primaries: Primaries,
    transfer: TransferCharacteristic,
    range: Range,
    time_base: (i32, i32),
}

impl Tonemapper {
    fn new() -> Self {
        Self { cached: None }
    }

    // Only PQ (SMPTE2084) / HLG (ARIB_STD_B67) need tone mapping; SDR (BT.709
    // and friends) keeps the zero-copy/swscale path.
    fn is_hdr(frame: &ffmpeg_next::util::frame::video::Video) -> bool {
        matches!(
            frame.color_transfer_characteristic(),
            TransferCharacteristic::SMPTE2084 | TransferCharacteristic::ARIB_STD_B67
        )
    }

    fn convert(
        &mut self,
        frame: &ffmpeg_next::util::frame::video::Video,
        time_base: Option<ffmpeg_next::Rational>,
    ) -> Option<ffmpeg_next::util::frame::video::Video> {
        let tb = match time_base {
            Some(tb) if tb.numerator() > 0 && tb.denominator() > 0 => {
                (tb.numerator(), tb.denominator())
            }
            _ => (1, 1_000_000),
        };
        let key = TonemapKey {
            format: frame.format(),
            width: frame.width(),
            height: frame.height(),
            space: frame.color_space(),
            primaries: frame.color_primaries(),
            transfer: frame.color_transfer_characteristic(),
            range: frame.color_range(),
            time_base: tb,
        };
        if self.cached.as_ref().map(|(_, k)| k) != Some(&key) {
            match Self::build(&key) {
                Ok(g) => self.cached = Some((g, key)),
                Err(_) => {
                    return None;
                }
            }
        }
        let (graph, _) = self.cached.as_mut()?;
        // 1:1 filter chain: pushing one frame lets the sink produce one immediately
        graph.get("in")?.source().add(frame).ok()?;
        let mut dst = ffmpeg_next::util::frame::video::Video::empty();
        graph.get("out")?.sink().frame(&mut dst).ok()?;
        Some(dst)
    }

    fn build(key: &TonemapKey) -> std::result::Result<filter::Graph, ffmpeg_next::Error> {
        let args = format!(
            "video_size={}x{}:pix_fmt={}:time_base={}/{}:pixel_aspect=1/1",
            key.width,
            key.height,
            ffi::AVPixelFormat::from(key.format) as i32,
            key.time_base.0,
            key.time_base.1,
        );
        // Feed zscale FFmpeg's canonical names (smpte2084 / bt2020nc / tv);
        // missing ones default to common HDR values (PQ + BT.2020 + limited).
        let named = |o: Option<&str>, default: &str| o.unwrap_or(default).to_string();
        let chain = format!(
            "zscale=tin={tin}:min={m}:pin={p}:rin={r}:t=linear:npl=100,\
             format=gbrpf32le,\
             zscale=pin={p}:p=bt709,\
             tonemap=tonemap=hable:desat=0,\
             zscale=t=bt709:m=bt709:r=tv,\
             format=yuv420p",
            tin = named(key.transfer.name(), "smpte2084"),
            m = named(key.space.name(), "bt2020nc"),
            p = named(key.primaries.name(), "bt2020"),
            r = named(key.range.name(), "tv"),
        );
        let buffer = filter::find("buffer").ok_or(ffmpeg_next::Error::FilterNotFound)?;
        let buffersink = filter::find("buffersink").ok_or(ffmpeg_next::Error::FilterNotFound)?;
        let mut graph = filter::Graph::new();
        graph.add(&buffer, "in", &args)?;
        graph.add(&buffersink, "out", "")?;
        graph.output("in", 0)?.input("out", 0)?.parse(&chain)?;
        graph.validate()?;
        Ok(graph)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // Conversion output pool: format and size must match to reuse.
    // A size mismatch must never become an output buffer -- swscale writes by the
    // output frame's own linesize, so a mismatch writes out of bounds (heap
    // corruption). Mismatched frames stay in the pool for the next conversion of
    // that size instead of being dropped (saving full-frame reallocations when
    // sources or resolutions change).
    #[test]
    fn conv_dst_pool_matches_format_and_size() {
        let mut pool: Vec<ffmpeg_next::util::frame::video::Video> = Vec::new();
        // Put a different-size frame in the pool
        let mut wrong = ffmpeg_next::util::frame::video::Video::empty();
        unsafe { wrong.alloc(Pixel::YUV420P, 32, 32) };
        pool.push(wrong);

        // Request a 64x48 output: no match -> allocate one; the 32x32 frame stays
        let dst = VideoThread::take_conv_dst(&mut pool, Pixel::YUV420P, 64, 48);
        assert_eq!(pool.len(), 1, "不匹配的帧必须留在池里，不能当输出用");
        assert_eq!((pool[0].width(), pool[0].height()), (32, 32));
        assert_eq!(dst.format(), Pixel::YUV420P);
        assert_eq!((dst.width(), dst.height()), (64, 48));
        assert!(linesize(&dst, 0) > 0, "输出帧必须已分配缓冲");

        // Request the same size again: still no match -> allocate
        let dst2 = VideoThread::take_conv_dst(&mut pool, Pixel::YUV420P, 64, 48);
        assert_eq!((dst2.width(), dst2.height()), (64, 48));

        // Size and format match -> reuse the pooled frame (the same AVFrame)
        let mut pool2: Vec<ffmpeg_next::util::frame::video::Video> = Vec::new();
        let mut ok = ffmpeg_next::util::frame::video::Video::empty();
        unsafe { ok.alloc(Pixel::YUV420P, 64, 48) };
        let ok_ptr = unsafe { ok.as_ptr() };
        pool2.push(ok);
        let reused = VideoThread::take_conv_dst(&mut pool2, Pixel::YUV420P, 64, 48);
        assert!(pool2.is_empty());
        assert_eq!(
            unsafe { reused.as_ptr() },
            ok_ptr,
            "尺寸匹配时必须复用池里的帧"
        );
    }

    // A format mismatch is just as bad: a 10-bit output cannot use an 8-bit buffer
    #[test]
    fn conv_dst_pool_keeps_frames_of_other_formats() {
        let mut pool: Vec<ffmpeg_next::util::frame::video::Video> = Vec::new();
        let mut eight = ffmpeg_next::util::frame::video::Video::empty();
        unsafe { eight.alloc(Pixel::YUV420P, 64, 48) };
        pool.push(eight);

        let ten = VideoThread::take_conv_dst(&mut pool, Pixel::YUV420P10LE, 64, 48);
        assert_eq!(ten.format(), Pixel::YUV420P10LE);
        assert_eq!(pool.len(), 1, "8bit 帧不能当 10bit 输出缓冲");
        assert_eq!(pool[0].format(), Pixel::YUV420P);
    }

    // The pool is capped: overflow drops the oldest so full-frame buffers cannot pile up
    #[test]
    fn conv_dst_pool_is_bounded() {
        let mut pool: Vec<ffmpeg_next::util::frame::video::Video> = Vec::new();
        for i in 0..MAX_CONV_POOL + 3 {
            let mut frame = ffmpeg_next::util::frame::video::Video::empty();
            unsafe { frame.alloc(Pixel::YUV420P, 16 + i as u32, 16) };
            VideoThread::push_conv_dst(&mut pool, frame);
        }
        assert_eq!(pool.len(), MAX_CONV_POOL);
        // The oldest (smallest width) was dropped
        assert_eq!(pool[0].width(), 16 + 3);
    }

    // Run real HDR tone mapping: build a PQ/BT.2020 10-bit frame and expect the
    // same size as SDR YUV420P after the graph. Needs ffmpeg's zscale/tonemap
    // filters; skip when missing (not a failure).
    #[test]
    fn tonemap_hdr_frame_to_420p() {
        if filter::find("zscale").is_none() || filter::find("tonemap").is_none() {
            eprintln!("zscale/tonemap unavailable, skipping");
            return;
        }
        let _ = ffmpeg_next::init();

        let mut frame = ffmpeg_next::util::frame::video::Video::new(Pixel::YUV420P10LE, 64, 48);
        frame.set_color_space(Space::BT2020NCL);
        frame.set_color_primaries(Primaries::BT2020);
        frame.set_color_transfer_characteristic(TransferCharacteristic::SMPTE2084);
        frame.set_color_range(Range::MPEG);
        frame.set_pts(Some(0));
        for plane in 0..3 {
            let buf = frame.data_mut(plane);
            for (i, b) in buf.iter_mut().enumerate() {
                *b = (i % 200) as u8;
            }
        }

        let mut tm = Tonemapper::new();
        let out = tm
            .convert(&frame, Some(ffmpeg_next::Rational::new(1, 30)))
            .expect("HDR frame should be tone mapped");
        assert_eq!(out.format(), Pixel::YUV420P);
        assert_eq!((out.width(), out.height()), (64, 48));
    }

    // cuvid decoder name mapping for the NVDEC pre-check: cover common codecs
    #[test]
    fn cuvid_names_cover_common_codecs() {
        assert_eq!(cuvid_decoder_name(codec::Id::H264), Some("h264_cuvid"));
        assert_eq!(cuvid_decoder_name(codec::Id::HEVC), Some("hevc_cuvid"));
        // mpeg1/2 cuvid names differ from the codec name; string concatenation would not work
        assert_eq!(
            cuvid_decoder_name(codec::Id::MPEG2VIDEO),
            Some("mpeg2_cuvid")
        );
        assert_eq!(cuvid_decoder_name(codec::Id::VP9), Some("vp9_cuvid"));
        // Codecs without a cuvid decoder return None (no verdict; the generic hwaccel tries)
        assert_eq!(cuvid_decoder_name(codec::Id::FLV1), None);
    }

    // Late policy: drop -> catch up after 30 late frames (3s cooldown) -> after
    // 3 failed catch-ups switch to displaying late frames. The key is that
    // "drop forever" must always end, or the picture freezes for good.
    #[test]
    fn late_policy_never_drops_forever() {
        let mut p = LateFramePolicy::new();
        let t0 = Instant::now();
        for _ in 0..29 {
            assert!(matches!(p.on_late(0.6, t0), LateAction::Drop));
        }
        assert!(matches!(p.on_late(0.6, t0), LateAction::CatchUp));

        // Keep dropping during the cooldown; do not request another catch-up
        for _ in 0..30 {
            assert!(matches!(p.on_late(0.6, t0), LateAction::Drop));
        }
        let t1 = t0 + Duration::from_secs(4);
        assert!(matches!(p.on_late(0.6, t1), LateAction::CatchUp));

        for _ in 0..30 {
            assert!(matches!(p.on_late(0.6, t1), LateAction::Drop));
        }
        let t2 = t1 + Duration::from_secs(4);
        assert!(matches!(p.on_late(0.6, t2), LateAction::CatchUp));

        for _ in 0..30 {
            assert!(matches!(p.on_late(0.6, t2), LateAction::Drop));
        }
        let t3 = t2 + Duration::from_secs(4);
        assert!(
            matches!(p.on_late(0.6, t3), LateAction::Display),
            "3 次追帧后必须放弃丢帧"
        );
        assert!(matches!(p.on_late(0.6, t3), LateAction::Display));

        // Reset after a seek (the new decode position may be back to normal)
        p.reset();
        assert!(matches!(p.on_late(0.6, t3), LateAction::Drop));
    }
}
