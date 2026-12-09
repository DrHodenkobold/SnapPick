//! The Anthropic API key lives in Windows Credential Manager, never in config.json.

use windows::core::{w, PWSTR};
use windows::Win32::Security::Credentials::*;

const TARGET: windows::core::PCWSTR = w!("SnapPick/AnthropicApiKey");

pub fn set_api_key(key: &str) -> Result<(), String> {
    let mut blob = key.trim().as_bytes().to_vec();
    if blob.is_empty() {
        return Err("empty key".into());
    }
    let mut user: Vec<u16> = "SnapPick".encode_utf16().chain(Some(0)).collect();
    let cred = CREDENTIALW {
        Type: CRED_TYPE_GENERIC,
        TargetName: PWSTR(TARGET.0 as *mut u16),
        CredentialBlobSize: blob.len() as u32,
        CredentialBlob: blob.as_mut_ptr(),
        Persist: CRED_PERSIST_LOCAL_MACHINE,
        UserName: PWSTR(user.as_mut_ptr()),
        ..Default::default()
    };
    unsafe { CredWriteW(&cred, 0).map_err(|e| e.to_string()) }
}

pub fn get_api_key() -> Option<String> {
    unsafe {
        let mut p: *mut CREDENTIALW = std::ptr::null_mut();
        CredReadW(TARGET, CRED_TYPE_GENERIC, 0, &mut p).ok()?;
        let c = &*p;
        let key = std::slice::from_raw_parts(c.CredentialBlob, c.CredentialBlobSize as usize).to_vec();
        CredFree(p as *const _);
        String::from_utf8(key).ok().filter(|k| !k.is_empty())
    }
}

pub fn has_api_key() -> bool {
    get_api_key().is_some()
}

pub fn delete_api_key() {
    unsafe {
        let _ = CredDeleteW(TARGET, CRED_TYPE_GENERIC, 0);
    }
}
