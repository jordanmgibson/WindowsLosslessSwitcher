//! Shared-memory channel for start holds (protocol 13).
//!
//! The controller creates one unnamed section and one unnamed event and
//! duplicates their handles, plus a SYNCHRONIZE handle to itself, into this
//! process for one start. Nothing is looked up by name. Through the section
//! the hold thread publishes a held start and signals the event, and the hook
//! reads the controller's release directly, so neither waits on a file.
//!
//! Ownership of the three handles: the controller closes them unless
//! `apple_source_start` returned 0. After that only `begin` (which keeps them
//! or closes them) and `finish` close them here. A view is never unmapped once
//! published, so a hook that races teardown never touches freed memory.
//!
//! Every function here is a no-op, or reports "not mapped", when the channel is
//! not in use, which leaves the file protocol exactly as it was.
use super::boundary;
use apple_wrapper_probe::bridge_protocol::{
    BoundaryLease, BoundaryReport, LEASE_MS, OBSERVER_SERVING, OBSERVER_STOPPED,
    SHARED_SECTION_BYTES, SharedBoundary, StartConfig, qpc_us,
};
use std::sync::atomic::{AtomicBool, AtomicPtr, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use windows::Win32::{
    Foundation::{CloseHandle, HANDLE, WAIT_OBJECT_0},
    System::{
        Memory::{FILE_MAP_READ, FILE_MAP_WRITE, MapViewOfFile, UnmapViewOfFile},
        SystemInformation::GetTickCount64,
        Threading::{GetCurrentProcessId, GetProcessId, SetEvent, WaitForSingleObject},
    },
};

/// The mapped block once `begin` validated it; null otherwise.
static VIEW: AtomicPtr<SharedBoundary> = AtomicPtr::new(std::ptr::null_mut());
/// Handle values from the start config (section, event, controller), parked
/// until the monitor thread takes them in `begin`.
static PENDING: [AtomicUsize; 3] = [const { AtomicUsize::new(0) }; 3];
static EVENT: AtomicUsize = AtomicUsize::new(0);
static CONTROLLER: AtomicUsize = AtomicUsize::new(0);
/// Set only once `apple_source_start` is about to return 0, which is when the
/// controller stops owning the parked handles.
static COMMITTED: AtomicBool = AtomicBool::new(false);
/// This agent's identity, as written into the hold block.
static MY_PID: AtomicU32 = AtomicU32::new(0);
static MY_CREATED: AtomicU64 = AtomicU64::new(0);

fn view() -> Option<&'static SharedBoundary> {
    // SAFETY: VIEW is null or a validated view that is never unmapped.
    unsafe { VIEW.load(Ordering::Acquire).as_ref() }
}

fn me() -> (u32, u64) {
    (
        MY_PID.load(Ordering::Acquire),
        MY_CREATED.load(Ordering::Acquire),
    )
}

fn tick() -> u64 {
    unsafe { GetTickCount64() }
}

fn close(handle: usize) {
    if handle != 0 {
        unsafe {
            let result = CloseHandle(HANDLE(handle as *mut _));
            #[cfg(test)]
            {
                assert!(result.is_ok(), "native handle close must succeed");
                closed_for_tests().lock().unwrap().insert(handle);
            }
            #[cfg(not(test))]
            let _ = result;
        }
    }
}

#[cfg(test)]
fn closed_for_tests() -> &'static std::sync::Mutex<std::collections::HashSet<usize>> {
    static CLOSED: std::sync::OnceLock<std::sync::Mutex<std::collections::HashSet<usize>>> =
        std::sync::OnceLock::new();
    CLOSED.get_or_init(Default::default)
}

/// Forget every handle and the view for a new session. Never closes anything:
/// at this point the controller still owns whatever was parked.
pub(super) fn reset() {
    for slot in &PENDING {
        slot.store(0, Ordering::Release);
    }
    COMMITTED.store(false, Ordering::Release);
    VIEW.store(std::ptr::null_mut(), Ordering::Release);
    EVENT.store(0, Ordering::Release);
    CONTROLLER.store(0, Ordering::Release);
}

/// Keep the start config's handle values for `begin`. Does no fallible work.
pub(super) fn park(config: &StartConfig) {
    let values = [
        config.shared_section,
        config.hold_event,
        config.controller_process,
    ];
    for (slot, value) in PENDING.iter().zip(values) {
        slot.store(value as usize, Ordering::Release);
    }
}

/// `apple_source_start` is returning 0: the parked handles are ours now.
pub(super) fn commit() {
    COMMITTED.store(true, Ordering::Release);
}

