// Copyright (c) KanariNetwork, Inc.
// SPDX-License-Identifier: Apache-2.0

//! Canonical state manager.
//!
//! This module is the only owner of apply, commit and state-root semantics.
//! Objects are authority; indexes and derived views are rebuilt from them.
//! Startup and post-apply checks use strict object-derived supply validation.

use crate::changeset::{ChangeSet, CreatedObject, StateAccessSet};
use crate::common::balance::{
    extract_balance_from_object_bytes, is_balance_struct, token_type_from_struct_tag,
};
use crate::common::ids::canonical_object_id;
use crate::common::keys::{
    collection_members_key, object_key, object_owned_objects_key, owned_index_key,
    owned_objects_key,
};
use crate::storage::object_storage::StoredObject;
use crate::storage::persistent_store::PersistentStore;
use anyhow::{Context, Result, ensure};
use kanari_types::balance::BalanceModule;
use kanari_types::clock::ClockModule;
use kanari_types::coin::CoinModule;
use kanari_types::error::KanariUnwrapExt;
use kanari_types::event::Event;
use kanari_types::gas_coin::GAS_COIN;
use kanari_types::layout::MOVE_U64_BYTES;
use kanari_types::object::{IDRecord, UIDRecord};
use kanari_types::transaction::ObjectOwnerKind;
use move_core_types::account_address::AccountAddress;
use move_core_types::language_storage::StructTag;
use rocksdb::WriteBatch;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use smt;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::str::FromStr;
use std::sync::Arc;

mod access;
mod apply;
mod clock;
mod commit;
mod indexes;
mod objects;
mod owners;
mod packages;
mod roots;
mod supply;

const SYSTEM_CLOCK_OBJECT_ID_KEY: &[u8] = b"system:clock_object_id";
const GENESIS_INITIALIZED_KEY: &[u8] = b"system:genesis_initialized";
const OWNER_INDEX_KEY: &[u8] = b"owner_index";
/// Index of immutable `0x2::package::Package` objects. It makes published
/// packages canonical SMT leaves without introducing per-address metadata.
const PACKAGE_INDEX_KEY: &[u8] = b"package_index";
const RUNTIME_STATE_SCHEMA_KEY: &[u8] = b"runtime:state_schema_version";
const RUNTIME_STATE_SCHEMA_VERSION: u32 = 1;
const ACCESS_VERSION_BATCH_PREFIX: &[u8] = b"runtime:state_access_version_batch:";
const ACCESS_EPOCH_KEY: &[u8] = b"runtime:state_access_epoch";
/// Durable delete tombstone prefix.
const DELETED_OBJECT_KEY_PREFIX: &[u8] = b"system:deleted_object:";

/// Last committed ref of a deleted object.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeletedObjectRecord {
    pub object_id: String,
    pub version: u64,
    pub digest: String,
}

pub(crate) fn deleted_object_key(object_id: &str) -> Vec<u8> {
    let mut key = DELETED_OBJECT_KEY_PREFIX.to_vec();
    key.extend_from_slice(object_id.as_bytes());
    key
}

type RawStateKey = Vec<u8>;
type RawStateValue = Vec<u8>;
type RawStateUpdate = (RawStateKey, RawStateValue);
type RawStateDelete = RawStateKey;
type OverlaySmtChanges = (Vec<RawStateUpdate>, Vec<RawStateDelete>);
pub type PrecomputedSmtChanges = (Vec<(Vec<u8>, Vec<u8>)>, Vec<Vec<u8>>, smt::SmtNodeOverlay);

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct TokenSupplySummary {
    pub token_type: String,
    pub total_supply: u64,
    pub wallet_visible_supply: u64,
    pub object_locked_supply: u64,
    pub accounted_supply: u64,
}

/// Read-only diagnostics for the incremental sparse Merkle tree.
///
/// A full audit is intentionally opt-in because it scans canonical state and
/// the persisted SMT leaves. The cheap status path only reads roots, schema
/// versions, and the pending overlay summary.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SmtDiagnostics {
    pub enabled: bool,
    pub persisted_root: Option<String>,
    pub effective_root: String,
    pub overlay_entries: usize,
    pub overlay_updates: usize,
    pub overlay_deletes: usize,
    pub canonical_membership_changed: bool,
    pub runtime_schema_version: Option<u32>,
    pub expected_runtime_schema_version: u32,
    pub audit_requested: bool,
    pub audit_performed: bool,
    pub persisted_leaf_count: Option<usize>,
    pub consistent: Option<bool>,
    pub consistency_error: Option<String>,
}

