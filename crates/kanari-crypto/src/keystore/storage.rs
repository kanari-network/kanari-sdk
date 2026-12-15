// Copyright (c) KanariNetwork, Inc.
// SPDX-License-Identifier: Apache-2.0

use std::fs;
use std::fs::File;
use std::io::Write;
use std::path::Path;
use std::time::Duration;

use fs2::FileExt;

use super::KeystoreError;

const LOCK_RETRIES: usize = 200;
const LOCK_RETRY_DELAY: Duration = Duration::from_millis(100);

pub(super) struct LockFileGuard {
    file: File,
}

impl Drop for LockFileGuard {
    fn drop(&mut self) {
        let _ = self.file.unlock();
        // The lock file is deliberately NOT unlinked. Removing it lets two
        // processes hold locks on two different inodes for the same logical
        // lock, so both proceed and the last writer silently wins. A small
        // persistent `.lock` file is the price of correctness.
    }
}

pub(super) fn read_to_string(path: &Path) -> Result<String, KeystoreError> {
    Ok(fs::read_to_string(path)?)
}

pub(super) fn ensure_parent_dir(path: &Path) -> Result<(), KeystoreError> {
    let Some(dir) = path.parent() else {
        return Err(KeystoreError::InvalidPath("Invalid keystore path".to_string()));
    };

    if !dir.exists() {
        fs::create_dir_all(dir)?;
    }

    Ok(())
}

pub(super) fn acquire_shared_lock(path: &Path) -> Result<LockFileGuard, KeystoreError> {
    let lock_path = path.with_extension("lock");
    let lock_file = open_lock_file(&lock_path)?;
    retry_lock(|| lock_file.try_lock_shared())?;

    Ok(LockFileGuard { file: lock_file })
}

pub(super) fn acquire_exclusive_lock(path: &Path) -> Result<LockFileGuard, KeystoreError> {
    let lock_path = path.with_extension("lock");
    let lock_file = open_lock_file(&lock_path)?;
    retry_lock(|| lock_file.try_lock_exclusive())?;

    Ok(LockFileGuard { file: lock_file })
}

/// Reject a keystore that other local users can read or write.
///
/// Unix: the file must be owner-only (mode `0600`, no group/other bits).
/// Windows: ACL verification is delegated to the creation-time hardening;
/// there is no portable, locale-independent way to inspect an ACL here.
pub(super) fn verify_secure_permissions(path: &Path) -> Result<(), KeystoreError> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let metadata = fs::symlink_metadata(path)?;
        if metadata.file_type().is_symlink() {
            return Err(KeystoreError::InsecurePermissions {
                path: path.display().to_string(),
                reason: "keystore must not be a symlink".to_string(),
            });
        }
        let mode = metadata.permissions().mode() & 0o777;
        if mode & 0o077 != 0 {
            return Err(KeystoreError::InsecurePermissions {
                path: path.display().to_string(),
                reason: format!(
                    "mode {mode:04o} allows group/other access; run `chmod 600 {}`",
                    path.display()
                ),
            });
        }
    }
    #[cfg(not(unix))]
    {
        let _ = path;
    }
    Ok(())
}

pub(super) fn atomic_write_string(path: &Path, data: &str) -> Result<(), KeystoreError> {
    let temp_path = path.with_extension("tmp");

    // `create_new` never follows an existing symlink and refuses a planted
    // file. If a stale temp file exists, remove it once and retry; the
    // exclusive lock serialises writers, so this cannot race another writer.
    let mut file = open_private_temp(&temp_path)?;
    file.write_all(data.as_bytes())?;
    file.sync_all()?;
    drop(file);

    // Re-assert owner-only permissions on the temp file before publishing
    // it, so a rename can never expose a briefly world-readable keystore.
    if let Err(err) = harden_permissions(&temp_path) {
        let _ = fs::remove_file(&temp_path);
        return Err(err);
    }

    if let Err(err) = fs::rename(&temp_path, path) {
        let _ = fs::remove_file(&temp_path);
        return Err(KeystoreError::IoError(err));
    }
    // fsync parent dir to ensure rename durability
    if let Some(dir) = path.parent()
        && let Ok(dir_file) = File::open(dir)
    {
        let _ = dir_file.sync_all();
    }
    Ok(())
}

