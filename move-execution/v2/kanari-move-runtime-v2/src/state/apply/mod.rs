//! Apply transaction effects to canonical object state.
//!
//! `Coin<T>`, `TreasuryCap<T>`, `CoinMetadata<T>`, `NftCap`, `Collection` and
//! `Package` are stored as ordinary `StoredObject` values. Owner/object indexes
//! are derived from those objects; version and access-version bookkeeping is
//! runtime-local. The `Clock` object id is derived deterministically from
//! the genesis seed and never stored as a pointer.
//!
//! The public apply path checks a candidate snapshot with
//! `validate_no_lost_tokens()` before committing it, so an unbacked mint cannot
//! enter committed state.

use super::{
    AccountAddress, BTreeMap, BTreeSet, ChangeSet, Context, FromStr, GAS_COIN, MOVE_U64_BYTES,
    OBJECT_INDEX_KEY, OWNER_INDEX_KEY, PACKAGE_INDEX_KEY, Result, StateManager, StoredObject,
    StructTag, ensure, extract_balance_from_object_bytes, is_balance_struct, object_key,
    object_owned_objects_key, owned_index_key, owned_objects_key,
};
use kanari_system_natives::types::CLAIMED_WITNESSES_KEY;
#[cfg(test)]
use kanari_types::address::Address as KanariAddress;
use kanari_types::clock::ClockModule;
use kanari_types::coin::CoinModule;
use kanari_types::collection::CollectionModule;
use kanari_types::env::env_flag;
use kanari_types::layout::MOVE_UID_BYTES;
#[cfg(test)]
use kanari_types::object::{INITIAL_OBJECT_VERSION, NEW_OBJECT_VERSION_PLACEHOLDER};
use kanari_types::transaction::{ObjectOwnerKind, ObjectRef};

mod apply_clock;
mod apply_phases;
mod apply_treasury;

/// Gas context resolved once per changeset from the referenced `Coin` objects.
///
/// Passing a resolved context instead of re-reading loose values at each step
/// removes the chance of forwarding a placeholder zero and silently disabling a
/// debit. The fee amount itself is carried by the engine-created DAO fee coin
/// objects; this struct only records how those objects apply to the sender.
#[derive(Clone, Copy)]
struct GasDebitContext {
    /// Fee amount to collect, derived from the DAO fee coin objects.
    total: u64,
    /// Implicit payer derived from the gas payment object (used only when no
    /// dedicated gas object was declared).
    implicit_payer: Option<AccountAddress>,
    /// Whether a dedicated gas `Coin` object is present in this changeset.
    has_dedicated_object: bool,
}

impl GasDebitContext {
    fn enabled(&self, owner: &AccountAddress) -> bool {
        self.has_dedicated_object && Some(*owner) == self.implicit_payer
    }
}

impl StateManager {
    /// Apply a `ChangeSet` produced by Move execution.
    ///
    /// Supply is authority-checked from `Coin<T>` / `TreasuryCap<T>` objects,
    /// never from a caller hint. A new `Coin<T>` without a matching
    /// `TreasuryCap<T>` update makes `validate_no_lost_tokens()` fail after
    /// apply, so unbacked inflation is rejected atomically.
    pub fn apply_changeset(&mut self, changeset: &ChangeSet) -> Result<()> {
        // Guard against oversized object effects that could exhaust memory
        // while cloning state for validation.
        const MAX_CHANGESET_OBJECTS: usize = 100_000;
        if changeset.created_objects.len() + changeset.deleted_objects.len() > MAX_CHANGESET_OBJECTS
        {
            anyhow::bail!(
                "changeset too large: {} objects (limit {})",
                changeset.created_objects.len() + changeset.deleted_objects.len(),
                MAX_CHANGESET_OBJECTS
            );
        }
        // Guard overlay size to prevent clone-based DoS on large state.
        const MAX_OVERLAY_ENTRIES: usize = 1_000_000;
        if self.overlay.len() > MAX_OVERLAY_ENTRIES {
            anyhow::bail!(
                "state overlay too large: {} entries (limit {})",
                self.overlay.len(),
                MAX_OVERLAY_ENTRIES
            );
        }
        // Cheap bounds-only pre-check against the object-derived indexes: reject
        // an obvious over-issue before cloning state for the strict pass below.
        // The authoritative check is `validate_no_lost_tokens()` after apply.
        let has_treasury_cap_object = changeset
            .created_objects
            .iter()
            .any(|(_, object)| CoinModule::treasury_cap_token_type(&object.type_).is_some());
        if !has_treasury_cap_object {
            let precheck = (|| -> Result<bool> {
                Ok(self.indexed_wallet_supply(GAS_COIN)?
                    > self.issued_supply_for_token(GAS_COIN)?)
            })();
            let over_issue = match precheck {
                Ok(v) => v,
                Err(e) if format!("{e:#}").contains("Object index references missing object") => {
                    self.prune_stale_object_index()?;
                    self.indexed_wallet_supply(GAS_COIN)?
                        > self.issued_supply_for_token(GAS_COIN)?
                }
                Err(e) => return Err(e),
            };
            if over_issue {
                self.validate_supply_invariants()?;
            }
        }
        let mut changeset = changeset.clone();
        self.apply_changeset_with_options(&mut changeset, true)
    }

