// Copyright (c) KanariNetwork, Inc.
// SPDX-License-Identifier: Apache-2.0

//! Fast-path batch apply for canonical owned `pay::split_and_transfer` shapes.

use kanari_types::coin::CoinModule;
use kanari_types::layout::MOVE_UID_BYTES;
use kanari_types::transaction::ObjectOwnerKind;

use super::{
    AccountAddress, BTreeSet, ChangeSet, GAS_COIN, MOVE_U64_BYTES, OBJECT_INDEX_KEY,
    OWNER_INDEX_KEY, Result, StateManager, StoredObject, object_key,
};

impl StateManager {
    /// Strict parser for the canonical `Coin<KANARI>` layout used by the owned
    /// pay fast path. A host-created fee coin may carry a zero embedded UID
    /// because its id is supplied explicitly; Move-created coins must carry
    /// their own object id, otherwise a phantom `0x0` object could be written.
    fn owned_pay_coin_balance(
        object_id: &str,
        type_name: &str,
        data: &[u8],
        allow_zero_uid: bool,
    ) -> Option<u64> {
        if !CoinModule::is_coin_type_for(type_name, GAS_COIN)
            || data.len() != MOVE_UID_BYTES + MOVE_U64_BYTES
        {
            return None;
        }
        let canonical = crate::common::ids::canonical_object_id(object_id)?;
        let expected = AccountAddress::from_hex_literal(&canonical).ok()?;
        let embedded: &[u8] = expected.as_ref();
        if data[..MOVE_UID_BYTES] != embedded[..]
            && (!allow_zero_uid || data[..MOVE_UID_BYTES].iter().any(|byte| *byte != 0))
        {
            return None;
        }
        CoinModule::read_balance(data)
    }

