// Copyright (c) KanariNetwork, Inc.
// SPDX-License-Identifier: Apache-2.0

//! System epoch-state identity: deterministic derivation, never stored.
//!
//! The canonical epoch object's address is a pure function of its
//! genesis seed (same derivation style as the system clock), so no
//! pointer key is persisted anywhere. Existence is checked against
//! the live object.

use super::{AccountAddress, Result, StateManager};
use kanari_types::genesis::GenesisModule;

/// Deterministic address of the canonical system epoch-state object.
fn derived_system_epoch_id() -> Result<AccountAddress> {
    crate::common::ids::derive_genesis_object_id(GenesisModule::EPOCH_STATE_TX_HASH_SEED)
}

impl StateManager {
    /// The canonical system epoch-state id if the object exists.
    pub(crate) fn get_system_epoch_object_id(&self) -> Result<Option<AccountAddress>> {
        let id = derived_system_epoch_id()?;
        let object_id = crate::common::ids::object_id_for_address(&id);
        match self.get_object(&object_id)? {
            Some(_) => Ok(Some(id)),
            None => Ok(None),
        }
    }
}
