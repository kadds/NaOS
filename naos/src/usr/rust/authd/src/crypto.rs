//! Password hashing (Argon2id with PBKDF2-HMAC-SHA256 legacy verification)
//! and constant-time verification with explicit buffer zeroization.

use argon2::password_hash::{PasswordHash, PasswordHasher, PasswordVerifier, SaltString};
use argon2::{Algorithm, Argon2, Params, Version};
use sha2::{Digest, Sha256};

pub const DEFAULT_ITERATIONS: u32 = 3;
pub const DEFAULT_ARGON2_MEMORY_KIB: u32 = 4096;
pub const DEFAULT_ARGON2_PARALLELISM: u32 = 1;
const HASH_LEN: usize = 32;

/// Zeroize sensitive byte slices using volatile writes so the compiler
/// cannot optimize away the wipe.
pub fn zeroize_bytes(buf: &mut [u8]) {
    for b in buf.iter_mut() {
        unsafe {
            core::ptr::write_volatile(b, 0);
        }
    }
    core::sync::atomic::compiler_fence(core::sync::atomic::Ordering::SeqCst);
}

/// Constant-time equality comparison for equal-length digests.
pub fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

fn hmac_sha256(key: &[u8], data: &[u8]) -> [u8; 32] {
    let mut k_pad = [0u8; 64];
    if key.len() > 64 {
        let digest = Sha256::digest(key);
        k_pad[..32].copy_from_slice(&digest);
    } else {
        k_pad[..key.len()].copy_from_slice(key);
    }

    let mut ipad = [0x36u8; 64];
    let mut opad = [0x5cu8; 64];
    for i in 0..64 {
        ipad[i] ^= k_pad[i];
        opad[i] ^= k_pad[i];
    }

    let mut inner = Sha256::new();
    inner.update(ipad);
    inner.update(data);
    let inner_hash = inner.finalize();

    let mut outer = Sha256::new();
    outer.update(opad);
    outer.update(inner_hash);
    let mut out = [0u8; 32];
    out.copy_from_slice(&outer.finalize());
    zeroize_bytes(&mut k_pad);
    out
}

pub fn pbkdf2_hmac_sha256(password: &[u8], salt: &[u8], iterations: u32) -> [u8; HASH_LEN] {
    let iters = iterations.max(1);
    let mut salt_block = Vec::with_capacity(salt.len() + 4);
    salt_block.extend_from_slice(salt);
    salt_block.extend_from_slice(&1u32.to_be_bytes());

    let mut u = hmac_sha256(password, &salt_block);
    let mut acc = u;
    for _ in 1..iters {
        u = hmac_sha256(password, &u);
        for i in 0..HASH_LEN {
            acc[i] ^= u[i];
        }
    }
    zeroize_bytes(&mut u);
    acc
}

fn hex_encode(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut s = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        s.push(HEX[(b >> 4) as usize] as char);
        s.push(HEX[(b & 0xf) as usize] as char);
    }
    s
}

fn hex_decode(s: &str) -> Option<Vec<u8>> {
    if !s.len().is_multiple_of(2) {
        return None;
    }
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len() / 2);
    for pair in bytes.chunks_exact(2) {
        let hi = hex_nibble(pair[0])?;
        let lo = hex_nibble(pair[1])?;
        out.push((hi << 4) | lo);
    }
    Some(out)
}

fn hex_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

/// Hash a password using Argon2id (RFC 9106) and return a standard PHC string:
/// `$argon2id$v=19$m=<kib>,t=<iters>,p=1$<salt_b64>$<hash_b64>`.
pub fn hash_password(password: &[u8], salt: &[u8], iterations: u32) -> String {
    let t_cost = iterations.clamp(1, 16);
    let params = Params::new(
        DEFAULT_ARGON2_MEMORY_KIB,
        t_cost,
        DEFAULT_ARGON2_PARALLELISM,
        Some(HASH_LEN),
    )
    .expect("valid argon2id params");
    let argon2 = Argon2::new(Algorithm::Argon2id, Version::V0x13, params);
    let salt_str = SaltString::encode_b64(salt).expect("valid argon2 salt");
    argon2
        .hash_password(password, &salt_str)
        .expect("argon2id hash")
        .to_string()
}

/// Legacy PBKDF2-HMAC-SHA256 encoder retained for migration tests.
#[cfg(test)]
pub fn hash_password_pbkdf2_legacy(password: &[u8], salt: &[u8], iterations: u32) -> String {
    let dk = pbkdf2_hmac_sha256(password, salt, iterations);
    format!(
        "$pbkdf2-sha256$i={}${}${}",
        iterations.max(1),
        hex_encode(salt),
        hex_encode(&dk)
    )
}

pub fn verify_password(password: &[u8], encoded: &str) -> bool {
    if encoded.starts_with("$argon2id$") {
        let Ok(parsed) = PasswordHash::new(encoded) else {
            return false;
        };
        return Argon2::default().verify_password(password, &parsed).is_ok();
    }
    let parts: Vec<&str> = encoded.split('$').collect();
    if parts.len() != 5 || !parts[0].is_empty() || parts[1] != "pbkdf2-sha256" {
        return false;
    }
    let Some(iter_str) = parts[2].strip_prefix("i=") else {
        return false;
    };
    let Ok(iterations) = iter_str.parse::<u32>() else {
        return false;
    };
    let Some(salt) = hex_decode(parts[3]) else {
        return false;
    };
    let Some(expected) = hex_decode(parts[4]) else {
        return false;
    };
    if expected.len() != HASH_LEN {
        return false;
    }
    let mut actual = pbkdf2_hmac_sha256(password, &salt, iterations);
    let ok = ct_eq(&actual, &expected);
    zeroize_bytes(&mut actual);
    ok
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hash_and_verify_argon2id_roundtrip() {
        let salt = [0x42u8; 16];
        let encoded = hash_password(b"naos-secret", &salt, DEFAULT_ITERATIONS);
        assert!(encoded.starts_with("$argon2id$v=19$"));
        assert!(verify_password(b"naos-secret", &encoded));
        assert!(!verify_password(b"wrong-secret", &encoded));
    }

    #[test]
    fn verify_legacy_pbkdf2_hash_still_works() {
        let salt = [0x42u8; 16];
        let encoded = hash_password_pbkdf2_legacy(b"naos-secret", &salt, 1000);
        assert!(encoded.starts_with("$pbkdf2-sha256$i=1000$"));
        assert!(verify_password(b"naos-secret", &encoded));
        assert!(!verify_password(b"wrong-secret", &encoded));
    }

    #[test]
    fn zeroize_wipes_buffer() {
        let mut buf = [0xAAu8; 32];
        zeroize_bytes(&mut buf);
        assert_eq!(buf, [0u8; 32]);
    }
}
