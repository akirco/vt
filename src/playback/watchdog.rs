//! Read-timeout watchdog: the interrupt callback lives with the Input and is
//! polled on every subsequent read.
//!
//! Opening uses an absolute deadline; after a successful open it does not
//! disarm but switches to "playback" mode: demux calls refresh() before each
//! blocking read, so the interrupt only fires when a single read goes 20s
//! without data. That means:
//! - a long video that keeps delivering data is never cut off by a 20s clock;
//! - a paused UI blocking demux on a channel send is not misjudged, because no
//!   read is running;
//! - a stalled yt-dlp pipe or a half-open TCP connection is interrupted after
//!   20s.

use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

#[derive(Clone)]
pub struct ReadWatchdog {
    base: Instant,
    deadline_ms: Arc<AtomicU64>,
    armed: Arc<AtomicBool>,
    timeout_ms: u64,
}

impl ReadWatchdog {
    pub(crate) fn new(timeout: Duration) -> Self {
        let base = Instant::now();
        Self {
            base,
            deadline_ms: Arc::new(AtomicU64::new(timeout.as_millis() as u64)),
            armed: Arc::new(AtomicBool::new(true)),
            timeout_ms: timeout.as_millis() as u64,
        }
    }

    fn now_ms(&self) -> u64 {
        self.base.elapsed().as_millis() as u64
    }

    // Enter playback: stay armed but reset the deadline to the read timeout.
    pub(crate) fn arm_playback(&self) {
        self.armed.store(true, Ordering::Relaxed);
        self.refresh();
    }

    // Called by demux before each blocking read: reset the "no data" deadline.
    pub fn refresh(&self) {
        let next = self.now_ms() + self.timeout_ms;
        self.deadline_ms.store(next, Ordering::Relaxed);
    }

    pub(crate) fn disarm(&self) {
        self.armed.store(false, Ordering::Relaxed);
    }

    pub(crate) fn interrupt_flag(&self) -> impl FnMut() -> bool + Send + 'static {
        let deadline = self.deadline_ms.clone();
        let armed = self.armed.clone();
        let base = self.base;
        move || {
            armed.load(Ordering::Relaxed)
                && base.elapsed().as_millis() as u64 >= deadline.load(Ordering::Relaxed)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::ReadWatchdog;
    use std::time::Duration;

    // The interrupt must fire after the timeout and stop after disarm.
    // Key point: sleep past the timeout, unlike the old test that only slept
    // 5ms (which passed even with a completely broken disarm under a 20s
    // deadline).
    #[test]
    fn watchdog_fires_then_disarm_stops() {
        let w = ReadWatchdog::new(Duration::from_millis(10));
        let mut probe = w.interrupt_flag();
        assert!(!probe(), "刚创建时不应触发");
        std::thread::sleep(Duration::from_millis(30));
        assert!(probe(), "超时后必须请求中断");
        w.disarm();
        assert!(!probe(), "disarm 后不得再触发");
    }

    // During playback refresh pushes the "no data" deadline forward.
    #[test]
    fn refresh_extends_deadline() {
        let w = ReadWatchdog::new(Duration::from_millis(80));
        let mut probe = w.interrupt_flag();
        std::thread::sleep(Duration::from_millis(50));
        assert!(!probe());
        w.refresh();
        std::thread::sleep(Duration::from_millis(50));
        assert!(!probe(), "refresh 后应重新计时");
        std::thread::sleep(Duration::from_millis(120));
        assert!(probe(), "refresh 后再次超时必须触发");
    }
}