/// Object-derived supply view. Wallet-visible and object-locked balances are
/// both read from canonical `Coin<T>`/`Balance<T>` objects; the latter are
/// identified by appearing inside a holder object's byte payload. `issued` is
/// derived from the same canonical object pass via `TreasuryCap<T>`, so
/// validation never needs a second full scan to read total supply.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct ObjectSupplyInventory {
    pub(crate) visible: BTreeMap<String, u64>,
    pub(crate) locked: BTreeMap<String, u64>,
    pub(crate) issued: BTreeMap<String, u64>,
}

/// Global state manager for accounts and balances
/// This is a pure data layer that applies ChangeSet from Move VM execution
///
/// Refactored to use RocksDB via PersistentStore for unlimited capacity.
#[derive(Debug, Clone)]
pub struct StateManager {
    pub store: Arc<PersistentStore>,

    /// Overlay for speculative execution / buffering.
    /// Key -> Some(Value) or None (Deleted). The `Arc` makes speculative
    /// candidate clones share the read view; the first mutation copies only
    /// the overlay map on write (`Arc::make_mut`), preserving value semantics.
    pub overlay: crate::StateOverlay,

    // SMT for state root calculation (Optional: requires DB backend)
    pub smt: Option<Arc<smt::SparseMerkleTree>>,
    pub events: Vec<Event>,

    /// Monotonic versions for deterministic conflict validation. Runtime metadata
    /// is persisted atomically with the overlay but excluded from the state root.
    access_versions: BTreeMap<Vec<u8>, u64>,
    access_epoch: u64,

    /// Derived index lists are buffered during a batch apply: rewriting the
    /// whole `object_index`/`owner_index` per transaction is quadratic. Objects
    /// remain the only source of truth; these are write-through caches flushed
    /// once before strict validation and commit.
    index_cache: HashMap<Vec<u8>, BTreeSet<String>>,
    dirty_indexes: BTreeSet<Vec<u8>>,
    index_batch_depth: usize,

    /// Object-derived supply inventory cached after a full strict scan. The
    /// `Arc` is copy-on-write so a cloned state never observes another clone's
    /// cache update. Any ordinary object write invalidates it; only a narrow
    /// conservation-proof fast path may carry it across a batch. `None` always
    /// forces a fresh scan, so a stale cache can never authorize tokens.
    supply_inventory_cache: Arc<Option<ObjectSupplyInventory>>,
}

impl StateManager {
    /// Create a new in-memory state manager for testing
    pub fn new_in_memory() -> Self {
        Self::try_new_in_memory().invariant("failed to create in-memory state manager")
    }

    /// Create a new in-memory state manager and surface initialization errors.
    pub(crate) fn try_new_in_memory() -> Result<Self> {
        let store = Arc::new(
            PersistentStore::open_in_memory().context("Failed to create in-memory store")?,
        );
        Self::try_new(store)
    }

    /// Get a clone of the underlying persistent store.
    pub fn store(&self) -> Arc<PersistentStore> {
        self.store.clone()
    }

    /// Create new state with genesis allocation
    /// Total supply: 11 million KANARI = 11,000,000,000,000,000 Mist
    /// Dev address gets entire supply according to kanari.move
    pub fn new(store: Arc<PersistentStore>) -> Self {
        Self::try_new(store).invariant("failed to create state manager")
    }

    /// Create new state with genesis allocation and return initialization errors.
    ///
    /// The canonical state root is always computed from canonical state entries.
    /// A DB-backed SMT is deliberately not attached to the hot execution path:
    /// per-checkpoint node lookups/writes made large batches orders of magnitude
    /// slower. Use `try_new_with_persisted_smt` only for explicit diagnostics or
    /// maintenance tooling.
    pub fn try_new(store: Arc<PersistentStore>) -> Result<Self> {
        Self::try_new_with_smt_mode(store, false)
    }

    /// Explicitly attach the persisted SMT for diagnostics/maintenance. This is
    /// not used by consensus or checkpoint execution.
    #[cfg(test)]
    pub(crate) fn try_new_with_persisted_smt(store: Arc<PersistentStore>) -> Result<Self> {
        Self::try_new_with_smt_mode(store, true)
    }

