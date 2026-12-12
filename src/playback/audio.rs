use crate::error::{Error, Result};
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use ffmpeg_next::{channel_layout::ChannelLayout, codec, software::resampling};
use ringbuf::{
    HeapProd, HeapRb,
    traits::{Consumer, Observer, Producer, Split},
};
use std::{
    sync::{
        Arc, Condvar, Mutex,
        atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering},
        mpsc::Receiver,
    },
    time::{Duration, Instant},
};

use crate::playback::{
    clock::SampleCounter,
    demux::{
        InputFeed, SeekCtl, SeekOutcome, TimedPacket, feed_tick, is_backpressure, note_decode_error,
    },
    source::{AudioStatus, SourceShared, SourceStats},
};

// Probe the default output device. The config strategy (F32 / default rate and
// channels / larger buffer) is described in prepare_audio_config.
pub fn detect_output() -> crate::playback::AudioOutput {
    let host = cpal::default_host();
    let device = host.default_output_device();
    let (sample_rate, channels, config) = match device.as_ref().and_then(prepare_audio_config) {
        Some(cfg) => (cfg.sample_rate, cfg.channels as u32, Some(cfg)),
        None => (0, 0, None),
    };
    crate::playback::AudioOutput {
        device,
        sample_rate,
        channels,
        config,
    }
}

// Ring-buffer "space available" notification: the callback only notifies (no
// lock needed) and the producer waits with a timeout only when the ring is full,
// instead of polling every 1ms.
pub struct AudioSpace {
    lock: Mutex<()>,
    cond: Condvar,
}

impl AudioSpace {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            lock: Mutex::new(()),
            cond: Condvar::new(),
        })
    }
}

// Audio decode thread: takes packets from the demux channel, decodes, resamples
// and feeds the ring buffer. Decoding is separate from video, so the video
// thread sleeping for sync no longer blocks audio and the buffer cannot underrun
// into a silent gap. On seek: flush the decoder, drain the channel, let the cpal
// callback clear the ring, rebuild the resampler to drop stale samples, reset
// the sample counter (the clock base) and report ready; demux moves the read
// position only after every decode thread is ready. After the tail is played the
// thread stays alive to serve seeks until the demux channel closes.
pub fn spawn_audio_thread(ctx: AudioThreadCtx) -> std::thread::JoinHandle<()> {
    // Exit guard: Drop runs on normal exit, on Err and on panic unwind:
    //  - mark finished and notify, releasing the video thread's wait_audio_done
    //    (otherwise it waits a full 5s);
    //  - mark failed on abnormal exit so the clock falls back to the wall clock.
    //    Otherwise the sample count stops advancing and the video thread's sync
    //    loop spins forever (the picture freezes on its first frame).
    struct ExitGuard {
        audio_state: Arc<AudioStatus>,
        done_cond: Arc<(Mutex<()>, Condvar)>,
        ctl: Arc<SeekCtl>,
        normal: bool,
    }
    impl Drop for ExitGuard {
        fn drop(&mut self) {
            if !self.normal {
                self.audio_state.mark_failed();
                // This thread will not report_ready again: remove it from the
                // seek barrier, or the next seek makes demux wait forever (A3).
                self.ctl.abandon_decoder();
            }
            self.audio_state.mark_finished();
            self.done_cond.1.notify_all();
        }
    }

    let (audio_state, done_cond, ctl) = (
        ctx.shared.audio_state.clone(),
        ctx.shared.done_cond.clone(),
        ctx.shared.ctl.clone(),
    );
    std::thread::spawn(move || {
        let mut guard = ExitGuard {
            audio_state,
            done_cond,
            ctl,
            normal: false,
        };
        // Worker errors are not propagated and the join handle is dropped: only normal completion matters here.
        if AudioThread::new(ctx).and_then(|mut t| t.run()).is_ok() {
            guard.normal = true;
        }
        // The guard drops here: set the flag and wake.
    })
}

// All inputs of the audio thread, packed once by the main loop to avoid
// scattered-parameter mistakes (the spawn used to take 12 arguments).
pub struct AudioThreadCtx {
    pub audio_rx: Receiver<TimedPacket>,
    pub audio_parameters: codec::parameters::Parameters,
    pub producer: HeapProd<f32>,
    pub sample_rate: u32,
    pub channels: u32,
    pub shared: Arc<SourceShared>,
    pub samples_played: Arc<SampleCounter>,
    pub ring_clear: Arc<AtomicBool>,
    pub space: Arc<AudioSpace>,
}

