// Copyright (c) KanariNetwork, Inc.
// SPDX-License-Identifier: Apache-2.0

use std::io;
use thiserror::Error;

use crate::hd_wallet::HdError;

/// Errors that can occur during wallet operations
#[derive(Error, Debug)]
pub enum WalletError {
    #[error("Encryption error: {0}")]
    EncryptionError(String),

    #[error("Decryption error: {0}")]
    DecryptionError(String),

    #[error("IO error: {0}")]
    IoError(#[from] io::Error),

    #[error("Serialization error: {0}")]
    SerializationError(String),

    #[error("Wallet not found: {0}")]
    NotFound(String),

    #[error("Invalid password")]
    InvalidPassword,

    #[error("Signing error: {0}")]
    SigningError(String),

    #[error("Keystore error: {0}")]
    KeystoreError(String),

    #[error("HD Wallet error: {0}")]
    HdWalletError(#[from] HdError),

    #[error("Wallet already exists: {0}")]
    AlreadyExists(String),

    #[error("Invalid wallet format: {0}")]
    InvalidFormat(String),

    #[error("Wallet is locked")]
    Locked,

    #[error("Access denied: {0}")]
    AccessDenied(String),

    #[error("Verification error: {0}")]
    VerificationError(String),

    #[error("Wallet key/curve mismatch: {0}")]
    KeyCurveMismatch(String),
}
