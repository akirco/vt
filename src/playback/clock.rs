use std::{
    cell::Cell,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

use crate::playback::source::{AudioState, AudioStatus};

// The sample counter is driven by the audio callback; without the audio feature only the wall clock uses this block.
#[cfg_attr(not(feature = "audio"), allow(dead_code))]
pub struct SampleCounter {
    samples: AtomicU64,
    epoch: AtomicU64,
    update_lock: Mutex<()>,
}

#[cfg_attr(not(feature = "audio"), allow(dead_code))]
impl SampleCounter {
    pub fn new() -> Self {
        Self {
            samples: AtomicU64::new(0),
            epoch: AtomicU64::new(0),
            update_lock: Mutex::new(()),
        }
    }

    pub(crate) fn callback_epoch(&self) -> u64 {
        self.epoch.load(Ordering::Acquire)
    }

    // Audio callbacks never wait for a seek reset. A contended callback is
    // skipped; ring_clear ensures it cannot be a newly decoded period.
    pub(crate) fn add_callback_samples(
        &self,
        epoch: u64,
        samples: u64,
        lock_contended: &AtomicU64,
    ) {
        let _guard = match self.update_lock.try_lock() {
            Ok(guard) => guard,
            Err(std::sync::TryLockError::WouldBlock) => {
                lock_contended.fetch_add(1, Ordering::Relaxed);
                return;
            }
            Err(std::sync::TryLockError::Poisoned(error)) => error.into_inner(),
        };
        if self.epoch.load(Ordering::Relaxed) == epoch {
            self.samples.fetch_add(samples, Ordering::Release);
        }
    }

    pub(crate) fn reset_for_seek(&self) {
        let _guard = self
            .update_lock
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        self.epoch.fetch_add(1, Ordering::Release);
        self.samples.store(0, Ordering::Release);
    }

    fn load(&self) -> u64 {
        self.samples.load(Ordering::Acquire)
    }
}

impl Default for SampleCounter {
    fn default() -> Self {
        Self::new()
    }
}

// Default cap for extrapolating between callbacks: 50ms, one buffer period of
// 2048 frames at 48k. The session overrides it with set_output_period_frames
// once the stream is built -- with BufferSize::Default the driver period can be
// far larger than 50ms, and a fixed value makes the clock lag the callbacks.
const DEFAULT_EXTRAPOLATE_CAP: f64 = 0.050;
// Clamp absurdly large reported periods, matching the device latency cap (250ms).
const MAX_EXTRAPOLATE_CAP: f64 = 0.250;

// Audio Master Clock
pub struct MasterClock {
    samples_played: Arc<SampleCounter>,
    sample_rate: u32,
    channels: u32,
    start_instant: Cell<Instant>,
    // Base offset used by get_time_sec: a seek jumps it to the target so every timeline lines up.
    base_sec: Cell<f64>,
    has_audio: bool,
    audio_state: Arc<AudioStatus>,
    // Audio output latency in samples (frames x channels): samples written by
    // the callback only reach the speakers after the driver buffer drains. The
    // sample clock subtracts it to get "what is audible now"; otherwise video
    // runs one period ahead.
    latency_samples: Arc<AtomicU64>,
    // Paused time accumulated in no-audio mode (nanoseconds): the wall clock
    // keeps running while paused, so it is subtracted on resume; otherwise
    // every video frame would be judged late and dropped.
    paused_nanos: AtomicU64,
    // Smoothed clock: the callback bumps samples_played once per buffer (~43ms),
    // and using it directly releases video in batches after each callback. We
    // remember the last observed sample count and instant and extrapolate with
    // the wall clock between callbacks, capped at one output buffer period (see
    // set_output_period_frames) so an underrun cannot make time race ahead.
    last_samples: Cell<u64>,
    last_sample_instant: Cell<Instant>,
    // Extrapolation cap in seconds: the actual output buffer period; see DEFAULT_EXTRAPOLATE_CAP.
    extrapolate_cap: Cell<f64>,
}

impl MasterClock {
    /// Create the master clock and return the shared sample counter Arc used by the audio callback.
    pub fn new(
        sample_rate: u32,
        channels: u32,
        has_audio: bool,
        audio_state: Arc<AudioStatus>,
    ) -> (Self, Arc<SampleCounter>) {
        let samples_played = Arc::new(SampleCounter::new());
        let clock = Self {
            samples_played: samples_played.clone(),
            sample_rate,
            channels,
            start_instant: Cell::new(Instant::now()),
            base_sec: Cell::new(0.0),
            has_audio,
            audio_state,
            latency_samples: Arc::new(AtomicU64::new(0)),
            paused_nanos: AtomicU64::new(0),
            last_samples: Cell::new(0),
            last_sample_instant: Cell::new(Instant::now()),
            extrapolate_cap: Cell::new(DEFAULT_EXTRAPOLATE_CAP),
        };
        (clock, samples_played)
    }

    // Add one paused interval (called by the video thread after a pause ends).
    // With audio the sample counter freezes while paused, so this value is not
    // used; on the wall-clock path time keeps advancing while paused, so it has
    // to be subtracted.
    pub fn add_pause_duration(&self, d: Duration) {
        self.paused_nanos
            .fetch_add(d.as_nanos() as u64, Ordering::Relaxed);
    }

    // Update the timeline base after a seek. The sample counter is reset
    // separately by the audio thread after the ring is cleared, so an old
    // callback cannot add pre-seek samples to the new timeline.
    pub fn seek_to(&self, target_sec: f64) {
        // Clear the device latency too: pre-seek samples are gone and the sound
        // card no longer holds old audio, so keeping the old value would wrongly
        // subtract it from the clock for about one period.
        self.latency_samples.store(0, Ordering::Relaxed);
        self.paused_nanos.store(0, Ordering::Relaxed);
        self.base_sec.set(target_sec);
        self.start_instant.set(Instant::now());
        self.last_samples.set(self.samples_played.load());
        self.last_sample_instant.set(Instant::now());
    }

    // Align "now" to t: the first frame after a seek lines up with its pts,
    // correcting the gap between the requested point and the chosen keyframe
    // (accumulated samples/wall time are kept; only the base shifts).
    pub fn rebase(&self, t: f64) {
        self.base_sec
            .set(self.base_sec.get() + t - self.get_time_sec());
    }

    // Samples handed to the sound card (frames x channels). The audio drain
    // watchdog uses it to tell whether progress is still being made;
    // get_time_sec falls back to the wall clock without audio and cannot be
    // used for that.
    pub fn audio_samples(&self) -> u64 {
        self.samples_played.load()
    }

    // Shared handle the audio callback writes the device latency (in samples) to.
    pub fn latency_handle(&self) -> Arc<AtomicU64> {
        self.latency_samples.clone()
    }

    // Set the actual output buffer period (in frames) once the stream is built,
    // as the cap for extrapolating between callbacks. The cap must cover a full
    // period: on a device with a period above 50ms a fixed 50ms makes the clock
    // advance slower than the callbacks, so video stutters at every boundary.
    pub fn set_output_period_frames(&self, frames: u32) {
        let sec = frames as f64 / self.sample_rate.max(1) as f64;
        self.extrapolate_cap
            .set(sec.clamp(0.001, MAX_EXTRAPOLATE_CAP));
    }

    // Absolute time (seconds) the sound card is currently playing.
    pub fn get_time_sec(&self) -> f64 {
        // The sample clock is only valid while more audio samples will arrive:
        // if the output fails (broken device) or the track ends (the count stops
        // at EOF) the clock freezes, every video frame looks early, pacing
        // stops and the tail plays in fast motion.
        let state = self.audio_state.state();
        let audio_ok = self.has_audio && self.sample_rate > 0 && state == AudioState::Active;
        if audio_ok {
            self.sample_time()
        } else if self.has_audio
            && matches!(
                state,
                AudioState::Failed | AudioState::Finished | AudioState::FailedFinished
            )
        {
            // Audio just failed or finished: take over the wall-clock base from
            // the last audible position. Switching directly would add all the
            // accumulated underrun/stall time at once, jumping the clock forward
            // and making every video frame look late (drops and catch-up seeks).
            let t = self.sample_time();
            if self.audio_state.hand_over_to_wall_clock(state) {
                self.base_sec.set(t);
                self.start_instant.set(Instant::now());
                self.paused_nanos.store(0, Ordering::Relaxed);
                t
            } else {
                self.get_time_sec()
            }
        } else {
            // No audio track, failed output or no sound card: fall back to the
            // system clock and subtract the paused wall time.
            let paused = self.paused_nanos.load(Ordering::Relaxed) as f64 / 1_000_000_000.0;
            let wall = (self.start_instant.get().elapsed().as_secs_f64() - paused).max(0.0);
            self.base_sec.get() + wall
        }
    }

    // Sample clock: delivered samples minus device latency, extrapolated with
    // the wall clock between callbacks. The cap is the actual output buffer
    // period (default 50ms, overridden by set_output_period_frames), so an
    // underrun or pause cannot make it race ahead.
    fn sample_time(&self) -> f64 {
        let raw = self
            .samples_played
            .load()
            .saturating_sub(self.latency_samples.load(Ordering::Relaxed));
        if raw != self.last_samples.get() {
            self.last_samples.set(raw);
            self.last_sample_instant.set(Instant::now());
        }
        let elapsed = self.last_sample_instant.get().elapsed().as_secs_f64();
        let denom = self.sample_rate as f64 * self.channels as f64;
        if denom <= 0.0 {
            // Sample rate/channels are 0 (bad device config): there is no usable
            // sample clock, so return the base value and keep NaN out of the
            // timeline.
            return self.base_sec.get();
        }
        let extra = (elapsed * denom).min(denom * self.extrapolate_cap.get());
        self.base_sec.get() + (raw as f64 + extra) / denom
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    static LOCK_CONTENTIONS: AtomicU64 = AtomicU64::new(0);

    fn add_samples(counter: &SampleCounter, epoch: u64, samples: u64) {
        counter.add_callback_samples(epoch, samples, &LOCK_CONTENTIONS);
    }
    use crate::playback::source::AudioStatus;

    // A 48kHz stereo master clock.
    fn test_clock(state: Arc<AudioStatus>) -> (MasterClock, Arc<SampleCounter>) {
        MasterClock::new(48_000, 2, true, state)
    }

    // The drain watchdog relies on the raw audio_samples count: unlike
    // get_time_sec it does not fall back to the wall clock without audio, and
    // it must return to zero after a seek.
    #[test]
    fn audio_samples_track_and_reset_on_seek() {
        let state = Arc::new(AudioStatus::new());
        let (clock, samples) = test_clock(state);
        add_samples(&samples, samples.callback_epoch(), 96_000); // one second of stereo
        assert_eq!(clock.audio_samples(), 96_000);
        assert!((clock.get_time_sec() - 1.0).abs() < 0.01);

        samples.reset_for_seek();
        clock.seek_to(10.0);
        assert_eq!(clock.audio_samples(), 0);
        assert!((clock.get_time_sec() - 10.0).abs() < 0.01);
    }

    #[test]
    fn late_callback_from_previous_seek_epoch_is_ignored() {
        let samples = SampleCounter::new();
        let old_epoch = samples.callback_epoch();
        add_samples(&samples, old_epoch, 48_000);
        assert_eq!(samples.load(), 48_000);

        samples.reset_for_seek();
        assert_eq!(samples.load(), 0);
        // Models a callback that started before the reset but reached its
        // sample-accounting step afterward.
        add_samples(&samples, old_epoch, 2_048);
        assert_eq!(samples.load(), 0, "pre-seek samples must not cross epochs");

        let new_epoch = samples.callback_epoch();
        add_samples(&samples, new_epoch, 1_024);
        assert_eq!(samples.load(), 1_024);
    }

    #[test]
    fn contended_callback_sample_update_is_skipped_and_counted() {
        let samples = SampleCounter::new();
        let epoch = samples.callback_epoch();
        let contentions = AtomicU64::new(0);
        let _seek_guard = samples.update_lock.lock().unwrap();

        samples.add_callback_samples(epoch, 1_024, &contentions);

        assert_eq!(samples.load(), 0);
        assert_eq!(contentions.load(Ordering::Relaxed), 1);
    }

    // Smoothed clock: extrapolate with the wall clock between callbacks, but
    // never past one buffer period (50ms); after a seek it must restart from the
    // target instead of carrying the previous extrapolation.
    #[test]
    fn clock_extrapolates_between_callbacks_with_cap() {
        let state = Arc::new(AudioStatus::new());
        let (clock, samples) = test_clock(state);
        add_samples(&samples, samples.callback_epoch(), 96_000); // one second
        let t0 = clock.get_time_sec();
        std::thread::sleep(Duration::from_millis(20));
        let t1 = clock.get_time_sec();
        assert!(t1 > t0, "两次回调之间应向前外推");
        assert!(t1 - t0 <= 0.051, "外推不得超过一个缓冲周期: {}", t1 - t0);
        samples.reset_for_seek();
        clock.seek_to(5.0);
        assert!((clock.get_time_sec() - 5.0).abs() < 0.01);
    }

    // Device latency: the delivered samples that have not actually been heard
    // must not count towards the current time, or video runs a period ahead.
    #[test]
    fn playback_latency_shifts_clock_back() {
        let state = Arc::new(AudioStatus::new());
        let (clock, samples) = test_clock(state);
        add_samples(&samples, samples.callback_epoch(), 96_000); // one second delivered
        clock.latency_handle().store(48_000, Ordering::Relaxed); // 0.5s still buffered
        assert!(
            (clock.get_time_sec() - 0.5).abs() < 0.06,
            "应扣掉设备延迟: {}",
            clock.get_time_sec()
        );
        clock.latency_handle().store(0, Ordering::Relaxed);
        assert!((clock.get_time_sec() - 1.0).abs() < 0.06);
    }

    // Audio output fails mid-play: the wall clock must take over from the last
    // audible position, not add all the accumulated underrun/stall time at once
    // (a forward jump triggers a storm of dropped frames).
    #[test]
    fn audio_clock_hands_over_to_wall_clock_without_jump() {
        let state = Arc::new(AudioStatus::new());
        let (clock, samples) = test_clock(state.clone());
        add_samples(&samples, samples.callback_epoch(), 96_000); // one second
        assert!((clock.get_time_sec() - 1.0).abs() < 0.06);

        // The wall clock advanced 200ms while the sample count did not (underrun): switching directly would jump 200ms.
        std::thread::sleep(Duration::from_millis(200));
        state.mark_failed();
        let at_switch = clock.get_time_sec();
        assert!(
            (at_switch - 1.0).abs() < 0.08,
            "切换瞬间必须停在音频位置: {at_switch}"
        );

        // From there it keeps advancing with the wall clock.
        std::thread::sleep(Duration::from_millis(30));
        let later = clock.get_time_sec();
        assert!(later > at_switch, "切墙钟后必须继续走");
        assert!(
            (later - at_switch - 0.03).abs() < 0.04,
            "墙钟只应计入切换后的时间: {later} vs {at_switch}"
        );
    }

    // No-audio (wall clock) mode: the clock keeps running while paused, so the
    // interval must be subtracted on resume; otherwise a 1s pause makes every
    // video frame look late and frames are dropped back to back.
    #[test]
    fn wall_clock_subtracts_paused_duration() {
        let state = Arc::new(AudioStatus::new());
        // has_audio=false: the master clock uses the wall-clock path, so paused_nanos matters.
        let (clock, _) = MasterClock::new(48_000, 2, false, state);
        clock.seek_to(10.0); // base set to 10s; counting starts now
        std::thread::sleep(Duration::from_millis(20));
        let before = clock.get_time_sec();
        assert!((before - 10.02).abs() < 0.02, "墙钟应正常前进: {before}");

        // A 1s pause: that time must be subtracted from the wall clock, not jumped over.
        clock.add_pause_duration(Duration::from_millis(1000));
        let after = clock.get_time_sec();
        assert!(
            after <= before + 0.001,
            "暂停时长必须从墙钟扣除: {before} -> {after}"
        );
        assert!(
            after >= before - 0.05,
            "扣除不能过量（最多扣到暂停前的时刻）: {before} -> {after}"
        );
    }

    // rebase only shifts the timeline; it does not reset accumulated samples or
    // wall time: the first frame after a seek sits on its real pts and progress
    // continues from the new base.
    #[test]
    fn rebase_shifts_baseline_without_resetting_progress() {
        let state = Arc::new(AudioStatus::new());
        let (clock, samples) = test_clock(state);
        add_samples(&samples, samples.callback_epoch(), 96_000); // one second accumulated
        samples.reset_for_seek();
        clock.seek_to(10.0); // requested position 10s

        // The decoder picked a keyframe at 9.6s: rebase aligns "now" to the frame pts.
        clock.rebase(9.6);
        assert!(
            (clock.get_time_sec() - 9.6).abs() < 0.01,
            "rebase 后当前时刻应等于首帧 pts: {}",
            clock.get_time_sec()
        );

        // The base shifted (10.0 -> 9.6); later samples keep adding on top instead of restarting at 0.
        add_samples(&samples, samples.callback_epoch(), 48_000); // +0.5s
        assert!(
            (clock.get_time_sec() - 10.1).abs() < 0.06,
            "rebase 后应在新基准上继续推进: {}",
            clock.get_time_sec()
        );
    }

    // The extrapolation cap must follow the actual output period: with a 100ms
    // device period it cannot stay clamped at 50ms, or the clock lags the
    // callbacks and video stutters at every boundary.
    #[test]
    fn extrapolation_cap_follows_output_period() {
        let state = Arc::new(AudioStatus::new());
        let (clock, samples) = test_clock(state);
        add_samples(&samples, samples.callback_epoch(), 96_000); // one second
        clock.set_output_period_frames(4_800); // 100ms @48kHz

        let t0 = clock.get_time_sec();
        std::thread::sleep(Duration::from_millis(70));
        let t1 = clock.get_time_sec();
        assert!(
            t1 - t0 > 0.055,
            "上限应跟随 100ms 缓冲周期（默认 50ms 会截断）: {}",
            t1 - t0
        );
        assert!(t1 - t0 < 0.12, "外推仍须有上限: {}", t1 - t0);
    }

    // The track ends normally (EOF): the sample count stops, so the master clock
    // must take over from the last audible position and keep running. Otherwise
    // the clock freezes, every video frame looks early, pacing stops and the
    // tail plays in fast motion.
    #[test]
    fn audio_eof_hands_over_to_wall_clock_and_keeps_moving() {
        let state = Arc::new(AudioStatus::new());
        let (clock, samples) = MasterClock::new(48_000, 2, true, state.clone());
        add_samples(&samples, samples.callback_epoch(), 96_000); // one second
        assert!((clock.get_time_sec() - 1.0).abs() < 0.06);

        // EOF: the sample count stays at one second and stops advancing.
        state.mark_finished();
        let at_eof = clock.get_time_sec();
        assert!(
            (at_eof - 1.0).abs() < 0.08,
            "接管瞬间必须停在音频结束位置: {at_eof}"
        );

        // After that the master clock must keep advancing in real time (or the video tail fast-forwards).
        std::thread::sleep(Duration::from_millis(50));
        let later = clock.get_time_sec();
        assert!(
            later > at_eof,
            "EOF 后主时钟必须继续走，否则片尾快进: {at_eof} -> {later}"
        );
        assert!(
            (later - at_eof - 0.05).abs() < 0.04,
            "EOF 后应按墙钟实时前进: {later} vs {at_eof}"
        );
    }
}