// Local state of the audio decode thread: it used to be a set of closures in
// thread::spawn; as a struct the logic becomes plain methods that are easier to
// read and review. Fields map one-to-one to the old captures.
struct AudioThread {
    decoder: codec::decoder::audio::Audio,
    // Input scheduling for the demux channel (shared with video; see demux::InputFeed)
    feed: InputFeed,
    resampler: resampling::Context,
    // Resampler output layout and input parameters (reused when rebuilding on seek)
    f32_packed: ffmpeg_next::format::Sample,
    out_layout: ChannelLayout,
    in_format: ffmpeg_next::format::Sample,
    in_layout: ChannelLayout,
    in_rate: u32,
    src_rate: f64,
    sample_rate: u32,
    producer: HeapProd<f32>,
    audio_rx: Receiver<TimedPacket>,
    shared: Arc<SourceShared>,
    samples_played: Arc<SampleCounter>,
    ring_clear: Arc<AtomicBool>,
    space: Arc<AudioSpace>,
    // Seek epoch already handled
    local_epoch: u64,
    // Minimum acceptable packet epoch: raised to the new epoch after a
    // successful seek (dropping packets read before it); unchanged on failure,
    // because the read position did not move and in-flight packets are still valid.
    packet_epoch_floor: u64,
    // Reuse one resampler output frame, growing its capacity on demand so every
    // decoded frame does not allocate and free. swr_convert_frame overwrites
    // nb_samples with the number written, so it must be reset to the capacity
    // before each call.
    resampled: ffmpeg_next::util::frame::Audio,
    resampled_cap: usize,
}

// Ring-full test: compare against the **ring capacity**, never "occupied >=
// this frame's samples". The latter is always false when one frame is longer
// than the whole ring (large FLAC blocks can reach 1.4s against a 500ms ring),
// so push_slice keeps returning 0 without waiting or advancing the offset: the
// audio thread spins at 100% CPU and samples never get in (audio is stuck).
fn ring_is_full(occupied: usize, capacity: usize) -> bool {
    occupied >= capacity
}

// The resampler output buffer must cover "this frame's converted samples plus
// what the resampler still holds internally": scaling by ratio alone misses
// swr_get_delay, the buffer comes out short, swr_convert_frame returns ENOSPC
// and the whole frame is dropped -- audio slowly drifts behind video (permanent
// A/V desync) with clean logs. The sane upper bound for one frame (~21s of
// 48kHz stereo) exists because exceeding it can only mean bad parameters: abort
// the frame rather than hand a ridiculous nb_samples to av_frame_get_buffer
// (ffmpeg-next's Audio::alloc silently ignores failures).
const MAX_RESAMPLED_SAMPLES: usize = 1 << 20;

// Formula: this frame's output ratio (rounded up) + delayed samples + 1 spare.
// 0 means invalid parameters and the caller must abort the frame: with
// src_rate == 0 the formula yields inf, the usize cast saturates to usize::MAX,
// the allocation fails and nb_samples no longer matches the buffer, so
// swr_convert_frame writes past the heap.
fn out_capacity(src_samples: usize, src_rate: f64, dst_rate: u32, delay_out: usize) -> usize {
    if !src_rate.is_finite() || src_rate <= 0.0 {
        return 0;
    }
    let scaled = (src_samples as f64 * dst_rate as f64 / src_rate).ceil();
    if !scaled.is_finite() || scaled < 0.0 || scaled > MAX_RESAMPLED_SAMPLES as f64 {
        return 0;
    }
    (scaled as usize)
        .saturating_add(delay_out)
        .saturating_add(1)
        .min(MAX_RESAMPLED_SAMPLES)
}

