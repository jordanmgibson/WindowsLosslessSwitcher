//! Opt-in passive format/callback diagnostic. Never dereferences sample buffers,
//! changes frame counts/flags or invokes GetSourceAudio. Contexts have process
//! lifetime so even failed disposal cannot leave a dangling callback pointer.
use super::Asbd;
use apple_wrapper_probe::bridge_protocol::TapReport;
use std::{
    ffi::c_void,
    sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
};
use windows::{
    Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress},
    core::{PCSTR, w},
};
type Callback = unsafe extern "system" fn(
    *mut c_void,
    *mut c_void,
    u32,
    *mut c_void,
    *mut u32,
    *mut u32,
    *mut c_void,
);
type New = unsafe extern "system" fn(
    *mut c_void,
    Callback,
    *mut c_void,
    u32,
    *mut u32,
    *mut Asbd,
    *mut *mut c_void,
) -> i32;
type Dispose = unsafe extern "system" fn(*mut c_void) -> i32;
struct Counters {
    calls: AtomicU64,
    frames: AtomicU64,
    buffers: AtomicU64,
    channels: AtomicU64,
    min_bytes: AtomicU64,
}
#[repr(C)]
struct Buffer {
    channels: u32,
    bytes: u32,
    _data: *mut c_void,
}
#[repr(C)]
struct BufferList {
    count: u32,
    first: Buffer,
}
static COUNTERS: [Counters; 64] = [const {
    Counters {
        calls: AtomicU64::new(0),
        frames: AtomicU64::new(0),
        buffers: AtomicU64::new(0),
        channels: AtomicU64::new(0),
        min_bytes: AtomicU64::new(0),
    }
}; 64];
static NEXT: AtomicUsize = AtomicUsize::new(0);
static ENABLED: AtomicBool = AtomicBool::new(false);
static NEW: AtomicUsize = AtomicUsize::new(0);
static DISPOSE: AtomicUsize = AtomicUsize::new(0);
unsafe extern "system" fn callback(
    context: *mut c_void,
    _tap: *mut c_void,
    frames: u32,
    _time: *mut c_void,
    _flags: *mut u32,
    _out_frames: *mut u32,
    data: *mut c_void,
) {
    // context points to an immutable static slot. No allocation, locks, I/O,
    // user-code calls or audio-buffer access occurs on Apple's render thread.
    if !context.is_null() {
        let c = unsafe { &*context.cast::<Counters>() };
        c.calls.fetch_add(1, Ordering::Relaxed);
        c.frames.fetch_add(u64::from(frames), Ordering::Relaxed);
        if !data.is_null() {
            let list = data.cast::<BufferList>();
            let count = unsafe { (*list).count };
            if (1..=8).contains(&count) {
                let buffers = unsafe { std::ptr::addr_of!((*list).first) };
                let mut channels = 0u64;
                let mut minimum = u64::MAX;
                for i in 0..count as usize {
                    let b = unsafe { &*buffers.add(i) };
                    channels += u64::from(b.channels);
                    minimum = minimum.min(u64::from(b.bytes));
                }
                c.buffers.store(u64::from(count), Ordering::Relaxed);
                c.channels.store(channels, Ordering::Relaxed);
                c.min_bytes.store(minimum, Ordering::Relaxed);
            }
        }
    }
}
pub(super) fn enable() -> Result<(), u32> {
    unsafe {
        let module = GetModuleHandleW(w!("CoreAudioToolbox.dll")).map_err(|_| 207u32)?;
        let new = GetProcAddress(module, PCSTR(c"AudioQueueProcessingTapNew".as_ptr().cast()))
            .ok_or(207u32)?;
        let dispose = GetProcAddress(
            module,
            PCSTR(c"AudioQueueProcessingTapDispose".as_ptr().cast()),
        )
        .ok_or(207u32)?;
        NEW.store(new as *const () as usize, Ordering::Release);
        DISPOSE.store(dispose as *const () as usize, Ordering::Release);
    }
    ENABLED.store(true, Ordering::Release);
    Ok(())
}
pub(super) fn disable() {
    ENABLED.store(false, Ordering::Release);
}
pub(super) struct Probe {
    pointer: usize,
    slot: Option<usize>,
    report: TapReport,
}
impl Probe {
    pub(super) fn create(queue: *mut c_void) -> Option<Self> {
        if !ENABLED.load(Ordering::Acquire) {
            return None;
        }
        let mut report = TapReport {
            active: false,
            creation_status: -90001,
            hz: 0.0,
            codec: 0,
            flags: 0,
            channels: 0,
            bits: 0,
            bytes_frame: 0,
            max_frames: 0,
            callbacks: 0,
            requested_frames: 0,
            last_buffer_count: 0,
            last_channel_sum: 0,
            last_min_buffer_bytes: 0,
        };
        let slot = NEXT.fetch_add(1, Ordering::AcqRel);
        if slot >= COUNTERS.len() {
            return Some(Self {
                pointer: 0,
                slot: None,
                report,
            });
        }
        let mut format = Asbd::default();
        let mut frames = 0;
        let mut pointer = std::ptr::null_mut();
        let new: New = unsafe { std::mem::transmute(NEW.load(Ordering::Acquire)) };
        // PreEffects (1) + Siphon (4). The latter must not call GetSourceAudio
        // or mutate any audio buffer/count/flags supplied to its callback.
        report.creation_status = unsafe {
            new(
                queue,
                callback,
                (&COUNTERS[slot] as *const Counters).cast_mut().cast(),
                5,
                &mut frames,
                &mut format,
                &mut pointer,
            )
        };
        report.hz = if format.rate.is_finite() {
            format.rate
        } else {
            0.0
        };
        report.codec = format.codec;
        report.flags = format.flags;
        report.channels = format.channels;
        report.bits = format.bits;
        report.bytes_frame = format.bytes_frame;
        report.max_frames = frames;
        if report.creation_status == 0 && pointer.is_null() {
            report.creation_status = -90002;
        }
        Some(Self {
            pointer: if report.creation_status == 0 {
                pointer as usize
            } else {
                0
            },
            slot: Some(slot),
            report,
        })
    }
    pub(super) fn report(&self) -> TapReport {
        let mut report = self.report.clone();
        report.active = self.pointer != 0 && self.report.creation_status == 0;
        if let Some(slot) = self.slot {
            report.callbacks = COUNTERS[slot].calls.load(Ordering::Relaxed);
            report.requested_frames = COUNTERS[slot].frames.load(Ordering::Relaxed);
            report.last_buffer_count = COUNTERS[slot].buffers.load(Ordering::Relaxed);
            report.last_channel_sum = COUNTERS[slot].channels.load(Ordering::Relaxed);
            report.last_min_buffer_bytes = COUNTERS[slot].min_bytes.load(Ordering::Relaxed);
        }
        report
    }
    pub(super) fn dispose(&mut self) -> bool {
        if self.pointer == 0 {
            return true;
        }
        let dispose: Dispose = unsafe { std::mem::transmute(DISPOSE.load(Ordering::Acquire)) };
        if unsafe { dispose(self.pointer as *mut c_void) } == 0 {
            self.pointer = 0;
            true
        } else {
            false
        }
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn siphon_callback_only_updates_control_counters() {
        let counters = Counters {
            calls: AtomicU64::new(0),
            frames: AtomicU64::new(0),
            buffers: AtomicU64::new(0),
            channels: AtomicU64::new(0),
            min_bytes: AtomicU64::new(0),
        };
        let mut flags = 0x105;
        let mut out_frames = 7;
        unsafe {
            callback(
                (&counters as *const Counters).cast_mut().cast(),
                std::ptr::null_mut(),
                64,
                std::ptr::null_mut(),
                &mut flags,
                &mut out_frames,
                std::ptr::null_mut(),
            );
        }
        assert_eq!(flags, 0x105);
        assert_eq!(out_frames, 7);
        assert_eq!(counters.calls.load(Ordering::Relaxed), 1);
        assert_eq!(counters.frames.load(Ordering::Relaxed), 64);
        assert_eq!(std::mem::size_of::<Asbd>(), 40);
        assert_eq!(std::mem::offset_of!(BufferList, first), 8);
        let mut list = BufferList {
            count: 1,
            first: Buffer {
                channels: 2,
                bytes: 512,
                _data: std::ptr::null_mut(),
            },
        };
        unsafe {
            callback(
                (&counters as *const Counters).cast_mut().cast(),
                std::ptr::null_mut(),
                64,
                std::ptr::null_mut(),
                &mut flags,
                &mut out_frames,
                (&mut list as *mut BufferList).cast(),
            );
        }
        assert_eq!(counters.buffers.load(Ordering::Relaxed), 1);
        assert_eq!(counters.channels.load(Ordering::Relaxed), 2);
        assert_eq!(counters.min_bytes.load(Ordering::Relaxed), 512);
        assert_eq!(list.first.bytes, 512);
        assert!(list.first._data.is_null());
        assert_eq!(flags, 0x105);
        assert_eq!(out_frames, 7);
    }
}
