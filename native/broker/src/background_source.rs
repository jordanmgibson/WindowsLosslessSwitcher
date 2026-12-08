//! Transient, same-session loader for the Apple audio metadata observer and
//! explicitly selected developer probes. Normal matching reads metadata only.
use apple_wrapper_probe::bridge_protocol::{
    BoundaryLease, BoundaryReport, Frame, Lease, LeaseWords, MAX_AGE_MS, OBSERVER_SERVING,
    SHARED_SECTION_BYTES, SharedBoundary, StartConfig, VERSION, qpc_us, write_atomic,
};
use std::{
    collections::hash_map::DefaultHasher,
    ffi::c_void,
    hash::{Hash, Hasher},
    io::Read,
    path::{Path, PathBuf},
    sync::{
        Arc, Condvar, Mutex, MutexGuard,
        atomic::{AtomicBool, AtomicU32, Ordering},
    },
    thread::{self, JoinHandle},
    time::{Duration, SystemTime},
};
use windows::{
    Win32::{
        Foundation::{
            CloseHandle, DUPLICATE_CLOSE_SOURCE, DUPLICATE_HANDLE_OPTIONS, DuplicateHandle,
            FILETIME, HANDLE, HMODULE, INVALID_HANDLE_VALUE, WAIT_OBJECT_0,
        },
        System::{
            Diagnostics::{Debug::WriteProcessMemory, ToolHelp::*},
            LibraryLoader::*,
            Memory::*,
            SystemInformation::{GetTickCount64, IMAGE_FILE_MACHINE},
            Threading::*,
        },
    },
    core::{PCWSTR, s, w},
};
type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;
struct Handle(HANDLE);
impl Drop for Handle {
    fn drop(&mut self) {
        unsafe {
            let _ = CloseHandle(self.0);
        }
    }
}
pub fn tick() -> u64 {
    unsafe { GetTickCount64() }
}
pub fn diagnostic_frame() -> Option<Frame> {
    use std::io::Read;
    let path = std::env::var_os("APPLE_WRAPPER_BRIDGE_STATE")?;
    let nonce = std::env::var("APPLE_WRAPPER_BRIDGE_NONCE")
        .ok()?
        .parse::<u64>()
        .ok()?;
    let mut bytes = Vec::new();
    std::fs::File::open(path)
        .ok()?
        .take(8193)
        .read_to_end(&mut bytes)
        .ok()?;
    if bytes.len() > 8192 {
        return None;
    }
    let f: Frame = serde_json::from_slice(&bytes).ok()?;
    let now = tick();
    if f.version != VERSION || f.nonce != nonce || f.tick_ms > now || now - f.tick_ms > 1500 {
        return None;
    }
    Some(f)
}
fn observer_frame_ready(bytes: &[u8], nonce: u64, pid: u32, created: u64, now: u64) -> bool {
    bytes.len() <= 8192
        && created != 0
        && serde_json::from_slice::<Frame>(bytes).is_ok_and(|f| {
            f.version == VERSION
                && f.nonce == nonce
                && f.agent_pid == pid
                && f.agent_created == created
                && f.tick_ms <= now
                && now - f.tick_ms < 1500
                && !f.status.is_empty()
                && !matches!(f.status.as_str(), "stopped" | "stop_failed" | "stopping")
        })
}
pub fn stop_diagnostic_taps() -> Result<()> {
    let frame = diagnostic_frame().ok_or("No fresh observer frame for tap cleanup")?;
    verified_agent(frame.agent_pid)?;
    if process_created(frame.agent_pid)? != frame.agent_created {
        return Err("Apple agent changed before tap cleanup".into());
    }
    let state = PathBuf::from(
        std::env::var_os("APPLE_WRAPPER_BRIDGE_STATE").ok_or("Observer state path missing")?,
    );
    let dll = state
        .parent()
        .ok_or("Observer directory missing")?
        .join("apple_source_bridge.dll");
    let bytes = std::fs::read(&dll)?;
    let rva = crate::pe::export_rva(&bytes, "apple_source_stop_probe")?;
    let base = module_base(frame.agent_pid, &dll)?.ok_or("Current observer module missing")?;
    let process = Handle(unsafe {
        OpenProcess(
            PROCESS_QUERY_INFORMATION
                | PROCESS_CREATE_THREAD
                | PROCESS_VM_OPERATION
                | PROCESS_VM_WRITE
                | PROCESS_VM_READ,
            false,
            frame.agent_pid,
        )
    }?);
    if remote_call(
        &process,
        base.checked_add(rva)
            .ok_or("Probe cleanup address overflow")?,
        &[0],
    )? != 0
    {
        return Err("Observer could not dispose all diagnostic taps".into());
    }
    Ok(())
}
pub fn test_offline_mode(
    epoch: u64,
    hz: u32,
    buffer_probe: bool,
    flow_probe: bool,
) -> Result<serde_json::Value> {
    use apple_wrapper_probe::bridge_protocol::{OfflineModeRequest, checked_rate};
    let frame = diagnostic_frame().ok_or("No fresh observer frame for native mode probe")?;
    if checked_rate(&frame, frame.nonce, tick())? != hz || frame.queue_epoch != epoch {
        return Err("Native mode source changed before probe".into());
    }
    verified_agent(frame.agent_pid)?;
    if process_created(frame.agent_pid)? != frame.agent_created {
        return Err("Apple agent changed before native mode probe".into());
    }
    let state = PathBuf::from(
        std::env::var_os("APPLE_WRAPPER_BRIDGE_STATE").ok_or("Observer state path missing")?,
    );
    let dll = state
        .parent()
        .ok_or("Observer directory missing")?
        .join("apple_source_bridge.dll");
    let symbol = if flow_probe {
        "apple_source_test_offline_flow"
    } else if buffer_probe {
        "apple_source_test_offline_buffer"
    } else {
        "apple_source_test_offline_mode"
    };
    let rva = crate::pe::export_rva(&std::fs::read(&dll)?, symbol)?;
    let base = module_base(frame.agent_pid, &dll)?.ok_or("Current observer module missing")?;
    let process = Handle(unsafe {
        OpenProcess(
            PROCESS_QUERY_INFORMATION
                | PROCESS_CREATE_THREAD
                | PROCESS_VM_OPERATION
                | PROCESS_VM_WRITE
                | PROCESS_VM_READ,
            false,
            frame.agent_pid,
        )
    }?);
    let request = OfflineModeRequest {
        version: VERSION,
        source_hz: hz,
        nonce: frame.nonce,
        queue_epoch: epoch,
        deadline_tick: tick() + 1000,
    };
    let data = unsafe {
        std::slice::from_raw_parts(
            (&request as *const OfflineModeRequest).cast::<u8>(),
            std::mem::size_of::<OfflineModeRequest>(),
        )
    };
    let result = remote_call(
        &process,
        base.checked_add(rva).ok_or("Mode probe export overflow")?,
        data,
    )?;
    if result != 0 {
        return Err(format!("Observer refused native mode probe: {result}").into());
    }
    let bytes = std::fs::read(state.with_extension("offline-mode.json"))?;
    if bytes.len() > 8192 {
        return Err("Oversized native mode report".into());
    }
    let report: serde_json::Value = serde_json::from_slice(&bytes)?;
    if report["version"] != VERSION
        || report["nonce"] != frame.nonce
        || report["queue_epoch"] != epoch
        || report["source_hz"] != hz
        || report["buffer_probe"] != buffer_probe
        || report["flow_probe"] != flow_probe
        || process_created(frame.agent_pid)? != frame.agent_created
    {
        return Err("Native mode result identity mismatch".into());
    }
    Ok(report)
}
fn wide_string(b: &[u16]) -> String {
    String::from_utf16_lossy(&b[..b.iter().position(|v| *v == 0).unwrap_or(b.len())])
}
pub fn process_created(pid: u32) -> Result<u64> {
    unsafe {
        let h = Handle(OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid)?);
        let mut c = FILETIME::default();
        let mut e = FILETIME::default();
        let mut k = FILETIME::default();
        let mut u = FILETIME::default();
        GetProcessTimes(h.0, &mut c, &mut e, &mut k, &mut u)?;
        Ok((u64::from(c.dwHighDateTime) << 32) | u64::from(c.dwLowDateTime))
    }
}
pub fn verified_agent(pid: u32) -> Result<()> {
    crate::apple_agent_identity::VerifiedAgent::open(pid)?.verify()?;
    Ok(())
}
pub(crate) fn find_agent() -> Result<Option<u32>> {
    unsafe {
        let snapshot = Handle(CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0)?);
        let mut e = PROCESSENTRY32W {
            dwSize: std::mem::size_of::<PROCESSENTRY32W>() as u32,
            ..Default::default()
        };
        let mut next = Process32FirstW(snapshot.0, &mut e);
        let mut found = Vec::new();
        while next.is_ok() {
            if wide_string(&e.szExeFile).eq_ignore_ascii_case("AMPLibraryAgent.exe")
                && verified_agent(e.th32ProcessID).is_ok()
            {
                found.push(e.th32ProcessID);
            }
            next = Process32NextW(snapshot.0, &mut e);
        }
        Ok(if found.len() == 1 { found.pop() } else { None })
    }
}
fn modules(pid: u32) -> Result<Vec<(PathBuf, usize)>> {
    unsafe {
        let snapshot = Handle(CreateToolhelp32Snapshot(
            TH32CS_SNAPMODULE | TH32CS_SNAPMODULE32,
            pid,
        )?);
        let mut e = MODULEENTRY32W {
            dwSize: std::mem::size_of::<MODULEENTRY32W>() as u32,
            ..Default::default()
        };
        let mut next = Module32FirstW(snapshot.0, &mut e);
        let mut found = Vec::new();
        while next.is_ok() {
            found.push((
                PathBuf::from(wide_string(&e.szExePath)),
                e.modBaseAddr as usize,
            ));
            next = Module32NextW(snapshot.0, &mut e);
        }
        Ok(found)
    }
}
fn module_base(pid: u32, path: &Path) -> Result<Option<usize>> {
    Ok(modules(pid)?
        .into_iter()
        .find(|(p, _)| {
            p.to_string_lossy()
                .eq_ignore_ascii_case(&path.to_string_lossy())
        })
        .map(|(_, b)| b))
}

