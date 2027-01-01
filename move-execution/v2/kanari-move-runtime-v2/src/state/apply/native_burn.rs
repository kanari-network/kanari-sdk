// Copyright (c) KanariNetwork, Inc.
// SPDX-License-Identifier: Apache-2.0

//! Fast-path batch apply for owned native `Coin<KANARI>` burns.

use kanari_types::coin::CoinModule;
use kanari_types::collection::CollectionModule;

use super::{ChangeSet, Context, FromStr, GAS_COIN, Result, StateManager, StructTag, ensure};

impl StateManager {
    /// Fast-path apply for a batch of owned native burns.
    ///
    /// Each effect must be a single `Coin<KANARI>` object whose encoded balance
    /// decreased; the burn is derived from that object's before/after bytes and
    /// applied to the `TreasuryCap<KANARI>` object. Cap, NFT and package effects
    /// are rejected from this path. The caller owns the strict supply check.
    pub fn try_apply_owned_native_burn_batch_without_supply_validation(
        &mut self,
        changesets: &[ChangeSet],
    ) -> Result<bool> {
        if changesets.is_empty() {
            return Ok(true);
        }

        struct OwnedBurnUpdate {
            burn_amount: u64,
            // Versioned entry + latest-pointer pair for the burned coin. The
            // pointer key (`entries[1].0`) is the per-object identity used
            // for duplicate detection.
            entries: Vec<(Vec<u8>, Vec<u8>)>,
        }

        // Derive each burn from the `Coin<KANARI>` object's before/after bytes.
        // Read the pre-state balances on this thread so the parallel validation
        // closure stays independent and deterministic.
        let stored_balances = changesets
            .iter()
            .map(|changeset| {
                let Some(gas_ref) = changeset.gas_object_refs.first() else {
                    return Ok(None);
                };
                let Some((_, existing)) = self.load_stored_object_by_any_id(&gas_ref.object_id)?
                else {
                    return Ok(None);
                };
                Ok(Self::balance_token_amount(&existing.type_name, &existing.data).and_then(
                    |(token_type, balance)| {
                        (CoinModule::normalize_token_type(&token_type) == GAS_COIN).then_some((
                            existing.owner,
                            existing.version,
                            matches!(
                                existing.owner_kind,
                                kanari_types::transaction::ObjectOwnerKind::Immutable
                            ),
                            balance,
                        ))
                    },
                ))
            })
            .collect::<Result<Vec<_>>>()?;

        // Per-changeset validation and object rewriting are independent. Prepare
        // them in parallel, then merge in original order so conflict/serial
        // decisions and state writes stay deterministic.
        use rayon::prelude::*;
        let prepared = changesets
            .par_iter()
            .zip(stored_balances.into_par_iter())
            .map(|(changeset, stored_balance)| -> Result<Option<OwnedBurnUpdate>> {
                if !changeset.success
                    || !changeset.events.is_empty()
                    || changeset.created_objects.iter().any(|(_, object)| {
                        CoinModule::treasury_cap_token_type(&object.type_name).is_some()
                            || CollectionModule::is_nft_cap_type(&object.type_name)
                    })
                    || !changeset.shared_inputs.is_empty()
                    || !changeset.immutable_inputs.is_empty()
                    || changeset.gas_payment.is_none()
                    || changeset.gas_fee_total() > 0
                    || changeset.gas_object_refs.len() != 1
                    || changeset.created_objects.len() != 1
                    || !changeset.deleted_objects.is_empty()
                    || !changeset.added_dynamic_fields.is_empty()
                    || !changeset.removed_dynamic_fields.is_empty()
                    || !changeset.move_writes.is_empty()
                    || !changeset.resolver_reads.is_empty()
                {
                    return Ok(None);
                }

                let gas_ref = &changeset.gas_object_refs[0];
                let (object_id, created) = &changeset.created_objects[0];
                let canonical_object_id = Self::canonical_owned_object_id(object_id)?;
                if Self::canonical_owned_object_id(&gas_ref.object_id)? != canonical_object_id {
                    return Ok(None);
                }
                let (token_type, object_balance) =
                    Self::balance_token_amount(&created.type_name, &created.data)
                        .context("Native owned batch coin object has invalid balance bytes")?;
                if CoinModule::normalize_token_type(&token_type) != GAS_COIN {
                    return Ok(None);
                }

                let Some(payment) = &changeset.gas_payment else {
                    return Ok(None);
                };
                let payment_owner = payment
                    .owner_account_strict()
                    .context("Native owned batch gas payment owner is invalid")?;
                if payment_owner != created.owner {
                    return Ok(None);
                }

                if !changeset.move_writes.is_empty()
                    || changeset.created_objects.iter().any(|(_, object)| {
                        kanari_types::package::PackageModule::is_package_type(&object.type_name)
                    })
                {
                    return Ok(None);
                }
                let Some((existing_owner, existing_version, existing_immutable, stored_balance)) =
                    stored_balance
                else {
                    return Ok(None);
                };
                // Mirror the generic apply's authority/version rules: the
                // pre-state coin must be the payment owner's, mutable, and
                // the changeset must carry exactly its next version.
                if existing_owner != payment_owner || existing_immutable {
                    return Ok(None);
                }
                let Some(expected_version) = existing_version.checked_add(1) else {
                    return Ok(None);
                };
                if created.version != expected_version {
                    return Ok(None);
                }
                let burn_amount = stored_balance.checked_sub(object_balance).context(
                    "Native owned batch object balance did not decrease; no object-derived burn",
                )?;
                if burn_amount == 0 {
                    return Ok(None);
                }

                let mut next_data = created.data.clone();
                let struct_tag = StructTag::from_str(&created.type_name)
                    .context("Native owned batch coin object type is invalid")?;
                if !Self::write_balance_to_object_bytes(&mut next_data, &struct_tag, object_balance)
                {
                    return Ok(None);
                }

                // `created.version` is already the post-state version
                // (existing + 1, validated above): storing it at +1 more would
                // skip a version and diverge from the generic apply path and
                // from the effects this changeset reports.
                let mut object = created.to_stored_object(&canonical_object_id, created.version);
                object.data = next_data;
                let entries = Self::object_overlay_entries(&object)
                    .context("Native owned batch object serialization failed")?;
                Ok(Some(OwnedBurnUpdate { burn_amount, entries }))
            })
            .collect::<Vec<_>>();

        // A valid burn lowers both `TreasuryCap<KANARI>` and the visible coin
        // inventory by the same derived amount. Only a previously validated
        // inventory may be carried forward; otherwise the caller rescans.
        let mut cached_inventory = self.cached_object_supply_inventory();
        let mut object_writes = Vec::with_capacity(prepared.len());
        let mut written_keys = Vec::with_capacity(prepared.len());
        let mut seen_object_keys: ahash::AHashSet<Vec<u8>> =
            ahash::AHashSet::with_capacity(prepared.len());
        let mut burn_total = 0u64;
        for prepared_update in prepared {
            let Some(update) = prepared_update? else {
                return Ok(false);
            };
            // Two changesets burning the same coin would sum both burns
            // into the cap while the coin write is last-write-wins; reject
            // the batch before any state write (the cap lowering below
            // must not happen on the fallback path either).
            // Per-object identity is the latest-pointer key (entries[1]).
            let pointer_key = update
                .entries
                .get(1)
                .map(|(key, _)| key.clone())
                .context("Native owned batch update is missing its pointer entry")?;
            if !seen_object_keys.insert(pointer_key) {
                return Ok(false);
            }
            burn_total = burn_total
                .checked_add(update.burn_amount)
                .context("Native owned batch burn overflow")?;
            for (key, bytes) in update.entries {
                written_keys.push(key.clone());
                object_writes.push((key, bytes));
            }
        }

        // Validate the cached inventory adjustment BEFORE mutating any state.
        // A partial write followed by an error would be observed by the
        // caller's retry, which re-executes the block against this state and
        // burns the same amount twice.
        if let Some(inventory) = cached_inventory.as_mut() {
            let visible = inventory.visible.entry(GAS_COIN.to_string()).or_insert(0);
            *visible = visible
                .checked_sub(burn_total)
                .context("Native owned batch burned more than the cached visible supply")?;
            // Issued must move with visible: the cap object is lowered by the
            // same total below, and validate_no_lost_tokens_cached trusts this
            // cache at the checkpoint boundary.
            let issued = inventory.issued.entry(GAS_COIN.to_string()).or_insert(0);
            *issued = issued
                .checked_sub(burn_total)
                .context("Native owned batch burned more than the cached issued supply")?;
        }

        if burn_total > 0 {
            let current = self.issued_supply_for_token(GAS_COIN)?;
            ensure!(
                current >= burn_total,
                "Native TreasuryCap underflow: tried to burn {burn_total} from {current}"
            );
            let next_total_supply = current
                .checked_sub(burn_total)
                .context("Native TreasuryCap underflow after burn precheck")?;
            self.save_native_total_supply(next_total_supply)?;
        }

        for (key, bytes) in object_writes {
            std::sync::Arc::make_mut(&mut self.overlay).insert(key, Some(bytes));
        }
        if let Some(inventory) = cached_inventory {
            self.set_object_supply_inventory_cache(inventory);
        }
        // The rewritten coin objects are the canonical balance; holder lookups
        // are derived from those objects on demand.
        self.advance_access_versions_for_unique_keys(written_keys)?;
        Ok(true)
    }
}
