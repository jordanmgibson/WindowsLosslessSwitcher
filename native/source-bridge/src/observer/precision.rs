//! Original public calls only. Cookie/data pointers are compared transiently
//! within bounded thread-local call scopes; their payloads are never read.
use apple_wrapper_probe::{
    bridge_protocol::{Frame, LEASE_MS, Lease, StartConfig, VERSION, write_atomic},
    precision_observation::{AsbdShape, CallKind, CallMetadata, PrecisionReport},
};
use minhook::{MH_STATUS, MinHook};
use std::{
    cell::Cell,
    ffi::c_void,
    fs::OpenOptions,
    io::Read,
    os::windows::fs::{MetadataExt, OpenOptionsExt},
    path::Path,
    sync::{
        Mutex, OnceLock,
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
    },
    thread,
    time::{Duration, Instant},
};
use windows::{
    Win32::{
        Foundation::HMODULE,
        System::LibraryLoader::{GetModuleFileNameW, GetModuleHandleExW},
    },
    core::w,
};

const AQMC: u32 = u32::from_be_bytes(*b"aqmc");
const FMTI: u32 = u32::from_be_bytes(*b"fmti");
const ACFI: u32 = u32::from_be_bytes(*b"acfi");
const PACKAGE: &str = "AppleInc.AppleMusicWin_1.1792.39942.0_x64__nzyj5cx40ttqa";
const IMAGE_BYTES: usize = 8_981_968;
const DIGEST: [u8; 32] = [
    0x9d, 0x40, 0x61, 0xb8, 0xf4, 0x82, 0xb7, 0xf2, 0x54, 0x80, 0x79, 0xa9, 0x6b, 0xc3, 0xb5, 0xb3,
    0x0b, 0x23, 0xf2, 0xae, 0xbb, 0x4d, 0x5d, 0xf4, 0x44, 0x33, 0x1b, 0xa9, 0x0f, 0xe8, 0x86, 0xd8,
];
const RVAS: [usize; 3] = [0x4e68d0, 0x4ec3f0, 0x5d2190];
const PREFIXES: [[u8; 32]; 3] = [
    [
        0x40, 0x55, 0x57, 0x41, 0x54, 0x41, 0x56, 0x41, 0x57, 0x48, 0x8d, 0x6c, 0x24, 0xc9, 0x48,
        0x81, 0xec, 0xe0, 0, 0, 0, 0x48, 0x8b, 0x05, 0x54, 0xe7, 0x30, 0, 0x48, 0x33, 0xc4, 0x48,
    ],
    [
        0x40, 0x53, 0x56, 0x57, 0x41, 0x54, 0x41, 0x55, 0x41, 0x56, 0x41, 0x57, 0x48, 0x81, 0xec,
        0xe0, 0x07, 0, 0, 0x48, 0x8b, 0x05, 0x36, 0x8c, 0x30, 0, 0x48, 0x33, 0xc4, 0x48, 0x89,
        0x84,
    ],
    [
        0x40, 0x55, 0x57, 0x41, 0x56, 0x41, 0x57, 0x48, 0x83, 0xec, 0x68, 0x48, 0x8b, 0x05, 0x9e,
        0x2e, 0x22, 0, 0x48, 0x33, 0xc4, 0x48, 0x89, 0x44, 0x24, 0x40, 0x4d, 0x8b, 0xf9, 0x4d,
        0x8b, 0xf0,
    ],
];
type QueueSet = unsafe extern "system" fn(*mut c_void, u32, *const c_void, u32) -> i32;
type FormatGet = unsafe extern "system" fn(u32, u32, *const c_void, *mut u32, *mut c_void) -> i32;
type CodecGet = unsafe extern "system" fn(*mut c_void, u32, *mut u32, *mut c_void) -> i32;
static ORIGINALS: [AtomicUsize; 3] = [const { AtomicUsize::new(0) }; 3];
static TARGETS: [AtomicUsize; 3] = [const { AtomicUsize::new(0) }; 3];
static ENABLED: [AtomicBool; 3] = [const { AtomicBool::new(false) }; 3];
static ACTIVE: AtomicBool = AtomicBool::new(false);
static PINNED: AtomicBool = AtomicBool::new(false);
static IN_FLIGHT: AtomicU64 = AtomicU64::new(0);
static GENERATION: AtomicU64 = AtomicU64::new(1);
static SEEN: AtomicU64 = AtomicU64::new(0);
static FORWARDED: AtomicU64 = AtomicU64::new(0);
static PANICS: AtomicU64 = AtomicU64::new(0);
static MISSES: AtomicU64 = AtomicU64::new(0);
static OBSERVATIONS: AtomicU64 = AtomicU64::new(0);
static MAX_METADATA_US: AtomicU64 = AtomicU64::new(0);
static REPORT: OnceLock<Mutex<PrecisionReport>> = OnceLock::new();
fn store() -> &'static Mutex<PrecisionReport> {
    REPORT.get_or_init(|| Mutex::new(Default::default()))
}

