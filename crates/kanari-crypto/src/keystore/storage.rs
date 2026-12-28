// Copyright (c) KanariNetwork, Inc.
// SPDX-License-Identifier: Apache-2.0

use std::fs;
use std::fs::File;
use std::io::{Read as _, Write};
use std::path::Path;
use std::time::Duration;

use fs2::FileExt;

use super::KeystoreError;

const LOCK_RETRIES: usize = 200;
const LOCK_RETRY_DELAY: Duration = Duration::from_millis(100);
/// Upper bound for a keystore file read into memory. A real keystore is tiny;
/// this prevents a swapped/malicious file from exhausting memory before parse.
const MAX_KEYSTORE_FILE_SIZE: u64 = 16 * 1024 * 1024;

pub(super) struct LockFileGuard {
    file: File,
}

impl Drop for LockFileGuard {
    fn drop(&mut self) {
        self.file.unlock().ok();
        // The lock file is deliberately NOT unlinked. Removing it lets two
        // processes hold locks on two different inodes for the same logical
        // lock, so both proceed and the last writer silently wins. A small
        // persistent `.lock` file is the price of correctness.
    }
}

pub(super) fn read_to_string(path: &Path) -> Result<String, KeystoreError> {
    let mut file = open_verified_regular_file(path)?;
    let mut contents = String::new();
    file.read_to_string(&mut contents)?;
    Ok(contents)
}

pub(super) fn ensure_parent_dir(path: &Path) -> Result<(), KeystoreError> {
    // A bare relative filename has an empty parent; that means the current
    // directory, not an invalid path.
    let dir = match path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent,
        _ => Path::new("."),
    };

    if !dir.exists() {
        // Create directories one by one so we can harden each created component.
        let mut current = std::path::PathBuf::new();
        for component in dir.components() {
            current.push(component);
            if !current.exists() {
                fs::create_dir(&current)?;
                harden_directory_permissions(&current)?;
            }
        }
    }
    // Never rewrite the permissions of a directory we did not create: it may
    // be a shared home/project directory. Verify and fail with guidance.
    verify_directory_permissions(dir)?;
    Ok(())
}

pub(super) fn acquire_shared_lock(path: &Path) -> Result<LockFileGuard, KeystoreError> {
    acquire_lock(path, FileExt::try_lock_shared)
}

pub(super) fn acquire_exclusive_lock(path: &Path) -> Result<LockFileGuard, KeystoreError> {
    acquire_lock(path, FileExt::try_lock_exclusive)
}

fn acquire_lock(
    path: &Path,
    lock: impl Fn(&File) -> std::io::Result<()>,
) -> Result<LockFileGuard, KeystoreError> {
    let lock_path = path.with_extension("lock");
    let lock_file = open_lock_file(&lock_path)?;
    retry_lock(|| lock(&lock_file))?;
    Ok(LockFileGuard { file: lock_file })
}

/// Open a keystore file after rejecting symlinks, non-regular files, and
/// insecure permissions (fail-closed).
fn open_verified_regular_file(path: &Path) -> Result<File, KeystoreError> {
    super::path::verify_no_symlinks_in_path(path)?;
    reject_symlink(path)?;

    #[cfg(unix)]
    let file = {
        use std::os::unix::fs::OpenOptionsExt as _;
        fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
            .open(path)
            .map_err(|e| {
                if e.raw_os_error() == Some(libc::ELOOP) {
                    KeystoreError::InsecurePermissions {
                        path: path.display().to_string(),
                        reason: "keystore must not be a symlink".to_string(),
                    }
                } else {
                    KeystoreError::IoError(e)
                }
            })?
    };
    #[cfg(windows)]
    let file = {
        // Open without following reparse points, then reject reparse/dir handles.
        super::windows_security::open_readonly_no_reparse(path)?
    };
    #[cfg(not(any(unix, windows)))]
    let file = {
        reject_symlink(path)?;
        File::open(path)?
    };

    // Verify on the opened handle (not just path metadata).
    verify_open_file_permissions(&file, path)?;
    Ok(file)
}