    /// Fast-path apply for the canonical object-centric `0x2::pay::split_and_transfer`
    /// shape used by owned workloads.
    ///
    /// Every effect must write exactly four canonical `Coin<KANARI>` objects:
    /// the declared mutable source coin, a new recipient coin, a new DAO fee
    /// coin and the explicitly declared gas coin. Balances must conserve value
    /// (source decrease == recipient increase, gas decrease == fee increase),
    /// so this path neither mints nor burns. The caller still owns the strict
    /// `validate_no_lost_tokens()` boundary before commit.
    pub fn try_apply_owned_pay_split_batch_without_supply_validation(
        &mut self,
        changesets: &[ChangeSet],
    ) -> Result<bool> {
        if changesets.is_empty() {
            return Ok(true);
        }
        use rayon::prelude::*;

        struct PaySplitUpdate {
            object_keys: [Vec<u8>; 4],
            object_bytes: [Vec<u8>; 4],
            new_owned: [(AccountAddress, String); 2],
            // Net change to visible `GAS_COIN` supply from this transaction:
            // recipient + fee created, minus source and gas coins' decreases.
            // The conservation checks in prepare prove this is zero, but the
            // accumulator below applies the measured delta (Sui-style)
            // instead of trusting that proof blindly.
            visible_delta: i128,
        }

        let profile = crate::config::RuntimeConfig::get().pay_split_apply_profile;
        let profile_started_at = std::time::Instant::now();

        // Read the pre-state once, before any overlay write. Applying happens
        // only after every changeset has been validated, so all transactions in
        // this batch observe the same canonical snapshot.
        // Sui's scheduler prepares read sets before it mutates state. These
        // reads are independent and only touch the immutable pre-state view, so
        // prepare them in parallel with the same rayon pool used below rather
        // than serially issuing 5N object lookups on the apply critical path.
        let existing_states = changesets
            .par_iter()
            .map(|changeset| -> Result<(Option<(StoredObject, StoredObject)>, bool)> {
                if changeset.input_objects.len() != 1 || changeset.gas_object_refs.len() != 1 {
                    return Ok((None, false));
                }
                let Some(source_id) = crate::common::ids::canonical_object_id(
                    &changeset.input_objects[0].object_ref.object_id,
                ) else {
                    return Ok((None, false));
                };
                let source = self.load_stored_object_by_any_id(&source_id)?;
                let gas =
                    self.load_stored_object_by_any_id(&changeset.gas_object_refs[0].object_id)?;
                // A newly created recipient/fee coin must not overwrite an
                // existing object: that would invalidate the balance
                // conservation proof without changing the canonical supply cap.
                let mut created_conflict = false;
                for (object_id, _) in &changeset.created_objects {
                    let Some(canonical_id) = crate::common::ids::canonical_object_id(object_id)
                    else {
                        created_conflict = true;
                        break;
                    };
                    if canonical_id == source_id {
                        // Source is expected to exist and is validated separately.
                        continue;
                    }
                    if self.exists_internal(&crate::common::keys::object_key(&canonical_id))?
                        || self.deleted_object_record(&canonical_id)?.is_some()
                    {
                        // Live-object collision or durable tombstone: the
                        // generic path rejects recreating a deleted object,
                        // and this fast path must not resurrect one either.
                        created_conflict = true;
                        break;
                    }
                }
                Ok((
                    match (source, gas) {
                        (Some((_, source)), Some((_, gas))) => Some((source, gas)),
                        _ => None,
                    },
                    created_conflict,
                ))
            })
            .collect::<Result<Vec<_>>>()?;
        let existing_read_at = std::time::Instant::now();

        let dao_owner = self.genesis_addresses.dao();
        let prepared = changesets
            .par_iter()
            .zip(existing_states.into_par_iter())
            .map(|(changeset, (existing_states, created_conflict))| -> Result<Option<PaySplitUpdate>> {
                let (Some((source_existing, gas_existing)), true) =
                    (existing_states, changeset.success)
                else {
                    return Ok(None);
                };
                if created_conflict {
                    return Ok(None);
                }
                if !changeset.events.is_empty()
                    || !changeset.shared_inputs.is_empty()
                    || !changeset.immutable_inputs.is_empty()
                    || !changeset.deleted_objects.is_empty()
                    || changeset.explicit_object_changes.len() != changeset.created_objects.len()
                    || !changeset.added_dynamic_fields.is_empty()
                    || !changeset.removed_dynamic_fields.is_empty()
                    || !changeset.move_writes.is_empty()
                    || changeset.created_objects.len() != 3
                    || changeset.gas_fee_coins.len() != 1
                    || changeset.gas_object_refs.len() != 1
                    || changeset.input_objects.len() != 1
                    || !changeset.input_objects[0].mutable
                    || !(changeset.gas_coin_type() == GAS_COIN
                        || CoinModule::normalize_token_type(changeset.gas_coin_type()) == GAS_COIN)
                {
                    return Ok(None);
                }
                let Some(payment) = &changeset.gas_payment else {
                    return Ok(None);
                };
                let fee_total = changeset.gas_fee_total();
                if payment.payment_objects.len() != 1 || fee_total == 0 {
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
                {
                    return Ok(None);
                }
                if source_existing.owner != payment_owner || gas_existing.owner != payment_owner {
                    return Ok(None);
                }
                // Mirror the generic path's immutable-object rejection:
                // neither the mutated source nor the debited gas coin may
                // be immutable (the generic apply bails on either).
                if matches!(
                    source_existing.owner_kind,
                    kanari_types::transaction::ObjectOwnerKind::Immutable
                ) || matches!(
                    gas_existing.owner_kind,
                    kanari_types::transaction::ObjectOwnerKind::Immutable
                ) {
                    return Ok(None);
                }

                let mut source_created = None;
                let mut recipient_created = None;
                let mut fee_created = None;
                let mut created_ids = BTreeSet::new();
                for (raw_id, created) in &changeset.created_objects {
                    let Some(canonical_id) = crate::common::ids::canonical_object_id(raw_id) else {
                        return Ok(None);
                    };
                    created_ids.insert(canonical_id.clone());
                    let allow_zero_uid = canonical_id == fee_id;
                    let Some(balance) = Self::owned_pay_coin_balance(
                        &canonical_id,
                        &created.type_name,
                        &created.data,
                        allow_zero_uid,
                    ) else {
                        return Ok(None);
                    };
                    if canonical_id == source_id {
                        if source_created.is_some() {
                            return Ok(None);
                        }
                        source_created = Some((canonical_id, created, balance));
                    } else if canonical_id == fee_id {
                        if fee_created.is_some() {
                            return Ok(None);
                        }
                        fee_created = Some((canonical_id, created, balance));
                    } else if canonical_id == gas_id {
                        return Ok(None);
                    } else if recipient_created.is_none() {
                        recipient_created = Some((canonical_id, created, balance));
                    } else {
                        return Ok(None);
                    }
                }
                for change in &changeset.explicit_object_changes {
                    let Some(change_id) =
                        crate::common::ids::canonical_object_id(&change.object_ref.object_id)
                    else {
                        return Ok(None);
                    };
                    if !created_ids.contains(&change_id) {
                        return Ok(None);
                    }
                }
                let (
                    Some((source_id, source_created, source_balance)),
                    Some((recipient_id, recipient_created, recipient_balance)),
                    Some((fee_id, fee_created, fee_balance)),
                ) = (source_created, recipient_created, fee_created)
                else {
                    return Ok(None);
                };

                let Some(source_existing_balance) = Self::owned_pay_coin_balance(
                    &source_id,
                    &source_existing.type_name,
                    &source_existing.data,
                    false,
                ) else {
                    return Ok(None);
                };
                let Some(gas_existing_balance) = Self::owned_pay_coin_balance(
                    &gas_id,
                    &gas_existing.type_name,
                    &gas_existing.data,
                    false,
                ) else {
                    return Ok(None);
                };
                if source_created.owner != payment_owner
                    || source_created.owner != source_existing.owner
                    || source_created.owner_kind != source_existing.owner_kind
                    || source_created.version != source_existing.version.saturating_add(1)
                    || fee_created.owner != dao_owner
                    || !matches!(fee_created.owner_kind, ObjectOwnerKind::AddressOwner(_))
                    || !matches!(recipient_created.owner_kind, ObjectOwnerKind::AddressOwner(_))
                    || fee_balance != fee_total
                    || source_balance > source_existing_balance
                    || source_existing_balance - source_balance != recipient_balance
                    || gas_existing_balance < fee_balance
                {
                    return Ok(None);
                }

                let mut gas_data = gas_existing.data.clone();
                gas_data[MOVE_UID_BYTES..]
                    .copy_from_slice(&(gas_existing_balance - fee_balance).to_le_bytes());

                let mut gas_object = gas_existing.clone();
                gas_object.id = gas_id.clone();
                gas_object.data = gas_data;
                gas_object.version = gas_existing.version.saturating_add(1);
                let object_bytes = [
                    bcs::to_bytes(&source_created.to_stored_object(
                        &source_id,
                        source_created.version,
                    ))?,
                    bcs::to_bytes(&recipient_created.to_stored_object(
                        &recipient_id,
                        recipient_created.initial_version(),
                    ))?,
                    bcs::to_bytes(&fee_created.to_stored_object(
                        &fee_id,
                        fee_created.initial_version(),
                    ))?,
                    bcs::to_bytes(&gas_object)?,
                ];
                let object_keys = [
                    object_key(&source_id),
                    object_key(&recipient_id),
                    object_key(&fee_id),
                    object_key(&gas_id),
                ];
                // source/gas owners are already proven equal to `payment_owner`
                // above, and fee owner is the DAO. Re-serializing the same
                // address four times per transaction only fed the derived owner
                // index; clone the validated hex instead.
                let visible_delta = i128::from(recipient_balance)
                    + i128::from(fee_balance)
                    - i128::from(source_existing_balance - source_balance)
                    - i128::from(fee_balance);
                Ok(Some(PaySplitUpdate {
                    object_keys,
                    object_bytes,
                    visible_delta,
                    new_owned: [
                        (recipient_created.owner, recipient_id),
                        (fee_created.owner, fee_id),
                    ],
                }))
            })
            .collect::<Vec<_>>();
        let prepared_at = std::time::Instant::now();

        let mut owned_by_owner: ahash::AHashMap<AccountAddress, Vec<String>> =
            ahash::AHashMap::new();
        // Duplicate detection over canonical object keys: `object_key` is
        // injective in the canonical id, so the key set detects exactly the
        // same repeats as an id set while feeding the access-version bump
        // below without re-formatting every key.
        let mut written_keys: Vec<Vec<u8>> = Vec::with_capacity(prepared.len() * 4);

        // Validate every prepared entry before writing anything. The caller
        // falls back to the generic apply on `Ok(false)`, so returning after
        // a partial write would double-apply the already-written prefix
        // (inflated object versions and a second gas debit). The parallel
        // preparation reads the pre-state snapshot, so a repeated object id
        // would also make those reads stale for later writes; both cases
        // must be detected up front.
        let mut total_visible_delta: i128 = 0;
        {
            let mut seen_keys: ahash::AHashSet<&Vec<u8>> =
                ahash::AHashSet::with_capacity(prepared.len() * 4);
            for entry in &prepared {
                let update = match entry.as_ref().map(|option| option.as_ref()).transpose() {
                    Some(Ok(update)) => update,
                    Some(Err(error)) => return Err(anyhow::anyhow!("{error}")),
                    None => return Ok(false),
                };
                if !update.object_keys.iter().all(|key| seen_keys.insert(key)) {
                    return Ok(false);
                }
                let Some(next) = total_visible_delta.checked_add(update.visible_delta) else {
                    // Falling back to the generic apply (full rescan) is the
                    // safe response to an implausible accumulator overflow.
                    return Ok(false);
                };
                total_visible_delta = next;
            }
        }

        for entry in prepared {
            // Validation above guarantees every entry is `Some(Ok(..))`;
            // fall back defensively instead of panicking if that ever breaks.
            let Some(update) = entry? else {
                return Ok(false);
            };
            for (key, bytes) in update.object_keys.into_iter().zip(update.object_bytes) {
                written_keys.push(key.clone());
                std::sync::Arc::make_mut(&mut self.overlay).insert(key, Some(bytes));
            }
            for (owner, id) in update.new_owned {
                owned_by_owner.entry(owner).or_default().push(id);
            }
        }
        let overlay_inserted_at = std::time::Instant::now();

        // Sui-style supply accumulator: every entry in this batch was proven
        // to only rewrite standalone `Coin<KANARI>` objects with conserved
        // balances (no caps, holders, deletes or mints/burns), so the cached
        // inventory carries forward with the measured net visible delta
        // applied under checked arithmetic — the same pattern the native
        // burn batch uses. A missing cache stays missing (the checkpoint
        // boundary scan will rebuild it); an implausible delta invalidates
        // instead of trusting a corrupt accumulator.
        match self.cached_object_supply_inventory() {
            Some(mut inventory) => {
                let visible = inventory.visible.entry(GAS_COIN.to_string()).or_insert(0);
                let adjusted = if total_visible_delta >= 0 {
                    u64::try_from(total_visible_delta)
                        .ok()
                        .and_then(|delta| visible.checked_add(delta))
                } else {
                    u64::try_from(total_visible_delta.unsigned_abs())
                        .ok()
                        .and_then(|delta| visible.checked_sub(delta))
                };
                match adjusted {
                    Some(next_visible) => {
                        *visible = next_visible;
                        self.set_object_supply_inventory_cache(inventory);
                    }
                    None => self.invalidate_supply_inventory_cache(),
                }
            }
            None => self.invalidate_supply_inventory_cache(),
        }

        // Derived indexes are memory-only caches: instead of materializing
        // every touched set (a full live-object scan) and rewriting it, just
        // invalidate the keys. Any later read recomputes them from live
        // objects, which already include this batch's overlay writes above,
        // so the observable index contents stay correct and complete.
        {
            let mut touched: Vec<Vec<u8>> = Vec::with_capacity(owned_by_owner.len() + 2);
            touched.extend(owned_by_owner.keys().map(crate::common::keys::owned_objects_key));
            touched.push(OBJECT_INDEX_KEY.to_vec());
            touched.push(OWNER_INDEX_KEY.to_vec());
            let cache = std::sync::Arc::make_mut(&mut self.index_cache);
            for key in touched {
                cache.remove(&key);
            }
        }

        let preload_at = std::time::Instant::now();

        // Every canonical object write bumps access versions. One ordered delta
        // covers the whole owned batch instead of one blob per transaction.
        // The duplicate-check set already holds every canonical object key in
        // this batch, so it feeds the version bump directly.
        let indexed_at = std::time::Instant::now();
        self.advance_access_versions_for_unique_keys(written_keys)?;
        if profile {
            eprintln!(
                "pay-split apply profile: txs={} read_existing={:.6}s prepare={:.6}s overlay_insert={:.6}s preload={:.6}s index_finish={:.6}s overlay_index={:.6}s access_versions={:.6}s total={:.6}s",
                changesets.len(),
                existing_read_at.duration_since(profile_started_at).as_secs_f64(),
                prepared_at.duration_since(existing_read_at).as_secs_f64(),
                overlay_inserted_at.duration_since(prepared_at).as_secs_f64(),
                preload_at.duration_since(overlay_inserted_at).as_secs_f64(),
                indexed_at.duration_since(preload_at).as_secs_f64(),
                indexed_at.duration_since(prepared_at).as_secs_f64(),
                profile_started_at.elapsed().as_secs_f64()
                    - indexed_at.duration_since(profile_started_at).as_secs_f64(),
                profile_started_at.elapsed().as_secs_f64(),
            );
        }
        Ok(true)
    }
}
