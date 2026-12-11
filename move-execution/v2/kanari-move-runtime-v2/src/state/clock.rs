// Copyright (c) KanariNetwork, Inc.
// SPDX-License-Identifier: Apache-2.0

//! System clock identity: deterministic genesis derivation, never stored.
//!
//! The canonical clock's address is a pure function of the genesis seed
//! (the same derivation genesis uses to create the object), so no pointer
//! key is persisted anywhere. Existence is checked against the live object.

use super::{AccountAddress, Result, StateManager};
use kanari_types::genesis::GenesisModule;

/// Deterministic address of the canonical system clock object.
fn derived_system_clock_id() -> Result<AccountAddress> {
    crate::common::ids::derive_genesis_object_id(GenesisModule::CLOCK_TX_HASH_SEED)
}

impl StateManager {
    /// The canonical system clock id if the genesis clock object exists.
    pub(crate) fn get_system_clock_object_id(&self) -> Result<Option<AccountAddress>> {
        let id = derived_system_clock_id()?;
        let object_id = crate::common::ids::object_id_for_address(&id);
        match self.get_object(&object_id)? {
            Some(_) => Ok(Some(id)),
            None => Ok(None),
        }
    }
}
