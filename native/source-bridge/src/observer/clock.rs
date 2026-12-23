//! Opt-in pass-through observation of an existing clock API call. Never calls
//! the clock API itself, changes queue modes, or accesses audio payloads.
use super::Queues;
use apple_wrapper_probe::bridge_protocol::QueueClockReport;
use minhook::{MH_STATUS, MinHook};
use std::{
    ffi::c_void,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
    },
};
use windows::{
    Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress},
    core::{PCSTR, w},
};

// Apple AudioQueueGetCurrentTime: AudioQueueRef, AudioQueueTimelineRef,
// AudioTimeStamp*, Boolean*. Boolean is one byte, not a Windows BOOL.
type GetCurrentTime =
    unsafe extern "system" fn(*mut c_void, *mut c_void, *mut c_void, *mut u8) -> i32;
const FLAGS_OFFSET: usize = 56;
const SAMPLE_TIME_VALID: u32 = 1;
static ORIGINAL: AtomicUsize = AtomicUsize::new(0);
static TARGET: AtomicUsize = AtomicUsize::new(0);
static NEXT_GENERATION: AtomicU64 = AtomicU64::new(1);
static WINDOW: Mutex<Option<Arc<Window>>> = Mutex::new(None);

struct Window {
    active: AtomicBool,
    nonce: u64,
    generation: u64,
    calls: AtomicU64,
    lock_misses: AtomicU64,
    untracked_calls: AtomicU64,
    epoch_misses: AtomicU64,
}
impl Window {
    fn new(nonce: u64) -> Self {
        Self {
            active: AtomicBool::new(true),
            nonce,
            generation: NEXT_GENERATION.fetch_add(1, Ordering::Relaxed),
            calls: AtomicU64::new(0),
            lock_misses: AtomicU64::new(0),
            untracked_calls: AtomicU64::new(0),
            epoch_misses: AtomicU64::new(0),
        }
    }
}

pub(super) fn configure(enabled: bool, nonce: u64) {
    let mut slot = WINDOW.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(old) = slot.take() {
        old.active.store(false, Ordering::Release);
    }
    if enabled {
        *slot = Some(Arc::new(Window::new(nonce)));
    }
}
pub(super) fn disable() {
    let slot = WINDOW.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(window) = slot.as_ref() {
        window.active.store(false, Ordering::Release);
    }
}
fn current_window() -> Option<Arc<Window>> {
    WINDOW
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .as_ref()
        .filter(|w| w.active.load(Ordering::Acquire))
        .cloned()
}

pub(super) fn install_clock() -> Result<(), u32> {
    if ORIGINAL.load(Ordering::Acquire) != 0 {
        return Ok(());
    }
    unsafe {
        let module = GetModuleHandleW(w!("CoreAudioToolbox.dll")).map_err(|_| 231u32)?;
        let target = GetProcAddress(module, PCSTR(c"AudioQueueGetCurrentTime".as_ptr().cast()))
            .ok_or(232u32)?;
        let target = target as *const () as *mut c_void;
        let original = MinHook::create_hook(target, get_current_time as *const () as *mut c_void)
            .map_err(|_| 233u32)?;
        ORIGINAL.store(original as usize, Ordering::Release);
        TARGET.store(target as usize, Ordering::Release);
    }
    Ok(())
}
pub(super) fn disable_installed_hook() -> Result<(), u32> {
    let target = TARGET.load(Ordering::Acquire);
    if target != 0 {
        match unsafe { MinHook::disable_hook(target as *mut c_void) } {
            Ok(()) | Err(MH_STATUS::MH_ERROR_DISABLED) => {}
            _ => return Err(234),
        }
    }
    Ok(())
}
pub(super) fn enable_installed_hook() -> Result<(), u32> {
    let target = TARGET.load(Ordering::Acquire);
    if target == 0 {
        return Err(232);
    }
    match unsafe { MinHook::enable_hook(target as *mut c_void) } {
        Ok(()) | Err(MH_STATUS::MH_ERROR_ENABLED) => Ok(()),
        _ => Err(234),
    }
}

