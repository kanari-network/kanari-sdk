// Copyright (c) KanariNetwork, Inc.
// SPDX-License-Identifier: Apache-2.0

//! Keystore path discovery helpers.

use kanari_common::{get_kanari_config_path, load_kanari_config};
use std::fs;
use std::path::{Component, Path, PathBuf};

/// Get path to the keystore file.
pub fn get_keystore_path() -> PathBuf {
    if let Some(path) = std::env::var_os("KANARI_KEYSTORE_PATH")
        .map(PathBuf::from)
        .filter(|path| !path.as_os_str().is_empty())
    {
        return normalize_keystore_path(path);
    }

    if let Ok(config) = load_kanari_config()
        && let Some(path) = config
            .get("keystore_path")
            .and_then(|value| value.as_str())
            .map(str::trim)
            .filter(|path| !path.is_empty())
    {
        return normalize_keystore_path(PathBuf::from(path));
    }

    default_keystore_path()
}

fn normalize_keystore_path(path: PathBuf) -> PathBuf {
    // Reject obvious traversal components early; callers still perform
    // fail-closed permission/symlink checks before reading or writing.
    if path.components().any(|c| matches!(c, Component::ParentDir)) {
        log::warn!("rejecting keystore path with traversal component: {}", path.display());
        return default_keystore_path();
    }
    // Prefer absolute paths to avoid CWD surprises.
    if !path.is_absolute() {
        if let Ok(cwd) = std::env::current_dir() {
            return cwd.join(path);
        }
        return default_keystore_path();
    }
    path
}

fn default_keystore_path() -> PathBuf {
    let mut path = get_kanari_config_path();
    // If config path looks like a file path, use its parent directory.
    if path.is_file() || path.extension().is_some() {
        path.pop();
    }
    path.push("kanari.keystore");
    path
}

/// Check if keystore file exists without following a symlinked keystore path.
pub fn keystore_exists() -> bool {
    let path = get_keystore_path();
    match fs::symlink_metadata(&path) {
        Ok(meta) => {
            if meta.file_type().is_symlink() {
                log::warn!("keystore path is a symlink; treating as absent: {}", path.display());
                return false;
            }
            meta.is_file()
        }
        Err(_) => false,
    }
}

/// Reject symlinks in existing path components. Missing trailing components are
/// allowed (the file may not exist yet).
pub(super) fn verify_no_symlinks_in_path(path: &Path) -> Result<(), super::KeystoreError> {
    let mut acc = PathBuf::new();
    for component in path.components() {
        acc.push(component);
        match fs::symlink_metadata(&acc) {
            Ok(meta) => {
                if meta.file_type().is_symlink() {
                    return Err(super::KeystoreError::InsecurePermissions {
                        path: path.display().to_string(),
                        reason: format!("symlink detected in path at {}", acc.display()),
                    });
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => break,
            Err(e) => return Err(super::KeystoreError::IoError(e)),
        }
    }

    // Extra defense: if the path exists, its final component must not be a
    // symlink/junction. Compare canonical(parent).join(file_name) with
    // canonical(path) instead of comparing whole-path strings: ancestors may
    // legitimately contain 8.3 short names or junctions (e.g. CI temp dirs),
    // which canonicalize() rewrites and a string compare would misreport as a
    // symlink at the keystore itself.
    if path.exists() {
        let canonical = fs::canonicalize(path)?;
        let parent = path.parent().unwrap_or_else(|| Path::new("."));
        let canonical_parent = fs::canonicalize(parent)?;
        let Some(file_name) = path.file_name() else {
            return Err(super::KeystoreError::InsecurePermissions {
                path: path.display().to_string(),
                reason: "keystore path has no file name".to_string(),
            });
        };
        let expected = canonical_parent.join(file_name);
        if normalize_for_compare(&expected) != normalize_for_compare(&canonical) {
            return Err(super::KeystoreError::InsecurePermissions {
                path: path.display().to_string(),
                reason: "path resolves through a symlink or reparse point".to_string(),
            });
        }
    }
    Ok(())
}

fn normalize_for_compare(path: &Path) -> PathBuf {
    // Canonicalize may add a Windows verbatim prefix; strip it for comparison.
    let s = path.to_string_lossy();
    let s = s.strip_prefix(r"\\?\").unwrap_or(&s);
    PathBuf::from(s.to_ascii_lowercase())
}
