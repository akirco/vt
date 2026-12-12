// Handles shared by the threads of one media source.
// These Arcs used to be repeated in VideoThreadCtx / AudioThreadCtx; collecting
// them here lets each thread ctx keep only its own fields and makes the
// construction sites harder to get wrong.
use std::sync::{
    Arc, Condvar, Mutex,
    atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering},
};

use crate::playback::{demux::SeekCtl, pause::PauseGate};

// Combined variants preserve independent failure/completion transitions while
// keeping wall-clock handover one-way and atomic across the audio threads.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
#[non_exhaustive]
pub enum AudioState {
    Active = 0,
    Failed = 1,
    Finished = 2,
    FailedFinished = 3,
    WallAfterFailure = 4,
    WallAfterFinished = 5,
    WallAfterFailureFinished = 6,
}

pub struct AudioStatus(AtomicU8);

impl AudioStatus {
    pub fn new() -> Self {
        Self(AtomicU8::new(AudioState::Active as u8))
    }

    fn decode(value: u8) -> AudioState {
        match value {
            0 => AudioState::Active,
            1 => AudioState::Failed,
            2 => AudioState::Finished,
            3 => AudioState::FailedFinished,
            4 => AudioState::WallAfterFailure,
            5 => AudioState::WallAfterFinished,
            6 => AudioState::WallAfterFailureFinished,
            _ => unreachable!("audio status only stores AudioState discriminants"),
        }
    }

    pub fn state(&self) -> AudioState {
        Self::decode(self.0.load(Ordering::Acquire))
    }

    pub fn is_failed(&self) -> bool {
        matches!(
            self.state(),
            AudioState::Failed
                | AudioState::FailedFinished
                | AudioState::WallAfterFailure
                | AudioState::WallAfterFailureFinished
        )
    }

    pub fn is_finished(&self) -> bool {
        matches!(
            self.state(),
            AudioState::Finished
                | AudioState::FailedFinished
                | AudioState::WallAfterFinished
                | AudioState::WallAfterFailureFinished
        )
    }

    // Returns true only for the first transition to a failed state.
    pub fn mark_failed(&self) -> bool {
        loop {
            let current = self.state();
            let next = match current {
                AudioState::Active => AudioState::Failed,
                AudioState::Finished => AudioState::FailedFinished,
                AudioState::WallAfterFinished => AudioState::WallAfterFailureFinished,
                AudioState::Failed
                | AudioState::FailedFinished
                | AudioState::WallAfterFailure
                | AudioState::WallAfterFailureFinished => return false,
            };
            if self
                .0
                .compare_exchange(
                    current as u8,
                    next as u8,
                    Ordering::AcqRel,
                    Ordering::Acquire,
                )
                .is_ok()
            {
                return true;
            }
        }
    }

    pub fn mark_finished(&self) {
        loop {
            let current = self.state();
            let next = match current {
                AudioState::Active => AudioState::Finished,
                AudioState::Failed => AudioState::FailedFinished,
                AudioState::WallAfterFailure => AudioState::WallAfterFailureFinished,
                AudioState::Finished
                | AudioState::FailedFinished
                | AudioState::WallAfterFinished
                | AudioState::WallAfterFailureFinished => return,
            };
            if self
                .0
                .compare_exchange(
                    current as u8,
                    next as u8,
                    Ordering::AcqRel,
                    Ordering::Acquire,
                )
                .is_ok()
            {
                return;
            }
        }
    }

    pub fn hand_over_to_wall_clock(&self, current: AudioState) -> bool {
        let next = match current {
            AudioState::Failed => AudioState::WallAfterFailure,
            AudioState::Finished => AudioState::WallAfterFinished,
            AudioState::FailedFinished => AudioState::WallAfterFailureFinished,
            AudioState::Active
            | AudioState::WallAfterFailure
            | AudioState::WallAfterFinished
            | AudioState::WallAfterFailureFinished => return false,
        };
        self.0
            .compare_exchange(
                current as u8,
                next as u8,
                Ordering::AcqRel,
                Ordering::Acquire,
            )
            .is_ok()
    }
}

impl Default for AudioStatus {
    fn default() -> Self {
        Self::new()
    }
}

// Runtime counters for one source: summarised once when the source ends, to
// tell apart "slow decode / dropped frames / audio underrun / frequent seeks".
#[derive(Default)]
pub struct SourceStats {
    pub decoded: AtomicU64,
    pub displayed: AtomicU64,
    // Frames dropped for being badly late (excluding those skipped by catch-up)
    pub late_dropped: AtomicU64,
    // Number of catch-up seeks triggered by persistent lateness
    pub catchups: AtomicU64,
    // Invalid data / hardware errors returned by the decoder (EAGAIN
    // backpressure is not counted). It grows when the stream is corrupt or the
    // driver fails, while the picture merely "freezes"; without this counter
    // that is invisible.
    pub decode_errors: AtomicU64,
    // xruns / underruns reported by cpal
    pub xruns: AtomicU64,
    pub underruns: AtomicU64,
    // Audio callback diagnostics: sampled wall-time and seek-reset lock misses.
    pub audio_callback_samples: AtomicU64,
    pub audio_callback_total_ns: AtomicU64,
    pub audio_callback_max_ns: AtomicU64,
    pub audio_counter_lock_contended: AtomicU64,
    // demux read errors (network drop, disk errors, ...). A clean end is not
    // an error. Without this, a broken read looks the same as "playback ended".
    pub read_errors: AtomicU64,
}

