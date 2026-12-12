// Pause gate: the cross-thread "paused" flag and its wake-up primitive.
// The UI thread flips the state and wakes waiters; decode threads block while
// paused. Keeping it in one named type avoids scattering
// Arc<(Mutex<bool>, Condvar)> tuples and lets the "notify can be lost"
// argument live in one place.
use std::{
    sync::{
        Condvar, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

// Poll interval while waiting: a seek's notify can fire just before the waiter
// enters the wait, so waking periodically re-checks the state. 50ms is fine
// for interactive latency and barely wakes an idle thread.
const POLL_INTERVAL: Duration = Duration::from_millis(50);

pub struct PauseGate {
    paused: AtomicBool,
    lock: Mutex<()>,
    cond: Condvar,
}

pub(crate) enum PauseWait {
    NotPaused,
    Resumed(Duration),
    Interrupted,
}

impl PauseGate {
    pub fn new() -> Self {
        Self {
            paused: AtomicBool::new(false),
            lock: Mutex::new(()),
            cond: Condvar::new(),
        }
    }

    // Whether playback is currently paused.
    pub fn is_paused(&self) -> bool {
        self.paused.load(Ordering::Acquire)
    }

    // Flip the paused state and wake waiters, returning the new value (used by
    // the UI thread). The state change and the notify happen in the same
    // critical section, so waiters cannot miss the notification.
    pub fn toggle(&self) -> bool {
        let _guard = self.lock.lock().unwrap_or_else(|e| e.into_inner());
        let now = !self.paused.load(Ordering::Relaxed);
        self.paused.store(now, Ordering::Release);
        self.cond.notify_all();
        now
    }

    // Reset to unpaused and wake waiters (used when switching sources).
    pub fn reset(&self) {
        let _guard = self.lock.lock().unwrap_or_else(|e| e.into_inner());
        self.paused.store(false, Ordering::Release);
        self.cond.notify_all();
    }

    // Wake waiters without changing state: a seek must wake a paused decode thread immediately.
    pub fn wake(&self) {
        self.cond.notify_all();
    }

    // Block while paused. `interrupted` is called while waiting (holding the
    // lock); returning true aborts the wait (a new seek arrived) and this
    // function then returns true. The periodic re-check covers a notify that
    // fires just before the waiter enters the wait.
    pub fn wait_while_paused(&self, interrupted: impl Fn() -> bool) -> bool {
        matches!(
            self.wait_while_paused_for(interrupted),
            PauseWait::Interrupted
        )
    }

    pub(crate) fn wait_while_paused_for(&self, interrupted: impl Fn() -> bool) -> PauseWait {
        if !self.paused.load(Ordering::Acquire) {
            return PauseWait::NotPaused;
        }

        let started = Instant::now();
        let mut guard = self.lock.lock().unwrap_or_else(|e| e.into_inner());
        while self.paused.load(Ordering::Relaxed) {
            if interrupted() {
                return PauseWait::Interrupted;
            }
            // Waiters also recover poisoned data: poisoning only records the panic that held the lock.
            let (g, _) = self
                .cond
                .wait_timeout(guard, POLL_INTERVAL)
                .unwrap_or_else(|e| e.into_inner());
            guard = g;
        }
        PauseWait::Resumed(started.elapsed())
    }
}

impl Default for PauseGate {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unpaused_fast_path_does_not_wait_or_report_pause_time() {
        let gate = PauseGate::new();

        assert!(matches!(
            gate.wait_while_paused_for(|| false),
            PauseWait::NotPaused
        ));
    }

    #[test]
    fn paused_wait_can_be_interrupted() {
        let gate = PauseGate::new();
        assert!(gate.toggle());
        assert!(matches!(
            gate.wait_while_paused_for(|| true),
            PauseWait::Interrupted
        ));

        assert!(!gate.toggle());
        assert!(matches!(
            gate.wait_while_paused_for(|| false),
            PauseWait::NotPaused
        ));
    }

    #[test]
    fn paused_wait_reports_elapsed_time_after_resume() {
        let gate = std::sync::Arc::new(PauseGate::new());
        assert!(gate.toggle());
        let waiting_gate = gate.clone();
        let (entered_tx, entered_rx) = std::sync::mpsc::channel();
        let waiter = std::thread::spawn(move || {
            waiting_gate.wait_while_paused_for(|| {
                entered_tx.send(()).expect("resumer is waiting");
                false
            })
        });

        entered_rx.recv().expect("waiter entered pause gate");
        assert!(!gate.toggle());
        assert!(matches!(
            waiter.join().expect("waiter exited"),
            PauseWait::Resumed(_)
        ));
    }
}
