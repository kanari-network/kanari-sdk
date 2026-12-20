// Copyright (c) KanariNetwork, Inc.
// SPDX-License-Identifier: Apache-2.0

//! Shared helpers for integration tests.

/// Restrict `path` to the current user and remove inheritance.
///
/// Resolves the real SID via `whoami /user` instead of guessing
/// `DOMAIN\USER`: the domain-part spelling can be wrong on CI runners and
/// elevated processes may own files through a different principal.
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
    let reset = std::process::Command::new("icacls")
        .arg(path)
        .arg("/reset")
        .output()
        .expect("icacls /reset");
    assert!(
        reset.status.success(),
        "icacls reset failed: {}",
        String::from_utf8_lossy(&reset.stderr)
    );
    let out = std::process::Command::new("icacls")
        .arg(path)
        .args(["/inheritance:r", "/grant:r"])
        .arg(format!("*{sid}:F"))
        .output()
        .expect("icacls");
    assert!(out.status.success(), "icacls harden failed: {}", String::from_utf8_lossy(&out.stderr));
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