fn reject_symlink(path: &Path) -> Result<(), KeystoreError> {
    let metadata = fs::symlink_metadata(path)?;
    if metadata.file_type().is_symlink() {
        return Err(KeystoreError::InsecurePermissions {
            path: path.display().to_string(),
            reason: "keystore must not be a symlink".to_string(),
        });
    }
    if !metadata.is_file() {
        return Err(KeystoreError::InsecurePermissions {
            path: path.display().to_string(),
            reason: "keystore must be a regular file".to_string(),
        });
    }
    Ok(())
}

fn verify_open_file_permissions(file: &File, path: &Path) -> Result<(), KeystoreError> {
    let metadata = file.metadata()?;
    if !metadata.is_file() {
        return Err(KeystoreError::InsecurePermissions {
            path: path.display().to_string(),
            reason: "keystore must be a regular file".to_string(),
        });
    }
    if metadata.len() > MAX_KEYSTORE_FILE_SIZE {
        return Err(KeystoreError::InvalidPath(format!(
            "keystore file is too large ({} bytes, max {})",
            metadata.len(),
            MAX_KEYSTORE_FILE_SIZE
        )));
    }

    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt as _;
        // Check the opened descriptor to avoid path TOCTOU between stat/read.
        let mode = metadata.mode() & 0o777;
        if mode & 0o077 != 0 {
            return Err(KeystoreError::InsecurePermissions {
                path: path.display().to_string(),
                reason: format!(
                    "mode {mode:04o} allows group/other access; run `chmod 600 {}`",
                    path.display()
                ),
            });
        }
        if metadata.nlink() > 1 {
            return Err(KeystoreError::InsecurePermissions {
                path: path.display().to_string(),
                reason: format!(
                    "keystore has {} hard links; refusing to open a multi-linked credential file",
                    metadata.nlink()
                ),
            });
        }
        // Ownership is enforced by mode 0600 on non-root Unix; an extra UID
        // check would require a platform libc binding. Mode + no-hardlink is
        // the portable fail-closed baseline here.
    }
    #[cfg(windows)]
    {
        verify_windows_owner_only_acl(path)?;
    }
    #[cfg(not(any(unix, windows)))]
    {
        drop(file);
        return Err(KeystoreError::InsecurePermissions {
            path: path.display().to_string(),
            reason: "unsupported platform: cannot verify keystore permissions".to_string(),
        });
    }
    #[cfg(any(unix, windows))]
    Ok(())
}

pub(super) fn atomic_write_string(path: &Path, data: &str) -> Result<(), KeystoreError> {
    super::path::verify_no_symlinks_in_path(path)?;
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
        fs::remove_file(&temp_path).ok();
        return Err(err);
    }

    if let Err(err) = fs::rename(&temp_path, path) {
        fs::remove_file(&temp_path).ok();
        return Err(KeystoreError::IoError(err));
    }
    // fsync parent dir to ensure rename durability
    if let Some(dir) = path.parent() {
        #[cfg(unix)]
        if let Ok(dir_file) = File::open(dir) {
            dir_file.sync_all().ok();
        }
        #[cfg(windows)]
        {
            super::windows_security::sync_directory(dir).ok();
        }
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
    fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)
}

#[cfg(not(unix))]
fn create_new_private(path: &Path) -> std::io::Result<File> {
    fs::OpenOptions::new().write(true).create_new(true).open(path)
}

fn open_lock_file(lock_path: &Path) -> Result<File, KeystoreError> {
    match fs::symlink_metadata(lock_path) {
        Ok(meta) if meta.file_type().is_symlink() => {
            return Err(KeystoreError::InsecurePermissions {
                path: lock_path.display().to_string(),
                reason: "keystore lock file must not be a symlink".to_string(),
            });
        }
        Ok(_) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(KeystoreError::IoError(e)),
    }
    let file = create_private_lock(lock_path)?;
    harden_permissions(lock_path)?;
    verify_open_file_permissions(&file, lock_path)?;
    Ok(file)
}

