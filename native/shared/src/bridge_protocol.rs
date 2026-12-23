//! Metadata-only, versioned IPC. Contains no audio payload, credentials, titles,
//! catalog guesses or output-device rate measurements.
use serde::{Deserialize, Serialize};
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering, fence};
pub const VERSION: u32 = 13;
pub const LEASE_MS: u64 = 15_000;
pub const MAX_AGE_MS: u64 = 1500;
/// Longest the observer delays one AudioQueueStart while the controller sets the
/// output to the starting song's rate. When it runs out, playback starts unchanged.
pub const BOUNDARY_HOLD_MAX_MS: u64 = 500;

#[link(name = "kernel32")]
unsafe extern "system" {
    fn QueryPerformanceCounter(value: *mut i64) -> i32;
    fn QueryPerformanceFrequency(value: *mut i64) -> i32;
}

/// Microseconds on the system performance counter, which every process on
/// this machine shares, or 0 if it cannot be read. Used only to time hold
/// steps across the observer and the controller; never drives playback.
pub fn qpc_us() -> u64 {
    let (mut counter, mut frequency) = (0i64, 0i64);
    if unsafe { QueryPerformanceFrequency(&mut frequency) } == 0
        || frequency <= 0
        || unsafe { QueryPerformanceCounter(&mut counter) } == 0
        || counter < 0
    {
        return 0;
    }
    u64::try_from(i128::from(counter) * 1_000_000 / i128::from(frequency)).unwrap_or(0)
}

pub fn encoded_source_codec(codec: u32) -> bool {
    [*b"qlac", *b"alac", *b"aac ", *b"aach", *b"aacp", *b".mp3"]
        .into_iter()
        .any(|name| u32::from_be_bytes(name) == codec)
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct StartConfig {
    pub version: u32,
    pub controller_pid: u32,
    pub nonce: u64,
    pub state_path: [u16; 512],
    pub lease_path: [u16; 512],
    pub probe_tap: u32,
    pub probe_clock: u32,
    pub probe_library_result: u32,
    pub probe_library_fetch: u32,
    pub probe_precision: u32,
    pub observe_precision: u32,
    /// 1: hold a starting queue whose rate differs from the matched output.
    pub boundary_hold: u32,
    /// Must be 0. Keeps the handle fields below 8-byte aligned.
    pub shared_reserved: u32,
    /// Handle values in the Apple agent's own handle table, duplicated there by
    /// the controller for this one start (all 0: file protocol only). The
    /// observer owns them once `apple_source_start` returns 0.
    pub shared_section: u64,
    pub hold_event: u64,
    pub controller_process: u64,
}
/// A handle value another process duplicated into ours: a multiple of 4 that
/// fits the 32-bit range Windows uses for handle values.
fn plausible_handle(value: u64) -> bool {
    value.is_multiple_of(4) && value <= u64::from(u32::MAX)
}
/// The three channel handles are all present or all absent, only for a session
/// that holds starts, and each one looks like a handle value.
fn valid_shared_handles(config: &StartConfig) -> bool {
    let handles = [
        config.shared_section,
        config.hold_event,
        config.controller_process,
    ];
    let present = handles.iter().filter(|value| **value != 0).count();
    config.shared_reserved == 0
        && (present == 0 || (present == 3 && config.boundary_hold == 1))
        && handles.into_iter().all(plausible_handle)
}
pub fn valid_start_config(config: &StartConfig) -> bool {
    config.version == VERSION
        && valid_shared_handles(config)
        && config.observe_precision <= 1
        && config.boundary_hold <= 1
        && !(config.boundary_hold == 1
            && (config.probe_tap != 0
                || config.probe_clock != 0
                || config.probe_library_fetch != 0
                || config.probe_library_result != 0
                || config.probe_precision != 0))
        && config.controller_pid != 0
        && config.nonce != 0
        && config.probe_tap <= 1
        && config.probe_clock <= 1
        && config.probe_library_fetch <= 1
        && config.probe_library_result <= 1
        && config.probe_precision <= 1
        && config.probe_library_fetch + config.probe_library_result + config.probe_precision <= 1
        && !(config.observe_precision == 1
            && (config.probe_tap != 0
                || config.probe_clock != 0
                || config.probe_library_fetch != 0
                || config.probe_library_result != 0
                || config.probe_precision != 0))
        && !((config.probe_library_fetch == 1
            || config.probe_library_result == 1
            || config.probe_precision == 1)
            && (config.probe_tap != 0 || config.probe_clock != 0))
}

/// Explicit, one-shot native mode feasibility request. No audio pointers or
/// arbitrary paths cross the boundary. It does not alter the startup ABI.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct OfflineModeRequest {
    pub version: u32,
    pub source_hz: u32,
    pub nonce: u64,
    pub queue_epoch: u64,
    pub deadline_tick: u64,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Lease {
    pub version: u32,
    pub nonce: u64,
    pub tick_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub boundary: Option<BoundaryLease>,
}

/// Controller to observer: the source rate the output is currently set for, and
/// the newest held queue the controller has finished with.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BoundaryLease {
    // All release fields identify one start, including restarts of the same queue.
    pub matched_source_hz: u32,
    pub released_epoch: u64,
    pub released_since_ms: u64,
    pub released_since_qpc_us: u64,
}

/// Observer to controller: the queue whose start is being held (epoch 0 when
/// none), plus counters. Timing is control metadata, not audio evidence.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BoundaryReport {
    pub held_epoch: u64,
    pub held_hz: u32,
    pub held_since_ms: u64,
    pub holds: u64,
    pub released: u64,
    pub timed_out: u64,
    pub skipped_busy: u64,
    pub last_hold_us: u64,
    pub max_hold_us: u64,
    /// Every `AudioQueueStart` the hook saw while holds were enabled, whether
    /// or not it needed a hold.
    pub starts: u64,
    /// Starts that could not be considered for a hold: the queue registry
    /// stayed busy, or the queue had no usable encoded rate.
    pub lookup_busy: u64,
    pub lookup_unknown: u64,
    /// Longest time a start spent finding its queue's rate.
    pub max_lookup_us: u64,
    /// Start timings saved for the next publication because the registry was
    /// busy when the start returned.
    pub start_records_deferred: u64,
    /// The newest start the hook saw (epoch 0 when none or unknown).
    pub last_start_epoch: u64,
    pub last_start_hz: u32,
    pub last_start_ms: u64,
    /// Performance-counter times (`qpc_us`, 0 when unknown) for timing each
    /// hold step: when the current hold began, and when the hold thread wrote
    /// this frame (0 in full publications).
    #[serde(default)]
    pub held_since_qpc_us: u64,
    #[serde(default)]
    pub published_qpc_us: u64,
    /// The newest finished hold and when the hook saw its release (0 when it
    /// timed out or none finished yet).
    #[serde(default)]
    pub last_hold_epoch: u64,
    #[serde(default)]
    pub last_release_seen_qpc_us: u64,
    /// For the newest finished hold (`last_hold_epoch`): when the hold
    /// thread finished first writing it, and when the observer first read its
    /// release from the lease (0 when unknown).
    #[serde(default)]
    pub hold_written_qpc_us: u64,
    #[serde(default)]
    pub lease_release_read_qpc_us: u64,
}

