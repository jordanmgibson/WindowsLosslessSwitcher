//! Start hold at song boundaries.
//!
//! Apple creates the next song's queue well before it plays (up to ~78 s for
//! gapless prebuffering) and calls `AudioQueueStart` at the boundary. When that
//! queue's encoded rate differs from the rate the output currently serves, the
//! hook delays that one start until the controller reports it has set the
//! output (at most `BOUNDARY_HOLD_MAX_MS`). The original call then runs with its
//! arguments unchanged, so the song's first sample plays at the new rate. No
//! audio is read, and a hold that runs out simply lets playback start.
use apple_wrapper_probe::bridge_protocol::{
    BOUNDARY_HOLD_MAX_MS, BoundaryLease, BoundaryReport, boundary_hold_needed, qpc_us,
};
use std::{
    sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering},
    thread,
    time::{Duration, Instant},
};
use windows::Win32::{
    Foundation::HANDLE,
    System::{
        SystemInformation::GetTickCount64,
        Threading::{CreateEventW, SetEvent, WaitForSingleObject},
    },
};

static ENABLED: AtomicBool = AtomicBool::new(false);
static MATCHED_HZ: AtomicU32 = AtomicU32::new(0);
static RELEASED_EPOCH: AtomicU64 = AtomicU64::new(0);
static RELEASED_SINCE_MS: AtomicU64 = AtomicU64::new(0);
static RELEASED_SINCE_QPC_US: AtomicU64 = AtomicU64::new(0);
static HELD_EPOCH: AtomicU64 = AtomicU64::new(0);
static HELD_HZ: AtomicU32 = AtomicU32::new(0);
static HELD_SINCE_MS: AtomicU64 = AtomicU64::new(0);
static HOLDS: AtomicU64 = AtomicU64::new(0);
static RELEASED: AtomicU64 = AtomicU64::new(0);
static TIMED_OUT: AtomicU64 = AtomicU64::new(0);
static SKIPPED_BUSY: AtomicU64 = AtomicU64::new(0);
static LAST_HOLD_US: AtomicU64 = AtomicU64::new(0);
static MAX_HOLD_US: AtomicU64 = AtomicU64::new(0);
static STARTS: AtomicU64 = AtomicU64::new(0);
static LOOKUP_BUSY: AtomicU64 = AtomicU64::new(0);
static LOOKUP_UNKNOWN: AtomicU64 = AtomicU64::new(0);
static MAX_LOOKUP_US: AtomicU64 = AtomicU64::new(0);
static START_RECORDS_DEFERRED: AtomicU64 = AtomicU64::new(0);
static LAST_START_EPOCH: AtomicU64 = AtomicU64::new(0);
static LAST_START_HZ: AtomicU32 = AtomicU32::new(0);
static LAST_START_MS: AtomicU64 = AtomicU64::new(0);
static HELD_SINCE_QPC_US: AtomicU64 = AtomicU64::new(0);
static LAST_HOLD_EPOCH: AtomicU64 = AtomicU64::new(0);
static LAST_RELEASE_SEEN_QPC_US: AtomicU64 = AtomicU64::new(0);
static HOLD_WRITTEN_QPC_US: AtomicU64 = AtomicU64::new(0);
static LEASE_RELEASE_READ_QPC_US: AtomicU64 = AtomicU64::new(0);
/// The two stamps above, copied when a hold ends so they always match
/// `LAST_HOLD_EPOCH` in a report.
static LAST_HOLD_WRITTEN_QPC_US: AtomicU64 = AtomicU64::new(0);
static LAST_LEASE_RELEASE_READ_QPC_US: AtomicU64 = AtomicU64::new(0);
/// Unnamed auto-reset event that wakes the publishing thread. Created once and
/// kept for the agent's lifetime, like the hook trampolines.
static WAKE: AtomicUsize = AtomicUsize::new(0);
/// Unnamed auto-reset event that wakes the hold thread when a start is held
/// (and when holds are disabled). Kept for the agent's lifetime, like `WAKE`.
static HOLD_WAKE: AtomicUsize = AtomicUsize::new(0);