/// Take the parked handles on the monitor thread and serve holds through them
/// if they check out. Returns whether the channel is in use. Waits for
/// `apple_source_start` to return first, so ownership is already decided.
pub(super) fn begin(config: StartConfig, creation: u64) -> bool {
    let _lifecycle = super::lifecycle_guard(&super::LIFECYCLE);
    if !COMMITTED.swap(false, Ordering::AcqRel) {
        // Ownership never passed here; leaking is safe, closing might not be.
        for slot in &PENDING {
            slot.store(0, Ordering::Release);
        }
        return false;
    }
    let handles = PENDING
        .each_ref()
        .map(|slot| slot.swap(0, Ordering::AcqRel));
    if handles.iter().all(|handle| *handle == 0) {
        return false;
    }
    if !boundary::enabled() {
        handles.into_iter().for_each(close);
        return false;
    }
    adopt(handles, config, creation)
}

/// Map the section and check it is the one the controller prepared for this
/// session and this agent. On any mismatch, close all three handles.
fn adopt([section, event, controller]: [usize; 3], config: StartConfig, creation: u64) -> bool {
    let pid = unsafe { GetCurrentProcessId() };
    let mapped = unsafe {
        MapViewOfFile(
            HANDLE(section as *mut _),
            FILE_MAP_READ | FILE_MAP_WRITE,
            0,
            0,
            SHARED_SECTION_BYTES,
        )
    };
    let block = mapped.Value.cast::<SharedBoundary>();
    // SAFETY: a successful 4 KiB view holds a whole, suitably aligned block.
    let valid = unsafe { block.as_ref() }.is_some_and(|b| {
        b.header_matches(config.nonce, config.controller_pid)
            && lease_agent(b, ADOPT_LEASE_WAIT) == Some((pid, creation))
            && unsafe { GetProcessId(HANDLE(controller as *mut _)) } == config.controller_pid
    });
    if !valid {
        if !block.is_null() {
            // Never published, so no hook can be reading it.
            let _ = unsafe { UnmapViewOfFile(mapped) };
        }
        [section, event, controller].into_iter().for_each(close);
        return false;
    }
    close(section);
    EVENT.store(event, Ordering::Release);
    CONTROLLER.store(controller, Ordering::Release);
    MY_PID.store(pid, Ordering::Release);
    MY_CREATED.store(creation, Ordering::Release);
    // SAFETY: checked non-null above.
    let b = unsafe { &*block };
    b.hold.store(&BoundaryReport::default(), pid, creation);
    b.header
        .observer_state
        .store(OBSERVER_SERVING, Ordering::Release);
    b.header.observer_tick_ms.store(tick(), Ordering::Release);
    VIEW.store(block, Ordering::Release);
    signal();
    true
}

/// How long `adopt` keeps reading a lease the controller is writing. A busy
/// read means "read again", never "use the file". Only a lease that stays
/// busy this long (its writer died mid-write) or names another agent fails.
const ADOPT_LEASE_WAIT: std::time::Duration = std::time::Duration::from_millis(20);

/// The agent the lease in `b` names, read again while the controller is
/// writing it, for up to `wait`. `None` if it stayed busy that long.
fn lease_agent(b: &SharedBoundary, wait: std::time::Duration) -> Option<(u32, u64)> {
    let began = std::time::Instant::now();
    let mut tries = 0u32;
    loop {
        if let Some(lease) = b.lease.load() {
            return Some((lease.agent_pid, lease.agent_created));
        }
        if began.elapsed() >= wait {
            return None;
        }
        // Give a preempted writer a chance to run: first by yielding, then by
        // sleeping, in case it waits for this processor.
        tries += 1;
        if tries < 16 {
            std::thread::yield_now();
        } else {
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
    }
}

/// Tell the controller this observer is alive. Called by the monitor and hold
/// threads.
pub(super) fn heartbeat() {
    if let Some(v) = view() {
        v.header.observer_tick_ms.store(tick(), Ordering::Release);
    }
}

/// End of the session, after the hold thread stopped and before the stop
/// frames: mark the observer stopped, wake the controller, close the event
/// and controller handles, and forget the view without unmapping it.
pub(super) fn finish() {
    let Some(v) = view() else {
        return;
    };
    v.header
        .observer_state
        .store(OBSERVER_STOPPED, Ordering::Release);
    v.header.observer_tick_ms.store(0, Ordering::Release);
    signal();
    // Cleared before closing, so no later reader waits on a reused value.
    // Only the hold thread (joined by now) and this thread use the event.
    close(EVENT.swap(0, Ordering::AcqRel));
    // The controller handle is cleared but never closed: a hook on Apple's
    // audio thread may have loaded it just before and still be about to wait
    // on it. Closed, its value could be reused for one of Apple's own events
    // or mutexes, and a zero-timeout wait would take that object's signal or
    // ownership. One handle per session stays open, as each view stays mapped.
    let _ = CONTROLLER.swap(0, Ordering::AcqRel);
    VIEW.store(std::ptr::null_mut(), Ordering::Release);
}

pub(super) fn mapped() -> bool {
    !VIEW.load(Ordering::Acquire).is_null()
}

/// The controller withdrew its lease (terminal).
pub(super) fn withdrawn() -> bool {
    view().is_some_and(|v| v.header.withdrawn.load(Ordering::Acquire) != 0)
}

/// The controller process has exited (a crash included). One wait with a zero
/// timeout, so it never blocks. The hook calls it about every millisecond
/// while it holds a start. `finish` clears the handle but never closes it, so
/// a hook that read the old value still waits on the controller process, never
/// on a reused handle value.
pub(super) fn controller_gone() -> bool {
    let handle = CONTROLLER.load(Ordering::Acquire);
    handle != 0 && unsafe { WaitForSingleObject(HANDLE(handle as *mut _), 0) } == WAIT_OBJECT_0
}

/// What the shared lease says right now.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum LeaseRead {
    /// The channel is not in use; the file lease applies.
    Unmapped,
    /// The controller is writing it; read again shortly.
    Busy,
    Withdrawn,
    /// Older than `LEASE_MS`, or from the future.
    Stale,
    Current(BoundaryLease),
}

