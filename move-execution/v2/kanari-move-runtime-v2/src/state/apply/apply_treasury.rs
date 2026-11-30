// Copyright (c) KanariNetwork, Inc.
// SPDX-License-Identifier: Apache-2.0

//! Treasury persistence and owned-object index maintenance for apply.

use super::*;

impl StateManager {
    /// Canonical owned-object id used as the index key.
    pub(crate) fn canonical_owned_object_id(object_id: &str) -> String {
        crate::common::ids::canonical_object_id_invariant(object_id)
    }

    /// Lower the native cap for an explicitly authorised native burn.
    ///
    /// The amount comes from the native burn path, which proved it against the
    /// canonical `Coin<KANARI>` object. A concurrent Move-written cap update is
    /// a second authority for the same supply and must fail closed instead of
    /// being applied twice.
    pub(crate) fn apply_explicit_native_burn(
        &mut self,
        burn_amount: u64,
        native_cap_updated: bool,
    ) -> Result<()> {
        if burn_amount == 0 {
            return Ok(());
        }
        ensure!(
            !native_cap_updated,
            "Explicit native burn conflicts with a TreasuryCap<KANARI> object update"
        );
        let issued = self.issued_supply_for_token(GAS_COIN)?;
        ensure!(
            issued >= burn_amount,
            "Native TreasuryCap underflow: explicit burn {} exceeds issued {}",
            burn_amount,
            issued
        );
        self.save_native_total_supply(issued - burn_amount)
    }

    /// Remove one object from the owner's index using its single canonical
    /// spelling (plus the stored record's id when it differs).
    pub(crate) fn remove_owned_object_index_variants(
        &mut self,
        owner: AccountAddress,
        object_id: &str,
        stored_id: Option<&str>,
    ) -> Result<()> {
        let owner_key = owned_objects_key(&owner);
        let canonical_id = Self::canonical_owned_object_id(object_id);
        self.remove_from_index_list(&owner_key, &canonical_id)?;
        if let Some(stored_id) = stored_id {
            let stored_canonical = Self::canonical_owned_object_id(stored_id);
            if stored_canonical != canonical_id {
                self.remove_from_index_list(&owner_key, &stored_canonical)?;
            }
        }
        Ok(())
    }

    pub(crate) fn refresh_owned_object_index(
        &mut self,
        owner: AccountAddress,
        object_id: &str,
        stored_id: Option<&str>,
    ) -> Result<()> {
        self.remove_owned_object_index_variants(owner, object_id, stored_id)?;
        self.add_to_index_list(
            &owned_objects_key(&owner),
            Self::canonical_owned_object_id(object_id),
        )
    }

    pub(crate) fn add_many_owned_object_index(
        &mut self,
        owner: AccountAddress,
        object_ids: Vec<String>,
    ) -> Result<()> {
        self.add_many_to_index_list(&owned_objects_key(&owner), object_ids)
    }
}
