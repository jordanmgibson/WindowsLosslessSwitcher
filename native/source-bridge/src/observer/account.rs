//! Explicit UI-process mode. Observe the identifier of an original current-user acquisition.
use apple_wrapper_probe::{
    account_observation::{self as protocol, AccountFrame, AccountReport, AccountStartConfig},
    bridge_protocol::{LEASE_MS, Lease, VERSION, write_atomic},
};
use minhook::{MH_STATUS, MinHook};
use std::{
    ffi::c_void,
    fs::OpenOptions,
    io::Read,
    os::windows::fs::{MetadataExt, OpenOptionsExt},
    path::{Path, PathBuf},
    sync::{
        Mutex, OnceLock,
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
    },
    thread,
    time::{Duration, Instant},
};
use windows::{
    Win32::System::LibraryLoader::{
        GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS, GetModuleFileNameW, GetModuleHandleExW,
        GetModuleHandleW,
    },
    core::{PCWSTR, w},
};

type AccountHelper = unsafe extern "system-unwind" fn(*mut c_void) -> *mut c_void;
static ORIGINAL: AtomicUsize = AtomicUsize::new(0);
static TARGET: AtomicUsize = AtomicUsize::new(0);
static ACTIVE: AtomicBool = AtomicBool::new(false);
static ENABLED: AtomicBool = AtomicBool::new(false);
static GENERATION: AtomicU64 = AtomicU64::new(1);
static FLIGHTS: AtomicU64 = AtomicU64::new(0);
static SEEN: AtomicU64 = AtomicU64::new(0);
static READ_FAILURES: AtomicU64 = AtomicU64::new(0);
static FORWARDED: AtomicU64 = AtomicU64::new(0);
static RETURNED: AtomicU64 = AtomicU64::new(0);
static UNWOUND: AtomicU64 = AtomicU64::new(0);
static PANICS: AtomicU64 = AtomicU64::new(0);
static MISSES: AtomicU64 = AtomicU64::new(0);
static MAX_US: AtomicU64 = AtomicU64::new(0);
static LOSSES: AtomicU64 = AtomicU64::new(0);
struct Secret([u8; 32]);
impl Drop for Secret {
    fn drop(&mut self) {
        protocol::clear_key(&mut self.0);
    }
}
struct State {
    key: Option<Secret>,
    report: AccountReport,
    scope_generation: u64,
}
static STORE: OnceLock<Mutex<State>> = OnceLock::new();
fn store() -> &'static Mutex<State> {
    STORE.get_or_init(|| {
        Mutex::new(State {
            key: None,
            report: AccountReport::default(),
            scope_generation: 0,
        })
    })
}
fn pin_file(path: &Path, root: &Path, module: bool) -> Result<(), u32> {
    if !protocol::installed_path(path, root, module) {
        return Err(301);
    }
    let expected = if module {
        protocol::MODULE_BYTES
    } else {
        protocol::UI_BYTES
    };
    let digest = if module {
        protocol::MODULE_SHA256
    } else {
        protocol::UI_SHA256
    };
    let mut file = OpenOptions::new()
        .read(true)
        .share_mode(1)
        .open(path)
        .map_err(|_| 302u32)?;
    let before = file.metadata().map_err(|_| 302u32)?;
    if !before.is_file() || before.file_attributes() & 0x400 != 0 || before.len() != expected as u64
    {
        return Err(302);
    }
    let mut bytes = Vec::with_capacity(expected);
    Read::by_ref(&mut file)
        .take(expected as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| 302u32)?;
    let after = file.metadata().map_err(|_| 302u32)?;
    if bytes.len() != expected
        || before.len() != after.len()
        || before.modified().map_err(|_| 302u32)? != after.modified().map_err(|_| 302u32)?
        || super::library_fetch::sha256(&bytes)? != digest
    {
        return Err(303);
    }
    Ok(())
}
fn target() -> Result<usize, u32> {
    let root = PathBuf::from(std::env::var_os("ProgramFiles").ok_or(301u32)?)
        .canonicalize()
        .map_err(|_| 301u32)?;
    let host = std::env::current_exe()
        .map_err(|_| 301u32)?
        .canonicalize()
        .map_err(|_| 301u32)?;
    pin_file(&host, &root, false)?;
    let module = unsafe { GetModuleHandleW(w!("AMP.Services.dll")) }.map_err(|_| 304u32)?;
    let mut text = [0u16; 32768];
    let len = unsafe { GetModuleFileNameW(Some(module), &mut text) } as usize;
    if len == 0 || len >= text.len() {
        return Err(304);
    }
    let path = PathBuf::from(String::from_utf16(&text[..len]).map_err(|_| 304u32)?)
        .canonicalize()
        .map_err(|_| 304u32)?;
    pin_file(&path, &root, true)?;
    if host.parent() != path.parent() {
        return Err(304);
    }
    let target = (module.0 as usize)
        .checked_add(protocol::HELPER_RVA)
        .ok_or(304u32)?;
    if unsafe { std::slice::from_raw_parts(target as *const u8, protocol::HELPER_PREFIX.len()) }
        != protocol::HELPER_PREFIX
    {
        return Err(305);
    }
    // Keep the reviewed code image resident as long as retained trampolines.
    let mut retained = windows::Win32::Foundation::HMODULE::default();
    unsafe {
        GetModuleHandleExW(
            GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS,
            PCWSTR(target as *const u16),
            &mut retained,
        )
    }
    .map_err(|_| 304u32)?;
    if retained != module {
        return Err(304);
    }
    Ok(target)
}
struct Flight {
    original_entered: bool,
    original_returned: bool,
}
impl Drop for Flight {
    fn drop(&mut self) {
        if self.original_entered && !self.original_returned {
            // Runs during foreign C++ unwind. Atomics only: never intercept,
            // translate, allocate, or lock while forwarding that exception.
            UNWOUND.fetch_add(1, Ordering::Release);
            LOSSES.fetch_add(1, Ordering::AcqRel);
        }
        FLIGHTS.fetch_sub(1, Ordering::Release);
    }
}
fn admit(generation: u64) -> Option<Flight> {
    if !ACTIVE.load(Ordering::Acquire) || GENERATION.load(Ordering::Acquire) != generation {
        return None;
    }
    FLIGHTS.fetch_add(1, Ordering::AcqRel);
    let flight = Flight {
        original_entered: false,
        original_returned: false,
    };
    if !ACTIVE.load(Ordering::Acquire) || GENERATION.load(Ordering::Acquire) != generation {
        return None;
    }
    Some(flight)
}
fn observe_identifier(mut identifier: u64, generation: u64) {
    if !ACTIVE.load(Ordering::Acquire) || GENERATION.load(Ordering::Acquire) != generation {
        return;
    }
    let Ok(mut state) = store().try_lock() else {
        MISSES.fetch_add(1, Ordering::Relaxed);
        LOSSES.fetch_add(1, Ordering::AcqRel);
        return;
    };
    let loss_generation = LOSSES.load(Ordering::Acquire);
    state.report.account_scope = None;
    state.report.last_observed_tick = 0;
    // Only the identifier field of the original acquisition's returned current
    // user is observed. No account strings or additional getter is read.
    if identifier == 0 {
        state.report.zero_outputs = state.report.zero_outputs.saturating_add(1);
        return;
    }
    const DOMAIN: &[u8] = b"AppleWrapper active account v1";
    let mut bytes = [0u8; 64];
    bytes[..DOMAIN.len()].copy_from_slice(DOMAIN);
    bytes[DOMAIN.len()..DOMAIN.len() + 8].copy_from_slice(&identifier.to_le_bytes());
    unsafe {
        std::ptr::write_volatile(&mut identifier, 0);
    }
    let digest = state
        .key
        .as_ref()
        .ok_or(306u32)
        .and_then(|key| super::library_fetch::hmac_sha256(&key.0, &bytes[..DOMAIN.len() + 8]));
    for byte in &mut bytes {
        unsafe {
            std::ptr::write_volatile(byte, 0);
        }
    }
    match digest {
        Ok(digest) => {
            if LOSSES.load(Ordering::Acquire) == loss_generation {
                state.report.account_scope = Some(format!(
                    "account-hmac256-{}",
                    digest
                        .iter()
                        .map(|byte| format!("{byte:02x}"))
                        .collect::<String>()
                ));
                state.report.last_observed_tick = super::tick();
                state.scope_generation = loss_generation;
            }
            state.report.successful_nonzero_outputs =
                state.report.successful_nonzero_outputs.saturating_add(1);
        }
        Err(_) => {
            state.report.crypto_failures = state.report.crypto_failures.saturating_add(1);
            LOSSES.fetch_add(1, Ordering::AcqRel);
        }
    }
}
fn returned_identifier(output: *mut c_void, returned: *mut c_void) -> Option<u64> {
    use windows::Win32::System::{
        Diagnostics::Debug::ReadProcessMemory, Threading::GetCurrentProcess,
    };
    if output.is_null() || output != returned {
        return None;
    }
    fn word(address: usize) -> Option<u64> {
        let mut value = 0u64;
        let mut copied = 0usize;
        unsafe {
            ReadProcessMemory(
                GetCurrentProcess(),
                address as *const c_void,
                (&mut value as *mut u64).cast(),
                8,
                Some(&mut copied),
            )
            .ok()?;
        }
        (copied == 8).then_some(value)
    }
    let object = usize::try_from(word(returned as usize)?).ok()?;
    if object == 0 {
        return None;
    }
    word(object.checked_add(0x20)?)
}

