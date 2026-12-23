//! One-shot restoration obligations for the experimental queue-mode probe.
//! The owner must mark each obligation before the corresponding native call.
//! Operations return native statuses and must never unwind; this guard also
//! runs while an unrelated Rust body is already unwinding.

pub(super) trait Operations {
    fn pause(&mut self) -> i32;
    fn restore(&mut self) -> i32;
    fn restart(&mut self) -> i32;
    fn free(&mut self) -> i32;
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct Report {
    pub(super) pause: Option<i32>,
    pub(super) restore: Option<i32>,
    pub(super) restart: Option<i32>,
    pub(super) free: Option<i32>,
}

pub(super) struct Guard<O: Operations> {
    operations: O,
    pause_before_restore: bool,
    need_restore: bool,
    need_restart: bool,
    has_buffer: bool,
    completed: bool,
    report: Report,
}

impl<O: Operations> Guard<O> {
    pub(super) fn new(operations: O, pause_before_restore: bool) -> Self {
        Self {
            operations,
            pause_before_restore,
            need_restore: false,
            need_restart: false,
            has_buffer: false,
            completed: false,
            report: Report::default(),
        }
    }

    pub(super) fn ops_mut(&mut self) -> &mut O {
        assert!(!self.completed, "Queue cleanup has already completed");
        &mut self.operations
    }

    pub(super) fn set_buffer_owned(&mut self) {
        assert!(!self.completed, "Queue cleanup has already completed");
        self.has_buffer = true;
    }

    pub(super) fn pause_attempted(&mut self) {
        assert!(!self.completed, "Queue cleanup has already completed");
        // A rejected pause can still leave ambiguous native state.
        self.need_restart = true;
    }

    pub(super) fn mode_attempted(&mut self) {
        assert!(!self.completed, "Queue cleanup has already completed");
        // A rejected mode setter does not prove that nothing changed.
        self.need_restore = true;
    }

    pub(super) fn cleanup(&mut self) -> Report {
        if self.completed {
            return self.report;
        }
        // Consume every obligation before native work. Neither a failed status
        // nor Drop can issue a second attempt against uncertain native state.
        let restore = std::mem::take(&mut self.need_restore);
        let restart = std::mem::take(&mut self.need_restart);
        let free = std::mem::take(&mut self.has_buffer);
        self.completed = true;

        if restore {
            if self.pause_before_restore {
                self.report.pause = Some(self.operations.pause());
            }
            // Even a failed pause must not suppress restoration or freeing.
            self.report.restore = Some(self.operations.restore());
        }
        if restart && (!restore || self.report.restore == Some(0)) {
            self.report.restart = Some(self.operations.restart());
        }
        // A failed restore leaves mode unknown: do not restart in that mode.
        // Free the owned diagnostic buffer regardless of prior status failures.
        if free {
            self.report.free = Some(self.operations.free());
        }
        self.report
    }
}

impl<O: Operations> Drop for Guard<O> {
    fn drop(&mut self) {
        if !self.completed && (self.need_restore || self.need_restart || self.has_buffer) {
            self.cleanup();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{cell::RefCell, rc::Rc};

    #[derive(Clone)]
    struct Fake {
        calls: Rc<RefCell<Vec<&'static str>>>,
        statuses: [i32; 4],
    }
    impl Fake {
        fn new(statuses: [i32; 4]) -> Self {
            Self {
                calls: Rc::new(RefCell::new(Vec::new())),
                statuses,
            }
        }
        fn call(&self, name: &'static str, index: usize) -> i32 {
            self.calls.borrow_mut().push(name);
            self.statuses[index]
        }
    }
    impl Operations for Fake {
        fn pause(&mut self) -> i32 {
            self.call("pause", 0)
        }
        fn restore(&mut self) -> i32 {
            self.call("restore", 1)
        }
        fn restart(&mut self) -> i32 {
            self.call("restart", 2)
        }
        fn free(&mut self) -> i32 {
            self.call("free", 3)
        }
    }

    fn armed(fake: Fake) -> Guard<Fake> {
        let mut guard = Guard::new(fake, true);
        guard.set_buffer_owned();
        guard.pause_attempted();
        guard.mode_attempted();
        guard
    }

    #[test]
    fn unwinding_body_restores_then_restarts_and_frees_once() {
        let fake = Fake::new([0; 4]);
        let calls = fake.calls.clone();
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
            let _guard = armed(fake);
            panic!("Synthetic failure after the native mode attempt");
        }));
        assert!(result.is_err());
        assert_eq!(*calls.borrow(), ["pause", "restore", "restart", "free"]);
    }

