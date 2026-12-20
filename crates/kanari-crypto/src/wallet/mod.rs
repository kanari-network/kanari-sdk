// Copyright (c) KanariNetwork, Inc.
// SPDX-License-Identifier: Apache-2.0

//! Wallet management functionality
//!
//! This module handles wallet operations including creation, encryption,
//! storage, and loading of cryptocurrency wallets.

mod config;
mod error;
pub(crate) mod hd;
pub(crate) mod model;
mod serde_zeroizing;
mod validation;

pub use config::{
    check_wallet_exists, get_selected_wallet, list_wallet_files, set_selected_wallet,
};
pub use error::WalletError;
pub use hd::{
    check_mnemonic_exists, create_hd_wallet, create_wallet_from_hd, get_mnemonic_addresses,
    get_mnemonic_addresses_from_keystore, load_mnemonic, load_mnemonic_from_keystore,
    mnemonic_exists_in_keystore, remove_mnemonic, remove_mnemonic_from_keystore, save_hd_wallet,
    save_mnemonic, save_mnemonic_to_keystore,
};
pub use model::*;
