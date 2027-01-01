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
    StructTag, ensure, extract_balance_from_object_bytes, is_balance_struct,
    object_owned_objects_key, owned_index_key,
};
#[cfg(test)]
use kanari_types::address::Address as KanariAddress;
use kanari_types::clock::ClockModule;
use kanari_types::coin::CoinModule;
use kanari_types::epoch_state::EpochStateModule;
#[cfg(test)]
use kanari_types::layout::MOVE_UID_BYTES;
#[cfg(test)]
use kanari_types::object::{INITIAL_OBJECT_VERSION, NEW_OBJECT_VERSION_PLACEHOLDER};
use kanari_types::transaction::{ObjectOwnerKind, ObjectRef};

mod apply_clock;
mod apply_phases;
mod apply_treasury;
mod core;
mod native_burn;
mod pay_split;
mod transfer;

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
            .any(|(_, object)| CoinModule::treasury_cap_token_type(&object.type_name).is_some());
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
    /// The prologue is host-built and may only rewrite a system singleton
    /// object (the `Clock` or the epoch-state object). A changeset carrying
    /// any other object mutation, dynamic field, Move write or gas effect
    /// is rejected instead of silently carrying a stale inventory.
    pub fn apply_system_prologue_without_supply_validation(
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
                // A native burn lowers the TreasuryCap, so restoring the
                // pre-prologue inventory afterwards would be stale.
                && changeset.native_burn_amount == 0
                && (ClockModule::is_clock_type(&changeset.created_objects[0].1.type_name)
                    || EpochStateModule::is_epoch_state_type(
                        &changeset.created_objects[0].1.type_name
                    ))
                && CoinModule::treasury_cap_token_type(&changeset.created_objects[0].1.type_name)
                    .is_none(),
            "System prologue changeset contains a non-system object effect"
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
        let started = std::time::Instant::now();
        let profile_apply = crate::config::RuntimeConfig::get().state_apply_profile;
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
                    crate::metrics::apply_changesets_total().inc();
                    crate::metrics::apply_changeset_seconds()
                        .observe(started.elapsed().as_secs_f64());
                    return Ok(());
                }
                Self::report_supply_invariant_violation("after apply_changeset", &error)?;
                return Err(error);
            }
            *self = candidate;
            *changeset = candidate_changeset;
            crate::metrics::apply_changesets_total().inc();
            crate::metrics::apply_changeset_seconds().observe(started.elapsed().as_secs_f64());
            return Ok(());
        }

        let res = self.apply_changeset_core(changeset, profile_apply, apply_started_at);
        if res.is_ok() {
            crate::metrics::apply_changesets_total().inc();
        }
        crate::metrics::apply_changeset_seconds().observe(started.elapsed().as_secs_f64());
        res
    }
}

#[cfg(test)]
#[path = "../../../tests/unit/apply_tests.rs"]
mod tests;