struct Remote<'a> {
    process: &'a Handle,
    pointer: *mut c_void,
    retain: bool,
    private_bytes: usize,
}
impl Drop for Remote<'_> {
    fn drop(&mut self) {
        if self.private_bytes != 0 {
            let zeros = vec![0u8; self.private_bytes];
            let _ = unsafe {
                WriteProcessMemory(
                    self.process.0,
                    self.pointer,
                    zeros.as_ptr().cast(),
                    zeros.len(),
                    None,
                )
            };
        }
        if !self.retain {
            unsafe {
                let _ = VirtualFreeEx(self.process.0, self.pointer, 0, MEM_RELEASE);
            }
        }
    }
}
fn remote_call(process: &Handle, address: usize, data: &[u8]) -> Result<u32> {
    remote_call_inner(process, address, data, false).map_err(RemoteCall::into_error)
}
/// How a remote call failed: whether the remote thread can have run at all.
/// Handles passed in the call may be closed by the caller only when it did not.
enum RemoteCall {
    /// Failed up to and including `CreateRemoteThread`: nothing ran remotely.
    NotStarted(Box<dyn std::error::Error>),
    /// Failed after the thread was created (timeout, exit code, private
    /// clear): the remote code may have run, or may still be running.
    Unknown(Box<dyn std::error::Error>),
}
impl RemoteCall {
    fn into_error(self) -> Box<dyn std::error::Error> {
        match self {
            Self::NotStarted(error) | Self::Unknown(error) => error,
        }
    }
}
fn not_started(error: impl Into<Box<dyn std::error::Error>>) -> RemoteCall {
    RemoteCall::NotStarted(error.into())
}
fn unknown(error: impl Into<Box<dyn std::error::Error>>) -> RemoteCall {
    RemoteCall::Unknown(error.into())
}
fn remote_call_inner(
    process: &Handle,
    address: usize,
    data: &[u8],
    private: bool,
) -> std::result::Result<u32, RemoteCall> {
    unsafe {
        let pointer = VirtualAllocEx(
            process.0,
            None,
            data.len().max(1),
            MEM_COMMIT | MEM_RESERVE,
            PAGE_READWRITE,
        );
        if pointer.is_null() {
            return Err(not_started(windows::core::Error::from_thread()));
        }
        let mut allocation = Remote {
            process,
            pointer,
            retain: false,
            private_bytes: if private { data.len() } else { 0 },
        };
        let mut written = 0;
        WriteProcessMemory(
            process.0,
            pointer,
            data.as_ptr().cast(),
            data.len(),
            Some(&mut written),
        )
        .map_err(not_started)?;
        if written != data.len() {
            return Err(not_started("Incomplete observer initialization write"));
        }
        let entry =
            std::mem::transmute::<usize, unsafe extern "system" fn(*mut c_void) -> u32>(address);
        let thread = Handle(
            CreateRemoteThread(process.0, None, 0, Some(entry), Some(pointer), 0, None)
                .map_err(not_started)?,
        );
        if WaitForSingleObject(thread.0, 5000) != WAIT_OBJECT_0 {
            // Do not free arguments that a late remote thread might still use.
            allocation.retain = true;
            return Err(unknown(
                "Observer initialization timed out; lease will expire",
            ));
        }
        let mut code = 0;
        GetExitCodeThread(thread.0, &mut code).map_err(unknown)?;
        if private {
            let zeros = vec![0u8; data.len()];
            let mut cleared = 0;
            WriteProcessMemory(
                process.0,
                pointer,
                zeros.as_ptr().cast(),
                zeros.len(),
                Some(&mut cleared),
            )
            .map_err(unknown)?;
            if cleared != zeros.len() {
                return Err(unknown(
                    "Sensitive observer startup buffer could not be cleared",
                ));
            }
            allocation.private_bytes = 0;
        }
        Ok(code)
    }
}
/// Whether channel handles passed in a remote call must be closed by the
/// controller: only when the observer certainly did not take them, which is
/// when the call never started or returned a known non-zero status. After an
/// unknown outcome they are leaked (at most three), never closed, because the
/// observer may own them.
fn closes_remote_handles(outcome: &std::result::Result<u32, RemoteCall>) -> bool {
    match outcome {
        Ok(code) => *code != 0,
        Err(RemoteCall::NotStarted(_)) => true,
        Err(RemoteCall::Unknown(_)) => false,
    }
}
fn attach(pid: u32, dll: &Path, config: &StartConfig, link: Option<&BoundaryLink>) -> Result<()> {
    let identity = crate::apple_agent_identity::VerifiedAgent::open(pid)?;
    identity.verify_build()?;
    let bytes = unsafe {
        std::slice::from_raw_parts(
            (config as *const StartConfig).cast::<u8>(),
            std::mem::size_of::<StartConfig>(),
        )
    };
    let offer = link.map(|link| ChannelOffer {
        link,
        created: identity.created,
    });
    attach_with_identity(
        pid,
        dll,
        bytes,
        "apple_source_start",
        false,
        |handle| identity.verify_handle(handle),
        offer,
    )
}

/// A boundary-hold attach that may hand the shared-memory channel to the agent
/// whose creation time is `created`.
struct ChannelOffer<'a> {
    link: &'a BoundaryLink,
    created: u64,
}

/// Channel handle values duplicated into the agent, closed there on drop
/// unless `disarm`ed.
struct RemoteHandles {
    /// The agent, opened with PROCESS_DUP_HANDLE.
    dup: Handle,
    values: [u64; 3],
    armed: bool,
}
impl RemoteHandles {
    /// The observer owns the values now (or might): never close them here.
    fn disarm(&mut self) {
        self.armed = false;
    }
}
impl Drop for RemoteHandles {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        for value in self.values.into_iter().filter(|value| *value != 0) {
            unsafe {
                let _ = DuplicateHandle(
                    self.dup.0,
                    HANDLE(value as *mut c_void),
                    HANDLE::default(),
                    std::ptr::null_mut(),
                    0,
                    false,
                    DUPLICATE_CLOSE_SOURCE,
                );
            }
        }
    }
}

/// Duplicate `source` from this process into `target` with only `access`.
/// Returns the handle value as it is in `target`.
fn duplicate_into(target: HANDLE, source: HANDLE, access: u32) -> windows::core::Result<u64> {
    let mut out = HANDLE::default();
    unsafe {
        DuplicateHandle(
            GetCurrentProcess(),
            source,
            target,
            &mut out,
            access,
            false,
            DUPLICATE_HANDLE_OPTIONS(0),
        )?;
    }
    Ok(out.0 as u64)
}

