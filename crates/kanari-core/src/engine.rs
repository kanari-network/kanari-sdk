// Copyright (c) KanariNetwork, Inc.
// SPDX-License-Identifier: Apache-2.0

//! Blockchain engine core: state orchestration, mempool/DAG integration, and checkpoint flow.
//!
//! `kanari-core` provides the central [`BlockchainEngine`] that ties together the Move VM runtime, persistent state management, transaction mempool, parallel execution, and DAG-based consensus. It also exports the [`blockchain::Blockchain`] state machine, [`Checkpoint`] consensus types, and atomic file-I/O utilities.
use crate::blockchain::Blockchain;
use crate::consensus::Checkpoint;
use crate::file_io::{read_json_file, write_json_pretty_atomically};
use ahash::AHashMap;
use anyhow::{Context, Result, ensure};
use kanari_adapter::changeset::{ChangeSet, CreatedObject, StateAccessSet};
use kanari_adapter::move_runtime::MoveRuntime;
use kanari_adapter::state::StateManager;
use kanari_adapter::storage::persistent_store::PersistentStore;
use kanari_rpc_api::ObjectInfo;
use kanari_types::address::{Address as KanariAddress, GenesisAddresses};
use kanari_types::coin::CoinModule;
use kanari_types::collection::CollectionModule;
use kanari_types::env::{env_flag, env_u64_positive, env_u64_positive_opt, env_usize_positive};
use kanari_types::epoch_state::EpochCommittee;
use kanari_types::error::KanariUnwrapExt;
use kanari_types::gas_coin::GAS_COIN;
use kanari_types::gas_price_is_valid;
use kanari_types::transaction::{
    ObjectOwnerKind, SignedTransaction, Transaction, TransactionEffects,
};
use log::info;

use lru::LruCache;
use move_core_types::{account_address::AccountAddress, language_storage::TypeTag};
use num_cpus;
use rayon::prelude::*;
use std::collections::{BTreeMap, HashSet};
use std::env;
use std::num::NonZeroUsize;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, RwLock, RwLockReadGuard, RwLockWriteGuard};

type ProofCache = LruCache<(u64, usize), (String, Vec<Vec<u8>>)>;
type RawCheckpointUpdates = Vec<(Vec<u8>, Vec<u8>)>;
type RawCheckpointDeletes = Vec<Vec<u8>>;

/// Portable identity shared by every node in a network.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, PartialEq, Eq)]
pub struct GenesisManifest {
    pub format_version: u32,
    pub network: String,
    pub protocol_version: String,
    pub state_schema_version: String,
    pub genesis_checkpoint_hash: String,
    pub genesis_state_root: String,
    /// Genesis creation time (ms) pinned once when the manifest is
    /// generated. Fresh nodes initializing from this manifest adopt it
    /// as the epoch anchor (epoch 0 starts at actual genesis time,
    /// identical on every node). `0` on legacy manifests means no pin:
    /// the protocol default anchor applies.
    #[serde(default)]
    pub genesis_timestamp_ms: u64,
}

/// Checks whether a manifest protocol version is compatible with the local version.
fn compatible_protocol_version(manifest: &str, local: &str) -> bool {
    let parse = |version: &str| -> Option<(u64, u64, u64)> {
        let mut parts = version.split('.');
        let major = parts.next()?.parse::<u64>().ok()?;
        let minor = parts.next().and_then(|p| p.parse::<u64>().ok()).unwrap_or(0);
        let patch = parts.next().and_then(|p| p.parse::<u64>().ok()).unwrap_or(0);
        Some((major, minor, patch))
    };
    match (parse(manifest), parse(local)) {
        (
            Some((manifest_major, manifest_minor, manifest_patch)),
            Some((local_major, local_minor, local_patch)),
        ) => {
            (manifest_major, manifest_minor) == (local_major, local_minor)
                && local_patch >= manifest_patch
        }
        _ => manifest == local,
    }
}

