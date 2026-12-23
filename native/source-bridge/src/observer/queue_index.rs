//! Lock-free copy of the queue registry's identity fields for the
//! `AudioQueueStart` hook.
//!
//! The registry mutex is also taken by the publishing thread, which calls
//! `AudioQueueGetProperty` on every live queue while holding it. Those calls
//! can wait on Apple's own per-queue lock, for example while a queue is being
//! started or stopped, which is exactly when a song boundary happens. The start
//! hook must not depend on winning that mutex, so it reads a queue's epoch and
//! creation rate from here instead.
//!
//! Only holders of the registry mutex write, so there is one writer at a time.
//! Each slot carries a sequence number that is odd while the slot is being
//! written; a reader accepts a slot only when the number was even and
//! unchanged around its reads, so it never pairs one queue's epoch with
//! another's rate. Each queue keeps its slot for its whole registered life,
//! so a reader scanning the slots never misses it because it moved.
use std::sync::atomic::{AtomicU32, AtomicU64, AtomicUsize, Ordering::SeqCst};

/// Same bound as the registry's live list.
pub(super) const SLOTS: usize = 32;

/// How many times a reader retries a slot that is being written. A write is a
/// handful of stores, so this only runs out if the writer was preempted.
const READ_ATTEMPTS: u32 = 64;

struct Slot {
    seq: AtomicU64,
    pointer: AtomicUsize,
    epoch: AtomicU64,
    hz: AtomicU32,
}

impl Slot {
    const fn new() -> Self {
        Self {
            seq: AtomicU64::new(0),
            pointer: AtomicUsize::new(0),
            epoch: AtomicU64::new(0),
            hz: AtomicU32::new(0),
        }
    }

    /// Writer only: change the slot while readers are told to retry.
    fn write(&self, change: impl FnOnce(&Self)) {
        self.seq.fetch_add(1, SeqCst);
        change(self);
        self.seq.fetch_add(1, SeqCst);
    }

    /// A consistent `(pointer, epoch, hz)`, or `None` if the slot stayed busy.
    fn read(&self) -> Option<(usize, u64, u32)> {
        for _ in 0..READ_ATTEMPTS {
            let before = self.seq.load(SeqCst);
            if before.is_multiple_of(2) {
                let entry = (
                    self.pointer.load(SeqCst),
                    self.epoch.load(SeqCst),
                    self.hz.load(SeqCst),
                );
                if self.seq.load(SeqCst) == before {
                    return Some(entry);
                }
            }
            std::hint::spin_loop();
        }
        None
    }
}

pub(super) struct QueueIndex {
    slots: [Slot; SLOTS],
}

impl QueueIndex {
    pub(super) const fn new() -> Self {
        Self {
            slots: [const { Slot::new() }; SLOTS],
        }
    }

    /// Make the index match the registry's live queues, given as
    /// `(pointer, epoch, creation rate)`. Call only while holding the registry
    /// mutex. Entries past `SLOTS` are left out, like the registry itself.
    pub(super) fn sync(&self, live: &[(usize, u64, u32)]) {
        // The writer is the only one changing slots, so its own plain loads
        // are always consistent.
        let current = |slot: &Slot| (slot.pointer.load(SeqCst), slot.epoch.load(SeqCst));
        // Free the slots of queues that left the registry, or whose address
        // now belongs to a newer queue (a different epoch).
        for slot in &self.slots {
            let (pointer, epoch) = current(slot);
            if pointer != 0 && !live.iter().any(|&(q, e, _)| q == pointer && e == epoch) {
                slot.write(|s| {
                    s.pointer.store(0, SeqCst);
                    s.epoch.store(0, SeqCst);
                    s.hz.store(0, SeqCst);
                });
            }
        }
        for &(q, epoch, hz) in live.iter().filter(|(q, epoch, _)| *q != 0 && *epoch != 0) {
            if let Some(slot) = self.slots.iter().find(|s| current(s).0 == q) {
                // Same queue and epoch (anything else was freed above): only
                // its creation rate can have become known since.
                if slot.hz.load(SeqCst) != hz {
                    slot.write(|s| s.hz.store(hz, SeqCst));
                }
            } else if let Some(slot) = self.slots.iter().find(|s| current(s).0 == 0) {
                slot.write(|s| {
                    s.pointer.store(q, SeqCst);
                    s.epoch.store(epoch, SeqCst);
                    s.hz.store(hz, SeqCst);
                });
            }
        }
    }

