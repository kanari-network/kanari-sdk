// Copyright (c) KanariNetwork, Inc.
// SPDX-License-Identifier: Apache-2.0

//! Keystore management functionality
//!
//! This module handles the kanari.keystore format for secure storage of wallet information.

mod error;
mod path;
mod storage;
pub(crate) mod store;
#[cfg(windows)]
mod windows_security;

pub use error::KeystoreError;
pub use path::{get_keystore_path, keystore_exists};
pub use store::{Keystore, MnemonicStore};

/// Hidden parser entrypoint for fuzz harnesses. Not a stable API.
#[cfg(windows)]
#[doc(hidden)]
pub fn fuzz_eval_windows_icacls_acl(acl_output: &str, user: &str) -> Result<(), String> {
    storage::evaluate_windows_icacls_acl_impl(acl_output, user)
}

/// Account name (`DOMAIN\user`) from the process token, for ACL scoping.
#[cfg(windows)]
pub fn current_windows_account_name() -> Result<String, String> {
    windows_security::current_account_name()
}
