//! Pass-through AudioQueue metadata observer. Normal matching reads no sample
//! buffers. The explicitly invoked offline flow probe records signal aggregates.
mod account;
mod boundary;
mod clock;
mod library_fetch;
mod library_result;
mod offline;
mod precision;
mod queue_index;
mod shared;
mod tap;
use apple_wrapper_probe::{
    bridge_protocol::{
        BoundaryLease, BoundaryReport, EncodedQueueFormat, Frame, LEASE_MS, Lease, QueueCreation,
        QueueTiming, StartConfig, VERSION, write_atomic,
    },
    matching::RATES,
};
use minhook::{MH_STATUS, MinHook};
use std::{
    ffi::c_void,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex, OnceLock,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    thread,
    time::{Duration, Instant},
};
use windows::{
    Win32::{
        Foundation::FILETIME,
        System::{
            LibraryLoader::{GetModuleFileNameW, GetModuleHandleW, GetProcAddress},
            SystemInformation::GetTickCount64,
            Threading::{GetCurrentProcess, GetCurrentProcessId, GetProcessTimes},
        },
    },
    core::{PCSTR, w},
};

#[repr(C)]
#[derive(Default)]
struct Asbd {
    rate: f64,
    codec: u32,
    flags: u32,
    bytes_packet: u32,
    frames_packet: u32,
    bytes_frame: u32,
    channels: u32,
    bits: u32,
    reserved: u32,
}
fn encoded_format(asbd: &Asbd, status: i32, size: u32) -> Option<EncodedQueueFormat> {
    let hz = asbd.rate as u32;
    (status == 0
        && size as usize == std::mem::size_of::<Asbd>()
        && asbd.rate.is_finite()
        && asbd.rate == f64::from(hz)
        && RATES.contains(&hz)
        && apple_wrapper_probe::bridge_protocol::encoded_source_codec(asbd.codec)
        && (1..=32).contains(&asbd.channels))
    .then_some(EncodedQueueFormat {
        hz,
        codec: asbd.codec,
        flags: asbd.flags,
        bytes_per_packet: asbd.bytes_packet,
        frames_per_packet: asbd.frames_packet,
        bytes_per_frame: asbd.bytes_frame,
        channels: asbd.channels,
        bits_per_channel: asbd.bits,
    })
}
type GetProperty = unsafe extern "system" fn(*mut c_void, u32, *mut c_void, *mut u32) -> i32;
type NewOutput = unsafe extern "system" fn(
    *const Asbd,
    *mut c_void,
    *mut c_void,
    *mut c_void,
    *mut c_void,
    u32,
    *mut *mut c_void,
) -> i32;
type Enqueue = unsafe extern "system" fn(*mut c_void, *mut c_void, u32, *const c_void) -> i32;
type EnqueueParameters = unsafe extern "system" fn(
    *mut c_void,
    *mut c_void,
    u32,
    *const c_void,
    u32,
    u32,
    u32,
    *const c_void,
    *const c_void,
    *mut c_void,
) -> i32;
type Dispose = unsafe extern "system" fn(*mut c_void, u32) -> i32;
type Start = unsafe extern "system" fn(*mut c_void, *const c_void) -> i32;
static START: AtomicUsize = AtomicUsize::new(0);
static GET: AtomicUsize = AtomicUsize::new(0);
static NEW: AtomicUsize = AtomicUsize::new(0);
static ENQUEUE: AtomicUsize = AtomicUsize::new(0);
static PARAMETERS: AtomicUsize = AtomicUsize::new(0);
static DISPOSE: AtomicUsize = AtomicUsize::new(0);
static ACTIVE: AtomicBool = AtomicBool::new(false);
// Only loader/monitor threads take this lock, never audio callbacks. A start
// following a terminal acknowledgement waits for its publication to finish.
static LIFECYCLE: Mutex<()> = Mutex::new(());
static LIBRARY_MODE: AtomicUsize = AtomicUsize::new(0);
static INSTALLED: OnceLock<()> = OnceLock::new();
struct Queues {
    live: Vec<Queue>,
    retired: std::collections::HashSet<usize>,
    epoch: u64,
    /// Lock-free copy of each live queue's identity for the start hook. Kept
    /// in step by every change to `live`.
    index: &'static queue_index::QueueIndex,
}
static INDEX: queue_index::QueueIndex = queue_index::QueueIndex::new();
/// A start whose timing could not be recorded because the registry was busy
/// when it returned: `(queue, epoch, enter, exit)`. The next publication
/// records it. Only the newest is kept.
static DEFERRED_START: Mutex<Option<(usize, u64, u64, u64)>> = Mutex::new(None);

impl Queues {
    /// Copy the live queues' identities to the lock-free index.
    fn sync_index(&self) {
        let mut live = [(0usize, 0u64, 0u32); queue_index::SLOTS];
        let mut count = 0;
        for (slot, queue) in live.iter_mut().zip(&self.live) {
            *slot = (queue.pointer, queue.epoch, queue.timing.create_input_hz);
            count += 1;
        }
        self.index.sync(&live[..count]);
    }
}
struct Queue {
    pointer: usize,
    epoch: u64,
    timing: QueueTiming,
    tap: Option<tap::Probe>,
    lifetime: Arc<Mutex<()>>,
}
static QUEUES: OnceLock<Mutex<Queues>> = OnceLock::new();

/// Returns false when the registry was busy and nothing was recorded.
fn remember(
    q: *mut c_void,
    new: bool,
    created: Option<(u64, u64, u32, u32, QueueCreation)>,
    started: Option<(u64, u64)>,
    enqueued: Option<u64>,
) -> bool {
    if q.is_null() {
        return true;
    }
    // Hot paths (enqueue/start on Apple's audio thread) never block here; a
    // missed enqueue is retried on the next call, and a missed start is
    // deferred to the next publication. Creation uses `record` under a
    // blocking lock instead, because it is the only call that clears a reused
    // address from `retired`.
    let Some(lock) = QUEUES.get() else {
        return true;
    };
    match lock.try_lock() {
        Ok(mut s) => {
            record(&mut s, q as usize, new, created, started, enqueued);
            true
        }
        Err(_) => false,
    }
}

fn record(
    s: &mut Queues,
    q: usize,
    new: bool,
    created: Option<(u64, u64, u32, u32, QueueCreation)>,
    started: Option<(u64, u64)>,
    enqueued: Option<u64>,
) {
    // Only identity changes (membership, epoch, creation rate) reach the index.
    let mut identity_changed = new || created.is_some();
    if new {
        s.retired.remove(&q);
        s.live.retain(|p| p.pointer != q);
    }
    if !s.retired.contains(&q) && !s.live.iter().any(|p| p.pointer == q) && s.live.len() < 32 {
        identity_changed = true;
        s.epoch = s.epoch.wrapping_add(1);
        let epoch = s.epoch;
        s.live.push(Queue {
            pointer: q,
            epoch,
            timing: QueueTiming::default(),
            tap: None,
            lifetime: Arc::new(Mutex::new(())),
        });
    }
    if let Some(queue) = s.live.iter_mut().find(|p| p.pointer == q) {
        if let Some((enter, exit, hz, codec, creation)) = created {
            queue.timing.create_enter_ms = enter;
            queue.timing.create_exit_ms = exit;
            queue.timing.create_input_hz = hz;
            queue.timing.create_input_codec = codec;
            queue.timing.creation = Some(creation);
        }
        if let Some((enter, exit)) = started {
            queue.timing.start_enter_ms = enter;
            queue.timing.start_exit_ms = exit;
        }
        if let Some(enter) = enqueued
            && queue.timing.first_enqueue_ms == 0
        {
            queue.timing.first_enqueue_ms = enter;
        }
    }
    if identity_changed {
        s.sync_index();
    }
}

/// Keep a start the registry was too busy to record, for the next publication.
/// Returns whether it was kept. A start whose queue epoch is unknown is not
/// kept: its address could belong to a newer queue by the time it is applied.
fn defer_start(q: usize, epoch: u64, enter: u64, exit: u64) -> bool {
    if epoch == 0 {
        return false;
    }
    match DEFERRED_START.try_lock() {
        Ok(mut deferred) => {
            *deferred = Some((q, epoch, enter, exit));
            true
        }
        Err(_) => false,
    }
}

/// Record a deferred start on its queue, if that same queue (pointer and
/// epoch) is still live and has not recorded a later start meanwhile.
fn apply_deferred_start(s: &mut Queues) {
    let Some((q, epoch, enter, exit)) = DEFERRED_START.lock().ok().and_then(|mut d| d.take())
    else {
        return;
    };
    if let Some(queue) = s
        .live
        .iter_mut()
        .find(|p| p.pointer == q && p.epoch == epoch)
        .filter(|p| p.timing.start_enter_ms <= enter)
    {
        queue.timing.start_enter_ms = enter;
        queue.timing.start_exit_ms = exit;
    }
}