impl AudioThread {
    fn new(ctx: AudioThreadCtx) -> Result<Self> {
        let AudioThreadCtx {
            audio_rx,
            audio_parameters,
            producer,
            sample_rate,
            channels,
            shared,
            samples_played,
            ring_clear,
            space,
        } = ctx;
        let decoder = codec::context::Context::from_parameters(audio_parameters)?
            .decoder()
            .audio()?;
        let src_rate = decoder.rate() as f64;
        // A malformed stream or an unfinished probe can report rate 0. Letting
        // it into the resampler formula yields an inf capacity and hands a huge
        // nb_samples to a failed allocation (see out_capacity).
        if !src_rate.is_finite() || src_rate <= 0.0 {
            return Err(Error::Playback(format!(
                "audio decoder reported invalid sample rate: {src_rate}"
            )));
        }
        let f32_packed =
            ffmpeg_next::format::Sample::F32(ffmpeg_next::format::sample::Type::Packed);

        // The resampler output layout must match the device channel count, or
        // the ring's written and consumed sample counts disagree, which speeds
        // up/slows down playback and keeps underrunning into silence. Common
        // 1/2/4/6/8-channel configs map directly; anything rarer falls back to
        // stereo with a warning.
        let out_layout = match channels {
            1 => ChannelLayout::MONO,
            4 => ChannelLayout::QUAD,
            6 => ChannelLayout::_5POINT1,
            8 => ChannelLayout::_7POINT1,
            _ => ChannelLayout::STEREO,
        };
        // Resampler parameters are fixed; a seek rebuilds the context to drop stale samples.
        let in_format = decoder.format();
        let in_layout = decoder.channel_layout();
        let in_rate = decoder.rate();
        let resampler = Self::build_resampler(
            in_format,
            in_layout,
            in_rate,
            f32_packed,
            out_layout,
            sample_rate,
        )?;

        Ok(Self {
            decoder,
            feed: InputFeed::new(),
            resampler,
            f32_packed,
            out_layout,
            in_format,
            in_layout,
            in_rate,
            src_rate,
            sample_rate,
            producer,
            audio_rx,
            shared,
            samples_played,
            ring_clear,
            space,
            local_epoch: 0,
            packet_epoch_floor: 0,
            resampled: ffmpeg_next::util::frame::Audio::empty(),
            resampled_cap: 0,
        })
    }

    // Resampler factory with fixed parameters: seek also rebuilds it (to drop
    // stale samples), so new and handle_seek share it; parameters are passed
    // explicitly to keep borrows simple.
    fn build_resampler(
        in_format: ffmpeg_next::format::Sample,
        in_layout: ChannelLayout,
        in_rate: u32,
        f32_packed: ffmpeg_next::format::Sample,
        out_layout: ChannelLayout,
        sample_rate: u32,
    ) -> std::result::Result<resampling::Context, ffmpeg_next::Error> {
        resampling::Context::get(
            in_format,
            in_layout,
            in_rate,
            f32_packed,
            out_layout,
            sample_rate,
        )
    }

    // While paused, park on the condition variable; resume notifies all waiters,
    // so no decoding or busy-spinning happens while paused. Returning true means
    // a seek interrupted the wait (seek also notifies every paused thread) and
    // the caller should return to the top of the loop to reset.
    fn wait_if_paused(&self) -> bool {
        // Check for a seek before waiting, so a seek returns immediately; the
        // periodic re-check covers a notify that fires just before the wait.
        self.shared.paused.wait_while_paused(|| {
            self.shared.stop.load(Ordering::Relaxed) || self.shared.ctl.epoch() != self.local_epoch
        })
    }

    // resampler.run only allocates an output buffer as long as the input, but
    // resampling produces more samples (44.1k->48k) and the excess stays inside
    // the resampler. So reserve space by output ratio and read nb_samples *
    // channels actual samples. Returning false means audio output failed and the
    // caller should stop decoding.
    fn push_samples(&mut self) -> bool {
        let n = self.resampled.samples();
        if n > 0 {
            let nch = self.resampled.channels() as usize;
            let bytes = self.resampled.data(0);
            let total = n * nch;
            // Runtime guard (used to be a debug_assert): Audio::alloc ignores
            // av_frame_get_buffer failures, so the buffer can be shorter than
            // nb_samples. Slicing by nb_samples in release reads out of bounds;
            // dropping one frame is better than walking off the buffer.
            let Some(valid) = bytes.get(..total * std::mem::size_of::<f32>()) else {
                self.shared
                    .stats
                    .decode_errors
                    .fetch_add(1, Ordering::Relaxed);
                return false;
            };
            let samples: &[f32] =
                unsafe { std::slice::from_raw_parts(valid.as_ptr() as *const f32, total) };
            // Push into the ring in bulk and sleep when full, avoiding per-sample
            // push overhead. The failure flag is only checked when a sleep is
            // needed (push returned 0): successful progress is the common case and
            // should not cost an atomic load per iteration; once audio fails the
            // ring is no longer drained, push always returns 0 and the check fires.
            let mut offset = 0;
            while offset < samples.len() {
                let pushed = self.producer.push_slice(&samples[offset..]);
                if pushed == 0 {
                    if self.shared.stop.load(Ordering::Relaxed) {
                        return false; // source is shutting down: do not wait for the ring to drain
                    }
                    if self.shared.audio_state.is_failed() {
                        return false; // device failed; the ring will not drain, drop the rest
                    }
                    let is_paused = self.shared.paused.is_paused();
                    if is_paused {
                        // A seek interrupted the pause: abandon this push; the reset clears the rest.
                        if self.wait_if_paused() {
                            break;
                        }
                    } else {
                        // Ring full: wait for the callback to free space. The
                        // callback only notifies and holds no lock, so the
                        // real-time thread is never blocked by this mutex; the
                        // 1ms timeout is just a backstop.
                        //
                        // Fullness must be judged by **capacity**, not "occupied
                        // >= this frame": with a frame longer than the ring
                        // (FLAC blocks up to 1.4s) that is always false,
                        // push_slice returns 0 without waiting or advancing the
                        // offset, the thread spins at 100% and samples never get
                        // in. Judging by capacity lets large frames go in as
                        // several chunks.
                        let guard = self.space.lock.lock().unwrap_or_else(|e| e.into_inner());
                        if ring_is_full(
                            self.producer.occupied_len(),
                            self.producer.capacity().get(),
                        ) {
                            let _ = self
                                .space
                                .cond
                                .wait_timeout(guard, Duration::from_millis(1));
                        }
                    }
                } else {
                    offset += pushed;
                }
            }
        }
        true
    }