    #[test]
    fn failed_pause_does_not_suppress_restore_restart_or_free() {
        let fake = Fake::new([-1, 0, 0, 0]);
        let calls = fake.calls.clone();
        let mut guard = armed(fake);
        assert_eq!(
            guard.cleanup(),
            Report {
                pause: Some(-1),
                restore: Some(0),
                restart: Some(0),
                free: Some(0),
            }
        );
        assert_eq!(*calls.borrow(), ["pause", "restore", "restart", "free"]);
    }

    #[test]
    fn failed_restore_never_restarts_unknown_mode_but_frees_buffer() {
        for status in [-1, 1] {
            let fake = Fake::new([0, status, 0, 0]);
            let calls = fake.calls.clone();
            let mut guard = armed(fake);
            let report = guard.cleanup();
            assert_eq!(report.restore, Some(status));
            assert_eq!(report.restart, None);
            assert_eq!(report.free, Some(0));
            drop(guard);
            assert_eq!(*calls.borrow(), ["pause", "restore", "free"]);
        }
    }

    #[test]
    fn failed_restart_does_not_suppress_free_or_trigger_a_retry() {
        let fake = Fake::new([0, 0, -7, -9]);
        let calls = fake.calls.clone();
        let mut guard = armed(fake);
        let report = guard.cleanup();
        assert_eq!(report.restart, Some(-7));
        assert_eq!(report.free, Some(-9));
        assert_eq!(guard.cleanup(), report);
        drop(guard);
        assert_eq!(*calls.borrow(), ["pause", "restore", "restart", "free"]);
    }

    #[test]
    fn pause_attempt_before_failed_pause_restarts_without_mode_restore() {
        let fake = Fake::new([-4, 0, 0, 0]);
        let calls = fake.calls.clone();
        let mut guard = Guard::new(fake, true);
        guard.set_buffer_owned();
        guard.pause_attempted();
        assert_eq!(guard.ops_mut().pause(), -4);
        let report = guard.cleanup();
        assert_eq!(report.pause, None);
        assert_eq!(report.restore, None);
        assert_eq!(report.restart, Some(0));
        assert_eq!(report.free, Some(0));
        assert_eq!(*calls.borrow(), ["pause", "restart", "free"]);
    }

    #[test]
    fn mode_attempt_before_rejected_set_still_requires_restoration() {
        let fake = Fake::new([0; 4]);
        let calls = fake.calls.clone();
        let mut guard = Guard::new(fake, false);
        guard.mode_attempted();
        let report = guard.cleanup();
        assert_eq!(report.pause, None);
        assert_eq!(report.restore, Some(0));
        assert_eq!(report.restart, None);
        assert_eq!(report.free, None);
        assert_eq!(*calls.borrow(), ["restore"]);
    }

    #[test]
    fn untouched_guard_has_no_effect_and_explicit_cleanup_is_idempotent() {
        let fake = Fake::new([0; 4]);
        let calls = fake.calls.clone();
        drop(Guard::new(fake.clone(), true));
        assert!(calls.borrow().is_empty());
        let mut guard = armed(fake);
        guard.ops_mut().statuses[3] = -3;
        let report = guard.cleanup();
        assert_eq!(report.free, Some(-3));
        assert_eq!(guard.cleanup(), report);
        drop(guard);
        assert_eq!(*calls.borrow(), ["pause", "restore", "restart", "free"]);
    }
}