/// Prepare the channel for the agent `pid`: record it as the expected agent,
/// duplicate the three handles into it and patch their values into a copy of
/// the startup bytes. `None` (logged) means attach in file mode with all
/// handle fields 0. The access masks are defence in depth only: an unnamed
/// object has no security descriptor, so the agent could duplicate its own
/// handle again with more access.
fn offer_channel(
    pid: u32,
    startup: &[u8],
    offer: ChannelOffer<'_>,
    verify: &impl Fn(HANDLE) -> windows::core::Result<()>,
) -> Option<(Vec<u8>, RemoteHandles)> {
    let link = offer.link;
    let Some(shared) = &link.shared else {
        link.log_channel("file", link.file_only_reason, pid);
        return None;
    };
    // Before anything that can fail, so a previous agent's leftover data
    // stops counting as soon as this agent's attach begins.
    link.expect_agent(pid, offer.created);
    // Separate from the attach handle; PROCESS_DUP_HANDLE adds no privilege
    // beyond the VM_WRITE and CREATE_THREAD the attach already holds.
    let opened = unsafe {
        OpenProcess(
            PROCESS_DUP_HANDLE | PROCESS_QUERY_LIMITED_INFORMATION,
            false,
            pid,
        )
    };
    let Some(dup) = opened.ok().map(Handle).filter(|dup| verify(dup.0).is_ok()) else {
        link.log_channel("file", "dup_open", pid);
        return None;
    };
    let target = dup.0;
    let mut remote = RemoteHandles {
        dup,
        values: [0; 3],
        armed: true,
    };
    let sources = [
        (shared.section.0, SECTION_MAP_READ.0 | SECTION_MAP_WRITE.0),
        (shared.event.0, EVENT_MODIFY_STATE.0),
        (
            unsafe { GetCurrentProcess() },
            PROCESS_SYNCHRONIZE.0 | PROCESS_QUERY_LIMITED_INFORMATION.0,
        ),
    ];
    for (slot, (source, access)) in remote.values.iter_mut().zip(sources) {
        match duplicate_into(target, source, access) {
            Ok(value) => *slot = value,
            Err(_) => {
                // `remote` closes the ones already made.
                link.log_channel("file", "duplicate", pid);
                return None;
            }
        }
    }
    let mut bytes = startup.to_vec();
    let fields = [
        std::mem::offset_of!(StartConfig, shared_section),
        std::mem::offset_of!(StartConfig, hold_event),
        std::mem::offset_of!(StartConfig, controller_process),
    ];
    for (offset, value) in fields.into_iter().zip(remote.values) {
        bytes
            .get_mut(offset..offset + 8)?
            .copy_from_slice(&value.to_le_bytes());
    }
    Some((bytes, remote))
}
pub(crate) fn attach_account(
    pid: u32,
    dll: &Path,
    config: &apple_wrapper_probe::account_observation::AccountStartConfig,
) -> Result<()> {
    let identity = crate::apple_agent_identity::VerifiedUi::open(pid)?;
    if identity.created() != config.ui_created {
        return Err("Apple Music UI generation changed".into());
    }
    let bytes = unsafe {
        std::slice::from_raw_parts(
            (config as *const apple_wrapper_probe::account_observation::AccountStartConfig)
                .cast::<u8>(),
            std::mem::size_of_val(config),
        )
    };
    attach_with_identity(
        pid,
        dll,
        bytes,
        "apple_account_start",
        true,
        |handle| identity.verify_handle(handle),
        None,
    )
}
fn attach_with_identity(
    pid: u32,
    dll: &Path,
    startup: &[u8],
    export: &str,
    private: bool,
    verify: impl Fn(HANDLE) -> windows::core::Result<()>,
    offer: Option<ChannelOffer<'_>>,
) -> Result<()> {
    let image = std::fs::read(dll)?;
    let rva = crate::pe::export_rva(&image, export)?;
    unsafe {
        let process = Handle(OpenProcess(
            PROCESS_QUERY_INFORMATION
                | PROCESS_QUERY_LIMITED_INFORMATION
                | PROCESS_CREATE_THREAD
                | PROCESS_VM_OPERATION
                | PROCESS_VM_WRITE
                | PROCESS_VM_READ,
            false,
            pid,
        )?);
        verify(process.0)?;
        let mut machine = IMAGE_FILE_MACHINE(0);
        let mut native = IMAGE_FILE_MACHINE(0);
        IsWow64Process2(process.0, &mut machine, Some(&mut native))?;
        if machine.0 != 0 || native.0 != 0x8664 {
            return Err("Background observer supports native x64 Apple Music only".into());
        }
        for (other, base) in modules(pid)? {
            if other != dll
                && other.file_name().is_some_and(|n| {
                    n.to_string_lossy()
                        .eq_ignore_ascii_case("apple_source_bridge.dll")
                        || n.to_string_lossy().eq_ignore_ascii_case(
                            apple_wrapper_probe::account_observation::RUNTIME_DLL_BASENAME,
                        )
                })
            {
                let active = match std::fs::read(&other) {
                    Ok(bytes) => crate::pe::export_rva(&bytes, "apple_source_active")?,
                    // Its release folder is gone (moved, pruned or deleted)
                    // while Apple still has it loaded: read the export from
                    // the loaded image, or no observer could attach again
                    // until Apple restarts.
                    Err(_) => crate::pe::mapped_export_rva(
                        &remote_image(process.0, base)?,
                        "apple_source_active",
                    )?,
                };
                if remote_call(&process, base + active, &[0])? != 0 {
                    return Err(
                        "Another source observer is still active in this Apple agent".into(),
                    );
                }
            }
        }
        if module_base(pid, dll)?.is_none() {
            verify(process.0)?;
            let kernel = GetModuleHandleW(w!("kernel32.dll"))?;
            let load = GetProcAddress(kernel, s!("LoadLibraryW")).ok_or("LoadLibraryW missing")?
                as *const () as usize;
            let mut owner = HMODULE::default();
            GetModuleHandleExW(
                GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS
                    | GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT,
                PCWSTR(load as *const u16),
                &mut owner,
            )?;
            let mut name = [0u16; 32768];
            let len = GetModuleFileNameW(Some(owner), &mut name) as usize;
            let owner_path = PathBuf::from(String::from_utf16_lossy(&name[..len]));
            let base = module_base(pid, &owner_path)?
                .ok_or("Matching Windows loader module unavailable in Apple agent")?;
            let address = base
                .checked_add(load - owner.0 as usize)
                .ok_or("Loader address overflow")?;
            let path = dll
                .as_os_str()
                .to_string_lossy()
                .encode_utf16()
                .chain([0])
                .collect::<Vec<_>>();
            let bytes = std::slice::from_raw_parts(path.as_ptr().cast::<u8>(), path.len() * 2);
            remote_call(&process, address, bytes)?;
        }
        let base = module_base(pid, dll)?.ok_or("Apple agent did not load the source observer")?;
        verify(process.0)?;
        let address = base.checked_add(rva).ok_or("Observer address overflow")?;
        let link = offer.as_ref().map(|offer| offer.link);
        let mut channel = offer.and_then(|offer| offer_channel(pid, startup, offer, &verify));
        let bytes = channel
            .as_ref()
            .map_or(startup, |(bytes, _)| bytes.as_slice());
        let outcome = remote_call_inner(&process, address, bytes, private);
        // Handle ownership: the observer owns the duplicated handles once it
        // returned 0, and may own them after an unknown outcome. Only a call
        // that never started, or a known non-zero status, lets `RemoteHandles`
        // close them here. The observer side pins the same rule.
        if let Some((_, remote)) = &mut channel
            && !closes_remote_handles(&outcome)
        {
            remote.disarm();
        }
        let offered = channel.is_some();
        drop(channel);
        let code = outcome.map_err(RemoteCall::into_error)?;
        if code != 0 {
            return Err(format!("Observer rejected initialization (status {code})").into());
        }
        if offered && let Some(link) = link {
            link.log_channel("shm_offered", "", pid);
        }
    }
    Ok(())
}
/// The loaded image of the module at `base` in `process` (mapped layout).
fn remote_image(process: HANDLE, base: usize) -> Result<Vec<u8>> {
    const MAX_IMAGE: usize = 64 << 20;
    let read = |at: usize, buffer: &mut [u8]| -> Result<()> {
        unsafe {
            windows::Win32::System::Diagnostics::Debug::ReadProcessMemory(
                process,
                at as *const _,
                buffer.as_mut_ptr().cast(),
                buffer.len(),
                None,
            )?;
        }
        Ok(())
    };
    let mut header = vec![0u8; 4096];
    read(base, &mut header)?;
    let field = |at: usize| -> Option<usize> {
        Some(u32::from_le_bytes(header.get(at..at + 4)?.try_into().ok()?) as usize)
    };
    let size = field(0x3c)
        .and_then(|pe| field(pe.checked_add(24 + 56)?))
        .filter(|size| (4096..=MAX_IMAGE).contains(size))
        .ok_or("Loaded observer image has an invalid size")?;
    let mut image = vec![0u8; size];
    read(base, &mut image)?;
    Ok(image)
}
pub(crate) fn fill_path(path: &Path) -> Result<[u16; 512]> {
    let s = path
        .as_os_str()
        .to_string_lossy()
        .encode_utf16()
        .collect::<Vec<_>>();
    if s.len() >= 512 {
        return Err("Observer runtime path is too long".into());
    }
    let mut out = [0u16; 512];
    out[..s.len()].copy_from_slice(&s);
    Ok(out)
}

/// Controller end of the shared-memory boundary channel (protocol 13): one
/// unnamed section and one unnamed event for the whole session. Each attach
/// binds it to the agent being attached (`expected`), so data left by an
/// earlier agent never counts.
struct SharedLink {
    section: Handle,
    event: Handle,
    view: *const SharedBoundary,
    /// The lease block's source of truth. Held while writing that block.
    state: Mutex<SharedState>,
    /// The agent whose observer may serve through the channel.
    expected: Mutex<Option<(u32, u64)>>,
}
#[derive(Default)]
struct SharedState {
    agent: (u32, u64),
    released_epoch: u64,
    released_since_ms: u64,
    released_since_qpc_us: u64,
    /// The controller's own copy; the header field is for the observer.
    withdrawn: bool,
}
// SAFETY: the view is only accessed through atomics, and stays mapped until
// the link is dropped.
unsafe impl Send for SharedLink {}
unsafe impl Sync for SharedLink {}
impl Drop for SharedLink {
    fn drop(&mut self) {
        unsafe {
            let _ = UnmapViewOfFile(MEMORY_MAPPED_VIEW_ADDRESS {
                Value: self.view.cast_mut().cast(),
            });
        }
    }
}
impl SharedLink {
    /// Create, map and stamp the channel; `None` if any step fails.
    fn create(nonce: u64, controller_pid: u32) -> Option<Self> {
        unsafe {
            let section = Handle(
                CreateFileMappingW(
                    INVALID_HANDLE_VALUE,
                    None,
                    PAGE_READWRITE,
                    0,
                    SHARED_SECTION_BYTES as u32,
                    PCWSTR::null(),
                )
                .ok()?,
            );
            let mapped = MapViewOfFile(
                section.0,
                FILE_MAP_READ | FILE_MAP_WRITE,
                0,
                0,
                SHARED_SECTION_BYTES,
            );
            if mapped.Value.is_null() {
                return None;
            }
            let Ok(event) = CreateEventW(None, false, false, PCWSTR::null()) else {
                let _ = UnmapViewOfFile(mapped);
                return None;
            };
            let link = Self {
                section,
                event: Handle(event),
                view: mapped.Value.cast(),
                state: Mutex::default(),
                expected: Mutex::new(None),
            };
            link.view().init_header(nonce, controller_pid);
            Some(link)
        }
    }
    fn view(&self) -> &SharedBoundary {
        // SAFETY: mapped for the link's lifetime; atomics only.
        unsafe { &*self.view }
    }
    fn state(&self) -> MutexGuard<'_, SharedState> {
        self.state.lock().unwrap_or_else(|p| p.into_inner())
    }
    fn expected(&self) -> Option<(u32, u64)> {
        *self.expected.lock().unwrap_or_else(|p| p.into_inner())
    }
    /// Write the lease block from `state`. The caller holds the state lock.
    fn store_lease(&self, state: &SharedState, tick_ms: u64, matched: u32) {
        self.view().lease.store(LeaseWords {
            released_since_ms: state.released_since_ms,
            released_since_qpc_us: state.released_since_qpc_us,
            tick_ms,
            released_epoch: state.released_epoch,
            matched_source_hz: matched,
            agent_pid: state.agent.0,
            agent_created: state.agent.1,
        });
    }
}

/// What the matcher's hold thread reads next.
#[derive(Debug, PartialEq, Eq)]
pub enum Snap {
    /// The expected agent's observer serves through shared memory.
    Serving(BoundaryView),
    /// It does, but its hold block is being written: read again shortly. Never
    /// a reason to read the file instead.
    Busy,
    /// Use the observer's state file.
    NotServing,
}

/// The parts of an observer frame the hold thread needs, from shared memory
/// or from the state file.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BoundaryView {
    pub agent_pid: u32,
    pub agent_created: u64,
    pub boundary: Option<BoundaryReport>,
    pub via_shared: bool,
}
impl From<Frame> for BoundaryView {
    fn from(frame: Frame) -> Self {
        Self {
            agent_pid: frame.agent_pid,
            agent_created: frame.agent_created,
            boundary: frame.boundary,
            via_shared: false,
        }
    }
}

/// `BoundaryLink::snapshot` for the block `view`, the expected agent and the
/// clock `now` (read after the heartbeat). Serving needs the expected agent's
/// identity in the hold block, a serving observer and a fresh heartbeat.
fn shared_snapshot(
    view: &SharedBoundary,
    expected: Option<(u32, u64)>,
    now: impl FnOnce() -> u64,
) -> Snap {
    let Some(expected) = expected else {
        return Snap::NotServing;
    };
    let header = &view.header;
    if header.observer_state.load(Ordering::Acquire) != OBSERVER_SERVING {
        return Snap::NotServing;
    }
    let beat = header.observer_tick_ms.load(Ordering::Acquire);
    let now = now();
    if beat == 0 || beat > now || now - beat > MAX_AGE_MS {
        return Snap::NotServing;
    }
    let mut hold = None;
    for _ in 0..3 {
        hold = view.hold.load();
        if hold.is_some() {
            break;
        }
        thread::yield_now();
    }
    match hold {
        None => Snap::Busy,
        Some((pid, created, report)) if (pid, created) == expected => Snap::Serving(BoundaryView {
            agent_pid: pid,
            agent_created: created,
            boundary: Some(report),
            via_shared: true,
        }),
        Some(_) => Snap::NotServing,
    }
}