unsafe extern "system" fn new_output(
    f: *const Asbd,
    cb: *mut c_void,
    u: *mut c_void,
    l: *mut c_void,
    m: *mut c_void,
    flags: u32,
    out: *mut *mut c_void,
) -> i32 {
    // Original arguments and return value are passed through unchanged.
    let original: NewOutput = unsafe { std::mem::transmute(NEW.load(Ordering::Acquire)) };
    let enter = tick();
    // ASBD is caller-owned control metadata valid for this API call, never
    // audio payload. Compare it with the later property query when researching
    // how early a verified encoded source format becomes available.
    let (input_hz, input_codec) = if !f.is_null() {
        let rate = unsafe { (*f).rate };
        let hz = rate as u32;
        (
            if rate == f64::from(hz) && RATES.contains(&hz) {
                hz
            } else {
                0
            },
            unsafe { (*f).codec },
        )
    } else {
        (0, 0)
    };
    // Copy every input field before forwarding. No caller-owned descriptor is
    // retained or reread after the original call; no sample payload is accessed.
    let input_metadata = if f.is_null() {
        None
    } else {
        Some(unsafe {
            Asbd {
                rate: (*f).rate,
                codec: (*f).codec,
                flags: (*f).flags,
                bytes_packet: (*f).bytes_packet,
                frames_packet: (*f).frames_packet,
                bytes_frame: (*f).bytes_frame,
                channels: (*f).channels,
                bits: (*f).bits,
                reserved: (*f).reserved,
            }
        })
    };
    let result = unsafe { original(f, cb, u, l, m, flags, out) };
    if result == 0 && !out.is_null() {
        let mut creation = QueueCreation {
            callback_supplied: !cb.is_null(),
            callback_user_data_supplied: !u.is_null(),
            explicit_callback_run_loop: !l.is_null(),
            callback_mode_supplied: !m.is_null(),
            queue_flags: flags,
            ..Default::default()
        };
        if let Some(input) = input_metadata {
            creation.input_format_flags = input.flags;
            creation.input_frames_per_packet = input.frames_packet;
            creation.input_bytes_per_packet = input.bytes_packet;
            creation.input_channels = input.channels;
            creation.input_format = encoded_format(&input, 0, std::mem::size_of::<Asbd>() as u32);
        }
        let created_queue = unsafe { *out };
        let exit = tick();
        // Register under the same blocking lock the tap already needed. With
        // a try_lock here, losing the race to publish() (which holds QUEUES
        // every 200 ms) left a reused address in `retired`, and that queue
        // was then ignored by every later enqueue/start for its whole life.
        if !created_queue.is_null()
            && let Some(lock) = QUEUES.get()
            && let Ok(mut s) = lock.lock()
        {
            record(
                &mut s,
                created_queue as usize,
                true,
                Some((enter, exit, input_hz, input_codec, creation)),
                None,
                None,
            );
            if let Some(queue) = s
                .live
                .iter_mut()
                .find(|p| p.pointer == created_queue as usize)
            {
                queue.tap = tap::Probe::create(created_queue);
            }
        }
    }
    result
}
unsafe extern "system" fn enqueue(q: *mut c_void, b: *mut c_void, n: u32, p: *const c_void) -> i32 {
    let original: Enqueue = unsafe { std::mem::transmute(ENQUEUE.load(Ordering::Acquire)) };
    let enter = tick();
    offline::enqueue_enter(q);
    let result = unsafe { original(q, b, n, p) };
    offline::enqueue_exit(q, result);
    if result == 0 {
        remember(q, false, None, None, Some(enter));
    }
    result
}
unsafe extern "system" fn enqueue_parameters(
    q: *mut c_void,
    b: *mut c_void,
    n: u32,
    p: *const c_void,
    start: u32,
    end: u32,
    count: u32,
    values: *const c_void,
    time: *const c_void,
    actual: *mut c_void,
) -> i32 {
    let original: EnqueueParameters =
        unsafe { std::mem::transmute(PARAMETERS.load(Ordering::Acquire)) };
    let enter = tick();
    offline::enqueue_enter(q);
    let result = unsafe { original(q, b, n, p, start, end, count, values, time, actual) };
    offline::enqueue_exit(q, result);
    if result == 0 {
        remember(q, false, None, None, Some(enter));
    }
    result
}
unsafe extern "system" fn dispose(q: *mut c_void, immediate: u32) -> i32 {
    let lifetime = QUEUES
        .get()
        .and_then(|lock| lock.lock().ok())
        .and_then(|s| {
            s.live
                .iter()
                .find(|p| p.pointer == q as usize)
                .map(|q| q.lifetime.clone())
        });
    // Wait only for this queue's explicit probe. Other queues may be created,
    // fed or disposed while the probe owns its target. Never wait for lifetime
    // access while holding the global registry lock.
    let _lifetime = lifetime.as_ref().and_then(|gate| gate.lock().ok());
    // Serialize retirement with property queries. Release the registry before the
    // original dispose can wait for Apple callbacks; never query a freed queue.
    if let Some(lock) = QUEUES.get()
        && let Ok(mut s) = lock.lock()
    {
        if let Some(queue) = s.live.iter_mut().find(|p| p.pointer == q as usize)
            && let Some(probe) = &mut queue.tap
        {
            let _ = probe.dispose();
        }
        s.live.retain(|p| p.pointer != q as usize);
        s.retired.insert(q as usize);
        s.sync_index();
    }
    let original: Dispose = unsafe { std::mem::transmute(DISPOSE.load(Ordering::Acquire)) };
    unsafe { original(q, immediate) }
}

unsafe extern "system" fn start(q: *mut c_void, time: *const c_void) -> i32 {
    let original: Start = unsafe { std::mem::transmute(START.load(Ordering::Acquire)) };
    let enter = tick();
    // At a song boundary, let the controller match the output rate before the
    // song's first sample. Arguments are forwarded unchanged afterwards.
    let looking = Instant::now();
    let lookup = queue_rate(q);
    boundary::note_start(lookup, looking.elapsed(), enter);
    if let boundary::Lookup::Found { epoch, hz } = lookup {
        boundary::hold_start(epoch, hz, || ACTIVE.load(Ordering::Acquire));
    }
    let result = unsafe { original(q, time) };
    if result == 0 {
        let exit = tick();
        // After a hold the publishing thread is woken at once and may be
        // holding the registry while Apple finishes this start. The deferred
        // record is tied to the queue's epoch, read lock-free (also when holds
        // are off), so it can never land on a newer queue at the same address.
        if !remember(q, false, None, Some((enter, exit)), None) {
            let epoch = match lookup {
                boundary::Lookup::Found { epoch, .. } => epoch,
                _ => INDEX.lookup(q as usize).map_or(0, |(epoch, _)| epoch),
            };
            if defer_start(q as usize, epoch, enter, exit) {
                boundary::note_start_deferred();
            }
        }
    }
    result
}

/// The epoch and encoded rate of the starting queue `q`. Apple's thread never
/// waits long here. Queues created while observed are found in the lock-free
/// index; only a queue created before this observer attached needs the
/// registry, and a registry busy for about a millisecond means no hold. Such a
/// queue has no creation record, so its rate is read from the queue itself
/// (control metadata only).
fn queue_rate(q: *mut c_void) -> boundary::Lookup {
    use boundary::Lookup;
    if q.is_null() || !boundary::enabled() {
        return Lookup::Off;
    }
    let found = match INDEX.lookup(q as usize) {
        Some(found) => Some(found),
        None => match register(q) {
            Ok(found) => found,
            Err(()) => return Lookup::Busy,
        },
    };
    let Some((epoch, hz)) = found else {
        return Lookup::Unknown;
    };
    if hz != 0 {
        return Lookup::Found { epoch, hz };
    }
    match encoded_rate(q) {
        Some(hz) => Lookup::Found { epoch, hz },
        None => Lookup::Unknown,
    }
}

/// Register a queue the index does not know, waiting about a millisecond at
/// most for the registry. `Ok(None)` when the registry cannot track it.
fn register(q: *mut c_void) -> Result<Option<(u64, u32)>, ()> {
    let lock = QUEUES.get().ok_or(())?;
    for _ in 0..5 {
        match lock.try_lock() {
            Ok(mut s) => {
                record(&mut s, q as usize, false, None, None, None);
                return Ok(s
                    .live
                    .iter()
                    .find(|p| p.pointer == q as usize)
                    .map(|p| (p.epoch, p.timing.create_input_hz)));
            }
            Err(std::sync::TryLockError::WouldBlock) => {
                thread::sleep(Duration::from_micros(200));
            }
            Err(_) => return Err(()),
        }
    }
    Err(())
}

/// The encoded rate Apple reports for `q`, read outside every registry lock.
/// The caller is inside Apple's own call on `q`, so the queue is alive.
fn encoded_rate(q: *mut c_void) -> Option<u32> {
    let get = GET.load(Ordering::Acquire);
    if get == 0 {
        return None;
    }
    let get: GetProperty = unsafe { std::mem::transmute(get) };
    let mut asbd = Asbd::default();
    let mut size = std::mem::size_of::<Asbd>() as u32;
    let status = unsafe {
        get(
            q,
            u32::from_be_bytes(*b"aqft"),
            (&mut asbd as *mut Asbd).cast(),
            &mut size,
        )
    };
    encoded_format(&asbd, status, size).map(|format| format.hz)
}