    /// The epoch and creation rate (0 when unknown) of a registered queue.
    /// Never blocks; `None` also when its slot stayed busy, which callers
    /// treat like an unregistered queue.
    pub(super) fn lookup(&self, q: usize) -> Option<(u64, u32)> {
        if q == 0 {
            return None;
        }
        self.slots.iter().find_map(|slot| {
            slot.read()
                .filter(|&(pointer, epoch, _)| pointer == q && epoch != 0)
                .map(|(_, epoch, hz)| (epoch, hz))
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn registered_queues_are_found_without_the_registry() {
        let index = QueueIndex::new();
        assert_eq!(index.lookup(0x1000), None);
        index.sync(&[(0x1000, 1, 44100), (0x2000, 2, 0)]);
        assert_eq!(index.lookup(0x1000), Some((1, 44100)));
        // Created before the observer attached: the rate is read elsewhere.
        assert_eq!(index.lookup(0x2000), Some((2, 0)));
        assert_eq!(index.lookup(0x3000), None);
        assert_eq!(index.lookup(0), None);
    }

    #[test]
    fn disposed_and_reused_addresses_follow_the_registry() {
        let index = QueueIndex::new();
        index.sync(&[(0x1000, 1, 44100), (0x2000, 2, 96000)]);
        // 0x1000 was disposed; 0x2000's address now holds a newer queue.
        index.sync(&[(0x2000, 3, 48000)]);
        assert_eq!(index.lookup(0x1000), None);
        assert_eq!(index.lookup(0x2000), Some((3, 48000)));
        // A rate learned later for the same queue is picked up in place.
        index.sync(&[(0x2000, 3, 48000), (0x4000, 4, 0)]);
        assert_eq!(index.lookup(0x4000), Some((4, 0)));
        index.sync(&[(0x2000, 3, 48000), (0x4000, 4, 88200)]);
        assert_eq!(index.lookup(0x4000), Some((4, 88200)));
        index.sync(&[]);
        assert_eq!(index.lookup(0x2000), None);
        assert_eq!(index.lookup(0x4000), None);
    }

    #[test]
    fn a_queue_keeps_its_slot_while_others_come_and_go() {
        let index = QueueIndex::new();
        index.sync(&[(0x1000, 1, 44100), (0x2000, 2, 48000)]);
        let slot_of = |q: usize| {
            index
                .slots
                .iter()
                .position(|s| s.pointer.load(SeqCst) == q)
                .unwrap()
        };
        let before = slot_of(0x2000);
        // Removing the queue ahead of it in the registry must not move it,
        // or a concurrent reader scanning the slots could miss it.
        index.sync(&[(0x2000, 2, 48000), (0x3000, 3, 96000)]);
        assert_eq!(slot_of(0x2000), before);
        assert_eq!(index.lookup(0x3000), Some((3, 96000)));
    }

    #[test]
    fn the_index_never_holds_more_than_its_slots() {
        let index = QueueIndex::new();
        let live: Vec<_> = (1..=40u64)
            .map(|i| (0x1000 * i as usize, i, 44100))
            .collect();
        index.sync(&live);
        assert_eq!(index.lookup(0x1000 * 32), Some((32, 44100)));
        assert_eq!(index.lookup(0x1000 * 33), None);
        // Epoch 0 is never a registered queue.
        let index = QueueIndex::new();
        index.sync(&[(0x1000, 0, 44100)]);
        assert_eq!(index.lookup(0x1000), None);
    }

    #[test]
    fn concurrent_readers_never_see_a_torn_entry() {
        use std::sync::{Arc, atomic::AtomicBool};
        let index = Arc::new(QueueIndex::new());
        index.sync(&[(0x9000, 9, 192000)]);
        let stop = Arc::new(AtomicBool::new(false));
        let reader = {
            let (index, stop) = (index.clone(), stop.clone());
            std::thread::spawn(move || {
                let (mut steady, mut churn) = (0u64, 0u64);
                while !stop.load(SeqCst) {
                    // The steady queue keeps its slot, so it is found with its
                    // own fields unless its slot was busy for every attempt.
                    if let Some(found) = index.lookup(0x9000) {
                        assert_eq!(found, (9, 192000));
                        steady += 1;
                    }
                    // A reused address only ever pairs an epoch with its rate.
                    if let Some((epoch, hz)) = index.lookup(0x5000) {
                        assert_eq!(
                            hz,
                            if epoch.is_multiple_of(2) {
                                48000
                            } else {
                                44100
                            }
                        );
                        churn += 1;
                    }
                }
                (steady, churn)
            })
        };
        for epoch in 10..50_000u64 {
            let hz = if epoch.is_multiple_of(2) {
                48000
            } else {
                44100
            };
            index.sync(&[(0x9000, 9, 192000), (0x5000, epoch, hz)]);
            if epoch.is_multiple_of(3) {
                index.sync(&[(0x9000, 9, 192000)]);
            }
        }
        stop.store(true, SeqCst);
        let (steady, _) = reader.join().unwrap();
        assert!(steady > 0);
    }
}
