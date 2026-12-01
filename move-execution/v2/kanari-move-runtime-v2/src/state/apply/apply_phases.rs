// Copyright (c) KanariNetwork, Inc.
// SPDX-License-Identifier: Apache-2.0

//! Helper steps extracted from `apply_changeset_with_options`. Each helper
//! owns one contiguous block with explicit inputs and outputs; the main flow
//! keeps orchestration, timing markers, and shared state.

use super::*;

impl StateManager {
    /// Process deleted objects: drop index entries and tombstone overlay keys.
    pub(crate) fn apply_deleted_objects(&mut self, changeset: &ChangeSet) -> Result<()> {
        for obj_id in &changeset.deleted_objects {
            let (obj_key, stored_id) =
                if let Some((stored_id, existing)) = self.load_stored_object_by_any_id(obj_id)? {
                    let obj_key = object_key(&stored_id);
                    if matches!(existing.owner_kind, ObjectOwnerKind::AddressOwner(_)) {
                        self.remove_owned_object_index_variants(
                            existing.owner,
                            obj_id,
                            Some(&stored_id),
                        )?;
                    }
                    (obj_key, Some(stored_id))
                } else {
                    (object_key(obj_id), None)
                };

            std::sync::Arc::make_mut(&mut self.overlay).insert(obj_key, None);
            self.invalidate_supply_inventory_cache();
            if let Some(stored_id) = &stored_id {
                self.remove_from_index_list(b"object_index", stored_id)?;
            }
            self.remove_from_index_list(b"object_index", &Self::canonical_owned_object_id(obj_id))?;
        }
        Ok(())
    }

    /// Index collections and NFT collection memberships from created objects
    /// and MintLog events.
    pub(crate) fn index_collections(&mut self, changeset: &ChangeSet) -> Result<()> {
        // 1. Check for newly created Objects to index Collections
        for (obj_id, created) in &changeset.created_objects {
            // If this is a Collection type Object, record it in the global index
            if CollectionModule::is_collection_type(&created.type_) {
                self.add_to_index_list(b"nft_collection_index", obj_id.clone())?;
            }
        }

        // 2. Check Events to index NFT <-> Collection relationships
        for event in &changeset.events {
            // MintLog payload layout is mirrored by `CollectionModule::mint_log_ids`.
            if CollectionModule::is_mint_log_type(&event.type_tag) {
                let Some((nft_id, coll_id)) = CollectionModule::mint_log_ids(&event.event_data)
                else {
                    log::warn!(
                        "Skipping malformed MintLog object ids while indexing collection members"
                    );
                    continue;
                };

                // Record in Collection member index (O(1) Access)
                let key =
                    collection_members_key(&crate::common::ids::object_id_for_address(&coll_id));
                self.add_to_index_list(&key, crate::common::ids::object_id_for_address(&nft_id))?;
            }
        }
        Ok(())
    }

    /// Apply canonical Move module/resource writes to the overlay, keeping the
    /// module index in step.
    pub(crate) fn apply_move_writes(&mut self, changeset: &ChangeSet) -> Result<()> {
        // Move modules/resources are part of the same canonical overlay as objects and
        // balances. Keeping them here prevents speculative VM execution from mutating the
        // shared database before the checkpoint is validated and committed.
        for (key, value) in &changeset.move_writes {
            match value {
                Some(bytes) => self.save_internal(key, bytes)?,
                None => {
                    std::sync::Arc::make_mut(&mut self.overlay).insert(key.clone(), None);
                    self.invalidate_supply_inventory_cache();
                }
            }

            if key.starts_with(b"module:") {
                let module_key =
                    String::from_utf8(key.clone()).context("Move module key is not valid UTF-8")?;
                if value.is_some() {
                    self.add_to_index_list(b"module_index", module_key)?;
                } else {
                    self.remove_from_index_list(b"module_index", &module_key)?;
                }
            }
        }
        Ok(())
    }

    /// Apply dynamic-field additions and removals to the overlay.
    pub(crate) fn apply_dynamic_fields(&mut self, changeset: &ChangeSet) -> Result<()> {
        // =====================================================================
        // Process Dynamic Fields into State Overlay.
        // =====================================================================
        for (object_id, name_bytes, value_bytes) in &changeset.added_dynamic_fields {
            let df_key = dynamic_field_key(object_id, name_bytes);
            self.save_internal(&df_key, value_bytes)?;
        }

        for (object_id, name_bytes) in &changeset.removed_dynamic_fields {
            let df_key = dynamic_field_key(object_id, name_bytes);
            // Record as None so commit() will delete it from RocksDB
            std::sync::Arc::make_mut(&mut self.overlay).insert(df_key, None);
            self.invalidate_supply_inventory_cache();
        }
        Ok(())
    }
}
