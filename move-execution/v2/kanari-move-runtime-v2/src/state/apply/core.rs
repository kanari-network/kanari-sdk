// Copyright (c) KanariNetwork, Inc.
// SPDX-License-Identifier: Apache-2.0

//! Core changeset application: gas context resolution, created-object
//! application and declared gas-object debits.

use super::{
    AccountAddress, BTreeMap, BTreeSet, ChangeSet, Context, FromStr, GAS_COIN, OBJECT_INDEX_KEY,
    OWNER_INDEX_KEY, PACKAGE_INDEX_KEY, Result, StateManager, StructTag, ensure,
    extract_balance_from_object_bytes, object_key, owned_index_key,
};
use kanari_storage::keys::{MODULE_KEY_PREFIX, SYSTEM_KEY_PREFIX};
use kanari_system_natives::types::CLAIMED_WITNESSES_KEY;
use kanari_types::coin::CoinModule;
use kanari_types::transaction::{ObjectOwnerKind, ObjectRef};

use super::GasDebitContext;

impl StateManager {
    /// Core changeset application (no validation clone).
    ///
    /// Flow: resolve gas context, apply deletions and created objects, debit
    /// declared gas objects, refresh derived indexes, apply an explicit native
    /// burn amount when the engine proved one, optionally run the strict
    /// object-derived audit, then apply Move writes, dynamic fields and access
    /// versions. `TreasuryCap<T>` updates arrive as ordinary Move-written
    /// objects; supply is never guessed from an incomplete coin inventory. No
    /// scalar supply, metadata or NFT-cap state is produced.
    pub(super) fn apply_changeset_core(
        &mut self,
        changeset: &mut ChangeSet,
        profile_apply: bool,
        apply_started_at: std::time::Instant,
    ) -> Result<()> {
        for key in changeset.move_writes.keys() {
            ensure!(
                key.starts_with(MODULE_KEY_PREFIX)
                    || key.starts_with(SYSTEM_KEY_PREFIX)
                    || key.as_slice() == CLAIMED_WITNESSES_KEY,
                "Unsupported Move write key in object-only state: {}",
                String::from_utf8_lossy(key)
            );
        }

        // Resolve gas context from gas objects and DAO fee coin objects.
        // Fee coin objects are materialized by the engine; there is no fee ledger.
        let gas_debit_total = changeset.gas_fee_total();

        // Resolve gas object ids and allocate derived-index bookkeeping.
        let gas_object_ids = changeset
            .gas_object_refs
            .iter()
            .map(|gas_ref| Self::canonical_owned_object_id(&gas_ref.object_id))
            .collect::<Result<BTreeSet<_>>>()?;
        let created_object_owners_by_id = changeset
            .created_objects
            .iter()
            .map(|(object_id, created)| {
                Self::canonical_owned_object_id(object_id).map(|cid| (cid, created.owner))
            })
            .collect::<Result<BTreeMap<_, _>>>()?;
        let implicit_gas_payer = changeset
            .gas_payment
            .as_ref()
            .and_then(|payment| AccountAddress::from_hex_literal(&payment.owner).ok());
        let has_dedicated_gas_object = gas_debit_total > 0 && !changeset.gas_object_refs.is_empty();
        let gas_debit_ctx = GasDebitContext {
            total: gas_debit_total,
            implicit_payer: implicit_gas_payer,
            has_dedicated_object: has_dedicated_gas_object,
        };
        let mut owner_index_additions = Vec::new();
        let mut native_object_gas_adjusted: BTreeMap<AccountAddress, u64> = BTreeMap::new();
        let mut object_owner_index_additions = Vec::with_capacity(
            changeset.created_objects.len().saturating_add(changeset.gas_object_refs.len()),
        );
        let mut object_index_additions = Vec::with_capacity(
            changeset.created_objects.len().saturating_add(changeset.gas_object_refs.len()),
        );
        let mut owned_object_index_additions: BTreeMap<Vec<u8>, Vec<String>> = BTreeMap::new();
        let bookkeeping_at = std::time::Instant::now();

        for (object_id, _) in &changeset.created_objects {
            if !changeset.previous_object_refs.contains_key(object_id)
                && let Some((stored_id, existing)) = self.load_stored_object_by_any_id(object_id)?
            {
                changeset.previous_object_refs.insert(
                    object_id.clone(),
                    ObjectRef::new(stored_id, existing.version, existing.digest()),
                );
            }
        }

        // Delete objects (collection membership is derived from live
        // objects at read time; there is no collection index to maintain).
        self.apply_deleted_objects(changeset)?;
        let deletions_at = std::time::Instant::now();

        // Write created objects and their derived indexes.
        self.apply_created_objects(
            changeset,
            &gas_object_ids,
            &mut native_object_gas_adjusted,
            gas_debit_ctx,
            &mut object_index_additions,
            &mut object_owner_index_additions,
            &mut owned_object_index_additions,
        )?;
        let created_objects_at = std::time::Instant::now();

        // Debit the explicitly declared gas `Coin` objects.
        self.apply_gas_object_debits(
            changeset,
            &gas_object_ids,
            &created_object_owners_by_id,
            gas_debit_ctx,
            &mut native_object_gas_adjusted,
            &mut object_index_additions,
            &mut object_owner_index_additions,
        )?;
        let gas_objects_at = std::time::Instant::now();

        // Refresh the derived owner/object indexes.
        for (index_key, object_ids) in owned_object_index_additions {
            self.add_many_to_index_list(&index_key, object_ids)?;
        }
        self.add_many_to_index_list(OBJECT_INDEX_KEY, object_index_additions)?;
        owner_index_additions.extend(object_owner_index_additions);
        self.add_many_to_index_list(OWNER_INDEX_KEY, owner_index_additions)?;
        let indexes_at = std::time::Instant::now();

        // No locked-supply table is maintained here. Locked amounts are decoded
        // from `Coin<T>`/`Balance<T>` bytes embedded in holder objects whenever
        // supply is queried or validated.
        let native_cap_updated = changeset.created_objects.iter().any(|(_, created)| {
            CoinModule::treasury_cap_token_type(&created.type_name)
                .is_some_and(|token| CoinModule::normalize_token_type(&token) == GAS_COIN)
        });
        self.apply_explicit_native_burn(changeset.native_burn_amount, native_cap_updated)?;

        // Optional strict object-derived audit (diagnostic only).
        // Checkpoint prepare performs strict object-derived supply validation on
        // the candidate before commit; keep this full scan opt-in to avoid
        // hot-path overhead.
        // Diagnostic-only: compiled out of release behavior (the checkpoint
        // boundary owns strict supply validation).
        let post_apply_audit =
            cfg!(debug_assertions) && crate::config::RuntimeConfig::get().post_apply_supply_audit;
        if post_apply_audit && let Err(error) = self.validate_no_lost_tokens() {
            log::warn!("Post-apply supply audit: {error}");
        }

        // Apply Move writes, dynamic fields and access versions.
        self.apply_move_writes(changeset)?;
        let move_writes_at = std::time::Instant::now();

        self.apply_dynamic_fields(changeset)?;
        let dynamic_fields_at = std::time::Instant::now();

        self.advance_access_versions(&changeset.deterministic_access_set())?;
        let access_versions_at = std::time::Instant::now();

        // Emit the optional apply profile.
        if profile_apply {
            eprintln!(
                "state apply profile: objects_created={} gas_refs={} move_write_records={} setup={:.6}s deletions={:.6}s created_objects={:.6}s gas_objects={:.6}s indexes={:.6}s move_writes={:.6}s dynamic={:.6}s access_versions={:.6}s total={:.6}s",
                changeset.created_objects.len(),
                changeset.gas_object_refs.len(),
                changeset.move_writes.len(),
                bookkeeping_at.duration_since(apply_started_at).as_secs_f64(),
                deletions_at.duration_since(bookkeeping_at).as_secs_f64(),
                created_objects_at.duration_since(deletions_at).as_secs_f64(),
                gas_objects_at.duration_since(created_objects_at).as_secs_f64(),
                indexes_at.duration_since(gas_objects_at).as_secs_f64(),
                move_writes_at.duration_since(indexes_at).as_secs_f64(),
                dynamic_fields_at.duration_since(move_writes_at).as_secs_f64(),
                access_versions_at.duration_since(dynamic_fields_at).as_secs_f64(),
                access_versions_at.duration_since(apply_started_at).as_secs_f64(),
            );
        }

        Ok(())
    }