fn targets() -> Result<[usize; 3], u32> {
    // The containing agent and the loaded CAT image are independently pinned.
    super::library_fetch::pinned_image_base()?;
    let mut module = HMODULE::default();
    // Pin an already loaded module until process exit, matching trampoline
    // lifetime. This does not load or execute another audio module.
    unsafe { GetModuleHandleExW(1, w!("CoreAudioToolbox.dll"), &mut module) }
        .map_err(|_| 281u32)?;
    let mut path = [0u16; 32768];
    let len = unsafe { GetModuleFileNameW(Some(module), &mut path) } as usize;
    if len == 0 || len >= path.len() {
        return Err(281);
    }
    let path = std::path::PathBuf::from(String::from_utf16(&path[..len]).map_err(|_| 281u32)?)
        .canonicalize()
        .map_err(|_| 281u32)?;
    let root = std::path::PathBuf::from(std::env::var_os("ProgramFiles").ok_or(281u32)?)
        .canonicalize()
        .map_err(|_| 281u32)?;
    if path
        .file_name()
        .is_none_or(|name| !name.eq_ignore_ascii_case("CoreAudioToolbox.dll"))
        || path.parent() != Some(root.join("WindowsApps").join(PACKAGE).as_path())
    {
        return Err(281);
    }
    let mut file = OpenOptions::new()
        .read(true)
        .share_mode(1)
        .open(&path)
        .map_err(|_| 282u32)?;
    let before = file.metadata().map_err(|_| 282u32)?;
    if !before.is_file()
        || before.file_attributes() & 0x400 != 0
        || before.len() != IMAGE_BYTES as u64
    {
        return Err(282);
    }
    let mut bytes = Vec::with_capacity(IMAGE_BYTES);
    Read::by_ref(&mut file)
        .take(IMAGE_BYTES as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| 282u32)?;
    let after = file.metadata().map_err(|_| 282u32)?;
    if bytes.len() != IMAGE_BYTES
        || before.len() != after.len()
        || before.modified().map_err(|_| 282u32)? != after.modified().map_err(|_| 282u32)?
        || super::library_fetch::sha256(&bytes)? != DIGEST
    {
        return Err(282);
    }
    let base = module.0 as usize;
    let mut targets = [0; 3];
    for (i, target_out) in targets.iter_mut().enumerate() {
        let target = base.checked_add(RVAS[i]).ok_or(283u32)?;
        if unsafe { std::slice::from_raw_parts(target as *const u8, 32) } != PREFIXES[i] {
            return Err(283);
        }
        *target_out = target;
    }
    Ok(targets)
}

