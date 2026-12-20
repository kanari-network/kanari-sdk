// Copyright (c) KanariNetwork, Inc.
// SPDX-License-Identifier: Apache-2.0

//! Security policy helpers shared across wallet, keystore, backup, and tests.

use std::time::{SystemTime, UNIX_EPOCH};

/// Maximum accepted password length for expensive password-based operations.
pub const MAX_PASSWORD_LEN: usize = 1024;

/// Recommended minimum password length for Kanari wallets.
pub const MIN_RECOMMENDED_PASSWORD_LENGTH: usize = 16;

const _: () = {
    assert!(MIN_RECOMMENDED_PASSWORD_LENGTH <= MAX_PASSWORD_LEN);
};

#[cfg(any(feature = "verus", verus_keep_ghost))]
pub(crate) mod verus_password_policy_spec {
    use vstd::prelude::*;

    verus! {
        // Verus cannot reference consts declared outside a verus! macro, so
        // these mirror the production bounds. The compile-time assertions
        // below fail the build if they ever drift from the real constants.
        pub const SPEC_MIN_RECOMMENDED_PASSWORD_LEN: usize = 16;
        pub const SPEC_MAX_PASSWORD_LEN: usize = 1024;

        #[allow(clippy::manual_range_contains)]
        pub open spec fn spec_recommended_password_length_ok(len: usize) -> bool {
            len >= SPEC_MIN_RECOMMENDED_PASSWORD_LEN && len <= SPEC_MAX_PASSWORD_LEN
        }

        #[allow(clippy::manual_range_contains)]
        pub fn recommended_password_length_ok(len: usize) -> (r: bool)
            ensures r == spec_recommended_password_length_ok(len),
        {
            len >= SPEC_MIN_RECOMMENDED_PASSWORD_LEN && len <= SPEC_MAX_PASSWORD_LEN
        }
    }
}

#[cfg(any(feature = "verus", verus_keep_ghost))]
const _: () = {
    assert!(
        verus_password_policy_spec::SPEC_MIN_RECOMMENDED_PASSWORD_LEN
            == MIN_RECOMMENDED_PASSWORD_LENGTH
    );
    assert!(verus_password_policy_spec::SPEC_MAX_PASSWORD_LEN == MAX_PASSWORD_LEN);
};

#[cfg(any(feature = "verus", verus_keep_ghost))]
pub(crate) use verus_password_policy_spec::recommended_password_length_ok;

#[cfg(not(any(feature = "verus", verus_keep_ghost)))]
#[inline]
pub(crate) fn recommended_password_length_ok(len: usize) -> bool {
    (MIN_RECOMMENDED_PASSWORD_LENGTH..=MAX_PASSWORD_LEN).contains(&len)
}

/// Common weak passwords to reject.
const COMMON_WEAK_PASSWORDS: &[&str] = &[
    "password",
    "password123",
    "password1234",
    "12345678",
    "123456789",
    "qwerty",
    "abc123",
    "letmein",
    "welcome",
    "admin",
    "root",
    "Password123!",
    "Password1234!",
    "Passw0rd!",
];

/// Get current Unix timestamp in seconds.
///
/// Returns current timestamp or 1 on system time error.
/// Note: Return value of 1 indicates an error condition (system clock before epoch).
/// Callers should treat timestamps near epoch (< 1000000000 = year 2001) as suspicious.
#[must_use]
pub fn get_current_timestamp() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or_else(|_| {
        // System time is before UNIX epoch - this should never happen in practice.
        // Return 1 to avoid 0 edge cases while signaling error.
        1
    })
}

/// Check if a password meets strong security requirements.
///
/// Returns true if password is at least 16 characters and contains:
/// - At least one uppercase letter
/// - At least one lowercase letter
/// - At least one digit
/// - At least one special character from safe set
/// - Not in common weak passwords list
/// - No control characters or null bytes
/// - At most [`MAX_PASSWORD_LEN`] bytes (same cap the encryption entry
///   points enforce, so policy and enforcement agree)
#[must_use]
pub fn is_password_strong(password: &str) -> bool {
    if !recommended_password_length_ok(password.len()) {
        return false;
    }

    if password.chars().any(|c| c.is_control() || c == '\0') {
        return false;
    }

    let password_lower = password.to_lowercase();
    if COMMON_WEAK_PASSWORDS.iter().any(|weak| password_lower == weak.to_lowercase()) {
        return false;
    }

    if has_repetitive_pattern(password) {
        return false;
    }

    let has_uppercase = password.chars().any(|c| c.is_uppercase());
    let has_lowercase = password.chars().any(|c| c.is_lowercase());
    let has_digit = password.chars().any(|c| c.is_numeric());
    const SPECIAL_CHARS: &str = "!@#$%^&*()_+-=[]{}|;:',.<>?/~`\"";
    let has_special = password.chars().any(|c| SPECIAL_CHARS.contains(c));

    has_uppercase && has_lowercase && has_digit && has_special
}

fn has_repetitive_pattern(password: &str) -> bool {
    const MAX_PATTERN_CHECK_LEN: usize = 128;

    let mut pw = password;
    while pw.chars().count() > MAX_PATTERN_CHECK_LEN {
        let truncate_pos =
            pw.char_indices().nth(MAX_PATTERN_CHECK_LEN).map(|(idx, _)| idx).unwrap_or(pw.len());
        pw = &pw[..truncate_pos];
    }

    let chars: Vec<char> = pw.chars().collect();

    for index in 0..chars.len().saturating_sub(2) {
        if chars[index] == chars[index + 1] && chars[index] == chars[index + 2] {
            return true;
        }
    }

    let max_seq_len = (chars.len() / 2).min(32);
    for seq_len in 2..=max_seq_len {
        if chars.len() >= seq_len * 2 {
            let first_half: Vec<char> = chars.iter().take(seq_len).copied().collect();
            let second_half: Vec<char> =
                chars.iter().skip(seq_len).take(seq_len).copied().collect();
            if first_half == second_half {
                return true;
            }
        }
    }

    false
}