    // Local reset for an audio seek (flush/drain/clear ring/rebuild resampler/reset sample count)
    fn handle_seek(&mut self, epoch: u64) -> Result<()> {
        self.decoder.flush();
        while self.audio_rx.try_recv().is_ok() {}
        // The read position moved: every packet from the old epoch is void.
        self.packet_epoch_floor = self.local_epoch;
        // Ask the cpal callback to clear the ring (pre-seek audio need not be
        // played out). Note: pausing the app does not stop the cpal stream; the
        // callback keeps running with nothing new to play, so skip the wait
        // while paused instead of burning a period. An unconsumed flag stays
        // set and the first callback after resume still clears, so old samples
        // are never heard (a few newly pushed samples may go too; acceptable).
        self.ring_clear.store(true, Ordering::Release);
        // A healthy callback clears within ~10ms; while paused the wait is
        // skipped (see above) so a paused seek does not add a fixed 100ms.
        if !self.shared.paused.is_paused() {
            for _ in 0..20 {
                if !self.ring_clear.load(Ordering::Acquire) || self.shared.audio_state.is_failed() {
                    break;
                }
                std::thread::sleep(Duration::from_millis(5));
            }
        }
        self.samples_played.reset_for_seek();
        self.resampler = Self::build_resampler(
            self.in_format,
            self.in_layout,
            self.in_rate,
            self.f32_packed,
            self.out_layout,
            self.sample_rate,
        )?;
        self.shared.ctl.report_ready(epoch);
        Ok(())
    }

