//! Windows DPAPI encryption/decryption for persisted account sessions.

use std::ptr;

use windows::Win32::Foundation::{HLOCAL, LocalFree};
use windows::Win32::Security::Cryptography::{
    CRYPT_INTEGER_BLOB, CRYPTPROTECT_UI_FORBIDDEN, CryptProtectData, CryptUnprotectData,
};

/// Encrypts `plain` using the current Windows user's DPAPI key.
pub fn protect(plain: &[u8]) -> Result<Vec<u8>, String> {
    let input = CRYPT_INTEGER_BLOB {
        cbData: u32::try_from(plain.len()).map_err(|_| "DPAPI input too large".to_owned())?,
        pbData: plain.as_ptr().cast_mut(),
    };
    let mut output = CRYPT_INTEGER_BLOB::default();
    // SAFETY: `input` points to `plain` for the duration of the call, `output` is initialized
    // to zero and receives a LocalAlloc-allocated buffer on success.
    unsafe {
        CryptProtectData(
            &input,
            None,
            None,
            None,
            None,
            CRYPTPROTECT_UI_FORBIDDEN,
            &mut output,
        )
    }
    .map_err(|err| format!("CryptProtectData failed: {err}"))?;

    if output.pbData.is_null() {
        return Err("CryptProtectData returned null buffer".to_owned());
    }
    // SAFETY: `output.pbData` is valid for `output.cbData` bytes and was allocated by DPAPI
    // via LocalAlloc; we copy it, zero the OS buffer, and immediately release it with `LocalFree`.
    let result = unsafe {
        let len = output.cbData as usize;
        let slice = std::slice::from_raw_parts(output.pbData, len);
        let vec = slice.to_vec();
        for i in 0..len {
            std::ptr::write_volatile(output.pbData.add(i), 0);
        }
        let _ = LocalFree(Some(HLOCAL(output.pbData.cast())));
        vec
    };
    let _ = ptr::NonNull::new(output.pbData);
    Ok(result)
}

/// Decrypts a blob previously produced by [`protect`].
pub fn unprotect(cipher: &[u8]) -> Result<Vec<u8>, String> {
    let input = CRYPT_INTEGER_BLOB {
        cbData: u32::try_from(cipher.len()).map_err(|_| "DPAPI input too large".to_owned())?,
        pbData: cipher.as_ptr().cast_mut(),
    };
    let mut output = CRYPT_INTEGER_BLOB::default();
    // SAFETY: `input` points to `cipher` for the duration of the call, `output` receives a
    // LocalAlloc-allocated buffer on success.
    unsafe {
        CryptUnprotectData(
            &input,
            None,
            None,
            None,
            None,
            CRYPTPROTECT_UI_FORBIDDEN,
            &mut output,
        )
    }
    .map_err(|err| format!("CryptUnprotectData failed: {err}"))?;

    if output.pbData.is_null() {
        return Err("CryptUnprotectData returned null buffer".to_owned());
    }
    // SAFETY: `output.pbData` is valid for `output.cbData` bytes and was allocated by DPAPI
    // via LocalAlloc; we copy it, zero the OS buffer, and immediately release it with `LocalFree`.
    let result = unsafe {
        let len = output.cbData as usize;
        let slice = std::slice::from_raw_parts(output.pbData, len);
        let vec = slice.to_vec();
        for i in 0..len {
            std::ptr::write_volatile(output.pbData.add(i), 0);
        }
        let _ = LocalFree(Some(HLOCAL(output.pbData.cast())));
        vec
    };
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip_encrypt_decrypt() {
        let secret = br#"{"platform":"twitch","token":"super_secret_123"}"#;
        let encrypted = protect(secret).unwrap_or_else(|e| panic!("DPAPI protect failed: {e}"));
        assert_ne!(encrypted.as_slice(), secret);
        let decrypted =
            unprotect(&encrypted).unwrap_or_else(|e| panic!("DPAPI unprotect failed: {e}"));
        assert_eq!(decrypted.as_slice(), secret);
    }

    #[test]
    fn corrupt_blob_fails() {
        let bogus = b"not-a-valid-dpapi-blob-at-all";
        assert!(unprotect(bogus).is_err());
    }
}
