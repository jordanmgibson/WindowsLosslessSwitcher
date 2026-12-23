//! Admission closes atomically before shutdown may remove the disposal hook.
//! A probe must retain its lease through queue cleanup and the queue-lifetime
//! guard. An active lease therefore means shutdown is not ready, even after
//! new admission has closed. There is never more than one admitted probe.

use std::sync::atomic::{AtomicUsize, Ordering};

const CLOSED: usize = 1 << (usize::BITS - 1);
const ACTIVE: usize = 1;

pub(super) struct Gate {
    // Only 0, ACTIVE, CLOSED and CLOSED | ACTIVE are reachable.
    state: AtomicUsize,
}

impl Gate {
    pub(super) const fn new() -> Self {
        Self {
            state: AtomicUsize::new(CLOSED),
        }
    }

    pub(super) fn reopen(&self) -> Result<(), ()> {
        match self
            .state
            .compare_exchange(CLOSED, 0, Ordering::AcqRel, Ordering::Acquire)
        {
            Ok(_) | Err(0) => Ok(()),
            // Neither an open nor a closed active lease may be discarded.
            Err(_) => Err(()),
        }
    }

    pub(super) fn acquire(&self) -> Option<Lease<'_>> {
        self.state
            .compare_exchange(0, ACTIVE, Ordering::AcqRel, Ordering::Acquire)
            .ok()
            .map(|_| Lease { gate: self })
    }

    pub(super) fn shutdown_ready(&self) -> bool {
        // Closing and observing activity are one operation. A load followed by
        // a separate close would admit a raw-queue user between those steps.
        self.state.fetch_or(CLOSED, Ordering::AcqRel) & ACTIVE == 0
    }
}

#[must_use = "Retain the lease through probe cleanup and queue-lifetime release"]
pub(super) struct Lease<'a> {
    gate: &'a Gate,
}

impl Drop for Lease<'_> {
    fn drop(&mut self) {
        // Subtract only the sole active bit, preserving concurrent closure.
        self.gate.state.fetch_sub(ACTIVE, Ordering::AcqRel);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Barrier, mpsc};

    #[test]
    fn shutdown_closes_admission_but_cannot_retire_an_active_probe() {
        let gate = Gate::new();
        assert!(gate.acquire().is_none());
        assert!(gate.shutdown_ready());
        gate.reopen().unwrap();
        let lease = gate.acquire().unwrap();
        assert!(gate.acquire().is_none());
        assert!(gate.reopen().is_err());
        assert!(!gate.shutdown_ready());
        assert!(gate.acquire().is_none());
        assert!(gate.reopen().is_err());
        assert!(!gate.shutdown_ready());
        drop(lease);
        assert!(gate.shutdown_ready());
        assert!(gate.acquire().is_none());
        gate.reopen().unwrap();
        gate.reopen().unwrap();
        let next = gate.acquire().unwrap();
        drop(next);
        assert!(gate.shutdown_ready());
    }

    #[test]
    fn acquire_racing_shutdown_cannot_report_ready_while_a_lease_is_held() {
        for _ in 0..64 {
            let gate = Arc::new(Gate::new());
            gate.reopen().unwrap();
            let barrier = Arc::new(Barrier::new(2));
            let (admitted_tx, admitted_rx) = mpsc::sync_channel(1);
            let (release_tx, release_rx) = mpsc::sync_channel(0);
            let probe_gate = gate.clone();
            let probe_barrier = barrier.clone();
            let probe = std::thread::spawn(move || {
                probe_barrier.wait();
                let lease = probe_gate.acquire();
                admitted_tx.send(lease.is_some()).unwrap();
                // Retain the lease until the other thread has checked the
                // shutdown result; early Drop could mask an admission race.
                release_rx.recv().unwrap();
                drop(lease);
            });
            barrier.wait();
            let ready = gate.shutdown_ready();
            let admitted = admitted_rx.recv().unwrap();
            assert_eq!(ready, !admitted);
            assert!(gate.acquire().is_none());
            if admitted {
                assert!(gate.reopen().is_err());
                assert!(!gate.shutdown_ready());
            }
            release_tx.send(()).unwrap();
            probe.join().unwrap();
            assert!(gate.shutdown_ready());
            assert!(gate.acquire().is_none());
            gate.reopen().unwrap();
            assert!(gate.acquire().is_some());
            assert!(gate.shutdown_ready());
        }
    }

    #[test]
    fn unwinding_probe_releases_its_lease_without_reopening_admission() {
        let gate = Gate::new();
        gate.reopen().unwrap();
        let failure = std::panic::catch_unwind(|| {
            let _lease = gate.acquire().unwrap();
            assert!(!gate.shutdown_ready());
            panic!("Synthetic failure while retaining probe admission");
        });
        assert!(failure.is_err());
        assert!(gate.acquire().is_none());
        assert!(gate.shutdown_ready());
        gate.reopen().unwrap();
        let lease = gate.acquire().unwrap();
        drop(lease);
        assert!(gate.shutdown_ready());
    }
}