    /// Native gas debit for an owner. The amount is carried by the DAO fee coin
    /// objects referenced by the changeset; the sender's `Coin<KANARI>` object
    /// is debited directly. Fee coin objects are created by the engine, not
    /// synthesized here.
    fn owner_native_gas_debit(
        &self,
        owner: &AccountAddress,
        explicit_gas_object: bool,
        ctx: GasDebitContext,
    ) -> Result<u64> {
        let enabled = explicit_gas_object || ctx.enabled(owner);
        Ok(if enabled { ctx.total } else { 0 })
    }

    /// Write created objects: versioning, gas `Coin` adjustments, canonical
    /// `StoredObject` writes and derived index updates.
    ///
    /// `TreasuryCap<T>`, `NftCap` and `CoinMetadata<T>` arrive as ordinary
    /// objects and are stored as such; this function never writes a scalar
    /// supply, NFT or metadata record for them.
    #[allow(clippy::too_many_arguments)]
    fn apply_created_objects(
        &mut self,
        changeset: &ChangeSet,
        gas_object_ids: &BTreeSet<String>,
        native_object_gas_adjusted: &mut BTreeMap<AccountAddress, u64>,
        gas_debit_ctx: GasDebitContext,
        object_index_additions: &mut Vec<String>,
        object_owner_index_additions: &mut Vec<String>,
        owned_object_index_additions: &mut BTreeMap<Vec<u8>, Vec<String>>,
    ) -> Result<()> {
        for (obj_id, created) in &changeset.created_objects {
            let mut new_obj = created.clone();
            let existing_obj = self.load_stored_object_by_any_id(obj_id)?;
            let existing_stored_id = existing_obj.as_ref().map(|(stored_id, _)| stored_id.clone());
            let existing_owner = existing_obj.as_ref().map(|(_, existing)| existing.owner);
            let existing_owner_kind =
                existing_obj.as_ref().map(|(_, existing)| existing.owner_kind.clone());
            let canonical_obj_id = Self::canonical_owned_object_id(obj_id)?;
            let obj_key = object_key(&canonical_obj_id);

            match &new_obj.owner_kind {
                ObjectOwnerKind::ObjectOwner(parent_id) => {
                    let canonical_parent = crate::common::ids::canonical_object_id(parent_id)
                        .ok_or_else(|| {
                            anyhow::anyhow!(
                                "Object {} has invalid ObjectOwner parent id {}",
                                canonical_obj_id,
                                parent_id
                            )
                        })?;
                    ensure!(
                        canonical_parent != canonical_obj_id,
                        "Object {} cannot be owned by itself",
                        canonical_obj_id
                    );
                    let parent_addr = AccountAddress::from_hex_literal(&canonical_parent)
                        .context("ObjectOwner parent id is not an address")?;
                    ensure!(
                        new_obj.owner == parent_addr,
                        "Object {} owner address does not match ObjectOwner parent {}",
                        canonical_obj_id,
                        canonical_parent
                    );
                    // No orphan objects: the parent must already exist, be
                    // created by this changeset, or be a dynamic-field object
                    // added by it (Sui requires the parent to be present).
                    let parent_exists =
                        self.load_stored_object_by_any_id(&canonical_parent)?.is_some()
                            || changeset.created_objects.iter().any(|(id, _)| {
                                Self::canonical_owned_object_id(id)
                                    .map(|canonical| canonical == canonical_parent)
                                    .unwrap_or(false)
                            })
                            || changeset.added_dynamic_fields.iter().any(|field| {
                                crate::common::ids::canonical_object_id(&field.parent_id)
                                .map(|parent| {
                                    kanari_system_natives::dynamic_field::dynamic_field_object_id(
                                        &parent,
                                        &field.name_type,
                                        &field.name_bytes,
                                    ) == canonical_parent
                                })
                                .unwrap_or(false)
                            });
                    ensure!(
                        parent_exists,
                        "Object {} is owned by missing parent object {}",
                        canonical_obj_id,
                        canonical_parent
                    );
                }
                ObjectOwnerKind::AddressOwner(_) => {
                    // owner_kind carries the address form; keep owner address authoritative.
                }
                ObjectOwnerKind::Shared { .. } | ObjectOwnerKind::Immutable => {}
            }

            if existing_obj.is_none()
                && let Some(tombstone) = self.deleted_object_record(&canonical_obj_id)?
            {
                anyhow::bail!(
                    "Object {} was deleted at version {} and cannot be recreated",
                    canonical_obj_id,
                    tombstone.version
                );
            }

            if let Some((stored_id, existing)) = existing_obj {
                // Canonical object versions come from the visible state snapshot
                // (committed objects plus overlay), never a runtime-local cache,
                // so every authority commits the same version. Replaying the
                // consensus `Clock` prologue for the same timestamp is idempotent:
                // some checkpoint paths observe it more than once, and bumping
                // the version for an identical payload would split state roots
                // even though the `Clock` object is unchanged.
                let identical_clock_replay = self
                    .is_system_clock_object(obj_id, &existing.type_name)?
                    && existing.type_name == new_obj.type_name
                    && existing.data == new_obj.data
                    && existing.owner == new_obj.owner
                    && existing.owner_kind == new_obj.owner_kind;
                // An existing object's type is part of its identity: a
                // changeset may never transmute it into another type (the
                // VM cannot produce this; reject rather than trust the
                // producer). Identical clock replay already requires
                // type equality above.
                anyhow::ensure!(
                    existing.type_name == new_obj.type_name,
                    "object {canonical_obj_id} type changed from {} to {}",
                    existing.type_name,
                    new_obj.type_name
                );
                // Immutable objects reject any later write (only an identical
                // clock replay is a no-op). Package objects are the exception:
                // they are immutable by design yet an upgrade versions the
                // same package object, so a package-to-package write is the
                // canonical upgrade shape.
                let is_package_upgrade =
                    kanari_types::package::PackageModule::is_package_type(&existing.type_name)
                        && kanari_types::package::PackageModule::is_package_type(
                            &new_obj.type_name,
                        );
                if matches!(existing.owner_kind, ObjectOwnerKind::Immutable)
                    && !identical_clock_replay
                    && !is_package_upgrade
                {
                    anyhow::bail!("immutable object {canonical_obj_id} cannot be mutated");
                }
                if is_package_upgrade {
                    anyhow::ensure!(
                        matches!(new_obj.owner_kind, ObjectOwnerKind::Immutable),
                        "package {canonical_obj_id} upgrade must keep the package immutable"
                    );
                }

                // Shared objects cannot be unshared/frozen/owned. They may only
                // remain shared (version/data updates).
                if matches!(existing.owner_kind, ObjectOwnerKind::Shared { .. })
                    && !matches!(new_obj.owner_kind, ObjectOwnerKind::Shared { .. })
                {
                    anyhow::bail!(
                        "shared object {canonical_obj_id} cannot change owner kind from {:?} to {:?}",
                        existing.owner_kind,
                        new_obj.owner_kind
                    );
                }
                if let ObjectOwnerKind::Shared { initial_shared_version: existing_v } =
                    existing.owner_kind
                    && let ObjectOwnerKind::Shared { initial_shared_version: new_v } =
                        &mut new_obj.owner_kind
                {
                    // Preserve canonical initial shared version.
                    if *new_v == 0 || *new_v != existing_v {
                        *new_v = existing_v;
                    }
                }
                new_obj.version = if identical_clock_replay {
                    existing.version
                } else {
                    existing.version.checked_add(1).ok_or_else(|| {
                        anyhow::anyhow!("object {canonical_obj_id} version overflow")
                    })?
                };
                if crate::common::ids::object_id_for_address(&new_obj.owner) == *obj_id {
                    new_obj.owner = existing.owner;
                }
                let existing_balance =
                    Self::balance_token_amount(&existing.type_name, &existing.data);
                let existing_native_coin =
                    existing_balance.as_ref().is_some_and(|(token_type, _)| {
                        CoinModule::normalize_token_type(token_type) == GAS_COIN
                    });
                let is_designated_gas_object = gas_object_ids.contains(&canonical_obj_id);
                // Only explicitly declared gas objects are adjusted here. There is
                // deliberately no implicit substitution from another Move-written coin.
                if existing_native_coin && is_designated_gas_object {
                    let sender_native_debit = self.owner_native_gas_debit(
                        &existing.owner,
                        is_designated_gas_object,
                        gas_debit_ctx,
                    )?;
                    let already_adjusted =
                        native_object_gas_adjusted.get(&existing.owner).copied().unwrap_or(0);
                    let remaining_debit = sender_native_debit.saturating_sub(already_adjusted);
                    if remaining_debit > 0 {
                        let new_struct_tag = StructTag::from_str(&new_obj.type_name)
                            .context("Invalid transferred native coin object type")?;
                        let object_amount =
                            extract_balance_from_object_bytes(&new_obj.data, &new_struct_tag)
                                .context("Invalid transferred native coin object data")?;
                        ensure!(
                            object_amount >= remaining_debit,
                            "Insufficient native coin object balance for gas: balance={object_amount}, debit={remaining_debit}"
                        );
                        let next_amount = object_amount - remaining_debit;
                        ensure!(
                            Self::write_balance_to_object_bytes(
                                &mut new_obj.data,
                                &new_struct_tag,
                                next_amount,
                            ),
                            "Failed to write adjusted native coin object balance"
                        );
                        native_object_gas_adjusted.insert(existing.owner, sender_native_debit);
                        // A gas coin may be transferred by Move in the same
                        // transaction. The adjustment is applied to the coin's
                        // post-transfer owner, so remember that owner too or
                        // the gas-debit step would charge the fee twice.
                        if new_obj.owner != existing.owner {
                            native_object_gas_adjusted.insert(new_obj.owner, sender_native_debit);
                        }
                    }
                }

                if (existing.owner != new_obj.owner || existing.owner_kind != new_obj.owner_kind)
                    && existing.owner_kind.is_owned()
                {
                    self.remove_owned_object_index_variants(
                        existing.owner,
                        &existing.owner_kind,
                        obj_id,
                        Some(&stored_id),
                    )?;
                }
                if stored_id != canonical_obj_id {
                    std::sync::Arc::make_mut(&mut self.overlay)
                        .insert(object_key(&stored_id), None);
                }
            } else {
                // A brand-new object always starts at the initial version. A
                // producer-supplied version is not authoritative: PTB commands
                // rewrite newly created objects and would otherwise leak
                // intermediate versions into committed state.
                new_obj.version = kanari_types::object::INITIAL_OBJECT_VERSION;
            }
            let stored_obj = new_obj.to_stored_object(&canonical_obj_id, new_obj.version);
            self.save_internal(&obj_key, &stored_obj)?;
            object_index_additions.push(canonical_obj_id.clone());
            if kanari_types::package::PackageModule::is_package_type(&new_obj.type_name) {
                self.add_to_index_list(PACKAGE_INDEX_KEY, canonical_obj_id.clone())?;
            }

            if let Some(index_key) = owned_index_key(&new_obj.owner, &new_obj.owner_kind) {
                // owner_index lists addresses owning at least one address-owned
                // object; object-owned children are tracked in owned_* indexes.
                if matches!(new_obj.owner_kind, ObjectOwnerKind::AddressOwner(_)) {
                    object_owner_index_additions.push(new_obj.owner.to_hex_literal());
                }
                if existing_stored_id.is_none() {
                    owned_object_index_additions
                        .entry(index_key)
                        .or_default()
                        .push(canonical_obj_id);
                } else if existing_stored_id.as_deref() != Some(canonical_obj_id.as_str())
                    || existing_owner.is_some_and(|owner| owner != new_obj.owner)
                    || existing_owner_kind.as_ref() != Some(&new_obj.owner_kind)
                {
                    self.refresh_owned_object_index(
                        new_obj.owner,
                        existing_owner,
                        existing_owner_kind.as_ref(),
                        &new_obj.owner_kind,
                        obj_id,
                        existing_stored_id.as_deref(),
                    )?;
                }
            }
        }
        Ok(())
    }

