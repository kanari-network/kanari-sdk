// Copyright (c) KanariNetwork, Inc.
// SPDX-License-Identifier: Apache-2.0

//! Helper steps extracted from `apply_changeset_with_options`. Each helper
//! owns one contiguous block with explicit inputs and outputs; the main flow
//! keeps orchestration, timing markers, and shared state.

use super::{
    AccountAddress, BTreeSet, ChangeSet, Context, FromStr, OBJECT_INDEX_KEY, ObjectOwnerKind,
    ObjectRef, PACKAGE_INDEX_KEY, Result, StateManager, StoredObject, StructTag, ensure,
    object_owned_objects_key,
};
use crate::common::keys::MODULE_INDEX_KEY;
use kanari_storage::keys::MODULE_KEY_PREFIX;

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
            let canonical = Self::canonical_owned_object_id(obj_id)?;
            if seen.insert(canonical.clone()) {
                canonical_deleted.push(canonical);
            }
        }

        // Sui-style: an object that is (re)created in the same changeset is
        // not treated as deleted (e.g. a dynamic-field child moved or returned
        // then recreated). Keep the retain before expanding owned descendants.
        let created_canonical: BTreeSet<String> = changeset
            .created_objects
            .iter()
            .map(|(cid, _)| Self::canonical_owned_object_id(cid))
            .collect::<Result<BTreeSet<_>>>()?;
        canonical_deleted.retain(|id| !created_canonical.contains(id));

        // Transitively expand object-owned descendants. `object_descendants`
        // already walks the whole subtree, so one pass per explicit delete is
        // enough; `seen` keeps the final list deterministic and duplicate-free.
        let explicit = canonical_deleted.clone();
        for parent in explicit {
            for child in self.object_descendants(&parent)? {
                if created_canonical.contains(&child) {
                    continue;
                }
                if seen.insert(child.clone()) {
                    canonical_deleted.push(child);
                }
            }
        }

        // Reflect cascaded deletes in the caller-visible effects.
        let existing_deleted_canonical: BTreeSet<String> = changeset
            .deleted_objects
            .iter()
            .map(|existing| Self::canonical_owned_object_id(existing))
            .collect::<Result<BTreeSet<_>>>()?;
        for id in &canonical_deleted {
            if !existing_deleted_canonical.contains(id) {
                changeset.deleted_objects.push(id.clone());
            }
        }

        for obj_id in &canonical_deleted {
            let stored_id =
                if let Some((stored_id, existing)) = self.load_stored_object_by_any_id(obj_id)? {
                    match existing.owner_kind {
                        ObjectOwnerKind::Immutable => {
                            anyhow::bail!("Object {obj_id} is immutable and cannot be deleted")
                        }
                        ObjectOwnerKind::Shared { .. } => anyhow::bail!(
                            "Shared object {obj_id} cannot be deleted by a transaction"
                        ),
                        _ => {}
                    }
                    changeset.previous_object_refs.entry(obj_id.clone()).or_insert_with(|| {
                        ObjectRef::new(stored_id.clone(), existing.version, existing.digest())
                    });
                    if existing.owner_kind.is_owned() {
                        self.remove_owned_object_index_variants(
                            existing.owner,
                            &existing.owner_kind,
                            obj_id,
                            Some(&stored_id),
                        )?;
                    }
                    if kanari_types::package::PackageModule::is_package_type(&existing.type_name) {
                        self.remove_from_index_list(PACKAGE_INDEX_KEY, &stored_id)?;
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
                    Some(stored_id)
                } else {
                    None
                };

            self.delete_object_overlay(obj_id);
            self.invalidate_supply_inventory_cache();
            if let Some(stored_id) = &stored_id {
                self.remove_from_index_list(OBJECT_INDEX_KEY, stored_id)?;
            }
            self.remove_from_index_list(
                OBJECT_INDEX_KEY,
                &Self::canonical_owned_object_id(obj_id)?,
            )?;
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

            if key.starts_with(MODULE_KEY_PREFIX) {
                let module_key =
                    String::from_utf8(key.clone()).context("Move module key is not valid UTF-8")?;
                if value.is_some() {
                    self.add_to_index_list(MODULE_INDEX_KEY, module_key)?;
                } else {
                    self.remove_from_index_list(MODULE_INDEX_KEY, &module_key)?;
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
        for (field_idx, field) in added_dynamic_fields.iter().enumerate() {
            let parent_id =
                crate::common::ids::canonical_object_id(&field.parent_id).ok_or_else(|| {
                    anyhow::anyhow!("Invalid dynamic-field parent id {}", field.parent_id)
                })?;
            let parent = AccountAddress::from_hex_literal(&parent_id)
                .context("Dynamic-field parent id is not an address")?;
            // The parent is a UID holder address, not necessarily a top-level
            // object: framework code parents fields on nested UIDs (e.g. the
            // `Bag` inside `DenyList`), and Move cannot fabricate a UID by
            // value. The real invariant is that a parent deleted by this very
            // changeset cannot gain children.
            ensure!(
                !changeset.deleted_objects.iter().any(|id| {
                    Self::canonical_owned_object_id(id)
                        .map(|canonical| canonical == parent_id)
                        .unwrap_or(false)
                }),
                "Dynamic field cannot be added to parent {parent_id} deleted in this changeset"
            );
            // An immutable object has no mutable UID: fields cannot be added.
            if let Some((_, parent_object)) = self.load_stored_object_by_any_id(&parent_id)? {
                ensure!(
                    !matches!(parent_object.owner_kind, ObjectOwnerKind::Immutable),
                    "Dynamic field cannot be added to immutable parent {parent_id}"
                );
            }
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
                    // The field object identity is (parent, name type, name
                    // bytes): the value type is deliberately not part of the
                    // derived id. A tx that removes a field and re-adds it
                    // under the same name with a new value type collapses into
                    // one Add op, so a type change is legal here and the
                    // object is fully replaced below. Identity stays strict.
                    existing.data.get(..field_address.as_ref().len())
                        == Some(field_address.as_ref())
                        && existing.data.get(
                            AccountAddress::LENGTH..AccountAddress::LENGTH + field.name_bytes.len()
                        ) == Some(field.name_bytes.as_slice()),
                    "Dynamic-field object {field_id} has inconsistent contents"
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
            if let Some(df) = changeset.added_dynamic_fields.get_mut(field_idx) {
                df.field_object_version = Some(version);
            }
            self.save_object_record(&object)?;
            if existing.is_none() {
                self.add_to_index_list(OBJECT_INDEX_KEY, field_id.clone())?;
                self.add_to_index_list(&object_owned_objects_key(&parent), field_id)?;
            }
            self.invalidate_supply_inventory_cache();
        }

        for (field_idx, field) in removed_dynamic_fields.iter().enumerate() {
            let parent_id =
                crate::common::ids::canonical_object_id(&field.parent_id).ok_or_else(|| {
                    anyhow::anyhow!("Invalid dynamic-field parent id {}", field.parent_id)
                })?;
            // An immutable object has no mutable UID: fields cannot be removed
            // either (deleting the parent cascades through deleted objects).
            if let Some((_, parent_object)) = self.load_stored_object_by_any_id(&parent_id)? {
                ensure!(
                    !matches!(parent_object.owner_kind, ObjectOwnerKind::Immutable),
                    "Dynamic field cannot be removed from immutable parent {parent_id}"
                );
            }
            let field_id = kanari_system_natives::dynamic_field::dynamic_field_object_id(
                &parent_id,
                &field.name_type,
                &field.name_bytes,
            );
            if let Some((stored_id, existing)) = self.load_stored_object_by_any_id(&field_id)? {
                ensure!(
                    existing.owner_kind == ObjectOwnerKind::object_owner(parent_id.clone()),
                    "Dynamic-field object {field_id} is owned by a different parent"
                );
                // Record the previous ref so effects classify this as Deleted.
                if let Some(df) = changeset.removed_dynamic_fields.get_mut(field_idx) {
                    df.field_object_version = Some(existing.version);
                }
                changeset.previous_object_refs.entry(field_id.clone()).or_insert_with(|| {
                    ObjectRef::new(stored_id.clone(), existing.version, existing.digest())
                });
                let expected_uid = AccountAddress::from_hex_literal(&field_id)
                    .context("Derived dynamic-field object id is invalid")?;
                ensure!(
                    existing
                        .type_name
                        .starts_with(&crate::dynamic_object::dynamic_field_type_prefix())
                        && existing.data.get(..AccountAddress::LENGTH)
                            == Some(expected_uid.as_ref())
                        && existing.data.get(
                            AccountAddress::LENGTH..AccountAddress::LENGTH + field.name_bytes.len()
                        ) == Some(field.name_bytes.as_slice()),
                    "Dynamic-field object {field_id} has inconsistent type or contents"
                );

                // Dynamic object fields materialize the child object as a real
                // object owned by the field object. Removing the field must also
                // remove that child object record; otherwise it becomes an
                // orphan owned by a deleted parent.
                if crate::dynamic_object::is_dynamic_object_field_name_type(&field.name_type) {
                    let value_start = AccountAddress::LENGTH + field.name_bytes.len();
                    if let Some(value_bytes) = existing.data.get(value_start..)
                        && let Some(child_id) =
                            crate::dynamic_object::child_object_id_from_value_bytes(value_bytes)
                        && let Some((child_stored_id, child_existing)) =
                            self.load_stored_object_by_any_id(&child_id)?
                    {
                        let still_owned_by_field = child_existing.owner_kind
                            == ObjectOwnerKind::object_owner(field_id.clone())
                            && child_existing.owner == expected_uid;
                        if still_owned_by_field {
                            self.remove_owned_object_index_variants(
                                child_existing.owner,
                                &child_existing.owner_kind,
                                &child_id,
                                Some(&child_stored_id),
                            )?;
                            self.remove_from_index_list(OBJECT_INDEX_KEY, &child_stored_id)?;
                            self.remove_from_index_list(OBJECT_INDEX_KEY, &child_id)?;
                            // Mirror apply_deleted_objects for effects: the
                            // previous ref makes the deletion visible. No
                            // durable tombstone: a DOF child id is derived
                            // and may legitimately be re-added after removal.
                            changeset.previous_object_refs.entry(child_id.clone()).or_insert_with(
                                || {
                                    ObjectRef::new(
                                        child_stored_id.clone(),
                                        child_existing.version,
                                        child_existing.digest(),
                                    )
                                },
                            );
                            self.delete_object_overlay(&child_id);
                            if !changeset.deleted_objects.iter().any(|id| id == &child_id) {
                                changeset.deleted_objects.push(child_id.clone());
                            }
                        } else {
                            // The child was transferred out of the field by
                            // the same transaction (a legitimate pattern:
                            // remove DOF, then transfer the returned child).
                            // Only accept that when the changeset really
                            // rewrote the child; otherwise the ownership
                            // graph is corrupt.
                            let rewritten = changeset.created_objects.iter().any(|(id, _)| {
                                Self::canonical_owned_object_id(id)
                                    .map(|canonical| canonical == child_id)
                                    .unwrap_or(false)
                            });
                            ensure!(
                                rewritten,
                                "Dynamic object field child {child_id} is not owned by field {field_id}"
                            );
                        }
                    }
                }

                self.remove_owned_object_index_variants(
                    existing.owner,
                    &existing.owner_kind,
                    &field_id,
                    Some(&stored_id),
                )?;
                self.remove_from_index_list(OBJECT_INDEX_KEY, &stored_id)?;
                self.remove_from_index_list(OBJECT_INDEX_KEY, &field_id)?;
                self.delete_object_overlay(&field_id);
            }
            self.invalidate_supply_inventory_cache();
        }
        Ok(())
    }
}