    fn run(&mut self) -> Result<()> {
        let mut dead = false;
        // Reused decoder output frame (see the note at receive_frame below)
        let mut decoded = ffmpeg_next::util::frame::Audio::empty();
        loop {
            // Source is shutting down: stop decoding/waiting and go straight to
            // teardown (dead is set by push_samples on device failure, matching
            // the old while !eof && !dead).
            if dead || self.shared.stop.load(Ordering::Relaxed) {
                break;
            }
            // Serve a seek first (a paused thread also returns here): demux has
            // already decided -- on success reset in place, on failure keep
            // playing from where we are.
            if let Some(decision) = self.shared.ctl.snapshot_decision(self.local_epoch) {
                self.local_epoch = decision.epoch;
                match decision.outcome {
                    SeekOutcome::Reset => {
                        self.handle_seek(decision.epoch)?;
                        // After a reset the decoder is flushed, so a pending
                        // half-read packet/EOF from before the seek must not be
                        // sent; the Failed branch did not flush and the read
                        // position did not move, so pending is still valid.
                        self.feed.discard();
                    }
                    // Seek failed: the read position did not move, so leave the
                    // decoder alone. Flushing/clearing here would drop playing
                    // audio and reset the sample count, knocking the clock off.
                    SeekOutcome::Failed => {
                        self.shared.ctl.report_ready(decision.epoch);
                    }
                }
                continue;
            }

            if self.wait_if_paused() {
                continue; // the pause was interrupted by a seek; reset at the top
            }
            if self.shared.audio_state.is_failed() {
                dead = true;
                break;
            }
            // Input scheduling (resending packets/EOF rejected by EAGAIN, bounded
            // 10ms receives) lives in demux::InputFeed, exactly as for video; the
            // seek/resampler state stays local. The borrows are disjoint:
            // feed / audio_rx / decoder / stats each take one field.
            let tick = {
                let decoder = &mut self.decoder;
                feed_tick(
                    &mut self.feed,
                    &self.audio_rx,
                    decoder,
                    // Filter old-epoch packets, same semantics as video: only a
                    // successful reset raises the floor; on failure old packets
                    // still match the current read position.
                    |epoch| epoch < self.packet_epoch_floor,
                    |stage, e| note_decode_error(&self.shared.stats, "audio", stage, e),
                )
            };
            // An old-epoch packet was dropped: go back to the top to re-check stop/seek/pause.
            if tick.stale {
                continue;
            }
            // Reused decoder output frame: receive_frame unrefs before refilling,
            // so reuse across packets is safe (it used to allocate one AVFrame per
            // packet). It only feeds the resampler, which copies the data during
            // run, so no reference outlives the iteration. EAGAIN (no more frames
            // yet) and EOF end normally; other errors are counted and logged.
            let mut drained = false;
            loop {
                let received = self.decoder.receive_frame(&mut decoded);
                match received {
                    Ok(()) => {
                        drained = true;
                    }
                    Err(e) if is_backpressure(&e) => break,
                    Err(ffmpeg_next::Error::Eof) => break,
                    Err(e) => {
                        note_decode_error(&self.shared.stats, "audio", "receive_frame", &e);
                        break;
                    }
                }
                // The output capacity must cover "this frame's converted samples
                // plus what the resampler holds"; the math lives in out_capacity
                // so it can be unit-tested.
                let delay_out = self
                    .resampler
                    .delay()
                    .map_or(0usize, |d| d.output.max(0) as usize);
                let out_cap = out_capacity(
                    decoded.samples(),
                    self.src_rate,
                    self.sample_rate,
                    delay_out,
                );
                if out_cap == 0 {
                    self.shared
                        .stats
                        .decode_errors
                        .fetch_add(1, Ordering::Relaxed);
                    // Let the decode thread take the teardown path; the wall clock takes over and video is unaffected.
                    dead = true;
                    break;
                }
                // Note: ffmpeg-next's Audio::alloc silently fails on a frame that
                // already holds a buffer (av_frame_get_buffer returns EINVAL and is
                // ignored), so replace the frame; otherwise nb_samples and the
                // buffer diverge and writes go out of bounds (heap corruption).
                if out_cap > self.resampled_cap {
                    let mut grown = ffmpeg_next::util::frame::Audio::empty();
                    unsafe { grown.alloc(self.f32_packed, out_cap, self.out_layout) };
                    self.resampled = grown;
                    self.resampled_cap = out_cap;
                }
                self.resampled.set_samples(self.resampled_cap);
                // A resampler failure must be reported: swallowing it silently
                // drops samples, so audio drifts behind video (permanent A/V
                // desync) with clean logs and stats.
                match self.resampler.run(&decoded, &mut self.resampled) {
                    Ok(_) => {}
                    Err(e) => {
                        note_decode_error(&self.shared.stats, "audio", "resample", &e);
                        break;
                    }
                }
                if !self.push_samples() {
                    dead = true;
                    break;
                }
            }
            // The decoder still will not accept input and produced no frame this
            // round: sleep briefly, or "retry -> no frame -> retry" spins at 100%.
            if tick.blocked && !drained {
                std::thread::sleep(Duration::from_millis(1));
            }
            // EOF reached the decoder and output is drained: the decode loop ends.
            if tick.eof {
                break;
            }
        }

        // Flush the resampler's trailing samples (skipped when the device failed or the source is shutting down).
        loop {
            if dead || self.shared.stop.load(Ordering::Relaxed) {
                break;
            }
            if self.resampled_cap == 0 {
                unsafe { self.resampled.alloc(self.f32_packed, 8192, self.out_layout) };
                self.resampled_cap = 8192;
            }
            self.resampled.set_samples(self.resampled_cap);
            match self.resampler.flush(&mut self.resampled) {
                Ok(_) => {
                    if self.resampled.samples() == 0 || !self.push_samples() {
                        break;
                    }
                }
                Err(e) => {
                    // E4 covered send/receive only; a flush failure silently drops the tail samples too.
                    note_decode_error(&self.shared.stats, "audio", "flush", &e);
                    break;
                }
            }
        }

        // Wait for the ring to drain before marking finished, so the video
        // thread exits after audio ends; when the device failed the ring never
        // drains, so finish immediately.
        loop {
            if self.producer.occupied_len() == 0
                || self.shared.audio_state.is_failed()
                || self.shared.stop.load(Ordering::Relaxed)
            {
                break;
            }
            // Teardown races with UI keys: if a seek still arrives, report ready
            // to the barrier, or demux's wait_ready stalls for its 5s timeout with
            // old and new packets interleaving. The decode loop is over, so a
            // reset is pointless; just report.
            if let Some(decision) = self.shared.ctl.snapshot_decision(self.local_epoch) {
                self.local_epoch = decision.epoch;
                self.shared.ctl.report_ready(decision.epoch);
                continue;
            }
            // While paused the cpal callback stalls and the ring not draining is expected; keep polling to honour stop.
            std::thread::sleep(Duration::from_millis(5));
        }
        self.shared.audio_state.mark_finished();
        self.shared.done_cond.1.notify_all();

        // Lingering: the source is ending but demux may still be alive (a user
        // seek sends packets again). Keep the ready barrier from hanging and drop
        // late packets; demux exit (channel closed) ends this. Do not exit on
        // device failure: an incomplete seek barrier would wedge demux, so stay
        // until the channel closes.
        loop {
            if self.shared.stop.load(Ordering::Relaxed) {
                break;
            }
            if let Some(decision) = self.shared.ctl.snapshot_decision(self.local_epoch) {
                self.local_epoch = decision.epoch;
                match decision.outcome {
                    SeekOutcome::Reset => self.handle_seek(decision.epoch)?,
                    SeekOutcome::Failed => {
                        self.shared.ctl.report_ready(decision.epoch);
                    }
                }
                continue;
            }
            match self.audio_rx.recv_timeout(Duration::from_millis(100)) {
                Ok(_p) => {} // a packet resent after a seek: audio is done, drop it
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
                Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
            }
        }
        Ok(())
    }
}