    /// Debit the explicitly declared gas `Coin` objects rather than charging
    /// whichever coin happened to be mutated first.
    #[allow(clippy::too_many_arguments)]
    fn apply_gas_object_debits(
        &mut self,
        changeset: &ChangeSet,
        _gas_object_ids: &BTreeSet<String>,
        created_object_owners_by_id: &BTreeMap<String, AccountAddress>,
        gas_debit_ctx: GasDebitContext,
        native_object_gas_adjusted: &mut BTreeMap<AccountAddress, u64>,
        object_index_additions: &mut Vec<String>,
        object_owner_index_additions: &mut Vec<String>,
    ) -> Result<()> {
        // With no fee due there is nothing to debit; missing/mismatched
        // gas objects below are hard errors rather than silent skips so a
        // minted fee coin can never exist without its debit (the strict
        // checkpoint boundary would otherwise reject the whole checkpoint
        // forever instead of just this transaction).
        if gas_debit_ctx.total == 0 {
            return Ok(());
        }
        ensure!(
            !changeset.gas_object_refs.is_empty(),
            "A fee coin was produced without any gas object to debit"
        );
        let gas_coin_normalized = CoinModule::normalize_token_type(changeset.gas_coin_type());
        let is_native_gas = gas_coin_normalized == GAS_COIN;

        for gas_ref in &changeset.gas_object_refs {
            let canonical_gas_id = Self::canonical_owned_object_id(&gas_ref.object_id)?;
            // The native burn path may have consumed the whole gas coin for
            // burn + fee: there is nothing left to debit.
            if changeset
                .settled_gas_objects
                .iter()
                .filter_map(|id| Self::canonical_owned_object_id(id).ok())
                .any(|id| id == canonical_gas_id)
            {
                continue;
            }
            if let Some(owner) = created_object_owners_by_id.get(&canonical_gas_id) {
                let sender_debit = if is_native_gas {
                    self.owner_native_gas_debit(owner, true, gas_debit_ctx)?
                } else {
                    changeset.gas_fee_total()
                };
                let already_adjusted = native_object_gas_adjusted.get(owner).copied().unwrap_or(0);
                if sender_debit > 0 && already_adjusted >= sender_debit {
                    continue;
                }
            }
            let Some((stored_id, existing)) =
                self.load_stored_object_by_any_id(&gas_ref.object_id)?
            else {
                anyhow::bail!(
                    "gas object {} missing at debit time (deleted or stale ref)",
                    gas_ref.object_id
                );
            };
            let sender_debit = if is_native_gas {
                self.owner_native_gas_debit(&existing.owner, true, gas_debit_ctx)?
            } else {
                changeset.gas_fee_total()
            };
            let already_adjusted =
                native_object_gas_adjusted.get(&existing.owner).copied().unwrap_or(0);
            let remaining_debit = sender_debit.saturating_sub(already_adjusted);
            if remaining_debit == 0 {
                continue;
            }
            let Some((token_type, object_amount)) =
                Self::balance_token_amount(&existing.type_name, &existing.data)
            else {
                anyhow::bail!(
                    "gas object {} is not a coin/balance object at debit time",
                    gas_ref.object_id
                );
            };
            if CoinModule::normalize_token_type(&token_type) != gas_coin_normalized {
                anyhow::bail!(
                    "gas object {} token mismatch at debit time: expected {gas_coin_normalized}, found {token_type}",
                    gas_ref.object_id
                );
            }
            ensure!(
                object_amount >= remaining_debit,
                "Insufficient gas coin balance for {gas_coin_normalized}: balance={object_amount}, debit={remaining_debit}"
            );
            let struct_tag =
                StructTag::from_str(&existing.type_name).context("Invalid gas coin object type")?;
            let mut next_data = existing.data.clone();
            ensure!(
                Self::write_balance_to_object_bytes(
                    &mut next_data,
                    &struct_tag,
                    object_amount - remaining_debit,
                ),
                "Failed to write adjusted gas coin balance"
            );
            let mut next_object = existing.clone();
            next_object.id = canonical_gas_id.clone();
            next_object.data = next_data;
            // A gas object already written by Move in this changeset was saved
            // at pre + 1 by apply_created_objects; bumping again would skip a
            // version and disagree with the effects. The native path is
            // skipped earlier via native_object_gas_adjusted.
            let move_already_bumped = created_object_owners_by_id.contains_key(&canonical_gas_id);
            next_object.version = if move_already_bumped {
                existing.version
            } else {
                existing.version.saturating_add(1)
            };
            self.save_internal(&object_key(&canonical_gas_id), &next_object)?;
            if stored_id != canonical_gas_id {
                std::sync::Arc::make_mut(&mut self.overlay).insert(object_key(&stored_id), None);
            }
            object_index_additions.push(canonical_gas_id);
            if matches!(next_object.owner_kind, ObjectOwnerKind::AddressOwner(_)) {
                object_owner_index_additions.push(next_object.owner.to_hex_literal());
                self.refresh_owned_object_index(
                    next_object.owner,
                    Some(existing.owner),
                    Some(&existing.owner_kind),
                    &next_object.owner_kind,
                    &gas_ref.object_id,
                    Some(&stored_id),
                )?;
            }
            native_object_gas_adjusted.insert(existing.owner, sender_debit);
        }
        Ok(())
    }
}