/// Reset for a new observer session. Holds stay off unless `enabled`.
pub(super) fn configure(enabled: bool) {
    ENABLED.store(false, Ordering::Release);
    MATCHED_HZ.store(0, Ordering::Release);
    RELEASED_EPOCH.store(0, Ordering::Release);
    RELEASED_SINCE_MS.store(0, Ordering::Release);
    RELEASED_SINCE_QPC_US.store(0, Ordering::Release);
    for counter in [
        &HOLDS,
        &RELEASED,
        &TIMED_OUT,
        &SKIPPED_BUSY,
        &LAST_HOLD_US,
        &MAX_HOLD_US,
        &STARTS,
        &LOOKUP_BUSY,
        &LOOKUP_UNKNOWN,
        &MAX_LOOKUP_US,
        &START_RECORDS_DEFERRED,
        &LAST_START_EPOCH,
        &LAST_START_MS,
        &HELD_SINCE_QPC_US,
        &LAST_HOLD_EPOCH,
        &LAST_RELEASE_SEEN_QPC_US,
        &HOLD_WRITTEN_QPC_US,
        &LEASE_RELEASE_READ_QPC_US,
        &LAST_HOLD_WRITTEN_QPC_US,
        &LAST_LEASE_RELEASE_READ_QPC_US,
    ] {
        counter.store(0, Ordering::Release);
    }
    LAST_START_HZ.store(0, Ordering::Release);
    for slot in [&WAKE, &HOLD_WAKE] {
        if enabled
            && slot.load(Ordering::Acquire) == 0
            && let Ok(event) = unsafe { CreateEventW(None, false, false, None) }
        {
            slot.store(event.0 as usize, Ordering::Release);
        }
    }
    // Without its wake events the controller could not hear about a hold in time.
    ENABLED.store(
        enabled && WAKE.load(Ordering::Acquire) != 0 && HOLD_WAKE.load(Ordering::Acquire) != 0,
        Ordering::Release,
    );
}

/// Stop holding. Any start currently held is released at once.
pub(super) fn disable() {
    ENABLED.store(false, Ordering::Release);
    wake();
    signal(&HOLD_WAKE);
}

pub(super) fn enabled() -> bool {
    ENABLED.load(Ordering::Acquire)
}

/// Apply the controller's latest lease. A lease without boundary state means
/// the output rate is unknown, so nothing is held.
pub(super) fn update_from_lease(lease: Option<BoundaryLease>) {
    let lease = lease.unwrap_or_default();
    // Taken before the release is published, so the hook cannot end the hold
    // (and a new one begin) between this read and the stamp below.
    let (now, held) = (qpc_us(), HELD_EPOCH.load(Ordering::Acquire));
    MATCHED_HZ.store(lease.matched_source_hz, Ordering::Release);
    // A plain store: hold epochs are queue epochs, and a queue created earlier
    // can start after a later one, so a released epoch may go down.
    if held != 0
        && lease.released_epoch == held
        && lease.released_since_ms == HELD_SINCE_MS.load(Ordering::Acquire)
        && lease.released_since_qpc_us != 0
        && lease.released_since_qpc_us == HELD_SINCE_QPC_US.load(Ordering::Acquire)
    {
        let _ =
            LEASE_RELEASE_READ_QPC_US.compare_exchange(0, now, Ordering::AcqRel, Ordering::Acquire);
    }
    RELEASED_SINCE_MS.store(lease.released_since_ms, Ordering::Release);
    RELEASED_SINCE_QPC_US.store(lease.released_since_qpc_us, Ordering::Release);
    RELEASED_EPOCH.store(lease.released_epoch, Ordering::Release);
}

