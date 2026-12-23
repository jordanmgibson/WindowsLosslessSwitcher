//! Shared installed Apple Music agent identity, independent of observer/capture.
//! Retains a process handle and revalidates creation, canonical image, session
//! and current-user admission. It does not activate, control or inspect media.
use std::path::{Path, PathBuf};
use windows::{
    Win32::{
        Foundation::{CloseHandle, FILETIME, HANDLE, STILL_ACTIVE},
        Security::{EqualSid, GetTokenInformation, TOKEN_QUERY, TOKEN_USER, TokenUser},
        System::{
            Com::CoTaskMemFree,
            RemoteDesktop::ProcessIdToSessionId,
            Threading::{
                GetCurrentProcess, GetCurrentProcessId, GetExitCodeProcess, GetProcessId,
                GetProcessTimes, OpenProcess, OpenProcessToken, PROCESS_NAME_WIN32,
                PROCESS_QUERY_LIMITED_INFORMATION, QueryFullProcessImageNameW,
            },
        },
        UI::Shell::{FOLDERID_ProgramFiles, KF_FLAG_DEFAULT, SHGetKnownFolderPath},
    },
    core::{Error, HRESULT, PWSTR, Result},
};

fn fail(message: &'static str) -> Error {
    Error::new(HRESULT(0x8000_4005u32 as i32), message)
}
struct Handle(HANDLE);
impl Drop for Handle {
    fn drop(&mut self) {
        let _ = unsafe { CloseHandle(self.0) };
    }
}

fn package_name(name: &str) -> bool {
    let Some(version) = name
        .strip_prefix("AppleInc.AppleMusicWin_")
        .and_then(|name| name.strip_suffix("_x64__nzyj5cx40ttqa"))
    else {
        return false;
    };
    let mut count = 0;
    for part in version.split('.') {
        if part.is_empty()
            || part.len() > 10
            || !part.bytes().all(|byte| byte.is_ascii_digit())
            || part.parse::<u32>().is_err()
        {
            return false;
        }
        count += 1;
    }
    count == 4
}

fn installed_agent(path: &Path, program_files: &Path) -> bool {
    path.file_name()
        .is_some_and(|name| name.eq_ignore_ascii_case("AMPLibraryAgent.exe"))
        && path
            .parent()
            .and_then(Path::file_name)
            .and_then(|name| name.to_str())
            .is_some_and(package_name)
        && path.parent().and_then(Path::parent).is_some_and(|parent| {
            parent
                .as_os_str()
                .eq_ignore_ascii_case(program_files.join("WindowsApps").as_os_str())
        })
}

fn program_files() -> Result<PathBuf> {
    let text = unsafe { SHGetKnownFolderPath(&FOLDERID_ProgramFiles, KF_FLAG_DEFAULT, None)? };
    let result = unsafe { text.to_string() };
    unsafe { CoTaskMemFree(Some(text.0.cast())) };
    PathBuf::from(result.map_err(|_| fail("Program Files path is invalid"))?)
        .canonicalize()
        .map_err(|_| fail("Program Files path cannot be resolved"))
}

fn image_path(process: HANDLE) -> Result<PathBuf> {
    let mut buffer = [0u16; 32768];
    let mut length = buffer.len() as u32;
    unsafe {
        QueryFullProcessImageNameW(
            process,
            PROCESS_NAME_WIN32,
            PWSTR(buffer.as_mut_ptr()),
            &mut length,
        )?;
    }
    if length == 0 || length as usize >= buffer.len() {
        return Err(fail("Target image path is invalid"));
    }
    let text = String::from_utf16(&buffer[..length as usize])
        .map_err(|_| fail("Target image path is invalid"))?;
    PathBuf::from(text)
        .canonicalize()
        .map_err(|_| fail("Target image cannot be resolved"))
}

fn creation(process: HANDLE) -> Result<u64> {
    let mut created = FILETIME::default();
    let mut exited = FILETIME::default();
    let mut kernel = FILETIME::default();
    let mut user = FILETIME::default();
    unsafe { GetProcessTimes(process, &mut created, &mut exited, &mut kernel, &mut user)? };
    let value = (u64::from(created.dwHighDateTime) << 32) | u64::from(created.dwLowDateTime);
    if value == 0 {
        return Err(fail("Target creation identity is unavailable"));
    }
    Ok(value)
}

fn same_user(process: HANDLE) -> Result<()> {
    fn token_user(process: HANDLE) -> Result<(Handle, Box<[usize; 512]>)> {
        let mut token = HANDLE::default();
        unsafe { OpenProcessToken(process, TOKEN_QUERY, &mut token)? };
        let token = Handle(token);
        // Alignment is at least that of TOKEN_USER; storage stays owned until
        // both embedded SID pointers have been compared. No SID is persisted.
        let mut bytes = Box::new([0usize; 512]);
        let capacity = std::mem::size_of_val(bytes.as_ref()) as u32;
        let mut returned = 0;
        unsafe {
            GetTokenInformation(
                token.0,
                TokenUser,
                Some(bytes.as_mut_ptr().cast()),
                capacity,
                &mut returned,
            )?;
        }
        if returned < std::mem::size_of::<TOKEN_USER>() as u32 || returned > capacity {
            return Err(fail("Process user identity has an invalid bounded size"));
        }
        Ok((token, bytes))
    }
    let (_target_token, target) = token_user(process)?;
    let (_own_token, own) = token_user(unsafe { GetCurrentProcess() })?;
    let target = unsafe { &*target.as_ptr().cast::<TOKEN_USER>() };
    let own = unsafe { &*own.as_ptr().cast::<TOKEN_USER>() };
    unsafe { EqualSid(target.User.Sid, own.User.Sid) }
        .map_err(|_| fail("Target does not belong to the current Windows user"))
}

