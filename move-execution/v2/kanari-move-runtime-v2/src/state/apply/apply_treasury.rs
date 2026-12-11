// Copyright (c) KanariNetwork, Inc.
// SPDX-License-Identifier: Apache-2.0

//! Treasury persistence and owned-object index maintenance for apply.

use super::{
    AccountAddress, GAS_COIN, OWNER_INDEX_KEY, ObjectOwnerKind, Result, StateManager, ensure,
    owned_index_key, owned_objects_key,
};

impl StateManager {
    /// Canonical owned-object id used as the index key. Fallible: ids
    /// reaching this helper include store/index entries, so malformed
    /// (corrupt or attacker-influenced) spellings must error instead of
    /// panicking the node.
    pub(crate) fn canonical_owned_object_id(object_id: &str) -> Result<String> {
        crate::common::ids::canonical_object_id(object_id)
            .ok_or_else(|| anyhow::anyhow!("invalid object id {object_id}"))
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
            "Native TreasuryCap underflow: explicit burn {burn_amount} exceeds issued {issued}"
        );
        self.save_native_total_supply(issued - burn_amount)
    }

    /// Remove one object from the owner's index using its single canonical
    /// spelling (plus the stored record's id when it differs).
    pub(crate) fn remove_owned_object_index_variants(
        &mut self,
        owner: AccountAddress,
        owner_kind: &ObjectOwnerKind,
        object_id: &str,
        stored_id: Option<&str>,
    ) -> Result<()> {
        let Some(owner_key) = owned_index_key(&owner, owner_kind) else {
            return Ok(());
        };
        let canonical_id = Self::canonical_owned_object_id(object_id)?;
        self.remove_from_index_list(&owner_key, &canonical_id)?;
        if let Some(stored_id) = stored_id {
            let stored_canonical = Self::canonical_owned_object_id(stored_id)?;
            if stored_canonical != canonical_id {
                self.remove_from_index_list(&owner_key, &stored_canonical)?;
            }
        }
        // An address is an owner only while it owns at least one address-owned
        // object. Dropping the last membership must also drop the owner entry,
        // otherwise incremental state diverges from a rebuild and
        // `owner_addresses()` reports an address that owns nothing.
        if matches!(owner_kind, ObjectOwnerKind::AddressOwner(_))
            && self.load_index_set_cached(&owner_key)?.is_empty()
        {
            self.remove_from_index_list(OWNER_INDEX_KEY, &owner.to_hex_literal())?;
        }
        Ok(())
    }

    pub(crate) fn add_owned_object_index(
        &mut self,
        owner: AccountAddress,
        owner_kind: &ObjectOwnerKind,
        object_id: &str,
    ) -> Result<()> {
        let Some(owner_key) = owned_index_key(&owner, owner_kind) else {
            return Ok(());
        };
        self.add_to_index_list(&owner_key, Self::canonical_owned_object_id(object_id)?)
    }

    pub(crate) fn refresh_owned_object_index(
        &mut self,
        owner: AccountAddress,
        previous_owner: Option<AccountAddress>,
        previous_owner_kind: Option<&ObjectOwnerKind>,
        owner_kind: &ObjectOwnerKind,
        object_id: &str,
        stored_id: Option<&str>,
    ) -> Result<()> {
        if let (Some(previous_owner), Some(previous_owner_kind)) =
            (previous_owner, previous_owner_kind)
        {
            self.remove_owned_object_index_variants(
                previous_owner,
                previous_owner_kind,
                object_id,
                stored_id,
            )?;
        }
        self.add_owned_object_index(owner, owner_kind, object_id)
    }

    pub(crate) fn add_many_owned_object_index(
        &mut self,
        owner: AccountAddress,
        object_ids: Vec<String>,
    ) -> Result<()> {
        self.add_many_to_index_list(&owned_objects_key(&owner), object_ids)
    }
}