/// The hold thread finished its first write of the hold `epoch`.
pub(super) fn note_hold_written(epoch: u64) {
    let now = qpc_us();
    if HELD_EPOCH.load(Ordering::Acquire) == epoch {
        let _ = HOLD_WRITTEN_QPC_US.compare_exchange(0, now, Ordering::AcqRel, Ordering::Acquire);
    }
}

/// The matched rate and released epoch the hook compares against.
#[cfg(test)]
pub(super) fn lease_state() -> (u32, u64) {
    (
        MATCHED_HZ.load(Ordering::Acquire),
        RELEASED_EPOCH.load(Ordering::Acquire),
    )
}

pub(super) fn held_epoch() -> u64 {
    HELD_EPOCH.load(Ordering::Acquire)
}

/// How many starts were held this observer session.
pub(super) fn holds() -> u64 {
    HOLDS.load(Ordering::Acquire)
}

pub(super) fn report() -> Option<BoundaryReport> {
    enabled().then(|| BoundaryReport {
        held_epoch: HELD_EPOCH.load(Ordering::Acquire),
        held_hz: HELD_HZ.load(Ordering::Acquire),
        held_since_ms: HELD_SINCE_MS.load(Ordering::Acquire),
        holds: HOLDS.load(Ordering::Acquire),
        released: RELEASED.load(Ordering::Acquire),
        timed_out: TIMED_OUT.load(Ordering::Acquire),
        skipped_busy: SKIPPED_BUSY.load(Ordering::Acquire),
        last_hold_us: LAST_HOLD_US.load(Ordering::Acquire),
        max_hold_us: MAX_HOLD_US.load(Ordering::Acquire),
        starts: STARTS.load(Ordering::Acquire),
        lookup_busy: LOOKUP_BUSY.load(Ordering::Acquire),
        lookup_unknown: LOOKUP_UNKNOWN.load(Ordering::Acquire),
        max_lookup_us: MAX_LOOKUP_US.load(Ordering::Acquire),
        start_records_deferred: START_RECORDS_DEFERRED.load(Ordering::Acquire),
        last_start_epoch: LAST_START_EPOCH.load(Ordering::Acquire),
        last_start_hz: LAST_START_HZ.load(Ordering::Acquire),
        last_start_ms: LAST_START_MS.load(Ordering::Acquire),
        held_since_qpc_us: HELD_SINCE_QPC_US.load(Ordering::Acquire),
        published_qpc_us: 0,
        last_hold_epoch: LAST_HOLD_EPOCH.load(Ordering::Acquire),
        last_release_seen_qpc_us: LAST_RELEASE_SEEN_QPC_US.load(Ordering::Acquire),
        hold_written_qpc_us: LAST_HOLD_WRITTEN_QPC_US.load(Ordering::Acquire),
        lease_release_read_qpc_us: LAST_LEASE_RELEASE_READ_QPC_US.load(Ordering::Acquire),
    })
}

/// What the start hook learned about the starting queue.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Lookup {
    /// Holds are off, or there was no queue.
    Off,
    Found {
        epoch: u64,
        hz: u32,
    },
    /// The queue was unknown and the registry stayed busy.
    Busy,
    /// No usable encoded rate, or the registry could not track the queue.
    Unknown,
}

/// Count one `AudioQueueStart` and how its lookup went.
pub(super) fn note_start(lookup: Lookup, took: Duration, at_ms: u64) {
    if !enabled() || lookup == Lookup::Off {
        return;
    }
    STARTS.fetch_add(1, Ordering::AcqRel);
    MAX_LOOKUP_US.fetch_max(micros(took), Ordering::AcqRel);
    let (epoch, hz) = match lookup {
        Lookup::Found { epoch, hz } => (epoch, hz),
        Lookup::Busy => {
            LOOKUP_BUSY.fetch_add(1, Ordering::AcqRel);
            (0, 0)
        }
        Lookup::Unknown | Lookup::Off => {
            LOOKUP_UNKNOWN.fetch_add(1, Ordering::AcqRel);
            (0, 0)
        }
    };
    LAST_START_EPOCH.store(epoch, Ordering::Release);
    LAST_START_HZ.store(hz, Ordering::Release);
    LAST_START_MS.store(at_ms, Ordering::Release);
}

