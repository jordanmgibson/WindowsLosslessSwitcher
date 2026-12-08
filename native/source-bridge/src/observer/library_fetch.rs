//! Explicit request-only diagnostic. No library client is created, no response
//! is awaited and no query/registration/authentication/playback action is sent.
use apple_wrapper_probe::{
    bridge_protocol::{Frame, LEASE_MS, Lease, StartConfig, VERSION},
    library_query_request::{
        LibraryFetchReport, MAX_UTF16, Outcome, Summary, classify_utf16, observe_then_forward,
    },
};
use minhook::{MH_STATUS, MinHook};
use std::{
    ffi::c_void,
    fs::OpenOptions,
    io::Read,
    mem::ManuallyDrop,
    os::windows::fs::{MetadataExt, OpenOptionsExt},
    path::Path,
    sync::{
        Mutex,
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
    },
    thread,
    time::Duration,
};
use windows::{
    Win32::System::{LibraryLoader::GetModuleHandleW, WinRT::WindowsGetStringRawBuffer},
    core::HSTRING,
};

type Fetch = unsafe extern "system" fn(*mut c_void, *mut c_void, *mut *mut c_void) -> i32;
const PACKAGE: &str = "AppleInc.AppleMusicWin_1.1792.39942.0_x64__nzyj5cx40ttqa";
const IMAGE_BYTES: usize = 19_101_048;
const RVA: usize = 0x458eb4;
const DIGEST: [u8; 32] = [
    0xd7, 0x9b, 0x25, 0x62, 0x25, 0x1d, 0xb7, 0xa7, 0x2e, 0x2b, 0x44, 0xc2, 0x02, 0xeb, 0x61, 0xa2,
    0x20, 0xb1, 0x0a, 0xae, 0xda, 0x08, 0x52, 0x95, 0xce, 0xe3, 0xeb, 0x0e, 0xba, 0x54, 0xb6, 0xf5,
];
const PREFIX: [u8; 32] = [
    0x48, 0x89, 0x5c, 0x24, 0x20, 0x57, 0x48, 0x83, 0xec, 0x30, 0x49, 0x8b, 0xd8, 0x48, 0x8b, 0xf9,
    0x49, 0xc7, 0x00, 0, 0, 0, 0, 0x48, 0x8b, 0xca, 0xe8, 0x49, 0x82, 0xdb, 0xff, 0x48,
];
static ORIGINAL: AtomicUsize = AtomicUsize::new(0);
static TARGET: AtomicUsize = AtomicUsize::new(0);
static ACTIVE: AtomicBool = AtomicBool::new(false);
static ENABLED: AtomicBool = AtomicBool::new(false);
static IN_FLIGHT: AtomicU64 = AtomicU64::new(0);
static GENERATION: AtomicU64 = AtomicU64::new(1);
static REQUESTS: AtomicU64 = AtomicU64::new(0);
static FORWARDED: AtomicU64 = AtomicU64::new(0);
static PANICS: AtomicU64 = AtomicU64::new(0);
static MISSES: AtomicU64 = AtomicU64::new(0);
static REPORT: Mutex<LibraryFetchReport> = Mutex::new(LibraryFetchReport {
    active: false,
    pinned_image_verified: false,
    hook_installed: false,
    hook_enabled: false,
    hooks_retained_until_agent_exit: true,
    metadata_only: true,
    requests_seen: 0,
    calls_forwarded: 0,
    returned_operation_canonical: 0,
    returned_operation_other: 0,
    returned_operation_missing: 0,
    failed_fetch_hresult: 0,
    metadata_panics: 0,
    lock_misses: 0,
    requests_parsed: 0,
    malformed_requests: 0,
    oversized_requests: 0,
    invalid_unicode_requests: 0,
    unknown_framing_requests: 0,
    json_requests: 0,
    binary_plist_requests: 0,
    dictionary_requests: 0,
    array_requests: 0,
    query_dictionary_count: 0,
    recognized_key_counts: [0; 17],
    kind_counts: Vec::new(),
    kind_slots_exhausted: 0,
    range_count_buckets: [0; 8],
    range_start_buckets: [0; 3],
    raw_request_saved: false,
    result_observed: false,
    account_or_identity_verified: false,
    native_actions_requested: false,
    supported_request_schema_verified: false,
    query_key_semantics_verified: false,
});

