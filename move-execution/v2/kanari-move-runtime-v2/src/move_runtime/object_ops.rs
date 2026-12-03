// Copyright (c) KanariNetwork, Inc.
// SPDX-License-Identifier: Apache-2.0

//! Object manipulation operations for the Move runtime.

use crate::common::ids::canonical_object_id;
use crate::{changeset::ChangeSet, storage::object_storage::StoredObject};
use kanari_system_natives::transfer_natives::TransferredObject;
use kanari_types::object::INITIAL_OBJECT_VERSION;
use log::debug;
use move_core_types::language_storage::StructTag;
use std::str::FromStr;

impl super::MoveRuntime {
    pub(crate) fn add_transferred_objects_to_changeset(
        &self,
        cs: &mut ChangeSet,
        transferred: Vec<TransferredObject>,
        persist_runtime_state: bool,
        state_overlay: crate::StateOverlayView<'_>,
    ) -> anyhow::Result<()> {
        let count = transferred.len();
        debug!("Processing {} transferred objects", count);

        for obj in transferred {
            let id = obj.object_id;
            let obj_type = obj.object_type;
            let owner = obj.recipient;
            let data = obj.data;
            let should_persist = obj.should_persist;

            debug!(
                "Adding transferred object: id={} type={} owner={} data_len={}",
                id,
                obj_type,
                owner,
                data.len()
            );

            if !should_persist {
                debug!("Skipping non-persistable transferred object {}", id);
                continue;
            }

            let normalized_id =
                if id.trim().starts_with("0x") { id.clone() } else { format!("0x{}", id.trim()) };
            let canonical_id = match canonical_object_id(&normalized_id) {
                Some(id) => id,
                None => {
                    debug!("Skipping transferred object with invalid object id: {}", id);
                    continue;
                }
            };

            let existing = self.get_object_for_execution(
                &canonical_id,
                state_overlay.map(std::sync::Arc::as_ref),
            )?;
            let next_version = existing
                .as_ref()
                .map(|existing| existing.version.saturating_add(1))
                .unwrap_or(INITIAL_OBJECT_VERSION);
            // The native transfer event carries the new ownership mode. Keep
            // the current mode only for reads/updates that do not transfer an
            // existing object; retaining it on a transfer makes the Move call
            // succeed while the object remains indexed under its old owner.
            let owner_kind = if obj.is_frozen {
                kanari_types::transaction::ObjectOwnerKind::Immutable
            } else if obj.is_shared {
                let initial_shared_version = existing
                    .as_ref()
                    .and_then(|stored| stored.owner_kind.initial_shared_version())
                    .unwrap_or(next_version);
                kanari_types::transaction::ObjectOwnerKind::Shared { initial_shared_version }
            } else {
                kanari_types::transaction::ObjectOwnerKind::address_owner(&owner)
            };

            if persist_runtime_state {
                let stored_obj = StoredObject {
                    id: canonical_id.clone(),
                    owner,
                    owner_kind: owner_kind.clone(),
                    type_name: obj_type.clone(),
                    data: data.clone(),
                    version: next_version,
                };

                self.object_storage.store_object(stored_obj).map_err(|error| {
                    anyhow::anyhow!(
                        "Failed to persist transferred object {} to storage: {}",
                        canonical_id,
                        error
                    )
                })?;
                debug!("Object {} persisted to ObjectStorage", canonical_id);
            }

            cs.created_objects.retain(|(existing_id, _)| existing_id != &canonical_id);

            if let Ok(struct_tag) = StructTag::from_str(&obj_type)
                && self.is_treasury_cap_object(&struct_tag)
                && let Some(total) = self.extract_treasury_total_from_bytes(&data)
            {
                debug!("Detected canonical TreasuryCap object: supply={}", total);
            }

            let created = Self::build_created_object(
                owner,
                owner_kind,
                &canonical_id,
                &obj_type,
                data,
                next_version,
            );

            debug!(
                "Object {} - UID: {:?}, ID: {:?}",
                canonical_id,
                created.uid.as_ref().map(|u| u.address()),
                created.id.as_ref().map(|i| i.address())
            );

            cs.created_objects.push((canonical_id, created));
        }

        if count > 0 {
            debug!("Total {} objects added to changeset", count);
        }
        Ok(())
    }
}

#[cfg(test)]
#[path = "../../tests/unit/object_ops_tests.rs"]
mod tests;
