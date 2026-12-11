use crate::env;
use sha2::{Digest, Sha256};
use std::{
    ffi::{OsStr, c_void},
    fs, io,
    os::windows::{
        ffi::OsStrExt,
        io::{AsRawHandle, FromRawHandle, OwnedHandle},
    },
    path::{Path, PathBuf},
    ptr::{null, null_mut},
};
use windows_sys::Win32::{
    Foundation::{
        ERROR_ALREADY_EXISTS, ERROR_INSUFFICIENT_BUFFER, ERROR_NO_MORE_ITEMS, FILETIME, HANDLE,
        LocalFree, WAIT_TIMEOUT,
    },
    Security::{
        Authorization::{
            ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW,
            SDDL_REVISION_1,
        },
        Cryptography::{
            CRYPT_INTEGER_BLOB, CRYPTPROTECT_UI_FORBIDDEN, CryptProtectData, CryptUnprotectData,
        },
        DACL_SECURITY_INFORMATION, GetTokenInformation, PROTECTED_DACL_SECURITY_INFORMATION,
        SECURITY_ATTRIBUTES, SetFileSecurityW, TOKEN_QUERY, TOKEN_USER, TokenUser,
    },
    Storage::FileSystem::{
        CreateDirectoryW, MOVEFILE_REPLACE_EXISTING, MOVEFILE_WRITE_THROUGH, MoveFileExW,
    },
    System::Registry::{
        HKEY, HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE, KEY_READ, KEY_SET_VALUE,
        REG_OPTION_NON_VOLATILE, REG_SZ, RRF_RT_REG_DWORD, RRF_RT_REG_SZ, RegCloseKey,
        RegCreateKeyExW, RegEnumValueW, RegGetValueW, RegOpenKeyExW, RegSetValueExW,
    },
    System::Threading::{
        GetCurrentProcess, GetProcessTimes, OpenProcess, OpenProcessToken,
        PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE, WaitForSingleObject,
    },
};
use zeroize::{Zeroize, Zeroizing};

pub mod jobs;
pub use jobs::{spawn_browser, stop_browser};

pub const TOKEN_FILE_HEADER: &[u8] = b"BROWSEHUB_DPAPI_V1\0";
pub const DEFAULT_TOKEN_ENTROPY: &[u8] = b"browsehub-worker token v1";

fn wide(value: impl AsRef<OsStr>) -> Vec<u16> {
    value.as_ref().encode_wide().chain([0]).collect()
}

fn check(result: i32) -> io::Result<()> {
    if result == 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

fn owned_handle(handle: HANDLE) -> io::Result<OwnedHandle> {
    if handle.is_null() || handle == windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE {
        return Err(io::Error::last_os_error());
    }
    Ok(unsafe { OwnedHandle::from_raw_handle(handle) })
}

struct LocalAllocation(*mut c_void);

impl Drop for LocalAllocation {
    fn drop(&mut self) {
        unsafe { LocalFree(self.0) };
    }
}

fn token_sid(process: HANDLE) -> io::Result<String> {
    let mut token = null_mut();
    check(unsafe { OpenProcessToken(process, TOKEN_QUERY, &mut token) })?;
    let token = owned_handle(token)?;
    let mut bytes = 0;
    if unsafe { GetTokenInformation(token.as_raw_handle(), TokenUser, null_mut(), 0, &mut bytes) }
        == 0
    {
        let error = io::Error::last_os_error();
        if error.raw_os_error() != Some(ERROR_INSUFFICIENT_BUFFER as i32) {
            return Err(error);
        }
    }
    let mut buffer = vec![0usize; (bytes as usize).div_ceil(std::mem::size_of::<usize>())];
    check(unsafe {
        GetTokenInformation(
            token.as_raw_handle(),
            TokenUser,
            buffer.as_mut_ptr().cast(),
            bytes,
            &mut bytes,
        )
    })?;
    let token_user = unsafe { &*buffer.as_ptr().cast::<TOKEN_USER>() };
    let mut sid = null_mut();
    check(unsafe { ConvertSidToStringSidW(token_user.User.Sid, &mut sid) })?;
    let _allocation = LocalAllocation(sid.cast());
    let len = (0..)
        .take_while(|&index| unsafe { *sid.add(index) } != 0)
        .count();
    String::from_utf16(unsafe { std::slice::from_raw_parts(sid, len) }).map_err(io::Error::other)
}

pub fn user_sid() -> io::Result<String> {
    token_sid(unsafe { GetCurrentProcess() })
}

pub fn process_sid(pid: u32) -> io::Result<String> {
    let process = owned_handle(unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) })?;
    token_sid(process.as_raw_handle())
}