#[cfg(unix)]
fn create_private_lock(path: &Path) -> std::io::Result<File> {
    use std::os::unix::fs::OpenOptionsExt as _;
    // O_NOFOLLOW prevents following a symlink swapped into the lock path.
    // We also pre-check symlink metadata before calling this.
    let mut opts = fs::OpenOptions::new();
    opts.read(true).write(true).create(true).truncate(false).mode(0o600);
    opts.custom_flags(libc::O_NOFOLLOW);
    match opts.open(path) {
        Ok(file) => Ok(file),
        Err(err) if err.raw_os_error() == Some(libc::ELOOP) => Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "refusing to open symlinked keystore lock file",
        )),
        Err(err) => Err(err),
    }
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
    })?;
    let mode = fs::metadata(path)
        .map_err(|source| KeystoreError::InsecurePermissions {
            path: path.display().to_string(),
            reason: format!("cannot stat after setting mode 0600: {source}"),
        })?
        .permissions()
        .mode()
        & 0o777;
    if mode != 0o600 {
        return Err(KeystoreError::InsecurePermissions {
            path: path.display().to_string(),
            reason: format!("mode {mode:04o} is not 0600 after hardening; refusing to publish"),
        });
    }
    Ok(())
}

#[cfg(unix)]
fn harden_directory_permissions(dir: &Path) -> Result<(), KeystoreError> {
    use std::os::unix::fs::PermissionsExt as _;
    fs::set_permissions(dir, fs::Permissions::from_mode(0o700)).map_err(|source| {
        KeystoreError::InsecurePermissions {
            path: dir.display().to_string(),
            reason: format!("cannot set directory mode 0700: {source}"),
        }
    })?;
    let mode = fs::metadata(dir)
        .map_err(|source| KeystoreError::InsecurePermissions {
            path: dir.display().to_string(),
            reason: format!("cannot stat after setting directory mode 0700: {source}"),
        })?
        .permissions()
        .mode()
        & 0o777;
    if mode != 0o700 {
        return Err(KeystoreError::InsecurePermissions {
            path: dir.display().to_string(),
            reason: format!(
                "directory mode {mode:04o} is not 0700 after hardening; refusing to use"
            ),
        });
    }
    Ok(())
}

#[cfg(windows)]
fn harden_permissions(path: &Path) -> Result<(), KeystoreError> {
    super::windows_security::harden_permissions(path)
}

#[cfg(windows)]
fn harden_directory_permissions(dir: &Path) -> Result<(), KeystoreError> {
    // Same owner-only ACL as files.
    super::windows_security::harden_permissions(dir)
}

#[cfg(windows)]
fn verify_windows_owner_only_acl(path: &Path) -> Result<(), KeystoreError> {
    super::windows_security::verify_owner_only_acl(path)
}

/// Hidden parser entrypoint retained for fuzz/property harnesses.
/// Native ACL enforcement is used at runtime; this parser remains as a pure
/// fail-closed helper for text-based ACL fixtures.
#[cfg(windows)]
#[doc(hidden)]
pub fn evaluate_windows_icacls_acl_impl(acl_output: &str, user: &str) -> Result<(), String> {
    evaluate_windows_icacls_acl(acl_output, user)
}