fn install() -> Result<(), u32> {
    let agent = std::env::current_exe()
        .map_err(|_| 291u32)?
        .canonicalize()
        .map_err(|_| 291u32)?;
    apple_wrapper_probe::installed_build::verify_files(&agent).map_err(|_| 291u32)?;
    unsafe {
        let module = GetModuleHandleW(w!("CoreAudioToolbox.dll")).map_err(|_| 291u32)?;
        let mut path = [0u16; 32768];
        let len = GetModuleFileNameW(Some(module), &mut path) as usize;
        if len == 0 || len >= path.len() {
            return Err(291);
        }
        let loaded = PathBuf::from(String::from_utf16(&path[..len]).map_err(|_| 291u32)?)
            .canonicalize()
            .map_err(|_| 291u32)?;
        if Some(loaded.as_path())
            != agent
                .parent()
                .map(|p| p.join("CoreAudioToolbox.dll"))
                .as_deref()
        {
            return Err(291);
        }
    }
    unsafe {
        let module = GetModuleHandleW(w!("CoreAudioToolbox.dll")).map_err(|_| 201u32)?;
        let get = GetProcAddress(module, PCSTR(c"AudioQueueGetProperty".as_ptr().cast()))
            .ok_or(202u32)?;
        GET.store(get as *const () as usize, Ordering::Release);
        let hooks = [
            (
                c"AudioQueueStart",
                start as *const () as *mut c_void,
                &START,
            ),
            (
                c"AudioQueueNewOutput",
                new_output as *const () as *mut c_void,
                &NEW,
            ),
            (
                c"AudioQueueEnqueueBuffer",
                enqueue as *const () as *mut c_void,
                &ENQUEUE,
            ),
            (
                c"AudioQueueEnqueueBufferWithParameters",
                enqueue_parameters as *const () as *mut c_void,
                &PARAMETERS,
            ),
            (
                c"AudioQueueDispose",
                dispose as *const () as *mut c_void,
                &DISPOSE,
            ),
        ];
        for (name, detour, slot) in hooks {
            if slot.load(Ordering::Acquire) != 0 {
                continue;
            }
            let target = GetProcAddress(module, PCSTR(name.as_ptr().cast())).ok_or(203u32)?;
            let trampoline = MinHook::create_hook(target as *const () as *mut c_void, detour)
                .map_err(|_| 204u32)?;
            slot.store(trampoline as usize, Ordering::Release);
        }
    }
    Ok(())
}

fn set_audio_hooks(enabled: bool) -> Result<(), u32> {
    let hooks = [
        (c"AudioQueueStart", &START),
        (c"AudioQueueNewOutput", &NEW),
        (c"AudioQueueEnqueueBuffer", &ENQUEUE),
        (c"AudioQueueEnqueueBufferWithParameters", &PARAMETERS),
        (c"AudioQueueDispose", &DISPOSE),
    ];
    if hooks
        .iter()
        .all(|(_, slot)| slot.load(Ordering::Acquire) == 0)
    {
        return Ok(());
    }
    unsafe {
        let module = GetModuleHandleW(w!("CoreAudioToolbox.dll")).map_err(|_| 201u32)?;
        let mut failed = false;
        for (name, slot) in hooks {
            if slot.load(Ordering::Acquire) == 0 {
                continue;
            }
            let Some(target) = GetProcAddress(module, PCSTR(name.as_ptr().cast())) else {
                if enabled {
                    return Err(203);
                }
                failed = true;
                continue;
            };
            let target = target as *const () as *mut c_void;
            let status = if enabled {
                MinHook::enable_hook(target)
            } else {
                MinHook::disable_hook(target)
            };
            match status {
                Ok(()) => {}
                Err(MH_STATUS::MH_ERROR_ENABLED) if enabled => {}
                Err(MH_STATUS::MH_ERROR_DISABLED) if !enabled => {}
                _ => {
                    if enabled {
                        return Err(205);
                    }
                    failed = true;
                }
            }
        }
        if failed {
            return Err(205);
        }
    }
    Ok(())
}
fn disable_mode_hooks(library_mode: usize) -> bool {
    if library_mode == 4 {
        return account::disable().is_ok();
    }
    let requests = library_fetch::disable().is_ok();
    let results = library_result::disable().is_ok();
    let precision = precision::disable().is_ok();
    if library_mode != 0 {
        return requests && results && precision;
    }
    clock::disable();
    tap::disable();
    let audio = set_audio_hooks(false);
    let clock = clock::disable_installed_hook();
    audio.is_ok() && clock.is_ok() && requests && results && precision
}

fn string_path(buffer: &[u16]) -> Result<PathBuf, u32> {
    let end = buffer.iter().position(|c| *c == 0).ok_or(102u32)?;
    let p = PathBuf::from(String::from_utf16(&buffer[..end]).map_err(|_| 102u32)?);
    if !p.is_absolute() {
        return Err(102);
    }
    Ok(p)
}
fn created() -> u64 {
    let mut c = FILETIME::default();
    let mut e = FILETIME::default();
    let mut k = FILETIME::default();
    let mut u = FILETIME::default();
    if unsafe { GetProcessTimes(GetCurrentProcess(), &mut c, &mut e, &mut k, &mut u) }.is_err() {
        return 0;
    }
    (u64::from(c.dwHighDateTime) << 32) | u64::from(c.dwLowDateTime)
}
fn tick() -> u64 {
    unsafe { GetTickCount64() }
}

fn lifecycle_guard(lock: &Mutex<()>) -> std::sync::MutexGuard<'_, ()> {
    lock.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}
fn finish_with(lifecycle: &Mutex<()>, active: &AtomicBool, disabled: bool, publish: impl FnOnce()) {
    let _lifecycle = lifecycle_guard(lifecycle);
    if disabled {
        active.store(false, Ordering::Release);
    }
    publish();
}
// This must be the monitor's last publication and last parent ACTIVE write.
// Keep the lock through the atomic rename: a controller may see that rename
// immediately and initialize the next observer before this thread returns.
pub(super) fn finish_mode(state: &Path, frame: &Frame, disabled: bool) {
    finish_with(&LIFECYCLE, &ACTIVE, disabled, || {
        let _ = write_atomic(state, frame);
    });
}

/// A frame with no queue observed yet.
fn blank_frame(config: StartConfig, creation: u64) -> Frame {
    Frame {
        auxiliary_precision: auxiliary_precision(config),
        ..bare_frame(config, creation)
    }
}

/// `blank_frame` without the supplemental precision report, which takes its
/// own locks.
fn bare_frame(config: StartConfig, creation: u64) -> Frame {
    Frame {
        version: VERSION,
        nonce: config.nonce,
        agent_pid: unsafe { GetCurrentProcessId() },
        agent_created: creation,
        tick_ms: tick(),
        active_queues: 0,
        source_hz: None,
        encoded_format: None,
        codec: 0,
        queue_epoch: 0,
        status: "waiting_for_audio_queue".into(),
        timing: None,
        tap: None,
        library_fetch: None,
        library_result: None,
        precision: None,
        auxiliary_precision: None,
        boundary: None,
    }
}