// Protocol bounds and format versions are owned by `kanari-types` and
// re-exported here to keep the existing `kanari_core` public API stable.
pub use kanari_types::protocol::{
    AUTO_NATIVE_TRANSFER_OUTPUT_PARTS, BLOCKCHAIN_JSON_KEY, BLOCKCHAIN_KEY,
    CHECKPOINT_METADATA_JSON_KEY_PREFIX, CHECKPOINT_METADATA_KEY_PREFIX,
    CHECKPOINT_TRANSACTIONS_KEY_PREFIX, DAG_CHAIN_ID, DAG_CLEANUP_INTERVAL_SECS,
    DEFAULT_AUTHORITY_ID, DEFAULT_DAG_VERTICES_PER_CHECKPOINT_SYNC,
    DEFAULT_DEPENDENCY_APPLY_BATCH_CAP, DEFAULT_MAX_DAG_VERTEX_TXS_PER_HOT_OBJECT,
    DEFAULT_MAX_OWNED_FAST_CHECKPOINT_TRANSACTIONS, DEFAULT_MAX_RUNTIME_WORKERS,
    DEFAULT_MAX_SNAPSHOT_ENTRIES, DEFAULT_NETWORK, DEFAULT_PROOF_CACHE_CAPACITY,
    DEFAULT_SYNC_ADMISSION_LAG, GENESIS_MANIFEST_FORMAT_VERSION, HISTORY_PERSISTED_THROUGH_KEY,
    HISTORY_PRUNED_THROUGH_KEY, MAX_DAG_VERTEX_TRANSACTION_BYTES, MAX_DAG_VERTEX_TRANSACTIONS,
    MAX_DAG_VERTICES_PER_CHECKPOINT_SYNC, MAX_MEMPOOL_BYTES, MAX_MEMPOOL_SIZE,
    MAX_PENDING_PER_PRIMARY_ACCESS_LANE, MAX_PENDING_PER_SENDER, MAX_PERSISTED_RECENT_TX_HASHES,
    MAX_QUERY_RESULTS, MAX_REMOTE_SNAPSHOT_ENTRIES, MAX_RETAINED_BLOCKS, MAX_RETAINED_TX_HASHES,
    MAX_RUNTIME_WORKERS, MAX_SYNC_VERTEX_JSON_BYTES, MAX_TRANSACTION_BYTES,
    MAX_TRANSACTION_GAS_LIMIT, MAX_TRANSACTION_OBJECTS, MIN_DAG_VERTICES_PER_CHECKPOINT_SYNC,
    NANOS_PER_MILLISECOND, NATIVE_TRANSFER_OUTPUT_ID_DOMAIN, PENDING_CHECKPOINT_COMMIT_KEY,
    RECENT_TRANSACTION_HASHES_KEY, STATE_SCHEMA_VERSION, STATE_SNAPSHOT_FORMAT_VERSION,
    TX_INDEX_KEY_PREFIX, TX_PAYLOAD_KEY_PREFIX,
};

/// Configuration identity and key-decoding rules live in `kanari-types` so
/// node setup and RPC queries cannot drift apart. Re-exported here to preserve
/// the existing `kanari_core` public API.
pub use kanari_types::encoding::{
    decode_hex_exact, normalize_0x_prefixed_id as normalize_consensus_authority_id,
};

/// A single key-value entry in a state snapshot export.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, PartialEq, Eq)]
pub struct SnapshotEntry {
    pub key: String,
    pub value: String,
}

/// Serializable state snapshot for import/export across nodes.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, PartialEq, Eq)]
#[must_use]
pub struct StateSnapshot {
    pub format_version: u32,
    pub network: String,
    pub genesis: GenesisManifest,
    pub checkpoint_height: u64,
    pub checkpoint_hash: String,
    /// Root recorded in the committed checkpoint.
    pub checkpoint_state_root: String,
    pub state_root: String,
    pub entries_hash: String,
    pub entries: Vec<SnapshotEntry>,
}

