// Copyright (c) KanariNetwork, Inc.
// SPDX-License-Identifier: Apache-2.0

use std::io;
use thiserror::Error;

/// Errors related to keystore operations
#[derive(Error, Debug)]
pub enum KeystoreError {
    #[error("IO error: {0}")]
    IoError(#[from] io::Error),

    #[error("JSON error: {0}")]
    JsonError(#[from] serde_json::Error),

    #[error("Key not found: {0}")]
    KeyNotFound(String),

    #[error("Invalid keystore format")]
    InvalidFormat,

    #[error("Password verification failed")]
    PasswordVerificationFailed,

    #[error("Keystore is locked")]
    Locked,

    #[error("Keystore is corrupted: {0}")]
    Corrupted(String),

    #[error("Access denied: {0}")]
    AccessDenied(String),

    #[error("Backup error: {0}")]
    BackupError(String),

    #[error("Invalid path: {0}")]
    InvalidPath(String),

    #[error("Insecure keystore permissions at {path}: {reason}")]
    InsecurePermissions { path: String, reason: String },
}