pub(super) fn read_lease() -> LeaseRead {
    match view() {
        Some(v) => classify_lease(v, me(), tick),
        None => LeaseRead::Unmapped,
    }
}

/// `read_lease` for the block `v` and the agent `me`. `now` is read only after
/// the lease, so a lease written meanwhile never looks like it is from the
/// future. A release meant for another agent reads as no release.
fn classify_lease(v: &SharedBoundary, me: (u32, u64), now: impl FnOnce() -> u64) -> LeaseRead {
    if v.header.withdrawn.load(Ordering::Acquire) != 0 {
        return LeaseRead::Withdrawn;
    }
    let Some(lease) = v.lease.load() else {
        return LeaseRead::Busy;
    };
    if lease.tick_ms == 0 {
        return LeaseRead::Withdrawn;
    }
    let now = now();
    if lease.tick_ms > now || now - lease.tick_ms > LEASE_MS {
        return LeaseRead::Stale;
    }
    let ours = (lease.agent_pid, lease.agent_created) == me;
    LeaseRead::Current(BoundaryLease {
        released_since_ms: if ours { lease.released_since_ms } else { 0 },
        released_since_qpc_us: if ours { lease.released_since_qpc_us } else { 0 },
        matched_source_hz: lease.matched_source_hz,
        released_epoch: if ours { lease.released_epoch } else { 0 },
    })
}

/// Called by the hook while it holds a start: apply a current shared lease.
/// At most `SEQ_READ_TRIES` reads and no system call.
pub(super) fn poll_release() {
    if let LeaseRead::Current(lease) = read_lease() {
        boundary::update_from_lease(Some(lease));
    }
}

/// Publish the start held as `held` to the controller and wake it. Returns
/// when it was published (`qpc_us`), or `None` if the hold changed or has no
/// rate yet. Only the hold thread calls this.
pub(super) fn publish_hold(held: u64) -> Option<u64> {
    let v = view()?;
    let mut report = boundary::report()?;
    // Reads the epoch again: the report could pair one hold's epoch with the
    // next hold's rate if a hold ended and another began while it was taken.
    if !super::report_is_whole(&report, held, boundary::held_epoch()) {
        return None;
    }
    report.published_qpc_us = qpc_us();
    let (pid, created) = me();
    v.hold.store(&report, pid, created);
    signal();
    heartbeat();
    Some(report.published_qpc_us)
}

/// Publish the current report (no hold) so the controller sees how the last
/// hold ended. Only the hold thread calls this.
pub(super) fn publish_report_now() {
    if let Some(v) = view() {
        let (pid, created) = me();
        v.hold
            .store(&boundary::report().unwrap_or_default(), pid, created);
        signal();
    }
}

fn signal() {
    let event = EVENT.load(Ordering::Acquire);
    if event != 0 {
        unsafe {
            let _ = SetEvent(HANDLE(event as *mut _));
        }
    }
}

/// Serializes tests that use this module's or `boundary`'s process-wide state.
#[cfg(test)]
pub(super) fn test_lock() -> std::sync::MutexGuard<'static, ()> {
    static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    LOCK.lock().unwrap_or_else(|p| p.into_inner())
}