    /// Apply a changeset and retain runtime-generated audit events in the
    /// caller's changeset so transaction effects and block indexing can see
    /// them.
    pub fn apply_changeset_with_audit(&mut self, changeset: &mut ChangeSet) -> Result<()> {
        self.apply_changeset_with_options(changeset, true)
    }

    /// Apply a changeset without cloning state or validating supply per
    /// transaction, while still returning runtime-generated audit events to the
    /// caller (unlike [`Self::apply_changeset_without_supply_validation`]).
    ///
    /// Callers that apply a batch must own the strict boundary check with
    /// `validate_no_lost_tokens()` before the result is committed.
    pub fn apply_changeset_without_supply_validation_with_audit(
        &mut self,
        changeset: &mut ChangeSet,
    ) -> Result<()> {
        self.apply_changeset_with_options(changeset, false)
    }

    /// Apply object effects without the strict pass.
    ///
    /// Used for speculative application, checkpoint replay and host-built
    /// single-object writes. Those callers own the strict boundary check: a
    /// committed result must still pass `validate_no_lost_tokens()`.
    pub fn apply_changeset_without_supply_validation(
        &mut self,
        changeset: &ChangeSet,
    ) -> Result<()> {
        let mut changeset = changeset.clone();
        self.apply_changeset_with_options(&mut changeset, false)
    }

    /// Apply the native consensus-clock prologue while retaining a previously
    /// validated supply inventory.
    ///
    /// The prologue is host-built and may only rewrite the `Clock` object. A
    /// changeset carrying any other object mutation, dynamic field, Move write
    /// or gas effect is rejected instead of silently carrying a stale inventory.
    pub fn apply_clock_prologue_without_supply_validation(
        &mut self,
        changeset: &ChangeSet,
    ) -> Result<()> {
        ensure!(
            changeset.created_objects.len() == 1
                && changeset.deleted_objects.is_empty()
                && changeset.added_dynamic_fields.is_empty()
                && changeset.removed_dynamic_fields.is_empty()
                && changeset.move_writes.is_empty()
                && changeset.resolver_reads.is_empty()
                && changeset.shared_inputs.is_empty()
                && changeset.immutable_inputs.is_empty()
                && changeset.gas_object_refs.is_empty()
                && changeset.gas_fee_coins.is_empty()
                && ClockModule::is_clock_type(&changeset.created_objects[0].1.type_)
                && CoinModule::treasury_cap_token_type(&changeset.created_objects[0].1.type_)
                    .is_none(),
            "Clock prologue changeset contains a non-clock object effect"
        );
        let cached = self.cached_object_supply_inventory();
        let result = self.apply_changeset_without_supply_validation(changeset);
        if result.is_ok()
            && let Some(inventory) = cached
        {
            self.set_object_supply_inventory_cache(inventory);
        }
        result
    }