/// Query every live queue and publish what is playing. Never overwrites the
/// hold thread's frame while a start is held.
fn publish(state: &Path, config: StartConfig, creation: u64) {
    let mut frame = blank_frame(config, creation);
    if let Some(lock) = QUEUES.get()
        && let Ok(mut s) = lock.lock()
    {
        apply_deferred_start(&mut s);
        frame.status = format!("waiting_for_audio_queue:known={}", s.live.len());
        let get: GetProperty = unsafe { std::mem::transmute(GET.load(Ordering::Acquire)) };
        let known = s.live.len();
        for queue in &mut s.live {
            let q = queue.pointer;
            let epoch = queue.epoch;
            if frame.active_queues == 0
                && let Some(probe) = &queue.tap
            {
                frame.tap = Some(probe.report());
                frame.queue_epoch = epoch;
            }
            let mut running = 0u32;
            let mut size = 4u32;
            // Only query control metadata. Buffer pointers are never dereferenced.
            let status = unsafe {
                get(
                    q as *mut c_void,
                    u32::from_be_bytes(*b"aqrn"),
                    (&mut running as *mut u32).cast(),
                    &mut size,
                )
            };
            if status != 0 || size != 4 || running == 0 {
                frame.status = format!(
                    "waiting_for_audio_queue:known={},running_status={status},running={running}",
                    known
                );
                continue;
            }
            frame.active_queues += 1;
            // A later running candidate must not inherit a prior queue's valid
            // format/timing/tap when its own property query fails.
            frame.source_hz = None;
            frame.encoded_format = None;
            frame.codec = 0;
            frame.queue_epoch = 0;
            frame.timing = None;
            frame.tap = None;
            if queue.timing.first_running_observed_ms == 0 {
                queue.timing.first_running_observed_ms = tick();
            }
            let mut asbd = Asbd::default();
            let mut size = std::mem::size_of::<Asbd>() as u32;
            let status = unsafe {
                get(
                    q as *mut c_void,
                    u32::from_be_bytes(*b"aqft"),
                    (&mut asbd as *mut Asbd).cast(),
                    &mut size,
                )
            };
            frame.status = format!(
                "unverified_stream_description:status={status}:rate={}:channels={}",
                asbd.rate, asbd.channels
            );
            // lpcm may already be resampled. Only encoded queue descriptions
            // constitute source evidence; decoded/output formats are rejected.
            if let Some(format) = encoded_format(&asbd, status, size) {
                frame.source_hz = Some(format.hz);
                frame.encoded_format = Some(format);
                frame.codec = format.codec;
                frame.queue_epoch = epoch;
                frame.tap = queue.tap.as_ref().map(tap::Probe::report);
                let mut timing = queue.timing;
                timing.clock = clock::report(timing.clock);
                frame.timing = Some(timing);
            }
        }
    }
    frame.boundary = boundary::report();
    if frame.active_queues == 1 && frame.source_hz.is_some() {
        frame.status = "running".into();
    } else if frame.active_queues > 1 {
        frame.source_hz = None;
        frame.encoded_format = None;
        frame.codec = 0;
        frame.queue_epoch = 0;
        frame.timing = None;
        frame.tap = None;
        frame.status = "ambiguous_audio_queues".into();
    }
    // The queue queries above can take a while at a song boundary. Take the
    // hold report only now, under the write lock, so a hold that began
    // meanwhile is never overwritten by a frame without it.
    let _guard = STATE_WRITE.lock().unwrap_or_else(|p| p.into_inner());
    if boundary::held_epoch() != 0 {
        return;
    }
    frame.boundary = boundary::report();
    let _ = write_atomic(state, &frame);
}

/// Serializes writes of the state file by the publishing and hold threads.
static STATE_WRITE: Mutex<()> = Mutex::new(());

/// Publish the start held as `epoch`, querying nothing. A full publication
/// asks Apple about every live queue under the registry lock, and at a song
/// boundary those calls wait on Apple's own per-queue locks, which delayed
/// holds by tens of milliseconds. The frame carries no queue data, so no
/// reader takes a queue that stopped just before the held start for a
/// playing one. `first_published` is when this hold was first written, kept
/// on rewrites so a late reader's delay is not counted as the observer's.
/// Returns that first-write time if the hold was written in full.
fn publish_hold(
    state: &Path,
    epoch: u64,
    first_published: Option<u64>,
    config: StartConfig,
    creation: u64,
) -> Option<u64> {
    let base = bare_frame(config, creation);
    // Check the hold under the write lock: once it has ended, the publishing
    // thread's next frame must not be overwritten by this one.
    let _guard = STATE_WRITE.lock().unwrap_or_else(|p| p.into_inner());
    let mut report = boundary::report()?;
    // The hook makes a hold visible before it stores its rate: wait for both.
    // Read the epoch again, as `shared::publish_hold` does: if this hold ended
    // and the next began while the report was taken, the report could pair
    // this hold's epoch with the next hold's rate and start time.
    if !report_is_whole(&report, epoch, boundary::held_epoch()) {
        return None;
    }
    report.published_qpc_us =
        first_published.unwrap_or_else(apple_wrapper_probe::bridge_protocol::qpc_us);
    write_atomic(state, &hold_frame(base, tick(), report))
        .ok()
        .map(|()| report.published_qpc_us)
}

/// Whether `report`, taken for the hold `epoch`, describes that hold alone:
/// it names the hold, has its rate, and the hold was still `epoch` when read
/// again afterwards (`held_now`).
fn report_is_whole(report: &BoundaryReport, epoch: u64, held_now: u64) -> bool {
    report.held_epoch == epoch && report.held_hz != 0 && held_now == epoch
}

/// `base` stamped `tick_ms` and carrying only the hold, with no queue data.
fn hold_frame(mut base: Frame, tick_ms: u64, report: BoundaryReport) -> Frame {
    base.tick_ms = tick_ms;
    base.status = "waiting_for_audio_queue:start_held".into();
    base.boundary = Some(report);
    base
}

/// How often the hold thread rewrites a hold while it lasts, so one failed
/// write cannot leave the controller unaware of it.
const HOLD_REPUBLISH: Duration = Duration::from_millis(50);

/// Whether the hold thread should (re)publish the start held as `held`, given
/// the epoch it last published and how long ago.
fn hold_due(held: u64, published: Option<(u64, Duration)>) -> bool {
    held != 0 && published.is_none_or(|(epoch, since)| epoch != held || since >= HOLD_REPUBLISH)
}

/// The hold thread: while a start is held, publish it and reread the lease
/// about every millisecond for its release, so neither waits behind a full
/// publication. Rust's sleep uses a high-resolution timer; a timed wait on an
/// event would round up to the system timer tick (about 15.6 ms).
fn serve_holds(
    config: StartConfig,
    state: &Path,
    lease: &Path,
    creation: u64,
    running: &AtomicBool,
) {
    if shared::mapped() {
        return serve_holds_shared(config, state, creation, running);
    }
    // (epoch, last write, first write's performance-counter time)
    let mut published: Option<(u64, Instant, u64)> = None;
    while running.load(Ordering::Acquire) {
        let held = boundary::held_epoch();
        if held == 0 {
            published = None;
            boundary::wait_for_hold(200);
            continue;
        }
        if hold_due(held, published.map(|(epoch, at, _)| (epoch, at.elapsed()))) {
            let first = published.and_then(|(epoch, _, first)| (epoch == held).then_some(first));
            let first_write = first.is_none();
            if let Some(first) = publish_hold(state, held, first, config, creation) {
                if first_write {
                    boundary::note_hold_written(held);
                }
                published = Some((held, Instant::now(), first));
            }
        }
        match read_lease(lease, config) {
            Some(current) => boundary::update_from_lease(current.boundary),
            // The controller withdrew or let its lease lapse: have the
            // publishing thread notice now and stop, which releases the hold,
            // instead of at its next timed check.
            None => boundary::wake(),
        }
        thread::sleep(Duration::from_millis(1));
    }
}

/// `serve_holds` over the shared-memory channel. A hold goes to shared memory
/// first and wakes the controller; the file hold frame follows once, off the
/// critical path, because the matcher's snapshot workers read only the file.
/// The hook reads its release itself, so this thread never applies a lease.
/// It also notices a crashed controller within about a millisecond during a
/// hold (200 ms otherwise) and stops holding at once. The hook checks for a
/// crash too, because this thread can be inside the file write for tens of
/// milliseconds.
fn serve_holds_shared(config: StartConfig, state: &Path, creation: u64, running: &AtomicBool) {
    // (epoch, first shared publish time) of the hold published last.
    let mut shm: Option<(u64, u64)> = None;
    let mut file_written: Option<u64> = None;
    while running.load(Ordering::Acquire) {
        shared::heartbeat();
        if boundary::enabled() && shared::controller_gone() {
            // Releases a held start through `enabled()`, and wakes the
            // publishing thread so the session ends.
            boundary::disable();
        }
        let held = boundary::held_epoch();
        if held == 0 {
            if shm.take().is_some() {
                // So the controller sees how that hold ended.
                shared::publish_report_now();
            }
            file_written = None;
            boundary::wait_for_hold(200);
            continue;
        }
        if shm.map(|(epoch, _)| epoch) != Some(held)
            && let Some(first) = shared::publish_hold(held)
        {
            boundary::note_hold_written(held);
            shm = Some((held, first));
        }
        if matches!(
            shared::read_lease(),
            shared::LeaseRead::Withdrawn | shared::LeaseRead::Stale
        ) {
            boundary::wake();
        }
        // Written once per hold, retried only after a failed write.
        if let Some((epoch, first)) = shm
            && epoch == held
            && file_written != Some(held)
            && publish_hold(state, held, Some(first), config, creation).is_some()
        {
            file_written = Some(held);
        }
        thread::sleep(Duration::from_millis(1));
    }
}

/// Apply the controller's lease while no start is held (the hold thread or,
/// with the shared channel, the hook applies it during a hold). With the
/// channel in use the file's boundary state is never applied, so an older file
/// can never take back a newer shared release.
fn apply_lease(file: Option<BoundaryLease>) {
    if boundary::held_epoch() != 0 {
        return;
    }
    if !shared::mapped() {
        boundary::update_from_lease(file);
    } else if let shared::LeaseRead::Current(lease) = shared::read_lease() {
        boundary::update_from_lease(Some(lease));
    }
}

/// How long the controller gets to refresh a lease that failed its check
/// before the session ends.
const LEASE_GRACE: Duration = Duration::from_secs(10);