#[link(name = "bcrypt")]
unsafe extern "system" {
    fn BCryptOpenAlgorithmProvider(
        handle: *mut *mut c_void,
        algorithm: *const u16,
        implementation: *const u16,
        flags: u32,
    ) -> i32;
    fn BCryptHash(
        handle: *mut c_void,
        secret: *const u8,
        secret_length: u32,
        data: *const u8,
        data_length: u32,
        digest: *mut u8,
        digest_length: u32,
    ) -> i32;
    fn BCryptCloseAlgorithmProvider(handle: *mut c_void, flags: u32) -> i32;
}
struct Algorithm(*mut c_void);
impl Drop for Algorithm {
    fn drop(&mut self) {
        let _ = unsafe { BCryptCloseAlgorithmProvider(self.0, 0) };
    }
}
pub(super) fn sha256(bytes: &[u8]) -> Result<[u8; 32], u32> {
    hash(bytes, None)
}
pub(super) fn hmac_sha256(key: &[u8; 32], bytes: &[u8]) -> Result<[u8; 32], u32> {
    hash(bytes, Some(key))
}
fn hash(bytes: &[u8], key: Option<&[u8; 32]>) -> Result<[u8; 32], u32> {
    let mut handle = std::ptr::null_mut();
    let algorithm = [83, 72, 65, 50, 53, 54, 0];
    let status = unsafe {
        BCryptOpenAlgorithmProvider(
            &mut handle,
            algorithm.as_ptr(),
            std::ptr::null(),
            if key.is_some() { 8 } else { 0 },
        )
    };
    if status != 0 || handle.is_null() {
        return Err(241);
    }
    let handle = Algorithm(handle);
    let mut digest = [0; 32];
    if unsafe {
        BCryptHash(
            handle.0,
            key.map_or(std::ptr::null(), |key| key.as_ptr()),
            if key.is_some() { 32 } else { 0 },
            bytes.as_ptr(),
            u32::try_from(bytes.len()).map_err(|_| 242u32)?,
            digest.as_mut_ptr(),
            32,
        )
    } != 0
    {
        return Err(242);
    }
    Ok(digest)
}
fn allowed_path(path: &Path, program_files: &Path) -> bool {
    path.file_name()
        .is_some_and(|n| n.eq_ignore_ascii_case("AMPLibraryAgent.exe"))
        && path
            .parent()
            .and_then(Path::file_name)
            .is_some_and(|n| n == PACKAGE)
        && path.parent().and_then(Path::parent) == Some(program_files.join("WindowsApps").as_path())
}
pub(super) fn pinned_image_base() -> Result<usize, u32> {
    let path = std::env::current_exe()
        .map_err(|_| 243u32)?
        .canonicalize()
        .map_err(|_| 243u32)?;
    let root = std::path::PathBuf::from(std::env::var_os("ProgramFiles").ok_or(243u32)?)
        .canonicalize()
        .map_err(|_| 243u32)?;
    if !allowed_path(&path, &root) {
        return Err(243);
    }
    let mut file = OpenOptions::new()
        .read(true)
        .share_mode(1)
        .open(&path)
        .map_err(|_| 244u32)?;
    let before = file.metadata().map_err(|_| 244u32)?;
    if !before.is_file()
        || before.file_attributes() & 0x400 != 0
        || before.len() != IMAGE_BYTES as u64
    {
        return Err(244);
    }
    let mut bytes = Vec::with_capacity(IMAGE_BYTES);
    Read::by_ref(&mut file)
        .take(IMAGE_BYTES as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| 244u32)?;
    let after = file.metadata().map_err(|_| 244u32)?;
    if bytes.len() != IMAGE_BYTES
        || before.modified().map_err(|_| 245u32)? != after.modified().map_err(|_| 245u32)?
        || before.len() != after.len()
        || sha256(&bytes)? != DIGEST
    {
        return Err(245);
    }
    let base = unsafe { GetModuleHandleW(None) }.map_err(|_| 246u32)?.0 as usize;
    Ok(base)
}
fn qualify_target() -> Result<usize, u32> {
    let base = pinned_image_base()?;
    let target = base.checked_add(RVA).ok_or(246u32)?;
    // Hash qualifies the exact known image. Validate its loaded function
    // prefix too, refusing another existing detour or modified target.
    if unsafe { std::slice::from_raw_parts(target as *const u8, PREFIX.len()) } != PREFIX {
        return Err(246);
    }
    Ok(target)
}

