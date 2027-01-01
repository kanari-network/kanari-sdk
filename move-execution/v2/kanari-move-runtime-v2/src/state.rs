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
pub(crate) use crate::common::keys::{
    MODULE_INDEX_KEY, NFT_COLLECTION_INDEX_KEY, OBJECT_INDEX_KEY, OWNER_INDEX_KEY,
    PACKAGE_INDEX_KEY,
};
use crate::common::keys::{
    collection_members_key, object_latest_key, object_owned_objects_key, object_versioned_key,
    owned_index_key, owned_objects_key,
};
use crate::storage::object_storage::StoredObject;
use crate::storage::persistent_store::PersistentStore;
use anyhow::{Context, Result, ensure};
use kanari_storage::keys::{
    MODULE_KEY_PREFIX, OBJECT_KEY_PREFIX, OBJECT_LATEST_KEY_PREFIX, OBJECT_VERSIONED_KEY_PREFIX,
    SYSTEM_KEY_PREFIX,
};
use kanari_types::address::GenesisAddresses;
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
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use smt;
use std::collections::{BTreeMap, BTreeSet};
use std::str::FromStr;
use std::sync::Arc;

mod access;
mod apply;
mod clock;
mod commit;
mod epoch;
mod indexes;
mod objects;
mod owners;
mod packages;
mod roots;
mod supply;

/// Legacy genesis marker key. Never written by current code (genesis
/// identity derives from canonical objects/modules evidence); retained
/// only so root retention keeps excluding entries persisted by older
/// binaries, keeping their roots stable.
const GENESIS_INITIALIZED_KEY: &[u8] = b"system:genesis_initialized";
const RUNTIME_STATE_SCHEMA_KEY: &[u8] = b"runtime:state_schema_version";
/// Schema v2: objects live only as immutable version-history entries
/// (`objectv:<id>:<version>`) named by latest-version pointers
/// (`object_latest:<id>`). Fresh stores are stamped v2 at startup; any
/// other stored version refuses to boot (rebuild the DB).
const RUNTIME_STATE_SCHEMA_VERSION: u32 = kanari_types::protocol::CHAIN_PROTOCOL_VERSION;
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
/// This is a pure data layer that applies `ChangeSet` from Move VM execution
///
/// Refactored to use `RocksDB` via `PersistentStore` for unlimited capacity.
#[derive(Debug, Clone)]
pub struct StateManager {
    pub store: Arc<PersistentStore>,

    /// Overlay for speculative execution / buffering.
    /// Key -> Some(Value) or None (Deleted). The `Arc` makes speculative
    /// candidate clones share the read view; the first mutation copies only
    /// the overlay map on write (`Arc::make_mut`), preserving value semantics.
    pub overlay: crate::StateOverlay,

    pub events: Vec<Event>,

    /// Monotonic versions for deterministic conflict validation. Runtime metadata
    /// is persisted atomically with the overlay but excluded from the state root.
    /// Hash map internally (hot per-key increments); snapshots convert to the
    /// ordered `BTreeMap` form at the API boundary. Shared by clone (like the
    /// overlay) and copied on first mutation, so speculative state clones do
    /// not deep-copy tens of thousands of version entries.
    access_versions: Arc<ahash::AHashMap<Vec<u8>, u64>>,
    access_epoch: u64,

    /// Derived index lists are buffered during a batch apply: rewriting the
    /// whole `object_index`/`owner_index` per transaction is quadratic. Objects
    /// remain the only source of truth; these are write-through caches flushed
    /// once before strict validation and commit. Shared by clone and copied
    /// on first mutation (like `overlay`/`access_versions`) so speculative
    /// candidate clones do not deep-copy every cached list.
    index_cache: Arc<ahash::AHashMap<Vec<u8>, ahash::AHashSet<String>>>,
    dirty_indexes: BTreeSet<Vec<u8>>,
    index_batch_depth: usize,

    /// Object-derived supply inventory cached after a full strict scan. The
    /// `Arc` is copy-on-write so a cloned state never observes another clone's
    /// cache update. Any ordinary object write invalidates it; only a narrow
    /// conservation-proof fast path may carry it across a batch. `None` always
    /// forces a fresh scan, so a stale cache can never authorize tokens.
    supply_inventory_cache: Arc<Option<ObjectSupplyInventory>>,

    /// Deployment genesis addresses (dev supply recipient + DAO fee
    /// collector) fixed when this state's genesis was created. The
    /// canonical pair unless a deployment overrode it at genesis time.
    /// Copied by clone like the other shared fields so speculative
    /// candidates settle fees to the same collector.
    pub(crate) genesis_addresses: GenesisAddresses,
}

impl StateManager {
    /// Fold staged framework module writes/deletes into this state's overlay.
    /// Called once while preparing a checkpoint; the staging area is cleared
    /// only after that checkpoint commits.
    pub fn apply_pending_framework_updates(&mut self) -> Result<()> {
        let vm_state = crate::storage::move_vm_state::MoveVMState::new(self.store.clone());
        let updates = vm_state.pending_framework_updates()?;
        if updates.is_empty() {
            return Ok(());
        }
        let mut changeset = ChangeSet::new();
        for (key, value) in updates {
            changeset.move_writes.insert(key, value);
        }
        self.apply_move_writes(&changeset)
    }