/// `APPLE_WRAPPER_BOUNDARY_FILE_ONLY=1` turns the shared-memory channel off.
fn boundary_file_only() -> bool {
    file_only_value(std::env::var_os("APPLE_WRAPPER_BOUNDARY_FILE_ONLY").as_deref())
}

/// Whether the kill switch's value turns the channel off: only exactly `1`.
fn file_only_value(value: Option<&std::ffi::OsStr>) -> bool {
    value.is_some_and(|value| value == "1")
}

/// What one lease change published, for the hold thread's log.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Published {
    /// When the change reached the shared lease while the observer served
    /// through it (`qpc_us`). 0 when the observer reads the file instead,
    /// which includes a section the observer did not adopt.
    pub shm_qpc_us: u64,
    /// Whether the file write was left to the lease worker.
    pub file_deferred: bool,
}

/// Shared by the matcher and the lease writer. It tells the observer which
/// source rate the output serves (so it can hold a start at a different rate)
/// and which held start the matcher has finished with.
pub struct BoundaryLink {
    matched_source_hz: AtomicU32,
    released: Mutex<(u64, u64, u64)>,
    lease: PathBuf,
    nonce: u64,
    /// Serializes lease writes; also set once the lease is withdrawn, after
    /// which nothing may write it again (that would keep the observer alive).
    withdrawn: Mutex<bool>,
    /// The shared-memory channel, if it could be created and is not turned off.
    shared: Option<SharedLink>,
    /// Why `shared` is `None`, for the attach log.
    file_only_reason: &'static str,
    /// Set when the lease worker should write the file now.
    file_due: Mutex<bool>,
    file_cv: Condvar,
    /// The last `boundary_channel` outcome logged: (mode, reason, agent).
    channel_logged: Mutex<Option<(&'static str, &'static str, u32)>>,
}
impl BoundaryLink {
    fn new(lease: PathBuf, nonce: u64) -> Self {
        Self::choose(lease, nonce, boundary_file_only())
    }
    /// `new`, with the kill switch's value passed in.
    fn choose(lease: PathBuf, nonce: u64, file_only: bool) -> Self {
        let (shared, reason) = if file_only {
            (None, "file_only_switch")
        } else {
            match SharedLink::create(nonce, unsafe { GetCurrentProcessId() }) {
                Some(link) => (Some(link), ""),
                None => (None, "create_failed"),
            }
        };
        Self::with_shared(lease, nonce, shared, reason)
    }
    fn with_shared(
        lease: PathBuf,
        nonce: u64,
        shared: Option<SharedLink>,
        file_only_reason: &'static str,
    ) -> Self {
        Self {
            matched_source_hz: AtomicU32::new(0),
            released: Mutex::new((0, 0, 0)),
            lease,
            nonce,
            withdrawn: Mutex::new(false),
            shared,
            file_only_reason,
            file_due: Mutex::new(false),
            file_cv: Condvar::new(),
            channel_logged: Mutex::new(None),
        }
    }
    /// File protocol only, as with the kill switch.
    #[cfg(test)]
    pub(crate) fn for_tests(lease: PathBuf) -> Self {
        Self::with_shared(lease, 1, None, "test")
    }
    /// With a real shared-memory channel, for tests in this process.
    #[cfg(test)]
    fn for_tests_shared(lease: PathBuf) -> Self {
        let shared = SharedLink::create(1, unsafe { GetCurrentProcessId() });
        assert!(shared.is_some(), "shared section unavailable");
        Self::with_shared(lease, 1, shared, "")
    }
    /// Record the source rate the output now serves (0: unknown).
    pub fn set_matched(&self, source_hz: u32) {
        if self.matched_source_hz.swap(source_hz, Ordering::AcqRel) != source_hz {
            self.publish_change();
        }
    }
    pub fn matched(&self) -> u32 {
        self.matched_source_hz.load(Ordering::Acquire)
    }
    /// Change the matched rate from `expected` to `source_hz` only if no one
    /// changed it meanwhile. Returns whether it changed.
    pub fn replace_matched(&self, expected: u32, source_hz: u32) -> bool {
        let changed = expected != source_hz
            && self
                .matched_source_hz
                .compare_exchange(expected, source_hz, Ordering::AcqRel, Ordering::Acquire)
                .is_ok();
        if changed {
            self.publish_change();
        }
        changed
    }
    pub fn released_epoch(&self) -> u64 {
        self.released.lock().unwrap_or_else(|p| p.into_inner()).0
    }
    /// A new Apple agent numbers its queues from 1 again.
    pub fn reset_released(&self) {
        *self.released.lock().unwrap_or_else(|p| p.into_inner()) = (0, 0, 0);
        if let Some(shared) = &self.shared {
            let mut state = shared.state();
            state.released_epoch = 0;
            state.released_since_ms = 0;
            state.released_since_qpc_us = 0;
        }
        self.publish_change();
    }
    /// Let the held start for `epoch` of `agent` proceed, after recording the
    /// rate the output now serves. Written at once: to shared memory, which
    /// the holding hook reads every millisecond, and to the lease file. The
    /// shared release applies only to the agent the channel is bound to.
    /// Returns what this release itself published, for the log.
    pub fn release(
        &self,
        epoch: u64,
        held_since_ms: u64,
        held_since_qpc_us: u64,
        matched_source_hz: Option<u32>,
        agent: (u32, u64),
    ) -> Published {
        if let Some(hz) = matched_source_hz {
            self.matched_source_hz.store(hz, Ordering::Release);
        }
        *self.released.lock().unwrap_or_else(|p| p.into_inner()) =
            (epoch, held_since_ms, held_since_qpc_us);
        if let Some(shared) = &self.shared {
            let mut state = shared.state();
            if state.agent == agent {
                state.released_epoch = epoch;
                state.released_since_ms = held_since_ms;
                state.released_since_qpc_us = held_since_qpc_us;
            }
        }
        self.publish_change()
    }
    /// Bind the channel to the agent `(pid, created)` before attaching it. A
    /// different agent starts with no release.
    fn expect_agent(&self, pid: u32, created: u64) {
        let Some(shared) = &self.shared else {
            return;
        };
        *shared.expected.lock().unwrap_or_else(|p| p.into_inner()) = Some((pid, created));
        let mut state = shared.state();
        if state.agent != (pid, created) {
            state.agent = (pid, created);
            state.released_epoch = 0;
            state.released_since_ms = 0;
            state.released_since_qpc_us = 0;
        }
        if !state.withdrawn {
            shared.store_lease(&state, tick(), self.matched());
        }
    }
    /// Write the shared lease. Every value is read under the state lock, so a
    /// heartbeat can never publish values older than a release. Holds no lock
    /// in common with the file write and does no I/O. Returns when it wrote
    /// (`qpc_us`), or `None` with no channel or after the lease was withdrawn.
    fn shm_write(&self) -> Option<u64> {
        let shared = self.shared.as_ref()?;
        let state = shared.state();
        if state.withdrawn {
            return None;
        }
        shared.store_lease(&state, tick(), self.matched());
        Some(qpc_us())
    }
    /// The lease worker's write: shared memory, then the file.
    fn write_lease(&self) -> std::io::Result<()> {
        let _ = self.shm_write();
        self.write_file()
    }
    fn write_file(&self) -> std::io::Result<()> {
        let withdrawn = self.withdrawn.lock().unwrap_or_else(|p| p.into_inner());
        if *withdrawn {
            return Ok(());
        }
        let released = *self.released.lock().unwrap_or_else(|p| p.into_inner());
        write_atomic(
            &self.lease,
            &Lease {
                version: VERSION,
                nonce: self.nonce,
                tick_ms: tick(),
                boundary: Some(BoundaryLease {
                    released_since_ms: released.1,
                    released_since_qpc_us: released.2,
                    matched_source_hz: self.matched(),
                    released_epoch: released.0,
                }),
            },
        )
    }
    /// Publish a change: to shared memory at once, then to the file. While the
    /// observer serves through shared memory, the file write goes to the lease
    /// worker so the caller is not delayed; otherwise it happens here.
    ///
    /// Returns what this call published. It is returned, not kept in a field,
    /// so the lease worker this call wakes cannot overwrite it before the
    /// caller logs it.
    fn publish_change(&self) -> Published {
        let written = self.shm_write();
        let deferred = self.serving().is_some();
        if deferred {
            *self.file_due.lock().unwrap_or_else(|p| p.into_inner()) = true;
            self.file_cv.notify_one();
        } else {
            let _ = self.write_file();
        }
        Published {
            // The observer reads the shared lease only while it serves.
            shm_qpc_us: written.filter(|_| deferred).unwrap_or(0),
            file_deferred: deferred,
        }
    }
    pub(crate) fn withdraw(&self) {
        if let Some(shared) = &self.shared {
            let mut state = shared.state();
            state.withdrawn = true;
            shared.view().header.withdrawn.store(1, Ordering::Release);
            shared.store_lease(&state, 0, self.matched());
        }
        let mut withdrawn = self.withdrawn.lock().unwrap_or_else(|p| p.into_inner());
        *withdrawn = true;
        let _ = std::fs::remove_file(&self.lease);
    }
    /// The expected agent and its report, while its observer serves through
    /// shared memory.
    fn serving(&self) -> Option<(u32, u64, BoundaryReport)> {
        match self.snapshot() {
            Snap::Serving(view) => Some((
                view.agent_pid,
                view.agent_created,
                view.boundary.unwrap_or_default(),
            )),
            Snap::Busy | Snap::NotServing => None,
        }
    }
    /// Where the hold thread should read the observer's state now.
    pub fn snapshot(&self) -> Snap {
        match &self.shared {
            Some(shared) => shared_snapshot(shared.view(), shared.expected(), tick),
            None => Snap::NotServing,
        }
    }
    /// Sleep until the observer publishes to shared memory or `ms` passes.
    pub fn wait_for_hold(&self, ms: u32) {
        match &self.shared {
            Some(shared) => unsafe {
                let _ = WaitForSingleObject(shared.event.0, ms);
            },
            None => thread::sleep(Duration::from_millis(u64::from(ms))),
        }
    }
    /// The lease worker's pause: until a deferred file write is due or
    /// `timeout` passes. Returns whether a write is due.
    pub fn wait_file_due(&self, timeout: Duration) -> bool {
        let due = self.file_due.lock().unwrap_or_else(|p| p.into_inner());
        let (mut due, _) = self
            .file_cv
            .wait_timeout_while(due, timeout, |due| !*due)
            .unwrap_or_else(|p| p.into_inner());
        std::mem::take(&mut *due)
    }
    /// Log the attach's channel outcome when it differs from the last one.
    fn log_channel(&self, mode: &'static str, reason: &'static str, pid: u32) {
        let mut last = self
            .channel_logged
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        if *last != Some((mode, reason, pid)) {
            *last = Some((mode, reason, pid));
            eprintln!(
                "{}",
                serde_json::json!({"event":"boundary_channel","tick_ms":tick(),"mode":mode,
                "reason":(!reason.is_empty()).then_some(reason),"agent_pid":pid})
            );
        }
    }
}