fn open_private_temp(temp_path: &Path) -> Result<File, KeystoreError> {
    match create_new_private(temp_path) {
        Ok(file) => Ok(file),
        Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {
            // A stale temp file from a crashed writer is safe to remove: we
            // hold the exclusive keystore lock while calling this.
            fs::remove_file(temp_path)?;
            Ok(create_new_private(temp_path)?)
        }
        Err(err) => Err(KeystoreError::IoError(err)),
    }
}

#[cfg(unix)]
fn create_new_private(path: &Path) -> std::io::Result<File> {
    use std::os::unix::fs::OpenOptionsExt as _;
    fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(path)
}

#[cfg(not(unix))]
fn create_new_private(path: &Path) -> std::io::Result<File> {
    fs::OpenOptions::new().write(true).create_new(true).open(path)
}

fn open_lock_file(lock_path: &Path) -> Result<File, KeystoreError> {
    let file = create_private_lock(lock_path)?;
    harden_permissions(lock_path)?;
    Ok(file)
}

#[cfg(unix)]
fn create_private_lock(path: &Path) -> std::io::Result<File> {
    use std::os::unix::fs::OpenOptionsExt as _;
    fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .open(path)
}

#[cfg(not(unix))]
fn create_private_lock(path: &Path) -> std::io::Result<File> {
    fs::OpenOptions::new().read(true).write(true).create(true).truncate(false).open(path)
}

/// Restrict a keystore-side file to the owning user.
///
/// Unix: mode `0600`. Windows: remove inherited ACEs and grant only the
/// current user via `icacls`; failure is fatal (fail-closed) because an
/// unrestricted credential file must never be published.
#[cfg(unix)]
fn harden_permissions(path: &Path) -> Result<(), KeystoreError> {
    use std::os::unix::fs::PermissionsExt as _;
    fs::set_permissions(path, fs::Permissions::from_mode(0o600)).map_err(|source| {
        KeystoreError::InsecurePermissions {
            path: path.display().to_string(),
            reason: format!("cannot set mode 0600: {source}"),
        }
    })
}

#[cfg(windows)]
fn harden_permissions(path: &Path) -> Result<(), KeystoreError> {
    let user = current_windows_user()?;
    let output = std::process::Command::new("icacls")
        .arg(path)
        .args(["/inheritance:r", "/grant:r"])
        .arg(format!("{user}:F"))
        .output()
        .map_err(|source| KeystoreError::InsecurePermissions {
            path: path.display().to_string(),
            reason: format!("cannot run icacls: {source}"),
        })?;
    if !output.status.success() {
        return Err(KeystoreError::InsecurePermissions {
            path: path.display().to_string(),
            reason: String::from_utf8_lossy(&output.stderr).trim().to_string(),
        });
    }
    Ok(())
}

#[cfg(windows)]
fn current_windows_user() -> Result<String, KeystoreError> {
    let name = std::env::var("USERNAME").unwrap_or_default();
    if name.trim().is_empty() {
        return Err(KeystoreError::InsecurePermissions {
            path: "-".to_string(),
            reason: "USERNAME is not set; cannot scope the keystore ACL".to_string(),
        });
    }
    let domain = std::env::var("USERDOMAIN").unwrap_or_default();
    if domain.trim().is_empty() || domain.eq_ignore_ascii_case("WORKGROUP") {
        Ok(name)
    } else {
        Ok(format!("{domain}\\{name}"))
    }
}

#[cfg(not(any(unix, windows)))]
fn harden_permissions(_path: &Path) -> Result<(), KeystoreError> {
    Err(KeystoreError::InsecurePermissions {
        path: "-".to_string(),
        reason: "unsupported platform: cannot restrict keystore permissions".to_string(),
    })
}

fn retry_lock<E>(lock: impl Fn() -> Result<(), E>) -> Result<(), KeystoreError> {
    for _ in 0..LOCK_RETRIES {
        if lock().is_ok() {
            return Ok(());
        }
        std::thread::sleep(LOCK_RETRY_DELAY);
    }

    Err(KeystoreError::Locked)
}
