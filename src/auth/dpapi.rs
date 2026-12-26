//! Windows DPAPI encryption/decryption for persisted account sessions.

use windows::Win32::Foundation::{HLOCAL, LocalFree};
use windows::Win32::Security::Cryptography::{
    CRYPT_INTEGER_BLOB, CRYPTPROTECT_UI_FORBIDDEN, CryptProtectData, CryptUnprotectData,
};

struct DpapiBuffer(CRYPT_INTEGER_BLOB);

impl Drop for DpapiBuffer {
    fn drop(&mut self) {
        if !self.0.pbData.is_null() {
            // SAFETY: `pbData` was allocated by DPAPI via `LocalAlloc` for `cbData` bytes.
            unsafe {
                let len = self.0.cbData as usize;
                for i in 0..len {
                    std::ptr::write_volatile(self.0.pbData.add(i), 0);
                }
                let _ = LocalFree(Some(HLOCAL(self.0.pbData.cast())));
            }
        }
    }
}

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

    let guard = DpapiBuffer(output);
    if guard.0.pbData.is_null() {
        return Err("CryptProtectData returned null buffer".to_owned());
    }
    // SAFETY: `guard.0.pbData` is valid for `guard.0.cbData` bytes; `guard` zeroes and frees it on drop.
    let vec = unsafe {
        std::slice::from_raw_parts(guard.0.pbData, guard.0.cbData as usize).to_vec()
    };
    Ok(vec)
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

    let guard = DpapiBuffer(output);
    if guard.0.pbData.is_null() {
        return Err("CryptUnprotectData returned null buffer".to_owned());
    }
    // SAFETY: `guard.0.pbData` is valid for `guard.0.cbData` bytes; `guard` zeroes and frees it on drop.
    let vec = unsafe {
        std::slice::from_raw_parts(guard.0.pbData, guard.0.cbData as usize).to_vec()
    };
    Ok(vec)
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