pub(crate) struct VerifiedAgent {
    pid: u32,
    process: Handle,
    pub(crate) created: u64,
    path: PathBuf,
    program_files: PathBuf,
    ui: bool,
}
impl VerifiedAgent {
    pub(crate) fn open(pid: u32) -> Result<Self> {
        Self::open_kind(pid, false)
    }
    fn open_kind(pid: u32, ui: bool) -> Result<Self> {
        if pid == 0 || pid == unsafe { GetCurrentProcessId() } {
            return Err(fail("An Apple Music library-agent PID is required"));
        }
        let mut own_session = 0;
        let mut target_session = 0;
        unsafe {
            ProcessIdToSessionId(GetCurrentProcessId(), &mut own_session)?;
            ProcessIdToSessionId(pid, &mut target_session)?;
        }
        if own_session == 0 || own_session != target_session {
            return Err(fail(
                "Target must belong to the current interactive Windows session",
            ));
        }
        let process =
            Handle(unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid)? });
        let program_files = program_files()?;
        let path = image_path(process.0)?;
        if !admitted_image(&path, &program_files, ui) {
            return Err(fail(
                "Target is not the installed Apple Music library agent",
            ));
        }
        same_user(process.0)?;
        let target = Self {
            pid,
            created: creation(process.0)?,
            process,
            path,
            program_files,
            ui,
        };
        target.verify()?;
        Ok(target)
    }

    pub(crate) fn verify_build(&self) -> Result<()> {
        self.verify()?;
        apple_wrapper_probe::installed_build::verify_files(&self.path).map_err(fail)?;
        self.verify()
    }
    pub(crate) fn verify(&self) -> Result<()> {
        let mut exit = 0;
        unsafe { GetExitCodeProcess(self.process.0, &mut exit)? };
        if exit != STILL_ACTIVE.0 as u32
            || unsafe { GetProcessId(self.process.0) } != self.pid
            || creation(self.process.0)? != self.created
        {
            return Err(fail("Target process ended or changed identity"));
        }
        let path = image_path(self.process.0)?;
        if path != self.path || !admitted_image(&path, &self.program_files, self.ui) {
            return Err(fail("Target executable identity changed"));
        }
        // Check the numeric PID still resolves to this held process instance.
        let fresh =
            Handle(unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, self.pid)? });
        if creation(fresh.0)? != self.created || image_path(fresh.0)? != self.path {
            return Err(fail(
                "Target PID no longer resolves to the admitted process",
            ));
        }
        Ok(())
    }

    /// Verify a borrowed handle against this retained admitted process. The
    /// caller retains ownership; this method never closes or duplicates it.
    pub(crate) fn verify_handle(&self, process: HANDLE) -> Result<()> {
        self.verify()?;
        let mut exit = 0;
        unsafe { GetExitCodeProcess(process, &mut exit)? };
        if exit != STILL_ACTIVE.0 as u32
            || unsafe { GetProcessId(process) } != self.pid
            || creation(process)? != self.created
            || image_path(process)? != self.path
        {
            return Err(fail(
                "Borrowed process handle does not match the admitted Apple agent",
            ));
        }
        Ok(())
    }
}
fn admitted_image(path: &Path, program_files: &Path, ui: bool) -> bool {
    if ui {
        apple_wrapper_probe::account_observation::installed_path(path, program_files, false)
    } else {
        installed_agent(path, program_files)
    }
}
pub(crate) struct VerifiedUi(VerifiedAgent);
impl VerifiedUi {
    pub(crate) fn open(pid: u32) -> Result<Self> {
        VerifiedAgent::open_kind(pid, true).map(Self)
    }
    pub(crate) fn created(&self) -> u64 {
        self.0.created
    }
    pub(crate) fn verify(&self) -> Result<()> {
        self.0.verify()
    }
    pub(crate) fn verify_handle(&self, handle: HANDLE) -> Result<()> {
        self.0.verify_handle(handle)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn installed_agent_requires_exact_package_and_executable_shape() {
        let root = Path::new(r"C:\Program Files");
        let valid = root.join(
            r"WindowsApps\AppleInc.AppleMusicWin_1.2.3.4_x64__nzyj5cx40ttqa\AMPLibraryAgent.exe",
        );
        assert!(installed_agent(&valid, root));
        for path in [
            r"C:\Program Files\WindowsApps\AppleInc.AppleMusicWin_1.2.3_x64__nzyj5cx40ttqa\AMPLibraryAgent.exe",
            r"C:\Program Files\WindowsApps\AppleInc.AppleMusicWin_1.2.3.4_x64__other\AMPLibraryAgent.exe",
            r"C:\Program Files\WindowsApps\AppleInc.AppleMusicWin_1.2.3.4_x64__nzyj5cx40ttqa\AppleMusic.exe",
            r"C:\Program Files\WindowsApps\AppleInc.AppleMusicWin_1.2.3.4_x64__nzyj5cx40ttqa\helper\AMPLibraryAgent.exe",
            r"C:\Other\WindowsApps\AppleInc.AppleMusicWin_1.2.3.4_x64__nzyj5cx40ttqa\AMPLibraryAgent.exe",
        ] {
            assert!(!installed_agent(Path::new(path), root));
        }
        assert!(!package_name(
            "AppleInc.AppleMusicWin_1.2.3.4294967296_x64__nzyj5cx40ttqa"
        ));
        assert!(!package_name(
            "AppleInc.AppleMusicWin_1.2.3.a_x64__nzyj5cx40ttqa"
        ));
    }
}