mod bootstrap;
#[path = "engine/config.rs"]
mod config;
pub use config::EngineConfig;
#[path = "engine/query/queries.rs"]
mod queries;

#[path = "engine/runtime/runtime_guards.rs"]
mod runtime_guards;

#[path = "engine/checkpoint/apply_checkpoint.rs"]
mod apply_checkpoint;
#[path = "engine/checkpoint/checkpoint_control.rs"]
mod checkpoint_control;
#[path = "engine/checkpoint/produce_dag_vertex.rs"]
mod produce_dag_vertex;

#[path = "engine/exec/access_sets.rs"]
mod access_sets;
#[path = "engine/exec/admission.rs"]
mod admission;
#[path = "engine/exec/blockstm.rs"]
mod blockstm;
#[path = "engine/exec/execution.rs"]
mod execution;
#[path = "engine/exec/object_access.rs"]
mod object_access;
#[path = "engine/exec/parallel_exec.rs"]
mod parallel_exec;
#[path = "engine/exec/scheduling.rs"]
mod scheduling;
#[path = "engine/exec/tx_wave_exec.rs"]
mod tx_wave_exec;

#[path = "engine/mempool/mempool.rs"]
mod mempool;
#[path = "engine/mempool/mempool_metadata.rs"]
mod mempool_metadata;

#[path = "engine/storage/checkpoint_store.rs"]
mod checkpoint_store;
#[path = "engine/storage/history.rs"]
mod history;
#[path = "engine/storage/keys.rs"]
mod keys;
#[path = "engine/storage/snapshot.rs"]
mod snapshot;
#[path = "engine/storage/state_access.rs"]
mod state_access;
pub use produce_dag_vertex::{
    CheckpointInfo, CheckpointProductionInfo, DagEngine, DagProductionPolicy, DagVertex,
};
pub use runtime_guards::{RuntimeGuardConfig, RuntimeHealthReport};

/// Checkpoint data exchanged during sync, including the checkpoint itself
/// and the DAG vertices needed to reproduce the local commit.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct CheckpointSyncData {
    pub checkpoint: Checkpoint,
    /// Signed native Mysticeti vertices needed to reproduce the local commit.
    #[serde(default)]
    pub dag_vertices: Vec<DagVertex>,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
struct PersistedTransactionLocation {
    checkpoint_sequence: u64,
    state_root: Vec<u8>,
}

/// Optional metadata attached to a pending transaction at admission time.
#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
pub struct PendingTransactionMetadata {
    pub previewed: bool,
    pub preview_gas_used: Option<u64>,
    pub preview_effects: Option<TransactionEffects>,
}

/// A transaction admitted to the mempool, along with its access-key
/// metadata used for conflict detection and congestion control.
#[derive(Debug, Clone)]
#[must_use]
pub struct PendingTransactionRecord {
    pub signed_tx: SignedTransaction,
    pub metadata: PendingTransactionMetadata,
    tx_hash: Vec<u8>,
    normalized_sender: String,
    /// Exact sender string used by checkpoint transaction ordering.
    sender_address: String,
    primary_access_key: String,
    congestion_access_key: String,
    access_keys: Vec<String>,
    /// Deterministic conflict keys, computed once at admission and reused by
    /// owned-fastpath selection instead of re-deriving them for every tx.
    conflict_keys: Vec<String>,
    size_bytes: usize,
}

#[derive(Debug, Default)]
pub(crate) struct MempoolState {
    pending_txs: Vec<PendingTransactionRecord>,
    pending_bytes: usize,
    pending_tx_hashes: HashSet<Vec<u8>>,
    pending_sender_counts: AHashMap<String, u64>,
    pending_access_counts: AHashMap<String, u64>,
    pending_primary_access_counts: AHashMap<String, u64>,
    pending_congestion_access_counts: AHashMap<String, u64>,
}