pub struct PrivateAcl(LocalAllocation);

impl PrivateAcl {
    pub fn new(sid: &str, inherit_contents: bool) -> io::Result<Self> {
        let flags = if inherit_contents { "OICI" } else { "" };
        let sddl = wide(format!("D:P(A;{flags};GA;;;SY)(A;{flags};GA;;;{sid})"));
        let mut descriptor = null_mut();
        check(unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                sddl.as_ptr(),
                SDDL_REVISION_1,
                &mut descriptor,
                null_mut(),
            )
        })?;
        Ok(Self(LocalAllocation(descriptor)))
    }

    pub fn attributes(&self) -> SECURITY_ATTRIBUTES {
        SECURITY_ATTRIBUTES {
            nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: self.0.0,
            bInheritHandle: 0,
        }
    }
}

pub fn create_private_dir(path: &Path) -> io::Result<()> {
    if path.as_os_str().is_empty() || path.is_dir() {
        return Ok(());
    }
    if let Some(parent) = path.parent() {
        create_private_dir(parent)?;
    }
    let acl = PrivateAcl::new(&user_sid()?, true)?;
    let result = check(unsafe { CreateDirectoryW(wide(path).as_ptr(), &acl.attributes()) });
    if result
        .as_ref()
        .err()
        .is_some_and(|err| err.raw_os_error() == Some(ERROR_ALREADY_EXISTS as i32))
        && path.is_dir()
    {
        return Ok(());
    }
    result
}

pub fn restrict_file(path: &Path) -> io::Result<()> {
    let acl = PrivateAcl::new(&user_sid()?, path.is_dir())?;
    check(unsafe {
        SetFileSecurityW(
            wide(path).as_ptr(),
            DACL_SECURITY_INFORMATION | PROTECTED_DACL_SECURITY_INFORMATION,
            acl.0.0,
        )
    })
}

pub fn state_dir() -> io::Result<PathBuf> {
    env::state_dir()
}

fn native_host_registry_keys(host_name: &str) -> [String; 2] {
    [
        format!(r"SOFTWARE\Yandex\YandexBrowser\NativeMessagingHosts\{host_name}"),
        format!(r"SOFTWARE\Chromium\NativeMessagingHosts\{host_name}"),
    ]
}

pub fn register_native_host_named(host_name: &str, manifest: &Path) -> io::Result<()> {
    let value = wide(manifest);
    for path in native_host_registry_keys(host_name) {
        let mut key = null_mut();
        let status = unsafe {
            RegCreateKeyExW(
                HKEY_CURRENT_USER,
                wide(&path).as_ptr(),
                0,
                null(),
                REG_OPTION_NON_VOLATILE,
                KEY_SET_VALUE,
                null(),
                &mut key,
                null_mut(),
            )
        };
        if status != 0 {
            return Err(io::Error::from_raw_os_error(status as i32));
        }
        let status = unsafe {
            RegSetValueExW(
                key,
                null(),
                0,
                REG_SZ,
                value.as_ptr().cast(),
                (value.len() * 2) as u32,
            )
        };
        unsafe { RegCloseKey(key) };
        if status != 0 {
            return Err(io::Error::from_raw_os_error(status as i32));
        }
    }
    Ok(())
}

pub fn native_host_registered_named(host_name: &str, manifest: &Path) -> bool {
    let expected = wide(manifest);
    native_host_registry_keys(host_name).into_iter().any(|key| {
        let mut found = vec![0u16; expected.len()];
        let mut size = (found.len() * 2) as u32;
        let status = unsafe {
            RegGetValueW(
                HKEY_CURRENT_USER,
                wide(&key).as_ptr(),
                null(),
                RRF_RT_REG_SZ,
                null_mut(),
                found.as_mut_ptr().cast(),
                &mut size,
            )
        };
        status == 0 && found == expected
    })
}

struct RegistryKey(HKEY);

impl RegistryKey {
    fn open(root: HKEY, path: &str) -> io::Result<Self> {
        let mut key = null_mut();
        let status = unsafe { RegOpenKeyExW(root, wide(path).as_ptr(), 0, KEY_READ, &mut key) };
        if status != 0 {
            return Err(io::Error::from_raw_os_error(status as i32));
        }
        Ok(Self(key))
    }

