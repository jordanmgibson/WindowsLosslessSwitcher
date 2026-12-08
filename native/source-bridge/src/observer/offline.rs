//! One-shot Apple-owned queue feasibility checks, immediately restored. The
//! buffer probe discards output; the explicit flow probe reads aggregate signal
//! statistics only, never saving or transmitting sample payloads.
use super::*;
use apple_wrapper_probe::bridge_protocol::{OfflineModeRequest, encoded_source_codec};
mod admission;
mod cleanup;
static ADMISSION: admission::Gate = admission::Gate::new();
static CONTEXT: OnceLock<Mutex<Option<(u64, PathBuf)>>> = OnceLock::new();
use std::sync::atomic::AtomicU64;
static TARGET: AtomicUsize = AtomicUsize::new(0);
static ENQUEUE_ENTERED: AtomicU64 = AtomicU64::new(0);
static ENQUEUE_SUCCEEDED: AtomicU64 = AtomicU64::new(0);
static ENQUEUE_FAILED: AtomicU64 = AtomicU64::new(0);
pub(super) fn enqueue_enter(queue: *mut c_void) {
    if TARGET.load(Ordering::Acquire) == queue as usize {
        ENQUEUE_ENTERED.fetch_add(1, Ordering::Relaxed);
    }
}
pub(super) fn enqueue_exit(queue: *mut c_void, status: i32) {
    if TARGET.load(Ordering::Acquire) == queue as usize {
        if status == 0 {
            ENQUEUE_SUCCEEDED.fetch_add(1, Ordering::Relaxed);
        } else {
            ENQUEUE_FAILED.fetch_add(1, Ordering::Relaxed);
        }
    }
}
struct EnqueueObservation;
impl EnqueueObservation {
    fn begin(queue: usize) -> Result<Self, u32> {
        if TARGET.load(Ordering::Acquire) != 0 {
            return Err(512);
        }
        ENQUEUE_ENTERED.store(0, Ordering::Release);
        ENQUEUE_SUCCEEDED.store(0, Ordering::Release);
        ENQUEUE_FAILED.store(0, Ordering::Release);
        TARGET
            .compare_exchange(0, queue, Ordering::AcqRel, Ordering::Acquire)
            .map_err(|_| 512u32)?;
        Ok(Self)
    }
}
impl Drop for EnqueueObservation {
    fn drop(&mut self) {
        TARGET.store(0, Ordering::Release);
    }
}
pub(super) fn configure(nonce: u64, state: &Path) -> Result<(), u32> {
    // Startup never admits a probe before hooks and the monitor are ready.
    if !ADMISSION.shutdown_ready() {
        return Err(514);
    }
    let mut context = CONTEXT
        .get_or_init(|| Mutex::new(None))
        .lock()
        .map_err(|_| 501u32)?;
    *context = Some((nonce, state.with_extension("offline-mode.json")));
    Ok(())
}
pub(super) fn enable() -> bool {
    ADMISSION.reopen().is_ok()
}
pub(super) fn shutdown_ready() -> bool {
    ADMISSION.shutdown_ready()
}
type SetOffline = unsafe extern "system" fn(*mut c_void, *const Asbd, *const c_void) -> i32;
#[repr(C)]
struct Buffer {
    capacity: u32,
    data: *mut c_void,
    size: u32,
    user: *mut c_void,
    packet_capacity: u32,
    packets: *mut c_void,
    packet_count: u32,
}
#[repr(C)]
#[derive(Default)]
struct Timestamp {
    sample: f64,
    host: u64,
    scalar: f64,
    word: u64,
    smpte: [u8; 24],
    flags: u32,
    reserved: u32,
}
type Allocate = unsafe extern "system" fn(*mut c_void, u32, *mut *mut Buffer) -> i32;
type Free = unsafe extern "system" fn(*mut c_void, *mut Buffer) -> i32;
type Render = unsafe extern "system" fn(*mut c_void, *const Timestamp, *mut Buffer, u32) -> i32;
type Pause = unsafe extern "system" fn(*mut c_void) -> i32;
type GetParameter = unsafe extern "system" fn(*mut c_void, u32, *mut f32) -> i32;
struct NativeCleanup {
    queue: *mut c_void,
    buffer: *mut Buffer,
    set: SetOffline,
    pause: Option<Pause>,
    restart: Option<Start>,
    free: Option<Free>,
}
impl cleanup::Operations for NativeCleanup {
    // These thin native calls cannot allocate or Rust-panic: Drop may invoke
    // them while unwinding. A native hang/abort remains outside this guarantee.
    fn pause(&mut self) -> i32 {
        self.pause.map_or(-50, |call| unsafe { call(self.queue) })
    }
    fn restore(&mut self) -> i32 {
        unsafe { (self.set)(self.queue, std::ptr::null(), std::ptr::null()) }
    }
    fn restart(&mut self) -> i32 {
        self.restart
            .map_or(-50, |call| unsafe { call(self.queue, std::ptr::null()) })
    }
    fn free(&mut self) -> i32 {
        self.free
            .map_or(-50, |call| unsafe { call(self.queue, self.buffer) })
    }
}
fn same_live_queue(
    registry: &Queues,
    epoch: u64,
    pointer: usize,
    lifetime: &Arc<Mutex<()>>,
) -> bool {
    registry
        .live
        .iter()
        .any(|q| q.epoch == epoch && q.pointer == pointer && Arc::ptr_eq(&q.lifetime, lifetime))
}
fn probe(
    request: OfflineModeRequest,
    buffer_probe: bool,
    flow_probe: bool,
) -> Result<serde_json::Value, u32> {
    let now = tick();
    if !ACTIVE.load(Ordering::Acquire)
        || request.version != VERSION
        || request.nonce == 0
        || request.queue_epoch == 0
        || request.deadline_tick < now
        || request.deadline_tick - now > 1500
        || !RATES.contains(&request.source_hz)
    {
        return Err(502);
    }
    // This lease outlives every pointer guard and restoration obligation. Hook
    // shutdown cannot bypass AudioQueueDispose's lifetime lock until it drops.
    let _admission = ADMISSION.acquire().ok_or(514u32)?;
    let lock = QUEUES.get().ok_or(503u32)?.lock().map_err(|_| 503u32)?;
    let get: GetProperty = unsafe { std::mem::transmute(GET.load(Ordering::Acquire)) };
    let mut running = Vec::new();
    for queue in &lock.live {
        let mut value = 0u32;
        let mut size = 4;
        let status = unsafe {
            get(
                queue.pointer as *mut c_void,
                u32::from_be_bytes(*b"aqrn"),
                (&mut value as *mut u32).cast(),
                &mut size,
            )
        };
        if status != 0 || size != 4 {
            return Err(504);
        }
        if value != 0 {
            running.push(queue);
        }
    }
    if running.len() != 1 || running[0].epoch != request.queue_epoch || running[0].tap.is_some() {
        return Err(505);
    }
    let queue = running[0];
    let pointer = queue.pointer as *mut c_void;
    let mut description = Asbd::default();
    let mut size = std::mem::size_of::<Asbd>() as u32;
    let status = unsafe {
        get(
            pointer,
            u32::from_be_bytes(*b"aqft"),
            (&mut description as *mut Asbd).cast(),
            &mut size,
        )
    };
    if status != 0
        || size as usize != std::mem::size_of::<Asbd>()
        || description.channels != 2
        || description.rate != f64::from(request.source_hz)
        || !encoded_source_codec(description.codec)
        || (queue.timing.create_input_hz != 0
            && (queue.timing.create_input_hz != request.source_hz
                || queue.timing.create_input_codec != description.codec))
        || tick() > request.deadline_tick
    {
        return Err(506);
    }
    let epoch = queue.epoch;
    let lifetime = queue.lifetime.clone();
    let codec = description.codec;
    drop(lock);
    let _lifetime = lifetime.lock().map_err(|_| 503u32)?;
    // Disposal may win the race between selection and taking the guard.
    // Revalidate registry identity before dereferencing the saved pointer.
    let live = QUEUES.get().ok_or(503u32)?.lock().map_err(|_| 503u32)?;
    if !same_live_queue(&live, epoch, pointer as usize, &lifetime)
        || !ACTIVE.load(Ordering::Acquire)
        || tick() > request.deadline_tick
    {
        return Err(506);
    }
    drop(live);
    let _enqueue_observation = EnqueueObservation::begin(pointer as usize)?;
    let module = unsafe { GetModuleHandleW(w!("CoreAudioToolbox.dll")) }.map_err(|_| 507u32)?;
    let address = unsafe {
        GetProcAddress(
            module,
            PCSTR(c"AudioQueueSetOfflineRenderFormat".as_ptr().cast()),
        )
    }
    .ok_or(507u32)?;
    let set: SetOffline = unsafe { std::mem::transmute(address) };
    // Declared after the queue lifetime guard: cleanup finishes before that
    // guard can release the pointer to a waiting AudioQueueDispose call.
    let mut cleanup = cleanup::Guard::new(
        NativeCleanup {
            queue: pointer,
            buffer: std::ptr::null_mut(),
            set,
            pause: None,
            restart: None,
            free: None,
        },
        flow_probe,
    );
    let mut buffer = std::ptr::null_mut();
    let mut render_api = None;
    let mut start_api = None;
    let mut pause_api = None;
    let mut parameter_api = None;
    let mut allocation_status = None;
    let mut capacity = None;
    if buffer_probe {
        macro_rules! api {
            ($symbol:literal,$ty:ty) => {{
                let name = concat!($symbol, "\0");
                let address =
                    unsafe { GetProcAddress(module, PCSTR(name.as_ptr())) }.ok_or(507u32)?;
                unsafe { std::mem::transmute::<unsafe extern "system" fn() -> isize, $ty>(address) }
            }};
        }
        let allocate = api!("AudioQueueAllocateBuffer", Allocate);
        render_api = Some(api!("AudioQueueOfflineRender", Render));
        let free = api!("AudioQueueFreeBuffer", Free);
        cleanup.ops_mut().free = Some(free);
        if flow_probe {
            let address = START.load(Ordering::Acquire);
            if address == 0 {
                return Err(507);
            }
            start_api = Some(unsafe { std::mem::transmute::<usize, Start>(address) });
            pause_api = Some(api!("AudioQueuePause", Pause));
            parameter_api = Some(api!("AudioQueueGetParameter", GetParameter));
        }
        let status = unsafe { allocate(pointer, 8192, &mut buffer) };
        allocation_status = Some(status);
        if status != 0 || buffer.is_null() {
            return Err(509);
        }
        cleanup.ops_mut().buffer = buffer;
        cleanup.set_buffer_owned();
        // This descriptor belongs to the allocation returned to this probe.
        // No sample data is dereferenced or copied into a report.
        capacity = Some(unsafe { (*buffer).capacity });
        if unsafe { (*buffer).capacity < 8192 || (*buffer).data.is_null() } {
            return Err(510);
        }
    }
    let format = Asbd {
        rate: f64::from(request.source_hz),
        codec: u32::from_be_bytes(*b"lpcm"),
        flags: 9,
        bytes_packet: 8,
        frames_packet: 1,
        bytes_frame: 8,
        channels: 2,
        bits: 32,
        reserved: 0,
    };
    // Only the target lifetime guard is held across native rendering. The
    // global registry remains available to feed/create/dispose other queues.
    // All symbol lookup/allocation happens first. The cleanup obligation is
    // armed before each ambiguous native state change, including failed calls.
    let start = tick();
    if start > request.deadline_tick {
        return Err(511);
    }
    cleanup.ops_mut().pause = pause_api;
    cleanup.ops_mut().restart = start_api;
    // Pause preserves enqueued buffers; Stop would reset/flush the decoder.
    let pause_before_set_status = pause_api.map(|pause| {
        cleanup.pause_attempted();
        unsafe { pause(pointer) }
    });
    let volume_before = parameter_api.map(|get| {
        let mut value = 0f32;
        let status = unsafe { get(pointer, 1, &mut value) };
        (status, value)
    });
    if pause_before_set_status.is_some_and(|status| status != 0) {
        return Err(513);
    }
    cleanup.mode_attempted();
    let set_status = unsafe { set(pointer, &format, std::ptr::null()) };
    let set_end = tick();
    let mut prime_status = None;
    let mut render_status = None;
    let mut returned_bytes = None;
    let mut successful_pulls = 0u32;
    let mut rendered_frames = 0u32;
    let mut empty_pulls = 0u32;
    let mut max_pull_ms = 0u64;
    let mut finite_samples = 0u64;
    let mut nonfinite_samples = 0u64;
    let mut peak = 0.0f64;
    let mut sum_squares = 0.0f64;
    let mut sample_count = 0u64;
    let mut invalid_buffer = false;
    let mut restart_status = None;
    let mut running_after_set = 0u32;
    let mut running_size = 4;
    let running_after_set_status = unsafe {
        get(
            pointer,
            u32::from_be_bytes(*b"aqrn"),
            (&mut running_after_set as *mut u32).cast(),
            &mut running_size,
        )
    };
    if set_status == 0
        && let Some(start) = start_api
    {
        restart_status = Some(unsafe { start(pointer, std::ptr::null()) });
    }
    let flow_start = tick();
    if set_status == 0
        && let Some(render) = render_api
    {
        let timestamp = Timestamp {
            flags: 1,
            ..Default::default()
        };
        prime_status = Some(unsafe { render(pointer, &timestamp, buffer, 0) });
        if prime_status == Some(0) {
            for _ in 0..if flow_probe { 96 } else { 1 } {
                if successful_pulls >= 64 {
                    break;
                }
                if flow_probe && tick().saturating_sub(set_end) > 1000 {
                    break;
                }
                if flow_probe {
                    let target = flow_start
                        + u64::from(rendered_frames) * 1000 / u64::from(request.source_hz);
                    let now = tick();
                    if target > now {
                        thread::sleep(Duration::from_millis(target - now));
                    }
                }
                let timestamp = Timestamp {
                    sample: f64::from(rendered_frames),
                    flags: 1,
                    ..Default::default()
                };
                unsafe {
                    (*buffer).size = 0;
                }
                let before = tick();
                render_status = Some(unsafe { render(pointer, &timestamp, buffer, 1024) });
                max_pull_ms = max_pull_ms.max(tick() - before);
                let bytes = unsafe { (*buffer).size };
                returned_bytes = Some(bytes);
                if render_status != Some(0) {
                    break;
                }
                if bytes > 8192
                    || bytes % 8 != 0
                    || unsafe { (*buffer).capacity < bytes || (*buffer).data.is_null() }
                    || unsafe {
                        !((*buffer).data as usize).is_multiple_of(std::mem::align_of::<f32>())
                    }
                {
                    invalid_buffer = true;
                    break;
                }
                if bytes == 0 {
                    empty_pulls += 1;
                    if flow_probe {
                        thread::sleep(Duration::from_millis(10));
                        continue;
                    }
                    break;
                }
                successful_pulls += 1;
                rendered_frames += bytes / 8;
                if flow_probe {
                    let data = unsafe {
                        std::slice::from_raw_parts((*buffer).data.cast::<f32>(), bytes as usize / 4)
                    };
                    sample_count += data.len() as u64;
                    for sample in data {
                        if sample.is_finite() {
                            finite_samples += 1;
                            let value = f64::from(*sample);
                            peak = peak.max(value.abs());
                            sum_squares += value * value;
                        } else {
                            nonfinite_samples += 1;
                        }
                    }
                }
                if bytes != 8192 {
                    break;
                }
            }
        }
    }
    let render_end = tick();
    let cleaned = cleanup.cleanup();
    let pause_before_restore_status = cleaned.pause;
    // The mode obligation is always armed above. Absence cannot be success.
    let restore_status = cleaned.restore.unwrap_or(-50);
    let volume_after = parameter_api.map(|get| {
        let mut value = 0f32;
        let status = unsafe { get(pointer, 1, &mut value) };
        (status, value)
    });
    let normal_restart_status = cleaned.restart;
    let end = tick();
    let free_status = cleaned.free;
    let mut report = serde_json::json!({"version":VERSION,"nonce":request.nonce,"queue_epoch":request.queue_epoch,
        "source_hz":request.source_hz,"codec":codec,"set_status":set_status,"restore_status":restore_status,
        "set_elapsed_ms":set_end-start,"render_elapsed_ms":render_end-set_end,"restore_elapsed_ms":end-render_end,"finished_tick":end,
        "buffer_probe":buffer_probe,"flow_probe":flow_probe,"allocation_status":allocation_status,"buffer_capacity_bytes":capacity,
        "restart_status":restart_status,"running_after_set_status":running_after_set_status,"running_after_set":running_after_set,
        "normal_restart_status":normal_restart_status,
        "prime_status":prime_status,"render_status":render_status,"requested_frames":if buffer_probe {1024}else{0},
        "returned_bytes":returned_bytes,"free_status":free_status,
        "successful_pulls":successful_pulls,"rendered_frames":rendered_frames,"empty_pulls":empty_pulls,
        "max_pull_ms":max_pull_ms,"invalid_buffer":invalid_buffer,"finite_samples":finite_samples,"nonfinite_samples":nonfinite_samples,
        "peak":peak,"rms":if sample_count>0 {(sum_squares/sample_count as f64).sqrt()}else{0.0},
        "nonzero_pcm_observed":flow_probe && nonfinite_samples==0 && peak>0.0000001,
        "audio_payload_read":flow_probe,"audio_payload_transmitted":false,"offline_render_called":prime_status.is_some(),"gapless_claim":false});
    report["queue_scoped_lifetime"] = serde_json::json!(true);
    report["probe_admission_lease"] = serde_json::json!(true);
    report["rust_unwind_cleanup_guard"] = serde_json::json!(true);
    report["cleanup_restoration_attempted"] = serde_json::json!(cleaned.restore.is_some());
    report["cleanup_free_attempted"] = serde_json::json!(cleaned.free.is_some());
    report["mode_transition_pause_status"] = serde_json::json!({"before_offline":pause_before_set_status,"before_normal":pause_before_restore_status});
    report["queue_volume_observation"] =
        serde_json::json!({"before":volume_before,"after":volume_after});
    report["enqueue_observation"] = serde_json::json!({"entered":ENQUEUE_ENTERED.load(Ordering::Acquire),
        "succeeded":ENQUEUE_SUCCEEDED.load(Ordering::Acquire),"failed":ENQUEUE_FAILED.load(Ordering::Acquire)});
    Ok(report)
}
#[cfg(test)]
pub unsafe extern "system" fn apple_source_test_offline_mode(argument: *mut c_void) -> u32 {
    unsafe { entry(argument, false, false) }
}
#[cfg(test)]
pub unsafe extern "system" fn apple_source_test_offline_buffer(argument: *mut c_void) -> u32 {
    unsafe { entry(argument, true, false) }
}
#[cfg(test)]
pub unsafe extern "system" fn apple_source_test_offline_flow(argument: *mut c_void) -> u32 {
    unsafe { entry(argument, true, true) }
}
unsafe fn entry(argument: *mut c_void, buffer_probe: bool, flow_probe: bool) -> u32 {
    std::panic::catch_unwind(|| {
        if argument.is_null() {
            return 501;
        }
        let request = unsafe { std::ptr::read_unaligned(argument.cast::<OfflineModeRequest>()) };
        let Some(context) = CONTEXT
            .get()
            .and_then(|c| c.lock().ok())
            .and_then(|c| c.clone())
        else {
            return 501;
        };
        if context.0 != request.nonce {
            return 502;
        }
        let report = match probe(request, buffer_probe, flow_probe) {
            Ok(report) => report,
            Err(code) => return code,
        };
        if write_atomic(&context.1, &report).is_err() {
            return 508;
        }
        0
    })
    .unwrap_or(599)
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn inactive_observer_cannot_change_a_queue_mode() {
        assert_eq!(
            unsafe { apple_source_test_offline_mode(std::ptr::null_mut()) },
            501
        );
        let request = OfflineModeRequest {
            version: VERSION,
            source_hz: 96000,
            nonce: 1,
            queue_epoch: 1,
            deadline_tick: tick() + 1000,
        };
        assert_eq!(probe(request, false, false).unwrap_err(), 502);
        assert_eq!(probe(request, true, false).unwrap_err(), 502);
        assert_eq!(probe(request, true, true).unwrap_err(), 502);
    }
    #[test]
    fn buffer_probe_native_layouts_are_correct() {
        assert_eq!(std::mem::size_of::<Buffer>(), 56);
        assert_eq!(std::mem::offset_of!(Buffer, size), 16);
        assert_eq!(std::mem::size_of::<Timestamp>(), 64);
        assert_eq!(std::mem::offset_of!(Timestamp, flags), 56);
    }
    #[test]
    fn retired_or_reused_queue_pointer_cannot_pass_lifetime_validation() {
        let lifetime = Arc::new(Mutex::new(()));
        let mut registry = Queues {
            live: vec![Queue {
                pointer: 0x1000,
                epoch: 7,
                timing: QueueTiming::default(),
                tap: None,
                lifetime: lifetime.clone(),
            }],
            retired: Default::default(),
            epoch: 7,
            index: Box::leak(Box::new(super::queue_index::QueueIndex::new())),
        };
        assert!(same_live_queue(&registry, 7, 0x1000, &lifetime));
        assert!(!same_live_queue(&registry, 6, 0x1000, &lifetime));
        assert!(!same_live_queue(&registry, 7, 0x2000, &lifetime));
        registry.live[0].lifetime = Arc::new(Mutex::new(()));
        assert!(!same_live_queue(&registry, 7, 0x1000, &lifetime));
        registry.live.clear();
        assert!(!same_live_queue(&registry, 7, 0x1000, &lifetime));
    }
}