// Pick the audio output config: prefer 1024 frames (~21ms at 48kHz) to cut
// startup/seek latency; the session falls back to 2048 frames and then the
// device default. The sample format is F32 (matching the ring) and the rate and
// channels follow the device default. `BufferSize::Fixed` means different
// things per backend:
//   - native PipeWire: node quantum/latency (node.latency=<n>/<rate>);
//     PipeWire handles buffering, so there is no "fixed 2x period" problem;
//   - ALSA (--no-default-features): a period, which cpal doubles for its
//     double buffer, and the reported range is not always reliable (see
//     build_output_stream); the caller falls back when the build fails.
// Out-of-range values are clamped to the bounds; a failed parse uses the
// device default.
pub fn prepare_audio_config(device: &cpal::Device) -> Option<cpal::StreamConfig> {
    let default = device.default_output_config().ok()?;
    let rate = default.sample_rate();
    let ch = default.channels();
    // Find a declared range for "F32 + default channels + the default rate"; otherwise use the default config.
    let ranges: Vec<_> = device.supported_output_configs().ok()?.collect();
    let sc = ranges
        .iter()
        .find(|r| {
            r.sample_format() == cpal::SampleFormat::F32
                && r.channels() == ch
                && r.min_sample_rate() <= rate
                && rate <= r.max_sample_rate()
        })
        .map(|r| r.with_sample_rate(rate))
        .unwrap_or(default);
    let mut cfg = sc.config();
    // Prefer 1024 frames, clamped to the device's supported period range (lower/higher bound).
    if let cpal::SupportedBufferSize::Range { min, max } = sc.buffer_size() {
        let want = 1024u32.clamp(*min, *max);
        cfg.buffer_size = cpal::BufferSize::Fixed(want);
    }
    Some(cfg)
}

// All inputs needed to build the output stream, in one struct instead of 7
// scattered arguments plus `#[allow(clippy::too_many_arguments)]`.
pub struct AudioOutParams<'a> {
    pub device: &'a cpal::Device,
    pub config: &'a cpal::StreamConfig,
    pub samples_played: &'a Arc<SampleCounter>,
    // Device latency in samples: written by the callback, the clock subtracts it so time reflects what is audible.
    pub latency: &'a Arc<AtomicU64>,
    pub audio_state: &'a Arc<AudioStatus>,
    pub volume: &'a Arc<AtomicU32>,
    pub mute: &'a Arc<AtomicBool>,
    pub ring_clear: &'a Arc<AtomicBool>,
    pub stats: &'a Arc<SourceStats>,
}

