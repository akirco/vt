//! Event boundary between the playback core and the frontend: a single wake-up
//! signal, not a generic rendering abstraction.
//!
//! The core knows nothing about terminals, graphics protocols or event loops:
//! after posting a frame/end message the decode thread calls `wake()` and the
//! frontend decides what to do (poll, request a redraw, or nothing).

use std::sync::Arc;

/// Built by the frontend when it assembles the player; passed to `SourceSession` and the video decode thread.
pub struct FrontendBridge {
    wake: Arc<dyn Fn() + Send + Sync>,
}

impl FrontendBridge {
    pub fn new(wake: impl Fn() + Send + Sync + 'static) -> Self {
        Self {
            wake: Arc::new(wake),
        }
    }

    /// A new frame (or end message) entered the UI channel: wake the frontend event loop.
    #[inline]
    pub fn wake(&self) {
        (self.wake)();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    // The core only calls the injected callback and holds no frontend handle.
    #[test]
    fn wake_uses_the_injected_notifier() {
        let calls = Arc::new(AtomicUsize::new(0));
        let counter = calls.clone();
        let bridge = FrontendBridge::new(move || {
            counter.fetch_add(1, Ordering::Relaxed);
        });
        bridge.wake();
        bridge.wake();
        assert_eq!(calls.load(Ordering::Relaxed), 2);
    }
}
