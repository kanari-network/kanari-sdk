// Copyright (c) KanariNetwork, Inc.
// SPDX-License-Identifier: Apache-2.0

//! Helper steps extracted from `apply_changeset_with_options`. Each helper
//! owns one contiguous block with explicit inputs and outputs; the main flow
//! keeps orchestration, timing markers, and shared state.

use super::{
    AccountAddress, BTreeSet, ChangeSet, CollectionModule, Context, FromStr, ObjectOwnerKind,
    ObjectRef, Result, StateManager, StoredObject, StructTag, collection_members_key, ensure,
    object_key, object_owned_objects_key,
};

impl StateManager {
    /// Process deleted objects: drop index entries and tombstone overlay keys.
    ///
    /// Sui parity: deleting an object also deletes every object it owns. The
    /// cascaded ids are appended to `changeset.deleted_objects` before the
    /// deletes are applied so transaction effects, not just internal state,
    /// report the whole subtree as deleted.
    pub(crate) fn apply_deleted_objects(&mut self, changeset: &mut ChangeSet) -> Result<()> {
        let mut canonical_deleted = Vec::new();
        let mut seen = BTreeSet::new();
        for obj_id in &changeset.deleted_objects {
            let canonical = Self::canonical_owned_object_id(obj_id);
            if seen.insert(canonical.clone()) {
                canonical_deleted.push(canonical);
            }
        }

        // Sui-style: an object that is (re)created in the same changeset is
        // not treated as deleted (e.g. a dynamic-field child moved or returned
        // then recreated). Keep the retain before expanding owned descendants.
        canonical_deleted.retain(|id| {
            !changeset
                .created_objects
                .iter()
                .any(|(cid, _)| Self::canonical_owned_object_id(cid) == *id)
        });

        // Transitively expand object-owned descendants. `object_descendants`
        // already walks the whole subtree, so one pass per explicit delete is
        // enough; `seen` keeps the final list deterministic and duplicate-free.
        let explicit = canonical_deleted.clone();
        for parent in explicit {
            for child in self.object_descendants(&parent)? {
                if seen.insert(child.clone()) {
                    canonical_deleted.push(child);
                }
            }
        }

        // Reflect cascaded deletes in the caller-visible effects.
        for id in &canonical_deleted {
            if !changeset
                .deleted_objects
                .iter()
                .any(|existing| Self::canonical_owned_object_id(existing) == *id)
            {
                changeset.deleted_objects.push(id.clone());
            }
        }

        for obj_id in &canonical_deleted {
            let (obj_key, stored_id) =
                if let Some((stored_id, existing)) = self.load_stored_object_by_any_id(obj_id)? {
                    changeset.previous_object_refs.entry(obj_id.clone()).or_insert_with(|| {
                        ObjectRef::new(stored_id.clone(), existing.version, existing.digest())
                    });
                    let obj_key = object_key(&stored_id);
                    if existing.owner_kind.is_owned() {
                        self.remove_owned_object_index_variants(
                            existing.owner,
                            &existing.owner_kind,
                            obj_id,
                            Some(&stored_id),
                        )?;
                    }
                    // Durable tombstone: a deleted object id can never be reused.
                    self.save_internal(
                        &crate::state::deleted_object_key(obj_id),
                        &crate::state::DeletedObjectRecord {
                            object_id: obj_id.clone(),
                            version: existing.version,
                            digest: existing.digest(),
                        },
                    )?;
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
    /// and `MintLog` events.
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

    /// Apply canonical Move module and system-metadata writes to the overlay,
    /// keeping the module index in step.
    pub(crate) fn apply_move_writes(&mut self, changeset: &ChangeSet) -> Result<()> {
        // Move modules and host metadata share the canonical overlay with objects.
        // Keeping them here prevents speculative VM execution from mutating the
        // shared database before the checkpoint is validated and committed.
        for (key, value) in &changeset.move_writes {
            if let Some(bytes) = value {
                self.save_internal(key, bytes)?
            } else {
                std::sync::Arc::make_mut(&mut self.overlay).insert(key.clone(), None);
                self.invalidate_supply_inventory_cache();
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
    pub(crate) fn apply_dynamic_fields(&mut self, changeset: &mut ChangeSet) -> Result<()> {
        // Clone the field lists so `previous_object_refs` can be updated while
        // recording effects; the applied fields themselves are unchanged.
        let added_dynamic_fields = changeset.added_dynamic_fields.clone();
        let removed_dynamic_fields = changeset.removed_dynamic_fields.clone();
        for field in &added_dynamic_fields {
            let parent_id =
                crate::common::ids::canonical_object_id(&field.parent_id).ok_or_else(|| {
                    anyhow::anyhow!("Invalid dynamic-field parent id {}", field.parent_id)
                })?;
            let parent = AccountAddress::from_hex_literal(&parent_id)
                .context("Dynamic-field parent id is not an address")?;
            let field_id = kanari_system_natives::dynamic_field::dynamic_field_object_id(
                &parent_id,
                &field.name_type,
                &field.name_bytes,
            );
            let field_address = AccountAddress::from_hex_literal(&field_id)
                .context("Derived dynamic-field object id is invalid")?;
            let type_name = kanari_system_natives::dynamic_field::dynamic_field_type_name(
                &field.name_type,
                &field.value_type,
            );
            StructTag::from_str(&type_name)
                .with_context(|| format!("Invalid dynamic-field object type {type_name}"))?;

            let mut data = field_address.as_ref().to_vec();
            data.extend_from_slice(&field.name_bytes);
            data.extend_from_slice(&field.value_bytes);

            let existing = self.load_stored_object_by_any_id(&field_id)?;
            let version = if let Some((stored_id, existing)) = &existing {
                ensure!(
                    existing.owner_kind == ObjectOwnerKind::object_owner(parent_id.clone()),
                    "Dynamic-field object {field_id} is owned by a different parent"
                );
                ensure!(
                    // A field's value type is part of its identity.
                    existing.type_name == type_name
                        && existing.data.get(..field_address.as_ref().len())
                            == Some(field_address.as_ref())
                        && existing.data.get(
                            AccountAddress::LENGTH..AccountAddress::LENGTH + field.name_bytes.len()
                        ) == Some(field.name_bytes.as_slice()),
                    "Dynamic-field object {field_id} has inconsistent type or contents"
                );
                // Record the previous ref so effects classify this as Mutated.
                changeset.previous_object_refs.entry(field_id.clone()).or_insert_with(|| {
                    ObjectRef::new(stored_id.clone(), existing.version, existing.digest())
                });
                existing.version.checked_add(1).context("Dynamic-field object version overflow")?
            } else {
                1
            };
            let object = StoredObject {
                id: field_id.clone(),
                owner: parent,
                owner_kind: ObjectOwnerKind::object_owner(parent_id),
                type_name,
                data,
                version,
            };
            self.save_internal(&object_key(&field_id), &object)?;
            if existing.is_none() {
                self.add_to_index_list(b"object_index", field_id.clone())?;
                self.add_to_index_list(&object_owned_objects_key(&parent), field_id)?;
            }
            self.invalidate_supply_inventory_cache();
        }

        for field in &removed_dynamic_fields {
            let parent_id =
                crate::common::ids::canonical_object_id(&field.parent_id).ok_or_else(|| {
                    anyhow::anyhow!("Invalid dynamic-field parent id {}", field.parent_id)
                })?;
            let field_id = kanari_system_natives::dynamic_field::dynamic_field_object_id(
                &parent_id,
                &field.name_type,
                &field.name_bytes,
            );
            if let Some((stored_id, existing)) = self.load_stored_object_by_any_id(&field_id)? {
                ensure!(
                    existing.owner_kind == ObjectOwnerKind::object_owner(parent_id),
                    "Dynamic-field object {field_id} is owned by a different parent"
                );
                // Record the previous ref so effects classify this as Deleted.
                changeset.previous_object_refs.entry(field_id.clone()).or_insert_with(|| {
                    ObjectRef::new(stored_id.clone(), existing.version, existing.digest())
                });
                let expected_uid = AccountAddress::from_hex_literal(&field_id)
                    .context("Derived dynamic-field object id is invalid")?;
                ensure!(
                    existing.type_name.starts_with("0x2::dynamic_field::Field<")
                        && existing.data.get(..AccountAddress::LENGTH)
                            == Some(expected_uid.as_ref())
                        && existing.data.get(
                            AccountAddress::LENGTH..AccountAddress::LENGTH + field.name_bytes.len()
                        ) == Some(field.name_bytes.as_slice()),
                    "Dynamic-field object {field_id} has inconsistent type or contents"
                );
                self.remove_owned_object_index_variants(
                    existing.owner,
                    &existing.owner_kind,
                    &field_id,
                    Some(&stored_id),
                )?;
                self.remove_from_index_list(b"object_index", &stored_id)?;
                self.remove_from_index_list(b"object_index", &field_id)?;
                std::sync::Arc::make_mut(&mut self.overlay).insert(object_key(&stored_id), None);
            }
            self.invalidate_supply_inventory_cache();
        }
        Ok(())
    }
}
