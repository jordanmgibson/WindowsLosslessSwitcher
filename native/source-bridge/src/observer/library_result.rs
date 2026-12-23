//! Explicit call-local result-shape observation. Never calls GetResults itself,
//! retains operation pointers, correlates requests, or changes HSTRING ownership.
//! Concrete layout proof: docs/library-result-lifetime.md and pinned v2 matrix.
use apple_wrapper_probe::{
    bridge_protocol::{Frame, LEASE_MS, Lease, StartConfig, VERSION, write_atomic},
    library_result_observation::LibraryResultReport,
    library_result_shape::{IntegerClass, MAX_UTF16, Outcome, classify_utf16},
};
use minhook::{MH_STATUS, MinHook};
use std::{
    ffi::c_void,
    io::Read,
    mem::ManuallyDrop,
    path::Path,
    sync::{
        Mutex, OnceLock,
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
    },
    thread,
    time::{Duration, Instant},
};
use windows::{Win32::System::WinRT::WindowsGetStringRawBuffer, core::HSTRING};

type GetResults = unsafe extern "system" fn(*mut c_void, *mut *mut c_void) -> i32;
const GET_RVA: usize = 0x476294;
const OP_VTABLE: usize = 0xd18a38;
const PROMISE_VTABLE: usize = 0xd18b30;
const RESUME: usize = 0x476f24;
const DESTROY: usize = 0x476f14;
const PREFIX: [u8; 32] = [
    0x40, 0x53, 0x48, 0x83, 0xec, 0x30, 0x48, 0x8b, 0xda, 0x48, 0xc7, 0x02, 0, 0, 0, 0, 0x48, 0x8d,
    0x41, 0xf0, 0x48, 0xf7, 0xd9, 0x48, 0x1b, 0xc9, 0x48, 0x23, 0xc8, 0x48, 0x8d, 0x54,
];
const RESUME_PREFIX: [u8; 16] = [
    0x4c, 0x8b, 0xdc, 0x49, 0x89, 0x5b, 0x10, 0x49, 0x89, 0x73, 0x18, 0x49, 0x89, 0x4b, 0x08, 0x57,
];
const DESTROY_PREFIX: [u8; 16] = [
    0x48, 0x83, 0x89, 0x98, 0, 0, 0, 1, 0xe9, 3, 0, 0, 0, 0xcc, 0xcc, 0xcc,
];
static ORIGINAL: AtomicUsize = AtomicUsize::new(0);
static TARGET: AtomicUsize = AtomicUsize::new(0);
static BASE: AtomicUsize = AtomicUsize::new(0);
static ACTIVE: AtomicBool = AtomicBool::new(false);
static ENABLED: AtomicBool = AtomicBool::new(false);
static IN_FLIGHT: AtomicU64 = AtomicU64::new(0);
static GENERATION: AtomicU64 = AtomicU64::new(1);
static SEEN: AtomicU64 = AtomicU64::new(0);
static FORWARDED: AtomicU64 = AtomicU64::new(0);
static PANICS: AtomicU64 = AtomicU64::new(0);
static MISSES: AtomicU64 = AtomicU64::new(0);
static OBSERVATIONS: AtomicU64 = AtomicU64::new(0);
static MAX_METADATA_US: AtomicU64 = AtomicU64::new(0);
static REPORT: OnceLock<Mutex<LibraryResultReport>> = OnceLock::new();
fn store() -> &'static Mutex<LibraryResultReport> {
    REPORT.get_or_init(|| Mutex::new(Default::default()))
}

fn target() -> Result<(usize, usize), u32> {
    let base = super::library_fetch::pinned_image_base()?;
    let target = base.checked_add(GET_RVA).ok_or(261u32)?;
    let bytes =
        |rva: usize, n: usize| unsafe { std::slice::from_raw_parts((base + rva) as *const u8, n) };
    if bytes(GET_RVA, PREFIX.len()) != PREFIX
        || bytes(RESUME, 16) != RESUME_PREFIX
        || bytes(DESTROY, 16) != DESTROY_PREFIX
    {
        return Err(261);
    }
    // All reads are fixed locations in the exact hash-pinned executable image.
    let word = |rva: usize| unsafe { ((base + rva) as *const usize).read() };
    if word(OP_VTABLE) != base + 0x479da4
        || word(OP_VTABLE + 8) != base + 0x2861b8
        || word(OP_VTABLE + 16) != base + 0x28614c
        || word(OP_VTABLE + 64) != target
        || word(PROMISE_VTABLE) != base + 0x285b70
        || word(PROMISE_VTABLE + 8) != base + 0x474d14
    {
        return Err(261);
    }
    Ok((base, target))
}

