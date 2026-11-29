// Copyright (c) KanariNetwork, Inc.
// SPDX-License-Identifier: Apache-2.0

//! Treasury persistence and owned-object index maintenance for apply.

use super::*;

impl StateManager {
    /// Canonical owned-object id used as the index key.
    pub(crate) fn canonical_owned_object_id(object_id: &str) -> String {
        crate::common::ids::canonical_object_id_invariant(object_id)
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