    fn string(&self, name: &str) -> Option<String> {
        let mut text = vec![0u16; 2048];
        let mut bytes = (text.len() * 2) as u32;
        let status = unsafe {
            RegGetValueW(
                self.0,
                null(),
                wide(name).as_ptr(),
                RRF_RT_REG_SZ,
                null_mut(),
                text.as_mut_ptr().cast(),
                &mut bytes,
            )
        };
        (status == 0).then(|| from_registry_string(&text))
    }

    fn strings(&self, name: &str) -> Vec<String> {
        let Ok(list) = Self::open(self.0, name) else {
            return Vec::new();
        };
        let mut values = Vec::new();
        for index in 0..512 {
            let mut item_name = [0u16; 256];
            let mut text = [0u16; 2048];
            let mut key_len = item_name.len() as u32;
            let mut data_len = (text.len() * 2) as u32;
            let mut kind = 0;
            let status = unsafe {
                RegEnumValueW(
                    list.0,
                    index,
                    item_name.as_mut_ptr(),
                    &mut key_len,
                    null(),
                    &mut kind,
                    text.as_mut_ptr().cast(),
                    &mut data_len,
                )
            };
            if status == ERROR_NO_MORE_ITEMS {
                break;
            }
            if status == 0 && kind == REG_SZ {
                values.push(from_registry_string(&text));
            }
        }
        values
    }

    fn boolean(&self, name: &str) -> Option<bool> {
        let mut value = 0u32;
        let mut bytes = size_of::<u32>() as u32;
        let status = unsafe {
            RegGetValueW(
                self.0,
                null(),
                wide(name).as_ptr(),
                RRF_RT_REG_DWORD,
                null_mut(),
                std::ptr::from_mut(&mut value).cast(),
                &mut bytes,
            )
        };
        if status == 0 {
            Some(value != 0)
        } else {
            self.string(name)?
                .parse::<u32>()
                .ok()
                .map(|value| value != 0)
        }
    }
}

impl Drop for RegistryKey {
    fn drop(&mut self) {
        unsafe { RegCloseKey(self.0) };
    }
}

fn from_registry_string(text: &[u16]) -> String {
    String::from_utf16_lossy(text.split(|&unit| unit == 0).next().unwrap_or_default())
}

pub fn managed_policy_values() -> io::Result<serde_json::Value> {
    let key = RegistryKey::open(HKEY_LOCAL_MACHINE, r"SOFTWARE\Policies\YandexBrowser")?;
    Ok(serde_json::json!({
        "ExtensionInstallForcelist": key.strings("ExtensionInstallForcelist"),
        "ExtensionInstallAllowlist": key.strings("ExtensionInstallAllowlist"),
        "NativeMessagingAllowlist": key.strings("NativeMessagingAllowlist"),
        "WebRtcIPHandling": key.string("WebRtcIPHandling"),
        "DnsOverHttpsMode": key.string("DnsOverHttpsMode"),
        "QuicAllowed": key.boolean("QuicAllowed"),
    }))
}

pub fn process_start(pid: u32) -> io::Result<u64> {
    let process = owned_handle(unsafe {
        OpenProcess(
            PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SYNCHRONIZE,
            0,
            pid,
        )
    })?;
    if unsafe { WaitForSingleObject(process.as_raw_handle(), 0) } != WAIT_TIMEOUT {
        return Err(io::Error::from(io::ErrorKind::NotFound));
    }
    let mut created = FILETIME::default();
    let mut exited = FILETIME::default();
    let mut kernel = FILETIME::default();
    let mut user = FILETIME::default();
    check(unsafe {
        GetProcessTimes(
            process.as_raw_handle(),
            &mut created,
            &mut exited,
            &mut kernel,
            &mut user,
        )
    })?;
    Ok((u64::from(created.dwHighDateTime) << 32) | u64::from(created.dwLowDateTime))
}

pub fn protect_token(token: &[u8]) -> io::Result<Vec<u8>> {
    protect_token_with_params(token, TOKEN_FILE_HEADER, DEFAULT_TOKEN_ENTROPY)
}