pub(super) fn note_start_deferred() {
    if enabled() {
        START_RECORDS_DEFERRED.fetch_add(1, Ordering::AcqRel);
    }
}

fn micros(duration: Duration) -> u64 {
    u64::try_from(duration.as_micros()).unwrap_or(u64::MAX)
}

/// Sleep the publishing thread until woken or `timeout_ms` passes.
pub(super) fn wait(timeout_ms: u32) {
    wait_on(&WAKE, timeout_ms);
}

/// Sleep the hold thread until a start is held or `timeout_ms` passes.
pub(super) fn wait_for_hold(timeout_ms: u32) {
    wait_on(&HOLD_WAKE, timeout_ms);
}

fn wait_on(slot: &AtomicUsize, timeout_ms: u32) {
    match slot.load(Ordering::Acquire) {
        0 => thread::sleep(Duration::from_millis(u64::from(timeout_ms))),
        event => unsafe {
            let _ = WaitForSingleObject(HANDLE(event as *mut _), timeout_ms);
        },
    }
}

/// Wake the publishing thread now.
pub(super) fn wake() {
    signal(&WAKE);
}

fn signal(slot: &AtomicUsize) {
    let event = slot.load(Ordering::Acquire);
    if event != 0 {
        unsafe {
            let _ = SetEvent(HANDLE(event as *mut _));
        }
    }
}

/// Called from the `AudioQueueStart` hook before the original call, outside
/// every registry lock. `alive` reports whether the observer is still running.
pub(super) fn hold_start(epoch: u64, hz: u32, alive: impl Fn() -> bool) {
    if !enabled() || epoch == 0 || !boundary_hold_needed(hz, MATCHED_HZ.load(Ordering::Acquire)) {
        return;
    }
    // One hold at a time. A second concurrent start proceeds unheld.
    if HELD_EPOCH
        .compare_exchange(0, epoch, Ordering::AcqRel, Ordering::Acquire)
        .is_err()
    {
        SKIPPED_BUSY.fetch_add(1, Ordering::AcqRel);
        return;
    }
    // Before the rate: a report is published only once its rate is set, so
    // it always carries this hold's start time.
    HOLD_WRITTEN_QPC_US.store(0, Ordering::Release);
    LEASE_RELEASE_READ_QPC_US.store(0, Ordering::Release);
    // Keep the stamp unique even if two starts land within one QPC microsecond.
    // A prior release of this same queue must never release its next start.
    let now_qpc = qpc_us();
    let previous = HELD_SINCE_QPC_US
        .fetch_update(Ordering::AcqRel, Ordering::Acquire, |previous| {
            Some(now_qpc.max(previous.saturating_add(1)))
        })
        .unwrap();
    let since_qpc = now_qpc.max(previous.saturating_add(1));
    let since_ms = unsafe { GetTickCount64() };
    HELD_SINCE_MS.store(since_ms, Ordering::Release);
    // Also before the rate, so any report that has a rate counts this hold.
    HOLDS.fetch_add(1, Ordering::AcqRel);
    HELD_HZ.store(hz, Ordering::Release);
    // The hold thread publishes the hold; the publishing thread is told only
    // when the hold ends. With the shared-memory channel the hook reads the
    // release itself, so the hold thread never applies a lease meanwhile.
    signal(&HOLD_WAKE);
    let (released, held) = wait_for_release(
        epoch,
        Duration::from_millis(BOUNDARY_HOLD_MAX_MS),
        || {
            super::shared::poll_release();
            if RELEASED_SINCE_QPC_US.load(Ordering::Acquire) == since_qpc
                && RELEASED_SINCE_MS.load(Ordering::Acquire) == since_ms
            {
                RELEASED_EPOCH.load(Ordering::Acquire)
            } else {
                0
            }
        },
        // The hook checks for a crashed controller itself, so a hold thread
        // busy with a slow file write cannot delay that release.
        || enabled() && alive() && !super::shared::withdrawn() && !super::shared::controller_gone(),
        || thread::sleep(Duration::from_millis(1)),
    );
    let seen = if released { qpc_us() } else { 0 };
    let held_us = micros(held);
    LAST_HOLD_US.store(held_us, Ordering::Release);
    MAX_HOLD_US.fetch_max(held_us, Ordering::AcqRel);
    if released {
        RELEASED.fetch_add(1, Ordering::AcqRel);
    } else {
        TIMED_OUT.fetch_add(1, Ordering::AcqRel);
    }
    LAST_RELEASE_SEEN_QPC_US.store(seen, Ordering::Release);
    LAST_HOLD_WRITTEN_QPC_US.store(
        HOLD_WRITTEN_QPC_US.load(Ordering::Acquire),
        Ordering::Release,
    );
    LAST_LEASE_RELEASE_READ_QPC_US.store(
        LEASE_RELEASE_READ_QPC_US.load(Ordering::Acquire),
        Ordering::Release,
    );
    LAST_HOLD_EPOCH.store(epoch, Ordering::Release);
    HELD_HZ.store(0, Ordering::Release);
    HELD_EPOCH.store(0, Ordering::Release);
    wake();
}