// Build the audio output stream and start playing; returns the stream handle and
// the ring producer. The callback pops samples, scales by shared volume/mute,
// fills silence on underrun and counts delivered samples into the clock. A
// rejected buffer size returns Err so the caller can try 2048 frames and then
// the device default. (Through the PipeWire-ALSA plugin the sample rate is not
// locked during enumeration and the reported range can be wide; the period is
// fixed only when the stream is built, so Fixed(1024/2048) can still be
// rejected -- hence the multi-level fallback.)
pub fn build_output_stream(
    p: AudioOutParams,
) -> Result<(cpal::Stream, HeapProd<f32>, Arc<AudioSpace>)> {
    let AudioOutParams {
        device,
        config,
        samples_played,
        latency,
        audio_state,
        volume,
        mute,
        ring_clear,
        stats,
    } = p;
    // Lock-free ring capacity in milliseconds. 500ms instead of the old 2s is
    // about teardown latency: after playback, wait_audio_done waits for
    // occupied_len()==0, i.e. for the rest of the ring to play, so a 2s ring
    // adds 2s to every source's end. 500ms is still far above the realtime
    // worker's scheduling jitter and one xrun's recovery window.
    const RING_MILLIS: u64 = 500;
    let ring_samples =
        ((config.sample_rate as u64 * config.channels as u64 * RING_MILLIS) / 1000) as usize;
    let ring_buf = HeapRb::<f32>::new(ring_samples);
    let (producer, mut consumer) = ring_buf.split();
    let space = AudioSpace::new();
    let space_cb = space.clone();
    let samples_played_cb = samples_played.clone();
    let latency_cb = latency.clone();
    let audio_state_cb = audio_state.clone();
    let volume_cb = volume.clone();
    let mute_cb = mute.clone();
    let ring_clear_cb = ring_clear.clone();
    let stats_cb = stats.clone();
    let stats_err = stats.clone();
    let mut callback_count = 0u8;
    // Copy the device parameters the callback needs, so no &StreamConfig is captured into the 'static closure.
    let cb_rate = config.sample_rate as f64;
    let cb_channels = config.channels as u64;
    let stream = device
        .build_output_stream(
            *config,
            move |data: &mut [f32], info: &cpal::OutputCallbackInfo| {
                callback_count = callback_count.wrapping_add(1);
                let callback_started = if callback_count & 0x1f == 0 {
                    Some(Instant::now())
                } else {
                    None
                };
                let callback_epoch = samples_played_cb.callback_epoch();
                // Clear old audio after a seek: the audio thread sets the flag, the clear happens here.
                if ring_clear_cb.swap(false, Ordering::AcqRel) {
                    consumer.clear();
                    space_cb.cond.notify_one();
                }
                // Pop samples in bulk; cheaper than per-sample pop.
                let filled = consumer.pop_slice(data);
                if filled > 0 {
                    space_cb.cond.notify_one();
                }
                if filled < data.len() {
                    stats_cb.underruns.fetch_add(1, Ordering::Relaxed);
                }
                // Volume/mute: scale by the shared percentage (mute factor 0).
                // Skip the loop at factor 1, so the common path costs nothing.
                let gain = if mute_cb.load(Ordering::Relaxed) {
                    0.0
                } else {
                    (volume_cb.load(Ordering::Relaxed) as f32 / 100.0).clamp(0.0, 2.0)
                };
                if gain != 1.0 {
                    for sample in &mut data[..filled] {
                        *sample *= gain;
                    }
                }
                for sample in &mut data[filled..] {
                    *sample = 0.0; // silence when the buffer is empty, to avoid a pop
                }
                // Only delivered samples advance the clock: during the initial
                // buffer fill the clock does not run and video syncs from pts~0;
                // on a mid-play underrun the clock pauses and video waits instead
                // of dropping frames, keeping A/V aligned (wall clock without a
                // sound card).
                samples_played_cb.add_callback_samples(
                    callback_epoch,
                    filled as u64,
                    &stats_cb.audio_counter_lock_contended,
                );
                // Device latency: samples written by this callback only sound
                // after the driver buffer drains. The clock subtracts it to get
                // "what is audible now"; otherwise the sample clock leads by one
                // or more periods and video runs 20-40ms ahead. playback and
                // callback are two instants of the same clock, so the difference
                // is the drain delay; if unavailable, fall back to one period
                // (data is the current period's length).
                let ts = info.timestamp();
                let delay = ts.playback.duration_since(ts.callback);
                let frames = if delay.is_zero() {
                    data.len() as u64 / cb_channels.max(1)
                } else {
                    (delay.as_secs_f64() * cb_rate).round() as u64
                };
                // Cap at 250ms: an absurdly large reported latency must not stall the clock.
                let frames = frames.min((cb_rate * 0.25) as u64);
                latency_cb.store(frames * cb_channels, Ordering::Relaxed);

                if let Some(started) = callback_started {
                    let elapsed_ns = started.elapsed().as_nanos().min(u64::MAX as u128) as u64;
                    stats_cb
                        .audio_callback_samples
                        .fetch_add(1, Ordering::Relaxed);
                    stats_cb
                        .audio_callback_total_ns
                        .fetch_add(elapsed_ns, Ordering::Relaxed);
                    stats_cb
                        .audio_callback_max_ns
                        .fetch_max(elapsed_ns, Ordering::Relaxed);
                }
            },
            move |err| {
                if err.kind() == cpal::ErrorKind::Xrun {
                    stats_err.xruns.fetch_add(1, Ordering::Relaxed);
                }
                // Recoverable/non-fatal errors only warn and do not mark failure,
                // or one xrun at startup (which cpal recovers from via prepare())
                // or a default-device switch would silence playback forever.
                match err.kind() {
                    cpal::ErrorKind::Xrun
                    | cpal::ErrorKind::DeviceChanged
                    | cpal::ErrorKind::RealtimeDenied => {
                        return;
                    }
                    _ => {}
                }
                // Anything else (unplug, driver failure) is fatal: mark failure
                // and report once. The clock falls back to the system clock, the
                // audio thread stops and playback continues.
                if audio_state_cb.mark_failed() {}
            },
            None,
        )
        .map_err(|e| Error::Audio(e.to_string()))?;
    stream.play().map_err(|e| Error::Audio(e.to_string()))?;
    Ok((stream, producer, space))
}

