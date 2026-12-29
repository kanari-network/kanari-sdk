//! Fast-path apply for canonical owned `transfer::transfer` batches.

use kanari_types::coin::CoinModule;
use kanari_types::layout::MOVE_UID_BYTES;
use kanari_types::transaction::ObjectOwnerKind;

use super::{
    AccountAddress, BTreeSet, ChangeSet, GAS_COIN, MOVE_U64_BYTES, OBJECT_INDEX_KEY,
    OWNER_INDEX_KEY, Result, StateManager, StoredObject, object_key,
};

impl StateManager {
    fn coin_balance(id: &str, type_name: &str, data: &[u8], allow_zero_uid: bool) -> Option<u64> {
        if !CoinModule::is_coin_type_for(type_name, GAS_COIN)
            || data.len() != MOVE_UID_BYTES + MOVE_U64_BYTES
        {
            return None;
        }
        let canonical = crate::common::ids::canonical_object_id(id)?;
        let expected = AccountAddress::from_hex_literal(&canonical).ok()?;
        let uid = &data[..MOVE_UID_BYTES];
        if uid != expected.as_ref() && (!allow_zero_uid || uid.iter().any(|byte| *byte != 0)) {
            return None;
        }
        CoinModule::read_balance(data)
    }

    /// Applies the strict two-created-object shape emitted by
    /// `0x2::transfer::transfer` for an owned native coin. The source, DAO fee,
    /// and gas objects are all checked against the same pre-state first.
    pub fn try_apply_owned_transfer_batch_without_supply_validation(
        &mut self,
        changesets: &[ChangeSet],
    ) -> Result<bool> {
        if changesets.is_empty() {
            return Ok(true);
        }
        use rayon::prelude::*;

        struct Update {
            keys: [Vec<u8>; 3],
            bytes: [Vec<u8>; 3],
            old_owner: AccountAddress,
            new_owner: AccountAddress,
        }

        let existing = changesets
            .par_iter()
            .map(|changeset| -> Result<Option<(StoredObject, StoredObject)>> {
                if changeset.input_objects.len() != 1 || changeset.gas_object_refs.len() != 1 {
                    return Ok(None);
                }
                let Some(source_id) = crate::common::ids::canonical_object_id(
                    &changeset.input_objects[0].object_ref.object_id,
                ) else {
                    return Ok(None);
                };
                let Some((_, source)) = self.load_stored_object_by_any_id(&source_id)? else {
                    return Ok(None);
                };
                let Some((_, gas)) =
                    self.load_stored_object_by_any_id(&changeset.gas_object_refs[0].object_id)?
                else {
                    return Ok(None);
                };
                Ok(Some((source, gas)))
            })
            .collect::<Result<Vec<_>>>()?;

        let dao_owner = self.genesis_addresses.dao();
        let prepared = changesets
            .par_iter()
            .zip(existing.into_par_iter())
            .map(|(changeset, state)| -> Result<Option<Update>> {
                let Some((source_existing, gas_existing)) = state else {
                    return Ok(None);
                };
                if !changeset.success
                    || !changeset.events.is_empty()
                    || !changeset.shared_inputs.is_empty()
                    || !changeset.immutable_inputs.is_empty()
                    || !changeset.deleted_objects.is_empty()
                    || !changeset.added_dynamic_fields.is_empty()
                    || !changeset.removed_dynamic_fields.is_empty()
                    || !changeset.move_writes.is_empty()
                    || changeset.created_objects.len() != 2
                    || changeset.explicit_object_changes.len() != 2
                    || changeset.gas_fee_coins.len() != 1
                    || changeset.gas_object_refs.len() != 1
                    || changeset.input_objects.len() != 1
                    || !changeset.input_objects[0].mutable
                {
                    return Ok(None);
                }
                let Some(payment) = &changeset.gas_payment else {
                    return Ok(None);
                };
                if payment.payment_objects.len() != 1 || changeset.gas_fee_total() == 0 {
                    return Ok(None);
                }
                let Some(payment_owner) = payment.owner_account_strict() else {
                    return Ok(None);
                };
                let Some(source_id) = crate::common::ids::canonical_object_id(
                    &changeset.input_objects[0].object_ref.object_id,
                ) else {
                    return Ok(None);
                };
                let Some(gas_id) = crate::common::ids::canonical_object_id(
                    &changeset.gas_object_refs[0].object_id,
                ) else {
                    return Ok(None);
                };
                let Some(fee_id) =
                    crate::common::ids::canonical_object_id(&changeset.gas_fee_coins[0])
                else {
                    return Ok(None);
                };
                let Some(payment_id) =
                    crate::common::ids::canonical_object_id(&payment.payment_objects[0].object_id)
                else {
                    return Ok(None);
                };
                if source_id == gas_id
                    || source_id == fee_id
                    || gas_id == fee_id
                    || payment_id != gas_id
                    || source_existing.owner != payment_owner
                    || gas_existing.owner != payment_owner
                    || !matches!(source_existing.owner_kind, ObjectOwnerKind::AddressOwner(_))
                    || !matches!(gas_existing.owner_kind, ObjectOwnerKind::AddressOwner(_))
                    || matches!(source_existing.owner_kind, ObjectOwnerKind::Immutable)
                    || matches!(gas_existing.owner_kind, ObjectOwnerKind::Immutable)
                {
                    return Ok(None);
                }

                let mut source_created = None;
                let mut fee_created = None;
                let mut created_ids = BTreeSet::new();
                for (raw_id, created) in &changeset.created_objects {
                    let Some(id) = crate::common::ids::canonical_object_id(raw_id) else {
                        return Ok(None);
                    };
                    if !created_ids.insert(id.clone()) {
                        return Ok(None);
                    }
                    if id == source_id {
                        if source_created.is_some() {
                            return Ok(None);
                        }
                        source_created = Some((id, created));
                    } else if id == fee_id {
                        if fee_created.is_some() {
                            return Ok(None);
                        }
                        fee_created = Some((id, created));
                    } else {
                        return Ok(None);
                    }
                }
                for change in &changeset.explicit_object_changes {
                    let Some(id) =
                        crate::common::ids::canonical_object_id(&change.object_ref.object_id)
                    else {
                        return Ok(None);
                    };
                    if !created_ids.contains(&id) {
                        return Ok(None);
                    }
                }
                let (Some((source_id, source_created)), Some((fee_id, fee_created))) =
                    (source_created, fee_created)
                else {
                    return Ok(None);
                };
                let Some(source_balance) = Self::coin_balance(
                    &source_id,
                    &source_existing.type_name,
                    &source_existing.data,
                    false,
                ) else {
                    return Ok(None);
                };
                let Some(next_balance) = Self::coin_balance(
                    &source_id,
                    &source_created.type_name,
                    &source_created.data,
                    false,
                ) else {
                    return Ok(None);
                };
                let Some(gas_balance) =
                    Self::coin_balance(&gas_id, &gas_existing.type_name, &gas_existing.data, false)
                else {
                    return Ok(None);
                };
                let Some(fee_balance) =
                    Self::coin_balance(&fee_id, &fee_created.type_name, &fee_created.data, true)
                else {
                    return Ok(None);
                };
                let Some(source_next_version) = source_existing.version.checked_add(1) else {
                    return Ok(None);
                };
                let Some(gas_next_version) = gas_existing.version.checked_add(1) else {
                    return Ok(None);
                };
                if source_created.owner == source_existing.owner
                    || source_created.type_name != source_existing.type_name
                    || gas_existing.type_name != source_existing.type_name
                    || !matches!(source_created.owner_kind, ObjectOwnerKind::AddressOwner(_))
                    || source_created.version != source_next_version
                    || next_balance != source_balance
                    || fee_created.owner != dao_owner
                    || !matches!(fee_created.owner_kind, ObjectOwnerKind::AddressOwner(_))
                    || fee_balance != changeset.gas_fee_total()
                    || gas_balance < fee_balance
                {
                    return Ok(None);
                }

                let mut gas_object = gas_existing.clone();
                gas_object.id = gas_id.clone();
                gas_object.version = gas_next_version;
                gas_object.data[MOVE_UID_BYTES..]
                    .copy_from_slice(&(gas_balance - fee_balance).to_le_bytes());
                Ok(Some(Update {
                    keys: [object_key(&source_id), object_key(&fee_id), object_key(&gas_id)],
                    bytes: [
                        bcs::to_bytes(
                            &source_created.to_stored_object(&source_id, source_created.version),
                        )?,
                        bcs::to_bytes(
                            &fee_created.to_stored_object(&fee_id, fee_created.initial_version()),
                        )?,
                        bcs::to_bytes(&gas_object)?,
                    ],
                    old_owner: source_existing.owner,
                    new_owner: source_created.owner,
                }))
            })
            .collect::<Vec<_>>();

        let mut seen = ahash::AHashSet::with_capacity(prepared.len() * 3);
        let mut updates = Vec::with_capacity(prepared.len());
        for entry in prepared {
            let Some(update) = entry? else {
                return Ok(false);
            };
            if !update.keys.iter().all(|key| seen.insert(key.clone())) {
                return Ok(false);
            }
            updates.push(update);
        }

        let mut owners = ahash::AHashSet::new();
        owners.insert(dao_owner);
        for update in updates {
            owners.insert(update.old_owner);
            owners.insert(update.new_owner);
            for (key, bytes) in update.keys.into_iter().zip(update.bytes) {
                std::sync::Arc::make_mut(&mut self.overlay).insert(key, Some(bytes));
            }
        }
        let cache = std::sync::Arc::make_mut(&mut self.index_cache);
        for owner in owners {
            cache.remove(&crate::common::keys::owned_objects_key(&owner));
        }
        cache.remove(OBJECT_INDEX_KEY);
        cache.remove(OWNER_INDEX_KEY);
        self.advance_access_versions_for_unique_keys(seen.into_iter().collect())?;
        Ok(true)
    }
}