struct Pending {
    window: Arc<Window>,
    nonce: u64,
    generation: u64,
    epoch: Option<u64>,
    enter: u64,
}
fn begin(
    window: Arc<Window>,
    queues: Option<&Mutex<Queues>>,
    q: *mut c_void,
    enter: u64,
) -> Pending {
    window.calls.fetch_add(1, Ordering::Relaxed);
    let epoch = match queues.map(Mutex::try_lock) {
        Some(Ok(s)) => {
            let epoch = s
                .live
                .iter()
                .find(|p| p.pointer == q as usize)
                .map(|p| p.epoch);
            if epoch.is_none() {
                window.untracked_calls.fetch_add(1, Ordering::Relaxed);
            }
            epoch
        }
        Some(Err(_)) => {
            window.lock_misses.fetch_add(1, Ordering::Relaxed);
            None
        }
        None => {
            window.untracked_calls.fetch_add(1, Ordering::Relaxed);
            None
        }
    };
    Pending {
        nonce: window.nonce,
        generation: window.generation,
        window,
        epoch,
        enter,
    }
}

#[derive(Clone, Copy)]
struct Outputs {
    status: i32,
    timeline: bool,
    timestamp: bool,
    discontinuity: bool,
    flags: Option<u32>,
    sample_time: Option<f64>,
}
impl Outputs {
    unsafe fn read(
        status: i32,
        timeline: *mut c_void,
        timestamp: *mut c_void,
        discontinuity: *mut u8,
    ) -> Self {
        let mut output = Self {
            status,
            timeline: !timeline.is_null(),
            timestamp: !timestamp.is_null(),
            discontinuity: !discontinuity.is_null(),
            flags: None,
            sample_time: None,
        };
        if status == 0 && !timestamp.is_null() {
            // Never create a reference to or copy the whole AudioTimeStamp:
            // representations not marked valid may remain uninitialized.
            let flags = unsafe {
                std::ptr::read_unaligned(timestamp.cast::<u8>().add(FLAGS_OFFSET).cast::<u32>())
            };
            output.flags = Some(flags);
            if flags & SAMPLE_TIME_VALID != 0 {
                let sample_time = unsafe { std::ptr::read_unaligned(timestamp.cast::<f64>()) };
                output.sample_time = sample_time.is_finite().then_some(sample_time);
            }
        }
        output
    }
}
fn accumulate(report: &mut QueueClockReport, output: Outputs, enter: u64, exit: u64) {
    if report.calls == 0 {
        report.first_call_ms = enter;
        report.last_call_ms = enter;
    } else {
        // Different callers may return in a different order from entry. Keep
        // the interval ordered without reordering returned samples/statuses.
        report.first_call_ms = report.first_call_ms.min(enter);
        report.last_call_ms = report.last_call_ms.max(enter);
    }
    report.calls = report.calls.saturating_add(1);
    report.status_errors += u64::from(output.status != 0);
    report.timeline_calls += u64::from(output.timeline);
    report.timestamp_output_calls += u64::from(output.timestamp);
    report.discontinuity_output_calls += u64::from(output.discontinuity);
    report.last_status = output.status;
    if output.status != 0 {
        report.first_error_status.get_or_insert(output.status);
        report.last_error_status = Some(output.status);
    }
    report.max_call_duration_ms = report.max_call_duration_ms.max(exit.saturating_sub(enter));
    if let Some(flags) = output.flags {
        report.last_flags = Some(flags);
        if let Some(sample_time) = output.sample_time {
            report.sample_time_calls += 1;
            report.sample_time_regressions += u64::from(
                report
                    .last_sample_time
                    .is_some_and(|last| sample_time < last),
            );
            report.first_sample_time.get_or_insert(sample_time);
            report.last_sample_time = Some(sample_time);
            report.minimum_sample_time = Some(
                report
                    .minimum_sample_time
                    .map_or(sample_time, |old| old.min(sample_time)),
            );
            report.maximum_sample_time = Some(
                report
                    .maximum_sample_time
                    .map_or(sample_time, |old| old.max(sample_time)),
            );
        } else {
            // Successful timestamp outputs without a valid finite sample-time
            // representation are invalid sample-time observations. Errors and
            // calls with no timestamp output are counted separately above.
            report.invalid_sample_time_calls += 1;
        }
    }
}

