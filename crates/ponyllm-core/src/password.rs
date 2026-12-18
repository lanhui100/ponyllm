//! Password hashing (B001): PBKDF2-HMAC-SHA256 via `ring::pbkdf2`, with a
//! PHC-style encoded output (`$pbkdf2-sha256$i=<iters>$<salt_b64>$<hash_b64>`).
//!
//! Design constraints (ADR `2026-10-09-web-user-jwt-and-token-system.md`):
//! - High iteration count + per-user random salt. Never reuse the fast
//!   `hash_gateway_key` path (SHA-256 single pass) for human passwords.
//! - `verify_password` is fail-closed: malformed/unsupported encodings return
//!   `false` and never panic; the derived-key comparison is constant-time via
//!   `ring::pbkdf2::verify`.

use base64::engine::general_purpose::{STANDARD, STANDARD_NO_PAD};
use base64::Engine as _;
use ring::pbkdf2::{self, PBKDF2_HMAC_SHA256};
use ring::rand::SecureRandom as _;
use std::num::NonZeroU32;

/// Default PBKDF2 iteration count for human passwords (OWASP 2023 guidance
/// tier). Callers may pass a different count to `hash_password`; this constant
/// is the canonical default for the login/registration paths.
pub const PBKDF2_ITERATIONS: u32 = 210_000;

/// PBKDF2-HMAC-SHA256 derived-key length in bytes (SHA-256 digest size).
const DERIVED_KEY_LEN: usize = 32;

/// Generate a fresh 16-byte random salt for one password hash.
///
/// Backed by the OS CSPRNG (`ring::rand::SystemRandom`); a `fill` failure is
/// effectively unreachable on supported platforms and treated as a hard error
/// rather than degrading to a weak salt.
pub fn generate_salt() -> [u8; 16] {
    let mut salt = [0u8; 16];
    ring::rand::SystemRandom::new()
        .fill(&mut salt)
        .expect("secure RNG failure while generating password salt");
    salt
}

/// Hash a password with PBKDF2-HMAC-SHA256 and return a PHC-format string:
/// `$pbkdf2-sha256$i=<iterations>$<salt_b64>$<hash_b64>`.
///
/// `iterations` is clamped to at least 1 (`ring` requires a non-zero count);
/// salt and derived key are base64-encoded (standard alphabet, unpadded).
pub fn hash_password(password: &str, salt: &[u8], iterations: u32) -> String {
    let iterations = NonZeroU32::new(iterations).unwrap_or(NonZeroU32::MIN);
    let mut derived = [0u8; DERIVED_KEY_LEN];
    pbkdf2::derive(
        PBKDF2_HMAC_SHA256,
        iterations,
        salt,
        password.as_bytes(),
        &mut derived,
    );
    format!(
        "$pbkdf2-sha256$i={iterations}${}${}",
        STANDARD_NO_PAD.encode(salt),
        STANDARD_NO_PAD.encode(derived),
    )
}

/// Verify a plaintext password against a stored PHC-encoded hash.
///
/// Parses `$pbkdf2-sha256$i=<iters>$<salt_b64>$<hash_b64>`, re-derives the key
/// with `ring::pbkdf2::verify` (constant-time comparison), and returns `false`
/// for any malformed/unsupported encoding (fail-closed, never panics).
pub fn verify_password(password: &str, encoded: &str) -> bool {
    let Some(rest) = encoded.strip_prefix("$pbkdf2-sha256$") else {
        return false;
    };
    let segments: Vec<&str> = rest.split('$').collect();
    if segments.len() != 3 {
        return false;
    }
    let Some(iters_str) = segments[0].strip_prefix("i=") else {
        return false;
    };
    let Ok(iterations) = iters_str.parse::<u32>() else {
        return false;
    };
    let Some(iterations) = NonZeroU32::new(iterations) else {
        return false;
    };

    // Accept both unpadded (what `hash_password` emits) and padded base64.
    let salt = decode_b64(segments[1]).unwrap_or_default();
    let expected = decode_b64(segments[2]).unwrap_or_default();
    if salt.is_empty() || expected.len() != DERIVED_KEY_LEN {
        return false;
    }

    pbkdf2::verify(
        PBKDF2_HMAC_SHA256,
        iterations,
        &salt,
        password.as_bytes(),
        &expected,
    )
    .is_ok()
}

/// Decode standard-alphabet base64, tolerating optional padding.
fn decode_b64(input: &str) -> Option<Vec<u8>> {
    STANDARD_NO_PAD
        .decode(input)
        .or_else(|_| STANDARD.decode(input))
        .ok()
}

/// Minimum length for human passwords (Phase 1 security baseline).
pub const MIN_PASSWORD_LEN: usize = 12;
/// Maximum length for human passwords (bounds PBKDF2 CPU cost / DoS).
pub const MAX_PASSWORD_LEN: usize = 128;

/// Validate password strength: 12..=128 characters, no NUL byte, not
/// whitespace-only, and at least 3 character classes among uppercase ASCII,
/// lowercase ASCII, digits, and symbols.
pub fn validate_password_strength(password: &str) -> Result<(), &'static str> {
    if password.contains('\0') || password.trim().is_empty() {
        return Err("password contains invalid control characters or is blank");
    }
    let len = password.chars().count();
    if len < MIN_PASSWORD_LEN {
        return Err("password must be at least 12 characters long");
    }
    if len > MAX_PASSWORD_LEN {
        return Err("password must be at most 128 characters long");
    }
    let has_upper = password.chars().any(|c| c.is_ascii_uppercase());
    let has_lower = password.chars().any(|c| c.is_ascii_lowercase());
    let has_digit = password.chars().any(|c| c.is_ascii_digit());
    let has_symbol = password.chars().any(|c| !c.is_ascii_alphanumeric());
    let classes = [has_upper, has_lower, has_digit, has_symbol]
        .into_iter()
        .filter(|&b| b)
        .count();
    if classes < 3 {
        return Err("password must include at least 3 of: uppercase, lowercase, digit, symbol");
    }
    Ok(())
}

/// Generate a high-entropy 20-character bootstrap password using the OS CSPRNG.
/// Guaranteed to satisfy [`validate_password_strength`].
pub fn generate_bootstrap_password() -> String {
    const UPPER: &[u8] = b"ABCDEFGHJKLMNPQRSTUVWXYZ";
    const LOWER: &[u8] = b"abcdefghijkmnopqrstuvwxyz";
    const DIGIT: &[u8] = b"23456789";
    const SYMBOL: &[u8] = b"!@#$%^&*-_+=";
    const ALL: &[u8] = b"ABCDEFGHJKLMNPQRSTUVWXYZabcdefghijkmnopqrstuvwxyz23456789!@#$%^&*-_+=";

    let s1 = generate_salt();
    let s2 = generate_salt();
    let s3 = generate_salt();
    let mut chars = Vec::with_capacity(20);
    chars.push(UPPER[s1[0] as usize % UPPER.len()] as char);
    chars.push(LOWER[s1[1] as usize % LOWER.len()] as char);
    chars.push(DIGIT[s1[2] as usize % DIGIT.len()] as char);
    chars.push(SYMBOL[s1[3] as usize % SYMBOL.len()] as char);
    for &b in s1[4..].iter().chain(s2[..4].iter()) {
        chars.push(ALL[b as usize % ALL.len()] as char);
    }
    for i in (1..chars.len()).rev() {
        let j = (if i < 16 { s3[i] } else { s2[i - 8] }) as usize % (i + 1);
        chars.swap(i, j);
    }
    chars.into_iter().collect()
}