    /// Entry point for changeset application. With `validate_supply`, apply to a
    /// cloned snapshot and run the strict object-derived no-lost check there, so
    /// a rejected transaction cannot poison live state; otherwise delegate
    /// directly to [`apply_changeset_core`].
    fn apply_changeset_with_options(
        &mut self,
        changeset: &mut ChangeSet,
        validate_supply: bool,
    ) -> Result<()> {
        let profile_apply = env_flag("KANARI_STATE_APPLY_PROFILE");
        let apply_started_at = std::time::Instant::now();
        if validate_supply {
            // Strict pass on the candidate only: supply must equal wallet-visible
            // plus object-locked balances decoded from canonical objects.
            let mut candidate = self.clone();
            let mut candidate_changeset = changeset.clone();
            candidate.apply_changeset_with_options(&mut candidate_changeset, false)?;
            if let Err(error) = candidate.validate_no_lost_tokens() {
                let msg = format!("{error:#}");
                if msg.contains("Object index references missing object") {
                    // Rare dual-persist desync: repair stale index then retry once.
                    self.prune_stale_object_index()?;
                    let mut retry_candidate = self.clone();
                    let mut retry_changeset = changeset.clone();
                    retry_candidate.apply_changeset_with_options(&mut retry_changeset, false)?;
                    retry_candidate.validate_no_lost_tokens().inspect_err(|e| {
                        Self::report_supply_invariant_violation("after apply_changeset", e).ok();
                    })?;
                    *self = retry_candidate;
                    *changeset = retry_changeset;
                    return Ok(());
                }
                Self::report_supply_invariant_violation("after apply_changeset", &error)?;
                return Err(error);
            }
            *self = candidate;
            *changeset = candidate_changeset;
            return Ok(());
        }

        self.apply_changeset_core(changeset, profile_apply, apply_started_at)
    }