/// Whether a starting queue must wait for the output rate: only when the output
/// is known to serve a different supported source rate.
pub fn boundary_hold_needed(queue_hz: u32, matched_source_hz: u32) -> bool {
    matched_source_hz != 0
        && crate::matching::RATES.contains(&queue_hz)
        && queue_hz != matched_source_hz
}

// Shared-memory boundary channel (protocol 13).
//
// The controller creates one unnamed 4 KiB section and one unnamed event per
// boundary-hold session and duplicates their handles into the Apple agent.
// Each block below has a single writer and is read through a seqlock, so a
// reader never acts on a half-written block. Every field is an atomic, which
// keeps cross-process access free of undefined behaviour. The files keep every
// other role, and remain the whole protocol when the channel is unavailable.

pub const SHARED_MAGIC: u64 = u64::from_le_bytes(*b"AWHOLD01");
pub const SHARED_LAYOUT: u32 = 13;
pub const SHARED_SECTION_BYTES: usize = 4096;
/// How many times a reader retries a block that is being written.
pub const SEQ_READ_TRIES: u32 = 8;
pub const OBSERVER_NONE: u32 = 0;
pub const OBSERVER_SERVING: u32 = 1;
pub const OBSERVER_STOPPED: u32 = 2;

/// Written by the controller once, before any attach, except `withdrawn`
/// (controller only, 0 to 1, terminal) and the observer's heartbeat fields.
#[repr(C, align(64))]
pub struct SharedHeader {
    pub magic: AtomicU64,
    pub nonce: AtomicU64,
    pub layout: AtomicU32,
    /// `size_of::<SharedBoundary>()`.
    pub size: AtomicU32,
    pub controller_pid: AtomicU32,
    pub withdrawn: AtomicU32,
    /// The observer's heartbeat (`GetTickCount64`); 0 once it stopped.
    pub observer_tick_ms: AtomicU64,
    /// `OBSERVER_NONE`, `OBSERVER_SERVING` or `OBSERVER_STOPPED`.
    pub observer_state: AtomicU32,
    pub _r: [AtomicU32; 5],
}

/// Controller to observer, the shared-memory form of `BoundaryLease`. The
/// controller is its only writer.
#[repr(C, align(64))]
pub struct SharedLease {
    pub seq: AtomicU64,
    /// 0 once withdrawn.
    pub tick_ms: AtomicU64,
    pub released_epoch: AtomicU64,
    /// The agent this release applies to.
    pub agent_created: AtomicU64,
    pub matched_source_hz: AtomicU32,
    pub agent_pid: AtomicU32,
    pub released_since_ms: AtomicU64,
    pub released_since_qpc_us: AtomicU64,
    pub _r: [AtomicU64; 1],
}

/// Observer to controller: the agent's identity and its `BoundaryReport`,
/// inside one seqlock. The observer is its only writer.
#[repr(C, align(64))]
pub struct SharedHold {
    pub seq: AtomicU64,
    pub agent_created: AtomicU64,
    pub agent_pid: AtomicU32,
    pub held_hz: AtomicU32,
    pub last_start_hz: AtomicU32,
    pub _pad: AtomicU32,
    /// The `BoundaryReport` u64 fields in declaration order (`report_words`).
    pub words: [AtomicU64; REPORT_WORDS],
}

#[repr(C)]
pub struct SharedBoundary {
    pub header: SharedHeader,
    pub lease: SharedLease,
    pub hold: SharedHold,
}

/// How many u64 fields a `BoundaryReport` has.
pub const REPORT_WORDS: usize = 21;

const _: () = {
    assert!(std::mem::size_of::<SharedHeader>() == 64);
    assert!(std::mem::offset_of!(SharedBoundary, lease) == 64);
    assert!(std::mem::offset_of!(SharedBoundary, hold) == 128);
    assert!(
        std::mem::offset_of!(SharedBoundary, hold) + std::mem::offset_of!(SharedHold, words) == 160
    );
    assert!(std::mem::size_of::<SharedBoundary>() == 384);
    assert!(std::mem::size_of::<SharedBoundary>() <= SHARED_SECTION_BYTES);
};

/// Write one block as its only writer. An odd `seq` marks a write in progress;
/// a seq a dead writer left odd is recovered by the next write.
pub fn seq_write(seq: &AtomicU64, write: impl FnOnce()) {
    let odd = seq.load(Ordering::Relaxed) | 1;
    seq.store(odd, Ordering::Relaxed);
    fence(Ordering::Release);
    write();
    seq.store(odd.wrapping_add(1), Ordering::Release);
}

/// Read one block, retrying up to `SEQ_READ_TRIES` times while it is being
/// written. `None` means it stayed busy, never that it is empty.
pub fn seq_read<T>(seq: &AtomicU64, read: impl Fn() -> T) -> Option<T> {
    for _ in 0..SEQ_READ_TRIES {
        let before = seq.load(Ordering::Acquire);
        if before & 1 == 0 {
            let value = read();
            fence(Ordering::Acquire);
            if seq.load(Ordering::Relaxed) == before {
                return Some(value);
            }
        }
        std::hint::spin_loop();
    }
    None
}

/// A report's u64 fields in declaration order.
fn report_words(r: &BoundaryReport) -> [u64; REPORT_WORDS] {
    [
        r.held_epoch,
        r.held_since_ms,
        r.holds,
        r.released,
        r.timed_out,
        r.skipped_busy,
        r.last_hold_us,
        r.max_hold_us,
        r.starts,
        r.lookup_busy,
        r.lookup_unknown,
        r.max_lookup_us,
        r.start_records_deferred,
        r.last_start_epoch,
        r.last_start_ms,
        r.held_since_qpc_us,
        r.published_qpc_us,
        r.last_hold_epoch,
        r.last_release_seen_qpc_us,
        r.hold_written_qpc_us,
        r.lease_release_read_qpc_us,
    ]
}