    fn ensure_runtime_state_schema(&mut self) -> Result<()> {
        match self.store.load::<u32>(RUNTIME_STATE_SCHEMA_KEY)? {
            Some(v) if v == RUNTIME_STATE_SCHEMA_VERSION => Ok(()),
            // Fresh store: stamp the current schema. Any other stored
            // version is a legacy/unknown layout — refuse to boot so the
            // operator rebuilds the DB instead of silently mixing layouts.
            None => {
                self.store.save(RUNTIME_STATE_SCHEMA_KEY, &RUNTIME_STATE_SCHEMA_VERSION)?;
                Ok(())
            }
            Some(v) => anyhow::bail!(
                "Unsupported runtime state schema version: found {v}, expected {RUNTIME_STATE_SCHEMA_VERSION} (rebuild the DB)"
            ),
        }
    }

    /// Create a new in-memory state manager for testing
    #[must_use]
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

    /// Create an in-memory state manager whose fresh genesis uses the given
    /// deployment addresses instead of the canonical pair.
    pub fn try_new_in_memory_with_genesis_addresses(
        genesis_addresses: GenesisAddresses,
    ) -> Result<Self> {
        let store = Arc::new(
            PersistentStore::open_in_memory().context("Failed to create in-memory store")?,
        );
        Self::try_new_with_genesis_addresses(store, genesis_addresses)
    }

    /// Deployment genesis addresses this state was created with.
    #[must_use]
    pub fn genesis_addresses(&self) -> GenesisAddresses {
        self.genesis_addresses
    }

    /// Get a clone of the underlying persistent store.
    #[must_use]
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
    /// Canonical state root is computed from canonical state entries (no persisted SMT DB in runtime-v2).
    pub fn try_new(store: Arc<PersistentStore>) -> Result<Self> {
        Self::try_new_with_genesis_addresses(store, GenesisAddresses::canonical())
    }

    /// Create new state bound to a deployment genesis-address pair. The
    /// pair only matters when this store is empty and genesis runs; for an
    /// existing store it is recorded so fee settlement uses the same
    /// collector the chain was created with.
    pub fn try_new_with_genesis_addresses(
        store: Arc<PersistentStore>,
        genesis_addresses: GenesisAddresses,
    ) -> Result<Self> {
        // Access versions are execution-local snapshot bookkeeping: they
        // are never persisted, so a fresh process starts at epoch 0 with an
        // empty map. No speculative incarnation survives a restart, so
        // nothing needs the previous process's counters.
        let access_versions: ahash::AHashMap<Vec<u8>, u64> = ahash::AHashMap::new();
        let highest_access_epoch = 0;

        // Genesis identity comes from canonical objects and modules. A DB with
        // no marker but with canonical objects was already initialized; only an
        // empty DB runs genesis.
        let canonical_genesis_evidence = store
            .logical_entries()
            .context("Failed to inspect state for genesis evidence")?
            .into_iter()
            .any(|(key, _)| {
                key.starts_with(MODULE_KEY_PREFIX)
                    || key.starts_with(OBJECT_KEY_PREFIX)
                    || key.starts_with(OBJECT_VERSIONED_KEY_PREFIX)
                    || key.starts_with(OBJECT_LATEST_KEY_PREFIX)
                    || key.starts_with(SYSTEM_KEY_PREFIX)
            });
        let genesis_already_initialized = canonical_genesis_evidence;

        let mut state = Self {
            store,
            overlay: Arc::new(BTreeMap::new()),
            events: Vec::new(),
            access_versions: Arc::new(access_versions),
            access_epoch: highest_access_epoch,
            index_cache: Arc::new(ahash::AHashMap::new()),
            dirty_indexes: BTreeSet::new(),
            index_batch_depth: 0,
            supply_inventory_cache: Arc::new(None),
            genesis_addresses,
        };

        // Genesis identity comes from canonical evidence in the store; no
        // marker key is written (see canonical_genesis_evidence above).

        // Genesis identity is explicit. Supply is protocol state and may legitimately be zero.
        // The check, initialization, and commit must remain under the same lock: a
        // second initializer can otherwise observe an empty store before waiting and
        // run genesis after the first one has committed.
        if !genesis_already_initialized {
            let genesis_store = state.store.clone();
            let genesis_guard = genesis_store.genesis_init_guard();

            let initialized_while_waiting = state
                .store
                .logical_entries()
                .context("Failed to re-check genesis evidence")?
                .into_iter()
                .any(|(key, _)| {
                    key.starts_with(MODULE_KEY_PREFIX)
                        || key.starts_with(OBJECT_KEY_PREFIX)
                        || key.starts_with(OBJECT_VERSIONED_KEY_PREFIX)
                        || key.starts_with(OBJECT_LATEST_KEY_PREFIX)
                        || key.starts_with(SYSTEM_KEY_PREFIX)
                });
            if !initialized_while_waiting {
                // Ephemeral in-memory stores are created constantly by tests.
                // Genesis runs framework init code through the VM and is fully
                // deterministic, so replay its committed entries instead of
                // re-executing it for every instance.
                let cached = if state.store.is_in_memory() {
                    in_memory_genesis_cache_get(&state.genesis_addresses)
                } else {
                    None
                };
                if let Some(entries) = cached {
                    state
                        .store
                        .apply_raw_changes(entries.as_ref(), &[])
                        .context("Failed to replay cached genesis state")?;
                } else {
                    crate::genesis::init_genesis(&mut state).map_err(|error| {
                        anyhow::anyhow!("Genesis initialization failed: {error:#}")
                    })?;
                    // Flush genesis state to DB immediately while still holding the
                    // initialization lock, so subsequent constructors see a complete DB.
                    state.commit().context("Failed to commit genesis state")?;
                    ensure!(
                        state.issued_supply_for_token(GAS_COIN)? > 0,
                        "Genesis initialization completed but native treasury supply is still 0"
                    );
                    if state.store.is_in_memory() {
                        let entries = state
                            .store
                            .logical_entries()
                            .context("Failed to snapshot genesis state")?;
                        in_memory_genesis_cache_put(&state.genesis_addresses, entries);
                    }
                }
            }
            drop(genesis_guard);
        }

        state.ensure_runtime_state_schema().context("Failed to verify runtime state schema")?;

        // Indexes are derived caches only; rebuild from canonical objects on startup.
        state
            .rebuild_indexes_from_objects()
            .context("Failed to rebuild derived object indexes from canonical objects")?;
        if !state.overlay.is_empty() {
            state.commit().context("Failed to persist rebuilt derived object indexes")?;
        }

        // Retention GC on startup: drop superseded/orphaned object versions
        // left behind by earlier commits (latest version always retained).
        state
            .prune_object_history_gc()
            .context("Failed to prune superseded object versions on startup")?;

        // Startup must use the strict no-lost check, not the bounds-only
        // variant. An undercount (e.g. a stale wallet index shadowing real
        // `Coin<T>` objects) still satisfies `wallet_visible <= total_supply`,
        // so bounds-only would let a corrupt DB boot and fail later at commit.
        if let Err(e) = state.validate_no_lost_tokens() {
            Self::report_supply_invariant_violation("on startup", &e)?;
        }

        Ok(state)
    }