/// Whether the session should wait for a fresh lease instead of ending.
///
/// The tick count keeps running while the PC sleeps, so on wake the lease
/// looks as old as the sleep, and this loop may run before the controller has
/// written a new one (seen live: a 75-minute sleep ended the session on wake).
/// One read of a lease file being replaced can also fail. Only a lease that is
/// this controller's and merely stale or unreadable gets that time, only for
/// `LEASE_GRACE` from the first failure, and never once the controller withdrew
/// or (with the shared channel, which can see it) exited. A controller that
/// hung, or crashed in file-only mode, ends the session `LEASE_GRACE` later;
/// no new start is held meanwhile.
fn keep_waiting(ended: bool, only_stale: bool, since: Option<Instant>, now: Instant) -> bool {
    !ended && only_stale && since.is_some_and(|at| now.saturating_duration_since(at) < LEASE_GRACE)
}

/// The lease file is this controller's and current except for its age.
fn lease_only_stale(lease: &Path, config: StartConfig) -> bool {
    std::fs::read(lease)
        .ok()
        .and_then(|b| serde_json::from_slice::<Lease>(&b).ok())
        .is_some_and(|l| l.version == VERSION && l.nonce == config.nonce)
}

/// Why the session loop stopped, checked again right after it did (each check
/// of the loop's condition, in order). Diagnostics only.
fn exit_reason(lease: &Path, config: StartConfig, admitted: bool) -> String {
    if !admitted {
        return "not_admitted".into();
    }
    if shared::withdrawn() {
        return "shared_lease_withdrawn".into();
    }
    if shared::controller_gone() {
        return "controller_gone".into();
    }
    if matches!(shared::read_lease(), shared::LeaseRead::Stale) {
        return "shared_lease_stale".into();
    }
    let bytes = match std::fs::read(lease) {
        Ok(bytes) => bytes,
        Err(error) => return format!("lease_read:{:?}", error.kind()),
    };
    let Ok(l) = serde_json::from_slice::<Lease>(&bytes) else {
        return format!("lease_parse:{}_bytes", bytes.len());
    };
    let now = tick();
    if l.version != VERSION || l.nonce != config.nonce {
        "lease_other_controller".into()
    } else if l.tick_ms > now || now - l.tick_ms > LEASE_MS {
        format!("lease_stale:{}ms", now as i64 - l.tick_ms as i64)
    } else {
        // The condition that stopped the loop has since cleared (for example
        // one failed read of a lease being replaced).
        "cleared_since".into()
    }
}

/// Leave a small note beside the state file saying why the session ended,
/// with the slowest loop pass and the hold counters. Diagnostics only: a
/// failed write changes nothing.
fn write_exit_note(state: &Path, reason: &str, slowest_pass: Duration, last_pass: Duration) {
    let report = boundary::report().unwrap_or_default();
    let note = serde_json::json!({
        "reason": reason,
        "tick_ms": tick(),
        "slowest_pass_ms": slowest_pass.as_millis(),
        "last_pass_ms": last_pass.as_millis(),
        "held_epoch": report.held_epoch,
        "holds": report.holds,
        "released": report.released,
        "timed_out": report.timed_out,
        "shared_channel": shared::mapped(),
    });
    let _ = std::fs::write(state.with_extension("exit.json"), note.to_string());
}

/// The controller's lease, if it is current.
fn read_lease(lease: &Path, config: StartConfig) -> Option<Lease> {
    std::fs::read(lease)
        .ok()
        .and_then(|b| serde_json::from_slice::<Lease>(&b).ok())
        .filter(|l| {
            l.version == VERSION
                && l.nonce == config.nonce
                && l.tick_ms <= tick()
                && tick() - l.tick_ms <= LEASE_MS
        })
}

/// Whether the publishing thread publishes everything now: every 200 ms, and
/// at once after a hold it has not published past (`holds` counts holds begun,
/// `published_holds` how many had begun before its last full publication), but
/// never while a start is held: the hold thread owns the state file then, and
/// nothing may wait on Apple.
fn full_publication_due(
    held: u64,
    holds: u64,
    published_holds: u64,
    since_full: Option<Duration>,
) -> bool {
    held == 0
        && (holds != published_holds || since_full.is_none_or(|d| d >= Duration::from_millis(200)))
}

fn auxiliary_precision(
    config: StartConfig,
) -> Option<apple_wrapper_probe::precision_observation::PrecisionReport> {
    (config.observe_precision == 1)
        .then(precision::report)
        .flatten()
}

fn monitor(config: StartConfig, state: PathBuf, lease: PathBuf, creation: u64) {
    if config.probe_precision == 1 {
        precision::monitor(config, &state, &lease, creation);
        return;
    }
    if config.probe_library_result == 1 {
        library_result::monitor(config, &state, &lease, creation);
        return;
    }
    if config.probe_library_fetch == 1 {
        library_fetch::monitor(config, &state, &lease, creation);
        return;
    }
    let admitted = offline::enable();
    let supplemental_started = std::time::Instant::now();
    let mut supplemental_deadline = precision::SupplementalDeadline::default();
    let mut last_publish: Option<std::time::Instant> = None;
    let mut published_holds = 0u64;
    // For the exit note: the slowest pass of the loop below, and when the
    // current pass began.
    let mut slowest_pass = Duration::ZERO;
    let mut pass_began = Instant::now();
    let running = AtomicBool::new(true);
    // Before the hold thread exists, so it sees which channel is in use.
    shared::begin(config, creation);
    thread::scope(|scope| {
        // Only a session that holds starts needs the hold thread (holds stay
        // off for the whole session otherwise, and its wake event may not exist).
        if boundary::enabled() {
            let holds = thread::Builder::new()
                .name("apple-source-holds".into())
                .spawn_scoped(scope, || {
                    serve_holds(config, &state, &lease, creation, &running)
                });
            if holds.is_err() {
                // Without the hold thread nobody would publish a hold in time.
                boundary::disable();
            }
        }
        // When the lease first failed its check (see `keep_waiting`).
        let mut stale_since: Option<Instant> = None;
        loop {
            // The shared-memory checks are all false while the channel is unused.
            let ended = !admitted || shared::withdrawn() || shared::controller_gone();
            let shared_stale = matches!(shared::read_lease(), shared::LeaseRead::Stale);
            let file = read_lease(&lease, config);
            let current = match file {
                Some(current) if !ended && !shared_stale => current,
                _ => {
                    // The grace runs from the first failed check; see
                    // `keep_waiting`.
                    stale_since.get_or_insert_with(Instant::now);
                    let only_stale = (file.is_some() || lease_only_stale(&lease, config))
                        && (file.is_none() || shared_stale);
                    if keep_waiting(ended, only_stale, stale_since, Instant::now()) {
                        // Hold nothing new until the lease is fresh again: a
                        // start held now would have no controller to release
                        // it. (A start already held keeps its own 500 ms cap,
                        // and its release state is left to the hook.)
                        if boundary::held_epoch() == 0 {
                            boundary::update_from_lease(None);
                        }
                        boundary::wait(100);
                        continue;
                    }
                    break;
                }
            };
            stale_since = None;
            // While a start is held the hold thread (or, with the shared
            // channel, the hook) rereads the lease every millisecond; a slower
            // read here must not take back its release. (If one slipped
            // through, the next read during the hold restores it.)
            apply_lease(current.boundary);
            shared::heartbeat();
            if config.observe_precision == 1 {
                // This cap retires only supplemental metadata interception. It
                // never stops normal queue observation, output matching or playback.
                let _ = supplemental_deadline.check(supplemental_started.elapsed());
            }
            // Publish every 200 ms, and at once when a start hold ends (the
            // hook wakes this thread then). While a start is held the hold
            // thread publishes it. Count holds first: one that begins after
            // `held` is read is published past on the next pass.
            let holds = boundary::holds();
            let held = boundary::held_epoch();
            if full_publication_due(
                held,
                holds,
                published_holds,
                last_publish.map(|at| at.elapsed()),
            ) {
                publish(&state, config, creation);
                last_publish = Some(std::time::Instant::now());
                published_holds = holds;
            }
            boundary::wait(200);
            slowest_pass = slowest_pass.max(pass_began.elapsed());
            pass_began = Instant::now();
        }
        // Release any start still held, and stop the hold thread, before the
        // hooks are taken down.
        running.store(false, Ordering::Release);
        boundary::disable();
    });
    write_exit_note(
        &state,
        &exit_reason(&lease, config, admitted),
        slowest_pass,
        pass_began.elapsed(),
    );
    // Before any stop frame and before `finish_mode` frees `ACTIVE` for the
    // next session.
    shared::finish();
    // Keep module/trampolines loaded until agent exit: an in-flight pass-through
    // call must remain valid. Only our own hook library's hooks are disabled.
    if !offline::shutdown_ready() {
        // Report failure promptly, but retain disposal interception while a
        // native probe owns a raw pointer. Never hold QUEUES while waiting.
        // A hung native call cannot be safely cancelled by Rust Drop; the
        // controller must not mistake this state for confirmed shutdown.
        let frame = Frame {
            version: VERSION,
            nonce: config.nonce,
            agent_pid: unsafe { GetCurrentProcessId() },
            agent_created: creation,
            tick_ms: tick(),
            active_queues: 0,
            source_hz: None,
            encoded_format: None,
            codec: 0,
            queue_epoch: 0,
            status: "stop_failed".into(),
            timing: None,
            tap: None,
            library_fetch: None,
            library_result: None,
            precision: None,
            auxiliary_precision: auxiliary_precision(config),
            boundary: None,
        };
        let _ = write_atomic(&state, &frame);
        while !offline::shutdown_ready() {
            thread::sleep(Duration::from_millis(25));
        }
    }
    clock::disable();
    tap::disable();
    let taps_stopped = QUEUES.get().is_none_or(|lock| {
        lock.lock().is_ok_and(|mut s| {
            let mut success = true;
            for queue in &mut s.live {
                if let Some(probe) = &mut queue.tap {
                    success &= probe.dispose();
                }
            }
            success
        })
    });
    let disabled = disable_mode_hooks(0) && taps_stopped;
    while config.observe_precision == 1 && !precision::shutdown_ready() {
        let frame = Frame {
            version: VERSION,
            nonce: config.nonce,
            agent_pid: unsafe { GetCurrentProcessId() },
            agent_created: creation,
            tick_ms: tick(),
            active_queues: 0,
            source_hz: None,
            encoded_format: None,
            codec: 0,
            queue_epoch: 0,
            status: "stop_failed".into(),
            timing: None,
            tap: None,
            library_fetch: None,
            library_result: None,
            precision: None,
            auxiliary_precision: auxiliary_precision(config),
            boundary: None,
        };
        let _ = write_atomic(&state, &frame);
        thread::sleep(Duration::from_millis(25));
    }
    let final_tap = QUEUES
        .get()
        .and_then(|lock| lock.lock().ok())
        .and_then(|s| {
            s.live
                .iter()
                .rev()
                .find_map(|q| q.tap.as_ref().map(tap::Probe::report))
        });
    let frame = Frame {
        version: VERSION,
        nonce: config.nonce,
        agent_pid: unsafe { GetCurrentProcessId() },
        agent_created: creation,
        tick_ms: tick(),
        active_queues: 0,
        source_hz: None,
        encoded_format: None,
        codec: 0,
        queue_epoch: 0,
        status: if disabled { "stopped" } else { "stop_failed" }.into(),
        timing: None,
        tap: final_tap,
        library_fetch: None,
        library_result: None,
        precision: None,
        auxiliary_precision: auxiliary_precision(config),
        boundary: None,
    };
    finish_mode(&state, &frame, disabled);
}

