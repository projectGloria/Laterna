//! Password hashing and verification for the Personal History vault (`Ctrl+N`).

use rand::Rng;
use sha2::{Digest, Sha256};

const ITERATIONS: usize = 100_000;
const SALT_LEN: usize = 16;

/// Hashes `password` with a random 16-byte salt using 100,000 iterated SHA-256 rounds.
/// Stored format: `<hex_salt>:<hex_hash>`.
pub fn hash_password(password: &str) -> String {
    let mut salt = [0u8; SALT_LEN];
    rand::rng().fill(&mut salt);
    let digest = derive(&salt, password.as_bytes());
    format!("{}:{}", to_hex(&salt), to_hex(&digest))
}

/// Verifies `password` against a stored `<hex_salt>:<hex_hash>` string in constant time.
pub fn verify_password(password: &str, stored: &str) -> bool {
    let Some((salt_hex, hash_hex)) = stored.split_once(':') else {
        return false;
    };
    let Some(salt) = from_hex(salt_hex) else {
        return false;
    };
    let Some(expected) = from_hex(hash_hex) else {
        return false;
    };
    if salt.len() != SALT_LEN || expected.len() != 32 {
        return false;
    }
    let actual = derive(&salt, password.as_bytes());
    actual
        .iter()
        .zip(expected.iter())
        .fold(0u8, |acc, (a, b)| acc | (a ^ b))
        == 0
}

fn derive(salt: &[u8], password: &[u8]) -> [u8; 32] {
    let mut hasher = Sha256::new();
    hasher.update(salt);
    hasher.update(password);
    let mut digest: [u8; 32] = hasher.finalize().into();
    for _ in 1..ITERATIONS {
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
        assert!(verify_password("secret-123", &h1));
        assert!(verify_password("secret-123", &h2));
        assert!(!verify_password("wrong", &h1));
        assert!(!verify_password("", &h1));
        assert!(!verify_password("secret-123", "malformed"));
    }
}