/// Wait until the controller releases `epoch`, the observer stops, or `max`
/// passes. Returns whether the controller released it, and how long it took.
pub(super) fn wait_for_release(
    epoch: u64,
    max: Duration,
    released: impl Fn() -> u64,
    alive: impl Fn() -> bool,
    pause: impl Fn(),
) -> (bool, Duration) {
    let began = Instant::now();
    loop {
        if released() == epoch {
            return (true, began.elapsed());
        }
        if !alive() || began.elapsed() >= max {
            return (false, began.elapsed());
        }
        pause();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    #[test]
    fn a_hold_ends_when_its_own_epoch_is_released() {
        let polls = Cell::new(0u32);
        let (released, _) = wait_for_release(
            7,
            Duration::from_secs(5),
            || {
                polls.set(polls.get() + 1);
                // An older release never frees a newer hold.
                if polls.get() < 3 { 6 } else { 7 }
            },
            || true,
            || {},
        );
        assert!(released);
        assert_eq!(polls.get(), 3);
    }

    #[test]
    fn a_hold_never_outlasts_its_limit_or_the_observer() {
        let (released, held) = wait_for_release(
            7,
            Duration::from_millis(20),
            || 0,
            || true,
            || thread::sleep(Duration::from_millis(1)),
        );
        assert!(!released);
        assert!(held >= Duration::from_millis(20));
        assert!(held < Duration::from_secs(2));
        let alive = Cell::new(2u32);
        let (released, held) = wait_for_release(
            7,
            Duration::from_secs(60),
            || 0,
            || {
                alive.set(alive.get().saturating_sub(1));
                alive.get() > 0
            },
            || {},
        );
        assert!(!released);
        assert!(held < Duration::from_secs(1));
    }

    #[test]
    fn a_disabled_observer_never_holds() {
        let _lock = super::super::shared::test_lock();
        configure(false);
        update_from_lease(Some(BoundaryLease {
            released_since_ms: 0,
            released_since_qpc_us: 0,
            matched_source_hz: 48000,
            released_epoch: 0,
        }));
        let began = Instant::now();
        hold_start(3, 44100, || true);
        assert!(began.elapsed() < Duration::from_millis(100));
        assert_eq!(HOLDS.load(Ordering::Acquire), 0);
        assert!(report().is_none());
    }
}