/// Called only by the restricted loader for this user's verified x64 Apple agent.
#[unsafe(no_mangle)]
pub unsafe extern "system" fn apple_source_start(argument: *mut c_void) -> u32 {
    // Whether this call took `ACTIVE`. Before that, another session may be
    // serving through the shared channel, and its state must stay untouched.
    let admitted = AtomicBool::new(false);
    std::panic::catch_unwind(|| {
        if argument.is_null() {
            return 101;
        }
        // An older controller supplied a smaller startup allocation. Inspect
        // only the leading version before reading the current complete ABI.
        if unsafe { std::ptr::read_unaligned(argument.cast::<u32>()) } != VERSION {
            return 101;
        }
        let config = unsafe { std::ptr::read_unaligned(argument.cast::<StartConfig>()) };
        if config.probe_tap != 0
            || config.probe_clock != 0
            || config.probe_library_fetch != 0
            || config.probe_library_result != 0
            || config.probe_precision != 0
            || config.observe_precision != 0
        {
            return 103;
        }
        if !apple_wrapper_probe::bridge_protocol::valid_start_config(&config) {
            return 101;
        }
        let mut image = [0u16; 32768];
        let len = unsafe { GetModuleFileNameW(None, &mut image) } as usize;
        if !String::from_utf16_lossy(&image[..len])
            .to_lowercase()
            .ends_with("\\amplibraryagent.exe")
        {
            return 103;
        }
        let _lifecycle = lifecycle_guard(&LIFECYCLE);
        if ACTIVE
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return 104;
        }
        admitted.store(true, Ordering::Release);
        let library_mode = if config.probe_precision == 1 {
            3
        } else if config.probe_library_result == 1 {
            2
        } else {
            config.probe_library_fetch as usize
        };
        LIBRARY_MODE.store(library_mode, Ordering::Release);
        // Holds are only for the normal audio observer, configured below.
        boundary::configure(false);
        // The previous session finished; its handles are closed already.
        shared::reset();
        let result = (|| -> Result<(), u32> {
            let state = string_path(&config.state_path)?;
            let lease = string_path(&config.lease_path)?;
            let creation = created();
            if creation == 0 {
                return Err(105);
            }
            // This independent diagnostic must not install/query AudioQueue
            // hooks, configure offline mode, or acquire the queue mutex.
            if config.probe_library_fetch == 1 {
                precision::disable()?;
                library_result::disable()?;
                library_fetch::install_and_enable()?;
                thread::Builder::new()
                    .name("apple-library-request-metadata".into())
                    .spawn(move || monitor(config, state, lease, creation))
                    .map_err(|_| 206u32)?;
                return Ok(());
            }
            if config.probe_library_result == 1 {
                precision::disable()?;
                library_fetch::disable()?;
                library_result::install_and_enable()?;
                thread::Builder::new()
                    .name("apple-library-result-shape".into())
                    .spawn(move || monitor(config, state, lease, creation))
                    .map_err(|_| 206u32)?;
                return Ok(());
            }
            if config.probe_precision == 1 {
                library_fetch::disable()?;
                library_result::disable()?;
                precision::install_and_enable()?;
                thread::Builder::new()
                    .name("apple-precision-call-metadata".into())
                    .spawn(move || monitor(config, state, lease, creation))
                    .map_err(|_| 206u32)?;
                return Ok(());
            }
            precision::disable()?;
            library_fetch::disable()?;
            library_result::disable()?;
            offline::configure(config.nonce, &state)?;
            boundary::configure(config.boundary_hold == 1);
            let lock = QUEUES.get_or_init(|| {
                Mutex::new(Queues {
                    live: Vec::with_capacity(32),
                    retired: std::collections::HashSet::with_capacity(64),
                    epoch: 0,
                    index: &INDEX,
                })
            });
            if let Ok(mut q) = lock.lock() {
                q.live.clear();
                q.retired.clear();
                q.sync_index();
            }
            if let Ok(mut deferred) = DEFERRED_START.lock() {
                *deferred = None;
            }
            if INSTALLED.get().is_none() {
                install()?;
                let _ = INSTALLED.set(());
            }
            clock::configure(config.probe_clock == 1, config.nonce);
            if config.probe_clock == 1 {
                clock::install_clock()?;
            }
            if config.probe_tap == 1 {
                tap::enable()?;
            } else {
                tap::disable();
            }
            set_audio_hooks(true)?;
            if config.observe_precision == 1 {
                precision::install_and_enable()?;
            }
            if config.probe_clock == 0 {
                clock::disable_installed_hook()?;
            } else {
                clock::enable_installed_hook()?;
            }
            // Handle ownership: the controller closes the channel handles
            // unless this function returns 0. Parking does no fallible work,
            // and only the `Ok` arm below commits them to the monitor thread,
            // which then keeps or closes them in `shared::begin`.
            if config.shared_section != 0 {
                shared::park(&config);
            }
            if thread::Builder::new()
                .name("apple-source-metadata".into())
                .spawn(move || monitor(config, state, lease, creation))
                .is_err()
            {
                let _ = disable_mode_hooks(0);
                return Err(206);
            }
            Ok(())
        })();
        match result {
            Ok(()) => {
                // Still under `_lifecycle`, so `shared::begin` sees this.
                shared::commit();
                0
            }
            Err(code) => {
                // The controller closes the parked handles.
                shared::reset();
                boundary::disable();
                if disable_mode_hooks(library_mode) {
                    ACTIVE.store(false, Ordering::Release);
                }
                code
            }
        }
    })
    .unwrap_or_else(|_| {
        if admitted.load(Ordering::Acquire) {
            // The controller closes the parked handles.
            shared::reset();
        }
        boundary::disable();
        if disable_mode_hooks(LIBRARY_MODE.load(Ordering::Acquire)) {
            ACTIVE.store(false, Ordering::Release);
        }
        199
    })
}

#[unsafe(no_mangle)]
pub extern "system" fn apple_source_active(_: *mut c_void) -> u32 {
    u32::from(ACTIVE.load(Ordering::Acquire))
}