const DEPTH: usize = 8;
#[derive(Clone, Copy, Default)]
struct Cookie {
    pointer: usize,
    size: u32,
}
impl Cookie {
    fn present(self) -> bool {
        self.pointer != 0 && self.size != 0
    }
    fn matches(self, other: Self) -> bool {
        self.present()
            && other.present()
            && self.pointer == other.pointer
            && self.size == other.size
    }
}
#[derive(Clone, Copy, Default, PartialEq)]
enum ScopeKind {
    #[default]
    Queue,
    Format,
}
#[derive(Clone, Copy, Default)]
struct ScopeFrame {
    kind: ScopeKind,
    cookie: Cookie,
    queue_present: bool,
    nested_shape: Option<AsbdShape>,
    nested_conflict: bool,
}
#[derive(Clone, Copy)]
struct Stack {
    generation: u64,
    depth: usize,
    overflow: usize,
    frames: [ScopeFrame; DEPTH],
}
impl Stack {
    const fn empty() -> Self {
        Self {
            generation: 0,
            depth: 0,
            overflow: 0,
            frames: [ScopeFrame {
                kind: ScopeKind::Queue,
                cookie: Cookie {
                    pointer: 0,
                    size: 0,
                },
                queue_present: false,
                nested_shape: None,
                nested_conflict: false,
            }; DEPTH],
        }
    }
    fn context(&self, cookie: Cookie) -> CallMetadata {
        let mut result = CallMetadata {
            cookie_present: cookie.present(),
            tls_overflow: self.overflow != 0,
            ..Default::default()
        };
        if self.overflow != 0 {
            return result;
        }
        let format = self.frames[..self.depth]
            .iter()
            .rposition(|f| f.kind == ScopeKind::Format);
        let queue_end = format.unwrap_or(self.depth);
        let queue = self.frames[..queue_end]
            .iter()
            .rev()
            .find(|f| f.kind == ScopeKind::Queue);
        result.nested_format = format.is_some();
        result.cookie_matches_format =
            format.is_some_and(|i| cookie.matches(self.frames[i].cookie));
        result.nested_queue = queue.is_some_and(|q| q.queue_present);
        result.cookie_matches_queue =
            queue.is_some_and(|q| q.queue_present && cookie.matches(q.cookie));
        result
    }
}
thread_local! {static SCOPES:Cell<Stack>=const{Cell::new(Stack::empty())};}
struct ScopeGuard {
    generation: u64,
    index: Option<usize>,
}
impl ScopeGuard {
    fn enter(generation: u64, frame: ScopeFrame) -> (Self, bool) {
        SCOPES.with(|cell| {
            let mut stack = cell.get();
            if stack.generation != generation {
                stack = Stack::empty();
                stack.generation = generation;
            }
            let index = if stack.depth == DEPTH || stack.overflow != 0 {
                stack.overflow = stack.overflow.saturating_add(1);
                None
            } else {
                let i = stack.depth;
                stack.frames[i] = frame;
                stack.depth += 1;
                Some(i)
            };
            cell.set(stack);
            (Self { generation, index }, index.is_none())
        })
    }
    fn nested_candidate(&self, shape: Option<AsbdShape>) -> bool {
        SCOPES.with(|cell| {
            let stack = cell.get();
            self.index.is_some_and(|i| {
                stack.generation == self.generation
                    && stack.overflow == 0
                    && stack.depth == i + 1
                    && !stack.frames[i].nested_conflict
                    && shape.is_some()
                    && stack.frames[i].nested_shape == shape
            })
        })
    }
}
impl Drop for ScopeGuard {
    fn drop(&mut self) {
        let _ = SCOPES.try_with(|cell| {
            let mut stack = cell.get();
            if stack.generation != self.generation {
                return;
            }
            match self.index {
                None => stack.overflow = stack.overflow.saturating_sub(1),
                Some(i) if stack.depth == i + 1 => {
                    stack.depth = i;
                    stack.frames[i] = ScopeFrame::default();
                }
                Some(_) => stack = Stack::empty(),
            };
            cell.set(stack);
        });
    }
}
fn context(generation: u64, cookie: Cookie) -> CallMetadata {
    SCOPES.with(|cell| {
        let stack = cell.get();
        if stack.generation == generation {
            stack.context(cookie)
        } else {
            CallMetadata {
                cookie_present: cookie.present(),
                ..Default::default()
            }
        }
    })
}
fn format_context(generation: u64, cookie: Cookie) -> CallMetadata {
    SCOPES.with(|cell| {
        let stack = cell.get();
        if stack.generation != generation {
            return CallMetadata {
                cookie_present: cookie.present(),
                ..Default::default()
            };
        }
        let mut result = stack.context(cookie);
        if stack.overflow == 0 {
            // At a new fmti entry the closest queue may itself be nested
            // beneath an outer fmti. Do not skip that newer queue scope.
            let queue = stack.frames[..stack.depth]
                .iter()
                .rev()
                .find(|f| f.kind == ScopeKind::Queue);
            result.nested_queue = queue.is_some_and(|q| q.queue_present);
            result.cookie_matches_queue =
                queue.is_some_and(|q| q.queue_present && cookie.matches(q.cookie));
        }
        result
    })
}
fn note_acfi(generation: u64, cookie: Cookie, shape: AsbdShape) {
    SCOPES.with(|cell| {
        let mut stack = cell.get();
        if stack.generation != generation || stack.overflow != 0 {
            return;
        }
        if let Some(i) = stack.frames[..stack.depth]
            .iter()
            .rposition(|f| f.kind == ScopeKind::Format)
        {
            let relation = stack.context(cookie);
            if relation.cookie_matches_format && relation.cookie_matches_queue {
                let frame = &mut stack.frames[i];
                if frame.nested_shape.is_some_and(|old| old != shape) {
                    frame.nested_conflict = true;
                } else {
                    frame.nested_shape = Some(shape);
                }
                cell.set(stack);
            }
        }
    });
}
#[repr(C)]
#[derive(Clone, Copy)]
struct Asbd {
    hz: f64,
    codec: u32,
    flags: u32,
    bytes_packet: u32,
    frames_packet: u32,
    bytes_frame: u32,
    channels: u32,
    bits: u32,
    reserved: u32,
}
unsafe fn shape(pointer: *const c_void) -> Option<AsbdShape> {
    let asbd = unsafe { pointer.cast::<Asbd>().read_unaligned() };
    AsbdShape::classify(asbd.hz, asbd.codec, asbd.flags, asbd.channels, asbd.bits)
}
unsafe fn qualified_output(
    status: i32,
    io_size: *const u32,
    output: *const c_void,
    expected: u32,
) -> bool {
    status == 0
        && !io_size.is_null()
        && !output.is_null()
        && unsafe { io_size.read_unaligned() } == expected
}
unsafe fn cookie_info(output: *const c_void) -> Cookie {
    if output.is_null() {
        return Cookie::default();
    }
    // Values in the legitimate caller-owned info structure only. The pointed
    // cookie is deliberately not dereferenced, sized, copied or decoded.
    Cookie {
        pointer: unsafe { output.cast::<u8>().add(40).cast::<usize>().read_unaligned() },
        size: unsafe { output.cast::<u8>().add(48).cast::<u32>().read_unaligned() },
    }
}
struct Prepared {
    scope: Option<ScopeGuard>,
    metadata: CallMetadata,
    cookie: Cookie,
}
impl Prepared {
    fn plain() -> Self {
        Self {
            scope: None,
            metadata: Default::default(),
            cookie: Default::default(),
        }
    }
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
fn metadata_call<P>(
    before: impl FnOnce() -> P,
    forward: impl FnOnce() -> i32,
    after: impl FnOnce(&P, i32),
) -> i32 {
    let start = Instant::now();
    let prepared = std::panic::catch_unwind(std::panic::AssertUnwindSafe(before));
    let mut elapsed = start.elapsed();
    let status = forward(); // Native original always runs exactly once, outside metadata catch.
    if let Ok(prepared) = prepared {
        let start = Instant::now();
        if std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| after(&prepared, status)))
            .is_err()
        {
            PANICS.fetch_add(1, Ordering::Relaxed);
        }
        drop(prepared);
        elapsed += start.elapsed();
    } else {
        PANICS.fetch_add(1, Ordering::Relaxed);
    }
    OBSERVATIONS.fetch_add(1, Ordering::Relaxed);
    MAX_METADATA_US.fetch_max(
        u64::try_from(elapsed.as_micros()).unwrap_or(u64::MAX),
        Ordering::Relaxed,
    );
    status
}
fn record(generation: u64, kind: CallKind, event: CallMetadata) {
    if !ACTIVE.load(Ordering::Acquire) || GENERATION.load(Ordering::Acquire) != generation {
        return;
    }
    match store().try_lock() {
        Ok(mut report) => report.record(kind, event),
        Err(_) => {
            MISSES.fetch_add(1, Ordering::Relaxed);
        }
    }
}
unsafe extern "system" fn queue_set(
    queue: *mut c_void,
    property: u32,
    data: *const c_void,
    size: u32,
) -> i32 {
    let original: QueueSet = unsafe { std::mem::transmute(ORIGINALS[0].load(Ordering::Acquire)) };
    let generation = GENERATION.load(Ordering::Acquire);
    let Some(_flight) = admit(generation) else {
        return unsafe { original(queue, property, data, size) };
    };
    SEEN.fetch_add(1, Ordering::Relaxed);
    let status = metadata_call(
        || {
            let mut prepared = Prepared::plain();
            if property == AQMC {
                let cookie = Cookie {
                    pointer: data as usize,
                    size,
                };
                let (scope, overflow) = ScopeGuard::enter(
                    generation,
                    ScopeFrame {
                        kind: ScopeKind::Queue,
                        cookie,
                        queue_present: !queue.is_null(),
                        ..Default::default()
                    },
                );
                prepared.scope = Some(scope);
                prepared.cookie = cookie;
                prepared.metadata = CallMetadata {
                    relevant_property: true,
                    cookie_present: cookie.present(),
                    tls_overflow: overflow,
                    ..Default::default()
                };
            }
            prepared
        },
        || unsafe { original(queue, property, data, size) },
        |prepared, status| {
            let mut event = prepared.metadata;
            event.succeeded = status == 0;
            record(generation, CallKind::Queue, event);
        },
    );
    FORWARDED.fetch_add(1, Ordering::Release);
    status
}
unsafe extern "system" fn format_get(
    property: u32,
    size: u32,
    cookie: *const c_void,
    io_size: *mut u32,
    output: *mut c_void,
) -> i32 {
    let original: FormatGet = unsafe { std::mem::transmute(ORIGINALS[1].load(Ordering::Acquire)) };
    let generation = GENERATION.load(Ordering::Acquire);
    let Some(_flight) = admit(generation) else {
        return unsafe { original(property, size, cookie, io_size, output) };
    };
    SEEN.fetch_add(1, Ordering::Relaxed);
    let status = metadata_call(
        || {
            let mut prepared = Prepared::plain();
            if property == FMTI {
                prepared.cookie = Cookie {
                    pointer: cookie as usize,
                    size,
                };
                prepared.metadata = format_context(generation, prepared.cookie);
                prepared.metadata.relevant_property = true;
                let (scope, overflow) = ScopeGuard::enter(
                    generation,
                    ScopeFrame {
                        kind: ScopeKind::Format,
                        cookie: prepared.cookie,
                        ..Default::default()
                    },
                );
                prepared.metadata.tls_overflow |= overflow;
                prepared.scope = Some(scope);
            }
            prepared
        },
        || unsafe { original(property, size, cookie, io_size, output) },
        |prepared, status| {
            let mut event = prepared.metadata;
            event.succeeded = status == 0;
            if event.relevant_property && unsafe { qualified_output(status, io_size, output, 40) } {
                event.buffer_qualified = true;
                event.shape = unsafe { shape(output) };
                event.nested_chain_candidate = event.cookie_matches_queue
                    && prepared
                        .scope
                        .as_ref()
                        .is_some_and(|s| s.nested_candidate(event.shape));
            }
            record(generation, CallKind::Format, event);
        },
    );
    FORWARDED.fetch_add(1, Ordering::Release);
    status
}
unsafe extern "system" fn codec_get(
    codec: *mut c_void,
    property: u32,
    io_size: *mut u32,
    output: *mut c_void,
) -> i32 {
    let original: CodecGet = unsafe { std::mem::transmute(ORIGINALS[2].load(Ordering::Acquire)) };
    let generation = GENERATION.load(Ordering::Acquire);
    let Some(_flight) = admit(generation) else {
        return unsafe { original(codec, property, io_size, output) };
    };
    SEEN.fetch_add(1, Ordering::Relaxed);
    let status = metadata_call(
        || {
            let mut prepared = Prepared::plain();
            if property == ACFI {
                prepared.metadata.relevant_property = true;
            }
            prepared
        },
        || unsafe { original(codec, property, io_size, output) },
        |prepared, status| {
            let mut event = prepared.metadata;
            event.succeeded = status == 0;
            if event.relevant_property && unsafe { qualified_output(status, io_size, output, 56) } {
                // The original getter's exact success and returned size first
                // establish the caller's live info buffer. Rejected calls may
                // never have validated either pointer, so read nothing before
                // original success. The reviewed handler leaves these final
                // pointer/size fields unchanged; their payload is never read.
                let cookie = unsafe { cookie_info(output) };
                event = context(generation, cookie);
                event.relevant_property = true;
                event.succeeded = true;
                event.buffer_qualified = true;
                event.shape = unsafe { shape(output) };
                if let Some(shape) = event.shape {
                    note_acfi(generation, cookie, shape);
                }
            }
            record(generation, CallKind::Codec, event);
        },
    );
    FORWARDED.fetch_add(1, Ordering::Release);
    status
}