/// Complete blockchain engine with Move VM integration.
///
/// Manages the blockchain state, transaction mempool, parallel execution,
/// and consensus integration. Created via [`BlockchainEngine::new_in_memory`]
/// for testing or [`BlockchainEngine::new_persistent`] for production.
pub struct BlockchainEngine {
    pub blockchain: Arc<RwLock<Blockchain>>,
    pub state: Arc<RwLock<StateManager>>,
    mempool: Arc<RwLock<MempoolState>>,
    invalid_pending_drop_count: Arc<AtomicU64>,
    /// Block-STM incarnation re-executions (validation failures), exported
    /// as a Prometheus counter for estimation/observability.
    blockstm_reexecuted_txs: Arc<AtomicU64>,
    /// Block-STM serial retries after the re-execution cap.
    blockstm_serial_retry_txs: Arc<AtomicU64>,
    pub persistent_store: Option<Arc<PersistentStore>>,
    /// Deployment genesis addresses fixed at genesis creation (dev supply
    /// recipient + DAO fee collector). Persisted in the chain store for
    /// persistent engines; canonical for in-memory engines.
    pub(crate) genesis_addresses: GenesisAddresses,
    // Reusable pool of MoveRuntime instances for parallel execution
    pub runtime_pool: Vec<kanari_adapter::move_runtime::MoveRuntime>,
    // LRU cache for frequently requested merkle proofs
    // Cache key: (block_height, tx_index), Value: (tx_hash, proof)
    pub proof_cache: Arc<RwLock<ProofCache>>,
    // DAG engine for high-throughput consensus (lazy-initialized)
    dag_engine: Arc<RwLock<Option<DagEngine>>>,
    /// Epoch the cached DAG engine was built for (shared with DAG clones, so
    /// a rotation on the inner clone triggers an outer rebuild).
    dag_engine_epoch: Arc<std::sync::atomic::AtomicU64>,
    // Authority ID for this node (used in DAG mode)
    authority_id: String,
    // List of all authorities (validators) in the network
    authorities: Vec<String>,
    // Optional production-safe DAG signing key. When absent, DAG mode uses
    // deterministic demo keys for tests/local development only.
    consensus_signing_key: Option<ed25519_dalek::SigningKey>,
    consensus_public_keys: BTreeMap<String, Vec<u8>>,
    /// In-memory pending quorum checkpoint (used by in-memory engines and as cache).
    pending_quorum_checkpoint: Arc<RwLock<Option<Checkpoint>>>,
    /// Epoch committee schedule (empty = the configured roster above is
    /// effective for every epoch). When set, the roster for the stored
    /// epoch governs production and the DAG instance is rebuilt at
    /// epoch boundaries. Shared with the DAG clone.
    epoch_committees: Arc<RwLock<Vec<EpochCommittee>>>,
    // Highest peer height observed by sync. Used to gate tx admission on
    // nodes that are far behind so they catch up instead of stalling on
    // missing DAG/quorum evidence.
    observed_network_height: Arc<AtomicU64>,
}

/// Basic recursive parser for simple type-argument strings used by RPC/tests.
/// Delegates to `move_core_types::parser::parse_type_tag` for correct handling
/// of nested generics (e.g. `0x1::m::S<0x2::a::A>`).
fn parse_type_tag(s: &str) -> Option<TypeTag> {
    move_core_types::parser::parse_type_tag(s).ok()
}

impl BlockchainEngine {
    fn snapshot_entries_hash(entries: &[SnapshotEntry]) -> Result<String> {
        kanari_types::hash::bcs_blake3_hex(entries)
    }
}

#[cfg(test)]
#[path = "../tests/unit/support.rs"]
pub(crate) mod test_support;

#[cfg(test)]
#[path = "../tests/unit/engine_tests.rs"]
mod tests;

#[cfg(test)]
#[path = "../tests/unit/engine_mutable_input_tests.rs"]
mod mutable_input_tests;

#[cfg(test)]
#[path = "../tests/unit/attack_tests.rs"]
mod attack_tests;