struct Flight<'a>(&'a AtomicU64);
impl Drop for Flight<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::Release);
    }
}
fn admit<'a>(
    active: &AtomicBool,
    generation: &AtomicU64,
    in_flight: &'a AtomicU64,
    captured: u64,
) -> Option<Flight<'a>> {
    if !active.load(Ordering::Acquire) || generation.load(Ordering::Acquire) != captured {
        return None;
    }
    in_flight.fetch_add(1, Ordering::AcqRel);
    let flight = Flight(in_flight);
    if !active.load(Ordering::Acquire) || generation.load(Ordering::Acquire) != captured {
        return None;
    }
    Some(flight)
}
unsafe fn observe(request: *mut c_void) {
    let Ok(mut report) = REPORT.try_lock() else {
        MISSES.fetch_add(1, Ordering::Relaxed);
        return;
    };
    // Borrow the native string for this call only. ManuallyDrop prevents
    // deleting or duplicating the app's HSTRING ownership.
    let string = ManuallyDrop::new(unsafe { std::mem::transmute::<*mut c_void, HSTRING>(request) });
    let mut length = 0;
    let pointer = unsafe { WindowsGetStringRawBuffer(&string, Some(&mut length)) };
    let summary = if length as usize > MAX_UTF16 {
        Summary::unknown(Outcome::Oversized)
    } else if length == 0 {
        classify_utf16(&[])
    } else if pointer.is_null() {
        Summary::unknown(Outcome::Malformed)
    } else {
        classify_utf16(unsafe { std::slice::from_raw_parts(pointer.0, length as usize) })
    };
    report.observe(&summary);
}
unsafe extern "system" fn fetch(
    this: *mut c_void,
    request: *mut c_void,
    operation: *mut *mut c_void,
) -> i32 {
    let original: Fetch = unsafe { std::mem::transmute(ORIGINAL.load(Ordering::Acquire)) };
    let generation = GENERATION.load(Ordering::Acquire);
    let Some(_flight) = admit(&ACTIVE, &GENERATION, &IN_FLIGHT, generation) else {
        return unsafe { original(this, request, operation) };
    };
    REQUESTS.fetch_add(1, Ordering::Relaxed);
    let (status, panicked) = observe_then_forward(
        || unsafe { observe(request) },
        || {
            let status = unsafe { original(this, request, operation) };
            let failed = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                if !ACTIVE.load(Ordering::Acquire)
                    || GENERATION.load(Ordering::Acquire) != generation
                {
                    return;
                }
                let Ok(mut report) = REPORT.try_lock() else {
                    MISSES.fetch_add(1, Ordering::Relaxed);
                    return;
                };
                if status != 0 {
                    report.failed_fetch_hresult = report.failed_fetch_hresult.saturating_add(1);
                } else if operation.is_null() || unsafe { (*operation).is_null() } {
                    report.returned_operation_missing =
                        report.returned_operation_missing.saturating_add(1);
                } else {
                    // The successful original ABI supplies a caller-owned
                    // interface reference. Read its immutable vtable only;
                    // never retain it, invoke it, or read a result/prefix.
                    let table = unsafe { (*operation as *const usize).read() };
                    let canonical = TARGET
                        .load(Ordering::Acquire)
                        .checked_sub(RVA)
                        .and_then(|base| base.checked_add(0xd18a38));
                    if canonical == Some(table) {
                        report.returned_operation_canonical =
                            report.returned_operation_canonical.saturating_add(1);
                    } else {
                        report.returned_operation_other =
                            report.returned_operation_other.saturating_add(1);
                    }
                }
            }))
            .is_err();
            if failed {
                PANICS.fetch_add(1, Ordering::Relaxed);
            }
            status
        },
    );
    if panicked {
        PANICS.fetch_add(1, Ordering::Relaxed);
    }
    FORWARDED.fetch_add(1, Ordering::Relaxed);
    status
}