pub(super) fn install_and_enable() -> Result<(), u32> {
    if IN_FLIGHT.load(Ordering::Acquire) != 0 || ENABLED.iter().any(|b| b.load(Ordering::Acquire)) {
        return Err(284);
    }
    GENERATION
        .try_update(Ordering::AcqRel, Ordering::Acquire, |n| n.checked_add(1))
        .map_err(|_| 284u32)?;
    let targets = targets()?;
    let detours = [
        queue_set as *const () as *mut c_void,
        format_get as *const () as *mut c_void,
        codec_get as *const () as *mut c_void,
    ];
    for (i, (&target, &detour)) in targets.iter().zip(detours.iter()).enumerate() {
        if ORIGINALS[i].load(Ordering::Acquire) == 0 {
            let original = unsafe { MinHook::create_hook(target as *mut c_void, detour) }
                .map_err(|_| 285u32)?;
            ORIGINALS[i].store(original as usize, Ordering::Release);
            TARGETS[i].store(target, Ordering::Release);
        } else if TARGETS[i].load(Ordering::Acquire) != target {
            return Err(285);
        }
    }
    *store().lock().unwrap_or_else(|e| e.into_inner()) = PrecisionReport {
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
        counter.store(0, Ordering::Release);
    }
    PINNED.store(true, Ordering::Release);
    ACTIVE.store(true, Ordering::Release);
    for (i, &target) in targets.iter().enumerate() {
        if unsafe { MinHook::enable_hook(target as *mut c_void) }.is_err() {
            let _ = disable();
            return Err(286);
        }
        ENABLED[i].store(true, Ordering::Release);
    }
    Ok(())
}
pub(super) fn disable() -> Result<(), u32> {
    ACTIVE.store(false, Ordering::Release);
    let mut failed = false;
    for (target, enabled) in TARGETS.iter().zip(ENABLED.iter()) {
        let target = target.load(Ordering::Acquire);
        if target == 0 {
            continue;
        }
        match unsafe { MinHook::disable_hook(target as *mut c_void) } {
            Ok(()) | Err(MH_STATUS::MH_ERROR_DISABLED) => enabled.store(false, Ordering::Release),
            _ => failed = true,
        }
    }
    if failed { Err(287) } else { Ok(()) }
}
pub(super) fn shutdown_ready() -> bool {
    IN_FLIGHT.load(Ordering::Acquire) == 0
        && SEEN.load(Ordering::Acquire) == FORWARDED.load(Ordering::Acquire)
}
/// Bounds supplemental interception without retiring the normal observer.
/// A failed disable remains visible through hook_enabled in the retained report;
/// the normal observer's final shutdown will still attempt its owned teardown.
#[derive(Default)]
pub(super) struct SupplementalDeadline {
    stop_attempted: bool,
}
impl SupplementalDeadline {
    fn check_with(
        &mut self,
        elapsed: Duration,
        disable: impl FnOnce() -> Result<(), u32>,
    ) -> Option<Result<(), u32>> {
        if self.stop_attempted || elapsed < Duration::from_secs(120) {
            return None;
        }
        self.stop_attempted = true;
        Some(disable())
    }
    pub(super) fn check(&mut self, elapsed: Duration) -> Option<Result<(), u32>> {
        self.check_with(elapsed, disable)
    }
}
pub(super) fn report() -> Option<PrecisionReport> {
    let mut report = store().lock().unwrap_or_else(|e| e.into_inner()).clone();
    report.active = ACTIVE.load(Ordering::Acquire);
    report.pinned_image_verified = PINNED.load(Ordering::Acquire);
    report.hook_installed = ORIGINALS.iter().all(|o| o.load(Ordering::Acquire) != 0);
    report.hook_enabled = ENABLED.iter().any(|b| b.load(Ordering::Acquire));
    report.calls_seen = SEEN.load(Ordering::Acquire);
    report.calls_forwarded = FORWARDED.load(Ordering::Acquire);
    report.in_flight_calls = IN_FLIGHT.load(Ordering::Acquire);
    report.metadata_panics = PANICS.load(Ordering::Acquire);
    report.lock_misses = MISSES.load(Ordering::Acquire);
    report.metadata_observations = OBSERVATIONS.load(Ordering::Acquire);
    report.metadata_timing_measured = report.metadata_observations != 0;
    report.max_metadata_elapsed_us = MAX_METADATA_US.load(Ordering::Acquire);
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
        library_result: None,
        precision: report(),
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
            &frame(config, creation, "observing_precision_metadata"),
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
    let status = if stopped { "stopped" } else { "stop_failed" };
    if stopped {
        let grace = Instant::now();
        while grace.elapsed() < Duration::from_millis(LEASE_MS) && lease_valid(config, lease) {
            let _ = write_atomic(state, &frame(config, creation, "stopping"));
            thread::sleep(Duration::from_millis(200));
        }
    }
    super::finish_mode(state, &frame(config, creation, status), stopped);
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn supplemental_cap_stops_only_its_supplied_hook_teardown_once_at_120_seconds() {
        let mut deadline = SupplementalDeadline::default();
        let writes = Cell::new(0);
        for elapsed in [Duration::ZERO, Duration::from_millis(119_999)] {
            assert!(
                deadline
                    .check_with(elapsed, || panic!("not capped yet"))
                    .is_none()
            );
        }
        assert_eq!(
            deadline.check_with(Duration::from_secs(120), || {
                writes.set(writes.get() + 1);
                Ok(())
            }),
            Some(Ok(()))
        );
        for elapsed in [Duration::from_secs(120), Duration::from_secs(300)] {
            assert!(
                deadline
                    .check_with(elapsed, || panic!("no repeated hook changes"))
                    .is_none()
            );
        }
        assert_eq!(writes.get(), 1);
        // Even an error is a single explicit attempt; retained hook-enabled
        // metadata remains available rather than silently re-enabling/resetting.
        let mut failed = SupplementalDeadline::default();
        assert_eq!(
            failed.check_with(Duration::from_secs(120), || Err(287)),
            Some(Err(287))
        );
        assert!(
            failed
                .check_with(Duration::from_secs(121), || panic!("no retry"))
                .is_none()
        );
    }
    #[test]
    fn failed_or_inexact_buffers_are_not_read_and_cookie_payload_is_never_followed() {
        let unreadable = std::ptr::dangling::<u32>();
        for status in [1, -1, i32::MIN] {
            assert!(!unsafe { qualified_output(status, unreadable, unreadable.cast(), 56) });
        }
        assert!(!unsafe { qualified_output(0, std::ptr::null(), unreadable.cast(), 56) });
        assert!(!unsafe { qualified_output(0, unreadable, std::ptr::null(), 56) });
        for size in [0, 40, 55, 57] {
            // A live returned-size field is readable, but an unqualified
            // output must remain untouched even when nonnull and dangling.
            assert!(!unsafe { qualified_output(0, &size, unreadable.cast(), 56) });
        }
        let mut info = [0u8; 56];
        info[40..48].copy_from_slice(&usize::MAX.to_le_bytes());
        info[48..52].copy_from_slice(&123u32.to_le_bytes());
        let exact = 56;
        assert!(unsafe { qualified_output(0, &exact, info.as_ptr().cast(), 56) });
        let cookie = unsafe { cookie_info(info.as_ptr().cast()) };
        assert_eq!(cookie.pointer, usize::MAX);
        assert_eq!(cookie.size, 123);
        let short = 40;
        assert!(!unsafe { qualified_output(0, &short, info.as_ptr().cast(), 56) });
        assert!(unsafe { qualified_output(0, &short, info.as_ptr().cast(), 40) });
    }
    #[test]
    fn unwind_after_scope_entry_clears_the_transient_cookie_context() {
        let calls = Cell::new(0);
        assert_eq!(
            metadata_call(
                || {
                    let (_scope, _) = ScopeGuard::enter(
                        101,
                        ScopeFrame {
                            cookie: Cookie {
                                pointer: 7,
                                size: 8,
                            },
                            queue_present: true,
                            ..Default::default()
                        },
                    );
                    panic!("after entering metadata scope");
                },
                || {
                    calls.set(calls.get() + 1);
                    -17
                },
                |_, _| {}
            ),
            -17
        );
        assert_eq!(calls.get(), 1);
        assert!(
            !context(
                101,
                Cookie {
                    pointer: 7,
                    size: 8
                }
            )
            .nested_queue
        );
    }
    #[test]
    fn tls_matches_only_nested_nonempty_same_pointer_size_and_resets_on_drop() {
        let cookie = Cookie {
            pointer: 0x1000,
            size: 24,
        };
        let shape = AsbdShape::classify(96000., u32::from_be_bytes(*b"qlac"), 3, 2, 0).unwrap();
        let (queue, _) = ScopeGuard::enter(
            77,
            ScopeFrame {
                kind: ScopeKind::Queue,
                cookie,
                queue_present: true,
                ..Default::default()
            },
        );
        let (format, _) = ScopeGuard::enter(
            77,
            ScopeFrame {
                kind: ScopeKind::Format,
                cookie,
                ..Default::default()
            },
        );
        let matches = context(77, cookie);
        assert!(matches.cookie_matches_format && matches.cookie_matches_queue);
        for other in [
            Cookie {
                pointer: 0x2000,
                ..cookie
            },
            Cookie { size: 23, ..cookie },
            Cookie::default(),
        ] {
            assert!(!context(77, other).cookie_matches_format);
        }
        note_acfi(
            77,
            Cookie {
                pointer: 0x2000,
                ..cookie
            },
            shape,
        );
        assert!(!format.nested_candidate(Some(shape)));
        note_acfi(77, cookie, shape);
        assert!(format.nested_candidate(Some(shape)));
        drop(format);
        assert!(!context(77, cookie).nested_format);
        drop(queue);
        assert!(!context(77, cookie).nested_queue);
    }
    #[test]
    fn new_format_entry_uses_the_nearest_queue_even_inside_an_outer_format() {
        let a = Cookie {
            pointer: 31,
            size: 24,
        };
        let b = Cookie {
            pointer: 32,
            size: 24,
        };
        let (outer_queue, _) = ScopeGuard::enter(
            103,
            ScopeFrame {
                cookie: a,
                queue_present: true,
                ..Default::default()
            },
        );
        let (outer_format, _) = ScopeGuard::enter(
            103,
            ScopeFrame {
                kind: ScopeKind::Format,
                cookie: a,
                ..Default::default()
            },
        );
        let (inner_queue, _) = ScopeGuard::enter(
            103,
            ScopeFrame {
                cookie: b,
                queue_present: true,
                ..Default::default()
            },
        );
        assert!(!format_context(103, a).cookie_matches_queue);
        assert!(format_context(103, b).cookie_matches_queue);
        let (inner_format, _) = ScopeGuard::enter(
            103,
            ScopeFrame {
                kind: ScopeKind::Format,
                cookie: b,
                ..Default::default()
            },
        );
        assert!(context(103, b).cookie_matches_queue && context(103, b).cookie_matches_format);
        drop(inner_format);
        drop(inner_queue);
        drop(outer_format);
        drop(outer_queue);
    }
    #[test]
    fn overflow_and_generation_change_cannot_inherit_a_candidate() {
        let cookie = Cookie {
            pointer: 1,
            size: 1,
        };
        let mut guards = Vec::new();
        for _ in 0..DEPTH {
            guards.push(
                ScopeGuard::enter(
                    88,
                    ScopeFrame {
                        cookie,
                        queue_present: true,
                        ..Default::default()
                    },
                )
                .0,
            );
        }
        let (overflow, full) = ScopeGuard::enter(88, ScopeFrame::default());
        assert!(full);
        assert!(context(88, cookie).tls_overflow);
        assert!(!context(88, cookie).cookie_matches_queue);
        drop(overflow);
        while let Some(guard) = guards.pop() {
            drop(guard);
        }
        let (old, _) = ScopeGuard::enter(
            88,
            ScopeFrame {
                cookie,
                queue_present: true,
                ..Default::default()
            },
        );
        let (new, _) = ScopeGuard::enter(89, ScopeFrame::default());
        drop(old);
        assert!(!context(89, cookie).cookie_matches_queue);
        drop(new);
    }
    #[test]
    fn metadata_panics_cannot_repeat_or_change_original_call_result() {
        let calls = Cell::new(0);
        for before_panics in [true, false] {
            for code in [0, 1, -1, i32::MIN] {
                let status = metadata_call(
                    || {
                        if before_panics {
                            panic!("before metadata");
                        }
                        17
                    },
                    || {
                        calls.set(calls.get() + 1);
                        code
                    },
                    |_, _| panic!("after metadata"),
                );
                assert_eq!(status, code);
            }
        }
        assert_eq!(calls.get(), 8);
    }
    #[test]
    fn native_asbd_layout_is_exact_and_conflicting_nested_shapes_stay_unknown() {
        assert_eq!(std::mem::size_of::<Asbd>(), 40);
        assert_eq!(std::mem::offset_of!(Asbd, bits), 32);
        let cookie = Cookie {
            pointer: 2,
            size: 3,
        };
        let (queue, _) = ScopeGuard::enter(
            99,
            ScopeFrame {
                cookie,
                queue_present: true,
                ..Default::default()
            },
        );
        let (format, _) = ScopeGuard::enter(
            99,
            ScopeFrame {
                kind: ScopeKind::Format,
                cookie,
                ..Default::default()
            },
        );
        let a = AsbdShape::classify(96000., u32::from_be_bytes(*b"qlac"), 3, 2, 0).unwrap();
        let b = AsbdShape::classify(44100., u32::from_be_bytes(*b"qlac"), 1, 2, 0).unwrap();
        note_acfi(99, cookie, a);
        note_acfi(99, cookie, b);
        assert!(!format.nested_candidate(Some(a)));
        drop(format);
        drop(queue);
    }
}