// This is NOT an arbitrary-pointer validator. It is called only after the
// original pinned GetResults returns S_OK with a valid output parameter.
// The valid COM caller retains the interface for this invocation. The promise
// prefix is read only after both concrete vtables establish the reviewed type.
fn qualifies_with(operation: usize, base: usize, mut word: impl FnMut(usize) -> usize) -> bool {
    if base == 0 || operation < 32 || !operation.is_multiple_of(std::mem::align_of::<usize>()) {
        return false;
    }
    let Some(op_table) = base.checked_add(OP_VTABLE) else {
        return false;
    };
    let Some(promise_table) = base.checked_add(PROMISE_VTABLE) else {
        return false;
    };
    let Some(destroy) = base.checked_add(DESTROY) else {
        return false;
    };
    word(operation) == op_table
        && word(operation - 16) == promise_table
        // The unique destroy entry is immutable until destruction. The resume
        // word at operation-32 is mutable (completion clears it); never read it.
        && word(operation - 24) == destroy
}
struct Flight;
impl Drop for Flight {
    fn drop(&mut self) {
        IN_FLIGHT.fetch_sub(1, Ordering::Release);
    }
}
fn admit(generation: u64) -> Option<Flight> {
    if !ACTIVE.load(Ordering::Acquire) || GENERATION.load(Ordering::Acquire) != generation {
        return None;
    }
    IN_FLIGHT.fetch_add(1, Ordering::AcqRel);
    let flight = Flight;
    if !ACTIVE.load(Ordering::Acquire) || GENERATION.load(Ordering::Acquire) != generation {
        return None;
    }
    Some(flight)
}
fn forward_then_observe<T: Copy>(
    forward: impl FnOnce() -> T,
    observe: impl FnOnce(T),
) -> (T, bool) {
    let result = forward();
    let panicked =
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| observe(result))).is_err();
    (result, panicked)
}
unsafe fn observe(operation: *mut c_void, output: *mut *mut c_void, status: i32, generation: u64) {
    if !ACTIVE.load(Ordering::Acquire) || GENERATION.load(Ordering::Acquire) != generation {
        return;
    }
    let Ok(mut report) = store().try_lock() else {
        MISSES.fetch_add(1, Ordering::Relaxed);
        return;
    };
    // These error counts cover shared entrypoint calls, not attributed fetches.
    if status != 0 {
        report.failed_hresult_outputs = report.failed_hresult_outputs.saturating_add(1);
        return;
    }
    if output.is_null() {
        report.invalid_outputs = report.invalid_outputs.saturating_add(1);
        return;
    }
    let base = BASE.load(Ordering::Acquire);
    if !qualifies_with(operation as usize, base, |address| unsafe {
        (address as *const usize).read()
    }) {
        report.unqualified_calls = report.unqualified_calls.saturating_add(1);
        return;
    }
    report.qualified_fetch_calls = report.qualified_fetch_calls.saturating_add(1);
    report.successful_outputs = report.successful_outputs.saturating_add(1);
    // A null HSTRING is the valid empty WinRT string, not a malformed result.
    if unsafe { (*output).is_null() } {
        report.unknown_results = report.unknown_results.saturating_add(1);
        return;
    }
    // Borrow only until this hook returns; never duplicate, delete or detach it.
    let borrowed =
        ManuallyDrop::new(unsafe { std::mem::transmute::<*mut c_void, HSTRING>(*output) });
    let mut length = 0;
    let pointer = unsafe { WindowsGetStringRawBuffer(&borrowed, Some(&mut length)) };
    if length as usize > MAX_UTF16 {
        report.oversized_results = report.oversized_results.saturating_add(1);
        return;
    }
    if length == 0 || pointer.is_null() {
        report.unknown_results = report.unknown_results.saturating_add(1);
        return;
    }
    let summary = classify_utf16(unsafe { std::slice::from_raw_parts(pointer.0, length as usize) });
    match summary.outcome {
        Outcome::ParsedShape => {
            report.parsed_results = report.parsed_results.saturating_add(1);
            match summary.err_integer_class {
                Some(IntegerClass::Zero) => report.err_zero = report.err_zero.saturating_add(1),
                Some(IntegerClass::Nonzero) => {
                    report.err_nonzero = report.err_nonzero.saturating_add(1)
                }
                None => report.err_unknown = report.err_unknown.saturating_add(1),
            }
            if summary.fid.present {
                report.fid_present = report.fid_present.saturating_add(1)
            }
        }
        Outcome::Malformed => report.malformed_results = report.malformed_results.saturating_add(1),
        Outcome::Oversized => report.oversized_results = report.oversized_results.saturating_add(1),
        Outcome::InvalidUnicode => {
            report.invalid_unicode_results = report.invalid_unicode_results.saturating_add(1)
        }
        Outcome::UnknownFraming => {
            report.unknown_results = report.unknown_results.saturating_add(1)
        }
    }
}
unsafe extern "system" fn get_results(operation: *mut c_void, output: *mut *mut c_void) -> i32 {
    // Installation publishes a valid trampoline before the target is enabled.
    let original: GetResults = unsafe { std::mem::transmute(ORIGINAL.load(Ordering::Acquire)) };
    let generation = GENERATION.load(Ordering::Acquire);
    let Some(_flight) = admit(generation) else {
        return unsafe { original(operation, output) };
    };
    SEEN.fetch_add(1, Ordering::Relaxed);
    let (status, panicked) = forward_then_observe(
        || unsafe { original(operation, output) },
        |status| {
            let started = Instant::now();
            unsafe { observe(operation, output, status, generation) };
            OBSERVATIONS.fetch_add(1, Ordering::Relaxed);
            MAX_METADATA_US.fetch_max(
                u64::try_from(started.elapsed().as_micros()).unwrap_or(u64::MAX),
                Ordering::Relaxed,
            );
        },
    );
    if panicked {
        PANICS.fetch_add(1, Ordering::Relaxed);
    }
    FORWARDED.fetch_add(1, Ordering::Release);
    status
}
pub(super) fn install_and_enable() -> Result<(), u32> {
    if IN_FLIGHT.load(Ordering::Acquire) != 0 {
        return Err(262);
    }
    GENERATION
        .try_update(Ordering::AcqRel, Ordering::Acquire, |n| n.checked_add(1))
        .map_err(|_| 262u32)?;
    let (base, target) = target()?;
    if ORIGINAL.load(Ordering::Acquire) == 0 {
        let original = unsafe {
            MinHook::create_hook(
                target as *mut c_void,
                get_results as *const () as *mut c_void,
            )
        }
        .map_err(|_| 263u32)?;
        ORIGINAL.store(original as usize, Ordering::Release);
        TARGET.store(target, Ordering::Release);
    } else if TARGET.load(Ordering::Acquire) != target {
        return Err(263);
    }
    BASE.store(base, Ordering::Release);
    *store().lock().unwrap_or_else(|e| e.into_inner()) = LibraryResultReport {
        pinned_image_verified: true,
        hook_installed: true,
        ..Default::default()
    };
    for counter in [
        &SEEN,
        &FORWARDED,
        &PANICS,
        &MISSES,
        &OBSERVATIONS,
        &MAX_METADATA_US,
    ] {
        counter.store(0, Ordering::Release)
    }
    ACTIVE.store(true, Ordering::Release);
    if unsafe { MinHook::enable_hook(target as *mut c_void) }.is_err() {
        ACTIVE.store(false, Ordering::Release);
        return Err(264);
    }
    ENABLED.store(true, Ordering::Release);
    Ok(())
}
pub(super) fn disable() -> Result<(), u32> {
    ACTIVE.store(false, Ordering::Release);
    let target = TARGET.load(Ordering::Acquire);
    if target != 0 {
        match unsafe { MinHook::disable_hook(target as *mut c_void) } {
            Ok(()) | Err(MH_STATUS::MH_ERROR_DISABLED) => {}
            _ => return Err(265),
        }
    }
    ENABLED.store(false, Ordering::Release);
    Ok(())
}
pub(super) fn report() -> Option<LibraryResultReport> {
    let mut report = store().lock().unwrap_or_else(|e| e.into_inner()).clone();
    report.active = ACTIVE.load(Ordering::Acquire);
    report.hook_enabled = ENABLED.load(Ordering::Acquire);
    report.calls_seen = SEEN.load(Ordering::Acquire);
    report.calls_forwarded = FORWARDED.load(Ordering::Acquire);
    report.in_flight_calls = IN_FLIGHT.load(Ordering::Acquire);
    report.metadata_panics = PANICS.load(Ordering::Acquire);
    report.metadata_observations = OBSERVATIONS.load(Ordering::Acquire);
    report.max_metadata_elapsed_us = MAX_METADATA_US.load(Ordering::Acquire);
    report.lock_misses = MISSES.load(Ordering::Acquire);
    Some(report)
}
fn frame(config: StartConfig, creation: u64, status: &str) -> Frame {
    Frame {
        version: VERSION,
        nonce: config.nonce,
        agent_pid: unsafe { windows::Win32::System::Threading::GetCurrentProcessId() },
        agent_created: creation,
        tick_ms: super::tick(),
        active_queues: 0,
        source_hz: None,
        encoded_format: None,
        codec: 0,
        queue_epoch: 0,
        status: status.into(),
        timing: None,
        tap: None,
        library_fetch: None,
        library_result: report(),
        precision: None,
        auxiliary_precision: None,
        boundary: None,
    }
}
fn lease_valid(config: StartConfig, path: &Path) -> bool {
    let now = super::tick();
    let mut bytes = Vec::new();
    std::fs::File::open(path)
        .ok()
        .and_then(|f| f.take(1025).read_to_end(&mut bytes).ok())
        .filter(|_| bytes.len() <= 1024)
        .and_then(|_| serde_json::from_slice::<Lease>(&bytes).ok())
        .is_some_and(|l| {
            l.version == VERSION
                && l.nonce == config.nonce
                && l.tick_ms <= now
                && now - l.tick_ms <= LEASE_MS
        })
}
pub(super) fn monitor(config: StartConfig, state: &Path, lease: &Path, creation: u64) {
    let started = Instant::now();
    while started.elapsed() < Duration::from_secs(120) && lease_valid(config, lease) {
        let _ = write_atomic(
            state,
            &frame(config, creation, "observing_library_result_shape"),
        );
        thread::sleep(Duration::from_millis(200));
    }
    let disabled = disable().is_ok();
    let draining = Instant::now();
    while IN_FLIGHT.load(Ordering::Acquire) != 0 {
        if draining.elapsed() > Duration::from_secs(1) {
            let _ = write_atomic(state, &frame(config, creation, "stop_failed"));
        }
        thread::sleep(Duration::from_millis(25));
    }
    let stopped = disabled && report().is_some_and(|r| r.stopped_verified());
    if stopped {
        let grace = Instant::now();
        while grace.elapsed() < Duration::from_millis(LEASE_MS) && lease_valid(config, lease) {
            let _ = write_atomic(state, &frame(config, creation, "stopping"));
            thread::sleep(Duration::from_millis(200));
        }
    }
    super::finish_mode(
        state,
        &frame(
            config,
            creation,
            if stopped { "stopped" } else { "stop_failed" },
        ),
        stopped,
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn qualifier_never_reads_prefix_before_exact_both_vtables() {
        let base = 0x10000000;
        let op = 0x20000020;
        let mut reads = Vec::new();
        assert!(!qualifies_with(op, base, |p| {
            reads.push(p);
            0
        }));
        assert_eq!(reads, vec![op]);
        reads.clear();
        assert!(!qualifies_with(op, base, |p| {
            reads.push(p);
            if p == op { base + OP_VTABLE } else { 0 }
        }));
        assert_eq!(reads, vec![op, op - 16]);
        assert!(!qualifies_with(0, base, |_| panic!(
            "null must not be read"
        )));
        assert!(!qualifies_with(op + 1, base, |_| panic!(
            "unaligned must not be read"
        )));
    }
    #[test]
    fn shared_getresults_sibling_coroutines_remain_unqualified() {
        let base = 0x10000000;
        let op = 0x20000020;
        for (destroy, accepted) in [
            (DESTROY, true),
            (0x476904, false),
            (0x4783d8, false),
            (0, false),
        ] {
            assert_eq!(
                qualifies_with(op, base, |p| match p {
                    p if p == op => base + OP_VTABLE,
                    p if p == op - 16 => base + PROMISE_VTABLE,
                    p if p == op - 24 => base + destroy,
                    _ => panic!("mutable resume or unrelated memory must not be read"),
                }),
                accepted
            );
        }
    }
    #[test]
    fn original_runs_once_first_and_keeps_its_result_when_metadata_panics() {
        use std::cell::Cell;
        let calls = Cell::new(0);
        for code in [0, 1, -1, i32::MIN] {
            let (result, panicked) = forward_then_observe(
                || {
                    calls.set(calls.get() + 1);
                    code
                },
                |observed| {
                    assert_eq!(observed, code);
                    assert!(calls.get() > 0);
                    panic!("metadata failure")
                },
            );
            assert_eq!(result, code);
            assert!(panicked);
        }
        assert_eq!(calls.get(), 4);
    }
}