pub struct Guard {
    stop: Arc<AtomicBool>,
    boundary: Option<Arc<BoundaryLink>>,
    worker: Option<JoinHandle<()>>,
    state: PathBuf,
    lease: PathBuf,
    previous_state: Option<std::ffi::OsString>,
    previous_nonce: Option<std::ffi::OsString>,
    nonce: u64,
    stopped_verified: bool,
    library_fetch_probe: bool,
    library_result_probe: bool,
    precision_probe: bool,
    observe_precision: bool,
}
impl Guard {
    pub fn nonce(&self) -> u64 {
        self.nonce
    }
    pub fn start(probe_tap: bool, probe_clock: bool) -> Result<Self> {
        Self::start_inner(probe_tap, probe_clock, false, false, false, false, false)
    }
    pub fn start_with_precision_observation() -> Result<Self> {
        Self::start_inner(false, false, false, false, false, true, false)
    }
    /// Metadata observer that also holds a song's start until the matcher has
    /// set the output to its rate. Only for matchers that write the output.
    pub fn start_with_boundary_hold(observe_precision: bool) -> Result<Self> {
        Self::start_inner(false, false, false, false, false, observe_precision, true)
    }
    pub fn start_library_fetch() -> Result<Self> {
        Self::start_inner(false, false, true, false, false, false, false)
    }
    pub fn start_library_result() -> Result<Self> {
        Self::start_inner(false, false, false, true, false, false, false)
    }
    pub fn start_precision() -> Result<Self> {
        Self::start_inner(false, false, false, false, true, false, false)
    }
    pub fn boundary_link(&self) -> Option<Arc<BoundaryLink>> {
        self.boundary.clone()
    }
    #[allow(clippy::too_many_arguments)]
    fn start_inner(
        probe_tap: bool,
        probe_clock: bool,
        library_fetch_probe: bool,
        library_result_probe: bool,
        precision_probe: bool,
        observe_precision: bool,
        boundary_hold: bool,
    ) -> Result<Self> {
        let executable = std::env::current_exe()?;
        let folder = executable.parent().ok_or("Executable directory missing")?;
        let dll = folder.join("apple_source_bridge.dll");
        let bytes=std::fs::read(&dll).map_err(|_|"Build the background observer with cargo build --workspace before starting the matcher")?;
        crate::pe::export_rva(&bytes, "apple_source_start")?;
        let mut hash = DefaultHasher::new();
        bytes.hash(&mut hash);
        let runtime = runtime_root()?.join(format!("{:016x}", hash.finish()));
        std::fs::create_dir_all(&runtime)?;
        prune_expired_runtime_files(&runtime, SystemTime::now());
        let copied = runtime.join("apple_source_bridge.dll");
        if copied.exists() {
            if std::fs::read(&copied)? != bytes {
                return Err("Observer runtime copy does not match the built DLL".into());
            }
        } else {
            std::fs::write(&copied, &bytes)?;
        }
        let controller = unsafe { GetCurrentProcessId() };
        let nonce = apple_wrapper_probe::installed_build::random_nonce()?;
        let state = runtime.join(format!("state-{controller}-{nonce:x}.json"));
        let lease = runtime.join(format!("lease-{controller}-{nonce:x}.json"));
        let config = StartConfig {
            version: VERSION,
            controller_pid: controller,
            nonce,
            state_path: fill_path(&state)?,
            lease_path: fill_path(&lease)?,
            probe_tap: u32::from(probe_tap),
            probe_clock: u32::from(probe_clock),
            probe_library_result: u32::from(library_result_probe),
            probe_library_fetch: u32::from(library_fetch_probe),
            probe_precision: u32::from(precision_probe),
            observe_precision: u32::from(observe_precision),
            boundary_hold: u32::from(boundary_hold),
            shared_reserved: 0,
            // Filled per attach, in a copy, when the channel is offered.
            shared_section: 0,
            hold_event: 0,
            controller_process: 0,
        };
        let boundary = boundary_hold.then(|| Arc::new(BoundaryLink::new(lease.clone(), nonce)));
        match &boundary {
            Some(link) => link.write_lease()?,
            None => write_atomic(
                &lease,
                &Lease {
                    version: VERSION,
                    nonce,
                    tick_ms: tick(),
                    boundary: None,
                },
            )?,
        }
        let previous_state = std::env::var_os("APPLE_WRAPPER_BRIDGE_STATE");
        let previous_nonce = std::env::var_os("APPLE_WRAPPER_BRIDGE_NONCE");
        // Windows environment mutation is synchronized by the OS. These values
        // are process-local and are inherited only by our snapshot workers.
        unsafe {
            std::env::set_var("APPLE_WRAPPER_BRIDGE_STATE", &state);
            std::env::set_var("APPLE_WRAPPER_BRIDGE_NONCE", nonce.to_string());
        }
        let stop = Arc::new(AtomicBool::new(false));
        let flag = stop.clone();
        let state_copy = state.clone();
        let lease_copy = lease.clone();
        let link = boundary.clone();
        let worker = thread::spawn(move || {
            let mut last_error = String::new();
            let mut last_ready = None;
            let mut next_attach = 0u64;
            while !flag.load(Ordering::Acquire) {
                let _ = match &link {
                    Some(link) => link.write_lease(),
                    None => write_atomic(
                        &lease_copy,
                        &Lease {
                            version: VERSION,
                            nonce,
                            tick_ms: tick(),
                            boundary: None,
                        },
                    ),
                };
                if tick() >= next_attach {
                    next_attach = tick() + 2000;
                    match find_agent().and_then(|pid| {
                        pid.ok_or_else(|| {
                            "Waiting for one Apple audio agent in this Windows session".into()
                        })
                    }) {
                        Ok(pid) => {
                            let created = process_created(pid).unwrap_or(0);
                            let ready = bounded_state(&state_copy).is_some_and(|bytes| {
                                observer_frame_ready(&bytes, nonce, pid, created, tick())
                            });
                            if ready {
                                if last_ready != Some((pid, created)) || !last_error.is_empty() {
                                    eprintln!(
                                        "{}",
                                        serde_json::json!({"event":"source_observer_ready","tick_ms":tick(),
                                        "agent_pid":pid,"agent_created":created,"observer_nonce":nonce,
                                        "recovered_from":(!last_error.is_empty()).then_some(last_error.as_str())})
                                    );
                                }
                                last_ready = Some((pid, created));
                                last_error.clear();
                            } else if last_ready.take().is_some() {
                                eprintln!(
                                    "{}",
                                    serde_json::json!({"event":"source_observer_unavailable","tick_ms":tick(),"agent_pid":pid,"retry_ms":2000})
                                );
                            }
                            if !ready
                                && let Err(error) = attach(pid, &copied, &config, link.as_deref())
                            {
                                let error = error.to_string();
                                if error != last_error {
                                    eprintln!(
                                        "{}",
                                        serde_json::json!({"event":if error.contains("status 104") {"source_observer_attach_deferred"}else{"source_observer_attach_failed"},
                                        "tick_ms":tick(),"agent_pid":pid,"reason":error,"retry_ms":2000})
                                    );
                                    last_error = error;
                                }
                            }
                        }
                        Err(error) => {
                            last_ready = None;
                            let error = error.to_string();
                            if error != last_error {
                                eprintln!(
                                    "{}",
                                    serde_json::json!({"event":"source_observer_waiting_for_agent","tick_ms":tick(),"reason":error,"retry_ms":2000})
                                );
                                last_error = error;
                            }
                        }
                    }
                }
                // Woken early when a change left its lease-file write here.
                match &link {
                    Some(link) => {
                        link.wait_file_due(Duration::from_millis(300));
                    }
                    None => thread::sleep(Duration::from_millis(300)),
                }
            }
            match &link {
                Some(link) => link.withdraw(),
                None => {
                    let _ = std::fs::remove_file(&lease_copy);
                }
            }
        });
        eprintln!(
            "{}",
            serde_json::json!({"event":"source_observer_started",
            "protocol_version":VERSION,"observer_nonce":nonce,"controller_pid":controller,
            "state_path":state,"lease_path":lease,"tick_ms":tick(),
            "metadata_only":!probe_tap && !probe_clock,"boundary_hold":boundary_hold,"library_fetch_probe":library_fetch_probe,"library_result_probe":library_result_probe,"precision_probe":precision_probe,"observe_precision":observe_precision})
        );
        Ok(Self {
            stop,
            boundary,
            worker: Some(worker),
            state,
            lease,
            previous_state,
            previous_nonce,
            nonce,
            stopped_verified: false,
            library_fetch_probe,
            library_result_probe,
            precision_probe,
            observe_precision,
        })
    }
}
impl Drop for Guard {
    fn drop(&mut self) {
        if let Err(error) = self.stop_observing() {
            eprintln!("{error}");
        }
        unsafe {
            match &self.previous_state {
                Some(s) => std::env::set_var("APPLE_WRAPPER_BRIDGE_STATE", s),
                None => std::env::remove_var("APPLE_WRAPPER_BRIDGE_STATE"),
            };
            match &self.previous_nonce {
                Some(s) => std::env::set_var("APPLE_WRAPPER_BRIDGE_NONCE", s),
                None => std::env::remove_var("APPLE_WRAPPER_BRIDGE_NONCE"),
            };
        }
    }
}
impl Guard {
    pub fn stop_observing(&mut self) -> Result<()> {
        if self.stopped_verified {
            return Ok(());
        }
        let requested_tick = tick();
        self.stop.store(true, Ordering::Release);
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
        if let Some(link) = &self.boundary {
            link.withdraw();
        }
        let _ = std::fs::remove_file(&self.lease);
        let admitted = bounded_state(&self.state)
            .and_then(|bytes| serde_json::from_slice::<Frame>(&bytes).ok())
            .filter(|frame| {
                frame.version == VERSION
                    && frame.nonce == self.nonce
                    && frame.agent_pid != 0
                    && frame.agent_created != 0
            })
            .and_then(|frame| {
                let identity =
                    crate::apple_agent_identity::VerifiedAgent::open(frame.agent_pid).ok()?;
                (identity.created == frame.agent_created)
                    .then_some(((frame.agent_pid, frame.agent_created), identity))
            });
        let expected = admitted.as_ref().map(|(scope, _)| *scope);
        // Give the observer a bounded chance to disable its hooks. On process
        // termination the lease independently expires, even without this Drop.
        for _ in 0..10 {
            let stopped = bounded_state(&self.state).is_some_and(|bytes| {
                confirmed_stopped(&bytes, self.nonce, tick(), expected, requested_tick)
                    && (!self.library_fetch_probe
                        || serde_json::from_slice::<Frame>(&bytes)
                            .is_ok_and(|frame| frame.library_fetch.is_some()))
                    && (!self.library_result_probe
                        || serde_json::from_slice::<Frame>(&bytes)
                            .is_ok_and(|frame| frame.library_result.is_some()))
                    && (!self.precision_probe
                        || serde_json::from_slice::<Frame>(&bytes)
                            .is_ok_and(|frame| frame.precision.is_some()))
                    && (!self.observe_precision
                        || serde_json::from_slice::<Frame>(&bytes).is_ok_and(|frame| {
                            frame
                                .auxiliary_precision
                                .as_ref()
                                .is_some_and(|r| r.stopped_verified())
                        }))
            });
            if stopped {
                self.stopped_verified = true;
                eprintln!(
                    "{}",
                    serde_json::json!({"event":"source_observer_stopped","verified":true,"tick_ms":tick(),"shutdown_requested_tick_ms":requested_tick,
                    "observer_nonce":self.nonce,"expected_agent_pid":expected.map(|s|s.0),
                    "expected_agent_created":expected.map(|s|s.1),"lease_removed":self.lease.try_exists().is_ok_and(|exists|!exists)})
                );
                return Ok(());
            }
            thread::sleep(Duration::from_millis(200));
        }
        eprintln!(
            "{}",
            serde_json::json!({"event":"source_observer_stopped","verified":false,"tick_ms":tick(),"shutdown_requested_tick_ms":requested_tick,
            "observer_nonce":self.nonce,"expected_agent_pid":expected.map(|s|s.0),
            "expected_agent_created":expected.map(|s|s.1),"lease_removed":self.lease.try_exists().is_ok_and(|exists|!exists)})
        );
        Err("Source observer stop is not confirmed by a fresh matching acknowledgement; lease expiry remains active.".into())
    }
}
/// A live matcher rewrites its lease every 300 ms and the lease expires after
/// `LEASE_MS`, so one untouched for ten minutes was left by a matcher that
/// crashed before removing it. State files are kept much longer because
/// diagnostics read a finished run's final stop acknowledgement.
const EXPIRED_LEASE_AGE: Duration = Duration::from_secs(10 * 60);
const EXPIRED_STATE_AGE: Duration = Duration::from_secs(7 * 24 * 60 * 60);