    /// Core changeset application (no validation clone).
    ///
    /// Flow: resolve gas context, apply deletions and created objects, debit
    /// declared gas objects, refresh derived indexes, apply an explicit native
    /// burn amount when the engine proved one, optionally run the strict
    /// object-derived audit, then apply Move writes, dynamic fields and access
    /// versions. `TreasuryCap<T>` updates arrive as ordinary Move-written
    /// objects; supply is never guessed from an incomplete coin inventory. No
    /// scalar supply, metadata or NFT-cap state is produced.
    fn apply_changeset_core(
        &mut self,
        changeset: &mut ChangeSet,
        profile_apply: bool,
        apply_started_at: std::time::Instant,
    ) -> Result<()> {
        for key in changeset.move_writes.keys() {
            ensure!(
                key.starts_with(b"module:")
                    || key.starts_with(b"system:")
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
            CoinModule::treasury_cap_token_type(&created.type_)
                .is_some_and(|token| CoinModule::normalize_token_type(&token) == GAS_COIN)
        });
        self.apply_explicit_native_burn(changeset.native_burn_amount, native_cap_updated)?;

        // Optional strict object-derived audit (diagnostic only).
        // Checkpoint prepare performs strict object-derived supply validation on
        // the candidate before commit; keep this full scan opt-in to avoid
        // hot-path overhead.
        let post_apply_audit = env_flag("KANARI_POST_APPLY_SUPPLY_AUDIT");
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
                    && existing.type_name == new_obj.type_
                    && existing.data == new_obj.data
                    && existing.owner == new_obj.owner
                    && existing.owner_kind == new_obj.owner_kind;
                // An existing object's type is part of its identity: a
                // changeset may never transmute it into another type (the
                // VM cannot produce this; reject rather than trust the
                // producer). Identical clock replay already requires
                // type equality above.
                anyhow::ensure!(
                    existing.type_name == new_obj.type_,
                    "object {canonical_obj_id} type changed from {} to {}",
                    existing.type_name,
                    new_obj.type_
                );
                // Immutable objects reject any later write (only an identical
                // clock replay is a no-op).
                if matches!(existing.owner_kind, ObjectOwnerKind::Immutable)
                    && !identical_clock_replay
                {
                    anyhow::bail!("immutable object {canonical_obj_id} cannot be mutated");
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
                        let new_struct_tag = StructTag::from_str(&new_obj.type_)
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
                // A placeholder version means the producer did not assign one;
                // canonical new objects always start at the initial version.
                new_obj.version = new_obj.initial_version();
            }
            let stored_obj = new_obj.to_stored_object(&canonical_obj_id, new_obj.version);
            self.save_internal(&obj_key, &stored_obj)?;
            object_index_additions.push(canonical_obj_id.clone());
            if kanari_types::package::PackageModule::is_package_type(&new_obj.type_) {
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
        let gas_coin_normalized = CoinModule::normalize_token_type(changeset.gas_coin_type());
        let is_native_gas = gas_coin_normalized == GAS_COIN;

        for gas_ref in &changeset.gas_object_refs {
            let canonical_gas_id = Self::canonical_owned_object_id(&gas_ref.object_id)?;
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
            next_object.version = existing.version.saturating_add(1);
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
            object_key: Vec<u8>,
            object_bytes: Vec<u8>,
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
                        CoinModule::treasury_cap_token_type(&object.type_).is_some()
                            || CollectionModule::is_nft_cap_type(&object.type_)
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
                    Self::balance_token_amount(&created.type_, &created.data)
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
                        kanari_types::package::PackageModule::is_package_type(&object.type_)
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
                let struct_tag = StructTag::from_str(&created.type_)
                    .context("Native owned batch coin object type is invalid")?;
                if !Self::write_balance_to_object_bytes(&mut next_data, &struct_tag, object_balance)
                {
                    return Ok(None);
                }

                let object_key = crate::common::keys::object_key(&canonical_object_id);
                let mut object = created
                    .to_stored_object(&canonical_object_id, created.version.saturating_add(1));
                object.data = next_data;
                let object_bytes = bcs::to_bytes(&object)
                    .context("Native owned batch object serialization failed")?;
                Ok(Some(OwnedBurnUpdate { burn_amount, object_key, object_bytes }))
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
            if !seen_object_keys.insert(update.object_key.clone()) {
                return Ok(false);
            }
            burn_total = burn_total
                .checked_add(update.burn_amount)
                .context("Native owned batch burn overflow")?;
            object_writes.push((update.object_key.clone(), update.object_bytes));
            written_keys.push(update.object_key);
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
        if let Some(inventory) = cached_inventory.as_mut() {
            let visible = inventory.visible.entry(GAS_COIN.to_string()).or_insert(0);
            *visible = visible
                .checked_sub(burn_total)
                .context("Native owned batch burned more than the cached visible supply")?;
            // Issued must move with visible: the cap object was lowered by
            // the same total above, and validate_no_lost_tokens_cached
            // trusts this cache at the checkpoint boundary.
            let issued = inventory.issued.entry(GAS_COIN.to_string()).or_insert(0);
            *issued = issued
                .checked_sub(burn_total)
                .context("Native owned batch burned more than the cached issued supply")?;
            self.set_object_supply_inventory_cache(inventory.clone());
        }
        // The rewritten coin objects are the canonical balance; holder lookups
        // are derived from those objects on demand.
        self.advance_access_versions_for_keys(written_keys)?;
        Ok(true)
    }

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
            object_ids: [String; 4],
            object_keys: [Vec<u8>; 4],
            object_bytes: [Vec<u8>; 4],
            owner_hexes: [String; 4],
            new_owned: [(AccountAddress, String); 2],
        }

        let profile = env_flag("KANARI_PAY_SPLIT_APPLY_PROFILE");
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
        let dao_hex = dao_owner.to_hex_literal();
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
                        &created.type_,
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
                let sender_hex = payment_owner.to_hex_literal();
                Ok(Some(PaySplitUpdate {
                    object_ids: [source_id, recipient_id.clone(), fee_id.clone(), gas_id],
                    object_keys,
                    object_bytes,
                    owner_hexes: [
                        sender_hex.clone(),
                        recipient_created.owner.to_hex_literal(),
                        dao_hex.clone(),
                        sender_hex,
                    ],
                    new_owned: [
                        (recipient_created.owner, recipient_id),
                        (fee_created.owner, fee_id),
                    ],
                }))
            })
            .collect::<Vec<_>>();
        let prepared_at = std::time::Instant::now();

        let mut object_index_additions = Vec::with_capacity(prepared.len() * 4);
        let mut owner_index_additions = Vec::with_capacity(prepared.len() * 4);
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
            object_index_additions.extend(update.object_ids);
            owner_index_additions.extend(update.owner_hexes);
            for (owner, id) in update.new_owned {
                owned_by_owner.entry(owner).or_default().push(id);
            }
        }
        let overlay_inserted_at = std::time::Instant::now();

        // Preload the index sets this batch will touch (per-owner lists plus
        // the two global indexes). Derived indexes are memory-resident and
        // are never read from the persistent store; populate missing keys
        // from live objects (which already include this batch's overlay
        // writes above). Keys already cached are skipped.
        {
            let mut index_keys: Vec<Vec<u8>> = Vec::with_capacity(owned_by_owner.len() + 2);
            index_keys.extend(owned_by_owner.keys().map(crate::common::keys::owned_objects_key));
            index_keys.push(OBJECT_INDEX_KEY.to_vec());
            index_keys.push(OWNER_INDEX_KEY.to_vec());
            let to_load: Vec<Vec<u8>> =
                index_keys.into_iter().filter(|key| !self.index_cache.contains_key(key)).collect();
            if !to_load.is_empty() {
                // Owners absent from the cached OWNER_INDEX provably own
                // nothing yet — once both global indexes are populated
                // every apply path maintains them, so an absent owner has
                // an empty pre-batch set without a full live-object scan.
                // Any other missing key (global indexes themselves, or an
                // owner the index knows but whose list was never cached)
                // still takes the full expected-indexes scan below.
                let owner_index = self.index_cache.get(OWNER_INDEX_KEY);
                let index_complete =
                    owner_index.is_some() && self.index_cache.contains_key(OBJECT_INDEX_KEY);
                let mut provably_empty: Vec<Vec<u8>> = Vec::new();
                let mut needs_scan = !index_complete;
                if index_complete {
                    let known_owners = owner_index.expect("checked above");
                    for key in &to_load {
                        let owner = key
                            .strip_prefix(crate::common::keys::OWNED_OBJECTS_PREFIX)
                            .and_then(|bytes| <[u8; 32]>::try_from(bytes).ok())
                            .map(AccountAddress::new);
                        match owner {
                            Some(owner) if !known_owners.contains(&owner.to_hex_literal()) => {
                                provably_empty.push(key.clone());
                            }
                            _ => {
                                needs_scan = true;
                                break;
                            }
                        }
                    }
                }
                if needs_scan {
                    let expected = self.expected_object_indexes()?;
                    let cache = std::sync::Arc::make_mut(&mut self.index_cache);
                    for (key, set) in expected {
                        if to_load.contains(&key) {
                            cache.entry(key).or_insert_with(|| set.into_iter().collect());
                        }
                    }
                    for key in to_load {
                        cache.entry(key).or_default();
                    }
                } else {
                    #[cfg(debug_assertions)]
                    {
                        // Verify the shortcut invariant against the
                        // pre-batch persistent view (store only, without
                        // this batch's overlay writes): owners absent from
                        // the cached OWNER_INDEX must own no address-owned
                        // store objects. Firing here means an apply path
                        // stopped maintaining OWNER_INDEX — fix that path,
                        // do not relax this assertion. Release builds keep
                        // the shortcut at zero verification cost.
                        let store_objects =
                            crate::storage::state_view::live_objects(&self.store, None)?;
                        let store_owners: std::collections::HashSet<AccountAddress> = store_objects
                            .values()
                            .filter(|object| {
                                matches!(object.owner_kind, ObjectOwnerKind::AddressOwner(_))
                            })
                            .map(|object| object.owner)
                            .collect();
                        for key in &provably_empty {
                            let owner = key
                                .strip_prefix(crate::common::keys::OWNED_OBJECTS_PREFIX)
                                .and_then(|bytes| <[u8; 32]>::try_from(bytes).ok())
                                .map(AccountAddress::new)
                                .expect("provably-empty key came from owned_objects_key");
                            debug_assert!(
                                !store_owners.contains(&owner),
                                "preload shortcut invariant broken: {owner:?} assumed to own \
                                 nothing but has address-owned store objects; an apply path \
                                 stopped maintaining OWNER_INDEX"
                            );
                        }
                    }
                    let cache = std::sync::Arc::make_mut(&mut self.index_cache);
                    for key in provably_empty {
                        cache.entry(key).or_default();
                    }
                }
            }
        }

        let preload_at = std::time::Instant::now();
        self.begin_index_batch();
        let index_result = (|| -> Result<()> {
            for (owner, ids) in owned_by_owner {
                self.add_many_owned_object_index(owner, ids)?;
            }
            self.add_many_to_index_list(OBJECT_INDEX_KEY, object_index_additions)?;
            self.add_many_to_index_list(OWNER_INDEX_KEY, owner_index_additions)?;
            Ok(())
        })();
        self.finish_index_batch()?;
        index_result?;

        // Every canonical object write bumps access versions. One ordered delta
        // covers the whole owned batch instead of one blob per transaction.
        // The duplicate-check set already holds every canonical object key in
        // this batch, so it feeds the version bump directly.
        let indexed_at = std::time::Instant::now();
        self.advance_access_versions_for_keys(written_keys)?;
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

#[cfg(test)]
#[path = "../../../tests/unit/apply_tests.rs"]
mod tests;