#[cfg(test)]
mod tests {
    use super::{out_capacity, ring_is_full};

    // Regression point for the resampler capacity: scaling by ratio alone misses
    // the samples held inside the resampler, the buffer is short,
    // swr_convert_frame returns ENOSPC and the frame is silently dropped
    // (permanent A/V desync with clean logs) -- a real past bug.
    #[test]
    fn out_capacity_covers_ratio_delay_and_margin() {
        // 44.1k -> 48k: 1024 input samples -> 1114.56 output, rounded up to
        // 1115, plus 1 spare = 1116.
        assert_eq!(out_capacity(1024, 44_100.0, 48_000, 0), 1116);
        // Delayed samples must be included as-is: missing 7 leaves room for 7 fewer.
        assert_eq!(out_capacity(1024, 44_100.0, 48_000, 7), 1123);
        // Same rate: the ratio equals the input, plus 1 spare.
        assert_eq!(out_capacity(2048, 48_000.0, 48_000, 0), 2049);
        // Downsampling: the ratio rounds down but keeps +1, so the buffer is never 0.
        assert_eq!(out_capacity(2048, 96_000.0, 48_000, 0), 1025);
        assert!(out_capacity(0, 48_000.0, 48_000, 0) >= 1);
        // Malformed stream: rate=0 makes the formula inf -> usize::MAX; huge
        // frames do the same. Return 0 so the caller aborts the frame; never hand
        // a ridiculous nb_samples to alloc.
        assert_eq!(out_capacity(1024, 0.0, 48_000, 0), 0);
        assert_eq!(out_capacity(1024, -1.0, 48_000, 0), 0);
        assert_eq!(out_capacity(1024, f64::INFINITY, 48_000, 0), 0);
        assert_eq!(out_capacity(usize::MAX, 48_000.0, 48_000, 0), 0);
        assert!(out_capacity(1024, 48_000.0, 48_000, 0) <= super::MAX_RESAMPLED_SAMPLES);
    }

    // Fullness must be judged by ring capacity.
    // It used to compare "occupied >= this frame": with a frame longer than the
    // ring (FLAC blocks up to 1.4s against a 500ms ring) that is always false,
    // push_slice returns 0 without waiting or advancing the offset, the thread
    // spins at 100% and samples never get in.
    #[test]
    fn ring_full_uses_capacity_not_frame_length() {
        const CAP: usize = 16;
        // Full: must report full so the caller waits for the callback to free space.
        assert!(ring_is_full(CAP, CAP));
        // Space left: must not report full (or it waits 1ms for nothing).
        assert!(!ring_is_full(CAP - 1, CAP));

        // Regression point: a frame longer than the ring would be misjudged by frame length.
        let frame_len = CAP * 2;
        assert!(
            !(CAP >= frame_len),
            "旧判定（帧长）在此处漏判，正是空转的根因"
        );
        assert!(ring_is_full(CAP, CAP), "按容量判定则能正确识别环满");
    }
}