    /// Lightweight commit handle for the standalone runtime persistence
    /// boundary and exact-version fixture/bootstrap seeding.
    ///
    /// Unlike [`Self::try_new`] / [`Self::try_new_with_genesis_addresses`],
    /// this performs no genesis initialization, index rebuild, retention GC
    /// or supply scan. Standalone/test/tooling callers either manage their own
    /// genesis or seed pre-state directly, and their changesets already carry
    /// final object versions. Every write still lands through the same guarded
    /// `commit` / `commit_with_raw_changes` path (pointer/blob pre-guard,
    /// atomic batch, post-commit verification, retention), so this is not a
    /// bypass of the commit invariants — only of startup maintenance.
    #[must_use]
    pub(crate) fn new_commit_handle(
        store: Arc<PersistentStore>,
        genesis_addresses: GenesisAddresses,
    ) -> Self {
        Self {
            store,
            overlay: Arc::new(BTreeMap::new()),
            events: Vec::new(),
            access_versions: Arc::new(ahash::AHashMap::new()),
            access_epoch: 0,
            index_cache: Arc::new(ahash::AHashMap::new()),
            dirty_indexes: BTreeSet::new(),
            index_batch_depth: 0,
            supply_inventory_cache: Arc::new(None),
            genesis_addresses,
        }
    }
}

#[allow(dead_code)] // used by bootstrap/test preload path.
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

/// Committed genesis entries replayed into new in-memory stores.
type GenesisEntries = Arc<Vec<(Vec<u8>, Vec<u8>)>>;
type InMemoryGenesisCache =
    std::sync::Mutex<std::collections::HashMap<(AccountAddress, AccountAddress), GenesisEntries>>;

/// Committed genesis entries for ephemeral in-memory stores, keyed by the
/// deployment address pair. Genesis executes framework `init` code through the
/// VM, which dominates `StateManager` creation cost in tests; the result is
/// deterministic, so it is replayed instead of re-executed.
static IN_MEMORY_GENESIS_CACHE: std::sync::OnceLock<InMemoryGenesisCache> =
    std::sync::OnceLock::new();

fn in_memory_genesis_cache_get(addresses: &GenesisAddresses) -> Option<GenesisEntries> {
    let cache = IN_MEMORY_GENESIS_CACHE.get()?;
    let guard = cache.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    guard.get(&(addresses.dev(), addresses.dao())).cloned()
}

fn in_memory_genesis_cache_put(addresses: &GenesisAddresses, entries: Vec<(Vec<u8>, Vec<u8>)>) {
    let cache = IN_MEMORY_GENESIS_CACHE.get_or_init(Default::default);
    let mut guard = cache.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    guard.entry((addresses.dev(), addresses.dao())).or_insert_with(|| Arc::new(entries));
}

#[cfg(test)]
#[path = "../tests/unit/state_tests.rs"]
mod tests;