#[allow(
    clippy::too_many_arguments,
    reason = "Keep the four native ABI arguments explicit alongside injected test dependencies"
)]
unsafe fn forward(
    original: GetCurrentTime,
    q: *mut c_void,
    timeline: *mut c_void,
    timestamp: *mut c_void,
    discontinuity: *mut u8,
    window: Option<Arc<Window>>,
    queues: Option<&Mutex<Queues>>,
    mut now: impl FnMut() -> u64,
) -> i32 {
    let pending = window
        .filter(|w| w.active.load(Ordering::Acquire))
        .map(|window| begin(window, queues, q, now()));
    // No observer lock is held while the original executes; arguments, status
    // and every output byte belong to the caller and original function alone.
    let status = unsafe { original(q, timeline, timestamp, discontinuity) };
    if let Some(pending) = pending
        && pending.window.active.load(Ordering::Acquire)
        && pending.nonce == pending.window.nonce
        && pending.generation == pending.window.generation
        && let Some(epoch) = pending.epoch
        && let Some(queues) = queues
    {
        let exit = now();
        match queues.try_lock() {
            Ok(mut s) => {
                if let Some(queue) = s
                    .live
                    .iter_mut()
                    .find(|p| p.pointer == q as usize && p.epoch == epoch)
                {
                    // Revalidate lifetime and diagnostic window before reading
                    // the successful call's narrowly defined output fields.
                    if pending.window.active.load(Ordering::Acquire) {
                        let output =
                            unsafe { Outputs::read(status, timeline, timestamp, discontinuity) };
                        accumulate(
                            queue
                                .timing
                                .clock
                                .get_or_insert_with(QueueClockReport::default),
                            output,
                            pending.enter,
                            exit,
                        );
                    }
                } else {
                    pending.window.epoch_misses.fetch_add(1, Ordering::Relaxed);
                }
            }
            Err(_) => {
                pending.window.lock_misses.fetch_add(1, Ordering::Relaxed);
            }
        }
    }
    status
}
unsafe extern "system" fn get_current_time(
    q: *mut c_void,
    timeline: *mut c_void,
    timestamp: *mut c_void,
    discontinuity: *mut u8,
) -> i32 {
    let original: GetCurrentTime = unsafe { std::mem::transmute(ORIGINAL.load(Ordering::Acquire)) };
    unsafe {
        forward(
            original,
            q,
            timeline,
            timestamp,
            discontinuity,
            current_window(),
            super::QUEUES.get(),
            super::tick,
        )
    }
}