/// Separate account-only ABI. The normal agent entry point remains unchanged.
/// The controller transfers the privacy key in remote memory, never JSON.
#[cfg(test)]
pub unsafe extern "system" fn apple_account_start(argument: *mut c_void) -> u32 {
    std::panic::catch_unwind(|| {
        use apple_wrapper_probe::account_observation::{self, AccountStartConfig};
        if argument.is_null()
            || unsafe { std::ptr::read_unaligned(argument.cast::<u32>()) }
                != account_observation::VERSION
        {
            return 301;
        }
        let config = unsafe { std::ptr::read_unaligned(argument.cast::<AccountStartConfig>()) };
        // The controller owns this startup allocation; after this copy no
        // target code needs its key bytes. Wipe before any fallible startup.
        for offset in 0..32 {
            unsafe {
                std::ptr::write_volatile(
                    argument
                        .cast::<u8>()
                        .add(std::mem::offset_of!(AccountStartConfig, privacy_key) + offset),
                    0,
                );
            }
        }
        if !account_observation::valid_config(&config) {
            return 301;
        }
        let _lifecycle = lifecycle_guard(&LIFECYCLE);
        if ACTIVE
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return 104;
        }
        LIBRARY_MODE.store(4, Ordering::Release);
        match account::start(&config) {
            Ok(()) => 0,
            Err(code) => {
                if account::cleanup_failed_start() {
                    ACTIVE.store(false, Ordering::Release);
                }
                code
            }
        }
    })
    .unwrap_or_else(|_| {
        if account::cleanup_failed_start() {
            ACTIVE.store(false, Ordering::Release);
        }
        399
    })
}

/// Stop only this observer's explicitly requested taps; retain metadata hooks
/// so output recovery can still be observed. No queue/audio data is changed.
#[cfg(test)]
pub extern "system" fn apple_source_stop_probe(_: *mut c_void) -> u32 {
    tap::disable();
    let success = QUEUES.get().is_none_or(|lock| {
        lock.lock().is_ok_and(|mut s| {
            let mut success = true;
            for queue in &mut s.live {
                if let Some(probe) = &mut queue.tap {
                    success &= probe.dispose();
                }
            }
            success
        })
    });
    if success { 0 } else { 1 }
}

#[cfg(test)]
mod queue_registry_tests {
    use super::*;
    fn registry() -> Queues {
        Queues {
            live: Vec::new(),
            retired: Default::default(),
            epoch: 0,
            index: Box::leak(Box::new(queue_index::QueueIndex::new())),
        }
    }
    #[test]
    fn new_queue_at_a_retired_address_is_tracked_again() {
        let mut s = registry();
        s.retired.insert(0x1000);
        // A hot-path update for a retired address must not resurrect it.
        record(&mut s, 0x1000, false, None, None, Some(5));
        assert!(s.live.is_empty());
        // Creation at the reused address must register it with its metadata.
        record(
            &mut s,
            0x1000,
            true,
            Some((10, 11, 96000, 0, QueueCreation::default())),
            None,
            None,
        );
        assert!(!s.retired.contains(&0x1000));
        assert_eq!(s.live.len(), 1);
        assert_eq!(s.live[0].timing.create_input_hz, 96000);
        record(&mut s, 0x1000, false, None, Some((20, 21)), Some(22));
        assert_eq!(s.live.len(), 1);
        assert_eq!(s.live[0].timing.start_enter_ms, 20);
        assert_eq!(s.live[0].timing.first_enqueue_ms, 22);
    }
    #[test]
    fn holds_are_published_at_once_and_again_while_they_last() {
        let ms = Duration::from_millis;
        assert!(hold_due(7, None));
        // A different start held straight after the last one.
        assert!(hold_due(8, Some((7, ms(1)))));
        // Rewritten while it lasts, in case a write failed.
        assert!(!hold_due(7, Some((7, ms(49)))));
        assert!(hold_due(7, Some((7, ms(50)))));
        assert!(!hold_due(0, None));
        // The publishing thread never publishes during a hold, and publishes
        // at once when it ends.
        assert!(!full_publication_due(7, 1, 0, None));
        assert!(!full_publication_due(7, 1, 0, Some(ms(450))));
        // Ended, including a hold that began and ended during a publication.
        assert!(full_publication_due(0, 1, 0, Some(ms(1))));
        assert!(full_publication_due(0, 0, 0, None));
        assert!(full_publication_due(0, 1, 1, Some(ms(200))));
        assert!(!full_publication_due(0, 1, 1, Some(ms(199))));
    }

    #[test]
    fn a_stale_lease_gets_a_grace_but_a_withdrawn_one_does_not() {
        let now = Instant::now();
        let since = Some(now);
        // Stale on wake from sleep: wait for the controller to refresh it.
        assert!(keep_waiting(
            false,
            true,
            since,
            now + Duration::from_secs(1)
        ));
        // But only for the grace.
        assert!(!keep_waiting(false, true, since, now + LEASE_GRACE));
        // A withdrawn, removed or foreign lease, or a gone controller: end now.
        assert!(!keep_waiting(true, true, since, now));
        assert!(!keep_waiting(false, false, since, now));
        assert!(!keep_waiting(false, true, None, now));

        let config = StartConfig {
            version: VERSION,
            controller_pid: 1,
            nonce: 5,
            state_path: [0; 512],
            lease_path: [0; 512],
            probe_tap: 0,
            probe_clock: 0,
            probe_library_result: 0,
            probe_library_fetch: 0,
            probe_precision: 0,
            observe_precision: 1,
            boundary_hold: 1,
            shared_reserved: 0,
            shared_section: 0,
            hold_event: 0,
            controller_process: 0,
        };
        let folder = std::env::temp_dir().join(format!("aw-lease-grace-{}", std::process::id()));
        std::fs::create_dir_all(&folder).unwrap();
        let lease = folder.join("lease.json");
        assert!(
            !lease_only_stale(&lease, config),
            "a removed lease is withdrawn"
        );
        let write = |nonce: u64| {
            let l = Lease {
                version: VERSION,
                nonce,
                tick_ms: 1,
                boundary: None,
            };
            std::fs::write(&lease, serde_json::to_vec(&l).unwrap()).unwrap();
        };
        write(5);
        assert!(lease_only_stale(&lease, config), "ours, only old");
        write(6);
        assert!(!lease_only_stale(&lease, config), "another controller's");
        let _ = std::fs::remove_dir_all(&folder);
    }

    #[test]
    fn the_exit_note_names_the_condition_that_ended_the_session() {
        let _lock = shared::test_lock();
        shared::reset();
        let config = StartConfig {
            version: VERSION,
            controller_pid: 1,
            nonce: 5,
            state_path: [0; 512],
            lease_path: [0; 512],
            probe_tap: 0,
            probe_clock: 0,
            probe_library_result: 0,
            probe_library_fetch: 0,
            probe_precision: 0,
            observe_precision: 1,
            boundary_hold: 1,
            shared_reserved: 0,
            shared_section: 0,
            hold_event: 0,
            controller_process: 0,
        };
        let folder = std::env::temp_dir().join(format!("aw-exit-note-{}", std::process::id()));
        std::fs::create_dir_all(&folder).unwrap();
        let lease = folder.join("lease.json");
        assert_eq!(exit_reason(&lease, config, false), "not_admitted");
        assert_eq!(exit_reason(&lease, config, true), "lease_read:NotFound");
        std::fs::write(&lease, b"{").unwrap();
        assert_eq!(exit_reason(&lease, config, true), "lease_parse:1_bytes");
        let write = |nonce: u64, tick_ms: u64| {
            let l = Lease {
                version: VERSION,
                nonce,
                tick_ms,
                boundary: None,
            };
            std::fs::write(&lease, serde_json::to_vec(&l).unwrap()).unwrap();
        };
        write(6, tick());
        assert_eq!(exit_reason(&lease, config, true), "lease_other_controller");
        write(5, tick().saturating_sub(LEASE_MS + 5_000));
        assert!(exit_reason(&lease, config, true).starts_with("lease_stale:"));
        write(5, tick());
        assert_eq!(exit_reason(&lease, config, true), "cleared_since");
        let state = folder.join("state.json");
        write_exit_note(
            &state,
            "cleared_since",
            Duration::from_millis(9),
            Duration::ZERO,
        );
        let note: serde_json::Value =
            serde_json::from_slice(&std::fs::read(folder.join("state.exit.json")).unwrap())
                .unwrap();
        assert_eq!(note["reason"], "cleared_since");
        assert_eq!(note["slowest_pass_ms"], 9);
        let _ = std::fs::remove_dir_all(&folder);
    }

    #[test]
    fn a_hold_frame_carries_the_hold_and_no_queue() {
        let config = StartConfig {
            version: VERSION,
            controller_pid: 1,
            nonce: 5,
            state_path: [0; 512],
            lease_path: [0; 512],
            probe_tap: 0,
            probe_clock: 0,
            probe_library_result: 0,
            probe_library_fetch: 0,
            probe_precision: 0,
            observe_precision: 1,
            boundary_hold: 1,
            shared_reserved: 0,
            shared_section: 0,
            hold_event: 0,
            controller_process: 0,
        };
        // What publish_hold builds on: no queue data and no precision report.
        let base = bare_frame(config, 4000);
        let report = BoundaryReport {
            held_epoch: 4,
            held_hz: 96000,
            ..Default::default()
        };
        let frame = hold_frame(base, 160, report);
        assert_eq!(frame.tick_ms, 160);
        assert_eq!(frame.boundary, Some(report));
        assert_eq!((frame.nonce, frame.agent_created), (5, 4000));
        assert!(frame.auxiliary_precision.is_none());
        assert_eq!((frame.queue_epoch, frame.codec), (0, 0));
        assert!(frame.timing.is_none() && frame.tap.is_none());
        // Never mistaken for a playing queue.
        assert_ne!(frame.status, "running");
        assert_eq!(frame.active_queues, 0);
        assert_eq!(frame.source_hz, None);
        // The controller reads it like any frame.
        let parsed: Frame = serde_json::from_value(serde_json::to_value(&frame).unwrap()).unwrap();
        assert_eq!(parsed.boundary.map(|b| b.held_epoch), Some(4));
    }