unsafe extern "system-unwind" fn cached_account_helper(output: *mut c_void) -> *mut c_void {
    let original: AccountHelper = unsafe { std::mem::transmute(ORIGINAL.load(Ordering::Acquire)) };
    let generation = GENERATION.load(Ordering::Acquire);
    let Some(mut flight) = admit(generation) else {
        return unsafe { original(output) };
    };
    SEEN.fetch_add(1, Ordering::Relaxed);
    flight.original_entered = true;
    FORWARDED.fetch_add(1, Ordering::Release);
    // Deliberately outside catch_unwind. Original C++ exceptions cross this
    // system-unwind frame unchanged; Flight Drop only invalidates metadata.
    let returned = unsafe { original(output) };
    flight.original_returned = true;
    RETURNED.fetch_add(1, Ordering::Release);
    if !ACTIVE.load(Ordering::Acquire) || GENERATION.load(Ordering::Acquire) != generation {
        return returned;
    }
    let started = Instant::now();
    let panicked = match returned_identifier(output, returned) {
        Some(identifier) => protocol::observe_returned_identifier(identifier, |identifier| {
            observe_identifier(identifier, generation)
        }),
        None => {
            READ_FAILURES.fetch_add(1, Ordering::Relaxed);
            LOSSES.fetch_add(1, Ordering::AcqRel);
            false
        }
    };
    MAX_US.fetch_max(
        u64::try_from(started.elapsed().as_micros()).unwrap_or(u64::MAX),
        Ordering::Relaxed,
    );
    if panicked {
        PANICS.fetch_add(1, Ordering::Relaxed);
        LOSSES.fetch_add(1, Ordering::AcqRel);
    }
    returned
}
pub(super) fn install_and_enable(key: &[u8; 32]) -> Result<(), u32> {
    if FLIGHTS.load(Ordering::Acquire) != 0 {
        return Err(307);
    }
    GENERATION
        .try_update(Ordering::AcqRel, Ordering::Acquire, |value| {
            value.checked_add(1)
        })
        .map_err(|_| 307u32)?;
    let target = target()?;
    if ORIGINAL.load(Ordering::Acquire) == 0 {
        let original = unsafe {
            MinHook::create_hook(
                target as *mut c_void,
                cached_account_helper as *const () as *mut c_void,
            )
        }
        .map_err(|_| 308u32)?;
        ORIGINAL.store(original as usize, Ordering::Release);
        TARGET.store(target, Ordering::Release);
    } else if TARGET.load(Ordering::Acquire) != target {
        return Err(308);
    }
    *store().lock().unwrap_or_else(|error| error.into_inner()) = State {
        key: Some(Secret(*key)),
        report: AccountReport {
            pinned_images_verified: true,
            hook_installed: true,
            ..Default::default()
        },
        scope_generation: 0,
    };
    LOSSES.store(0, Ordering::Release);
    for counter in [
        &SEEN,
        &FORWARDED,
        &RETURNED,
        &UNWOUND,
        &MISSES,
        &PANICS,
        &MAX_US,
        &READ_FAILURES,
    ] {
        counter.store(0, Ordering::Release);
    }
    ACTIVE.store(true, Ordering::Release);
    if unsafe { MinHook::enable_hook(target as *mut c_void) }.is_err() {
        ACTIVE.store(false, Ordering::Release);
        return Err(309);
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
            _ => return Err(310),
        }
    }
    ENABLED.store(false, Ordering::Release);
    Ok(())
}
pub(super) fn cleanup_failed_start() -> bool {
    let disabled = disable().is_ok();
    while FLIGHTS.load(Ordering::Acquire) != 0 {
        thread::sleep(Duration::from_millis(25));
    }
    store()
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .key = None;
    disabled
}
fn report() -> AccountReport {
    report_with(|| {})
}
fn report_with(after_initial_check: impl FnOnce()) -> AccountReport {
    let generation = GENERATION.load(Ordering::Acquire);
    let state = store().lock().unwrap_or_else(|error| error.into_inner());
    let mut report = state.report.clone();
    let now = super::tick();
    if state.scope_generation != LOSSES.load(Ordering::Acquire)
        || report.last_observed_tick > now
        || now - report.last_observed_tick > 1500
    {
        report.account_scope = None;
    }
    after_initial_check();
    report.active = ACTIVE.load(Ordering::Acquire);
    report.hook_enabled = ENABLED.load(Ordering::Acquire);
    report.calls_seen = SEEN.load(Ordering::Acquire);
    report.output_read_failures = READ_FAILURES.load(Ordering::Acquire);
    report.calls_forwarded = FORWARDED.load(Ordering::Acquire);
    report.normal_returned_calls = RETURNED.load(Ordering::Acquire);
    report.original_unwound_calls = UNWOUND.load(Ordering::Acquire);
    report.in_flight_calls = FLIGHTS.load(Ordering::Acquire);
    report.lock_misses = MISSES.load(Ordering::Acquire);
    report.metadata_panics = PANICS.load(Ordering::Acquire);
    report.max_metadata_elapsed_us = MAX_US.load(Ordering::Acquire);
    // A callback can miss the held STORE mutex, invalidate LOSSES and finish
    // while these counters are collected. Recheck after observing its drained
    // Flight so new completed-call totals cannot retain the old account scope.
    if generation != GENERATION.load(Ordering::Acquire)
        || state.scope_generation != LOSSES.load(Ordering::Acquire)
    {
        report.account_scope = None;
    }
    report
}
pub(super) struct MonitorConfig {
    pub nonce: u64,
    pub ui_pid: u32,
    pub ui_created: u64,
    pub seconds: u32,
}
fn frame(config: &MonitorConfig, status: &str) -> AccountFrame {
    AccountFrame {
        version: protocol::VERSION,
        nonce: config.nonce,
        ui_pid: config.ui_pid,
        ui_created: config.ui_created,
        tick_ms: super::tick(),
        status: status.into(),
        report: report(),
    }
}
fn lease_valid(nonce: u64, path: &Path) -> bool {
    let mut bytes = Vec::new();
    let now = super::tick();
    std::fs::File::open(path)
        .ok()
        .and_then(|file| file.take(1025).read_to_end(&mut bytes).ok())
        .filter(|_| bytes.len() <= 1024)
        .and_then(|_| serde_json::from_slice::<Lease>(&bytes).ok())
        .is_some_and(|lease| {
            lease.version == VERSION
                && lease.nonce == nonce
                && lease.tick_ms <= now
                && now - lease.tick_ms <= LEASE_MS
        })
}
pub(super) fn monitor(config: MonitorConfig, state: PathBuf, lease: PathBuf) {
    let started = Instant::now();
    while started.elapsed() < Duration::from_secs(u64::from(config.seconds))
        && lease_valid(config.nonce, &lease)
    {
        let _ = write_atomic(&state, &frame(&config, "observing_account_scope"));
        thread::sleep(Duration::from_millis(200));
    }
    let disabled = disable().is_ok();
    let draining = Instant::now();
    while FLIGHTS.load(Ordering::Acquire) != 0 {
        if draining.elapsed() > Duration::from_secs(1) {
            let _ = write_atomic(&state, &frame(&config, "stop_failed"));
        }
        thread::sleep(Duration::from_millis(25));
    }
    store()
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .key = None;
    let stopped = disabled && report().stopped_verified();
    let final_frame = frame(&config, if stopped { "stopped" } else { "stop_failed" });
    super::finish_with(&super::LIFECYCLE, &super::ACTIVE, stopped, || {
        let _ = write_atomic(&state, &final_frame);
    });
}
pub(super) fn start(config: &AccountStartConfig) -> Result<(), u32> {
    if config.ui_pid != unsafe { windows::Win32::System::Threading::GetCurrentProcessId() }
        || config.ui_created != super::created()
    {
        return Err(311);
    }
    let state = super::string_path(&config.state_path)?;
    let lease = super::string_path(&config.lease_path)?;
    if !lease_valid(config.nonce, &lease) {
        return Err(312);
    }
    install_and_enable(&config.privacy_key)?;
    let monitor_config = MonitorConfig {
        nonce: config.nonce,
        ui_pid: config.ui_pid,
        ui_created: config.ui_created,
        seconds: config.seconds,
    };
    if thread::Builder::new()
        .name("apple-account-scope-observer".into())
        .spawn(move || monitor(monitor_config, state, lease))
        .is_err()
    {
        let _ = disable();
        return Err(313);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    static TEST_STATE: Mutex<()> = Mutex::new(());
    static TEST_CALLS: AtomicU64 = AtomicU64::new(0);
    static TEST_OUTPUT: AtomicUsize = AtomicUsize::new(0);
    static TEST_MODE: AtomicU64 = AtomicU64::new(0);

    unsafe extern "system-unwind" fn acquisition_fixture(output: *mut c_void) -> *mut c_void {
        assert_eq!(output as usize, TEST_OUTPUT.load(Ordering::Acquire));
        TEST_CALLS.fetch_add(1, Ordering::Release);
        // The caller owns this two-word wrapper for the entire synchronous call.
        unsafe { output.cast::<usize>().add(1).write(0x1234_5678) };
        match TEST_MODE.load(Ordering::Acquire) {
            2 => ACTIVE.store(false, Ordering::Release),
            3 => {
                GENERATION.fetch_add(1, Ordering::AcqRel);
            }
            4 => return std::ptr::null_mut(),
            _ => {}
        }
        output
    }

    #[test]
    fn acquisition_detour_preserves_pointer_and_output_across_100_calls() {
        let _test = TEST_STATE.lock().unwrap();
        let saved_original =
            ORIGINAL.swap(acquisition_fixture as *const () as usize, Ordering::AcqRel);
        for case in 0..100u64 {
            let mode = case % 6;
            TEST_MODE.store(mode, Ordering::Release);
            TEST_CALLS.store(0, Ordering::Release);
            GENERATION.store(200, Ordering::Release);
            ACTIVE.store(mode != 1, Ordering::Release);
            for counter in [
                &SEEN,
                &FORWARDED,
                &RETURNED,
                &UNWOUND,
                &FLIGHTS,
                &READ_FAILURES,
                &LOSSES,
            ] {
                counter.store(0, Ordering::Release);
            }
            *store().lock().unwrap() = State {
                key: Some(Secret([7; 32])),
                scope_generation: 0,
                report: AccountReport::default(),
            };
            let mut object = [0u64; 8];
            object[4] = case + 1;
            let object_before = object;
            let first = if mode == 5 {
                1
            } else {
                object.as_mut_ptr() as usize
            };
            let mut wrapper = [first, 0usize];
            let output = wrapper.as_mut_ptr().cast();
            TEST_OUTPUT.store(output as usize, Ordering::Release);
            let returned = unsafe { cached_account_helper(output) };
            assert_eq!(
                returned,
                if mode == 4 {
                    std::ptr::null_mut()
                } else {
                    output
                }
            );
            assert_eq!(TEST_CALLS.load(Ordering::Acquire), 1);
            assert_eq!(wrapper, [first, 0x1234_5678]);
            assert_eq!(object, object_before);
            assert_eq!(FLIGHTS.load(Ordering::Acquire), 0);
            assert_eq!(SEEN.load(Ordering::Acquire), u64::from(mode != 1));
            assert_eq!(FORWARDED.load(Ordering::Acquire), u64::from(mode != 1));
            assert_eq!(RETURNED.load(Ordering::Acquire), u64::from(mode != 1));
            assert_eq!(READ_FAILURES.load(Ordering::Acquire), u64::from(mode >= 4));
            let state = store().lock().unwrap();
            assert_eq!(state.report.account_scope.is_some(), mode == 0);
        }
        ACTIVE.store(false, Ordering::Release);
        ORIGINAL.store(saved_original, Ordering::Release);
    }

    #[test]
    fn acquisition_outputs_read_only_the_bounded_identifier_for_100_objects() {
        for identifier in 0..100u64 {
            let mut object = [0u64; 8];
            object[4] = identifier;
            object[5] = u64::MAX;
            let mut wrapper = [object.as_mut_ptr() as usize, 0];
            let output = wrapper.as_mut_ptr().cast();
            assert_eq!(returned_identifier(output, output), Some(identifier));
            assert_eq!(returned_identifier(output, std::ptr::null_mut()), None);
            assert_eq!(returned_identifier(std::ptr::null_mut(), output), None);
            wrapper[0] = 0;
            std::hint::black_box(&wrapper);
            assert_eq!(returned_identifier(output, output), None);
            wrapper[0] = usize::MAX;
            std::hint::black_box(&wrapper);
            assert_eq!(returned_identifier(output, output), None);
            let bad = std::ptr::dangling_mut::<c_void>();
            assert_eq!(returned_identifier(bad, bad), None);
        }
    }
    #[test]
    fn one_hundred_flight_exits_invalidate_unwound_scopes_without_locking() {
        let _test = TEST_STATE.lock().unwrap();
        for case in 0..100 {
            UNWOUND.store(0, Ordering::Release);
            LOSSES.store(0, Ordering::Release);
            FLIGHTS.store(1, Ordering::Release);
            let returned = case % 2 == 0;
            // Holding the report mutex proves this Drop uses atomics only.
            let _state = store().lock().unwrap_or_else(|error| error.into_inner());
            drop(Flight {
                original_entered: true,
                original_returned: returned,
            });
            assert_eq!(FLIGHTS.load(Ordering::Acquire), 0);
            assert_eq!(UNWOUND.load(Ordering::Acquire), u64::from(!returned));
            assert_eq!(LOSSES.load(Ordering::Acquire), u64::from(!returned));
            FLIGHTS.store(1, Ordering::Release);
            drop(Flight {
                original_entered: false,
                original_returned: false,
            });
            assert_eq!(FLIGHTS.load(Ordering::Acquire), 0);
            assert_eq!(UNWOUND.load(Ordering::Acquire), u64::from(!returned));
        }
    }
    #[test]
    fn completed_call_during_report_cannot_retain_scope_after_lock_miss() {
        let _test = TEST_STATE.lock().unwrap();
        for mode_changed in [false, true] {
            let generation = 100;
            GENERATION.store(generation, Ordering::Release);
            ACTIVE.store(true, Ordering::Release);
            LOSSES.store(0, Ordering::Release);
            MISSES.store(0, Ordering::Release);
            SEEN.store(1, Ordering::Release);
            FORWARDED.store(1, Ordering::Release);
            RETURNED.store(1, Ordering::Release);
            UNWOUND.store(0, Ordering::Release);
            FLIGHTS.store(0, Ordering::Release);
            *store().lock().unwrap() = State {
                key: None,
                scope_generation: 0,
                report: AccountReport {
                    last_observed_tick: super::super::tick(),
                    account_scope: Some(format!("account-hmac256-{}", "a".repeat(64))),
                    ..Default::default()
                },
            };
            let report = report_with(|| {
                if mode_changed {
                    GENERATION.fetch_add(1, Ordering::AcqRel);
                    return;
                }
                // Reproduce an actual metadata try_lock miss after the early
                // epoch check, followed by normal completion and Flight Drop.
                SEEN.fetch_add(1, Ordering::Release);
                FORWARDED.fetch_add(1, Ordering::Release);
                RETURNED.fetch_add(1, Ordering::Release);
                FLIGHTS.store(1, Ordering::Release);
                observe_identifier(7, generation);
                drop(Flight {
                    original_entered: true,
                    original_returned: true,
                });
            });
            assert!(report.account_scope.is_none());
            assert!(report.forwarding_complete());
            if !mode_changed {
                assert_eq!(report.calls_seen, 2);
                assert_eq!(report.lock_misses, 1);
                assert_eq!(LOSSES.load(Ordering::Acquire), 1);
            }
        }
        ACTIVE.store(false, Ordering::Release);
    }
}