impl SourceStats {
    pub fn new() -> Self {
        Self::default()
    }

    /// Read all counters at once for a frontend HUD, instead of one cross-thread load per field.
    pub fn snapshot(&self) -> StatsSnapshot {
        let callback_samples = Self::get(&self.audio_callback_samples);
        let callback_avg_us = Self::get(&self.audio_callback_total_ns)
            .checked_div(callback_samples)
            .unwrap_or(0)
            / 1000;
        StatsSnapshot {
            decoded: Self::get(&self.decoded),
            displayed: Self::get(&self.displayed),
            late_dropped: Self::get(&self.late_dropped),
            catchups: Self::get(&self.catchups),
            xruns: Self::get(&self.xruns),
            underruns: Self::get(&self.underruns),
            decode_errors: Self::get(&self.decode_errors),
            read_errors: Self::get(&self.read_errors),
            audio_callback_samples: callback_samples,
            audio_callback_avg_us: callback_avg_us,
            audio_callback_max_us: Self::get(&self.audio_callback_max_ns) / 1000,
        }
    }

    fn get(c: &AtomicU64) -> u64 {
        c.load(Ordering::Relaxed)
    }

    pub fn summary(&self) -> String {
        let s = self.snapshot();
        format!(
            "decoded={} displayed={} late_dropped={} catchups={} xruns={} underruns={} audio_cb_samples={} audio_cb_avg_us={} audio_cb_max_us={} audio_counter_lock_contended={} decode_errors={} read_errors={}",
            s.decoded,
            s.displayed,
            s.late_dropped,
            s.catchups,
            s.xruns,
            s.underruns,
            s.audio_callback_samples,
            s.audio_callback_avg_us,
            s.audio_callback_max_us,
            Self::get(&self.audio_counter_lock_contended),
            s.decode_errors,
            s.read_errors,
        )
    }
}

/// Consistent snapshot of `SourceStats`; fields map one-to-one to the HUD.
#[derive(Clone, Copy, Debug, Default)]
pub struct StatsSnapshot {
    pub decoded: u64,
    pub displayed: u64,
    pub late_dropped: u64,
    pub catchups: u64,
    pub xruns: u64,
    pub underruns: u64,
    pub decode_errors: u64,
    pub read_errors: u64,
    pub audio_callback_samples: u64,
    pub audio_callback_avg_us: u64,
    pub audio_callback_max_us: u64,
}

pub struct SourceShared {
    // Pause gate (flipped by the UI, awaited by decode threads)
    pub paused: Arc<PauseGate>,
    // Audio lifecycle and clock handover state, so done/dead/handover flags cannot disagree
    pub audio_state: Arc<AudioStatus>,
    // The video thread parks here while waiting for audio to finish; the audio thread wakes it
    pub done_cond: Arc<(Mutex<()>, Condvar)>,
    // Cross-thread seek coordinator
    pub ctl: Arc<SeekCtl>,
    // The source is shutting down: every blocking wait (decode/ring buffer/
    // pause/seek) should exit soon. Once the cpal callback is dropped the ring
    // buffer is no longer drained, so without this flag the audio thread would
    // stay alive forever.
    pub stop: Arc<AtomicBool>,
    // Runtime counters (shared by the video thread, the audio callback and the shutdown log)
    pub stats: Arc<SourceStats>,
}

impl SourceShared {
    pub fn new(
        paused: Arc<PauseGate>,
        audio_state: Arc<AudioStatus>,
        done_cond: Arc<(Mutex<()>, Condvar)>,
        ctl: Arc<SeekCtl>,
        stop: Arc<AtomicBool>,
        stats: Arc<SourceStats>,
    ) -> Self {
        Self {
            paused,
            audio_state,
            done_cond,
            ctl,
            stop,
            stats,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{AudioState, AudioStatus};

    #[test]
    fn failure_and_exit_cleanup_preserve_both_states() {
        let state = AudioStatus::new();
        assert!(state.mark_failed());
        assert!(!state.mark_failed());
        assert!(state.is_failed());
        assert!(!state.is_finished());
        state.mark_finished();

        assert_eq!(state.state(), AudioState::FailedFinished);
        assert!(state.is_failed());
        assert!(state.is_finished());
    }

    #[test]
    fn wall_handover_preserves_failure_state() {
        let state = AudioStatus::new();
        assert!(state.mark_failed());
        assert!(state.hand_over_to_wall_clock(AudioState::Failed));

        assert_eq!(state.state(), AudioState::WallAfterFailure);
        assert!(state.is_failed());
        assert!(!state.is_finished());
        assert!(!state.hand_over_to_wall_clock(AudioState::WallAfterFailure));

        state.mark_finished();
        assert_eq!(state.state(), AudioState::WallAfterFailureFinished);
        assert!(state.is_finished());
    }

    #[test]
    fn normal_completion_transitions_to_wall_clock_once() {
        let state = AudioStatus::new();
        state.mark_finished();
        assert_eq!(state.state(), AudioState::Finished);
        assert!(state.is_finished());
        assert!(state.hand_over_to_wall_clock(AudioState::Finished));
        assert_eq!(state.state(), AudioState::WallAfterFinished);
    }
}