    #[test]
    fn a_report_torn_across_two_holds_is_not_published() {
        let report = BoundaryReport {
            held_epoch: 2,
            held_hz: 48000,
            held_since_qpc_us: 3000,
            ..Default::default()
        };
        assert!(report_is_whole(&report, 2, 2));
        // Hold 2 ended and hold 3 began while the report was taken: its rate
        // and start time may be hold 3's, so it is not written for hold 2.
        assert!(!report_is_whole(&report, 2, 3));
        assert!(!report_is_whole(&report, 2, 0));
        // Another hold, or a hold whose rate is not stored yet.
        assert!(!report_is_whole(&report, 3, 3));
        let no_rate = BoundaryReport {
            held_hz: 0,
            ..report
        };
        assert!(!report_is_whole(&no_rate, 2, 2));
    }

    #[test]
    fn the_lock_free_index_follows_the_registry() {
        let mut s = registry();
        record(
            &mut s,
            0x1000,
            true,
            Some((10, 11, 96000, 0, QueueCreation::default())),
            None,
            None,
        );
        let first = s.index.lookup(0x1000).unwrap();
        assert_eq!(first, (s.live[0].epoch, 96000));
        // A queue first seen by a hot-path call (created before attach) is
        // indexed with no rate; the start hook then asks the queue itself.
        assert!(remember_into(&mut s, 0x2000));
        assert_eq!(s.index.lookup(0x2000).map(|(_, hz)| hz), Some(0));
        // A newer queue at the same address replaces the old identity.
        record(
            &mut s,
            0x1000,
            true,
            Some((20, 21, 44100, 0, QueueCreation::default())),
            None,
            None,
        );
        let second = s.index.lookup(0x1000).unwrap();
        assert_ne!(second.0, first.0);
        assert_eq!(second.1, 44100);
        // Disposal, as the dispose hook does it.
        s.live.retain(|p| p.pointer != 0x1000);
        s.retired.insert(0x1000);
        s.sync_index();
        assert_eq!(s.index.lookup(0x1000), None);
        assert!(s.index.lookup(0x2000).is_some());
        // Timing-only updates leave the index alone.
        record(&mut s, 0x2000, false, None, Some((30, 31)), Some(32));
        assert_eq!(s.index.lookup(0x2000).map(|(_, hz)| hz), Some(0));
    }
    fn remember_into(s: &mut Queues, q: usize) -> bool {
        record(s, q, false, None, None, Some(5));
        s.live.iter().any(|p| p.pointer == q)
    }
    #[test]
    fn a_deferred_start_lands_only_on_its_own_queue() {
        let mut s = registry();
        record(&mut s, 0x3000, true, None, None, None);
        let epoch = s.live[0].epoch;
        // A start kept for an older queue at this address is dropped.
        assert!(defer_start(0x3000, epoch + 1, 7, 8));
        apply_deferred_start(&mut s);
        assert_eq!(s.live[0].timing.start_enter_ms, 0);
        assert!(defer_start(0x3000, epoch, 7, 8));
        apply_deferred_start(&mut s);
        let timing = s.live[0].timing;
        assert_eq!((timing.start_enter_ms, timing.start_exit_ms), (7, 8));
        // Applied once only.
        s.live[0].timing.start_enter_ms = 0;
        apply_deferred_start(&mut s);
        assert_eq!(s.live[0].timing.start_enter_ms, 0);
        // A start with no known epoch is never kept for later.
        assert!(!defer_start(0x3000, 0, 9, 10));
        apply_deferred_start(&mut s);
        assert_eq!(s.live[0].timing.start_enter_ms, 0);
        // A later start recorded directly is never replaced by an older one.
        s.live[0].timing.start_enter_ms = 50;
        s.live[0].timing.start_exit_ms = 51;
        assert!(defer_start(0x3000, epoch, 40, 41));
        apply_deferred_start(&mut s);
        let timing = s.live[0].timing;
        assert_eq!((timing.start_enter_ms, timing.start_exit_ms), (50, 51));
    }
    #[test]
    fn recreated_address_gets_a_fresh_epoch() {
        let mut s = registry();
        record(&mut s, 0x2000, true, None, None, None);
        let first = s.live[0].epoch;
        record(&mut s, 0x2000, true, None, None, None);
        assert_eq!(s.live.len(), 1);
        assert_ne!(s.live[0].epoch, first);
    }
}

#[cfg(test)]
mod clock_start_tests {
    use super::*;
    #[test]
    fn terminal_ack_does_not_admit_a_new_start_until_publication_finishes() {
        use std::sync::{TryLockError, mpsc};
        let lifecycle = Arc::new(Mutex::new(()));
        let active = Arc::new(AtomicBool::new(true));
        let (ack_tx, ack_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let stop_lifecycle = lifecycle.clone();
        let stop_active = active.clone();
        let stop = thread::spawn(move || {
            finish_with(&stop_lifecycle, &stop_active, true, || {
                // Models the atomic rename becoming visible before write_atomic
                // returns. Parent ACTIVE is false but admission is serialized.
                ack_tx.send(()).unwrap();
                release_rx.recv().unwrap();
            })
        });
        ack_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        assert!(!active.load(Ordering::Acquire));
        let (attempt_tx, attempt_rx) = mpsc::channel();
        let (started_tx, started_rx) = mpsc::channel();
        let start_lifecycle = lifecycle.clone();
        let start_active = active.clone();
        let start = thread::spawn(move || {
            assert!(matches!(
                start_lifecycle.try_lock(),
                Err(TryLockError::WouldBlock)
            ));
            attempt_tx.send(()).unwrap();
            let _guard = lifecycle_guard(&start_lifecycle);
            let admitted = start_active
                .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
                .is_ok();
            started_tx.send(admitted).unwrap();
        });
        attempt_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        assert!(matches!(
            started_rx.try_recv(),
            Err(mpsc::TryRecvError::Empty)
        ));
        release_tx.send(()).unwrap();
        assert!(started_rx.recv_timeout(Duration::from_secs(2)).unwrap());
        stop.join().unwrap();
        start.join().unwrap();
    }
    #[test]
    fn failed_disable_never_reopens_observer_admission() {
        let lifecycle = Mutex::new(());
        let active = AtomicBool::new(true);
        let published = AtomicBool::new(false);
        finish_with(&lifecycle, &active, false, || {
            published.store(true, Ordering::Release)
        });
        assert!(published.load(Ordering::Acquire));
        assert!(active.load(Ordering::Acquire));
    }
    #[test]
    fn rejects_small_old_startup_header_before_reading_current_abi() {
        for mut old_header in [6u32, 7u32, 8u32, 9u32, 10u32, 11u32] {
            // Only four bytes exist: reject the version before reading the
            // current StartConfig or reaching any native API.
            assert_eq!(
                unsafe { apple_source_start((&mut old_header as *mut u32).cast()) },
                101
            );
        }
        assert_eq!(unsafe { apple_source_start(std::ptr::null_mut()) }, 101);
    }

    #[test]
    fn encoded_descriptor_requires_complete_successful_finite_bounded_metadata() {
        let input = Asbd {
            rate: 96000.0,
            codec: u32::from_be_bytes(*b"qlac"),
            flags: 3,
            bytes_packet: 0,
            frames_packet: 4096,
            bytes_frame: 0,
            channels: 2,
            bits: 0,
            reserved: 0,
        };
        let size = std::mem::size_of::<Asbd>() as u32;
        let copied = encoded_format(&input, 0, size).unwrap();
        assert_eq!(copied.bits_per_channel, 0);
        assert_eq!(copied.frames_per_packet, 4096);
        assert_eq!(encoded_format(&input, -1, size), None);
        assert_eq!(encoded_format(&input, 0, size - 1), None);
        assert_eq!(encoded_format(&input, 0, size + 1), None);
        for rate in [f64::NAN, f64::INFINITY, -96000.0, 96000.5] {
            assert_eq!(encoded_format(&Asbd { rate, ..input }, 0, size), None);
        }
        for channels in [0, 33] {
            assert_eq!(encoded_format(&Asbd { channels, ..input }, 0, size), None);
        }
        assert_eq!(
            encoded_format(
                &Asbd {
                    codec: u32::from_be_bytes(*b"lpcm"),
                    ..input
                },
                0,
                size
            ),
            None
        );
    }
}