/// The inverse of `report_words`, plus the two u32 fields.
fn report_from_words(w: [u64; REPORT_WORDS], held_hz: u32, last_start_hz: u32) -> BoundaryReport {
    BoundaryReport {
        held_epoch: w[0],
        held_hz,
        held_since_ms: w[1],
        holds: w[2],
        released: w[3],
        timed_out: w[4],
        skipped_busy: w[5],
        last_hold_us: w[6],
        max_hold_us: w[7],
        starts: w[8],
        lookup_busy: w[9],
        lookup_unknown: w[10],
        max_lookup_us: w[11],
        start_records_deferred: w[12],
        last_start_epoch: w[13],
        last_start_hz,
        last_start_ms: w[14],
        held_since_qpc_us: w[15],
        published_qpc_us: w[16],
        last_hold_epoch: w[17],
        last_release_seen_qpc_us: w[18],
        hold_written_qpc_us: w[19],
        lease_release_read_qpc_us: w[20],
    }
}

impl SharedHold {
    /// Publish `report` for the agent `(pid, created)`. Only writer: the
    /// observer.
    pub fn store(&self, report: &BoundaryReport, pid: u32, created: u64) {
        let words = report_words(report);
        seq_write(&self.seq, || {
            self.agent_created.store(created, Ordering::Relaxed);
            self.agent_pid.store(pid, Ordering::Relaxed);
            self.held_hz.store(report.held_hz, Ordering::Relaxed);
            self.last_start_hz
                .store(report.last_start_hz, Ordering::Relaxed);
            for (slot, value) in self.words.iter().zip(words) {
                slot.store(value, Ordering::Relaxed);
            }
        });
    }

    /// `(agent_pid, agent_created, report)`, or `None` while it stays busy.
    pub fn load(&self) -> Option<(u32, u64, BoundaryReport)> {
        seq_read(&self.seq, || {
            let words = std::array::from_fn(|i| self.words[i].load(Ordering::Relaxed));
            (
                self.agent_pid.load(Ordering::Relaxed),
                self.agent_created.load(Ordering::Relaxed),
                report_from_words(
                    words,
                    self.held_hz.load(Ordering::Relaxed),
                    self.last_start_hz.load(Ordering::Relaxed),
                ),
            )
        })
    }
}

/// One consistent reading of the shared lease.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct LeaseWords {
    pub tick_ms: u64,
    pub released_epoch: u64,
    pub released_since_ms: u64,
    pub released_since_qpc_us: u64,
    pub matched_source_hz: u32,
    pub agent_pid: u32,
    pub agent_created: u64,
}

impl SharedLease {
    /// Publish `words`. Only writer: the controller, under its lease lock.
    pub fn store(&self, words: LeaseWords) {
        seq_write(&self.seq, || {
            self.tick_ms.store(words.tick_ms, Ordering::Relaxed);
            self.released_epoch
                .store(words.released_epoch, Ordering::Relaxed);
            self.released_since_ms
                .store(words.released_since_ms, Ordering::Relaxed);
            self.released_since_qpc_us
                .store(words.released_since_qpc_us, Ordering::Relaxed);
            self.agent_created
                .store(words.agent_created, Ordering::Relaxed);
            self.matched_source_hz
                .store(words.matched_source_hz, Ordering::Relaxed);
            self.agent_pid.store(words.agent_pid, Ordering::Relaxed);
        });
    }

    pub fn load(&self) -> Option<LeaseWords> {
        seq_read(&self.seq, || LeaseWords {
            tick_ms: self.tick_ms.load(Ordering::Relaxed),
            released_epoch: self.released_epoch.load(Ordering::Relaxed),
            released_since_ms: self.released_since_ms.load(Ordering::Relaxed),
            released_since_qpc_us: self.released_since_qpc_us.load(Ordering::Relaxed),
            matched_source_hz: self.matched_source_hz.load(Ordering::Relaxed),
            agent_pid: self.agent_pid.load(Ordering::Relaxed),
            agent_created: self.agent_created.load(Ordering::Relaxed),
        })
    }
}

impl SharedBoundary {
    /// A zeroed block on the heap, for tests and for in-process checks.
    pub fn boxed() -> Box<Self> {
        // SAFETY: every field is an integer atomic, for which all-zero bytes
        // are a valid value.
        Box::new(unsafe { std::mem::zeroed() })
    }

    /// The controller's one-time header write, before any attach.
    pub fn init_header(&self, nonce: u64, controller_pid: u32) {
        let h = &self.header;
        h.nonce.store(nonce, Ordering::Relaxed);
        h.layout.store(SHARED_LAYOUT, Ordering::Relaxed);
        h.size
            .store(std::mem::size_of::<Self>() as u32, Ordering::Relaxed);
        h.controller_pid.store(controller_pid, Ordering::Relaxed);
        h.magic.store(SHARED_MAGIC, Ordering::Release);
    }