    fn try_new_with_smt_mode(
        store: Arc<PersistentStore>,
        enable_persisted_smt: bool,
    ) -> Result<Self> {
        let genesis_marker = store
            .load::<bool>(GENESIS_INITIALIZED_KEY)
            .context("Failed to load genesis initialization marker")?
            .unwrap_or(false);

        let mut access_versions = BTreeMap::new();
        let mut highest_access_epoch = store
            .load::<u64>(ACCESS_EPOCH_KEY)
            .context("Failed to load state access epoch")?
            .unwrap_or(0);
        for (key, value) in
            store.logical_entries().context("Failed to load batched state access versions")?
        {
            let Some(epoch_bytes) = key.strip_prefix(ACCESS_VERSION_BATCH_PREFIX) else {
                continue;
            };
            let epoch_bytes: [u8; MOVE_U64_BYTES] =
                epoch_bytes.try_into().context("Malformed batched state access version key")?;
            let epoch = u64::from_be_bytes(epoch_bytes);
            highest_access_epoch = highest_access_epoch.max(epoch);
            let deltas = bcs::from_bytes::<BTreeMap<Vec<u8>, u64>>(&value)
                .context("Malformed batched state access versions")?;
            // Batch keys are ordered by big-endian epoch, so later writes
            // correctly override earlier versions for the same state key.
            access_versions.extend(deltas);
        }

        // Genesis identity comes from canonical objects and modules. A DB with
        // no marker but with canonical objects was already initialized; only an
        // empty DB runs genesis.
        let canonical_genesis_evidence = store
            .logical_entries()
            .context("Failed to inspect state for genesis evidence")?
            .into_iter()
            .any(|(key, _)| {
                key == b"module_index"
                    || key.starts_with(b"module:")
                    || key.starts_with(b"object:")
                    || key.starts_with(b"system:")
            });
        let genesis_already_initialized = genesis_marker || canonical_genesis_evidence;

        // Hot execution never consults DB-backed SMT nodes: canonical root
        // recomputation is cheaper and already fails closed on corrupt indexes.
        // The optional tree exists only for explicit maintenance diagnostics.
        let smt = enable_persisted_smt
            .then(|| store.get_db().map(|db| Arc::new(smt::SparseMerkleTree::new(db))))
            .flatten();

        let mut state = Self {
            store,
            overlay: Arc::new(BTreeMap::new()),
            smt,
            events: Vec::new(),
            access_versions,
            access_epoch: highest_access_epoch,
            index_cache: HashMap::new(),
            dirty_indexes: BTreeSet::new(),
            index_batch_depth: 0,
            supply_inventory_cache: Arc::new(None),
        };

        state.ensure_smt_initialized().context("Failed to initialize state SMT")?;

        if genesis_already_initialized && !genesis_marker {
            state
                .save_internal(GENESIS_INITIALIZED_KEY, &true)
                .context("Failed to stage genesis initialization marker")?;
            state.commit().context("Failed to persist genesis initialization marker")?;
        }

        // Genesis identity is explicit. Supply is protocol state and may legitimately be zero.
        // The check, initialization, and commit must remain under the same lock: a
        // second initializer can otherwise observe an empty store before waiting and
        // run genesis after the first one has committed.
        if !genesis_already_initialized {
            let genesis_store = state.store.clone();
            let genesis_guard = genesis_store.genesis_init_guard();

            let initialized_while_waiting = state
                .store
                .load::<bool>(GENESIS_INITIALIZED_KEY)
                .context("Failed to re-check genesis initialization marker")?
                .unwrap_or(false);
            if !initialized_while_waiting {
                state
                    .save_internal(GENESIS_INITIALIZED_KEY, &true)
                    .context("Failed to stage genesis initialization marker")?;
                crate::genesis::init_genesis(&mut state)
                    .context("Genesis initialization failed")?;
                // Flush genesis state to DB immediately while still holding the
                // initialization lock, so subsequent constructors see a complete DB.
                state.commit().context("Failed to commit genesis state")?;
                ensure!(
                    state.issued_supply_for_token(GAS_COIN)? > 0,
                    "Genesis initialization completed but native treasury supply is still 0"
                );
            }
            drop(genesis_guard);
        }

        state.ensure_runtime_state_schema().context("Failed to verify runtime state schema")?;

        // Startup must use the strict no-lost check, not the bounds-only
        // variant. An undercount (e.g. a stale wallet index shadowing real
        // `Coin<T>` objects) still satisfies `wallet_visible <= total_supply`,
        // so bounds-only would let a corrupt DB boot and fail later at commit.
        if let Err(e) = state.validate_no_lost_tokens() {
            Self::report_supply_invariant_violation("on startup", &e)?;
        }

        state.ensure_smt_consistent().context("Failed to verify state SMT")?;

        Ok(state)
    }
}

pub(crate) fn default_owner_kind_for_type(
    type_name: &str,
    owner: AccountAddress,
) -> ObjectOwnerKind {
    if ClockModule::is_clock_type(type_name) {
        ObjectOwnerKind::Shared { initial_shared_version: 1 }
    } else if CoinModule::is_coin_metadata_type(type_name) {
        ObjectOwnerKind::Immutable
    } else {
        ObjectOwnerKind::address_owner(&owner)
    }
}

#[cfg(test)]
#[path = "../tests/unit/state_tests.rs"]
mod tests;