fn snapshot(window: &Window, stats: Option<QueueClockReport>) -> QueueClockReport {
    QueueClockReport {
        enabled: window.active.load(Ordering::Acquire),
        observer_calls: window.calls.load(Ordering::Relaxed),
        observer_lock_misses: window.lock_misses.load(Ordering::Relaxed),
        observer_untracked_calls: window.untracked_calls.load(Ordering::Relaxed),
        observer_epoch_misses: window.epoch_misses.load(Ordering::Relaxed),
        caller_attribution_verified: false,
        ..stats.unwrap_or_default()
    }
}
pub(super) fn report(stats: Option<QueueClockReport>) -> Option<QueueClockReport> {
    current_window().map(|window| snapshot(&window, stats))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::observer::{Queue, QueueTiming};

    #[test]
    fn concurrent_completion_order_cannot_reverse_the_entry_interval() {
        let mut report = QueueClockReport::default();
        let output = |sample| Outputs {
            status: 0,
            timeline: false,
            timestamp: true,
            discontinuity: false,
            flags: Some(SAMPLE_TIME_VALID),
            sample_time: Some(sample),
        };
        // A caller entering later completes first. Samples/statuses remain in
        // accepted completion order while the interval spans all entry times.
        accumulate(&mut report, output(20.0), 200, 210);
        accumulate(&mut report, output(10.0), 100, 220);
        accumulate(&mut report, output(30.0), 300, 310);
        assert_eq!((report.first_call_ms, report.last_call_ms), (100, 300));
        assert_eq!(report.max_call_duration_ms, 120);
        assert_eq!(report.first_sample_time, Some(20.0));
        assert_eq!(report.last_sample_time, Some(30.0));
        assert_eq!(report.sample_time_regressions, 1);
    }

    #[repr(C)]
    struct SmpteTime {
        subframes: i16,
        divisor: i16,
        counter: u32,
        kind: u32,
        flags: u32,
        hours: i16,
        minutes: i16,
        seconds: i16,
        frames: i16,
    }
    #[repr(C)]
    struct AudioTimeStamp {
        sample_time: f64,
        host_time: u64,
        rate_scalar: f64,
        word_clock_time: u64,
        smpte_time: SmpteTime,
        flags: u32,
        reserved: u32,
    }
    #[test]
    fn timestamp_x64_abi_offsets_match_narrow_reads() {
        assert_eq!(std::mem::size_of::<SmpteTime>(), 24);
        assert_eq!(std::mem::size_of::<AudioTimeStamp>(), 64);
        assert_eq!(std::mem::align_of::<AudioTimeStamp>(), 8);
        assert_eq!(std::mem::offset_of!(AudioTimeStamp, sample_time), 0);
        assert_eq!(std::mem::offset_of!(AudioTimeStamp, flags), FLAGS_OFFSET);
    }

    #[derive(Default)]
    struct Mock<'a> {
        status: i32,
        timestamp: Option<[u8; 64]>,
        discontinuity: Option<u8>,
        calls: u32,
        args: [usize; 4],
        during: Option<Box<dyn FnMut() + 'a>>,
    }
    unsafe extern "system" fn original(
        q: *mut c_void,
        timeline: *mut c_void,
        timestamp: *mut c_void,
        discontinuity: *mut u8,
    ) -> i32 {
        let mock = unsafe { &mut *q.cast::<Mock<'_>>() };
        mock.calls += 1;
        mock.args = [
            q as usize,
            timeline as usize,
            timestamp as usize,
            discontinuity as usize,
        ];
        if let Some(during) = mock.during.as_mut() {
            during();
        }
        if !timestamp.is_null()
            && let Some(bytes) = &mock.timestamp
        {
            unsafe { std::ptr::copy_nonoverlapping(bytes.as_ptr(), timestamp.cast(), bytes.len()) };
        }
        if !discontinuity.is_null()
            && let Some(value) = mock.discontinuity
        {
            unsafe { *discontinuity = value };
        }
        mock.status
    }
    fn queues(q: *mut c_void) -> Mutex<Queues> {
        Mutex::new(Queues {
            live: vec![Queue {
                pointer: q as usize,
                epoch: 7,
                timing: QueueTiming::default(),
                tap: None,
                lifetime: Arc::new(Mutex::new(())),
            }],
            retired: Default::default(),
            epoch: 7,
            index: Box::leak(Box::new(crate::observer::queue_index::QueueIndex::new())),
        })
    }
    fn stats(queues: &Mutex<Queues>) -> QueueClockReport {
        queues.lock().unwrap().live[0]
            .timing
            .clock
            .unwrap_or_default()
    }
    fn timestamp(sample: f64, flags: u32) -> [u8; 64] {
        let mut bytes = [0x5a; 64];
        bytes[..8].copy_from_slice(&sample.to_ne_bytes());
        bytes[FLAGS_OFFSET..FLAGS_OFFSET + 4].copy_from_slice(&flags.to_ne_bytes());
        bytes
    }
    unsafe fn call(
        q: *mut c_void,
        timeline: *mut c_void,
        timestamp: *mut c_void,
        discontinuity: *mut u8,
        window: Option<Arc<Window>>,
        queues: &Mutex<Queues>,
    ) -> i32 {
        let mut ticks = [100, 112].into_iter();
        unsafe {
            forward(
                original,
                q,
                timeline,
                timestamp,
                discontinuity,
                window,
                Some(queues),
                || ticks.next().unwrap(),
            )
        }
    }

    #[test]
    fn mock_ffi_preserves_every_argument_status_and_output_byte() {
        for status in [0, -50] {
            let expected = timestamp(1234.5, SAMPLE_TIME_VALID | 2);
            let mut mock = Mock {
                status,
                timestamp: Some(expected),
                discontinuity: Some(0x7f),
                ..Default::default()
            };
            let q = (&mut mock as *mut Mock<'_>).cast();
            let queues = queues(q);
            let window = Arc::new(Window::new(42));
            let mut output = [0xc3; 64];
            let mut discontinuity = 0xa5;
            let timeline = std::ptr::dangling_mut::<u8>().cast();
            let result = unsafe {
                call(
                    q,
                    timeline,
                    output.as_mut_ptr().cast(),
                    &mut discontinuity,
                    Some(window.clone()),
                    &queues,
                )
            };
            assert_eq!(result, status);
            assert_eq!(mock.calls, 1);
            assert_eq!(
                mock.args,
                [
                    q as usize,
                    timeline as usize,
                    output.as_mut_ptr() as usize,
                    (&mut discontinuity as *mut u8) as usize
                ]
            );
            assert_eq!(output, expected);
            assert_eq!(discontinuity, 0x7f);
            let report = snapshot(&window, Some(stats(&queues)));
            assert_eq!(report.calls, 1);
            assert_eq!(report.status_errors, u64::from(status != 0));
            assert_eq!(report.timeline_calls, 1);
            assert_eq!(report.timestamp_output_calls, 1);
            assert_eq!(report.discontinuity_output_calls, 1);
            assert_eq!(report.first_call_ms, 100);
            assert_eq!(report.last_call_ms, 100);
            assert_eq!(report.max_call_duration_ms, 12);
            assert_eq!(report.observer_calls, 1);
            assert!(!report.caller_attribution_verified);
            assert_eq!(report.last_sample_time, (status == 0).then_some(1234.5));
            assert_eq!(report.last_flags, (status == 0).then_some(3));
        }
    }
    #[test]
    fn null_error_disabled_and_unflagged_outputs_need_no_invalid_reads() {
        let mut mock = Mock::default();
        let q = (&mut mock as *mut Mock<'_>).cast();
        let queues = queues(q);
        let window = Arc::new(Window::new(1));
        let null = std::ptr::null_mut();
        assert_eq!(
            unsafe { call(q, null, null, null.cast(), Some(window.clone()), &queues) },
            0
        );
        assert_eq!(stats(&queues).timestamp_output_calls, 0);

        // On errors the original may leave output memory unwritten. Deliberately
        // unusable output addresses demonstrate that no output read is made.
        mock.status = -1;
        let unreadable = std::ptr::dangling_mut::<u8>();
        assert_eq!(
            unsafe {
                call(
                    q,
                    null,
                    unreadable.cast(),
                    unreadable,
                    Some(window.clone()),
                    &queues,
                )
            },
            -1
        );
        assert_eq!(stats(&queues).last_flags, None);
        mock.status = 0;
        window.active.store(false, Ordering::Release);
        let before = stats(&queues).calls;
        assert_eq!(
            unsafe {
                call(
                    q,
                    null,
                    unreadable.cast(),
                    unreadable,
                    Some(window.clone()),
                    &queues,
                )
            },
            0
        );
        assert_eq!(stats(&queues).calls, before);
        assert_eq!(window.calls.load(Ordering::Relaxed), 2);

        // Only mFlags is initialized. An unflagged sample representation must
        // not be loaded, nor may the entire timestamp be copied into Rust.
        let mut uninitialized = std::mem::MaybeUninit::<AudioTimeStamp>::uninit();
        let timestamp = uninitialized.as_mut_ptr();
        unsafe { std::ptr::addr_of_mut!((*timestamp).flags).write(0) };
        let fresh = Arc::new(Window::new(2));
        assert_eq!(
            unsafe { call(q, null, timestamp.cast(), null.cast(), Some(fresh), &queues) },
            0
        );
        assert_eq!(stats(&queues).invalid_sample_time_calls, 1);
        assert_eq!(stats(&queues).sample_time_calls, 0);
    }
    #[test]
    fn mixed_statuses_preserve_errors_after_success_without_reading_failed_outputs() {
        let mut mock = Mock::default();
        let q = (&mut mock as *mut Mock<'_>).cast();
        let queues = queues(q);
        let window = Arc::new(Window::new(1));
        let mut output = [0u8; 64];
        for (status, sample) in [
            (0, Some(10.0)),
            (-50, None),
            (0, Some(20.0)),
            (-66748, None),
            (0, Some(30.0)),
        ] {
            mock.status = status;
            mock.timestamp = sample.map(|value| timestamp(value, SAMPLE_TIME_VALID));
            // The failing mock leaves both outputs untouched at unusable
            // addresses. The observer must retain only the status on failure.
            let timestamp = if status == 0 {
                output.as_mut_ptr().cast()
            } else {
                std::ptr::dangling_mut::<u8>().cast()
            };
            assert_eq!(
                unsafe {
                    call(
                        q,
                        std::ptr::null_mut(),
                        timestamp,
                        std::ptr::dangling_mut::<u8>(),
                        Some(window.clone()),
                        &queues,
                    )
                },
                status
            );
            if let Some(value) = sample {
                assert_eq!(output, self::timestamp(value, SAMPLE_TIME_VALID));
            }
            if mock.calls == 1 {
                assert_eq!(stats(&queues).first_error_status, None);
                assert_eq!(stats(&queues).last_error_status, None);
            }
        }
        let report = stats(&queues);
        assert_eq!(mock.calls, 5);
        assert_eq!(report.calls, 5);
        assert_eq!(report.status_errors, 2);
        assert_eq!(report.first_error_status, Some(-50));
        assert_eq!(report.last_error_status, Some(-66748));
        assert_eq!(report.last_status, 0);
        assert_eq!(report.sample_time_calls, 3);
        assert_eq!(report.invalid_sample_time_calls, 0);
        assert_eq!(report.first_sample_time, Some(10.0));
        assert_eq!(report.last_sample_time, Some(30.0));
    }
    #[test]
    fn finite_samples_and_regressions_are_scoped_to_the_queue_epoch() {
        let mut mock = Mock::default();
        let q = (&mut mock as *mut Mock<'_>).cast();
        let queues = queues(q);
        let window = Arc::new(Window::new(1));
        let mut output = [0u8; 64];
        for value in [10.0, 20.0, 5.0, f64::NAN, f64::INFINITY] {
            mock.timestamp = Some(timestamp(value, SAMPLE_TIME_VALID));
            unsafe {
                call(
                    q,
                    std::ptr::null_mut(),
                    output.as_mut_ptr().cast(),
                    std::ptr::null_mut(),
                    Some(window.clone()),
                    &queues,
                )
            };
        }
        let report = stats(&queues);
        assert_eq!(report.calls, 5);
        assert_eq!(report.sample_time_calls, 3);
        assert_eq!(report.invalid_sample_time_calls, 2);
        assert_eq!(report.sample_time_regressions, 1);
        assert_eq!(report.first_sample_time, Some(10.0));
        assert_eq!(report.last_sample_time, Some(5.0));
        assert_eq!(report.minimum_sample_time, Some(5.0));
        assert_eq!(report.maximum_sample_time, Some(20.0));
    }
    #[test]
    fn missing_locks_untracked_queues_and_reuse_are_reported_without_registration() {
        let mut mock = Mock::default();
        let q = (&mut mock as *mut Mock<'_>).cast();
        let queues = queues(q);
        let window = Arc::new(Window::new(1));
        let held = queues.lock().unwrap();
        unsafe {
            call(
                q,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                Some(window.clone()),
                &queues,
            )
        };
        drop(held);
        assert_eq!(window.lock_misses.load(Ordering::Relaxed), 1);
        assert_eq!(stats(&queues).calls, 0);
        queues.lock().unwrap().live.clear();
        unsafe {
            call(
                q,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                Some(window.clone()),
                &queues,
            )
        };
        assert_eq!(window.untracked_calls.load(Ordering::Relaxed), 1);
        assert!(queues.lock().unwrap().live.is_empty());

        let reused = Arc::new(self::queues(q));
        let during_reused = reused.clone();
        mock.during = Some(Box::new(move || {
            // Acquiring this lock inside the original also proves that the
            // observer released its pre-call registry lock before forwarding.
            during_reused.try_lock().unwrap().live[0].epoch += 1;
        }));
        unsafe {
            call(
                q,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                Some(window.clone()),
                &reused,
            )
        };
        assert_eq!(stats(&reused).calls, 0);
        assert_eq!(window.epoch_misses.load(Ordering::Relaxed), 1);
        let report = snapshot(&window, None);
        assert_eq!(report.observer_calls, 3);
        assert_eq!(report.observer_lock_misses, 1);
        assert_eq!(report.observer_untracked_calls, 1);
        assert_eq!(report.observer_epoch_misses, 1);
    }
    #[test]
    fn deactivation_during_original_excludes_old_generation_outputs() {
        let old = Arc::new(Window::new(9));
        let fresh = Arc::new(Window::new(9));
        assert_ne!(old.generation, fresh.generation);
        let mut mock = Mock::default();
        let q = (&mut mock as *mut Mock<'_>).cast();
        let queues = queues(q);
        mock.during = Some(Box::new(|| old.active.store(false, Ordering::Release)));
        // Successful output is intentionally unreadable: deactivation must be
        // checked before touching it, even when the queue epoch is unchanged.
        unsafe {
            call(
                q,
                std::ptr::null_mut(),
                std::ptr::dangling_mut::<u8>().cast(),
                std::ptr::null_mut(),
                Some(old.clone()),
                &queues,
            )
        };
        assert_eq!(stats(&queues).calls, 0);
        assert_eq!(snapshot(&old, None).observer_calls, 1);
        let report = snapshot(&fresh, None);
        assert_eq!(report.observer_calls, 0);
        assert!(report.enabled);
        assert!(!report.caller_attribution_verified);
    }
    // Any test of the process-global lifecycle must hold this gate; other
    // clock tests exclusively use local windows and local queue registries.
    static LIFECYCLE_TEST: Mutex<()> = Mutex::new(());
    #[test]
    fn disabled_reporting_and_new_window_reset_all_global_counters() {
        let _serial = LIFECYCLE_TEST.lock().unwrap();
        configure(false, 1);
        assert!(report(None).is_none());
        configure(true, 1);
        let old = current_window().unwrap();
        old.calls.store(10, Ordering::Relaxed);
        old.lock_misses.store(2, Ordering::Relaxed);
        old.untracked_calls.store(3, Ordering::Relaxed);
        old.epoch_misses.store(4, Ordering::Relaxed);
        assert_eq!(report(None).unwrap().observer_calls, 10);
        // Even repeating a nonce starts a distinct observation generation.
        configure(true, 1);
        assert!(!old.active.load(Ordering::Acquire));
        let fresh = current_window().unwrap();
        assert_ne!(old.generation, fresh.generation);
        let fresh_report = report(None).unwrap();
        assert!(fresh_report.enabled);
        assert_eq!(fresh_report.calls, 0);
        assert_eq!(fresh_report.observer_calls, 0);
        assert_eq!(fresh_report.observer_lock_misses, 0);
        assert_eq!(fresh_report.observer_untracked_calls, 0);
        assert_eq!(fresh_report.observer_epoch_misses, 0);
        assert!(!fresh_report.caller_attribution_verified);
        disable();
        assert!(!fresh.active.load(Ordering::Acquire));
        assert!(report(None).is_none());
        configure(false, 2);
        assert!(current_window().is_none());
    }
}