fn protect_token_with_params(token: &[u8], header: &[u8], entropy: &[u8]) -> io::Result<Vec<u8>> {
    if !valid_token(token) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "expected a 64-character lowercase hex workstation token",
        ));
    }

    let encrypted = crypt_with_entropy(token, true, entropy)?;
    let mut envelope = Vec::with_capacity(header.len() + 32 + encrypted.len());
    envelope.extend_from_slice(header);
    envelope.extend_from_slice(&Sha256::digest(&encrypted));
    envelope.extend_from_slice(&encrypted);
    Ok(envelope)
}

pub fn unprotect_token(ciphertext: &[u8]) -> io::Result<Zeroizing<Vec<u8>>> {
    let legacy_header = env::var("DPAPI_LEGACY_HEADER");
    let legacy_entropy = env::var("DPAPI_LEGACY_ENTROPY");
    let (token, _) = unprotect_token_with_legacy(
        ciphertext,
        legacy_header.as_deref().map(str::as_bytes),
        legacy_entropy.as_deref().map(str::as_bytes),
    )?;
    Ok(token)
}

pub fn unprotect_token_with_legacy(
    ciphertext: &[u8],
    legacy_header: Option<&[u8]>,
    legacy_entropy: Option<&[u8]>,
) -> io::Result<(Zeroizing<Vec<u8>>, bool)> {
    let invalid = || io::Error::new(io::ErrorKind::InvalidData, "token_unreadable");

    if let Some(envelope) = ciphertext.strip_prefix(TOKEN_FILE_HEADER) {
        let (checksum, encrypted) = envelope.split_at_checked(32).ok_or_else(invalid)?;
        if checksum != &Sha256::digest(encrypted)[..] {
            return Err(invalid());
        }
        let token = crypt_with_entropy(encrypted, false, DEFAULT_TOKEN_ENTROPY)?;
        if !valid_token(&token) {
            return Err(invalid());
        }
        return Ok((token, false));
    }

    if let (Some(lh), Some(le)) = (legacy_header, legacy_entropy)
        && !lh.is_empty()
        && !le.is_empty()
    {
        let mut header_with_nul = lh.to_vec();
        if !header_with_nul.ends_with(b"\0") {
            header_with_nul.push(0);
        }
        if let Some(envelope) = ciphertext.strip_prefix(header_with_nul.as_slice()) {
            let (checksum, encrypted) = envelope.split_at_checked(32).ok_or_else(invalid)?;
            if checksum != &Sha256::digest(encrypted)[..] {
                return Err(invalid());
            }
            let token = crypt_with_entropy(encrypted, false, le)?;
            if !valid_token(&token) {
                return Err(invalid());
            }
            return Ok((token, true));
        }
    }

    // Legacy raw DATA_BLOB without envelope header.
    let token =
        crypt_with_entropy(ciphertext, false, DEFAULT_TOKEN_ENTROPY).map_err(|_| invalid())?;
    if !valid_token(&token) {
        return Err(invalid());
    }
    Ok((token, true))
}

pub fn load_and_migrate_token(token_path: &Path) -> io::Result<Zeroizing<String>> {
    let legacy_header = env::var("DPAPI_LEGACY_HEADER");
    let legacy_entropy = env::var("DPAPI_LEGACY_ENTROPY");
    load_and_migrate_token_with_legacy(
        token_path,
        legacy_header.as_deref().map(str::as_bytes),
        legacy_entropy.as_deref().map(str::as_bytes),
    )
}

pub fn load_and_migrate_token_with_legacy(
    token_path: &Path,
    legacy_header: Option<&[u8]>,
    legacy_entropy: Option<&[u8]>,
) -> io::Result<Zeroizing<String>> {
    let ciphertext = fs::read(token_path)?;
    let (plaintext, migrated) =
        unprotect_token_with_legacy(&ciphertext, legacy_header, legacy_entropy)?;

    let token_str = std::str::from_utf8(&plaintext)
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "token_unreadable"))?;
    let result = Zeroizing::new(token_str.to_string());

    if migrated {
        let reencrypted = protect_token(&plaintext)?;
        atomic_replace_private_file(token_path, &reencrypted)?;
        tracing::info!(path = %token_path.display(), "token_migrated");
    }

    Ok(result)
}