/// Serve through `block` as the agent `(pid, created)`, without handles.
#[cfg(test)]
fn install_for_tests(block: &'static SharedBoundary, pid: u32, created: u64) {
    MY_PID.store(pid, Ordering::Release);
    MY_CREATED.store(created, Ordering::Release);
    VIEW.store(
        (block as *const SharedBoundary).cast_mut(),
        Ordering::Release,
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use apple_wrapper_probe::bridge_protocol::{Frame, LeaseWords, VERSION};
    use std::{
        thread,
        time::{Duration, Instant},
    };
    use windows::{
        Win32::{
            Foundation::{DUPLICATE_HANDLE_OPTIONS, DuplicateHandle, INVALID_HANDLE_VALUE},
            System::{
                Memory::{CreateFileMappingW, PAGE_READWRITE},
                Threading::{
                    CreateEventW, GetCurrentProcess, OpenProcess,
                    PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE,
                },
            },
        },
        core::PCWSTR,
    };

    /// Generous bound for "about a millisecond": tests share the machine.
    const PROMPT: Duration = Duration::from_millis(50);
    const ME: (u32, u64) = (40, 4000);

    fn leaked_block() -> &'static SharedBoundary {
        Box::leak(SharedBoundary::boxed())
    }

    fn fresh_lease(block: &SharedBoundary, released: u64, agent: (u32, u64)) {
        let held = boundary::report()
            .filter(|report| released != 0 && report.held_epoch == released)
            .unwrap_or_default();
        block.lease.store(LeaseWords {
            released_since_ms: held.held_since_ms,
            released_since_qpc_us: held.held_since_qpc_us,
            tick_ms: tick(),
            released_epoch: released,
            matched_source_hz: 48000,
            agent_pid: agent.0,
            agent_created: agent.1,
        });
    }

    // Hosts with strict handle checks raise on querying intentionally closed
    // handles. Observe the successful native close recorded above, and forget
    // the record whenever Windows creates a new generation of that value.
    fn open(handle: usize) -> bool {
        if closed_for_tests().lock().unwrap().contains(&handle) {
            return false;
        }
        let mut flags = 0;
        unsafe {
            windows::Win32::Foundation::GetHandleInformation(HANDLE(handle as *mut _), &mut flags)
        }
        .is_ok()
    }

    #[test]
    fn the_shared_lease_reads_current_withdrawn_or_stale() {
        let _lock = test_lock();
        let block = leaked_block();
        install_for_tests(block, ME.0, ME.1);
        fresh_lease(block, 5, ME);
        assert_eq!(
            read_lease(),
            LeaseRead::Current(BoundaryLease {
                released_since_ms: 0,
                released_since_qpc_us: 0,
                matched_source_hz: 48000,
                released_epoch: 5
            })
        );
        // A release prepared for another agent is no release; the rate stays.
        fresh_lease(block, 5, (ME.0, ME.1 + 1));
        assert_eq!(
            read_lease(),
            LeaseRead::Current(BoundaryLease {
                released_since_ms: 0,
                released_since_qpc_us: 0,
                matched_source_hz: 48000,
                released_epoch: 0
            })
        );
        let at = |tick_ms| LeaseWords {
            released_since_ms: 0,
            released_since_qpc_us: 0,
            tick_ms,
            agent_pid: ME.0,
            agent_created: ME.1,
            ..LeaseWords::default()
        };
        block.lease.store(at(0));
        assert_eq!(read_lease(), LeaseRead::Withdrawn);
        block.lease.store(at(1000));
        assert_eq!(classify_lease(block, ME, || 999), LeaseRead::Stale);
        assert_eq!(
            classify_lease(block, ME, || 1000 + LEASE_MS + 1),
            LeaseRead::Stale
        );
        assert!(matches!(
            classify_lease(block, ME, || 1000 + LEASE_MS),
            LeaseRead::Current(_)
        ));
        block.header.withdrawn.store(1, Ordering::Release);
        assert_eq!(classify_lease(block, ME, || 1000), LeaseRead::Withdrawn);
        assert!(withdrawn());
        // A lease left mid-write by the controller is busy, never stale.
        block.header.withdrawn.store(0, Ordering::Release);
        block.lease.seq.fetch_or(1, Ordering::AcqRel);
        assert_eq!(classify_lease(block, ME, || 1000), LeaseRead::Busy);
        reset();
        assert_eq!(read_lease(), LeaseRead::Unmapped);
        assert!(!withdrawn() && !mapped());
    }

    /// A real channel as the controller would prepare it, with this process
    /// standing in for both sides. Returns the three handle values and the
    /// test's own view of the block.
    fn channel(nonce: u64, agent: (u32, u64)) -> ([usize; 3], &'static SharedBoundary) {
        unsafe {
            let section = CreateFileMappingW(
                INVALID_HANDLE_VALUE,
                None,
                PAGE_READWRITE,
                0,
                SHARED_SECTION_BYTES as u32,
                PCWSTR::null(),
            )
            .unwrap();
            let mapped = MapViewOfFile(
                section,
                FILE_MAP_READ | FILE_MAP_WRITE,
                0,
                0,
                SHARED_SECTION_BYTES,
            );
            let block = &*mapped.Value.cast::<SharedBoundary>();
            block.init_header(nonce, GetCurrentProcessId());
            fresh_lease(block, 0, agent);
            let event = CreateEventW(None, false, false, PCWSTR::null()).unwrap();
            let mut controller = HANDLE::default();
            DuplicateHandle(
                GetCurrentProcess(),
                GetCurrentProcess(),
                GetCurrentProcess(),
                &mut controller,
                PROCESS_SYNCHRONIZE.0 | PROCESS_QUERY_LIMITED_INFORMATION.0,
                false,
                DUPLICATE_HANDLE_OPTIONS(0),
            )
            .unwrap();
            {
                let mut closed = closed_for_tests().lock().unwrap();
                for handle in [section.0 as usize, event.0 as usize, controller.0 as usize] {
                    closed.remove(&handle);
                }
            }
            (
                [section.0 as usize, event.0 as usize, controller.0 as usize],
                block,
            )
        }
    }

    fn config(nonce: u64, handles: [usize; 3]) -> StartConfig {
        StartConfig {
            version: VERSION,
            controller_pid: unsafe { GetCurrentProcessId() },
            nonce,
            state_path: [0; 512],
            lease_path: [0; 512],
            probe_tap: 0,
            probe_clock: 0,
            probe_library_result: 0,
            probe_library_fetch: 0,
            probe_precision: 0,
            observe_precision: 0,
            boundary_hold: 1,
            shared_reserved: 0,
            shared_section: handles[0] as u64,
            hold_event: handles[1] as u64,
            controller_process: handles[2] as u64,
        }
    }

    /// Run `begin` as `apple_source_start` and the monitor thread would.
    fn start(config: StartConfig, creation: u64, committed: bool, holds: bool) -> bool {
        reset();
        boundary::configure(holds);
        park(&config);
        if committed {
            commit();
        }
        begin(config, creation)
    }

    #[test]
    fn a_channel_that_does_not_check_out_is_closed_and_unused() {
        let _lock = test_lock();
        let pid = unsafe { GetCurrentProcessId() };
        let agent = (pid, 4242);
        for case in 0..8 {
            let (mut handles, block) = channel(9, agent);
            let mut cfg = config(9, handles);
            let mut other = None;
            match case {
                0 => block.header.magic.store(0, Ordering::Release),
                1 => block.header.layout.store(2, Ordering::Release),
                2 => block.header.size.store(256, Ordering::Release),
                3 => cfg.nonce = 10,
                4 => cfg.controller_pid = pid + 4,
                5 => fresh_lease(block, 0, (pid, 4243)),
                6 => {
                    // The header names this process, but the controller
                    // handle is for another process.
                    let child = spawn_waiting_child();
                    let handle = unsafe {
                        OpenProcess(
                            PROCESS_SYNCHRONIZE | PROCESS_QUERY_LIMITED_INFORMATION,
                            false,
                            child.id(),
                        )
                    }
                    .unwrap();
                    close(handles[2]);
                    handles[2] = handle.0 as usize;
                    closed_for_tests().lock().unwrap().remove(&handles[2]);
                    cfg.controller_process = handles[2] as u64;
                    other = Some(child);
                }
                // A lease its writer left mid-write for good.
                _ => {
                    block.lease.seq.fetch_or(1, Ordering::AcqRel);
                }
            }
            assert!(!start(cfg, agent.1, true, true), "case {case}");
            assert!(!mapped(), "case {case}");
            for handle in handles {
                assert!(!open(handle), "case {case}: handle left open");
            }
            if let Some(mut child) = other {
                let _ = child.kill();
                let _ = child.wait();
            }
        }
        // Not committed: the controller still owns them, so nothing is closed.
        let (handles, _) = channel(9, agent);
        assert!(!start(config(9, handles), agent.1, false, true));
        assert!(handles.into_iter().all(open));
        handles.into_iter().for_each(close);
        // Holds off: ours, unused, closed.
        let (handles, _) = channel(9, agent);
        assert!(!start(config(9, handles), agent.1, true, false));
        assert!(!handles.into_iter().any(open));
        boundary::configure(false);
    }

    /// A process that waits on its input until killed.
    fn spawn_waiting_child() -> std::process::Child {
        std::process::Command::new("cmd")
            .args(["/c", "pause"])
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::null())
            .spawn()
            .unwrap()
    }

    #[test]
    fn a_lease_being_written_during_adopt_is_read_again() {
        let _lock = test_lock();
        let pid = unsafe { GetCurrentProcessId() };
        let (handles, block) = channel(12, (pid, 4242));
        // The controller is in the middle of a lease write, and finishes it
        // a few milliseconds later (as when its thread was preempted).
        block.lease.seq.fetch_or(1, Ordering::AcqRel);
        let writer = thread::spawn(move || {
            // Spin rather than sleep: a 3 ms sleep can last a whole 15.6 ms
            // timer tick on Windows, which would race the 20 ms adopt wait.
            let began = std::time::Instant::now();
            while began.elapsed() < Duration::from_millis(3) {
                std::hint::spin_loop();
            }
            block.lease.seq.fetch_add(1, Ordering::AcqRel);
        });
        assert!(start(config(12, handles), 4242, true, true));
        writer.join().unwrap();
        assert!(mapped());
        finish();
        reset();
        boundary::configure(false);
    }

    #[test]
    fn a_valid_channel_is_served_until_finish() {
        let _lock = test_lock();
        let pid = unsafe { GetCurrentProcessId() };
        let (handles, block) = channel(11, (pid, 4242));
        assert!(start(config(11, handles), 4242, true, true));
        assert!(mapped() && !controller_gone() && !withdrawn());
        // The section handle is no longer needed once mapped.
        assert!(!open(handles[0]));
        assert_eq!(
            block.header.observer_state.load(Ordering::Acquire),
            OBSERVER_SERVING
        );
        assert_ne!(block.header.observer_tick_ms.load(Ordering::Acquire), 0);
        let (hold_pid, created, report) = block.hold.load().unwrap();
        assert_eq!((hold_pid, created), (pid, 4242));
        assert_eq!(report, BoundaryReport::default());
        // The controller is woken as soon as the observer serves.
        assert_eq!(
            unsafe { WaitForSingleObject(HANDLE(handles[1] as *mut _), 0) },
            WAIT_OBJECT_0
        );
        finish();
        assert!(!mapped());
        assert_eq!(
            block.header.observer_state.load(Ordering::Acquire),
            OBSERVER_STOPPED
        );
        assert_eq!(block.header.observer_tick_ms.load(Ordering::Acquire), 0);
        assert!(!controller_gone(), "a finished channel checks no handle");
        // The section and event are closed; the controller handle is kept open
        // on purpose (see `finish`), so the test closes it.
        assert!(!open(handles[0]) && !open(handles[1]));
        assert!(
            open(handles[2]),
            "finish must not close the controller handle"
        );
        close(handles[2]);
        reset();
        boundary::configure(false);
    }

    /// Hold `epoch` on another thread, as Apple's start would, and wait until
    /// the hook has taken it.
    fn hold_in_background(epoch: u64) -> thread::JoinHandle<()> {
        let hook = thread::spawn(move || boundary::hold_start(epoch, 44100, || true));
        let began = Instant::now();
        while !boundary::report()
            .is_some_and(|r| r.held_epoch == epoch && r.held_hz != 0 && r.held_since_qpc_us != 0)
        {
            assert!(began.elapsed() < Duration::from_secs(5), "hold never began");
            thread::yield_now();
        }
        hook
    }

    #[test]
    fn same_queue_restart_requires_its_exact_new_hold_in_shared_and_file_leases() {
        let _lock = test_lock();
        for shared_mode in [true, false] {
            reset();
            boundary::configure(true);
            let block = leaked_block();
            if shared_mode {
                install_for_tests(block, ME.0, ME.1);
            }
            let apply = |epoch, since_ms, since_qpc| {
                let lease = BoundaryLease {
                    matched_source_hz: 48000,
                    released_epoch: epoch,
                    released_since_ms: since_ms,
                    released_since_qpc_us: since_qpc,
                };
                if shared_mode {
                    block.lease.store(LeaseWords {
                        tick_ms: tick(),
                        agent_pid: ME.0,
                        agent_created: ME.1,
                        matched_source_hz: lease.matched_source_hz,
                        released_epoch: epoch,
                        released_since_ms: since_ms,
                        released_since_qpc_us: since_qpc,
                    });
                } else {
                    boundary::update_from_lease(Some(lease));
                }
            };
            apply(0, 0, 0);
            if shared_mode {
                poll_release();
            }
            let first = hold_in_background(7);
            let old = boundary::report().unwrap();
            apply(7, old.held_since_ms, old.held_since_qpc_us);
            first.join().unwrap();
            assert_eq!(boundary::report().unwrap().released, 1);
            let second = hold_in_background(7);
            let new = boundary::report().unwrap();
            assert_ne!(old.held_since_qpc_us, new.held_since_qpc_us);
            thread::sleep(Duration::from_millis(5));
            assert!(
                !second.is_finished(),
                "an old release freed a restarted queue"
            );
            apply(7, new.held_since_ms + 1, new.held_since_qpc_us);
            thread::sleep(Duration::from_millis(5));
            assert!(
                !second.is_finished(),
                "a mismatched millisecond stamp freed the hold"
            );
            apply(7, new.held_since_ms, old.held_since_qpc_us);
            thread::sleep(Duration::from_millis(5));
            assert!(
                !second.is_finished(),
                "a mismatched QPC stamp freed the hold"
            );
            apply(7, new.held_since_ms, new.held_since_qpc_us);
            second.join().unwrap();
            assert_eq!(
                (
                    boundary::report().unwrap().released,
                    boundary::report().unwrap().timed_out
                ),
                (2, 0)
            );
            reset();
            boundary::configure(false);
        }
    }

    #[test]
    fn the_hook_reads_its_release_from_shared_memory() {
        let _lock = test_lock();
        reset();
        boundary::configure(true);
        let block = leaked_block();
        install_for_tests(block, ME.0, ME.1);
        fresh_lease(block, 0, ME);
        boundary::update_from_lease(Some(BoundaryLease {
            released_since_ms: 0,
            released_since_qpc_us: 0,
            matched_source_hz: 48000,
            released_epoch: 0,
        }));
        let hook = hold_in_background(7);
        let released_at = Instant::now();
        fresh_lease(block, 7, ME);
        hook.join().unwrap();
        assert!(released_at.elapsed() < PROMPT);
        let report = boundary::report().unwrap();
        assert_eq!((report.released, report.timed_out), (1, 0));
        assert_eq!(report.last_hold_epoch, 7);
        assert_ne!(report.lease_release_read_qpc_us, 0);
        assert!(report.lease_release_read_qpc_us <= report.last_release_seen_qpc_us);

        // A withdrawn controller ends the hold early, as a timeout.
        let hook = hold_in_background(8);
        let withdrawn_at = Instant::now();
        block.header.withdrawn.store(1, Ordering::Release);
        hook.join().unwrap();
        assert!(withdrawn_at.elapsed() < PROMPT);
        assert_eq!(boundary::report().unwrap().timed_out, 1);

        // Without the channel the file lease still releases it.
        reset();
        boundary::update_from_lease(Some(BoundaryLease {
            released_since_ms: 0,
            released_since_qpc_us: 0,
            matched_source_hz: 48000,
            released_epoch: 0,
        }));
        let hook = hold_in_background(9);
        boundary::update_from_lease(Some(BoundaryLease {
            released_since_ms: boundary::report().unwrap().held_since_ms,
            released_since_qpc_us: boundary::report().unwrap().held_since_qpc_us,
            matched_source_hz: 48000,
            released_epoch: 9,
        }));
        hook.join().unwrap();
        assert_eq!(boundary::report().unwrap().released, 2);
        boundary::configure(false);
    }

    #[test]
    fn an_older_file_lease_never_rolls_the_shared_one_back() {
        let _lock = test_lock();
        reset();
        boundary::configure(true);
        let block = leaked_block();
        install_for_tests(block, ME.0, ME.1);
        block.lease.store(LeaseWords {
            released_since_ms: 0,
            released_since_qpc_us: 0,
            tick_ms: tick(),
            released_epoch: 5,
            matched_source_hz: 96000,
            agent_pid: ME.0,
            agent_created: ME.1,
        });
        let older = Some(BoundaryLease {
            released_since_ms: 0,
            released_since_qpc_us: 0,
            matched_source_hz: 44100,
            released_epoch: 3,
        });
        super::super::apply_lease(older);
        assert_eq!(boundary::lease_state(), (96000, 5));
        // A stale shared lease is not applied, and the file still is not.
        block.lease.store(LeaseWords {
            released_since_ms: 0,
            released_since_qpc_us: 0,
            tick_ms: tick().saturating_sub(LEASE_MS + 10),
            released_epoch: 6,
            matched_source_hz: 48000,
            agent_pid: ME.0,
            agent_created: ME.1,
        });
        super::super::apply_lease(older);
        assert_eq!(boundary::lease_state(), (96000, 5));
        // Unmapped: the file lease applies as before.
        reset();
        super::super::apply_lease(older);
        assert_eq!(boundary::lease_state(), (44100, 3));
        boundary::configure(false);
    }

    #[test]
    fn a_crashed_controller_releases_a_hold_at_once() {
        let _lock = test_lock();
        reset();
        boundary::configure(true);
        let block = leaked_block();
        install_for_tests(block, ME.0, ME.1);
        fresh_lease(block, 0, ME);
        boundary::update_from_lease(Some(BoundaryLease {
            released_since_ms: 0,
            released_since_qpc_us: 0,
            matched_source_hz: 48000,
            released_epoch: 0,
        }));
        let mut child = spawn_waiting_child();
        let handle = unsafe { OpenProcess(PROCESS_SYNCHRONIZE, false, child.id()) }.unwrap();
        CONTROLLER.store(handle.0 as usize, Ordering::Release);
        assert!(!controller_gone());
        let state = std::env::temp_dir().join(format!(
            "applewrapper-shared-crash-{}.json",
            std::process::id()
        ));
        let running = AtomicBool::new(true);
        thread::scope(|scope| {
            scope.spawn(|| {
                super::super::serve_holds_shared(config(1, [0; 3]), &state, ME.1, &running)
            });
            child.kill().unwrap();
            child.wait().unwrap();
            assert!(controller_gone());
            let began = Instant::now();
            boundary::hold_start(12, 44100, || true);
            let held = began.elapsed();
            // The hold thread turns holds off within its idle wait (200 ms).
            while boundary::enabled() && began.elapsed() < Duration::from_secs(2) {
                thread::sleep(Duration::from_millis(1));
            }
            let disabled = !boundary::enabled();
            // Stop the hold thread before asserting, so a failure cannot hang
            // the scope.
            running.store(false, Ordering::Release);
            boundary::disable();
            assert!(held < PROMPT);
            assert!(disabled);
        });
        close(CONTROLLER.swap(0, Ordering::AcqRel));
        let _ = std::fs::remove_file(&state);
        reset();
        boundary::configure(false);
    }

    #[test]
    fn the_hook_lets_go_when_the_controller_dies_mid_hold() {
        let _lock = test_lock();
        reset();
        boundary::configure(true);
        let block = leaked_block();
        install_for_tests(block, ME.0, ME.1);
        fresh_lease(block, 0, ME);
        boundary::update_from_lease(Some(BoundaryLease {
            released_since_ms: 0,
            released_since_qpc_us: 0,
            matched_source_hz: 48000,
            released_epoch: 0,
        }));
        let mut child = spawn_waiting_child();
        let handle = unsafe { OpenProcess(PROCESS_SYNCHRONIZE, false, child.id()) }.unwrap();
        CONTROLLER.store(handle.0 as usize, Ordering::Release);
        // No hold thread runs, as if it were stuck in a slow file write: the
        // hook must notice the crash by itself.
        let hook = hold_in_background(13);
        child.kill().unwrap();
        child.wait().unwrap();
        let killed = Instant::now();
        hook.join().unwrap();
        assert!(killed.elapsed() < PROMPT);
        let report = boundary::report().unwrap();
        assert_eq!((report.released, report.timed_out), (0, 1));
        close(CONTROLLER.swap(0, Ordering::AcqRel));
        reset();
        boundary::configure(false);
    }

    #[test]
    fn a_shared_hold_is_also_written_as_a_file_hold_frame() {
        let _lock = test_lock();
        reset();
        boundary::configure(true);
        let block = leaked_block();
        install_for_tests(block, ME.0, ME.1);
        fresh_lease(block, 0, ME);
        boundary::update_from_lease(Some(BoundaryLease {
            released_since_ms: 0,
            released_since_qpc_us: 0,
            matched_source_hz: 48000,
            released_epoch: 0,
        }));
        let state = std::env::temp_dir().join(format!(
            "applewrapper-shared-frame-{}.json",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&state);
        let running = AtomicBool::new(true);
        thread::scope(|scope| {
            scope.spawn(|| {
                super::super::serve_holds_shared(config(1, [0; 3]), &state, ME.1, &running)
            });
            // Stop the hold thread even if a check fails, so the scope ends.
            let checked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                check_hold_frame(block, &state)
            }));
            running.store(false, Ordering::Release);
            if let Err(panic) = checked {
                boundary::disable();
                std::panic::resume_unwind(panic);
            }
        });
        assert_eq!(boundary::report().unwrap().released, 1);
        let _ = std::fs::remove_file(&state);
        reset();
        boundary::configure(false);
    }

    /// Hold a start while the hold thread serves `block`, check the hold
    /// frame it writes to `state`, then release the start.
    fn check_hold_frame(block: &'static SharedBoundary, state: &std::path::Path) {
        let hook = hold_in_background(14);
        // The matcher's snapshot workers read only this file; the hold frame
        // is what stops them acting on the previous song's frame.
        let began = Instant::now();
        let frame = loop {
            if let Some(frame) = std::fs::read(state)
                .ok()
                .and_then(|bytes| serde_json::from_slice::<Frame>(&bytes).ok())
                && frame.boundary.is_some_and(|b| b.held_epoch == 14)
            {
                break frame;
            }
            assert!(began.elapsed() < Duration::from_secs(5), "no hold frame");
            thread::sleep(Duration::from_millis(1));
        };
        assert_eq!(frame.status, "waiting_for_audio_queue:start_held");
        // Shared memory has the same hold, published first, and the file
        // frame carries that first publish time.
        let (_, _, shared) = block.hold.load().unwrap();
        assert_eq!((shared.held_epoch, shared.held_hz), (14, 44100));
        assert_ne!(shared.published_qpc_us, 0);
        assert_eq!(
            frame.boundary.unwrap().published_qpc_us,
            shared.published_qpc_us
        );
        fresh_lease(block, 14, ME);
        hook.join().unwrap();
    }
}