#[cfg(windows)]
fn evaluate_windows_icacls_acl(acl_output: &str, user: &str) -> Result<(), String> {
    let user_trimmed = user.trim();
    if user_trimmed.is_empty()
        || user_trimmed.contains('\0')
        || user_trimmed.contains('\n')
        || user_trimmed.contains('\r')
    {
        return Err("keystore ACL evaluation requires a valid non-empty user identity".to_string());
    }
    let acl = acl_output.to_lowercase();
    let user_lower = user_trimmed.to_lowercase();
    let inherited_present = acl.contains(":(i)") || acl.contains("(oi)(ci)(i)");

    let mut saw_ace = false;
    let mut user_allowed = false;
    for line in acl.lines() {
        let trimmed = line.trim();
        let Some((principal, rights)) = trimmed.split_once(":(") else {
            continue;
        };
        if trimmed.starts_with("successfully processed") || trimmed.starts_with("failed processing")
        {
            continue;
        }
        if trimmed.contains("(deny)") {
            return Err(format!("keystore ACL contains a deny ACE: {}", trimmed));
        }
        saw_ace = true;
        let principal = principal.trim().to_ascii_lowercase();
        // The first icacls line prefixes the ACE with the file path, so accept
        // an exact principal or the principal as the final space-separated
        // component. Never a bare substring: `eviluser` must not satisfy
        // `user`.
        let principal_is =
            |expected: &str| principal == expected || principal.ends_with(&format!(" {expected}"));
        let is_user = principal_is(&user_lower);
        if is_user && (rights == "f)" || rights == "oi)(ci)(f)") {
            user_allowed = true;
        }
        let is_system =
            principal_is("nt authority\\system") && (rights == "f)" || rights == "oi)(ci)(f)");
        let is_logon_session = principal.contains("nt authority\\logonsessionid_");
        if is_logon_session {
            if trimmed.contains(":(f)")
                || trimmed.contains(":(m)")
                || trimmed.contains(":(w)")
                || trimmed.contains("(wdac)")
                || trimmed.contains("(gw)")
            {
                return Err(format!(
                    "keystore ACL grants excessive permissions to logon-session principal: {}",
                    trimmed
                ));
            }
            continue;
        }
        if !is_user && !is_system {
            return Err(format!(
                "keystore ACL grants access to an unexpected principal: {}",
                trimmed
            ));
        }
    }

    if !user_allowed || !saw_ace || inherited_present {
        return Err(
            "keystore ACL is not owner-only (expected inheritance disabled with only the current user); refusing to open it. Re-save the keystore or run `icacls <path> /inheritance:r` and grant only your account."
                .to_string(),
        );
    }
    Ok(())
}

#[cfg(not(any(unix, windows)))]
fn harden_permissions(_path: &Path) -> Result<(), KeystoreError> {
    Err(KeystoreError::InsecurePermissions {
        path: "-".to_string(),
        reason: "unsupported platform: cannot restrict keystore permissions".to_string(),
    })
}

#[cfg(not(any(unix, windows)))]
fn harden_directory_permissions(_dir: &Path) -> Result<(), KeystoreError> {
    Err(KeystoreError::InsecurePermissions {
        path: "-".to_string(),
        reason: "unsupported platform: cannot restrict keystore directory permissions".to_string(),
    })
}

fn verify_directory_permissions(dir: &Path) -> Result<(), KeystoreError> {
    let meta = fs::symlink_metadata(dir)?;
    if meta.file_type().is_symlink() {
        return Err(KeystoreError::InsecurePermissions {
            path: dir.display().to_string(),
            reason: "keystore directory must not be a symlink".to_string(),
        });
    }
    if !meta.is_dir() {
        return Err(KeystoreError::InsecurePermissions {
            path: dir.display().to_string(),
            reason: "keystore parent path is not a directory".to_string(),
        });
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let mode = meta.permissions().mode() & 0o777;
        if mode & 0o077 != 0 {
            return Err(KeystoreError::InsecurePermissions {
                path: dir.display().to_string(),
                reason: format!(
                    "directory mode {mode:04o} allows group/other access; run `chmod 700 {}`",
                    dir.display()
                ),
            });
        }
    }
    #[cfg(windows)]
    {
        verify_windows_owner_only_acl(dir)?;
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = meta;
    }
    Ok(())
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

#[cfg(all(test, windows))]
#[path = "../../tests/unit/keystore_windows_acl_test.rs"]
mod windows_acl_tests;
