//! Password hashing and verification for the Personal History lock (`Ctrl+N`).
//!
//! The password only gates the Personal History view in the UI. The history itself is stored
//! unencrypted in the SQLite database like the rest of the history, so this keeps casual
//! onlookers out; it does not protect against someone with access to the user's files.

use rand::Rng;
use sha2::{Digest, Sha256};

/// OWASP's recommended minimum for PBKDF2-HMAC-SHA256.
const ITERATIONS: u32 = 600_000;
const SALT_LEN: usize = 16;
const SCHEME: &str = "pbkdf2-sha256";
/// Iterations of the hash used before PBKDF2, kept so old passwords still unlock.
const LEGACY_ITERATIONS: usize = 100_000;

/// Hashes `password` with PBKDF2-HMAC-SHA256 and a random 16-byte salt.
/// Stored format: `pbkdf2-sha256$<iterations>$<hex_salt>$<hex_hash>`.
pub fn hash_password(password: &str) -> String {
    let mut salt = [0u8; SALT_LEN];
    rand::rng().fill(&mut salt);
    let digest = pbkdf2_sha256(password.as_bytes(), &salt, ITERATIONS);
    format!(
        "{SCHEME}${ITERATIONS}${}${}",
        to_hex(&salt),
        to_hex(&digest)
    )
}

/// Whether `stored` should be replaced by a fresh [`hash_password`] once the password is known.
pub fn needs_rehash(stored: &str) -> bool {
    match parse_current(stored) {
        Some((iterations, _, _)) => iterations < ITERATIONS,
        None => true,
    }
}

/// Verifies `password` against a stored hash, current or legacy, in constant time.
pub fn verify_password(password: &str, stored: &str) -> bool {
    if let Some((iterations, salt, expected)) = parse_current(stored) {
        let actual = pbkdf2_sha256(password.as_bytes(), &salt, iterations);
        return constant_time_eq(&actual, &expected);
    }
    // Legacy: `<hex_salt>:<hex_hash>`, iterated salted SHA-256.
    let Some((salt_hex, hash_hex)) = stored.split_once(':') else {
        return false;
    };
    let (Some(salt), Some(expected)) = (from_hex(salt_hex), from_hex(hash_hex)) else {
        return false;
    };
    if salt.len() != SALT_LEN || expected.len() != 32 {
        return false;
    }
    constant_time_eq(&legacy_derive(&salt, password.as_bytes()), &expected)
}

fn parse_current(stored: &str) -> Option<(u32, Vec<u8>, Vec<u8>)> {
    let mut parts = stored.split('$');
    if parts.next()? != SCHEME {
        return None;
    }
    let iterations: u32 = parts.next()?.parse().ok()?;
    let salt = from_hex(parts.next()?)?;
    let hash = from_hex(parts.next()?)?;
    (parts.next().is_none()
        && (1..=5_000_000).contains(&iterations)
        && salt.len() == SALT_LEN
        && hash.len() == 32)
        .then_some((iterations, salt, hash))
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

/// HMAC-SHA256 with the key's inner and outer states computed once.
struct Hmac {
    inner: Sha256,
    outer: Sha256,
}

impl Hmac {
    fn new(key: &[u8]) -> Self {
        let mut block = [0u8; 64];
        if key.len() > 64 {
            let digest: [u8; 32] = Sha256::digest(key).into();
            block[..32].copy_from_slice(&digest);
        } else {
            block[..key.len()].copy_from_slice(key);
        }
        let mut inner = Sha256::new();
        let mut outer = Sha256::new();
        inner.update(block.map(|b| b ^ 0x36));
        outer.update(block.map(|b| b ^ 0x5c));
        Self { inner, outer }
    }

    fn mac(&self, parts: &[&[u8]]) -> [u8; 32] {
        let mut inner = self.inner.clone();
        for part in parts {
            inner.update(part);
        }
        let inner: [u8; 32] = inner.finalize().into();
        let mut outer = self.outer.clone();
        outer.update(inner);
        outer.finalize().into()
    }
}

/// PBKDF2-HMAC-SHA256 (RFC 8018) with a 32-byte output, which is a single block.
fn pbkdf2_sha256(password: &[u8], salt: &[u8], iterations: u32) -> [u8; 32] {
    let hmac = Hmac::new(password);
    let mut u = hmac.mac(&[salt, &1u32.to_be_bytes()]);
    let mut out = u;
    for _ in 1..iterations {
        u = hmac.mac(&[&u]);
        for (o, b) in out.iter_mut().zip(u) {
            *o ^= b;
        }
    }
    out
}

fn legacy_derive(salt: &[u8], password: &[u8]) -> [u8; 32] {
    let mut hasher = Sha256::new();
    hasher.update(salt);
    hasher.update(password);
    let mut digest: [u8; 32] = hasher.finalize().into();
    for _ in 1..LEGACY_ITERATIONS {
        let mut round = Sha256::new();
        round.update(salt);
        round.update(digest);
        digest = round.finalize().into();
    }
    digest
}

fn to_hex(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        use std::fmt::Write;
        let _ = write!(out, "{b:02x}");
    }
    out
}

fn from_hex(hex: &str) -> Option<Vec<u8>> {
    if !hex.is_ascii() || !hex.len().is_multiple_of(2) {
        return None;
    }
    (0..hex.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&hex[i..i + 2], 16).ok())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn password_hash_and_verify_round_trip() {
        let h1 = hash_password("secret-123");
        let h2 = hash_password("secret-123");
        assert_ne!(h1, h2);
        assert!(h1.starts_with("pbkdf2-sha256$600000$"));
        assert!(verify_password("secret-123", &h1));
        assert!(verify_password("secret-123", &h2));
        assert!(!verify_password("wrong", &h1));
        assert!(!verify_password("", &h1));
        assert!(!verify_password("secret-123", "malformed"));
        assert!(!needs_rehash(&h1));
    }

    #[test]
    fn pbkdf2_matches_known_vectors() {
        assert_eq!(
            to_hex(&pbkdf2_sha256(b"password", b"salt", 1)),
            "120fb6cffcf8b32c43e7225256c4f837a86548c92ccc35480805987cb70be17b"
        );
        assert_eq!(
            to_hex(&pbkdf2_sha256(b"password", b"salt", 4096)),
            "c5e478d59288c841aa530db6845c4c8d962893a001ce4e11a4963873aa98134a"
        );
    }

    #[test]
    fn legacy_hashes_still_verify_and_need_rehash() {
        let salt = [7u8; SALT_LEN];
        let legacy = format!(
            "{}:{}",
            to_hex(&salt),
            to_hex(&legacy_derive(&salt, b"old-pass"))
        );
        assert!(verify_password("old-pass", &legacy));
        assert!(!verify_password("other", &legacy));
        assert!(needs_rehash(&legacy));
    }
}
