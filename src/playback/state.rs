//! Playback state shared across sources: handles used by the decode/session
//! layer and the frontend alike.
//!
//! Only data handles and playback controls (pause/seek/volume) live here, no
//! window or event loop. The terminal frontend draws on frame events and uses
//! these methods to react to user input.

use std::{
    cell::RefCell,
    rc::Rc,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU32, Ordering},
        mpsc,
    },
};

use crate::playback::{demux::SeekCtl, frame::YuvFrame, pause::PauseGate};

/// Outlives a single source; fields are updated as sources change. Keeping
/// them grouped avoids passing scattered `Rc<RefCell>` / `Arc` handles
/// around and getting them out of order.
pub struct PlayerState {
    pub stream_handle: Rc<RefCell<Option<crate::playback::AudioStream>>>,
    pub recycle_handle: Rc<RefCell<Option<mpsc::Sender<YuvFrame>>>>,
    pub frame_store: Rc<RefCell<Option<YuvFrame>>>,
    /// Seek coordinator for the current source; empty once it ends or if the source is not seekable.
    pub seek_handle: Rc<RefCell<Option<Arc<SeekCtl>>>>,
    /// Source duration in seconds, 0 when unknown. Used to clamp seeks and show progress.
    pub dur_handle: Rc<RefCell<f64>>,
    pub paused: Arc<PauseGate>,
    /// Volume percentage; 100 is unity gain (the audio callback maps 0..=200 to 0..=2x).
    pub volume: Arc<AtomicU32>,
    pub mute: Arc<AtomicBool>,
}

impl Default for PlayerState {
    fn default() -> Self {
        Self::new()
    }
}

impl PlayerState {
    pub fn new() -> Self {
        Self {
            stream_handle: Rc::new(RefCell::new(None)),
            recycle_handle: Rc::new(RefCell::new(None)),
            frame_store: Rc::new(RefCell::new(None)),
            seek_handle: Rc::new(RefCell::new(None)),
            dur_handle: Rc::new(RefCell::new(0.0)),
            paused: Arc::new(PauseGate::new()),
            volume: Arc::new(AtomicU32::new(100)),
            mute: Arc::new(AtomicBool::new(false)),
        }
    }

    /// Source duration in seconds; 0 when unknown or before playback starts.
    pub fn duration(&self) -> f64 {
        *self.dur_handle.borrow()
    }

    /// Seek to `sec` seconds. Clamped to [0, duration] when the duration is
    /// known; the handle is empty for unseekable sources (yt-dlp pipes) or
    /// after the source ended, so the request is ignored.
    pub fn seek(&self, sec: f64) {
        let dur = self.duration();
        let target = if dur > 0.0 {
            sec.clamp(0.0, dur)
        } else {
            sec.max(0.0)
        };
        if let Some(ctl) = self.seek_handle.borrow().as_ref() {
            ctl.request(target);
        }
    }

    /// Seek forward/backward by `delta` seconds from the current position.
    pub fn seek_by(&self, delta: f64) {
        let current = self
            .frame_store
            .borrow()
            .as_ref()
            .map_or(0.0, |frame| frame.pts_sec);
        self.seek(current + delta);
    }

    /// Adjust the volume (percentage, 0..=200) and return the new value.
    pub fn adjust_volume(&self, delta: i32) -> u32 {
        let current = self.volume.load(Ordering::Relaxed) as i32;
        let next = (current + delta).clamp(0, 200) as u32;
        self.volume.store(next, Ordering::Relaxed);
        next
    }

    /// Current volume percentage.
    pub fn volume(&self) -> u32 {
        self.volume.load(Ordering::Relaxed)
    }

    /// Toggle mute and return the new state.
    pub fn toggle_mute(&self) -> bool {
        let next = !self.mute.load(Ordering::Relaxed);
        self.mute.store(next, Ordering::Relaxed);
        next
    }

    pub fn is_muted(&self) -> bool {
        self.mute.load(Ordering::Relaxed)
    }
}