    /// Whether the header is the one the controller `controller_pid` wrote
    /// for the session `nonce`.
    pub fn header_matches(&self, nonce: u64, controller_pid: u32) -> bool {
        let h = &self.header;
        h.magic.load(Ordering::Acquire) == SHARED_MAGIC
            && h.layout.load(Ordering::Acquire) == SHARED_LAYOUT
            && h.size.load(Ordering::Acquire) as usize == std::mem::size_of::<Self>()
            && h.nonce.load(Ordering::Acquire) == nonce
            && h.controller_pid.load(Ordering::Acquire) == controller_pid
    }
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Frame {
    pub version: u32,
    pub nonce: u64,
    pub agent_pid: u32,
    pub agent_created: u64,
    pub tick_ms: u64,
    pub active_queues: u32,
    pub source_hz: Option<u32>,
    #[serde(default)]
    pub encoded_format: Option<EncodedQueueFormat>,
    pub codec: u32,
    pub queue_epoch: u64,
    pub status: String,
    #[serde(default)]
    pub timing: Option<QueueTiming>,
    #[serde(default)]
    pub tap: Option<TapReport>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub library_fetch: Option<crate::library_query_request::LibraryFetchReport>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub library_result: Option<crate::library_result_observation::LibraryResultReport>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub precision: Option<crate::precision_observation::PrecisionReport>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auxiliary_precision: Option<crate::precision_observation::PrecisionReport>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub boundary: Option<BoundaryReport>,
}

/// Raw native encoded-queue description, never a decoded integer PCM contract.
/// Compressed bits_per_channel may be zero; flags are codec-specific. In
/// particular qlac flags and float32 tap widths do not establish source depth.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EncodedQueueFormat {
    pub hz: u32,
    pub codec: u32,
    pub flags: u32,
    pub bytes_per_packet: u32,
    pub frames_per_packet: u32,
    pub bytes_per_frame: u32,
    pub channels: u32,
    pub bits_per_channel: u32,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TapReport {
    #[serde(default)]
    pub active: bool,
    pub creation_status: i32,
    pub hz: f64,
    pub codec: u32,
    pub flags: u32,
    pub channels: u32,
    pub bits: u32,
    pub bytes_frame: u32,
    pub max_frames: u32,
    pub callbacks: u64,
    pub requested_frames: u64,
    #[serde(default)]
    pub last_buffer_count: u64,
    #[serde(default)]
    pub last_channel_sum: u64,
    #[serde(default)]
    pub last_min_buffer_bytes: u64,
}

/// Control-call timestamps only. First-running observation is an upper bound,
/// not a PCM delivery timestamp or a measurement of audible gaplessness.
#[derive(Clone, Copy, Default, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct QueueTiming {
    #[serde(default)]
    pub clock: Option<QueueClockReport>,
    #[serde(default)]
    pub creation: Option<QueueCreation>,
    #[serde(default)]
    pub create_input_hz: u32,
    #[serde(default)]
    pub create_input_codec: u32,
    pub create_enter_ms: u64,
    pub create_exit_ms: u64,
    pub start_enter_ms: u64,
    pub start_exit_ms: u64,
    pub first_enqueue_ms: u64,
    pub first_running_observed_ms: u64,
}

/// Aggregate control-API observations only. These calls occur in the Apple
/// agent process; the calling producer/component is not identified. Missing
/// or dropped observations cannot establish that the API was never called.
#[derive(Clone, Copy, Default, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct QueueClockReport {
    pub enabled: bool,
    pub calls: u64,
    pub status_errors: u64,
    pub timeline_calls: u64,
    pub timestamp_output_calls: u64,
    pub discontinuity_output_calls: u64,
    pub sample_time_calls: u64,
    pub invalid_sample_time_calls: u64,
    pub sample_time_regressions: u64,
    pub last_status: i32,
    pub first_error_status: Option<i32>,
    pub last_error_status: Option<i32>,
    pub last_flags: Option<u32>,
    pub first_sample_time: Option<f64>,
    pub last_sample_time: Option<f64>,
    pub minimum_sample_time: Option<f64>,
    pub maximum_sample_time: Option<f64>,
    /// Minimum/maximum observed call-entry ticks, independent of completion order.
    pub first_call_ms: u64,
    pub last_call_ms: u64,
    pub max_call_duration_ms: u64,
    pub observer_calls: u64,
    pub observer_lock_misses: u64,
    pub observer_untracked_calls: u64,
    pub observer_epoch_misses: u64,
    pub caller_attribution_verified: bool,
}

/// Native queue setup metadata only. No callback, context, run-loop or audio
/// pointers are published. Unknown setup remains None after a late attachment.
#[derive(Clone, Copy, Default, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct QueueCreation {
    #[serde(default)]
    pub input_format: Option<EncodedQueueFormat>,
    pub callback_supplied: bool,
    pub callback_user_data_supplied: bool,
    pub explicit_callback_run_loop: bool,
    pub callback_mode_supplied: bool,
    pub queue_flags: u32,
    pub input_format_flags: u32,
    pub input_frames_per_packet: u32,
    pub input_bytes_per_packet: u32,
    pub input_channels: u32,
}

pub fn checked_rate(frame: &Frame, nonce: u64, now: u64) -> Result<u32, &'static str> {
    if frame.version != VERSION || frame.nonce != nonce {
        return Err("background_protocol_mismatch");
    }
    if frame.tick_ms > now || now - frame.tick_ms > MAX_AGE_MS {
        return Err("background_source_stale");
    }
    if frame.library_fetch.is_some() || frame.library_result.is_some() || frame.precision.is_some()
    {
        return Err("library_request_probe_is_not_audio_source");
    }
    if frame
        .auxiliary_precision
        .as_ref()
        .is_some_and(|report| !report.metadata_scope_only())
    {
        return Err("auxiliary_precision_scope_invalid");
    }
    if frame.status != "running" || frame.active_queues != 1 {
        return Err("no_unique_active_audio_queue");
    }
    if !encoded_source_codec(frame.codec) || frame.queue_epoch == 0 {
        return Err("background_source_unverified_codec");
    }
    let rate = frame.source_hz.ok_or("background_source_rate_unknown")?;
    if let Some(timing) = &frame.timing
        && timing.create_input_hz != 0
        && (timing.create_input_hz != rate || timing.create_input_codec != frame.codec)
    {
        return Err("background_source_format_conflict");
    }
    if !crate::matching::RATES.contains(&rate) {
        return Err("background_source_rate_unsupported");
    }
    if let Some(format) = frame.encoded_format {
        if format.hz != rate
            || format.codec != frame.codec
            || !encoded_source_codec(format.codec)
            || !(1..=32).contains(&format.channels)
        {
            return Err("background_source_encoded_format_invalid");
        }
        if let Some(created) = frame
            .timing
            .as_ref()
            .and_then(|timing| timing.creation)
            .and_then(|creation| creation.input_format)
            && created != format
        {
            return Err("background_source_encoded_format_conflict");
        }
    }
    Ok(rate)
}

/// Validate scope and consistency of raw metadata. The caller must independently
/// establish that expected_pid/expected_created identify the current agent.
/// Success is not integer-precision, source-authentication or PCM preservation
/// proof and must not be converted directly into a trusted output format.
pub fn checked_encoded_format(
    frame: &Frame,
    nonce: u64,
    now: u64,
    expected_pid: u32,
    expected_created: u64,
) -> Result<EncodedQueueFormat, &'static str> {
    checked_rate(frame, nonce, now)?;
    if expected_pid == 0
        || expected_created == 0
        || frame.agent_pid != expected_pid
        || frame.agent_created != expected_created
    {
        return Err("background_source_agent_binding_mismatch");
    }
    frame
        .encoded_format
        .ok_or("background_source_encoded_format_unknown")
}