fn expired_runtime_file(name: &str, age: Duration) -> bool {
    if !name.ends_with(".json") {
        return false;
    }
    if name.starts_with("lease-") {
        age > EXPIRED_LEASE_AGE
    } else if name.starts_with("state-") {
        age > EXPIRED_STATE_AGE
    } else {
        false
    }
}

/// Best effort: leftovers only cost disk space and directory scans.
fn prune_expired_runtime_files(runtime: &Path, now: SystemTime) {
    let Ok(entries) = std::fs::read_dir(runtime) else {
        return;
    };
    for entry in entries.flatten().take(4096) {
        let Ok(metadata) = entry.metadata() else {
            continue;
        };
        let Some(age) = metadata
            .modified()
            .ok()
            .and_then(|modified| now.duration_since(modified).ok())
        else {
            continue;
        };
        if metadata.is_file() && expired_runtime_file(&entry.file_name().to_string_lossy(), age) {
            let _ = std::fs::remove_file(entry.path());
        }
    }
}

fn bounded_state(path: &Path) -> Option<Vec<u8>> {
    let mut bytes = Vec::new();
    std::fs::File::open(path)
        .ok()?
        .take(8193)
        .read_to_end(&mut bytes)
        .ok()?;
    (bytes.len() <= 8192).then_some(bytes)
}
fn confirmed_stopped(
    bytes: &[u8],
    nonce: u64,
    now: u64,
    expected: Option<(u32, u64)>,
    requested_tick: u64,
) -> bool {
    if bytes.len() > 8192 || expected.is_none_or(|(pid, created)| pid == 0 || created == 0) {
        return false;
    }
    serde_json::from_slice::<Frame>(bytes).is_ok_and(|f| {
        f.version == VERSION
            && f.nonce == nonce
            && nonce != 0
            && f.status == "stopped"
            && Some((f.agent_pid, f.agent_created)) == expected
            && f.tick_ms >= requested_tick
            && f.active_queues == 0
            && f.source_hz.is_none()
            && f.codec == 0
            && f.queue_epoch == 0
            && f.encoded_format.is_none()
            && f.timing.is_none()
            && f.tap.is_none_or(|tap| !tap.active)
            && usize::from(f.library_fetch.is_some())
                + usize::from(f.library_result.is_some())
                + usize::from(f.precision.is_some())
                <= 1
            && f.library_fetch.as_ref().is_none_or(|r| {
                !r.active
                    && !r.hook_enabled
                    && r.pinned_image_verified
                    && r.metadata_only
                    && r.requests_seen == r.calls_forwarded
                    && !r.raw_request_saved
                    && !r.result_observed
                    && !r.account_or_identity_verified
                    && !r.native_actions_requested
                    && !r.supported_request_schema_verified
                    && !r.query_key_semantics_verified
            })
            && f.library_result
                .as_ref()
                .is_none_or(|r| r.stopped_verified())
            && f.precision.as_ref().is_none_or(|r| r.stopped_verified())
            && f.auxiliary_precision
                .as_ref()
                .is_none_or(|r| r.stopped_verified())
            && f.tick_ms <= now
            && now - f.tick_ms <= 5000
    })
}
#[cfg(test)]
mod stop_tests {
    use super::*;
    #[test]
    fn only_expired_leases_and_week_old_state_files_are_pruned() {
        let minute = Duration::from_secs(60);
        let day = Duration::from_secs(24 * 60 * 60);
        // A live matcher refreshes its lease several times a second.
        assert!(!expired_runtime_file("lease-12-ab.json", minute));
        assert!(expired_runtime_file("lease-12-ab.json", 11 * minute));
        // A finished run's acknowledgement stays readable for diagnostics.
        assert!(!expired_runtime_file("state-12-ab.json", day));
        assert!(expired_runtime_file("state-12-ab.json", 8 * day));
        // The runtime DLL copy and unrelated files are never touched.
        assert!(!expired_runtime_file("apple_source_bridge.dll", 30 * day));
        assert!(!expired_runtime_file("lease-12-ab.json.pending", 30 * day));
        assert!(!expired_runtime_file("notes.json", 30 * day));
    }
    #[test]
    fn pruning_removes_crashed_leases_but_keeps_fresh_files() {
        let directory = std::env::temp_dir().join(format!(
            "apple-wrapper-runtime-prune-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir(&directory).unwrap();
        for name in [
            "lease-1-a.json",
            "state-1-a.json",
            "apple_source_bridge.dll",
        ] {
            std::fs::write(directory.join(name), b"{}").unwrap();
        }
        // Seen from an hour later, only the abandoned lease has expired.
        prune_expired_runtime_files(&directory, SystemTime::now() + Duration::from_secs(3600));
        assert!(!directory.join("lease-1-a.json").exists());
        assert!(directory.join("state-1-a.json").exists());
        assert!(directory.join("apple_source_bridge.dll").exists());
        prune_expired_runtime_files(&directory, SystemTime::now());
        assert!(directory.join("state-1-a.json").exists());
        std::fs::remove_dir_all(&directory).unwrap();
    }
    #[test]
    fn supplemental_stop_ack_requires_its_callbacks_to_drain() {
        use apple_wrapper_probe::precision_observation::PrecisionReport;
        let report = PrecisionReport {
            pinned_image_verified: true,
            hook_installed: true,
            ..Default::default()
        };
        let frame = serde_json::json!({"version":VERSION,"nonce":42,"agent_pid":1,"agent_created":1,"tick_ms":1000,
            "active_queues":0,"source_hz":null,"codec":0,"queue_epoch":0,"status":"stopped","auxiliary_precision":report});
        let check = |f: &serde_json::Value| {
            confirmed_stopped(&serde_json::to_vec(f).unwrap(), 42, 1100, Some((1, 1)), 900)
        };
        assert!(check(&frame));
        for (key, value) in [
            ("active", serde_json::json!(true)),
            ("hook_enabled", serde_json::json!(true)),
            ("in_flight_calls", serde_json::json!(1)),
            ("calls_seen", serde_json::json!(1)),
            ("source_precision_verified", serde_json::json!(true)),
        ] {
            let mut bad = frame.clone();
            bad["auxiliary_precision"][key] = value;
            assert!(!check(&bad));
        }
    }
    #[test]
    fn observer_readiness_requires_current_generation_fresh_nonterminal_state() {
        let frame = serde_json::json!({"version":VERSION,"nonce":42,"agent_pid":7,"agent_created":8,
            "tick_ms":1000,"active_queues":0,"source_hz":null,"codec":0,"queue_epoch":0,"status":"waiting_for_audio_queue:known=0"});
        let check = |value: &serde_json::Value, created, now| {
            observer_frame_ready(&serde_json::to_vec(value).unwrap(), 42, 7, created, now)
        };
        assert!(check(&frame, 8, 1100));
        assert!(!check(&frame, 9, 1100));
        assert!(!check(&frame, 0, 1100));
        assert!(!check(&frame, 8, 999));
        assert!(!check(&frame, 8, 2500));
        for status in ["stopping", "stopped", "stop_failed", ""] {
            let mut bad = frame.clone();
            bad["status"] = serde_json::json!(status);
            assert!(!check(&bad, 8, 1100));
        }
        let mut other = frame.clone();
        other["nonce"] = serde_json::json!(43);
        assert!(!check(&other, 8, 1100));
        other = frame.clone();
        other["agent_pid"] = serde_json::json!(9);
        assert!(!check(&other, 8, 1100));
    }
    #[test]
    fn precision_stop_requires_drained_redacted_report_and_exclusive_mode() {
        use apple_wrapper_probe::precision_observation::PrecisionReport;
        let report = PrecisionReport {
            pinned_image_verified: true,
            hook_installed: true,
            ..Default::default()
        };
        let frame = serde_json::json!({"version":VERSION,"nonce":42,"agent_pid":1,
            "agent_created":1,"tick_ms":1000,"active_queues":0,"source_hz":null,"codec":0,
            "queue_epoch":0,"status":"stopped","precision":report});
        let check = |f: &serde_json::Value| {
            confirmed_stopped(&serde_json::to_vec(f).unwrap(), 42, 1100, Some((1, 1)), 900)
        };
        assert!(check(&frame));
        for (field, value) in [
            ("active", serde_json::json!(true)),
            ("hook_enabled", serde_json::json!(true)),
            ("in_flight_calls", serde_json::json!(1)),
            ("calls_seen", serde_json::json!(1)),
            ("cookie_payload_read", serde_json::json!(true)),
            ("raw_pointer_saved", serde_json::json!(true)),
            ("queue_association_verified", serde_json::json!(true)),
            ("source_precision_verified", serde_json::json!(true)),
            ("native_actions_requested", serde_json::json!(true)),
        ] {
            let mut bad = frame.clone();
            bad["precision"][field] = value;
            assert!(!check(&bad), "accepted invalid {field}");
        }
        let mut mixed = frame.clone();
        mixed["library_result"] = serde_json::to_value(
            apple_wrapper_probe::library_result_observation::LibraryResultReport::default(),
        )
        .unwrap();
        assert!(!check(&mixed));
    }
    #[test]
    fn result_stop_requires_disabled_drained_unprivileged_report() {
        use apple_wrapper_probe::library_result_observation::LibraryResultReport;
        let report = LibraryResultReport {
            pinned_image_verified: true,
            hook_installed: true,
            ..Default::default()
        };
        let frame = serde_json::json!({"version":VERSION,"nonce":42,"agent_pid":1,
            "agent_created":1,"tick_ms":1000,"active_queues":0,"source_hz":null,"codec":0,
            "queue_epoch":0,"status":"stopped","library_result":report});
        let check = |frame: &serde_json::Value| {
            confirmed_stopped(
                &serde_json::to_vec(frame).unwrap(),
                42,
                1100,
                Some((1, 1)),
                900,
            )
        };
        assert!(check(&frame));
        for (key, value) in [
            ("active", serde_json::json!(true)),
            ("hook_enabled", serde_json::json!(true)),
            ("in_flight_calls", serde_json::json!(1)),
            ("calls_seen", serde_json::json!(1)),
            ("raw_result_saved", serde_json::json!(true)),
            ("request_association_verified", serde_json::json!(true)),
            ("supported_result_schema_verified", serde_json::json!(true)),
        ] {
            let mut bad = frame.clone();
            bad["library_result"][key] = value;
            assert!(!check(&bad), "accepted invalid {key}");
        }
    }
    #[test]
    fn library_stop_requires_disabled_drained_metadata_only_report() {
        use apple_wrapper_probe::library_query_request::LibraryFetchReport;
        let report = LibraryFetchReport {
            pinned_image_verified: true,
            hook_installed: true,
            requests_seen: 4,
            calls_forwarded: 4,
            ..Default::default()
        };
        let mut frame = serde_json::json!({"version":VERSION,"nonce":42,"agent_pid":1,
            "agent_created":1,"tick_ms":1000,"active_queues":0,"source_hz":null,
            "codec":0,"queue_epoch":0,"status":"stopped","timing":null,"tap":null,
            "library_fetch":report});
        let check = |f: &serde_json::Value| {
            confirmed_stopped(
                &serde_json::to_vec(f).unwrap(),
                42,
                1100,
                Some((1, 1)),
                1000,
            )
        };
        assert!(check(&frame));
        // Installed-but-disabled retained trampoline is a successful stop.
        for (field, value) in [
            ("active", serde_json::json!(true)),
            ("hook_enabled", serde_json::json!(true)),
            ("pinned_image_verified", serde_json::json!(false)),
            ("metadata_only", serde_json::json!(false)),
            ("calls_forwarded", serde_json::json!(3)),
            ("raw_request_saved", serde_json::json!(true)),
            ("result_observed", serde_json::json!(true)),
            ("account_or_identity_verified", serde_json::json!(true)),
            ("native_actions_requested", serde_json::json!(true)),
            ("supported_request_schema_verified", serde_json::json!(true)),
            ("query_key_semantics_verified", serde_json::json!(true)),
        ] {
            let mut bad = frame.clone();
            bad["library_fetch"][field] = value;
            assert!(!check(&bad), "accepted invalid {field}");
        }
        frame["library_fetch"]["unexpected_field"] = serde_json::json!(true);
        assert!(!check(&frame));
    }
    #[test]
    fn only_fresh_identity_matched_stop_acknowledgements_allow_recovery() {
        let mut frame = serde_json::json!({"version":VERSION,"nonce":42,"agent_pid":1,
            "agent_created":1,"tick_ms":1000,"active_queues":0,"source_hz":null,
            "codec":0,"queue_epoch":0,"status":"stopped","timing":null,"tap":null});
        let bytes = |v: &serde_json::Value| serde_json::to_vec(v).unwrap();
        assert!(confirmed_stopped(
            &bytes(&frame),
            42,
            1100,
            Some((1, 1)),
            1000
        ));
        assert!(!confirmed_stopped(
            &bytes(&frame),
            43,
            1100,
            Some((1, 1)),
            1000
        ));
        assert!(!confirmed_stopped(
            &bytes(&frame),
            42,
            999,
            Some((1, 1)),
            1000
        ));
        assert!(!confirmed_stopped(
            &bytes(&frame),
            42,
            6001,
            Some((1, 1)),
            1000
        ));
        assert!(!confirmed_stopped(b"", 42, 1100, Some((1, 1)), 1000));
        assert!(!confirmed_stopped(&bytes(&frame), 42, 1100, None, 1000));
        assert!(!confirmed_stopped(
            &bytes(&frame),
            42,
            1100,
            Some((2, 1)),
            1000
        ));
        assert!(!confirmed_stopped(
            &bytes(&frame),
            42,
            1100,
            Some((1, 2)),
            1000
        ));
        assert!(!confirmed_stopped(
            &bytes(&frame),
            42,
            1100,
            Some((1, 1)),
            1001
        ));
        for (field, value) in [
            ("active_queues", serde_json::json!(1)),
            ("source_hz", serde_json::json!(48000)),
            ("codec", serde_json::json!(1)),
            ("queue_epoch", serde_json::json!(1)),
        ] {
            let mut invalid = frame.clone();
            invalid[field] = value;
            assert!(!confirmed_stopped(
                &bytes(&invalid),
                42,
                1100,
                Some((1, 1)),
                1000
            ));
        }
        frame["status"] = serde_json::json!("stop_failed");
        assert!(!confirmed_stopped(
            &bytes(&frame),
            42,
            1100,
            Some((1, 1)),
            1000
        ));
    }
}

#[cfg(test)]
mod channel_tests {
    use super::*;
    use std::time::Instant;
    use windows::Win32::Foundation::GetHandleInformation;

    const AGENT: (u32, u64) = (7, 70);
    /// Generous bound for "at once": tests share the machine.
    const PROMPT: Duration = Duration::from_millis(50);

    fn temp_path(name: &str) -> PathBuf {
        std::env::temp_dir().join(format!(
            "applewrapper-channel-{name}-{}-{}.json",
            std::process::id(),
            SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ))
    }

    /// A lease path whose folder does not exist, so file writes always fail.
    fn unwritable() -> PathBuf {
        temp_path("missing-folder").join("lease.json")
    }

    fn shared(link: &BoundaryLink) -> &SharedLink {
        link.shared.as_ref().unwrap()
    }

    fn lease_seq(link: &BoundaryLink) -> u64 {
        shared(link).view().lease.seq.load(Ordering::Acquire)
    }

    fn open(value: u64) -> bool {
        let mut flags = 0;
        unsafe { GetHandleInformation(HANDLE(value as *mut c_void), &mut flags) }.is_ok()
    }

    /// Pretend the expected agent's observer serves through the channel.
    fn serve(link: &BoundaryLink) {
        link.expect_agent(AGENT.0, AGENT.1);
        let view = shared(link).view();
        view.hold
            .store(&BoundaryReport::default(), AGENT.0, AGENT.1);
        view.header
            .observer_state
            .store(OBSERVER_SERVING, Ordering::Release);
        view.header
            .observer_tick_ms
            .store(tick(), Ordering::Release);
    }

    #[test]
    fn a_release_reaches_shared_memory_even_when_the_file_cannot_be_written() {
        let link = BoundaryLink::for_tests_shared(unwritable());
        link.expect_agent(AGENT.0, AGENT.1);
        let before = lease_seq(&link);
        // Written to the section, but no observer serves through it, so the
        // release reports no shared publish time and wrote the file itself.
        assert_eq!(
            link.release(3, 1000, 2000, Some(44100), AGENT),
            Published::default()
        );
        assert!(lease_seq(&link) > before);
        let lease = shared(&link).view().lease.load().unwrap();
        assert_eq!((lease.released_epoch, lease.matched_source_hz), (3, 44100));
        assert_eq!(
            (lease.released_since_ms, lease.released_since_qpc_us),
            (1000, 2000)
        );
        assert_eq!((lease.agent_pid, lease.agent_created), AGENT);
        // A release for another agent never reaches this agent's lease.
        link.release(4, 1000, 2000, None, (8, 80));
        assert_eq!(shared(&link).view().lease.load().unwrap().released_epoch, 3);
        // Binding another agent clears the release.
        link.expect_agent(8, 80);
        assert_eq!(shared(&link).view().lease.load().unwrap().released_epoch, 0);
        assert_eq!(
            shared(&link)
                .view()
                .lease
                .load()
                .unwrap()
                .released_since_qpc_us,
            0
        );
    }

    #[test]
    fn resetting_a_release_clears_the_file_and_shared_hold_stamps() {
        let path = temp_path("reset-release-stamps");
        let link = BoundaryLink::for_tests_shared(path.clone());
        link.expect_agent(AGENT.0, AGENT.1);
        link.release(3, 1000, 2000, Some(44100), AGENT);
        link.reset_released();
        let shared = shared(&link).view().lease.load().unwrap();
        assert_eq!(
            (
                shared.released_epoch,
                shared.released_since_ms,
                shared.released_since_qpc_us
            ),
            (0, 0, 0)
        );
        let file: Lease = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        let file = file.boundary.unwrap();
        assert_eq!(
            (
                file.released_epoch,
                file.released_since_ms,
                file.released_since_qpc_us
            ),
            (0, 0, 0)
        );
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn a_slow_file_write_never_delays_the_shared_release() {
        let link = BoundaryLink::for_tests_shared(unwritable());
        link.expect_agent(AGENT.0, AGENT.1);
        let (locked_tx, locked_rx) = std::sync::mpsc::channel();
        thread::scope(|scope| {
            scope.spawn(|| {
                let _file = link.withdrawn.lock().unwrap();
                locked_tx.send(()).unwrap();
                thread::sleep(Duration::from_millis(100));
            });
            locked_rx.recv().unwrap();
            let began = Instant::now();
            scope.spawn(|| link.release(5, 1000, 2000, None, AGENT));
            while shared(&link).view().lease.load().unwrap().released_epoch != 5 {
                assert!(began.elapsed() < Duration::from_secs(5));
                thread::yield_now();
            }
            assert!(began.elapsed() < PROMPT, "{:?}", began.elapsed());
        });
    }

    #[test]
    fn a_withdrawn_link_writes_nothing_more() {
        let path = temp_path("withdrawn");
        let link = BoundaryLink::for_tests_shared(path.clone());
        link.expect_agent(AGENT.0, AGENT.1);
        link.set_matched(48000);
        assert!(path.exists());
        link.withdraw();
        assert!(!path.exists());
        let view = shared(&link).view();
        assert_eq!(view.header.withdrawn.load(Ordering::Acquire), 1);
        assert_eq!(view.lease.load().unwrap().tick_ms, 0);
        let seq = lease_seq(&link);
        link.set_matched(96000);
        link.release(9, 1000, 2000, Some(44100), AGENT);
        let _ = link.write_lease();
        link.expect_agent(AGENT.0, AGENT.1);
        assert_eq!(lease_seq(&link), seq);
        assert!(!path.exists());
    }

    #[test]
    fn the_channel_serves_only_the_expected_fresh_agent() {
        let view = SharedBoundary::boxed();
        let now = 10_000;
        let serving = |view: &SharedBoundary, pid, created, beat| {
            view.hold.store(&BoundaryReport::default(), pid, created);
            view.header
                .observer_state
                .store(OBSERVER_SERVING, Ordering::Release);
            view.header.observer_tick_ms.store(beat, Ordering::Release);
        };
        serving(&view, AGENT.0, AGENT.1, now - 10);
        let served = Snap::Serving(BoundaryView {
            agent_pid: AGENT.0,
            agent_created: AGENT.1,
            boundary: Some(BoundaryReport::default()),
            via_shared: true,
        });
        assert_eq!(shared_snapshot(&view, Some(AGENT), || now), served);
        assert_eq!(shared_snapshot(&view, None, || now), Snap::NotServing);
        // Another agent's leftover data.
        assert_eq!(
            shared_snapshot(&view, Some((AGENT.0, AGENT.1 + 1)), || now),
            Snap::NotServing
        );
        // Stopped, stale or future heartbeats.
        for beat in [0, now - MAX_AGE_MS - 1, now + 1] {
            serving(&view, AGENT.0, AGENT.1, beat);
            assert_eq!(
                shared_snapshot(&view, Some(AGENT), || now),
                Snap::NotServing,
                "{beat}"
            );
        }
        serving(&view, AGENT.0, AGENT.1, now);
        view.header.observer_state.store(
            apple_wrapper_probe::bridge_protocol::OBSERVER_STOPPED,
            Ordering::Release,
        );
        assert_eq!(
            shared_snapshot(&view, Some(AGENT), || now),
            Snap::NotServing
        );
        // A hold block being written: busy, never the file.
        serving(&view, AGENT.0, AGENT.1, now);
        view.hold.seq.fetch_or(1, Ordering::AcqRel);
        assert_eq!(shared_snapshot(&view, Some(AGENT), || now), Snap::Busy);
        // Without a channel, always the file.
        let link = BoundaryLink::for_tests(temp_path("no-channel"));
        assert_eq!(link.snapshot(), Snap::NotServing);
    }

    #[test]
    fn remote_handles_are_closed_only_when_the_observer_cannot_own_them() {
        let link = BoundaryLink::for_tests_shared(temp_path("handles"));
        let shared = shared(&link);
        let own = || unsafe {
            Handle(
                OpenProcess(
                    PROCESS_DUP_HANDLE | PROCESS_QUERY_LIMITED_INFORMATION,
                    false,
                    GetCurrentProcessId(),
                )
                .unwrap(),
            )
        };
        let duplicate_all = |dup: &Handle| -> [u64; 3] {
            [
                duplicate_into(
                    dup.0,
                    shared.section.0,
                    SECTION_MAP_READ.0 | SECTION_MAP_WRITE.0,
                )
                .unwrap(),
                duplicate_into(dup.0, shared.event.0, EVENT_MODIFY_STATE.0).unwrap(),
                duplicate_into(
                    dup.0,
                    unsafe { GetCurrentProcess() },
                    PROCESS_SYNCHRONIZE.0 | PROCESS_QUERY_LIMITED_INFORMATION.0,
                )
                .unwrap(),
            ]
        };
        let dup = own();
        let values = duplicate_all(&dup);
        assert!(values.into_iter().all(open));
        unsafe {
            // The masks: the section maps read-write, the event can be set
            // but not waited on, and the process can be waited on.
            let mapped = MapViewOfFile(
                HANDLE(values[0] as *mut c_void),
                FILE_MAP_READ | FILE_MAP_WRITE,
                0,
                0,
                SHARED_SECTION_BYTES,
            );
            assert!(!mapped.Value.is_null());
            let _ = UnmapViewOfFile(mapped);
            assert!(SetEvent(HANDLE(values[1] as *mut c_void)).is_ok());
            assert_ne!(
                WaitForSingleObject(HANDLE(values[1] as *mut c_void), 0),
                WAIT_OBJECT_0
            );
            assert_eq!(
                WaitForSingleObject(HANDLE(values[2] as *mut c_void), 0),
                windows::Win32::Foundation::WAIT_TIMEOUT // This process is running.
            );
        }
        drop(RemoteHandles {
            dup,
            values,
            armed: true,
        });
        assert!(!values.into_iter().any(open));
        let dup = own();
        let values = duplicate_all(&dup);
        let mut remote = RemoteHandles {
            dup,
            values,
            armed: true,
        };
        remote.disarm();
        drop(remote);
        assert!(values.into_iter().all(open));
        for value in values {
            unsafe {
                let _ = CloseHandle(HANDLE(value as *mut c_void));
            }
        }
        // Who closes them after each outcome.
        assert!(!closes_remote_handles(&Ok(0)));
        assert!(closes_remote_handles(&Ok(104)));
        assert!(closes_remote_handles(&Err(not_started(
            "CreateRemoteThread"
        ))));
        assert!(!closes_remote_handles(&Err(unknown("timed out"))));
    }

    #[test]
    fn the_file_write_is_deferred_only_while_the_channel_serves() {
        let path = temp_path("gating");
        let link = BoundaryLink::for_tests_shared(path.clone());
        // The section exists but no observer adopted it: file mode, so the
        // release has no shared publish time.
        assert_eq!(
            link.release(1, 1000, 2000, Some(48000), AGENT),
            Published::default()
        );
        assert!(path.exists());
        std::fs::remove_file(&path).unwrap();
        serve(&link);
        assert!(link.serving().is_some());
        let before = qpc_us();
        let published = link.release(2, 1000, 2000, Some(96000), AGENT);
        let after = qpc_us();
        assert!(published.file_deferred);
        assert!((before..=after).contains(&published.shm_qpc_us));
        assert!(!path.exists());
        let began = Instant::now();
        assert!(link.wait_file_due(Duration::from_secs(5)));
        assert!(began.elapsed() < Duration::from_secs(1));
        // Consumed: the next wait runs to its timeout.
        assert!(!link.wait_file_due(Duration::from_millis(1)));
        assert_eq!(
            shared(&link).view().lease.load().unwrap().matched_source_hz,
            96000
        );
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn the_kill_switch_creates_no_channel() {
        assert!(file_only_value(Some(std::ffi::OsStr::new("1"))));
        for value in ["0", "", "true", " 1"] {
            assert!(!file_only_value(Some(std::ffi::OsStr::new(value))));
        }
        assert!(!file_only_value(None));
        let path = temp_path("switch");
        let link = BoundaryLink::choose(path.clone(), 1, true);
        assert!(link.shared.is_none());
        assert_eq!(link.file_only_reason, "file_only_switch");
        assert!(matches!(link.snapshot(), Snap::NotServing));
        // Every release is written to the file here, with no shared time.
        assert_eq!(
            link.release(1, 1000, 2000, Some(48000), AGENT),
            Published::default()
        );
        assert!(path.exists());
        let _ = std::fs::remove_file(&path);
        // Without the switch the channel is created.
        let link = BoundaryLink::choose(path.clone(), 1, false);
        assert!(link.shared.is_some());
        assert_eq!(link.file_only_reason, "");
        let _ = std::fs::remove_file(&path);
    }
}

fn runtime_root() -> Result<PathBuf> {
    use windows::Win32::{
        System::Com::CoTaskMemFree,
        UI::Shell::{FOLDERID_LocalAppData, KF_FLAG_DEFAULT, SHGetKnownFolderPath},
    };
    let value = unsafe { SHGetKnownFolderPath(&FOLDERID_LocalAppData, KF_FLAG_DEFAULT, None)? };
    let text = unsafe { value.to_string() };
    unsafe { CoTaskMemFree(Some(value.0.cast())) };
    Ok(PathBuf::from(text?)
        .join("WindowsLosslessSwitcher")
        .join("native-runtime"))
}