pub(super) fn install_and_enable() -> Result<(), u32> {
    if IN_FLIGHT.load(Ordering::Acquire) != 0 {
        return Err(247);
    }
    GENERATION
        .try_update(Ordering::AcqRel, Ordering::Acquire, |old| {
            old.checked_add(1)
        })
        .map_err(|_| 247u32)?;
    let target = qualify_target()?;
    if ORIGINAL.load(Ordering::Acquire) == 0 {
        let original = unsafe {
            MinHook::create_hook(target as *mut c_void, fetch as *const () as *mut c_void)
        }
        .map_err(|_| 248u32)?;
        ORIGINAL.store(original as usize, Ordering::Release);
        TARGET.store(target, Ordering::Release);
    } else if TARGET.load(Ordering::Acquire) != target {
        return Err(248);
    }
    *REPORT.lock().unwrap_or_else(|error| error.into_inner()) = LibraryFetchReport {
        pinned_image_verified: true,
        hook_installed: true,
        ..Default::default()
    };
    for counter in [&REQUESTS, &FORWARDED, &PANICS, &MISSES] {
        counter.store(0, Ordering::Release);
    }
    ACTIVE.store(true, Ordering::Release);
    if unsafe { MinHook::enable_hook(target as *mut c_void) }.is_err() {
        ACTIVE.store(false, Ordering::Release);
        return Err(249);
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
            _ => return Err(250),
        }
    }
    ENABLED.store(false, Ordering::Release);
    Ok(())
}
pub(super) fn report() -> Option<LibraryFetchReport> {
    let mut value = REPORT
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .clone();
    value.active = ACTIVE.load(Ordering::Acquire);
    value.hook_enabled = ENABLED.load(Ordering::Acquire);
    value.requests_seen = REQUESTS.load(Ordering::Acquire);
    value.calls_forwarded = FORWARDED.load(Ordering::Acquire);
    value.metadata_panics = PANICS.load(Ordering::Acquire);
    value.lock_misses = MISSES.load(Ordering::Acquire);
    Some(value)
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
        library_fetch: report(),
        library_result: None,
        precision: None,
        auxiliary_precision: None,
        boundary: None,
    }
}
fn lease_valid(config: StartConfig, lease: &Path) -> bool {
    let now = super::tick();
    let mut bytes = Vec::new();
    std::fs::File::open(lease)
        .ok()
        .and_then(|file| file.take(1025).read_to_end(&mut bytes).ok())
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
    let observed_since = std::time::Instant::now();
    loop {
        if observed_since.elapsed() >= Duration::from_secs(120) {
            break;
        }
        if !lease_valid(config, lease) {
            break;
        }
        let _ = apple_wrapper_probe::bridge_protocol::write_atomic(
            state,
            &frame(config, creation, "observing_library_fetch"),
        );
        thread::sleep(Duration::from_millis(200));
    }
    let disabled = disable().is_ok();
    // Acknowledgement is withheld while an observed call is in flight. Keep
    // trampoline storage loaded, and never remove it while another thread can
    // still return through it.
    let start = std::time::Instant::now();
    while IN_FLIGHT.load(Ordering::Acquire) != 0 {
        if start.elapsed() >= Duration::from_secs(1) {
            let _ = apple_wrapper_probe::bridge_protocol::write_atomic(
                state,
                &frame(config, creation, "stop_failed"),
            );
        }
        thread::sleep(Duration::from_millis(25));
    }
    let stopped = disabled
        && report()
            .is_some_and(|r| !r.active && !r.hook_enabled && r.requests_seen == r.calls_forwarded);
    if stopped {
        // The independent 120-second cap can expire before the controller's
        // stop request. Keep a disabled, NONTERMINAL heartbeat while that old
        // lease remains valid. Publish the final ack only after all old writes.
        // No metadata interception is re-enabled during this bounded grace.
        let grace = std::time::Instant::now();
        while grace.elapsed() < Duration::from_millis(LEASE_MS) && lease_valid(config, lease) {
            let _ = apple_wrapper_probe::bridge_protocol::write_atomic(
                state,
                &frame(config, creation, "stopping"),
            );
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
    fn stale_callbacks_are_not_admitted_into_a_later_probe() {
        let active = AtomicBool::new(true);
        let generation = AtomicU64::new(3);
        let in_flight = AtomicU64::new(0);
        assert!(admit(&active, &generation, &in_flight, 2).is_none());
        assert_eq!(in_flight.load(Ordering::Acquire), 0);
        let flight = admit(&active, &generation, &in_flight, 3).unwrap();
        assert_eq!(in_flight.load(Ordering::Acquire), 1);
        active.store(false, Ordering::Release);
        assert!(admit(&active, &generation, &in_flight, 3).is_none());
        drop(flight);
        assert_eq!(in_flight.load(Ordering::Acquire), 0);
        generation.store(4, Ordering::Release);
        active.store(true, Ordering::Release);
        assert!(admit(&active, &generation, &in_flight, 3).is_none());
        assert!(admit(&active, &generation, &in_flight, 4).is_some());
        assert_eq!(in_flight.load(Ordering::Acquire), 0);
    }
    #[test]
    fn only_the_reviewed_installed_package_path_is_admitted() {
        let root = Path::new(r"C:\Program Files");
        let good = root
            .join("WindowsApps")
            .join(PACKAGE)
            .join("AMPLibraryAgent.exe");
        assert!(allowed_path(&good, root));
        for bad in [
            root.join("WindowsApps")
                .join("AppleInc.AppleMusicWin_9.0_x64__nzyj5cx40ttqa")
                .join("AMPLibraryAgent.exe"),
            root.join(PACKAGE).join("AMPLibraryAgent.exe"),
            good.with_file_name("AppleMusic.exe"),
        ] {
            assert!(!allowed_path(&bad, root));
        }
    }
}