pub fn write_atomic(path: &std::path::Path, value: &impl Serialize) -> std::io::Result<()> {
    use std::io::Write;
    let mut temporary = path.as_os_str().to_os_string();
    temporary.push(".pending");
    let temporary = std::path::PathBuf::from(temporary);
    let mut file = std::fs::File::create(&temporary)?;
    serde_json::to_writer(&mut file, value)?;
    file.flush()?;
    drop(file);
    std::fs::rename(temporary, path)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn explicit_library_probe_bit_is_exclusive_and_old_live_protocols_are_refused() {
        let mut config = StartConfig {
            version: VERSION,
            controller_pid: 1,
            nonce: 7,
            state_path: [0; 512],
            lease_path: [0; 512],
            probe_tap: 0,
            probe_clock: 0,
            probe_library_result: 0,
            probe_library_fetch: 0,
            probe_precision: 0,
            observe_precision: 0,
            boundary_hold: 0,
            shared_reserved: 0,
            shared_section: 0,
            hold_event: 0,
            controller_process: 0,
        };
        assert!(valid_start_config(&config));
        config.observe_precision = 1;
        assert!(valid_start_config(&config));
        config.observe_precision = 2;
        assert!(!valid_start_config(&config));
        config.observe_precision = 0;
        config.probe_library_fetch = 1;
        assert!(valid_start_config(&config));
        config.observe_precision = 1;
        assert!(!valid_start_config(&config));
        config.observe_precision = 0;
        config.probe_tap = 1;
        assert!(!valid_start_config(&config));
        config.probe_tap = 0;
        config.probe_clock = 1;
        assert!(!valid_start_config(&config));
        config.probe_clock = 0;
        config.probe_library_fetch = 2;
        assert!(!valid_start_config(&config));
        config.probe_library_fetch = 1;
        config.probe_library_result = 1;
        assert!(!valid_start_config(&config));
        config.probe_library_result = 0;
        config.probe_library_fetch = 0;
        config.probe_library_result = 1;
        assert!(valid_start_config(&config));
        config.probe_clock = 1;
        assert!(!valid_start_config(&config));
        config.probe_clock = 0;
        config.probe_library_result = 2;
        assert!(!valid_start_config(&config));
        config.probe_library_result = 1;
        config.probe_precision = 1;
        assert!(!valid_start_config(&config));
        config.probe_library_result = 0;
        assert!(valid_start_config(&config));
        config.probe_clock = 1;
        assert!(!valid_start_config(&config));
        config.probe_clock = 0;
        config.probe_precision = 2;
        assert!(!valid_start_config(&config));
        config.probe_precision = 1;
        for old_version in [6, 7, 8, 9, 10, 11] {
            config.version = old_version;
            assert!(!valid_start_config(&config));
        }
    }
    #[test]
    fn library_request_observation_never_supplies_audio_source_evidence() {
        let mut library_frame = frame();
        library_frame.library_fetch = Some(Default::default());
        assert_eq!(
            checked_rate(&library_frame, 7, 1100),
            Err("library_request_probe_is_not_audio_source")
        );
        let mut normal = frame();
        normal.codec = u32::from_be_bytes(*b"qlac");
        let value = serde_json::to_value(normal).unwrap();
        assert!(value.get("library_fetch").is_none());
        assert!(value.get("library_result").is_none());
        assert!(value.get("precision").is_none());
        assert!(value.get("auxiliary_precision").is_none());
        let mut result_frame = frame();
        result_frame.library_result = Some(Default::default());
        assert!(checked_rate(&result_frame, 7, 1100).is_err());
        let mut precision_frame = frame();
        precision_frame.precision = Some(Default::default());
        assert!(checked_rate(&precision_frame, 7, 1100).is_err());
    }
    #[test]
    fn native_mode_request_is_fixed_width_metadata() {
        assert_eq!(std::mem::size_of::<StartConfig>(), 2120);
        assert_eq!(std::mem::offset_of!(StartConfig, boundary_hold), 2088);
        assert_eq!(std::mem::offset_of!(StartConfig, shared_reserved), 2092);
        assert_eq!(std::mem::offset_of!(StartConfig, shared_section), 2096);
        assert_eq!(std::mem::offset_of!(StartConfig, hold_event), 2104);
        assert_eq!(std::mem::offset_of!(StartConfig, controller_process), 2112);
        assert_eq!(std::mem::offset_of!(StartConfig, probe_clock), 2068);
        assert_eq!(
            std::mem::offset_of!(StartConfig, probe_library_result),
            2072
        );
        assert_eq!(std::mem::offset_of!(StartConfig, probe_library_fetch), 2076);
        assert_eq!(std::mem::offset_of!(StartConfig, probe_precision), 2080);
        assert_eq!(std::mem::offset_of!(StartConfig, observe_precision), 2084);
        assert_eq!(std::mem::size_of::<OfflineModeRequest>(), 32);
        assert_eq!(std::mem::offset_of!(OfflineModeRequest, nonce), 8);
        assert_eq!(std::mem::offset_of!(OfflineModeRequest, deadline_tick), 24);
    }
    #[test]
    fn auxiliary_precision_cannot_supply_or_override_playing_source_format() {
        use crate::precision_observation::{AsbdShape, PrecisionReport, ShapeCount};
        let mut f = frame();
        f.auxiliary_precision = Some(PrecisionReport {
            asbd_shapes: vec![ShapeCount {
                shape: AsbdShape::classify(44100., u32::from_be_bytes(*b"qlac"), 1, 2, 16).unwrap(),
                count: 1,
            }],
            ..Default::default()
        });
        assert_eq!(checked_rate(&f, 7, 1100), Ok(96000));
        f.source_hz = None;
        assert!(checked_rate(&f, 7, 1100).is_err());
        f.source_hz = Some(96000);
        f.auxiliary_precision
            .as_mut()
            .unwrap()
            .source_precision_verified = true;
        assert_eq!(
            checked_rate(&f, 7, 1100),
            Err("auxiliary_precision_scope_invalid")
        );
        f.auxiliary_precision
            .as_mut()
            .unwrap()
            .source_precision_verified = false;
        f.active_queues = 2;
        assert!(checked_rate(&f, 7, 1100).is_err());
    }
    #[test]
    fn supplemental_mode_rejects_every_other_probe_flag() {
        let base = StartConfig {
            version: VERSION,
            controller_pid: 1,
            nonce: 7,
            state_path: [0; 512],
            lease_path: [0; 512],
            probe_tap: 0,
            probe_clock: 0,
            probe_library_result: 0,
            probe_library_fetch: 0,
            probe_precision: 0,
            observe_precision: 1,
            boundary_hold: 0,
            shared_reserved: 0,
            shared_section: 0,
            hold_event: 0,
            controller_process: 0,
        };
        assert!(valid_start_config(&base));
        for index in 0..5 {
            let mut config = base;
            match index {
                0 => config.probe_tap = 1,
                1 => config.probe_clock = 1,
                2 => config.probe_library_result = 1,
                3 => config.probe_library_fetch = 1,
                _ => config.probe_precision = 1,
            };
            assert!(!valid_start_config(&config));
        }
    }
    #[test]
    fn clock_metadata_cannot_supply_or_override_a_source_rate() {
        let mut f = frame();
        f.timing = Some(QueueTiming {
            clock: Some(QueueClockReport {
                enabled: true,
                calls: 1,
                last_sample_time: Some(96000.0),
                ..Default::default()
            }),
            ..Default::default()
        });
        assert_eq!(checked_rate(&f, 7, 1100), Ok(96000));
        f.codec = u32::from_be_bytes(*b"lpcm");
        assert!(checked_rate(&f, 7, 1100).is_err());
        f.codec = u32::from_be_bytes(*b"qlac");
        f.source_hz = None;
        assert!(checked_rate(&f, 7, 1100).is_err());
    }
    fn frame() -> Frame {
        Frame {
            version: VERSION,
            nonce: 7,
            agent_pid: 123,
            agent_created: 42,
            tick_ms: 1000,
            active_queues: 1,
            source_hz: Some(96000),
            encoded_format: None,
            codec: 0x716c6163,
            queue_epoch: 2,
            status: "running".into(),
            timing: None,
            tap: None,
            library_fetch: None,
            library_result: None,
            precision: None,
            auxiliary_precision: None,
            boundary: None,
        }
    }
    #[test]
    fn accepts_only_fresh_unique_decoder_evidence() {
        assert_eq!(checked_rate(&frame(), 7, 1100), Ok(96000));
        let mut f = frame();
        f.active_queues = 2;
        assert!(checked_rate(&f, 7, 1100).is_err());
        f.active_queues = 0;
        assert!(checked_rate(&f, 7, 1100).is_err());
    }
    #[test]
    fn rejects_stale_replayed_or_missing_data() {
        assert!(checked_rate(&frame(), 7, 2501).is_err());
        assert!(checked_rate(&frame(), 8, 1100).is_err());
        assert!(checked_rate(&frame(), 7, 999).is_err());
        let mut f = frame();
        f.source_hz = None;
        assert!(checked_rate(&f, 7, 1100).is_err());
        f.source_hz = Some(48000);
        f.status = "stopped".into();
        assert!(checked_rate(&f, 7, 1100).is_err());
    }
    #[test]
    fn rejects_output_pcm_and_unknown_queue_generation() {
        let mut f = frame();
        f.codec = u32::from_be_bytes(*b"lpcm");
        assert!(checked_rate(&f, 7, 1100).is_err());
        f = frame();
        f.queue_epoch = 0;
        assert!(checked_rate(&f, 7, 1100).is_err());
    }
    #[test]
    fn rejects_disagreement_with_queue_creation_format() {
        let mut f = frame();
        f.timing = Some(QueueTiming {
            create_input_hz: 48000,
            create_input_codec: f.codec,
            ..Default::default()
        });
        assert!(checked_rate(&f, 7, 1100).is_err());
        f.timing.as_mut().unwrap().create_input_hz = 96000;
        assert_eq!(checked_rate(&f, 7, 1100), Ok(96000));
        f.timing.as_mut().unwrap().create_input_codec = u32::from_be_bytes(*b"lpcm");
        assert!(checked_rate(&f, 7, 1100).is_err());
    }

    fn encoded() -> EncodedQueueFormat {
        EncodedQueueFormat {
            hz: 96000,
            codec: u32::from_be_bytes(*b"qlac"),
            flags: 3,
            bytes_per_packet: 0,
            frames_per_packet: 4096,
            bytes_per_frame: 0,
            channels: 2,
            bits_per_channel: 0,
        }
    }

    #[test]
    fn raw_encoded_metadata_roundtrips_without_precision_inference() {
        let mut f = frame();
        f.encoded_format = Some(encoded());
        let json = serde_json::to_vec(&f).unwrap();
        let roundtrip: Frame = serde_json::from_slice(&json).unwrap();
        assert_eq!(
            checked_encoded_format(&roundtrip, 7, 1100, 123, 42),
            Ok(encoded())
        );
        assert_eq!(roundtrip.encoded_format.unwrap().bits_per_channel, 0);
        // Even a supplied bit count remains raw codec-specific metadata.
        f.encoded_format.as_mut().unwrap().bits_per_channel = 32;
        assert_eq!(
            checked_encoded_format(&f, 7, 1100, 123, 42)
                .unwrap()
                .bits_per_channel,
            32
        );
    }

    #[test]
    fn encoded_metadata_requires_current_nonce_process_and_queue_binding() {
        let mut f = frame();
        f.encoded_format = Some(encoded());
        for (pid, created) in [(0, 42), (123, 0), (124, 42), (123, 43)] {
            assert_eq!(
                checked_encoded_format(&f, 7, 1100, pid, created),
                Err("background_source_agent_binding_mismatch")
            );
        }
        assert!(checked_encoded_format(&f, 8, 1100, 123, 42).is_err());
        assert!(checked_encoded_format(&f, 7, 2501, 123, 42).is_err());
        f.queue_epoch = 0;
        assert!(checked_encoded_format(&f, 7, 1100, 123, 42).is_err());
    }

    #[test]
    fn missing_v5_descriptor_is_unknown_and_float_tap_cannot_supply_it() {
        let mut json = serde_json::to_value(frame()).unwrap();
        json.as_object_mut().unwrap().remove("encoded_format");
        let mut f: Frame = serde_json::from_value(json).unwrap();
        assert_eq!(checked_rate(&f, 7, 1100), Ok(96000));
        f.tap = Some(TapReport {
            active: true,
            creation_status: 0,
            hz: 96000.0,
            codec: u32::from_be_bytes(*b"lpcm"),
            flags: 33,
            channels: 2,
            bits: 32,
            bytes_frame: 4,
            max_frames: 4096,
            callbacks: 1,
            requested_frames: 4096,
            last_buffer_count: 2,
            last_channel_sum: 2,
            last_min_buffer_bytes: 16384,
        });
        assert_eq!(
            checked_encoded_format(&f, 7, 1100, 123, 42),
            Err("background_source_encoded_format_unknown")
        );
    }

    #[test]
    fn full_creation_descriptor_conflicts_even_when_rate_and_codec_agree() {
        let mut f = frame();
        f.encoded_format = Some(encoded());
        f.timing = Some(QueueTiming {
            create_input_hz: 96000,
            create_input_codec: f.codec,
            creation: Some(QueueCreation {
                input_format: Some(encoded()),
                ..Default::default()
            }),
            ..Default::default()
        });
        assert_eq!(checked_rate(&f, 7, 1100), Ok(96000));
        for field in [
            "flags",
            "bytes_per_packet",
            "frames_per_packet",
            "bytes_per_frame",
            "channels",
            "bits_per_channel",
        ] {
            let mut altered = serde_json::to_value(encoded()).unwrap();
            let original = altered[field].as_u64().unwrap();
            altered[field] = serde_json::json!(original + 1);
            f.timing
                .as_mut()
                .unwrap()
                .creation
                .as_mut()
                .unwrap()
                .input_format = Some(serde_json::from_value(altered).unwrap());
            assert_eq!(
                checked_rate(&f, 7, 1100),
                Err("background_source_encoded_format_conflict")
            );
        }
    }

    #[test]
    fn raw_format_rate_codec_channel_bounds_and_unknown_fields_fail_closed() {
        let mut f = frame();
        f.encoded_format = Some(encoded());
        for channels in [0, 33, u32::MAX] {
            f.encoded_format.as_mut().unwrap().channels = channels;
            assert!(checked_rate(&f, 7, 1100).is_err());
        }
        f.encoded_format = Some(EncodedQueueFormat {
            channels: 32,
            ..encoded()
        });
        assert!(checked_rate(&f, 7, 1100).is_ok());
        f.encoded_format.as_mut().unwrap().hz = 48000;
        assert!(checked_rate(&f, 7, 1100).is_err());
        f.encoded_format = Some(EncodedQueueFormat {
            codec: u32::from_be_bytes(*b"lpcm"),
            ..encoded()
        });
        assert!(checked_rate(&f, 7, 1100).is_err());
        let mut unknown = serde_json::to_value(encoded()).unwrap();
        unknown["decoded_precision_verified"] = serde_json::json!(true);
        assert!(serde_json::from_value::<EncodedQueueFormat>(unknown).is_err());
    }

    #[test]
    fn a_start_hold_needs_a_metadata_only_observer() {
        let mut config = StartConfig {
            version: VERSION,
            controller_pid: 1,
            nonce: 7,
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
        assert!(valid_start_config(&config));
        config.observe_precision = 0;
        assert!(valid_start_config(&config));
        config.boundary_hold = 2;
        assert!(!valid_start_config(&config));
        config.boundary_hold = 1;
        for probe in 0..5 {
            let mut probed = config;
            match probe {
                0 => probed.probe_tap = 1,
                1 => probed.probe_clock = 1,
                2 => probed.probe_library_fetch = 1,
                3 => probed.probe_library_result = 1,
                _ => probed.probe_precision = 1,
            }
            assert!(!valid_start_config(&probed), "probe {probe}");
            // Each probe alone remains a valid diagnostic observer.
            probed.boundary_hold = 0;
            assert!(valid_start_config(&probed), "probe {probe}");
        }
    }

    fn holding_config() -> StartConfig {
        StartConfig {
            version: VERSION,
            controller_pid: 1,
            nonce: 7,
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
            shared_section: 0,
            hold_event: 0,
            controller_process: 0,
        }
    }

    #[test]
    fn channel_handles_come_all_or_none_and_only_for_holds() {
        let none = holding_config();
        assert!(valid_start_config(&none));
        let all = StartConfig {
            shared_section: 0x104,
            hold_event: 0x108,
            controller_process: 0x10c,
            ..none
        };
        assert!(valid_start_config(&all));
        // Handles for a session that never holds a start.
        assert!(!valid_start_config(&StartConfig {
            boundary_hold: 0,
            ..all
        }));
        // A partial set.
        for missing in 0..3 {
            let mut partial = all;
            match missing {
                0 => partial.shared_section = 0,
                1 => partial.hold_event = 0,
                _ => partial.controller_process = 0,
            }
            assert!(!valid_start_config(&partial), "missing {missing}");
        }
        // Values no handle table hands out.
        for bad in [0x105, u64::from(u32::MAX) + 1] {
            assert!(!valid_start_config(&StartConfig {
                hold_event: bad,
                ..all
            }));
        }
        assert!(!valid_start_config(&StartConfig {
            shared_reserved: 1,
            ..all
        }));
        assert!(!valid_start_config(&StartConfig {
            shared_reserved: 1,
            ..none
        }));
    }

    #[test]
    fn the_shared_block_has_a_fixed_layout() {
        use std::mem::{offset_of, size_of};
        assert_eq!(size_of::<SharedBoundary>(), 384);
        assert_eq!(offset_of!(SharedBoundary, lease), 64);
        assert_eq!(offset_of!(SharedBoundary, hold), 128);
        assert_eq!(
            offset_of!(SharedBoundary, hold) + offset_of!(SharedHold, words),
            160
        );
        assert_eq!(offset_of!(SharedHeader, withdrawn), 28);
        assert_eq!(offset_of!(SharedHeader, observer_state), 40);
        assert_eq!(offset_of!(SharedLease, agent_pid), 36);
        assert_eq!(offset_of!(SharedLease, released_since_ms), 40);
        assert_eq!(offset_of!(SharedLease, released_since_qpc_us), 48);
        assert_eq!((VERSION, SHARED_LAYOUT), (13, 13));
        let block = SharedBoundary::boxed();
        block.init_header(7, 9);
        assert!(block.header_matches(7, 9));
        assert!(!block.header_matches(8, 9));
        assert!(!block.header_matches(7, 10));
        block.header.layout.store(1, Ordering::Release);
        assert!(
            !block.header_matches(7, 9),
            "protocol 12 shared layout is rejected"
        );
    }

    /// A report with a different value in every field.
    fn sentinel_report() -> BoundaryReport {
        let words: [u64; REPORT_WORDS] = std::array::from_fn(|i| 1000 + i as u64);
        report_from_words(words, 44100, 96000)
    }

    #[test]
    fn hold_and_lease_blocks_round_trip_every_field() {
        let block = SharedBoundary::boxed();
        let report = sentinel_report();
        assert_eq!(report_words(&report)[20], 1020);
        block.hold.store(&report, 77, 0xdead_beef);
        assert_eq!(block.hold.load(), Some((77, 0xdead_beef, report)));
        assert_eq!(block.hold.seq.load(Ordering::Acquire), 2);
        let words = LeaseWords {
            released_since_ms: 10,
            released_since_qpc_us: 11,
            tick_ms: 5,
            released_epoch: 6,
            matched_source_hz: 48000,
            agent_pid: 8,
            agent_created: 9,
        };
        block.lease.store(words);
        assert_eq!(block.lease.load(), Some(words));
    }

    #[test]
    fn a_block_left_mid_write_reads_busy_until_rewritten() {
        let block = SharedBoundary::boxed();
        block.hold.store(&sentinel_report(), 1, 2);
        // A writer that died between its two seq stores.
        block.hold.seq.store(3, Ordering::Release);
        assert_eq!(block.hold.load(), None);
        block.hold.store(&BoundaryReport::default(), 1, 2);
        assert_eq!(block.hold.seq.load(Ordering::Acquire), 4);
        assert!(block.hold.load().is_some());
    }

    #[test]
    fn concurrent_readers_never_see_a_torn_lease() {
        let block = SharedBoundary::boxed();
        let words = |k: u64| LeaseWords {
            released_since_ms: k.wrapping_mul(7),
            released_since_qpc_us: k.wrapping_mul(11),
            tick_ms: k.wrapping_mul(3),
            released_epoch: k,
            matched_source_hz: 0,
            agent_pid: 0,
            agent_created: !k,
        };
        block.lease.store(words(0));
        let done = std::sync::atomic::AtomicBool::new(false);
        std::thread::scope(|scope| {
            let readers: Vec<_> = (0..3)
                .map(|_| {
                    scope.spawn(|| {
                        let mut seen = 0u64;
                        while !done.load(Ordering::Acquire) {
                            if let Some(w) = block.lease.load() {
                                let k = w.released_epoch;
                                assert_eq!(w.tick_ms, k.wrapping_mul(3), "torn read");
                                assert_eq!(
                                    w.released_since_ms,
                                    k.wrapping_mul(7),
                                    "torn release milliseconds"
                                );
                                assert_eq!(
                                    w.released_since_qpc_us,
                                    k.wrapping_mul(11),
                                    "torn release QPC"
                                );
                                assert_eq!(w.agent_created, !k, "torn read");
                                seen += 1;
                            }
                        }
                        seen
                    })
                })
                .collect();
            for k in 0..1_000_000u64 {
                block.lease.store(words(k));
            }
            done.store(true, Ordering::Release);
            for reader in readers {
                reader.join().unwrap();
            }
        });
    }

    #[test]
    fn leases_and_frames_carry_boundary_state_only_when_present() {
        let plain = Lease {
            version: VERSION,
            nonce: 7,
            tick_ms: 9,
            boundary: None,
        };
        let value = serde_json::to_value(&plain).unwrap();
        assert!(value.get("boundary").is_none());
        assert!(
            serde_json::from_value::<Lease>(value)
                .unwrap()
                .boundary
                .is_none()
        );
        let held = Lease {
            boundary: Some(BoundaryLease {
                released_since_ms: 0,
                released_since_qpc_us: 0,
                matched_source_hz: 96000,
                released_epoch: 4,
            }),
            ..plain
        };
        let value = serde_json::to_value(&held).unwrap();
        assert_eq!(
            serde_json::from_value::<Lease>(value.clone())
                .unwrap()
                .boundary,
            held.boundary
        );
        let mut unknown = value;
        unknown["boundary"]["force_start"] = serde_json::json!(true);
        assert!(serde_json::from_value::<Lease>(unknown).is_err());

        let mut f = frame();
        assert!(serde_json::to_value(&f).unwrap().get("boundary").is_none());
        f.boundary = Some(BoundaryReport {
            held_epoch: 5,
            held_hz: 44100,
            held_since_ms: 1000,
            holds: 1,
            starts: 3,
            lookup_busy: 1,
            start_records_deferred: 1,
            last_start_epoch: 5,
            last_start_hz: 44100,
            last_start_ms: 1000,
            ..Default::default()
        });
        let value = serde_json::to_value(&f).unwrap();
        let back: Frame = serde_json::from_value(value).unwrap();
        assert_eq!(back.boundary, f.boundary);
        // A report without the hold timing stamps still reads, with them unknown.
        let mut older = serde_json::to_value(&f).unwrap();
        for key in [
            "held_since_qpc_us",
            "published_qpc_us",
            "last_hold_epoch",
            "last_release_seen_qpc_us",
            "hold_written_qpc_us",
            "lease_release_read_qpc_us",
        ] {
            older["boundary"].as_object_mut().unwrap().remove(key);
        }
        let older: Frame = serde_json::from_value(older).unwrap();
        assert_eq!(older.boundary.unwrap().published_qpc_us, 0);
        // The shared counter reads and never goes back.
        let (first, second) = (qpc_us(), qpc_us());
        assert!(first > 0 && second >= first);
        // Hold state never qualifies or disqualifies the playing source.
        assert_eq!(
            checked_rate(&back, 7, 1100),
            checked_rate(&frame(), 7, 1100)
        );
    }

    #[test]
    fn a_start_is_held_only_for_a_known_different_supported_rate() {
        assert!(boundary_hold_needed(44100, 48000));
        assert!(boundary_hold_needed(192000, 96000));
        // The output already serves this source rate (exactly or by a divisor).
        assert!(!boundary_hold_needed(96000, 96000));
        // Unknown output state: the matcher handles it after playback starts.
        assert!(!boundary_hold_needed(44100, 0));
        // Unsupported or unknown queue rates are never held.
        for hz in [0, 22050, 32000, 384000] {
            assert!(!boundary_hold_needed(hz, 48000), "{hz}");
        }
    }
}
