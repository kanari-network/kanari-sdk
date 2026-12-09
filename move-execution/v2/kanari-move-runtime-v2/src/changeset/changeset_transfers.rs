// Copyright (c) KanariNetwork, Inc.
// SPDX-License-Identifier: Apache-2.0

//! Object-only balance semantics on a changeset.
//!
//! There is no native mint/burn hint any more. Supply changes only when a
//! `TreasuryCap<T>` object is created or mutated by Move (or when the backend
//! burn path writes the reduced cap explicitly). Transfers are object
//! mutations expressed in `created_objects` / `deleted_objects`.

use crate::changeset::ChangeSet;
use move_core_types::account_address::AccountAddress;

impl ChangeSet {
    /// Native transfer is an object mutation; no account metadata is recorded.
    pub const fn transfer(&mut self, _from: AccountAddress, _to: AccountAddress, _amount: u64) {}
}