pub fn atomic_replace_private_file(target: &Path, bytes: &[u8]) -> io::Result<()> {
    let dir = target
        .parent()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "missing parent directory"))?;
    create_private_dir(dir)?;
    let mut tmp = tempfile::NamedTempFile::new_in(dir)?;
    use std::io::Write;
    tmp.write_all(bytes)?;
    tmp.as_file().sync_all()?;
    let tmp_path = tmp.into_temp_path();
    restrict_file(&tmp_path)?;
    check(unsafe {
        MoveFileExW(
            wide(tmp_path.as_ref()).as_ptr(),
            wide(target).as_ptr(),
            MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
        )
    })?;
    Ok(())
}

fn valid_token(token: &[u8]) -> bool {
    token.len() == 64
        && token
            .iter()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
}

fn crypt_with_entropy(
    input: &[u8],
    protect: bool,
    entropy_bytes: &[u8],
) -> io::Result<Zeroizing<Vec<u8>>> {
    let size = u32::try_from(input.len()).map_err(io::Error::other)?;
    let input = CRYPT_INTEGER_BLOB {
        cbData: size,
        pbData: input.as_ptr().cast_mut(),
    };
    let mut output = CRYPT_INTEGER_BLOB::default();
    let entropy = CRYPT_INTEGER_BLOB {
        cbData: u32::try_from(entropy_bytes.len()).map_err(io::Error::other)?,
        pbData: entropy_bytes.as_ptr().cast_mut(),
    };
    let result = unsafe {
        if protect {
            CryptProtectData(
                &input,
                null(),
                &entropy,
                null_mut(),
                null(),
                CRYPTPROTECT_UI_FORBIDDEN,
                &mut output,
            )
        } else {
            CryptUnprotectData(
                &input,
                null_mut(),
                &entropy,
                null_mut(),
                null(),
                CRYPTPROTECT_UI_FORBIDDEN,
                &mut output,
            )
        }
    };
    check(result)?;
    let _allocation = LocalAllocation(output.pbData.cast());
    if output.pbData.is_null() {
        return Err(io::Error::other("DPAPI returned no data"));
    }
    let bytes = unsafe { std::slice::from_raw_parts_mut(output.pbData, output.cbData as usize) };
    let data = Zeroizing::new(bytes.to_vec());
    bytes.zeroize();
    Ok(data)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dpapi_detects_corruption_and_recovers_token_for_current_user() {
        let plaintext = b"0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
        let mut ciphertext = protect_token(plaintext).unwrap();
        assert!(ciphertext.starts_with(TOKEN_FILE_HEADER));
        assert_ne!(ciphertext, plaintext);
        assert_eq!(unprotect_token(&ciphertext).unwrap().as_slice(), plaintext);
        let offset = ciphertext.len() / 2;
        ciphertext[offset] ^= 0x80;
        assert!(unprotect_token(&ciphertext).is_err());
    }

    #[test]
    fn dpapi_migrates_legacy_token_and_second_load_is_noop() {
        let dir = tempfile::tempdir().unwrap();
        let token_path = dir.path().join("worker.sync-token.dpapi");
        let plaintext = b"0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

        let legacy_blob =
            protect_token_with_params(plaintext, b"LEGACY_DPAPI_V1\0", b"legacy entropy").unwrap();
        fs::write(&token_path, &legacy_blob).unwrap();

        let loaded = load_and_migrate_token_with_legacy(
            &token_path,
            Some(b"LEGACY_DPAPI_V1"),
            Some(b"legacy entropy"),
        )
        .unwrap();
        assert_eq!(loaded.as_bytes(), plaintext);

        let migrated_bytes = fs::read(&token_path).unwrap();
        assert!(migrated_bytes.starts_with(TOKEN_FILE_HEADER));

        // Second load uses new header and does not require legacy params.
        let (_, migrated_again) = unprotect_token_with_legacy(
            &migrated_bytes,
            Some(b"LEGACY_DPAPI_V1"),
            Some(b"legacy entropy"),
        )
        .unwrap();
        assert!(!migrated_again);
    }

    #[test]
    fn dpapi_reads_raw_blobs_and_rejects_non_tokens() {
        let plaintext = b"0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
        let existing = crypt_with_entropy(plaintext, true, DEFAULT_TOKEN_ENTROPY).unwrap();
        assert_eq!(unprotect_token(&existing).unwrap().as_slice(), plaintext);
        let invalid = crypt_with_entropy(b"invalid-token", true, DEFAULT_TOKEN_ENTROPY).unwrap();
        assert!(unprotect_token(&invalid).is_err());
        assert!(protect_token(b"invalid-token").is_err());
    }
}
