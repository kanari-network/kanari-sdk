// Copyright (c) KanariNetwork, Inc.
// SPDX-License-Identifier: Apache-2.0

//! Shared helpers for integration tests.

/// Restrict `path` to the current user and remove inheritance.
///
/// Resolves the real SID via `whoami /user` instead of guessing
/// `DOMAIN\USER`: the domain-part spelling can be wrong on CI runners and
/// elevated processes may own files through a different principal.
/// Run `icacls` with bounded retries. On CI runners a freshly written file
/// can transiently report "Access is denied" (e.g. while AV/indexing holds
/// it open); a single attempt flakes the whole test binary.
#[cfg(windows)]
fn icacls_retry(path: &std::path::Path, args: &[std::ffi::OsString]) -> Result<(), String> {
    let mut last_err = String::new();
    for attempt in 0..10 {
        let out = std::process::Command::new("icacls")
            .arg(path)
            .args(args)
            .output()
            .map_err(|e| format!("spawn icacls: {e}"))?;
        if out.status.success() {
            return Ok(());
        }
        last_err = String::from_utf8_lossy(&out.stderr).trim().to_string();
        if last_err.is_empty() {
            last_err = String::from_utf8_lossy(&out.stdout).trim().to_string();
        }
        if attempt < 9 {
            std::thread::sleep(std::time::Duration::from_millis(200 * (attempt as u64 + 1)));
        }
    }
    Err(last_err)
}

#[cfg(windows)]
pub fn harden_with_current_user_sid(path: &std::path::Path) {
    let whoami = std::process::Command::new("whoami")
        .args(["/user", "/fo", "csv", "/nh"])
        .output()
        .expect("whoami");
    assert!(whoami.status.success(), "whoami failed");
    let text = String::from_utf8_lossy(&whoami.stdout);
    let sid =
        text.trim().rsplit(',').next().expect("SID column").trim().trim_matches('"').to_string();
    assert!(sid.starts_with("S-1-"), "unexpected whoami output: {text}");
    // Reset first: `/inheritance:r` only strips ACEs marked inherited, so
    // explicit ACEs left by the temp dir (e.g. BUILTIN\\Administrators on CI
    // runners) would survive a bare `/grant:r`. `/reset` restores a plain
    // inherited DACL, then we remove inheritance and grant exactly our SID.
    icacls_retry(path, &[std::ffi::OsString::from("/reset")])
        .unwrap_or_else(|e| panic!("icacls reset failed: {e}"));
    let grant = format!("*{sid}:F");
    icacls_retry(
        path,
        &[
            std::ffi::OsString::from("/inheritance:r"),
            std::ffi::OsString::from("/grant:r"),
            std::ffi::OsString::from(grant),
        ],
    )
    .unwrap_or_else(|e| panic!("icacls harden failed: {e}"));
}

/// Unix equivalent: owner-only mode bits.
#[cfg(unix)]
pub fn harden_with_current_user_sid(path: &std::path::Path) {
    use std::os::unix::fs::PermissionsExt as _;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))
        .expect("set owner-only permissions");
}

/// No-op on platforms without permission hardening support.
#[cfg(not(any(unix, windows)))]
pub fn harden_with_current_user_sid(_path: &std::path::Path) {}
