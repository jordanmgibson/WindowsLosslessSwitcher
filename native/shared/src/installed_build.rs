//! Exact reviewed-image admission. No Apple code is called here.
use std::{
    ffi::c_void,
    fs::OpenOptions,
    io::Read,
    os::windows::fs::{MetadataExt, OpenOptionsExt},
    path::Path,
};

pub const PACKAGE: &str = "AppleInc.AppleMusicWin_1.1792.39942.0_x64__nzyj5cx40ttqa";
const AGENT_HASH: &str = "d79b2562251db7a72e2b44c202eb61a220b10aaeda085295cee3eb0eba54b6f5";
const CAT_HASH: &str = "9d4061b8f482b7f2548079a96bc3b5b30b23f2aebb4d5df444331ba90fe886d8";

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
        secret_len: u32,
        data: *const u8,
        data_len: u32,
        digest: *mut u8,
        digest_len: u32,
    ) -> i32;
    fn BCryptCloseAlgorithmProvider(handle: *mut c_void, flags: u32) -> i32;
    fn BCryptGenRandom(handle: *mut c_void, buffer: *mut u8, len: u32, flags: u32) -> i32;
}
struct Algorithm(*mut c_void);
impl Drop for Algorithm {
    fn drop(&mut self) {
        unsafe {
            BCryptCloseAlgorithmProvider(self.0, 0);
        }
    }
}

pub fn random_nonce() -> Result<u64, &'static str> {
    let mut bytes = [0u8; 8];
    if unsafe { BCryptGenRandom(std::ptr::null_mut(), bytes.as_mut_ptr(), 8, 2) } != 0 {
        return Err("native_random_unavailable");
    }
    let nonce = u64::from_le_bytes(bytes);
    (nonce != 0).then_some(nonce).ok_or("native_random_zero")
}

fn sha256(bytes: &[u8]) -> Result<String, &'static str> {
    let name = [83, 72, 65, 50, 53, 54, 0];
    let mut handle = std::ptr::null_mut();
    if unsafe { BCryptOpenAlgorithmProvider(&mut handle, name.as_ptr(), std::ptr::null(), 0) } != 0
        || handle.is_null()
    {
        return Err("native_hash_unavailable");
    }
    let handle = Algorithm(handle);
    let mut digest = [0u8; 32];
    if unsafe {
        BCryptHash(
            handle.0,
            std::ptr::null(),
            0,
            bytes.as_ptr(),
            bytes.len() as u32,
            digest.as_mut_ptr(),
            32,
        )
    } != 0
    {
        return Err("native_hash_failed");
    }
    Ok(digest.iter().map(|byte| format!("{byte:02x}")).collect())
}

fn image(path: &Path, len: usize, hash: &str) -> Result<(), &'static str> {
    // Disallow write/delete sharing during admission, bound reads to the pinned size,
    // and reject reparse points. Identity admission separately canonicalizes paths.
    let mut file = OpenOptions::new()
        .read(true)
        .share_mode(1)
        .open(path)
        .map_err(|_| "native_build_unreadable")?;
    let before = file.metadata().map_err(|_| "native_build_unreadable")?;
    if !before.is_file() || before.file_attributes() & 0x400 != 0 || before.len() != len as u64 {
        return Err("native_build_not_reviewed");
    }
    let mut bytes = Vec::with_capacity(len);
    Read::by_ref(&mut file)
        .take(len as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| "native_build_unreadable")?;
    let after = file.metadata().map_err(|_| "native_build_unreadable")?;
    if bytes.len() != len
        || before.len() != after.len()
        || before.modified().ok() != after.modified().ok()
        || sha256(&bytes)? != hash
    {
        return Err("native_build_not_reviewed");
    }
    Ok(())
}

pub fn verify_files(agent: &Path) -> Result<(), &'static str> {
    let parent = agent.parent().ok_or("native_build_path_invalid")?;
    if agent
        .file_name()
        .is_none_or(|name| !name.eq_ignore_ascii_case("AMPLibraryAgent.exe"))
        || parent.file_name().is_none_or(|name| name != PACKAGE)
    {
        return Err("native_build_not_reviewed");
    }
    image(agent, 19_101_048, AGENT_HASH)?;
    image(&parent.join("CoreAudioToolbox.dll"), 8_981_968, CAT_HASH)
}

#[cfg(test)]
mod tests {
    #[test]
    fn hash_and_random_are_system_backed() {
        assert_eq!(
            super::sha256(b"abc").unwrap(),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        let first = super::random_nonce().unwrap();
        assert_ne!(first, 0);
        assert_ne!(first, super::random_nonce().unwrap());
    }
    #[test]
    fn arbitrary_paths_are_not_admitted() {
        assert!(super::verify_files(std::path::Path::new(r"C:\Temp\AMPLibraryAgent.exe")).is_err());
    }
}
