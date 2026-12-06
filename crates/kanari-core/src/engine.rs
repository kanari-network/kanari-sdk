// Copyright (c) KanariNetwork, Inc.
// SPDX-License-Identifier: Apache-2.0

use crate::blockchain::Blockchain;
use crate::consensus::Checkpoint;
use crate::file_io::{read_json_file, write_json_pretty_atomically};
use ahash::AHashMap;
use anyhow::{Context, Result, ensure};
use kanari_move_runtime_v2::changeset::{ChangeSet, CreatedObject, StateAccessSet};
use kanari_move_runtime_v2::move_runtime::{EntryFunctionObjectContext, MoveRuntime};
use kanari_move_runtime_v2::state::StateManager;
use kanari_move_runtime_v2::storage::object_storage::StoredObject;
use kanari_move_runtime_v2::storage::persistent_store::PersistentStore;
use kanari_rpc_api::ObjectInfo;
use kanari_types::address::Address as KanariAddress;
use kanari_types::coin::CoinModule;
use kanari_types::collection::CollectionModule;
use kanari_types::env::{
    env_flag, env_flag_default_true, env_u64_interval, env_u64_positive, env_u64_positive_opt,
    env_usize_positive,
};
use kanari_types::error::KanariUnwrapExt;
use kanari_types::gas_coin::GAS_COIN;
use kanari_types::object::object_id_for_address;

use kanari_types::transaction::{
    ObjectChange, ObjectChangeKind, ObjectInput, ObjectOwnerKind, ObjectRef, SignedTransaction,
    Transaction, TransactionEffects,
};
use kanari_types::{GasMeter, GasOperation, effective_gas_price, gas_price_is_valid};
use log::{error, info};
use std::str::FromStr;

use lru::LruCache;
use move_core_types::{
    account_address::AccountAddress,
    language_storage::{ModuleId, StructTag, TypeTag},
};
use num_cpus;
use rayon::prelude::*;
use std::collections::{BTreeMap, BTreeSet, HashSet};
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
    DEFAULT_MAX_SNAPSHOT_ENTRIES, DEFAULT_NETWORK, DEFAULT_OWNED_FASTPATH_AUDIT_INTERVAL,
    DEFAULT_PROOF_CACHE_CAPACITY, DEFAULT_SYNC_ADMISSION_LAG, GENESIS_MANIFEST_FORMAT_VERSION,
    HISTORY_PERSISTED_THROUGH_KEY, HISTORY_PRUNED_THROUGH_KEY, MAX_DAG_VERTEX_TRANSACTION_BYTES,
    MAX_DAG_VERTEX_TRANSACTIONS, MAX_DAG_VERTICES_PER_CHECKPOINT_SYNC, MAX_MEMPOOL_BYTES,
    MAX_MEMPOOL_SIZE, MAX_PENDING_PER_PRIMARY_ACCESS_LANE, MAX_PENDING_PER_SENDER,
    MAX_PERSISTED_RECENT_TX_HASHES, MAX_QUERY_RESULTS, MAX_REMOTE_SNAPSHOT_ENTRIES,
    MAX_RETAINED_BLOCKS, MAX_RETAINED_TX_HASHES, MAX_RUNTIME_WORKERS, MAX_SYNC_VERTEX_JSON_BYTES,
    MAX_TRANSACTION_BYTES, MAX_TRANSACTION_GAS_LIMIT, MAX_TRANSACTION_OBJECTS,
    MIN_DAG_VERTICES_PER_CHECKPOINT_SYNC, NANOS_PER_MILLISECOND, NATIVE_TRANSFER_OUTPUT_ID_DOMAIN,
    PENDING_CHECKPOINT_COMMIT_KEY, RECENT_TRANSACTION_HASHES_KEY, STATE_SCHEMA_VERSION,
    STATE_SNAPSHOT_FORMAT_VERSION, TX_INDEX_KEY_PREFIX, TX_PAYLOAD_KEY_PREFIX,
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

mod apply_checkpoint;
mod bootstrap;
mod mempool;
mod mempool_metadata;
mod produce_dag_vertex;
mod queries;
mod runtime_guards;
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
#[derive(Debug, Clone, Default)]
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

/// A referenced object changed between submit and execute. This is a protocol
/// race, not a sender fault: the transaction is retried with fresh refs and
/// pays no gas. It is a typed error so classification never depends on scanning
/// error messages.
#[derive(Debug)]
pub(crate) struct ObjectRaceError {
    pub(crate) object_id: String,
    pub(crate) detail: String,
}

impl std::fmt::Display for ObjectRaceError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Object {} {}", self.object_id, self.detail)
    }
}

impl std::error::Error for ObjectRaceError {}

/// Returns true only for typed stale-object-reference errors.
pub(crate) fn is_object_race(error: &anyhow::Error) -> bool {
    error.chain().any(|cause| cause.downcast_ref::<ObjectRaceError>().is_some())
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
    pub persistent_store: Option<Arc<PersistentStore>>,
    // Reusable pool of MoveRuntime instances for parallel execution
    pub runtime_pool: Vec<kanari_move_runtime_v2::move_runtime::MoveRuntime>,
    // LRU cache for frequently requested merkle proofs
    // Cache key: (block_height, tx_index), Value: (tx_hash, proof)
    pub proof_cache: Arc<RwLock<ProofCache>>,
    // DAG engine for high-throughput consensus (lazy-initialized)
    dag_engine: Arc<RwLock<Option<DagEngine>>>,
    // Authority ID for this node (used in DAG mode)
    authority_id: String,
    // List of all authorities (validators) in the network
    authorities: Vec<String>,
    // Optional production-safe DAG signing key. When absent, DAG mode uses
    // deterministic demo keys for tests/local development only.
    consensus_signing_key: Option<ed25519_dalek::SigningKey>,
    consensus_public_keys: BTreeMap<String, Vec<u8>>,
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

    /// Exports the current blockchain state to a JSON snapshot file.
    ///
    /// Checkpoint metadata must agree with committed state: snapshots never
    /// rewrite roots.
    pub fn export_state_snapshot(
        &self,
        path: &std::path::Path,
        network: impl Into<String>,
    ) -> Result<StateSnapshot> {
        let network = network.into();
        let genesis = self.genesis_manifest(network.clone())?;
        let checkpoint = self.blockchain_read().latest_checkpoint().clone();
        let state = self.state_read();
        ensure!(
            state.overlay.is_empty(),
            "Cannot export snapshot while state has uncommitted changes"
        );
        state.store.flush().context("Failed to flush state before snapshot")?;
        let current_state_root = state.try_compute_state_root()?;
        // Checkpoint zero is no exception: it carries the canonical
        // object-derived root. Both snapshot roots are recorded and validated
        // independently, so a mismatch can never be papered over.
        ensure!(
            checkpoint.state_root == current_state_root,
            "Cannot export snapshot: checkpoint state root does not match committed state (height={}, checkpoint={}, computed={})",
            checkpoint.sequence,
            hex::encode(&checkpoint.state_root),
            hex::encode(&current_state_root)
        );
        let entries = state
            .store
            .logical_entries()
            .context("Failed to read state entries for snapshot")?
            .into_iter()
            .map(|(key, value)| SnapshotEntry { key: hex::encode(key), value: hex::encode(value) })
            .collect::<Vec<_>>();
        let snapshot = StateSnapshot {
            format_version: STATE_SNAPSHOT_FORMAT_VERSION,
            network,
            genesis,
            checkpoint_height: checkpoint.sequence,
            checkpoint_hash: hex::encode(checkpoint.hash()?),
            checkpoint_state_root: hex::encode(&checkpoint.state_root),
            state_root: hex::encode(current_state_root),
            entries_hash: Self::snapshot_entries_hash(&entries)?,
            entries,
        };
        write_json_pretty_atomically(path, &snapshot)
            .with_context(|| format!("Failed to write state snapshot {}", path.display()))?;
        Ok(snapshot)
    }

    pub fn read_state_snapshot(path: &std::path::Path) -> Result<StateSnapshot> {
        read_json_file(path).with_context(|| format!("Invalid state snapshot {}", path.display()))
    }

    pub fn import_state_snapshot(
        snapshot_path: &std::path::Path,
        target_dir: &std::path::Path,
        network: &str,
        expected_checkpoint_hash: &str,
    ) -> Result<StateSnapshot> {
        Self::import_state_snapshot_inner(
            snapshot_path,
            target_dir,
            network,
            Some(expected_checkpoint_hash),
        )
    }

    /// Import a snapshot whose transport authenticity was already established
    /// by an authenticated container (for example validator backup AEAD) or a
    /// local trusted workflow. Public snapshot import must use
    /// `import_state_snapshot` and pin the checkpoint hash out of band.
    pub fn import_trusted_state_snapshot(
        snapshot_path: &std::path::Path,
        target_dir: &std::path::Path,
        network: &str,
    ) -> Result<StateSnapshot> {
        Self::import_state_snapshot_inner(snapshot_path, target_dir, network, None)
    }

    fn import_state_snapshot_inner(
        snapshot_path: &std::path::Path,
        target_dir: &std::path::Path,
        network: &str,
        expected_checkpoint_hash: Option<&str>,
    ) -> Result<StateSnapshot> {
        let snapshot = Self::read_state_snapshot(snapshot_path)?;
        ensure!(
            snapshot.format_version == STATE_SNAPSHOT_FORMAT_VERSION,
            "Unsupported state snapshot format: {}",
            snapshot.format_version
        );
        ensure!(
            snapshot.network == network,
            "Snapshot network mismatch: snapshot={}, local={}",
            snapshot.network,
            network
        );
        if let Some(expected) = expected_checkpoint_hash {
            let normalize = |hash: &str| hash.trim().trim_start_matches("0x").to_ascii_lowercase();
            ensure!(
                normalize(&snapshot.checkpoint_hash) == normalize(expected),
                "Snapshot checkpoint hash does not match the externally trusted hash"
            );
        }
        let verifier = Self::new_in_memory()?;
        verifier.validate_genesis_manifest(&snapshot.genesis, network)?;
        ensure!(
            snapshot.entries_hash == Self::snapshot_entries_hash(&snapshot.entries)?,
            "State snapshot entries hash mismatch"
        );
        let checkpoint_state_root = hex::decode(&snapshot.checkpoint_state_root)
            .with_context(|| "Invalid checkpoint state root in snapshot")?;
        let state_root =
            hex::decode(&snapshot.state_root).with_context(|| "Invalid state root in snapshot")?;
        // Every committed checkpoint, including genesis, must pin the same
        // canonical root in both fields. Each field is additionally checked
        // below against the imported checkpoint and imported state.
        ensure!(checkpoint_state_root == state_root, "Snapshot root metadata is inconsistent");

        let mut updates = Vec::with_capacity(snapshot.entries.len());
        for entry in &snapshot.entries {
            let key = hex::decode(&entry.key)
                .with_context(|| format!("Invalid snapshot key {}", entry.key))?;
            let value = hex::decode(&entry.value)
                .with_context(|| format!("Invalid snapshot value for key {}", entry.key))?;
            updates.push((key, value));
        }
        let store = PersistentStore::open_with_path(Some(target_dir.to_path_buf()))?;
        ensure!(
            store.logical_entries()?.is_empty(),
            "Refusing to import snapshot into a non-empty data directory"
        );
        store.apply_raw_changes(&updates, &[])?;
        drop(store);

        let imported =
            Self::new_dir(target_dir.to_str().context("Invalid target data directory")?)?;
        let chain = imported.blockchain.read().unwrap_or_else(|poisoned| {
            error!("Blockchain lock poisoned while importing chain state; recovering...");
            poisoned.into_inner()
        });
        let checkpoint = chain.latest_checkpoint();
        ensure!(
            checkpoint.sequence == snapshot.checkpoint_height,
            "Imported snapshot height mismatch"
        );
        ensure!(
            hex::encode(checkpoint.hash()?) == snapshot.checkpoint_hash,
            "Imported snapshot checkpoint hash mismatch"
        );
        ensure!(
            checkpoint.state_root == checkpoint_state_root,
            "Imported snapshot checkpoint state root mismatch"
        );
        let imported_state_root = hex::encode(imported.state_read().try_compute_state_root()?);
        ensure!(
            imported_state_root == snapshot.state_root,
            "Imported snapshot state root mismatch: snapshot={}, imported={}",
            snapshot.state_root,
            imported_state_root
        );
        Ok(snapshot)
    }

    /// Returns the genesis manifest describing the network identity and protocol.
    pub fn genesis_manifest(&self, network: impl Into<String>) -> Result<GenesisManifest> {
        let genesis = self.get_block(0).context("Genesis checkpoint is missing")?;
        Ok(GenesisManifest {
            format_version: GENESIS_MANIFEST_FORMAT_VERSION,
            network: network.into(),
            protocol_version: env!("CARGO_PKG_VERSION").to_string(),
            state_schema_version: STATE_SCHEMA_VERSION.to_string(),
            genesis_checkpoint_hash: genesis.hash,
            genesis_state_root: genesis.state_root,
        })
    }

    /// Validates a genesis manifest against the local chain's genesis checkpoint.
    pub fn validate_genesis_manifest(
        &self,
        manifest: &GenesisManifest,
        network: &str,
    ) -> Result<()> {
        ensure!(
            manifest.format_version == GENESIS_MANIFEST_FORMAT_VERSION,
            "Unsupported genesis manifest format: {}",
            manifest.format_version
        );
        ensure!(
            manifest.network == network,
            "Genesis network mismatch: manifest={}, local={}",
            manifest.network,
            network
        );
        ensure!(
            compatible_protocol_version(&manifest.protocol_version, env!("CARGO_PKG_VERSION")),
            "Genesis protocol version incompatible: manifest={}, local={}",
            manifest.protocol_version,
            env!("CARGO_PKG_VERSION")
        );
        ensure!(
            manifest.state_schema_version == STATE_SCHEMA_VERSION,
            "Genesis state schema mismatch: manifest={}, local={}",
            manifest.state_schema_version,
            STATE_SCHEMA_VERSION
        );
        let local = self.genesis_manifest(network)?;
        ensure!(
            manifest.genesis_checkpoint_hash == local.genesis_checkpoint_hash,
            "Genesis checkpoint hash mismatch: manifest={}, local={}",
            manifest.genesis_checkpoint_hash,
            local.genesis_checkpoint_hash
        );
        ensure!(
            manifest.genesis_state_root == local.genesis_state_root,
            "Genesis state root mismatch: manifest={}, local={}",
            manifest.genesis_state_root,
            local.genesis_state_root
        );
        Ok(())
    }

    /// Writes the genesis manifest to a JSON file.
    pub fn write_genesis_manifest(
        &self,
        path: &std::path::Path,
        network: impl Into<String>,
    ) -> Result<()> {
        let manifest = self.genesis_manifest(network)?;
        write_json_pretty_atomically(path, &manifest)
            .with_context(|| format!("Failed to write genesis manifest {}", path.display()))?;
        Ok(())
    }

    /// Reads and parses a genesis manifest from a JSON file.
    pub fn read_genesis_manifest(path: &std::path::Path) -> Result<GenesisManifest> {
        read_json_file(path).with_context(|| format!("Invalid genesis manifest {}", path.display()))
    }

    fn is_native_gas_coin_type(object_type: &str) -> bool {
        CoinModule::is_coin_type_for(object_type, GAS_COIN)
    }

    fn is_supported_gas_coin_type(coin_type: &str) -> bool {
        // The protocol table is the single Rust mirror of the whitelist seeded
        // into `0x2::gas_market::PriceTable` at genesis. Keep the guard here, but
        // do not duplicate its coin literals in the engine.
        kanari_types::gas_market::GasPriceTable::protocol().is_supported(coin_type)
    }

    /// Declared settlement coin for a transaction (native KANARI when the
    /// wallet did not select another whitelisted coin).
    fn tx_gas_coin_type(tx: &Transaction) -> String {
        tx.gas_payment()
            .map(|payment| payment.gas_coin_type())
            .unwrap_or_else(|| GAS_COIN.to_string())
    }

    /// Whether `object_type` is a `Coin<T>` for the expected settlement coin.
    fn is_gas_coin_type(object_type: &str, expected_coin: &str) -> bool {
        CoinModule::is_coin_type_for(object_type, expected_coin)
    }

    /// Sum of the designated gas payment object balances for `gas_coin`.
    fn gas_payment_object_balance(state: &StateManager, tx: &Transaction, gas_coin: &str) -> u64 {
        tx.gas_payment()
            .map(|payment| {
                payment
                    .payment_objects
                    .iter()
                    .filter_map(|payment_ref| {
                        state
                            .read_stored_object(&payment_ref.object_id)
                            .ok()
                            .flatten()
                            .filter(|object| Self::is_gas_coin_type(&object.type_name, gas_coin))
                            .and_then(|object| CoinModule::read_balance(&object.data))
                    })
                    .fold(0u64, |sum, amount| sum.saturating_add(amount))
            })
            .unwrap_or(0)
    }

    /// Per-unit gas cost in settlement-token base units.
    ///
    /// Native KANARI keeps the active priced model (`v3.1` discount). USD is
    /// quoted off-chain through `kanari_types::gas_market` (USD
    /// numeraire) and the wallet writes the agreed token-per-unit price into
    /// `gas_price`, so the backend multiplies directly to stay deterministic
    /// without an on-chain price read in the hot path.
    fn gas_unit_price_for_coin(gas_price: u64, gas_coin: &str) -> u64 {
        if gas_coin == GAS_COIN { effective_gas_price(gas_price) } else { gas_price }
    }

    fn execute_backend_native_burn(
        state: &StateManager,
        tx: &Transaction,
        sender_addr: AccountAddress,
        amount: u64,
        gas_cost: u64,
        changeset: &mut ChangeSet,
    ) -> Result<Vec<ObjectChange>> {
        ensure!(amount > 0, "Native burn amount must be non-zero");
        let gas_coin = Self::tx_gas_coin_type(tx);
        let gas_payment = tx.gas_payment().context("Native burn requires prepared gas payment")?;
        let gas_object_ref = gas_payment
            .payment_objects
            .first()
            .context("Native burn requires one prepared gas payment object")?;
        let gas_object = state.get_object(&gas_object_ref.object_id)?.with_context(|| {
            format!("Native burn gas object {} was not found in state", gas_object_ref.object_id)
        })?;
        Self::execute_backend_native_burn_with_object(
            tx,
            sender_addr,
            amount,
            gas_cost,
            &gas_coin,
            &gas_object_ref.object_id,
            &gas_object,
            changeset,
        )
    }

    fn execute_backend_native_burn_with_object(
        _tx: &Transaction,
        sender_addr: AccountAddress,
        amount: u64,
        gas_cost: u64,
        gas_coin: &str,
        object_id: &str,
        gas_object: &CreatedObject,
        changeset: &mut ChangeSet,
    ) -> Result<Vec<ObjectChange>> {
        ensure!(
            Self::is_gas_coin_type(&gas_object.type_, gas_coin),
            "Native burn gas object {} must be Coin<{}>, found {}",
            object_id,
            gas_coin,
            gas_object.type_
        );
        ensure!(
            gas_object.owner == sender_addr,
            "Native burn gas object {} is not owned by sender {}",
            object_id,
            sender_addr.to_hex_literal()
        );

        let object_balance = CoinModule::read_balance(&gas_object.data).with_context(|| {
            format!("Native burn gas object {} has invalid coin bytes", object_id)
        })?;
        // Native KANARI path: one object covers burn amount + gas. Multi-coin
        // path: the burn amount stays KANARI-denominated while gas settles in
        // the selected coin, so the gas object only needs gas_cost.
        let total_required = if gas_coin == GAS_COIN {
            amount.checked_add(gas_cost).context("Native burn amount + gas overflowed u64")?
        } else {
            gas_cost
        };
        ensure!(
            object_balance >= total_required,
            "Native burn requires one Coin<{}> object with at least {} base units for burn + gas; selected object {} only has {}",
            gas_coin,
            total_required,
            object_id,
            object_balance
        );

        // The native burn amount is explicit, protocol-level evidence: it was
        // checked against this canonical coin object's balance above. Record it
        // so `StateManager` can lower the cap without deriving a burn from an
        // incomplete coin inventory.

        // Multi-coin path with a non-zero remainder: leave the gas object
        // untouched here. `StateManager::apply_changeset` debits exactly
        // `gas_cost` from it via the gas-refs loop (emitting the remainder
        // here too would debit twice, because that loop reads overlay state).
        let previous_ref = gas_object.object_ref(object_id);
        let previous_owner = gas_object.owner_kind();
        let mut object_changes = Vec::new();
        if object_balance == total_required {
            changeset.deleted_objects.push(object_id.to_string());
            object_changes.push(ObjectChange {
                change_type: ObjectChangeKind::Deleted,
                object_ref: previous_ref.clone(),
                previous_object_ref: Some(previous_ref),
                type_: None,
                owner: None,
                previous_owner: Some(previous_owner),
                previous_version: Some(gas_object.version),
                amount: None,
            });
        } else if gas_coin == GAS_COIN {
            let burned_coin_balance = object_balance
                .checked_sub(amount)
                .context("Native burn coin balance underflow after precheck")?;
            let created = CreatedObject {
                owner: gas_object.owner,
                owner_kind: gas_object.owner_kind.clone(),
                uid: gas_object.uid.clone(),
                id: gas_object.id.clone(),
                type_: gas_object.type_.clone(),
                data: Self::native_coin_data_with_balance(
                    object_id,
                    &gas_object.data,
                    burned_coin_balance,
                    &gas_object.type_,
                )?,
                version: gas_object.version,
            };
            let next_ref = created.object_ref(object_id);
            object_changes.push(ObjectChange {
                change_type: ObjectChangeKind::Mutated,
                object_ref: next_ref,
                previous_object_ref: Some(previous_ref),
                type_: Some(created.type_.clone()),
                owner: Some(created.owner_kind()),
                previous_owner: Some(previous_owner),
                previous_version: Some(gas_object.version),
                amount: None,
            });
            changeset.created_objects.push((object_id.to_string(), created));
        }

        if gas_coin == GAS_COIN {
            changeset.record_native_burn(amount);
        }

        Ok(object_changes)
    }

    fn native_coin_data_with_balance(
        object_id: &str,
        existing_data: &[u8],
        amount: u64,
        object_type: &str,
    ) -> Result<Vec<u8>> {
        let struct_tag = StructTag::from_str(object_type)
            .with_context(|| format!("Invalid coin object type for {}", object_id))?;
        let mut data = existing_data.to_vec();
        ensure!(
            CoinModule::write_balance_to_object(&mut data, &struct_tag, amount),
            "Failed to write balance to native coin object {}",
            object_id
        );
        Ok(data)
    }

    /// Identify a supported `Coin<T>` that is both a mutable Move input and
    /// the declared gas payment object. Sui-style transactions use this object
    /// as the special gas coin; the engine reserves the maximum gas charge
    /// before Move runs and refunds it after the actual charge is known.
    fn gas_coin_move_input_id(
        tx: &Transaction,
        gas_coin: &str,
        state: &StateManager,
    ) -> Result<Option<String>> {
        if !kanari_types::gas_market::GasPriceTable::protocol().is_supported(gas_coin) {
            return Ok(None);
        }
        let Some(payment) = tx.gas_payment() else {
            return Ok(None);
        };
        let [payment_ref] = payment.payment_objects.as_slice() else {
            return Ok(None);
        };
        let Some(canonical_id) = kanari_types::object::canonical_object_id(&payment_ref.object_id)
        else {
            return Ok(None);
        };
        let overlaps = tx.object_inputs().iter().any(|input| {
            input.mutable
                && kanari_types::object::canonical_object_id(&input.object_ref.object_id).as_deref()
                    == Some(canonical_id.as_str())
        });
        if !overlaps {
            return Ok(None);
        }
        let Some(stored) = state.get_object(&payment_ref.object_id)? else {
            return Ok(None);
        };
        ensure!(
            Self::is_gas_coin_type(&stored.type_, gas_coin),
            "Gas coin input {} has unexpected type {}",
            payment_ref.object_id,
            stored.type_
        );
        Ok(Some(canonical_id))
    }

    /// Build an execution-only overlay where the gas coin starts with the
    /// maximum gas charge already withheld. The overlay is never committed;
    /// the engine refunds the reservation in the changeset after execution.
    fn overlay_with_reserved_gas(
        base: Option<kanari_move_runtime_v2::StateOverlay>,
        state: &StateManager,
        gas_coin: &str,
        canonical_gas_id: &str,
        reserve: u64,
    ) -> Result<kanari_move_runtime_v2::StateOverlay> {
        let stored = state
            .get_object(canonical_gas_id)?
            .ok_or_else(|| anyhow::anyhow!("Gas coin input {canonical_gas_id} does not exist"))?;
        let struct_tag = StructTag::from_str(&stored.type_)
            .with_context(|| format!("Invalid gas coin type {}", stored.type_))?;
        let balance = CoinModule::read_balance(&stored.data)
            .context("Gas coin input has invalid balance bytes")?;
        ensure!(
            balance >= reserve,
            "Insufficient gas coin balance for reservation: balance={balance}, reserve={reserve}"
        );
        let reserved_balance = balance - reserve;
        let mut reserved_data = stored.data.clone();
        ensure!(
            CoinModule::write_balance_to_object(&mut reserved_data, &struct_tag, reserved_balance),
            "Failed to reserve gas on coin {canonical_gas_id}"
        );

        let mut overlay = base.as_deref().cloned().unwrap_or_default();
        let object = StoredObject {
            id: canonical_gas_id.to_string(),
            owner: stored.owner,
            owner_kind: stored.owner_kind,
            type_name: stored.type_.clone(),
            data: reserved_data.clone(),
            version: stored.version,
        };
        overlay.insert(
            format!("object:{canonical_gas_id}").into_bytes(),
            Some(bcs::to_bytes(&object)?),
        );
        // The Move resolver prefers `resource:` over the object record. Keep
        // both views on the same reserved balance for the duration of the VM.
        let address = AccountAddress::from_hex_literal(canonical_gas_id)?;
        let coin_type = StructTag::from_str(&CoinModule::coin_type(gas_coin))?;
        let resource_key = format!("resource:{}:{}", address.to_hex_literal(), coin_type);
        overlay.insert(resource_key.into_bytes(), Some(bcs::to_bytes(&reserved_data)?));
        Ok(Arc::new(overlay))
    }

    /// Return the previously reserved budget to the post-Move gas coin object.
    /// The normal state apply then debits the actual charge once.
    fn refund_reserved_gas(
        changeset: &mut ChangeSet,
        gas_coin: &str,
        canonical_gas_id: &str,
        reserve: u64,
    ) -> Result<bool> {
        let Some((_, created)) = changeset.created_objects.iter_mut().find(|(object_id, _)| {
            kanari_types::object::canonical_object_id(object_id).as_deref()
                == Some(canonical_gas_id)
        }) else {
            return Ok(false);
        };
        ensure!(
            Self::is_gas_coin_type(&created.type_, gas_coin),
            "Reserved gas coin {} was rewritten as {}",
            canonical_gas_id,
            created.type_
        );
        let struct_tag = StructTag::from_str(&created.type_)
            .with_context(|| format!("Invalid rewritten gas coin type {}", created.type_))?;
        let balance = CoinModule::read_balance(&created.data)
            .context("Rewritten gas coin has invalid balance bytes")?;
        let refunded = balance.checked_add(reserve).context("Gas coin refund overflow")?;
        ensure!(
            CoinModule::write_balance_to_object(&mut created.data, &struct_tag, refunded),
            "Failed to refund reserved gas on {canonical_gas_id}"
        );
        Ok(true)
    }

    fn deterministic_native_transfer_output_id(tx: &Transaction, output_index: u32) -> String {
        let mut seed = NATIVE_TRANSFER_OUTPUT_ID_DOMAIN.to_vec();
        seed.extend_from_slice(&tx.hash());
        seed.extend_from_slice(&output_index.to_le_bytes());
        object_id_for_address(&AccountAddress::new(kanari_types::hash::blake3(&seed)))
    }

    fn native_transfer_output_parts(amount: u64) -> Vec<u64> {
        let part_count = AUTO_NATIVE_TRANSFER_OUTPUT_PARTS.min(MAX_TRANSACTION_OBJECTS);
        let base = amount / part_count as u64;
        let mut parts = Vec::with_capacity(part_count);
        for index in 0..part_count {
            let part = if index + 1 == part_count {
                // Last part absorbs the division remainder so no Mist is lost.
                amount - base * (part_count as u64 - 1)
            } else {
                base
            };
            if part > 0 {
                parts.push(part);
            }
        }
        parts
    }

    fn push_new_native_transfer_output(
        changeset: &mut ChangeSet,
        tx: &Transaction,
        output_index: u32,
        template_data: &[u8],
        coin_type: &str,
        recipient_addr: AccountAddress,
        balance: u64,
    ) -> Result<()> {
        let output_id = Self::deterministic_native_transfer_output_id(tx, output_index);
        let mut data =
            Self::native_coin_data_with_balance(&output_id, template_data, balance, coin_type)?;
        if let Ok(output_addr) = AccountAddress::from_hex_literal(&output_id) {
            data[..32].copy_from_slice(output_addr.as_ref());
        }
        changeset.created_objects.push((
            output_id,
            CreatedObject {
                owner: recipient_addr,
                owner_kind: ObjectOwnerKind::AddressOwner(object_id_for_address(&recipient_addr)),
                uid: None,
                id: None,
                type_: coin_type.to_string(),
                data,
                version: 1,
            },
        ));
        Ok(())
    }

    fn execute_backend_native_transfer(
        state: &StateManager,
        tx: &Transaction,
        sender_addr: AccountAddress,
        coin_object_id: &str,
        recipient: &str,
        amount: u64,
        gas_cost: u64,
        changeset: &mut ChangeSet,
    ) -> Result<()> {
        ensure!(amount > 0, "Native transfer amount must be non-zero");
        // The transferred coin stays KANARI (`kanari::transfer` semantics) while
        // gas may settle in any selected coin.
        let gas_coin = Self::tx_gas_coin_type(tx);
        let gas_payment =
            tx.gas_payment().context("Native transfer requires prepared gas payment")?;
        let gas_object_ref = gas_payment
            .payment_objects
            .first()
            .context("Native transfer requires one prepared gas payment object")?;
        let transfer_object = state.get_object(coin_object_id)?.with_context(|| {
            format!("Native transfer coin object {} was not found", coin_object_id)
        })?;
        ensure!(
            Self::is_native_gas_coin_type(&transfer_object.type_),
            "Native transfer object {} must be Coin<{}>, found {}",
            coin_object_id,
            GAS_COIN,
            transfer_object.type_
        );
        ensure!(
            transfer_object.owner == sender_addr,
            "Native transfer object {} is not owned by sender {}",
            coin_object_id,
            sender_addr.to_hex_literal()
        );

        let gas_object = state.get_object(&gas_object_ref.object_id)?.with_context(|| {
            format!("Native transfer gas object {} was not found", gas_object_ref.object_id)
        })?;
        ensure!(
            Self::is_gas_coin_type(&gas_object.type_, &gas_coin),
            "Native transfer gas object {} must be Coin<{}>, found {}",
            gas_object_ref.object_id,
            gas_coin,
            gas_object.type_
        );
        ensure!(
            gas_object.owner == sender_addr,
            "Native transfer gas object {} is not owned by sender {}",
            gas_object_ref.object_id,
            sender_addr.to_hex_literal()
        );

        let transfer_balance =
            CoinModule::read_balance(&transfer_object.data).with_context(|| {
                format!("Native transfer object {} has invalid coin bytes", coin_object_id)
            })?;
        let gas_balance = CoinModule::read_balance(&gas_object.data).with_context(|| {
            format!(
                "Native transfer gas object {} has invalid coin bytes",
                gas_object_ref.object_id
            )
        })?;
        ensure!(
            transfer_balance >= amount,
            "Native transfer requires Coin<{}> object {} with at least {} Mist; only has {} Mist",
            GAS_COIN,
            coin_object_id,
            amount,
            transfer_balance
        );
        ensure!(
            gas_balance >= gas_cost,
            "Native transfer gas object {} needs at least {} base units of Coin<{}>; only has {}",
            gas_object_ref.object_id,
            gas_cost,
            gas_coin,
            gas_balance
        );
        let gas_object_id = kanari_types::object::canonical_object_id(&gas_object_ref.object_id)
            .context("Native transfer gas object id is invalid")?;
        let transfer_object_id = kanari_types::object::canonical_object_id(coin_object_id)
            .context("Native transfer object id is invalid")?;
        if gas_object_id == transfer_object_id {
            let total_cost = amount
                .checked_add(gas_cost)
                .context("Native transfer amount + gas cost overflowed u64")?;
            ensure!(
                transfer_balance >= total_cost,
                "Native transfer coin {} must cover transfer amount {} plus gas {}",
                coin_object_id,
                amount,
                gas_cost
            );
        }

        let recipient_addr = KanariAddress::parse_to_account_address(recipient)?;

        // Create one recipient coin, like `0x2::pay::split_and_transfer`.
        // DeFi calls can reuse that coin as both a mutable input and the gas
        // coin, so recipient-side fan-out is unnecessary.
        let parts = Self::native_transfer_output_parts(amount);
        ensure!(
            !parts.is_empty() && parts.len() <= MAX_TRANSACTION_OBJECTS,
            "Native transfer outputs must stay within {MAX_TRANSACTION_OBJECTS} objects"
        );
        let coin_type = transfer_object.type_.clone();
        let template_data = transfer_object.data.clone();
        changeset.transfer(sender_addr, recipient_addr, amount);

        if transfer_balance == amount {
            // Reuse the original object id for the output so no coin is
            // destroyed; the change branch below uses a deterministic fresh id.
            let first_part = parts[0];
            let data = Self::native_coin_data_with_balance(
                coin_object_id,
                &template_data,
                first_part,
                &coin_type,
            )?;
            changeset.created_objects.push((
                coin_object_id.to_string(),
                CreatedObject {
                    owner: recipient_addr,
                    owner_kind: ObjectOwnerKind::AddressOwner(object_id_for_address(
                        &recipient_addr,
                    )),
                    uid: transfer_object.uid,
                    id: transfer_object.id,
                    type_: coin_type.clone(),
                    data,
                    version: transfer_object.version,
                },
            ));
            for (index, part) in parts.iter().enumerate().skip(1) {
                Self::push_new_native_transfer_output(
                    changeset,
                    tx,
                    (index - 1) as u32,
                    &template_data,
                    &coin_type,
                    recipient_addr,
                    *part,
                )?;
            }
        } else {
            // Sender keeps the original coin with the untransferred change;
            // the transferred amount becomes one fresh recipient coin object.
            let remaining = transfer_balance
                .checked_sub(amount)
                .context("Native transfer coin balance underflow after precheck")?;
            changeset.created_objects.push((
                coin_object_id.to_string(),
                CreatedObject {
                    owner: transfer_object.owner,
                    owner_kind: transfer_object.owner_kind,
                    uid: transfer_object.uid,
                    id: transfer_object.id,
                    type_: coin_type.clone(),
                    data: Self::native_coin_data_with_balance(
                        coin_object_id,
                        &template_data,
                        remaining,
                        &coin_type,
                    )?,
                    version: transfer_object.version,
                },
            ));
            for (index, part) in parts.iter().enumerate() {
                Self::push_new_native_transfer_output(
                    changeset,
                    tx,
                    index as u32,
                    &template_data,
                    &coin_type,
                    recipient_addr,
                    *part,
                )?;
            }
        }

        Ok(())
    }

    fn prefixed_sequence_key(prefix: &str, sequence: u64) -> Vec<u8> {
        format!("{prefix}/{sequence:020}").into_bytes()
    }

    fn checkpoint_transactions_key(sequence: u64) -> Vec<u8> {
        Self::prefixed_sequence_key(CHECKPOINT_TRANSACTIONS_KEY_PREFIX, sequence)
    }

    fn checkpoint_metadata_key(sequence: u64) -> Vec<u8> {
        Self::prefixed_sequence_key(CHECKPOINT_METADATA_KEY_PREFIX, sequence)
    }

    fn checkpoint_metadata_json_key(sequence: u64) -> Vec<u8> {
        Self::prefixed_sequence_key(CHECKPOINT_METADATA_JSON_KEY_PREFIX, sequence)
    }

    /// Storage key for the serialized blockchain metadata snapshot.
    pub(crate) fn blockchain_json_key() -> &'static [u8] {
        BLOCKCHAIN_JSON_KEY
    }

    /// Storage key for the pending checkpoint commit marker.
    pub(crate) fn pending_checkpoint_commit_key() -> &'static [u8] {
        PENDING_CHECKPOINT_COMMIT_KEY
    }

    fn prefixed_tx_key(prefix: &[u8], tx_hash: &[u8]) -> Vec<u8> {
        let mut key = prefix.to_vec();
        key.extend_from_slice(hex::encode(tx_hash).as_bytes());
        key
    }

    fn transaction_payload_key(tx_hash: &[u8]) -> Vec<u8> {
        Self::prefixed_tx_key(TX_PAYLOAD_KEY_PREFIX, tx_hash)
    }

    fn transaction_index_key(tx_hash: &[u8]) -> Vec<u8> {
        Self::prefixed_tx_key(TX_INDEX_KEY_PREFIX, tx_hash)
    }

    fn recent_transaction_hashes_key() -> &'static [u8] {
        RECENT_TRANSACTION_HASHES_KEY
    }

    fn history_pruned_through_key() -> &'static [u8] {
        HISTORY_PRUNED_THROUGH_KEY
    }

    fn history_persisted_through_key() -> &'static [u8] {
        HISTORY_PERSISTED_THROUGH_KEY
    }

    fn history_retention_checkpoints() -> Option<u64> {
        env_u64_positive_opt("KANARI_HISTORY_RETENTION_CHECKPOINTS")
    }

    /// Reads a boolean feature flag from the environment. Only the explicit
    /// truthy spellings count; anything else (including unset) is false.
    pub(crate) fn env_flag_enabled(var: &str) -> bool {
        env_flag(var)
    }

    fn persist_transaction_hash_index_enabled(store: &PersistentStore) -> bool {
        if std::env::var("KANARI_PERSIST_TX_HASH_INDEX").is_ok() {
            return env_flag("KANARI_PERSIST_TX_HASH_INDEX");
        }

        // Retention/pruning deletes checkpoint transaction payloads, so keep the
        // permanent hash index when pruning is configured. In-memory tests also
        // retain the old behavior. RocksDB production without pruning can use
        // checkpoint transaction batches plus the in-memory blockchain index on
        // restart, avoiding 1 write per transaction in the checkpoint critical path.
        Self::history_retention_checkpoints().is_some() || store.get_db().is_none()
    }

    fn persist_blockchain_json_snapshot_enabled(store: &PersistentStore) -> bool {
        if std::env::var("KANARI_PERSIST_BLOCKCHAIN_JSON").is_ok() {
            return env_flag("KANARI_PERSIST_BLOCKCHAIN_JSON");
        }

        // RocksDB production already persists per-checkpoint metadata and tx
        // batches. Rewriting the whole retained chain snapshot every checkpoint
        // duplicates large effect/object metadata on the hot path. In-memory
        // stores keep the full snapshot behavior for unit tests and embedding.
        store.get_db().is_none()
    }

    fn checkpoint_without_transactions(checkpoint: &Checkpoint) -> Checkpoint {
        let mut stripped = Checkpoint::new(
            checkpoint.sequence,
            checkpoint.vertices.clone(),
            Vec::new(),
            checkpoint.state_root.clone(),
            checkpoint.timestamp,
            checkpoint.prev_checkpoint_hash.clone(),
        )
        .with_transaction_effects(checkpoint.transaction_effects.clone())
        .with_object_changes(checkpoint.object_changes.clone())
        .with_object_graph_edges(checkpoint.object_graph_edges.clone());
        stripped.hash_version = checkpoint.hash_version;
        stripped
    }

    fn persist_checkpoint_transactions(
        store: &PersistentStore,
        checkpoint: &Checkpoint,
    ) -> Result<()> {
        let (updates, deletes) =
            Self::checkpoint_persistence_raw_changes(store, checkpoint, false)?;
        store
            .apply_raw_changes(&updates, &deletes)
            .context("Failed to persist checkpoint transaction metadata")?;
        Ok(())
    }

    /// Computes the raw key-value changes needed to persist a checkpoint.
    pub(crate) fn checkpoint_persistence_raw_changes(
        store: &PersistentStore,
        checkpoint: &Checkpoint,
        mark_history_persisted: bool,
    ) -> Result<(RawCheckpointUpdates, RawCheckpointDeletes)> {
        let mut updates = RawCheckpointUpdates::new();
        updates.push((
            Self::checkpoint_metadata_key(checkpoint.sequence),
            bcs::to_bytes(&Self::checkpoint_without_transactions(checkpoint))
                .context("Failed to encode checkpoint metadata")?,
        ));
        let deletes = vec![Self::checkpoint_metadata_json_key(checkpoint.sequence)];

        if checkpoint.transactions.is_empty() || checkpoint.sequence == 0 {
            if mark_history_persisted {
                updates.push((
                    Self::history_persisted_through_key().to_vec(),
                    bcs::to_bytes(&checkpoint.sequence)
                        .context("Failed to encode history persisted marker")?,
                ));
            }
            return Ok((updates, deletes));
        }

        let mut recent_hashes = Self::load_recent_transaction_hashes_for_update(store)?;
        let mut recent_set: HashSet<Vec<u8>> = recent_hashes.iter().cloned().collect();
        let persist_hash_index = Self::persist_transaction_hash_index_enabled(store);

        for tx in checkpoint.transactions.iter() {
            let tx_hash = tx.transaction_hash().to_vec();
            if persist_hash_index {
                updates.push((
                    Self::transaction_index_key(&tx_hash),
                    bcs::to_bytes(&PersistedTransactionLocation {
                        checkpoint_sequence: checkpoint.sequence,
                        state_root: checkpoint.state_root.clone(),
                    })
                    .context("Failed to encode transaction hash index")?,
                ));
            }

            if recent_set.insert(tx_hash.clone()) {
                recent_hashes.push(tx_hash);
            }
        }

        if recent_hashes.len() > MAX_PERSISTED_RECENT_TX_HASHES {
            let trim = recent_hashes.len() - MAX_PERSISTED_RECENT_TX_HASHES;
            recent_hashes.drain(0..trim);
        }
        updates.push((
            Self::recent_transaction_hashes_key().to_vec(),
            bcs::to_bytes(&recent_hashes).context("Failed to encode recent transaction index")?,
        ));

        updates.push((
            Self::checkpoint_transactions_key(checkpoint.sequence),
            bcs::to_bytes(&checkpoint.transactions)
                .context("Failed to encode checkpoint transaction payload")?,
        ));
        if mark_history_persisted {
            updates.push((
                Self::history_persisted_through_key().to_vec(),
                bcs::to_bytes(&checkpoint.sequence)
                    .context("Failed to encode history persisted marker")?,
            ));
        }

        Ok((updates, deletes))
    }

    fn load_recent_transaction_hashes_for_update(store: &PersistentStore) -> Result<Vec<Vec<u8>>> {
        store
            .load::<Vec<Vec<u8>>>(Self::recent_transaction_hashes_key())
            .context("Failed to load recent transaction index")?
            .map(|hashes| {
                hashes
                    .into_iter()
                    .map(|hash| {
                        anyhow::ensure!(
                            hash.len() == 32,
                            "Recent transaction index contains invalid hash length {}",
                            hash.len()
                        );
                        Ok(hash)
                    })
                    .collect::<Result<Vec<_>>>()
            })
            .transpose()
            .map(|hashes| hashes.unwrap_or_default())
    }

    fn load_checkpoint_metadata(store: &PersistentStore, sequence: u64) -> Option<Checkpoint> {
        if let Ok(Some(json)) = store.load::<Vec<u8>>(&Self::checkpoint_metadata_json_key(sequence))
        {
            match serde_json::from_slice::<Checkpoint>(&json) {
                Ok(checkpoint) => return Some(checkpoint),
                Err(error) => tracing::warn!(
                    checkpoint = sequence,
                    "Failed to decode JSON checkpoint metadata: {}",
                    error
                ),
            }
        }

        let key = Self::checkpoint_metadata_key(sequence);
        match store.load::<Checkpoint>(&key) {
            Ok(checkpoint) => checkpoint,
            Err(error) => {
                tracing::warn!(
                    checkpoint = sequence,
                    "Failed to decode checkpoint metadata: {}",
                    error
                );
                None
            }
        }
    }

    fn load_checkpoint_transactions(
        store: &PersistentStore,
        sequence: u64,
    ) -> Option<Arc<[SignedTransaction]>> {
        store
            .load(&Self::checkpoint_transactions_key(sequence))
            .map_err(|e| {
                tracing::warn!(
                    checkpoint = sequence,
                    "Failed to load checkpoint transaction payload: {}",
                    e
                );
                e
            })
            .ok()
            .flatten()
    }

    fn load_transaction_by_hash_from_index(
        store: &PersistentStore,
        tx_hash: &[u8],
    ) -> Option<(SignedTransaction, PersistedTransactionLocation)> {
        let location = store
            .load::<PersistedTransactionLocation>(&Self::transaction_index_key(tx_hash))
            .map_err(|e| {
                tracing::warn!(
                    tx_hash = %hex::encode(tx_hash),
                    "Failed to load transaction index: {}",
                    e
                );
                e
            })
            .ok()
            .flatten()?;
        let tx = store
            .load::<SignedTransaction>(&Self::transaction_payload_key(tx_hash))
            .map_err(|e| {
                tracing::warn!(
                    tx_hash = %hex::encode(tx_hash),
                    "Failed to load transaction payload: {}",
                    e
                );
                e
            })
            .ok()
            .flatten()
            .or_else(|| {
                Self::load_checkpoint_transactions(store, location.checkpoint_sequence).and_then(
                    |transactions| {
                        transactions.iter().find(|tx| tx.transaction_hash() == tx_hash).cloned()
                    },
                )
            })?;
        Some((tx, location))
    }

    fn persist_blockchain_snapshot_to_store(
        store: &PersistentStore,
        chain: &Blockchain,
    ) -> Result<()> {
        let persisted_through = store
            .load::<u64>(Self::history_persisted_through_key())?
            .map(|sequence| sequence.min(chain.height()));
        for checkpoint in chain.dag_checkpoints.iter().filter(|checkpoint| {
            persisted_through.is_none_or(|sequence| checkpoint.sequence > sequence)
        }) {
            Self::persist_checkpoint_transactions(store, checkpoint)?;
        }

        store.save(Self::history_persisted_through_key(), &chain.height())?;

        if Self::persist_blockchain_json_snapshot_enabled(store) {
            let mut slim = chain.clone();
            for checkpoint in &mut slim.dag_checkpoints {
                if !checkpoint.transactions.is_empty() {
                    *checkpoint = Self::checkpoint_without_transactions(checkpoint);
                }
            }
            let blockchain_json = serde_json::to_vec(&slim)
                .context("Failed to encode blockchain metadata as JSON")?;
            store
                .save(Self::blockchain_json_key(), &blockchain_json)
                .context("Failed to persist blockchain metadata")?;
        } else {
            store
                .delete(Self::blockchain_json_key())
                .context("Failed to clear stale blockchain JSON snapshot")?;
        }
        if let Some(retention) = Self::history_retention_checkpoints() {
            Self::prune_transaction_payloads(store, chain.height().saturating_sub(retention))?;
        }
        Ok(())
    }

    /// Delete old transaction payloads while retaining checkpoint metadata and
    /// transaction hash indexes. The retained hash index remains the permanent
    /// replay guard even when an archival node no longer serves the payload.
    fn prune_transaction_payloads(store: &PersistentStore, through: u64) -> Result<()> {
        if through == 0 {
            return Ok(());
        }
        let previous = store.load::<u64>(Self::history_pruned_through_key())?.unwrap_or(0);
        if through <= previous {
            return Ok(());
        }

        let mut pruned_hashes = HashSet::new();
        for sequence in previous.saturating_add(1)..=through {
            if let Some(transactions) = Self::load_checkpoint_transactions(store, sequence) {
                for tx in transactions.iter() {
                    let hash = tx.transaction_hash().to_vec();
                    store.delete(&Self::transaction_payload_key(&hash))?;
                    pruned_hashes.insert(hash);
                }
            }
            store.delete(&Self::checkpoint_transactions_key(sequence))?;
        }

        if !pruned_hashes.is_empty() {
            let recent = Self::load_recent_transaction_hashes_for_update(store)?
                .into_iter()
                .filter(|hash| !pruned_hashes.contains(hash))
                .collect::<Vec<_>>();
            store.save(Self::recent_transaction_hashes_key(), &recent)?;
        }
        store.save(Self::history_pruned_through_key(), &through)?;
        Ok(())
    }

    /// Persists the blockchain snapshot to the underlying store.
    pub(crate) fn persist_blockchain_snapshot(&self, chain: &Blockchain) -> Result<()> {
        let Some(store) = &self.persistent_store else {
            return Ok(());
        };
        Self::persist_blockchain_snapshot_to_store(store, chain)
    }

    fn hydrate_blockchain_transactions(store: &PersistentStore, chain: &mut Blockchain) {
        for checkpoint in &mut chain.dag_checkpoints {
            if !checkpoint.transactions.is_empty() || checkpoint.sequence == 0 {
                continue;
            }
            if let Some(transactions) =
                Self::load_checkpoint_transactions(store, checkpoint.sequence)
            {
                checkpoint.transactions = transactions;
            }
        }
    }

    /// Returns a committed transaction and its checkpoint info from history by hash.
    pub fn get_committed_transaction_from_history(
        &self,
        tx_hash: &[u8],
    ) -> Option<(SignedTransaction, u64, Vec<u8>)> {
        let store = self.persistent_store.as_ref()?;
        if let Some((tx, location)) = Self::load_transaction_by_hash_from_index(store, tx_hash) {
            return Some((tx, location.checkpoint_sequence, location.state_root));
        }

        let height = self.get_stats().height;

        for sequence in (1..=height).rev() {
            let Some(transactions) = Self::load_checkpoint_transactions(store, sequence) else {
                continue;
            };
            for tx in transactions.iter().rev() {
                if tx.transaction_hash() == tx_hash {
                    let state_root = Self::load_checkpoint_metadata(store, sequence)
                        .map(|checkpoint| checkpoint.state_root)
                        .unwrap_or_default();
                    return Some((tx.clone(), sequence, state_root));
                }
            }
        }

        let chain = self.blockchain_read();
        for checkpoint in chain.dag_checkpoints.iter().rev() {
            if checkpoint.sequence == 0 {
                break;
            }
            for tx in checkpoint.transactions.iter().rev() {
                if tx.transaction_hash() == tx_hash {
                    return Some((tx.clone(), checkpoint.sequence, checkpoint.state_root.clone()));
                }
            }
        }

        None
    }

    /// Returns the transaction effects for a committed transaction by hash.
    pub fn get_committed_transaction_effect_from_history(
        &self,
        tx_hash: &[u8],
    ) -> Option<kanari_types::transaction::TransactionEffects> {
        if let Some(store) = self.persistent_store.as_ref()
            && let Some((_, location)) = Self::load_transaction_by_hash_from_index(store, tx_hash)
            && let Some(transactions) =
                Self::load_checkpoint_transactions(store, location.checkpoint_sequence)
            && let Some(index) = transactions.iter().position(|tx| tx.transaction_hash() == tx_hash)
            && let Some(checkpoint) =
                Self::load_checkpoint_metadata(store, location.checkpoint_sequence)
            && let Some(effect) = checkpoint.transaction_effects.get(index)
        {
            return Some(effect.clone());
        }

        let chain = self.blockchain_read();
        chain
            .get_transaction_location_with_effect(tx_hash)
            .and_then(|(_, _, _, effect)| effect.cloned())
    }

    /// Checks whether a transaction has been committed, returning an error on index failure.
    /// Delegates to the batch form so both paths share identical fail-closed logic.
    /// Production call sites use the batch form; this single-hash entry point is
    /// retained for the integration test suite.
    #[allow(dead_code)]
    pub(crate) fn try_is_transaction_committed(&self, tx_hash: &[u8]) -> Result<bool> {
        Ok(self.try_are_transactions_committed(&[tx_hash.to_vec()])?[0])
    }

    /// Batch form of [`Self::try_is_transaction_committed`]. The blockchain read
    /// lock is acquired once for the whole batch instead of once per hash; the
    /// persistent index lookups use one `multi_get` with the same fail-closed
    /// error handling. Result order matches the input slice.
    pub(crate) fn try_are_transactions_committed(
        &self,
        tx_hashes: &[Vec<u8>],
    ) -> Result<Vec<bool>> {
        let in_memory = {
            let chain = self.blockchain_read();
            tx_hashes
                .par_iter()
                .map(|hash| chain.is_transaction_hash_executed(hash))
                .collect::<Vec<_>>()
        };
        let Some(store) = self.persistent_store.as_ref() else {
            return Ok(in_memory);
        };
        // Hashes already in the in-memory index need no disk lookup. Build one
        // ordered key list for the rest and issue a single RocksDB multi_get;
        // duplicate keys are kept so every input hash still has one result.
        let pending = in_memory
            .iter()
            .enumerate()
            .filter(|(_, found)| !**found)
            .map(|(index, _)| index)
            .collect::<Vec<_>>();
        let keys = pending
            .iter()
            .map(|index| Self::transaction_index_key(&tx_hashes[*index]))
            .collect::<Vec<_>>();
        let loaded = store.load_many::<PersistedTransactionLocation>(&keys);
        ensure!(
            loaded.len() == keys.len(),
            "Committed transaction index batch returned {} results for {} keys",
            loaded.len(),
            keys.len()
        );
        let mut committed = in_memory;
        for (index, result) in pending.into_iter().zip(loaded) {
            committed[index] = result
                .with_context(|| {
                    format!(
                        "Failed to load committed transaction index for {}",
                        hex::encode(&tx_hashes[index])
                    )
                })?
                .is_some();
        }
        Ok(committed)
    }

    /// Lists committed transactions from history, applying a predicate filter.
    ///
    /// `cursor_hash` resumes the newest-to-oldest walk after a known
    /// transaction: everything from the top down to and including the cursor
    /// is skipped, so a later page never repeats rows an earlier page already
    /// returned. When the cursor is absent from history the walk yields
    /// nothing instead of replaying from the top.
    pub fn list_committed_transactions_from_history<F>(
        &self,
        limit: usize,
        cursor_hash: Option<&[u8]>,
        mut matches: F,
    ) -> Vec<(SignedTransaction, u64, Vec<u8>)>
    where
        F: FnMut(&Transaction) -> bool,
    {
        let Some(store) = self.persistent_store.as_ref() else {
            return Vec::new();
        };
        // Callers pass large limits (e.g. usize::MAX when counting), so the
        // preallocation must stay bounded by real row counts.
        let mut results = Vec::with_capacity(limit.min(DEFAULT_MAX_SNAPSHOT_ENTRIES));
        let mut seen_hashes = HashSet::new();
        let mut cursor_passed = cursor_hash.is_none();

        if let Ok(Some(recent_hashes)) =
            store.load::<Vec<Vec<u8>>>(Self::recent_transaction_hashes_key())
        {
            for tx_hash in recent_hashes.iter().rev() {
                if results.len() >= limit {
                    break;
                }
                if !cursor_passed {
                    if cursor_hash == Some(tx_hash.as_slice()) {
                        cursor_passed = true;
                    }
                    // Record everything already walked (including the cursor
                    // itself) so the checkpoint phases below never replay a
                    // row once the flag flips.
                    seen_hashes.insert(tx_hash.clone());
                    continue;
                }
                let Some((tx, location)) =
                    Self::load_transaction_by_hash_from_index(store, tx_hash)
                else {
                    continue;
                };
                if !seen_hashes.insert(tx_hash.clone()) {
                    continue;
                }
                if matches(&tx.transaction) {
                    results.push((tx, location.checkpoint_sequence, location.state_root));
                }
            }
        }

        if results.len() >= limit {
            return results;
        }

        let height = self.get_stats().height;

        for sequence in (1..=height).rev() {
            if results.len() >= limit {
                break;
            }

            let Some(transactions) = Self::load_checkpoint_transactions(store, sequence) else {
                continue;
            };
            let state_root = Self::load_checkpoint_metadata(store, sequence)
                .map(|checkpoint| checkpoint.state_root)
                .unwrap_or_default();

            for tx in transactions.iter().rev() {
                if results.len() >= limit {
                    break;
                }
                if !cursor_passed {
                    if cursor_hash == Some(tx.transaction_hash()) {
                        cursor_passed = true;
                    }
                    seen_hashes.insert(tx.transaction_hash().to_vec());
                    continue;
                }
                if !seen_hashes.insert(tx.transaction_hash().to_vec()) {
                    continue;
                }
                if matches(&tx.transaction) {
                    results.push((tx.clone(), sequence, state_root.clone()));
                }
            }
        }

        if results.len() < limit {
            let chain = self.blockchain_read();
            for checkpoint in chain.dag_checkpoints.iter().rev() {
                if checkpoint.sequence == 0 || results.len() >= limit {
                    break;
                }

                for tx in checkpoint.transactions.iter().rev() {
                    if results.len() >= limit {
                        break;
                    }

                    let tx_hash = tx.transaction_hash().to_vec();
                    if !cursor_passed {
                        if cursor_hash == Some(tx_hash.as_slice()) {
                            cursor_passed = true;
                        }
                        seen_hashes.insert(tx_hash);
                        continue;
                    }
                    if !seen_hashes.insert(tx_hash) {
                        continue;
                    }

                    if matches(&tx.transaction) {
                        results.push((
                            tx.clone(),
                            checkpoint.sequence,
                            checkpoint.state_root.clone(),
                        ));
                    }
                }
            }
        }

        results
    }

    /// Acquires a read lock on the blockchain state.
    pub fn state_read(&self) -> RwLockReadGuard<'_, StateManager> {
        self.state.read().unwrap_or_else(|poisoned| {
            error!("State lock poisoned while reading runtime state; recovering...");
            poisoned.into_inner()
        })
    }

    /// Acquires a read lock on the blockchain metadata/checkpoints.
    pub fn blockchain_read(&self) -> RwLockReadGuard<'_, crate::blockchain::Blockchain> {
        self.blockchain_read_with_context("reading chain state")
    }

    /// Acquires a read lock on the blockchain metadata/checkpoints with context for poison recovery logs.
    pub fn blockchain_read_with_context(
        &self,
        context: &str,
    ) -> RwLockReadGuard<'_, crate::blockchain::Blockchain> {
        self.blockchain.read().unwrap_or_else(|poisoned| {
            error!("Blockchain lock poisoned in {context}; recovering...");
            poisoned.into_inner()
        })
    }

    /// Acquires a write lock on the blockchain metadata/checkpoints.
    pub fn blockchain_write(&self) -> RwLockWriteGuard<'_, crate::blockchain::Blockchain> {
        self.blockchain.write().unwrap_or_else(|poisoned| {
            error!("Blockchain lock poisoned while writing chain state; recovering...");
            poisoned.into_inner()
        })
    }

    /// Acquires a write lock on the blockchain state.
    pub fn state_write(&self) -> RwLockWriteGuard<'_, StateManager> {
        self.state.write().unwrap_or_else(|poisoned| {
            error!("State lock poisoned while writing runtime state; recovering...");
            poisoned.into_inner()
        })
    }

    /// Acquires a read lock on the mempool state.
    pub(crate) fn mempool_read(&self) -> RwLockReadGuard<'_, MempoolState> {
        self.mempool.read().unwrap_or_else(|poisoned| {
            error!("Mempool lock poisoned while reading pending state; recovering...");
            poisoned.into_inner()
        })
    }

    /// Acquires a write lock on the mempool state.
    pub(crate) fn mempool_write(&self) -> RwLockWriteGuard<'_, MempoolState> {
        self.mempool.write().unwrap_or_else(|poisoned| {
            error!("Mempool lock poisoned while writing pending state; recovering...");
            poisoned.into_inner()
        })
    }

    /// Finds a pending transaction in the mempool by its hash.
    pub fn find_pending_transaction(
        &self,
        transaction_hash: &[u8],
    ) -> Option<PendingTransactionRecord> {
        self.mempool_read()
            .pending_txs
            .iter()
            .find(|record| record.signed_tx.transaction_hash() == transaction_hash)
            .cloned()
    }

    /// Filters pending transaction records by a predicate, returning up to `limit` matches.
    /// Returns the newest `limit` pending transactions matching `predicate`,
    /// optionally resuming after `cursor_hash`.
    ///
    /// The second element reports whether the cursor was passed, and rows are
    /// then strictly after it. Cursor detection runs before the predicate so
    /// the cursor row is found even if the filter would reject it. When the
    /// cursor is still pending the scan skips down to it; when it has already
    /// committed, the whole pool is newer than it, so nothing is returned and
    /// the flag stays `false`.
    pub fn filter_pending_transaction_records<F>(
        &self,
        limit: usize,
        cursor_hash: Option<&[u8]>,
        mut predicate: F,
    ) -> (Vec<PendingTransactionRecord>, bool)
    where
        F: FnMut(&PendingTransactionRecord) -> bool,
    {
        let mut cursor_passed = cursor_hash.is_none();
        let mut results = Vec::with_capacity(limit.min(MAX_QUERY_RESULTS));
        let mempool = self.mempool_read();
        for record in mempool.pending_txs.iter().rev() {
            if results.len() >= limit {
                break;
            }
            if !cursor_passed {
                if cursor_hash == Some(record.signed_tx.transaction_hash()) {
                    cursor_passed = true;
                }
                continue;
            }
            if predicate(record) {
                results.push(record.clone());
            }
        }
        (results, cursor_passed)
    }

    /// Returns a snapshot of all pending signed transactions in the mempool.
    pub fn pending_transactions_snapshot(&self) -> Vec<SignedTransaction> {
        self.pending_signed_transactions()
    }

    fn pending_signed_transactions(&self) -> Vec<SignedTransaction> {
        self.mempool_read().pending_txs.iter().map(|record| record.signed_tx.clone()).collect()
    }

    /// Selects a conflict-free subset of transactions for parallel execution.
    pub(crate) fn select_conflict_free_transactions(
        transactions: Vec<SignedTransaction>,
    ) -> Vec<SignedTransaction> {
        let mut selected = Vec::with_capacity(transactions.len());
        let mut reserved_keys = HashSet::new();

        for signed_tx in transactions {
            let mut conflict_keys = signed_tx.transaction.get_conflict_keys();
            conflict_keys.sort();
            conflict_keys.dedup();

            if conflict_keys.iter().any(|conflict_key| reserved_keys.contains(conflict_key)) {
                continue;
            }

            reserved_keys.extend(conflict_keys);
            selected.push(signed_tx);
        }

        debug_assert!(
            {
                let mut check_keys = HashSet::new();
                let mut ok = true;
                for tx in &selected {
                    let mut keys = tx.transaction.get_conflict_keys();
                    keys.sort();
                    keys.dedup();
                    for k in &keys {
                        if !check_keys.insert(k.clone()) {
                            ok = false;
                        }
                    }
                }
                ok
            },
            "select_conflict_free_transactions produced duplicate conflict keys"
        );

        selected
    }

    fn transaction_lane_rank(tx: &SignedTransaction) -> u8 {
        let object_inputs = tx.transaction.object_inputs();
        if object_inputs
            .iter()
            .any(|input| matches!(input.owner, Some(ObjectOwnerKind::Shared { .. })))
        {
            return 2;
        }
        if object_inputs.is_empty() {
            return 0;
        }
        1
    }

    /// Derives the congestion access key used to throttle transactions per hot object.
    pub(crate) fn congestion_access_key(tx: &Transaction) -> String {
        tx.congestion_access_key()
    }

    fn dag_hot_object_tx_cap() -> usize {
        env_usize_positive(
            "KANARI_DAG_HOT_OBJECT_TX_CAP",
            DEFAULT_MAX_DAG_VERTEX_TXS_PER_HOT_OBJECT,
        )
    }

    fn pending_sort_key(tx: &SignedTransaction) -> (u8, String, String, Vec<u8>) {
        (
            Self::transaction_lane_rank(tx),
            tx.transaction.primary_access_key(),
            tx.transaction.sender_address().to_string(),
            tx.transaction_hash().to_vec(),
        )
    }

    fn dag_lane_aware_selection_enabled() -> bool {
        env_flag_default_true("KANARI_DAG_LANE_AWARE")
    }

    fn owned_fast_checkpoint_tx_cap() -> usize {
        env_usize_positive(
            "KANARI_OWNED_FAST_CHECKPOINT_MAX_TXS",
            DEFAULT_MAX_OWNED_FAST_CHECKPOINT_TRANSACTIONS,
        )
    }

    fn owned_fastpath_audit_interval() -> Option<u64> {
        // Default periodic strict audit for owned-fastpath checkpoints.
        env_u64_interval(
            "KANARI_OWNED_FASTPATH_AUDIT_INTERVAL",
            DEFAULT_OWNED_FASTPATH_AUDIT_INTERVAL,
        )
    }

    fn owned_fastpath_smt_audit_enabled() -> bool {
        Self::env_flag_enabled("KANARI_OWNED_FASTPATH_AUDIT_SMT")
    }

    fn is_owned_fast_path_eligible(tx: &SignedTransaction) -> bool {
        !tx.transaction.has_shared_object_input()
    }

    /// Returns conflict-free owned-fast-path transactions suitable for single-authority checkpoints.
    ///
    /// Sorting and conflict keys were derived once when the transaction was
    /// admitted, so selection only clones the transactions that are actually
    /// selected instead of re-deriving metadata for every pending tx.
    pub fn pending_owned_fast_path_transactions_snapshot(&self) -> Vec<SignedTransaction> {
        struct DecoratedPendingTx<'a> {
            primary_access_key: &'a str,
            sender_address: &'a str,
            tx_hash: &'a [u8],
            conflict_keys: &'a [String],
            record_index: usize,
        }

        let mempool = self.mempool_read();
        let mut decorated = mempool
            .pending_txs
            .iter()
            .enumerate()
            .filter(|(_, record)| Self::is_owned_fast_path_eligible(&record.signed_tx))
            .map(|(record_index, record)| DecoratedPendingTx {
                primary_access_key: &record.primary_access_key,
                sender_address: &record.sender_address,
                tx_hash: &record.tx_hash,
                conflict_keys: &record.conflict_keys,
                record_index,
            })
            .collect::<Vec<_>>();
        if decorated.is_empty() {
            return Vec::new();
        }

        decorated.sort_by(|a, b| {
            a.primary_access_key
                .cmp(b.primary_access_key)
                .then_with(|| a.sender_address.cmp(b.sender_address))
                .then_with(|| a.tx_hash.cmp(b.tx_hash))
        });

        let cap = Self::owned_fast_checkpoint_tx_cap();
        let mut reserved_keys: HashSet<&str> = HashSet::new();
        let mut selected = Vec::with_capacity(decorated.len().min(cap));
        for candidate in decorated {
            if candidate.conflict_keys.iter().any(|key| reserved_keys.contains(key.as_str())) {
                continue;
            }
            reserved_keys.extend(candidate.conflict_keys.iter().map(String::as_str));
            selected.push(mempool.pending_txs[candidate.record_index].signed_tx.clone());
            if selected.len() >= cap {
                break;
            }
        }
        selected
    }

    /// Returns conflict-free transactions with byte and hot-object caps for DAG production.
    pub fn pending_conflict_free_transactions_snapshot(&self) -> Vec<SignedTransaction> {
        let mut transactions = self.pending_signed_transactions();
        if transactions.is_empty() {
            return Vec::new();
        }
        if Self::dag_lane_aware_selection_enabled() {
            let mut keyed: Vec<(_, SignedTransaction)> =
                transactions.into_iter().map(|tx| (Self::pending_sort_key(&tx), tx)).collect();
            keyed.sort_by(|a, b| a.0.cmp(&b.0));
            transactions = keyed.into_iter().map(|(_, tx)| tx).collect();
        } else {
            transactions.sort_by(|a, b| {
                a.transaction
                    .primary_access_key()
                    .cmp(&b.transaction.primary_access_key())
                    .then_with(|| {
                        a.transaction.sender_address().cmp(b.transaction.sender_address())
                    })
                    .then_with(|| a.transaction_hash().cmp(b.transaction_hash()))
            });
        }
        let selected = Self::select_conflict_free_transactions(transactions);
        let hot_object_tx_cap = Self::dag_hot_object_tx_cap();
        let mut hot_object_counts = AHashMap::<String, usize>::new();
        let mut total_bytes = 0usize;
        let mut ready = Vec::with_capacity(selected.len().min(MAX_DAG_VERTEX_TRANSACTIONS));
        for signed_tx in selected {
            if ready.len() >= MAX_DAG_VERTEX_TRANSACTIONS {
                break;
            }
            let primary_access_key = signed_tx.transaction.primary_access_key();
            if hot_object_counts.get(&primary_access_key).copied().unwrap_or(0) >= hot_object_tx_cap
            {
                continue;
            }
            let Ok(size) = bcs::serialized_size(&signed_tx) else {
                break;
            };
            let Some(next_total) = total_bytes.checked_add(size) else {
                break;
            };
            if next_total > MAX_DAG_VERTEX_TRANSACTION_BYTES {
                break;
            }
            total_bytes = next_total;
            *hot_object_counts.entry(primary_access_key).or_insert(0) += 1;
            ready.push(signed_tx);
        }
        ready
    }

    /// Returns the current number of pending transactions in the mempool.
    pub fn pending_transaction_len(&self) -> usize {
        self.mempool_read().pending_txs.len()
    }

    /// Record the highest peer height observed by sync.
    pub fn set_observed_network_height(&self, height: u64) {
        let mut current = self.observed_network_height.load(Ordering::Relaxed);
        while height > current {
            match self.observed_network_height.compare_exchange_weak(
                current,
                height,
                Ordering::Relaxed,
                Ordering::Relaxed,
            ) {
                Ok(_) => break,
                Err(next) => current = next,
            }
        }
    }

    /// Highest peer height observed by sync.
    pub fn observed_network_height(&self) -> u64 {
        self.observed_network_height.load(Ordering::Relaxed)
    }

    fn sync_admission_lag_threshold() -> u64 {
        env_u64_positive("KANARI_SYNC_ADMISSION_LAG", DEFAULT_SYNC_ADMISSION_LAG)
    }

    /// True when this node is far enough behind observed peers that accepting
    /// new local txs would likely stall on missing DAG/quorum evidence.
    /// This is an admission gate only; checkpoint/DAG sync paths are unaffected.
    pub fn is_far_behind_observed_network(&self) -> bool {
        let observed = self.observed_network_height();
        if observed == 0 {
            return false;
        }
        let local = match self.blockchain.read() {
            Ok(chain) => chain.height(),
            Err(poisoned) => {
                log::error!("Blockchain lock poisoned in sync admission check, recovering...");
                poisoned.into_inner().height()
            }
        };
        let lag = Self::sync_admission_lag_threshold();
        observed > local.saturating_add(lag)
    }

    fn resolve_account_objects(
        &self,
        state: &StateManager,
        owner_addr: &AccountAddress,
    ) -> Result<Vec<ObjectInfo>> {
        let mut unique_ids = state
            .get_owned_objects(owner_addr)
            .with_context(|| format!("Failed to load owned-object index for {owner_addr:#x}"))?;
        unique_ids.sort();
        unique_ids.dedup();

        let mut coins = Vec::new();
        let mut others = Vec::new();

        for id in unique_ids {
            let obj = state
                .get_object(&id)
                .with_context(|| format!("Failed to load indexed object {id}"))?
                .ok_or_else(|| {
                    anyhow::anyhow!("Owned-object index references missing object {id}")
                })?;
            let coin_amount = if CoinModule::is_coin_object_type(&obj.type_) {
                CoinModule::read_balance(&obj.data)
            } else {
                None
            };
            let info = Self::object_info_from_created_object(id.clone(), obj);

            if let Some(amount) = coin_amount
                && amount > 0
            {
                coins.push((amount, info));
                continue;
            }
            others.push(info);
        }

        coins.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.id.cmp(&b.1.id)));
        others.sort_by(|a, b| a.id.cmp(&b.id));
        Ok(coins.into_iter().map(|(_, info)| info).chain(others).collect())
    }

    #[cfg(test)]
    fn execute_tx_waves_parallel(
        &self,
        transactions: Vec<SignedTransaction>,
        state_arc: &Arc<RwLock<StateManager>>,
        timestamp: Option<u64>,
        persist_objects: bool,
        strict_mode: bool,
    ) -> Result<(usize, usize)> {
        let (executed, failed, _) = self.execute_tx_waves_parallel_inner(
            transactions,
            state_arc,
            timestamp,
            persist_objects,
            strict_mode,
            strict_mode,
        )?;
        Ok((executed, failed))
    }

    /// Executes transactions in deterministic parallel waves and returns their effects.
    pub(crate) fn execute_tx_waves_deterministic_parallel_with_effects(
        &self,
        transactions: Vec<SignedTransaction>,
        state_arc: &Arc<RwLock<StateManager>>,
        timestamp: Option<u64>,
        persist_objects: bool,
    ) -> Result<(usize, usize, Vec<TransactionEffects>)> {
        self.execute_tx_waves_parallel_inner(
            transactions,
            state_arc,
            timestamp,
            persist_objects,
            false,
            false,
        )
    }

    /// Transaction-level owned-conflict validation. Owned-fastpath snapshots
    /// were already filtered and key-disjoint when selected, so re-deriving the
    /// same keys here would only repeat work. Other callers get the full check.
    fn owned_conflict_keys_are_disjoint(
        transactions: &[SignedTransaction],
        selection_already_validated: bool,
    ) -> bool {
        if selection_already_validated {
            return true;
        }
        if transactions.iter().any(|tx| !Self::is_owned_fast_path_eligible(tx)) {
            return false;
        }

        let mut reserved_keys =
            ahash::AHashSet::with_capacity(transactions.len().saturating_mul(4));
        transactions.iter().all(|signed_tx| {
            let mut conflict_keys = signed_tx.transaction.get_conflict_keys();
            conflict_keys.sort();
            conflict_keys.dedup();
            !conflict_keys.is_empty()
                && conflict_keys.into_iter().all(|key| reserved_keys.insert(key))
        })
    }

    /// Narrow shape handled by the native burn/transfer fast apply. Anything
    /// outside this shape still uses the generic owned-object apply below; it
    /// does not by itself require serial execution.
    fn is_native_owned_fast_apply_shape(changesets: &[ChangeSet]) -> bool {
        changesets.iter().all(|changeset| {
            changeset.success
                && changeset.events.is_empty()
                // Cap objects carry authority. Their creation must go through
                // the generic object apply so index, version and access-fence
                // updates cannot be skipped by the native fast path.
                && !changeset.created_objects.iter().any(|(_, object)| {
                    CoinModule::treasury_cap_token_type(&object.type_).is_some()
                        || CollectionModule::is_nft_cap_type(&object.type_)
                })
                && changeset.shared_inputs.is_empty()
                && changeset.immutable_inputs.is_empty()
                && changeset.deleted_objects.is_empty()
                && changeset.added_dynamic_fields.is_empty()
                && changeset.removed_dynamic_fields.is_empty()
                && changeset.move_writes.is_empty()
                && changeset.resolver_reads.is_empty()
        })
    }

    /// Narrow shape handled by the owned `0x2::pay::split_and_transfer` fast
    /// apply. The runtime path still revalidates every object before writing,
    /// so anything outside this shape falls back to the generic apply.
    fn is_owned_pay_split_fast_apply_shape(changesets: &[ChangeSet]) -> bool {
        changesets.iter().all(|changeset| {
            changeset.success
                && changeset.events.is_empty()
                && changeset.shared_inputs.is_empty()
                && changeset.immutable_inputs.is_empty()
                && changeset.deleted_objects.is_empty()
                && changeset.explicit_object_changes.len() == changeset.created_objects.len()
                && changeset.added_dynamic_fields.is_empty()
                && changeset.removed_dynamic_fields.is_empty()
                && changeset.move_writes.is_empty()
                && changeset.created_objects.len() == 3
                && changeset.gas_fee_coins.len() == 1
                && changeset.gas_object_refs.len() == 1
                && changeset.input_objects.len() == 1
                && changeset.input_objects[0].mutable
                && changeset.gas_payment.is_some()
                && CoinModule::normalize_token_type(changeset.gas_coin_type()) == GAS_COIN
        })
    }

    /// Exact conservative conflict check over precomputed change manifests.
    fn access_sets_conflict(access_sets: &[StateAccessSet]) -> bool {
        let mut reserved_reads = BTreeSet::new();
        let mut reserved_writes = BTreeSet::new();
        for access in access_sets {
            let conflict = access
                .writes
                .iter()
                .any(|key| reserved_reads.contains(key) || reserved_writes.contains(key))
                || access.reads.iter().any(|key| reserved_writes.contains(key));
            if conflict {
                return true;
            }
            reserved_reads.extend(access.reads.iter().cloned());
            reserved_writes.extend(access.writes.iter().cloned());
        }
        false
    }

    fn dependency_apply_batch_cap() -> usize {
        // Keep the default above the current owned-fastpath checkpoint cap.
        // Splitting a purely disjoint owned-object workload too eagerly can
        // force repeated state-index and balance derivation passes. The
        // scheduler still cuts a new batch on real dependencies, and ops can
        // lower this cap explicitly for memory-bound workloads. The cap only
        // controls local batch boundaries: batches are applied sequentially in
        // canonical index order, so it cannot change roots or tx ordering.
        env_usize_positive("KANARI_DEPENDENCY_APPLY_BATCH_CAP", DEFAULT_DEPENDENCY_APPLY_BATCH_CAP)
            .max(DEFAULT_MAX_OWNED_FAST_CHECKPOINT_TRANSACTIONS)
    }

    fn dependency_apply_scheduler_enabled() -> bool {
        env_flag_default_true("KANARI_DEPENDENCY_APPLY_SCHEDULER")
    }

    fn extend_access_set(target: &mut StateAccessSet, source: &StateAccessSet) {
        target.reads.extend(source.reads.iter().cloned());
        target.writes.extend(source.writes.iter().cloned());
    }

    fn schedule_dependency_aware_apply_batches(
        changesets: &[ChangeSet],
        precomputed_access_sets: Option<&[StateAccessSet]>,
    ) -> Vec<Vec<usize>> {
        if changesets.is_empty() {
            return Vec::new();
        }
        if !Self::dependency_apply_scheduler_enabled() {
            return vec![(0..changesets.len()).collect()];
        }

        let batch_cap = Self::dependency_apply_batch_cap();
        let mut batches = Vec::new();
        let mut current = Vec::with_capacity(batch_cap.min(changesets.len()));
        let mut current_access = StateAccessSet::default();

        // Reuse manifests already derived for conflict validation on the owned
        // fast path; other callers derive the whole batch once, with the shared
        // dynamic-field fence already propagated.
        let computed_sets;
        let access_sets = match precomputed_access_sets {
            Some(sets) => sets,
            None => {
                computed_sets =
                    kanari_move_runtime_v2::changeset::deterministic_access_sets(changesets.iter());
                &computed_sets
            }
        };

        for (index, _) in changesets.iter().enumerate() {
            let access = &access_sets[index];
            let batch_full = current.len() >= batch_cap;
            let has_dependency = !current.is_empty() && access.conflicts_with(&current_access);
            if !current.is_empty() && (batch_full || has_dependency) {
                batches.push(std::mem::take(&mut current));
                current_access = StateAccessSet::default();
            }

            Self::extend_access_set(&mut current_access, access);
            current.push(index);
        }

        if !current.is_empty() {
            batches.push(current);
        }
        batches
    }

    fn apply_changeset_batch_without_supply_validation(
        state: &mut StateManager,
        changesets: &mut [ChangeSet],
        indices: &[usize],
    ) -> Result<()> {
        let profile = Self::env_flag_enabled("KANARI_DEPENDENCY_APPLY_PROFILE");
        let started_at = std::time::Instant::now();
        match indices {
            [] => Ok(()),
            [index] => {
                state.apply_changeset_without_supply_validation_with_audit(&mut changesets[*index])
            }
            _ => {
                // Keep access-version deltas per changeset. Coalescing them into
                // one huge BTreeMap/overlay blob looked cheaper on paper but
                // measured ~0.7s slower per 10k owned-object changesets.
                state.begin_index_batch();
                let result: Result<()> = (|| {
                    for index in indices {
                        state.apply_changeset_without_supply_validation_with_audit(
                            &mut changesets[*index],
                        )?;
                    }
                    Ok(())
                })();
                state.finish_index_batch()?;
                result?;
                let applied_at = std::time::Instant::now();
                if profile {
                    eprintln!(
                        "dependency apply batch profile: txs={} apply={:.6}s total={:.6}s",
                        indices.len(),
                        applied_at.duration_since(started_at).as_secs_f64(),
                        applied_at.duration_since(started_at).as_secs_f64(),
                    );
                }
                Ok(())
            }
        }
    }

    fn apply_dependency_aware_changesets_without_supply_validation(
        state: &mut StateManager,
        changesets: &mut [ChangeSet],
        precomputed_access_sets: Option<&[StateAccessSet]>,
    ) -> Result<(usize, usize)> {
        let profile = Self::env_flag_enabled("KANARI_DEPENDENCY_APPLY_PROFILE");
        let started_at = std::time::Instant::now();
        let batches =
            Self::schedule_dependency_aware_apply_batches(changesets, precomputed_access_sets);
        let scheduled_at = std::time::Instant::now();
        let batch_count = batches.len();
        for batch in &batches {
            Self::apply_changeset_batch_without_supply_validation(state, changesets, batch)?;
        }
        let applied_at = std::time::Instant::now();
        if profile {
            eprintln!(
                "dependency apply profile: changesets={} batches={} schedule={:.6}s apply_batches={:.6}s total={:.6}s",
                changesets.len(),
                batch_count,
                scheduled_at.duration_since(started_at).as_secs_f64(),
                applied_at.duration_since(scheduled_at).as_secs_f64(),
                applied_at.duration_since(started_at).as_secs_f64(),
            );
        }
        Ok((batch_count, changesets.len()))
    }

    fn apply_single_changeset_batch_without_supply_validation(
        state: &mut StateManager,
        changesets: &mut [ChangeSet],
    ) -> Result<(usize, usize)> {
        let indices = (0..changesets.len()).collect::<Vec<_>>();
        Self::apply_changeset_batch_without_supply_validation(state, changesets, &indices)?;
        Ok((usize::from(!changesets.is_empty()), changesets.len()))
    }

    /// Executes conflict-free transactions in parallel with supply validation.
    pub(crate) fn execute_conflict_free_transactions_parallel_with_effects(
        &self,
        transactions: &[SignedTransaction],
        state_arc: &Arc<RwLock<StateManager>>,
        timestamp: Option<u64>,
        persist_objects: bool,
        selection_already_validated: bool,
    ) -> Result<(usize, usize, Vec<TransactionEffects>)> {
        let profile = Self::env_flag_enabled("KANARI_CONFLICT_FREE_EXECUTOR_PROFILE");
        let started_at = std::time::Instant::now();
        if transactions.is_empty() {
            return Ok((0, 0, Vec::new()));
        }
        let (access_epoch, state_overlay) = {
            let state = state_arc.read().unwrap_or_else(|poisoned| {
                error!("State lock poisoned while snapshotting execution overlay; recovering...");
                poisoned.into_inner()
            });
            (state.access_epoch(), (!state.overlay.is_empty()).then(|| state.overlay.clone()))
        };
        let results = transactions
            .par_iter()
            .enumerate()
            .map(|(i, signed_tx)| {
                let runtime = &self.runtime_pool[i % self.runtime_pool.len()];
                self.execute_transaction_with_runtime_overlay(
                    &signed_tx.transaction,
                    signed_tx.transaction_hash(),
                    runtime,
                    state_arc,
                    false,
                    timestamp,
                    persist_objects,
                    state_overlay.clone(),
                )
            })
            .collect::<Vec<_>>();
        let executed_at = std::time::Instant::now();

        if results.iter().any(Result::is_err) {
            return self.execute_tx_waves_deterministic_parallel_with_effects(
                transactions.to_vec(),
                state_arc,
                timestamp,
                persist_objects,
            );
        }

        let mut changesets = results
            .into_iter()
            .collect::<Result<Vec<_>>>()
            .context("Failed to collect conflict-free execution results")?;
        let conflict_keys_ok = transactions.len() == changesets.len()
            && Self::owned_conflict_keys_are_disjoint(transactions, selection_already_validated);
        let native_fast_apply =
            conflict_keys_ok && Self::is_native_owned_fast_apply_shape(&changesets);
        let pay_split_fast_apply =
            conflict_keys_ok && Self::is_owned_pay_split_fast_apply_shape(&changesets);
        let structured_fast_apply = native_fast_apply || pay_split_fast_apply;

        // Structured owned batches have dedicated apply paths and do not need
        // change manifests. Every other owned-object shape still stays on the
        // parallel path: derive its manifest once, require it to be
        // conflict-free, and hand the same manifest to the apply scheduler.
        let access_sets = if structured_fast_apply {
            None
        } else {
            if !conflict_keys_ok || changesets.iter().any(|cs| !cs.shared_inputs.is_empty()) {
                return self.execute_tx_waves_deterministic_parallel_with_effects(
                    transactions.to_vec(),
                    state_arc,
                    timestamp,
                    persist_objects,
                );
            }
            let sets =
                kanari_move_runtime_v2::changeset::deterministic_access_sets(changesets.iter());
            if Self::access_sets_conflict(&sets) {
                return self.execute_tx_waves_deterministic_parallel_with_effects(
                    transactions.to_vec(),
                    state_arc,
                    timestamp,
                    persist_objects,
                );
            }
            Some(sets)
        };
        let access_checked_at = std::time::Instant::now();

        let apply_started_at = std::time::Instant::now();
        let mut candidate = {
            let state_read = state_arc.read().unwrap_or_else(|poisoned| {
                error!("State lock poisoned while snapshotting conflict-free batch; recovering...");
                poisoned.into_inner()
            });
            if state_read.access_epoch() != access_epoch {
                return self.execute_tx_waves_deterministic_parallel_with_effects(
                    transactions.to_vec(),
                    state_arc,
                    timestamp,
                    persist_objects,
                );
            }
            state_read.clone()
        };
        let candidate_cloned_at = std::time::Instant::now();
        let apply_result = if native_fast_apply {
            match candidate.try_apply_owned_native_burn_batch_without_supply_validation(&changesets)
            {
                Ok(true) => Ok((usize::from(!changesets.is_empty()), changesets.len())),
                Ok(false) => Self::apply_single_changeset_batch_without_supply_validation(
                    &mut candidate,
                    &mut changesets,
                ),
                Err(error) => Err(error),
            }
        } else if pay_split_fast_apply {
            match candidate.try_apply_owned_pay_split_batch_without_supply_validation(&changesets) {
                Ok(true) => Ok((usize::from(!changesets.is_empty()), changesets.len())),
                Ok(false) => Self::apply_single_changeset_batch_without_supply_validation(
                    &mut candidate,
                    &mut changesets,
                ),
                Err(error) => Err(error),
            }
        } else {
            Self::apply_dependency_aware_changesets_without_supply_validation(
                &mut candidate,
                &mut changesets,
                access_sets.as_deref(),
            )
        };
        let merged_applied_at = std::time::Instant::now();
        let apply_batches = apply_result.as_ref().map(|(batches, _)| *batches).unwrap_or(0);
        // `prepare_checkpoint_state_inner` owns the strict supply boundary: it
        // validates the exact candidate after this executor returns and before
        // the state is committed. Applying the same full object inventory scan
        // here would make every checkpoint validate twice, so neither scan is
        // removed from the boundary — the duplicate one is.
        let validate_result = if structured_fast_apply {
            let validate_owned_fastpath =
                Self::env_flag_enabled("KANARI_VALIDATE_OWNED_FASTPATH_SUPPLY");
            if validate_owned_fastpath {
                apply_result.map(|_| ()).and_then(|_| candidate.validate_no_lost_tokens_cached())
            } else {
                apply_result.map(|_| ())
            }
        } else {
            apply_result.map(|_| ())
        };
        let validated_at = std::time::Instant::now();
        if validate_result.is_err() {
            return self.execute_tx_waves_deterministic_parallel_with_effects(
                transactions.to_vec(),
                state_arc,
                timestamp,
                persist_objects,
            );
        }
        let mut state_write = state_arc.write().unwrap_or_else(|poisoned| {
            error!("State lock poisoned while applying conflict-free batch; recovering...");
            poisoned.into_inner()
        });
        if state_write.access_epoch() != access_epoch {
            drop(state_write);
            return self.execute_tx_waves_deterministic_parallel_with_effects(
                transactions.to_vec(),
                state_arc,
                timestamp,
                persist_objects,
            );
        }
        *state_write = candidate;
        drop(state_write);
        let applied_at = std::time::Instant::now();

        let changeset_count = changesets.len();
        // Effects are independent per transaction. Build them in parallel but
        // collect by input index so checkpoint ordering stays deterministic.
        let executed_and_effects = changesets
            .into_par_iter()
            .enumerate()
            .map(|(index, changeset)| {
                let signed_tx = &transactions[index];
                let executed = changeset.success;
                (executed, changeset.effects(signed_tx.transaction.gas_payment()))
            })
            .collect::<Vec<_>>();
        let mut executed = 0usize;
        let mut effects = Vec::with_capacity(executed_and_effects.len());
        for (success, effect) in executed_and_effects {
            if success {
                executed += 1;
            }
            effects.push(effect);
        }
        let failed = changeset_count.saturating_sub(executed);
        let effects_at = std::time::Instant::now();
        if profile {
            eprintln!(
                "conflict-free executor profile: txs={} apply_batches={} execute_parallel={:.6}s access={:.6}s clone_state={:.6}s apply={:.6}s validate={:.6}s effects={:.6}s total={:.6}s",
                transactions.len(),
                apply_batches,
                executed_at.duration_since(started_at).as_secs_f64(),
                access_checked_at.duration_since(executed_at).as_secs_f64(),
                candidate_cloned_at.duration_since(apply_started_at).as_secs_f64(),
                merged_applied_at.duration_since(candidate_cloned_at).as_secs_f64(),
                validated_at.duration_since(merged_applied_at).as_secs_f64(),
                effects_at.duration_since(applied_at).as_secs_f64(),
                effects_at.duration_since(started_at).as_secs_f64(),
            );
        }
        Ok((executed, failed, effects))
    }

    fn execute_tx_waves_parallel_inner(
        &self,
        transactions: Vec<SignedTransaction>,
        state_arc: &Arc<RwLock<StateManager>>,
        timestamp: Option<u64>,
        persist_objects: bool,
        serial_execution: bool,
        fail_hard: bool,
    ) -> Result<(usize, usize, Vec<TransactionEffects>)> {
        let profile = Self::env_flag_enabled("KANARI_EXECUTION_WAVES_PROFILE");
        let execution_started_at = std::time::Instant::now();
        let mut executed_count = 0;
        let mut failed_count = 0;
        let mut transaction_effects = Vec::with_capacity(transactions.len());
        let has_module_publish = transactions.iter().any(|tx| {
            matches!(
                tx.transaction,
                Transaction::PublishModule { .. }
                    | Transaction::PublishPackage { .. }
                    | Transaction::UpgradeModule { .. }
                    | Transaction::UpgradePackage { .. }
            )
        });
        if serial_execution
            || has_module_publish
            || kanari_move_runtime_v2::TransactionScheduler::requires_serial_execution()
        {
            if has_module_publish {
                self.runtime_pool[0].reload_vm_cache()?;
            }

            let mut executed_count = 0;
            let mut failed_count = 0;
            for signed_tx in transactions {
                let persist_runtime_state = persist_objects;
                let changeset = self.execute_transaction_with_runtime_internal(
                    &signed_tx.transaction,
                    signed_tx.transaction_hash(),
                    &self.runtime_pool[0],
                    state_arc,
                    false,
                    timestamp,
                    persist_runtime_state,
                );

                let changeset = match changeset {
                    Ok(changeset) => changeset,
                    Err(error) if fail_hard => {
                        return Err(error).with_context(|| {
                            format!(
                                "Execution failed for tx {} (sender={})",
                                hex::encode(signed_tx.transaction_hash()),
                                signed_tx.transaction.sender_address()
                            )
                        });
                    }
                    Err(error) => {
                        log::warn!("Serial execution failed: {error}");
                        let failed = self.failed_changeset_for_error(
                            &signed_tx.transaction,
                            state_arc,
                            &error,
                        )?;
                        let mut state_write = state_arc.write().unwrap_or_else(|poisoned| {
                            error!("State lock poisoned while applying deterministic failure changeset; recovering...");
                            poisoned.into_inner()
                        });
                        if let Err(apply_error) = state_write.apply_changeset(&failed) {
                            return Err(apply_error)
                                .context("Failed to apply deterministic failure gas changeset");
                        } else {
                            transaction_effects
                                .push(failed.effects(signed_tx.transaction.gas_payment()));
                        }
                        failed_count += 1;
                        continue;
                    }
                };

                let mut state_write = match state_arc.write() {
                    Ok(guard) => guard,
                    Err(poisoned) => {
                        log::error!("State lock poisoned during strict execution, recovering...");
                        poisoned.into_inner()
                    }
                };

                match state_write.apply_changeset(&changeset) {
                    Ok(()) => {
                        transaction_effects
                            .push(changeset.effects(signed_tx.transaction.gas_payment()));
                        executed_count += 1;
                    }
                    Err(error) if fail_hard => {
                        return Err(error).with_context(|| {
                            format!(
                                "Execution failed for tx {} (sender={}): Failed to apply changeset",
                                hex::encode(signed_tx.transaction_hash()),
                                signed_tx.transaction.sender_address()
                            )
                        });
                    }
                    Err(error) => {
                        return Err(error).context("Failed to apply serial transaction changeset");
                    }
                }
            }

            return Ok((executed_count, failed_count, transaction_effects));
        }

        let waves = kanari_move_runtime_v2::TransactionScheduler::schedule(transactions);
        let wave_count = waves.len();
        let mut speculative_committed_waves = 0usize;
        let mut speculative_committed_txs = 0usize;
        let mut serial_retry_txs = 0usize;
        let mut retry_execution_error_txs = 0usize;
        let mut retry_conflict_txs = 0usize;
        let mut retry_epoch_txs = 0usize;
        let mut retry_apply_txs = 0usize;
        let mut retry_supply_txs = 0usize;
        let mut result_secs = 0.0f64;
        let mut conflict_secs = 0.0f64;
        let mut apply_secs = 0.0f64;
        let mut effects_secs = 0.0f64;

        if has_module_publish {
            // Keep speculative publish execution deterministic across authorities.
            // PublishModule depends on VM/module cache state more heavily than regular
            // user transactions, so we reset the shared cache and execute on one
            // runtime in a fixed serial order for DAG production / validation.
            self.runtime_pool[0].reload_vm_cache()?;
        }

        for wave in waves {
            let wave_started_at = std::time::Instant::now();
            let (access_epoch, wave_overlay) = match state_arc.read() {
                Ok(state) => (
                    state.access_epoch(),
                    (!state.overlay.is_empty()).then(|| state.overlay.clone()),
                ),
                Err(poisoned) => {
                    let state = poisoned.into_inner();
                    (
                        state.access_epoch(),
                        (!state.overlay.is_empty()).then(|| state.overlay.clone()),
                    )
                }
            };
            let results: Vec<Result<ChangeSet>> = if has_module_publish {
                wave.iter()
                    .map(|signed_tx| {
                        self.execute_transaction_with_runtime_overlay(
                            &signed_tx.transaction,
                            signed_tx.transaction_hash(),
                            &self.runtime_pool[0],
                            state_arc,
                            false,
                            timestamp,
                            false,
                            wave_overlay.clone(),
                        )
                    })
                    .collect()
            } else {
                wave.par_iter()
                    .enumerate()
                    .map(|(i, signed_tx)| {
                        let runtime = &self.runtime_pool[i % self.runtime_pool.len()];
                        self.execute_transaction_with_runtime_overlay(
                            &signed_tx.transaction,
                            signed_tx.transaction_hash(),
                            runtime,
                            state_arc,
                            false,
                            timestamp,
                            false,
                            wave_overlay.clone(),
                        )
                    })
                    .collect()
            };
            let results_at = std::time::Instant::now();
            result_secs += results_at.duration_since(wave_started_at).as_secs_f64();

            let ok_changesets =
                results.iter().filter_map(|result| result.as_ref().ok()).collect::<Vec<_>>();
            let access_sets =
                kanari_move_runtime_v2::changeset::deterministic_access_sets(ok_changesets);
            let mut retry_reason = results.iter().any(Result::is_err).then_some("execution_error");
            let mut retry_serial = retry_reason.is_some();
            for i in 0..access_sets.len() {
                let left = &access_sets[i];
                let conflicts = access_sets[..i].iter().any(|right| left.conflicts_with(right));
                if conflicts {
                    retry_reason.get_or_insert("intra_wave_conflict");
                    retry_serial = true;
                    break;
                }
            }
            let conflicts_at = std::time::Instant::now();
            conflict_secs += conflicts_at.duration_since(results_at).as_secs_f64();
            let mut committed_wave_changesets: Option<Vec<ChangeSet>> = None;

            if !retry_serial {
                let mut state_write = match state_arc.write() {
                    Ok(guard) => guard,
                    Err(poisoned) => poisoned.into_inner(),
                };
                if state_write.access_epoch() != access_epoch {
                    retry_reason = Some("epoch_changed");
                    retry_serial = true;
                }

                if !retry_serial {
                    // Apply the conflict-free wave to a candidate through deterministic
                    // dependency-aware batches. The live state changes exactly once, so
                    // a partial wave is never observable, while large owned-object waves
                    // avoid constructing one giant ChangeSet clone.
                    let mut candidate = state_write.clone();
                    let mut wave_changesets = Vec::with_capacity(results.len());
                    for result in results.iter() {
                        let Ok(cs) = result else {
                            log::warn!(
                                "Speculative wave had an unexpected failed result; retrying serially"
                            );
                            retry_reason = Some("execution_error");
                            retry_serial = true;
                            break;
                        };
                        wave_changesets.push(cs.clone());
                    }
                    if !retry_serial
                        && let Err(error) =
                            Self::apply_dependency_aware_changesets_without_supply_validation(
                                &mut candidate,
                                &mut wave_changesets,
                                None,
                            )
                            .map(|_| ())
                    {
                        log::warn!("Speculative wave apply rejected; retrying serially: {error}");
                        retry_reason = Some("apply_rejected");
                        retry_serial = true;
                    }
                    if !retry_serial {
                        if let Err(error) = candidate.validate_supply_invariants() {
                            log::warn!(
                                "Speculative wave supply validation rejected; retrying serially: {error}"
                            );
                            retry_reason = Some("supply_rejected");
                            retry_serial = true;
                        } else {
                            *state_write = candidate;
                            // State application may append runtime audit events
                            // to the changesets. Preserve the enriched copies
                            // for the effects emitted below.
                            committed_wave_changesets = Some(wave_changesets);
                        }
                    }
                }
            }
            let applied_at = std::time::Instant::now();
            apply_secs += applied_at.duration_since(conflicts_at).as_secs_f64();

            if !retry_serial {
                speculative_committed_waves += 1;
                speculative_committed_txs += wave.len();
                let committed = committed_wave_changesets.as_ref().ok_or_else(|| {
                    anyhow::anyhow!(
                        "Speculative wave committed without retained changesets; internal invariant violated"
                    )
                })?;
                for (index, (signed_tx, result)) in wave.iter().zip(&results).enumerate() {
                    result.as_ref().map_err(|error| {
                        anyhow::anyhow!(
                            "Speculative wave committed with an unexpected failed result: {error}"
                        )
                    })?;
                    let enriched = &committed[index];
                    transaction_effects.push(enriched.effects(signed_tx.transaction.gas_payment()));
                    executed_count += 1;
                }
                effects_secs += std::time::Instant::now().duration_since(applied_at).as_secs_f64();
                continue;
            }

            // Any incomplete trace, execution error, version change, or intra-wave
            // conflict discards the entire speculative wave and replays canonical order.
            serial_retry_txs += wave.len();
            match retry_reason.unwrap_or("unknown") {
                "execution_error" => retry_execution_error_txs += wave.len(),
                "intra_wave_conflict" => retry_conflict_txs += wave.len(),
                "epoch_changed" => retry_epoch_txs += wave.len(),
                "apply_rejected" => retry_apply_txs += wave.len(),
                "supply_rejected" => retry_supply_txs += wave.len(),
                _ => {}
            }
            for signed_tx in &wave {
                let result = self.execute_transaction_with_runtime_internal(
                    &signed_tx.transaction,
                    signed_tx.transaction_hash(),
                    &self.runtime_pool[0],
                    state_arc,
                    false,
                    timestamp,
                    persist_objects,
                );
                let cs = match result {
                    Ok(cs) => cs,
                    Err(error) if fail_hard => {
                        return Err(error).with_context(|| {
                            format!(
                                "Serial retry failed for tx {}",
                                hex::encode(signed_tx.transaction_hash())
                            )
                        });
                    }
                    Err(error) => {
                        let failed = self.failed_changeset_for_error(
                            &signed_tx.transaction,
                            state_arc,
                            &error,
                        )?;
                        let mut state_write = state_arc.write().unwrap_or_else(|poisoned| {
                            error!("State lock poisoned while applying deterministic failure changeset; recovering...");
                            poisoned.into_inner()
                        });
                        if let Err(apply_error) = state_write.apply_changeset(&failed) {
                            return Err(apply_error)
                                .context("Failed to apply deterministic failure gas changeset");
                        } else {
                            transaction_effects
                                .push(failed.effects(signed_tx.transaction.gas_payment()));
                        }
                        failed_count += 1;
                        continue;
                    }
                };
                let mut state_write = match state_arc.write() {
                    Ok(guard) => guard,
                    Err(poisoned) => poisoned.into_inner(),
                };
                match state_write.apply_changeset(&cs) {
                    Ok(()) => {
                        transaction_effects.push(cs.effects(signed_tx.transaction.gas_payment()));
                        executed_count += 1;
                    }
                    Err(error) if fail_hard => {
                        return Err(error).with_context(|| {
                            format!(
                                "Serial retry apply failed for tx {}",
                                hex::encode(signed_tx.transaction_hash())
                            )
                        });
                    }
                    Err(error) => {
                        return Err(error).context("Failed to apply serial retry changeset");
                    }
                }
            }
        }

        if wave_count > 0 {
            log::info!(
                "[parallel execution] waves={} speculative_committed_waves={} speculative_txs={} serial_retry_txs={} retry_execution_error_txs={} retry_conflict_txs={} retry_epoch_txs={} retry_apply_txs={} retry_supply_txs={} executed={} failed={}",
                wave_count,
                speculative_committed_waves,
                speculative_committed_txs,
                serial_retry_txs,
                retry_execution_error_txs,
                retry_conflict_txs,
                retry_epoch_txs,
                retry_apply_txs,
                retry_supply_txs,
                executed_count,
                failed_count
            );
        }
        if profile {
            let total_secs = execution_started_at.elapsed().as_secs_f64();
            eprintln!(
                "execution waves profile: waves={} txs={} results={:.6}s conflicts={:.6}s apply_validate={:.6}s effects={:.6}s total={:.6}s speculative_txs={} serial_retry_txs={}",
                wave_count,
                executed_count + failed_count,
                result_secs,
                conflict_secs,
                apply_secs,
                effects_secs,
                total_secs,
                speculative_committed_txs,
                serial_retry_txs,
            );
        }

        Ok((executed_count, failed_count, transaction_effects))
    }

    /// Build the canonical failure result for errors that happen before the VM
    /// can return a `ChangeSet` (for example a stale object reference). Such a
    /// transaction is still ordered by Mysticeti and must pay its deterministic
    /// admission/base gas; otherwise an attacker can commit unlimited signed,
    /// guaranteed-to-fail transactions at zero cost.
    fn failed_changeset_for_error(
        &self,
        tx: &Transaction,
        state_arc: &Arc<RwLock<StateManager>>,
        error: &anyhow::Error,
    ) -> Result<ChangeSet> {
        let sender_addr = KanariAddress::parse_to_account_address(tx.sender_address())?;
        let gas_op = match tx {
            Transaction::PublishModule { module_bytes, .. }
            | Transaction::UpgradeModule { module_bytes, .. } => {
                GasOperation::PublishModule { module_size: module_bytes.len() }
            }
            Transaction::PublishPackage { modules, .. }
            | Transaction::UpgradePackage { modules, .. } => GasOperation::PublishModule {
                module_size: modules.iter().map(|module| module.module_bytes.len()).sum(),
            },
            Transaction::ExecuteFunction { .. } => {
                if tx.native_call().is_some() {
                    GasOperation::Transfer
                } else {
                    GasOperation::ExecuteFunction { complexity: 1 }
                }
            }
        };
        let base_units = gas_op.gas_units().min(tx.gas_limit());
        let gas_coin = Self::tx_gas_coin_type(tx);
        let requested_cost = base_units
            .checked_mul(Self::gas_unit_price_for_coin(tx.gas_price(), &gas_coin))
            .context("Failed to calculate failure gas cost")?;

        let (balance, object_cap) = {
            let state = state_arc.read().unwrap_or_else(|poisoned| {
                error!("State lock poisoned while computing failed-tx gas; recovering...");
                poisoned.into_inner()
            });
            let wallet = state.resolve_owner_token_balance(sender_addr, &gas_coin).unwrap_or(0);
            // Non-native fees settle at the gas-object level, so a failed
            // transaction must never credit the DAO more than the designated
            // object can actually debit (otherwise fees mint from thin air).
            let cap = if gas_coin == GAS_COIN {
                u64::MAX
            } else {
                Self::gas_payment_object_balance(&state, tx, &gas_coin)
            };
            (wallet, cap)
        };
        // Only typed stale-object-reference errors are concurrency artifacts
        // (zero gas, retryable); all other errors charge the sender.
        let (gas_cost, error_message) = if is_object_race(error) {
            (0, format!("{error} (object changed concurrently; retry with fresh object refs)"))
        } else {
            (requested_cost.min(balance).min(object_cap), error.to_string())
        };
        let mut changeset = ChangeSet::new();
        changeset.set_transaction_context(tx.object_inputs(), tx.gas_payment());
        changeset.mark_failed(error_message);
        Self::apply_gas_and_sequence(
            &mut changeset,
            sender_addr,
            gas_cost,
            base_units,
            &gas_coin,
            tx.hash().as_slice(),
        )?;
        let state = state_arc.read().unwrap_or_else(|poisoned| {
            error!("State lock poisoned while annotating failed-tx effects; recovering...");
            poisoned.into_inner()
        });
        Self::annotate_changeset_object_effects(&state, &mut changeset)?;
        Ok(changeset)
    }

    /// Verifies whether a computed state root matches the checkpoint's root.
    pub(crate) fn checkpoint_root_matches(
        &self,
        checkpoint_sequence: u64,
        computed_root: &[u8],
        checkpoint_root: &[u8],
    ) -> Result<bool> {
        if computed_root == checkpoint_root {
            return Ok(true);
        }

        if Self::strict_checkpoint_roots_required() {
            anyhow::bail!(
                "Checkpoint #{} state root mismatch: strict verification failed",
                checkpoint_sequence
            );
        }

        Ok(false)
    }

    fn apply_gas_and_sequence(
        changeset: &mut ChangeSet,
        _sender: AccountAddress,
        gas_cost: u64,
        gas_used: u64,
        gas_coin: &str,
        tx_hash: &[u8],
    ) -> Result<()> {
        // Every fee is a real DAO-owned `Coin<T>` object. The state layer only
        // reads that object to debit the declared gas coin; there is no fee
        // amount, recipient or settlement-coin metadata on the changeset.
        if gas_cost > 0 {
            let dao_addr = AccountAddress::from_hex_literal(KanariAddress::DAO_ADDRESS)?;
            changeset.add_gas_fee_coin_object(dao_addr, gas_coin, gas_cost, tx_hash);
        }
        changeset.set_gas_used(gas_used);
        Ok(())
    }

    /// Reject malformed payloads at admission so they cannot occupy a mempool
    /// lane or later become zero-gas failed checkpoint effects.
    pub(crate) fn validate_transaction_admission_shape(&self, tx: &Transaction) -> Result<()> {
        self.validate_transaction_admission_shape_with_size(tx, bcs::serialized_size(tx)?)
    }

    pub(crate) fn validate_transaction_admission_shape_with_size(
        &self,
        tx: &Transaction,
        serialized_tx_bytes: usize,
    ) -> Result<()> {
        self.validate_transaction_admission_shape_inner(tx, serialized_tx_bytes, None)
    }

    /// Admission-batch variant: the caller parsed this sender once for the whole
    /// batch. Only the sender-address parse is skipped; every other check and
    /// error message is identical to the shared implementation.
    pub(crate) fn validate_transaction_admission_shape_with_parsed_sender(
        &self,
        tx: &Transaction,
        serialized_tx_bytes: usize,
        sender_address_valid: bool,
    ) -> Result<()> {
        self.validate_transaction_admission_shape_inner(
            tx,
            serialized_tx_bytes,
            Some(sender_address_valid),
        )
    }

    fn validate_transaction_admission_shape_inner(
        &self,
        tx: &Transaction,
        serialized_tx_bytes: usize,
        sender_address_valid: Option<bool>,
    ) -> Result<()> {
        ensure!(
            serialized_tx_bytes <= MAX_TRANSACTION_BYTES,
            "Transaction exceeds {} byte admission limit",
            MAX_TRANSACTION_BYTES
        );
        let object_count = tx.object_inputs_ref().len()
            + tx.gas_payment_ref().map(|payment| payment.payment_objects.len()).unwrap_or(0);
        ensure!(
            object_count <= MAX_TRANSACTION_OBJECTS,
            "Transaction references {} objects, exceeding maximum {}",
            object_count,
            MAX_TRANSACTION_OBJECTS
        );
        // Object ids must canonicalize: storage and access tracking key by
        // the canonical full form, so a non-hex id can never resolve.
        // Rejecting at admission keeps every downstream canonicalization
        // infallible on execution paths.
        for input in tx.object_inputs_ref() {
            ensure!(
                kanari_types::object::canonical_object_id(&input.object_ref.object_id).is_some(),
                "Object input id {} is not a valid hex object address",
                input.object_ref.object_id
            );
        }
        if let Some(payment) = tx.gas_payment_ref() {
            for payment_object in &payment.payment_objects {
                ensure!(
                    kanari_types::object::canonical_object_id(&payment_object.object_id).is_some(),
                    "Gas payment object id {} is not a valid hex object address",
                    payment_object.object_id
                );
            }
            // The executor settles against the protocol-fixed table, so a
            // wallet-pinned price version newer or stale relative to it must
            // never reach the mempool. `None` is treated as the current fixed
            // version for transactions without an explicit version.
            let table = kanari_types::gas_market::GasPriceTable::protocol();
            if let Err(error) = table.check_version(payment.price_version) {
                anyhow::bail!("Invalid gas price version: {error}");
            }
        }
        ensure!(
            tx.gas_limit() <= MAX_TRANSACTION_GAS_LIMIT,
            "Transaction gas limit {} exceeds protocol maximum {}",
            tx.gas_limit(),
            MAX_TRANSACTION_GAS_LIMIT
        );
        let gas_coin = Self::tx_gas_coin_type(tx);
        ensure!(
            Self::is_supported_gas_coin_type(&gas_coin),
            "Unsupported gas coin type: {gas_coin}"
        );
        // Backend fast-path transfers/burns must move a non-zero amount,
        // mirroring the Move coin module's EZERO_AMOUNT rule. Zero-amount
        // requests are client bugs, never valid state transitions.
        if let Some(native_call) = tx.native_call() {
            let amount = match native_call {
                kanari_types::transaction::NativeCall::Transfer { amount, .. }
                | kanari_types::transaction::NativeCall::Burn { amount } => amount,
            };
            ensure!(amount > 0, "Native transfer/burn amount must be non-zero");
        }
        match sender_address_valid {
            None => {
                KanariAddress::parse_to_account_address(tx.sender_address())
                    .context("Invalid transaction sender address")?;
            }
            Some(true) => {}
            Some(false) => anyhow::bail!("Invalid transaction sender address"),
        }

        if let Transaction::ExecuteFunction { module, type_args, .. } = tx {
            let mut parts = module.split("::");
            let address = parts.next().filter(|part| !part.is_empty()).ok_or_else(|| {
                anyhow::anyhow!("Invalid module format. Expected: address::module")
            })?;
            let module_name = parts.next().filter(|part| !part.is_empty()).ok_or_else(|| {
                anyhow::anyhow!("Invalid module format. Expected: address::module")
            })?;
            anyhow::ensure!(
                parts.next().is_none(),
                "Invalid module format. Expected: address::module"
            );
            KanariAddress::parse_to_account_address(address)
                .context("Invalid entry-function module address")?;
            move_core_types::identifier::Identifier::new(module_name)
                .context("Invalid entry-function module name")?;
            for type_arg in type_args {
                parse_type_tag(type_arg).ok_or_else(|| anyhow::anyhow!("Invalid type argument"))?;
            }
        }
        ensure!(tx.gas_limit() > 0, "Transaction gas limit must be non-zero");
        ensure!(
            gas_price_is_valid(tx.gas_price()),
            "Transaction gas price {} is not valid for the active gas model ({}); minimum is 1 Mist",
            tx.gas_price(),
            kanari_types::gas::GAS_MODEL,
        );
        Ok(())
    }

    fn execute_transaction_with_runtime(
        &self,
        tx: &Transaction,
        runtime: &kanari_move_runtime_v2::move_runtime::MoveRuntime,
        state_arc: &Arc<RwLock<StateManager>>,
        timestamp: Option<u64>,
    ) -> Result<ChangeSet> {
        let tx_hash = tx.hash();
        self.execute_transaction_with_runtime_internal(
            tx,
            tx_hash.as_slice(),
            runtime,
            state_arc,
            true,
            timestamp,
            false,
        )
    }

    /// Executes a transaction using the provided runtime, returning the resulting changeset.
    pub(crate) fn execute_transaction_with_runtime_internal(
        &self,
        tx: &Transaction,
        tx_hash: &[u8],
        runtime: &kanari_move_runtime_v2::move_runtime::MoveRuntime,
        state_arc: &Arc<RwLock<StateManager>>,
        _validate_sequence: bool,
        timestamp: Option<u64>,
        persist_runtime_state: bool,
    ) -> Result<ChangeSet> {
        let state_overlay = {
            let state = match state_arc.read() {
                Ok(guard) => guard,
                Err(poisoned) => poisoned.into_inner(),
            };
            (!state.overlay.is_empty()).then(|| state.overlay.clone())
        };
        self.execute_transaction_with_runtime_overlay(
            tx,
            tx_hash,
            runtime,
            state_arc,
            _validate_sequence,
            timestamp,
            persist_runtime_state,
            state_overlay,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn execute_transaction_with_runtime_overlay(
        &self,
        tx: &Transaction,
        tx_hash: &[u8],
        runtime: &kanari_move_runtime_v2::move_runtime::MoveRuntime,
        state_arc: &Arc<RwLock<StateManager>>,
        _validate_sequence: bool,
        timestamp: Option<u64>,
        persist_runtime_state: bool,
        state_overlay: Option<kanari_move_runtime_v2::StateOverlay>,
    ) -> Result<ChangeSet> {
        let sender_addr = KanariAddress::parse_to_account_address(tx.sender_address())?;
        let gas_coin = Self::tx_gas_coin_type(tx);
        let unit_price = Self::gas_unit_price_for_coin(tx.gas_price(), &gas_coin);
        let mut gas_meter = GasMeter::new(tx.gas_limit(), unit_price);
        let mut changeset = ChangeSet::new();
        let mut execution_overlay = state_overlay.clone();
        let mut reserved_gas: Option<(String, u64)> = None;

        let native_call = tx.native_call();

        let gas_op = match tx {
            Transaction::PublishModule { module_bytes, .. }
            | Transaction::UpgradeModule { module_bytes, .. } => {
                GasOperation::PublishModule { module_size: module_bytes.len() }
            }
            Transaction::PublishPackage { modules, .. }
            | Transaction::UpgradePackage { modules, .. } => GasOperation::PublishModule {
                module_size: modules.iter().map(|module| module.module_bytes.len()).sum(),
            },
            Transaction::ExecuteFunction { .. } => {
                if native_call.is_some() {
                    GasOperation::Transfer
                } else {
                    GasOperation::ExecuteFunction { complexity: 1 }
                }
            }
        };

        gas_meter.consume(gas_op.gas_units())?;
        let base_gas_cost = gas_meter.total_cost();
        let max_gas_cost = tx
            .gas_limit()
            .checked_mul(unit_price)
            .context("Transaction maximum gas cost overflow")?;

        let state = match state_arc.read() {
            Ok(guard) => guard,
            Err(poisoned) => {
                log::error!("State arc lock poisoned in pre-execution checks, recovering...");
                poisoned.into_inner()
            }
        };
        Self::validate_transaction_object_access(&state, tx, sender_addr)?;
        changeset.set_transaction_context(
            Self::resolve_shared_inputs_at_execution(&state, tx)?,
            tx.gas_payment(),
        );

        // Generic Move calls may use one supported `Coin<T>` as both gas and a
        // mutable input (Sui's gas coin). Reserve the maximum charge in an
        // execution-only overlay so Move cannot spend the gas budget.
        if native_call.is_none()
            && max_gas_cost > 0
            && let Some(canonical_gas_id) = Self::gas_coin_move_input_id(tx, &gas_coin, &state)?
        {
            execution_overlay = Some(Self::overlay_with_reserved_gas(
                execution_overlay,
                &state,
                &gas_coin,
                &canonical_gas_id,
                max_gas_cost,
            )?);
            reserved_gas = Some((canonical_gas_id, max_gas_cost));
        }

        if max_gas_cost > 0 {
            // Explicit gas payment objects are the canonical source for this
            // transaction. When they already cover the maximum charge, skip the
            // owner-wide balance walk (which re-reads every Coin owned by the
            // sender for every transaction). If they cannot cover it, fall back
            // to the previous owner-wide check so acceptance semantics stay the
            // same for wallets that spread funds across owned objects.
            let payment_object_balance = Self::gas_payment_object_balance(&state, tx, &gas_coin);
            let balance = if payment_object_balance >= max_gas_cost {
                payment_object_balance
            } else {
                state.resolve_owner_token_balance(sender_addr, &gas_coin).unwrap_or(0)
            };
            if balance < max_gas_cost {
                let msg = format!(
                    "Insufficient balance for maximum gas: need {}, have {}",
                    max_gas_cost, balance
                );
                changeset.mark_failed(msg);
                Self::apply_gas_and_sequence(
                    &mut changeset,
                    sender_addr,
                    base_gas_cost.min(balance),
                    gas_meter.gas_used,
                    &gas_coin,
                    tx_hash,
                )?;
                Self::annotate_changeset_object_effects(&state, &mut changeset)?;
                return Ok(changeset);
            }
            // Non-native fees settle at the gas-object level: the designated
            // payment objects must cover the maximum, otherwise apply would
            // fail the whole checkpoint instead of failing just this tx.
            if gas_coin != GAS_COIN && payment_object_balance < max_gas_cost {
                let msg = format!(
                    "Insufficient gas object balance for maximum gas: need {}, have {}",
                    max_gas_cost, payment_object_balance
                );
                changeset.mark_failed(msg);
                Self::apply_gas_and_sequence(
                    &mut changeset,
                    sender_addr,
                    base_gas_cost.min(payment_object_balance),
                    gas_meter.gas_used,
                    &gas_coin,
                    tx_hash,
                )?;
                Self::annotate_changeset_object_effects(&state, &mut changeset)?;
                return Ok(changeset);
            }
        }

        match tx {
            Transaction::PublishModule { sender, module_bytes, .. } => {
                match runtime.publish_module_with_context_and_persistence(
                    module_bytes.clone(),
                    KanariAddress::parse_to_account_address(sender)?,
                    Some((tx.gas_limit(), unit_price)),
                    timestamp,
                    Some(tx.hash()),
                    persist_runtime_state,
                ) {
                    Ok(move_cs) => changeset.merge(move_cs),
                    Err(e) => {
                        changeset.mark_failed(format!("Publish failed: {}", e));
                    }
                }
            }
            Transaction::UpgradeModule { sender, module_bytes, .. } => {
                match runtime.upgrade_module_with_context_and_persistence(
                    module_bytes.clone(),
                    KanariAddress::parse_to_account_address(sender)?,
                    Some((tx.gas_limit(), unit_price)),
                    timestamp,
                    Some(tx.hash()),
                    persist_runtime_state,
                ) {
                    Ok(move_cs) => changeset.merge(move_cs),
                    Err(e) => {
                        changeset.mark_failed(format!("Upgrade failed: {}", e));
                    }
                }
            }
            Transaction::PublishPackage { sender, modules, .. } => {
                let package_modules = modules
                    .iter()
                    .map(|module| (module.module_name.clone(), module.module_bytes.clone()))
                    .collect();
                match runtime.publish_package_with_context_and_persistence(
                    package_modules,
                    KanariAddress::parse_to_account_address(sender)?,
                    Some((tx.gas_limit(), unit_price)),
                    timestamp,
                    Some(tx.hash()),
                    persist_runtime_state,
                ) {
                    Ok(move_cs) => changeset.merge(move_cs),
                    Err(e) => {
                        changeset.mark_failed(format!("Publish package failed: {}", e));
                    }
                }
            }
            Transaction::UpgradePackage { sender, modules, .. } => {
                let package_modules = modules
                    .iter()
                    .map(|module| (module.module_name.clone(), module.module_bytes.clone()))
                    .collect();
                match runtime.upgrade_package_with_context_and_persistence(
                    package_modules,
                    KanariAddress::parse_to_account_address(sender)?,
                    Some((tx.gas_limit(), unit_price)),
                    timestamp,
                    Some(tx.hash()),
                    persist_runtime_state,
                ) {
                    Ok(move_cs) => changeset.merge(move_cs),
                    Err(e) => {
                        changeset.mark_failed(format!("Upgrade package failed: {}", e));
                    }
                }
            }

            Transaction::ExecuteFunction { module, function, type_args, args, .. } => {
                if let Some(kanari_types::transaction::NativeCall::Transfer {
                    coin_object_id,
                    recipient,
                    amount,
                }) = native_call.clone()
                {
                    match Self::execute_backend_native_transfer(
                        &state,
                        tx,
                        sender_addr,
                        &coin_object_id,
                        &recipient,
                        amount,
                        base_gas_cost,
                        &mut changeset,
                    ) {
                        Ok(()) => {}
                        Err(e) => {
                            changeset.mark_failed(format!("Execution failed: {}", e));
                        }
                    }
                    Self::apply_gas_and_sequence(
                        &mut changeset,
                        sender_addr,
                        base_gas_cost,
                        gas_meter.gas_used,
                        &gas_coin,
                        tx_hash,
                    )?;
                    Self::annotate_changeset_object_effects(&state, &mut changeset)?;
                    return Ok(changeset);
                }

                if let Some(kanari_types::transaction::NativeCall::Burn { amount }) =
                    native_call.clone()
                {
                    let burn_succeeded = match Self::execute_backend_native_burn(
                        &state,
                        tx,
                        sender_addr,
                        amount,
                        base_gas_cost,
                        &mut changeset,
                    ) {
                        Ok(object_changes) => Some(object_changes),
                        Err(e) => {
                            changeset.mark_failed(format!("Execution failed: {}", e));
                            None
                        }
                    };
                    Self::apply_gas_and_sequence(
                        &mut changeset,
                        sender_addr,
                        base_gas_cost,
                        gas_meter.gas_used,
                        &gas_coin,
                        tx_hash,
                    )?;
                    if let (true, Some(object_changes)) = (gas_coin == GAS_COIN, burn_succeeded) {
                        // The native fast path already knows the previous and
                        // next object refs; avoid another state lookup per tx.
                        changeset.set_explicit_object_changes(object_changes);
                    } else {
                        Self::annotate_changeset_object_effects(&state, &mut changeset)?;
                    }
                    return Ok(changeset);
                }

                let parts: Vec<&str> = module.split("::").collect();
                if parts.len() != 2 {
                    anyhow::bail!("Invalid module format. Expected: address::module");
                } else {
                    let addr = KanariAddress::parse_to_account_address(parts[0])?;
                    let module_id = ModuleId::new(
                        addr,
                        move_core_types::identifier::Identifier::new(parts[1])?,
                    );
                    changeset.record_resolver_reads([format!(
                        "module:{}:{}",
                        module_id.address().to_hex_literal(),
                        module_id.name()
                    )
                    .into_bytes()]);
                    let type_tags = type_args
                        .iter()
                        .map(|s| parse_type_tag(s.as_str()).require("Invalid type argument"))
                        .collect::<Result<Vec<_>>>();
                    let type_tags = type_tags?;
                    match runtime.execute_function_with_object_context_and_persistence(
                        &module_id,
                        function,
                        type_tags,
                        args.clone(),
                        EntryFunctionObjectContext {
                            object_inputs: tx.object_inputs(),
                            sender: Some(sender_addr),
                            gas_info: Some((tx.gas_limit(), unit_price)),
                            timestamp,
                            tx_hash: Some(tx_hash.to_vec()),
                            persist_runtime_state,
                            state_overlay: execution_overlay.clone(),
                        },
                    ) {
                        Ok(move_cs) => changeset.merge(move_cs),
                        Err(e) => {
                            changeset.mark_failed(format!("Execution failed: {}", e));
                            changeset.set_gas_used(tx.gas_limit());
                        }
                    }
                }
            }
        }

        if changeset.success
            && let Some((canonical_gas_id, reserve)) = reserved_gas.as_ref()
        {
            ensure!(
                Self::refund_reserved_gas(&mut changeset, &gas_coin, canonical_gas_id, *reserve)?,
                "Reserved gas coin {} was not written back by Move",
                canonical_gas_id
            );
        }

        let charged_gas_units = changeset.gas_used.max(gas_meter.gas_used);
        ensure!(
            charged_gas_units <= tx.gas_limit(),
            "Runtime gas usage {} exceeds transaction gas limit {}",
            charged_gas_units,
            tx.gas_limit()
        );
        let charged_gas_cost =
            charged_gas_units.checked_mul(unit_price).context("Transaction gas cost overflow")?;
        Self::apply_gas_and_sequence(
            &mut changeset,
            sender_addr,
            charged_gas_cost,
            charged_gas_units,
            &gas_coin,
            tx_hash,
        )?;
        Self::annotate_changeset_object_effects(&state, &mut changeset)?;
        Ok(changeset)
    }

    fn annotate_changeset_object_effects(
        state: &StateManager,
        changeset: &mut ChangeSet,
    ) -> Result<()> {
        let mut object_changes = Vec::new();

        for (object_id, created) in &changeset.created_objects {
            let next_ref = created.object_ref(object_id);
            if let Some(existing) = state.read_stored_object(object_id)? {
                let previous_owner = existing.owner_kind.clone();
                let next_owner = created.owner_kind();
                let previous_ref =
                    ObjectRef::new(object_id.clone(), existing.version, existing.digest());
                let moved = existing.owner != created.owner;
                let change_type =
                    if moved { ObjectChangeKind::Transferred } else { ObjectChangeKind::Mutated };
                // Amount = post-move balance = what the new owner holds.
                // Set only when the coin actually changed hands; a Mutated
                // remainder is not a transferred amount.
                let amount = if moved {
                    CoinModule::coin_balance_from_object(&created.type_, &created.data)
                } else {
                    None
                };
                object_changes.push(ObjectChange {
                    change_type,
                    object_ref: next_ref,
                    previous_object_ref: Some(previous_ref),
                    type_: Some(created.type_.clone()),
                    owner: Some(next_owner),
                    previous_owner: Some(previous_owner),
                    previous_version: Some(existing.version),
                    amount,
                });
            } else {
                object_changes.push(ObjectChange {
                    change_type: ObjectChangeKind::Created,
                    object_ref: next_ref,
                    previous_object_ref: None,
                    type_: Some(created.type_.clone()),
                    owner: Some(created.owner_kind()),
                    previous_owner: None,
                    previous_version: None,
                    // New coin: its balance is what the recipient received.
                    amount: CoinModule::coin_balance_from_object(&created.type_, &created.data),
                });
            }
        }

        for object_id in &changeset.deleted_objects {
            let existing = state
                .read_stored_object(object_id)?
                .with_context(|| format!("Deleted object {object_id} was missing from state"))?;
            let previous_owner = Some(existing.owner_kind.clone());
            let previous_version = Some(existing.version);
            let previous_object_ref =
                ObjectRef::new(object_id.clone(), existing.version, existing.digest());
            object_changes.push(ObjectChange {
                change_type: ObjectChangeKind::Deleted,
                object_ref: previous_object_ref.clone(),
                previous_object_ref: Some(previous_object_ref),
                type_: None,
                owner: None,
                previous_owner,
                previous_version,
                amount: None,
            });
        }

        changeset.set_explicit_object_changes(object_changes);
        Ok(())
    }

    fn validate_transaction_object_access(
        state: &StateManager,
        tx: &Transaction,
        sender_addr: AccountAddress,
    ) -> Result<()> {
        let strict_metadata = tx.requires_strict_object_metadata();
        let mutable_input_ids = tx
            .object_inputs()
            .into_iter()
            .filter(|input| input.mutable)
            .filter_map(|input| {
                kanari_types::object::canonical_object_id(&input.object_ref.object_id)
            })
            .collect::<HashSet<_>>();

        for input in tx.object_inputs() {
            let shared_initial_version =
                input.owner.as_ref().and_then(ObjectOwnerKind::initial_shared_version);
            if strict_metadata {
                if let Some(initial_shared_version) = shared_initial_version {
                    ensure!(
                        input.object_ref.version == initial_shared_version,
                        "Shared object input {} must use its initial shared version {}",
                        input.object_ref.object_id,
                        initial_shared_version
                    );
                }
                ensure!(
                    input.owner.is_some(),
                    "ExecuteFunction object input {} must declare owner semantics",
                    input.object_ref.object_id
                );
            }
            if matches!(input.owner, Some(ObjectOwnerKind::Immutable)) && input.mutable {
                anyhow::bail!(
                    "Immutable object input {} cannot be declared mutable",
                    input.object_ref.object_id
                );
            }

            let stored = state.get_object(&input.object_ref.object_id)?.ok_or_else(|| {
                anyhow::anyhow!("Referenced object {} does not exist", input.object_ref.object_id)
            })?;

            if let Some(initial_shared_version) = shared_initial_version {
                let stored_initial_version =
                    stored.owner_kind.initial_shared_version().ok_or_else(|| {
                        anyhow::anyhow!(
                            "Object {} is not canonically shared",
                            input.object_ref.object_id
                        )
                    })?;
                ensure!(
                    stored_initial_version == initial_shared_version,
                    "Shared object {} initial version mismatch: expected {}, found {}",
                    input.object_ref.object_id,
                    initial_shared_version,
                    stored_initial_version
                );
                // The version field of a shared ref is the *initial* shared
                // version, but the digest commits to the *current* object state
                // (see `MoveRuntime::load_object_by_ref_checked`). Enforce it at
                // every version, not only before the object is first mutated.
                if stored.digest(&input.object_ref.object_id) != input.object_ref.digest {
                    return Err(ObjectRaceError {
                        object_id: input.object_ref.object_id.clone(),
                        detail: "digest mismatch".to_string(),
                    }
                    .into());
                }
            } else {
                if stored.version != input.object_ref.version {
                    return Err(ObjectRaceError {
                        object_id: input.object_ref.object_id.clone(),
                        detail: format!(
                            "version mismatch: expected {}, found {}",
                            input.object_ref.version, stored.version
                        ),
                    }
                    .into());
                }

                if stored.digest(&input.object_ref.object_id) != input.object_ref.digest {
                    return Err(ObjectRaceError {
                        object_id: input.object_ref.object_id.clone(),
                        detail: "digest mismatch".to_string(),
                    }
                    .into());
                }
            }

            // Closed ownership: an object-owned child is never a top-level
            // transaction input. The only legitimate access path is through
            // its parent object, whose mutation authorizes the child. Allowing
            // a child input (even next to its parent) would make ownership
            // depend on an unverified co-declaration instead of the object
            // graph itself.
            if let ObjectOwnerKind::ObjectOwner(parent) = &stored.owner_kind {
                anyhow::bail!(
                    "Object {} is owned by object {parent} and cannot be a top-level transaction input; access it through its parent",
                    input.object_ref.object_id
                );
            }

            if let Some(owner) = input.owner {
                match owner {
                    ObjectOwnerKind::AddressOwner(expected_owner) => {
                        let actual_owner =
                            stored.owner_kind.address_account_parsed()?.ok_or_else(|| {
                                anyhow::anyhow!(
                                    "Object {} is not canonically address-owned",
                                    input.object_ref.object_id
                                )
                            })?;
                        // Address-owned mutable objects are sender-only. A
                        // protocol that needs cross-party mutation must use a
                        // shared object (or an explicit capability flow), as
                        // in the Sui object model.
                        if input.mutable && actual_owner != sender_addr {
                            anyhow::bail!(
                                "Mutable object input {} is owned by {:?}, not the sender",
                                input.object_ref.object_id,
                                actual_owner.to_hex()
                            );
                        }
                        let expected = KanariAddress::parse_to_account_address(&expected_owner)?;
                        if actual_owner != expected {
                            anyhow::bail!(
                                "Owned object {} is not owned by declared owner {}",
                                input.object_ref.object_id,
                                expected_owner
                            );
                        }
                    }
                    ObjectOwnerKind::ObjectOwner(expected_object) => {
                        ensure!(
                            matches!(
                                &stored.owner_kind,
                                ObjectOwnerKind::ObjectOwner(actual) if actual == &expected_object
                            ),
                            "Object {} is not canonically owned by object {}",
                            input.object_ref.object_id,
                            expected_object
                        );
                    }
                    ObjectOwnerKind::Shared { initial_shared_version } => {
                        ensure!(
                            stored.owner_kind.initial_shared_version()
                                == Some(initial_shared_version),
                            "Object {} does not have the declared initial shared version {}",
                            input.object_ref.object_id,
                            initial_shared_version
                        );
                    }
                    ObjectOwnerKind::Immutable => {
                        ensure!(
                            matches!(stored.owner_kind, ObjectOwnerKind::Immutable),
                            "Object {} is not canonically immutable",
                            input.object_ref.object_id
                        );
                    }
                }
            }
        }

        if let Some(gas_payment) = tx.gas_payment() {
            let expected_owner = gas_payment.owner_account_parsed()?;
            if expected_owner != sender_addr {
                anyhow::bail!("Gas payment owner must match sender");
            }
            // Declared settlement coin (`None` = native KANARI). Every payment
            // object must be a `Coin<T>` of exactly
            // that type; `gas_coin_type()` already returns the canonical form.
            let gas_coin = gas_payment.gas_coin_type();
            ensure!(
                Self::is_supported_gas_coin_type(&gas_coin),
                "Unsupported gas coin type: {gas_coin}"
            );
            if strict_metadata {
                ensure!(
                    gas_payment.payment_objects.len() == 1,
                    "ExecuteFunction gas payment must declare exactly one payment object"
                );
                ensure!(
                    gas_payment.budget == tx.gas_limit(),
                    "Gas payment budget must match transaction gas limit"
                );
                ensure!(
                    gas_payment.price == tx.gas_price(),
                    "Gas payment price must match transaction gas price"
                );
            }

            for payment in gas_payment.payment_objects {
                let stored = state.get_object(&payment.object_id)?.ok_or_else(|| {
                    anyhow::anyhow!("Gas payment object {} does not exist", payment.object_id)
                })?;
                ensure!(
                    Self::is_gas_coin_type(&stored.type_, &gas_coin),
                    "Gas payment object {} must be Coin<{}>, found {}",
                    payment.object_id,
                    gas_coin,
                    stored.type_
                );
                if stored.owner != expected_owner {
                    anyhow::bail!(
                        "Gas payment object {} is not owned by sender",
                        payment.object_id
                    );
                }
                if stored.version != payment.version {
                    return Err(ObjectRaceError {
                        object_id: payment.object_id.clone(),
                        detail: format!(
                            "gas payment version mismatch: expected {}, found {}",
                            payment.version, stored.version
                        ),
                    }
                    .into());
                }
                if stored.digest(&payment.object_id) != payment.digest {
                    return Err(ObjectRaceError {
                        object_id: payment.object_id.clone(),
                        detail: "gas payment digest mismatch".to_string(),
                    }
                    .into());
                }
                let payment_canonical_id =
                    kanari_types::object::canonical_object_id(&payment.object_id)
                        .ok_or_else(|| anyhow::anyhow!("Invalid gas payment object id"))?;
                // A supported `Coin<T>` may double as gas and a mutable Move
                // input: the engine reserves the max charge before execution
                // and refunds the unused portion afterward, like Sui's gas coin.
                let is_gas_coin_input = Self::gas_coin_move_input_id(tx, &gas_coin, state)?
                    .as_deref()
                    == Some(payment_canonical_id.as_str());
                ensure!(
                    !mutable_input_ids.contains(&payment_canonical_id) || is_gas_coin_input,
                    "Gas payment object {} cannot overlap with a mutable object input",
                    payment.object_id
                );
            }
        }

        if strict_metadata {
            ensure!(
                tx.gas_payment().is_some(),
                "ExecuteFunction transaction must declare an explicit gas payment object"
            );
        }

        Ok(())
    }

    fn resolve_shared_inputs_at_execution(
        state: &StateManager,
        tx: &Transaction,
    ) -> Result<Vec<ObjectInput>> {
        let mut object_inputs = tx.object_inputs();
        for input in &mut object_inputs {
            if !input.owner.as_ref().is_some_and(ObjectOwnerKind::is_shared) {
                continue;
            }
            let stored = state.get_object(&input.object_ref.object_id)?.with_context(|| {
                format!("Shared object {} does not exist", input.object_ref.object_id)
            })?;
            input.object_ref.version = stored.version;
            input.object_ref.digest = stored.digest(&input.object_ref.object_id);
        }
        Ok(object_inputs)
    }

    /// Executes transactions and collects their effects for testing.
    #[cfg(test)]
    pub(crate) fn collect_transaction_effects_strict(
        &self,
        transactions: &[SignedTransaction],
        timestamp: Option<u64>,
        allow_stale_object_versions: bool,
    ) -> Result<Vec<TransactionEffects>> {
        if transactions.is_empty() {
            return Ok(Vec::new());
        }

        let state_snapshot = self.state_read().clone();
        state_snapshot
            .validate_no_lost_tokens()
            .context("Supply invariant check failed before effect collection")?;
        let state_arc = Arc::new(RwLock::new(state_snapshot));

        if let Some(ts) = timestamp {
            self.apply_system_prologue_to_state(&state_arc, ts, false)?;
        }

        let mut effects = Vec::with_capacity(transactions.len());
        for signed_tx in transactions {
            let changeset = match self.execute_transaction_with_runtime_internal(
                &signed_tx.transaction,
                signed_tx.transaction_hash(),
                &self.runtime_pool[0],
                &state_arc,
                false,
                timestamp,
                false,
            ) {
                Ok(changeset) => changeset,
                Err(error)
                    if allow_stale_object_versions
                        && error.to_string().contains("Object version mismatch") =>
                {
                    effects.push(TransactionEffects {
                        status: "failed".to_string(),
                        gas_used: 0,
                        gas_payment: signed_tx.transaction.gas_payment(),
                        input_objects: signed_tx
                            .transaction
                            .object_inputs()
                            .into_iter()
                            .map(|input| input.object_ref)
                            .collect(),
                        shared_inputs: Vec::new(),
                        immutable_inputs: Vec::new(),
                        gas_object_refs: signed_tx
                            .transaction
                            .gas_payment()
                            .map(|payment| payment.payment_objects)
                            .unwrap_or_default(),
                        object_changes: Vec::new(),
                        created: Vec::new(),
                        mutated: Vec::new(),
                        deleted: Vec::new(),
                        transferred: Vec::new(),
                        causal_edges: Vec::new(),
                        error_message: Some(error.to_string()),
                        events: Vec::new(),
                    });
                    continue;
                }
                Err(error) => return Err(error),
            };
            effects.push(changeset.effects(signed_tx.transaction.gas_payment()));

            let mut state_write = state_arc.write().unwrap_or_else(|poisoned| {
                error!("State lock poisoned while applying owned fast-path batch; recovering...");
                poisoned.into_inner()
            });
            state_write.apply_changeset(&changeset)?;
        }

        Ok(effects)
    }

    fn dag_engine_instance(&self) -> Result<DagEngine> {
        let mut dag_engine_guard = match self.dag_engine.write() {
            Ok(guard) => guard,
            Err(poisoned) => {
                log::error!("DAG engine lock poisoned while initializing, recovering...");
                poisoned.into_inner()
            }
        };
        if dag_engine_guard.is_none() {
            let signing_key = self.consensus_signing_key.clone().ok_or_else(|| {
                anyhow::anyhow!(
                    "DAG consensus requires an explicit signing key. Call set_consensus_signing_key() before producing or syncing DAG vertices."
                )
            })?;
            let engine = DagEngine::new_secure(
                Arc::new(self.clone_for_dag()),
                self.authority_id.clone(),
                self.authorities.clone(),
                signing_key,
                self.consensus_public_keys.clone(),
            )?;
            *dag_engine_guard = Some(engine);
        }

        dag_engine_guard.as_ref().cloned().require("Failed to initialize DAG engine")
    }

    /// Produces a checkpoint, using the fast path when only owned objects are involved.
    pub fn produce_checkpoint(&self) -> Result<CheckpointProductionInfo> {
        if self.authorities.len() <= 1 {
            let started_at = std::time::Instant::now();
            let transactions = self.pending_owned_fast_path_transactions_snapshot();
            let selected_at = std::time::Instant::now();
            if !transactions.is_empty() {
                return self.produce_owned_fast_checkpoint_from_selection(
                    transactions,
                    started_at,
                    selected_at,
                );
            }
        }
        let dag_engine = self.dag_engine_instance()?;
        dag_engine.produce_vertex()
    }

    /// Produces a checkpoint using the owned-only fast path without DAG consensus.
    pub fn produce_owned_fast_checkpoint(&self) -> Result<CheckpointProductionInfo> {
        let started_at = std::time::Instant::now();
        let transactions = self.pending_owned_fast_path_transactions_snapshot();
        let selected_at = std::time::Instant::now();
        self.produce_owned_fast_checkpoint_from_selection(transactions, started_at, selected_at)
    }

    fn produce_owned_fast_checkpoint_from_selection(
        &self,
        transactions: Vec<SignedTransaction>,
        started_at: std::time::Instant,
        selected_at: std::time::Instant,
    ) -> Result<CheckpointProductionInfo> {
        let profile = Self::env_flag_enabled("KANARI_OWNED_FASTPATH_PROFILE");
        if transactions.is_empty() {
            return Ok(CheckpointProductionInfo {
                vertex_id: "owned-fastpath-empty".to_string(),
                round: 0,
                tx_count: 0,
                executed: 0,
                failed: 0,
                events: Vec::new(),
                checkpoint: None,
                vertex: None,
            });
        }

        let (sequence, prev_hash, timestamp) = {
            let chain = self.blockchain_read();
            (
                chain.latest_checkpoint().sequence.saturating_add(1),
                chain.latest_checkpoint().hash()?,
                chain
                    .latest_checkpoint()
                    .timestamp
                    .saturating_add(1)
                    .max(chain.height().saturating_add(1)),
            )
        };
        // Start with an empty transaction list and hand the selected owned txs
        // directly to prepare. This avoids cloning every SignedTransaction just
        // to read them back out of the checkpoint after execution.
        let mut checkpoint =
            Checkpoint::new(sequence, Vec::new(), Vec::new(), Vec::new(), timestamp, prev_hash);
        let prepared = self
            .prepare_conflict_free_checkpoint_state_with_transactions(&checkpoint, transactions)?;
        let prepared_at = std::time::Instant::now();
        checkpoint.state_root = prepared.state_root;
        checkpoint.transaction_effects = prepared.effects.into();
        // Align checkpoint.transactions with executed subset so index-based
        // lookups in queries.rs always return the matching effect. Already-
        // committed transactions are skipped during execution and have no
        // effect entry, so keeping the full list would shift indices.
        let requires_runtime_side_effect_persistence =
            Self::requires_runtime_side_effect_persistence(&prepared.transactions);
        checkpoint.transactions = prepared.transactions.into();
        let aggregated_at = std::time::Instant::now();

        let executed = checkpoint
            .transaction_effects
            .iter()
            .filter(|effects| effects.status == "success")
            .count();
        let failed = checkpoint.transaction_effects.len().saturating_sub(executed);
        let tx_count = checkpoint.transactions.len();
        let checkpoint_info = CheckpointInfo {
            sequence: checkpoint.sequence,
            vertex_count: checkpoint.vertices.len(),
            tx_count,
        };

        // Owned-fastpath prepare already executed conflict-free txs with
        // cached supply validation inside the executor. Skip the redundant full
        // canonical supply scan at finalize by default; periodic strict audits
        // still run via maybe_audit_owned_fastpath_checkpoint.
        let strict_finalize = Self::env_flag_enabled("KANARI_OWNED_FASTPATH_STRICT_FINALIZE");
        self.apply_prepared_checkpoint(
            checkpoint,
            prepared.state,
            prepared.smt_changes,
            requires_runtime_side_effect_persistence,
            strict_finalize,
        )?;
        self.maybe_audit_owned_fastpath_checkpoint(checkpoint_info.sequence)?;
        let applied_at = std::time::Instant::now();
        if profile {
            eprintln!(
                "owned-fastpath profile: txs={} select={:.6}s prepare={:.6}s aggregate={:.6}s apply={:.6}s total={:.6}s",
                tx_count,
                selected_at.duration_since(started_at).as_secs_f64(),
                prepared_at.duration_since(selected_at).as_secs_f64(),
                aggregated_at.duration_since(prepared_at).as_secs_f64(),
                applied_at.duration_since(aggregated_at).as_secs_f64(),
                applied_at.duration_since(started_at).as_secs_f64(),
            );
        }

        Ok(CheckpointProductionInfo {
            vertex_id: format!("owned-fastpath:{}", checkpoint_info.sequence),
            round: checkpoint_info.sequence,
            tx_count,
            executed,
            failed,
            events: Vec::new(),
            checkpoint: Some(checkpoint_info),
            vertex: None,
        })
    }

    fn maybe_audit_owned_fastpath_checkpoint(&self, sequence: u64) -> Result<()> {
        let Some(interval) = Self::owned_fastpath_audit_interval() else {
            return Ok(());
        };
        if !sequence.is_multiple_of(interval) {
            return Ok(());
        }

        // Read chain metadata first so the two locks are never nested.
        let expected_root = {
            let chain = self.blockchain_read();
            chain.latest_checkpoint().state_root.clone()
        };
        let state = self.state_read();
        state
            .validate_no_lost_tokens()
            .context("Owned-fastpath periodic strict supply audit failed")?;
        if Self::owned_fastpath_smt_audit_enabled() {
            // DB-backed SMT nodes are no longer part of the hot path. Audit the
            // same safety property directly: the committed state must still
            // reproduce the canonical root recorded by the latest checkpoint.
            let computed_root = state
                .try_compute_state_root()
                .context("Owned-fastpath periodic canonical state-root audit failed")?;
            ensure!(
                computed_root == expected_root,
                "Owned-fastpath periodic state-root mismatch: computed={} checkpoint={}",
                hex::encode(&computed_root),
                hex::encode(&expected_root)
            );
        }
        Ok(())
    }

    /// Returns the current DAG production policy for this authority.
    pub fn dag_production_policy(&self) -> Result<DagProductionPolicy> {
        let dag_engine = self.dag_engine_instance()?;
        Ok(dag_engine.production_policy())
    }

    /// Returns the latest DAG vertices produced by this authority.
    pub fn latest_own_dag_vertices(&self, limit: usize) -> Result<Vec<DagVertex>> {
        self.dag_engine_instance()?.latest_own_vertices(limit)
    }

    /// Returns DAG vertices up to a target round for synchronization.
    pub fn dag_vertices_through_round_for_sync(
        &self,
        target_round: u64,
        limit: usize,
    ) -> Result<Vec<DagVertex>> {
        self.dag_engine_instance()?.vertices_through_round_for_sync(target_round, limit)
    }

    /// Returns missing parent round numbers for the given vertices during sync.
    pub fn dag_missing_parent_rounds_for_sync(&self, vertices: &[DagVertex]) -> Result<Vec<u64>> {
        Ok(self.dag_engine_instance()?.missing_parent_rounds_for_sync(vertices))
    }

    /// Returns DAG vertices matching the given checkpoint vertex IDs for sync.
    pub fn dag_vertices_for_checkpoint_sync(
        &self,
        checkpoint_vertices: &[[u8; 32]],
        limit: usize,
    ) -> Result<Vec<DagVertex>> {
        self.dag_engine_instance()?.checkpoint_vertices_for_sync(checkpoint_vertices, limit)
    }

    /// Adds a vertex received from the network to the DAG engine.
    pub fn add_network_dag_vertex(&self, vertex: DagVertex) -> Result<()> {
        self.dag_engine_instance()?.add_network_vertex(vertex)
    }

    fn clone_for_dag(&self) -> BlockchainEngine {
        BlockchainEngine {
            blockchain: self.blockchain.clone(),
            state: self.state.clone(),
            mempool: self.mempool.clone(),
            invalid_pending_drop_count: self.invalid_pending_drop_count.clone(),
            persistent_store: self.persistent_store.clone(),
            runtime_pool: self.runtime_pool.clone(),
            proof_cache: self.proof_cache.clone(),
            dag_engine: Arc::new(RwLock::new(None)),
            authority_id: self.authority_id.clone(),
            authorities: self.authorities.clone(),
            consensus_signing_key: self.consensus_signing_key.clone(),
            consensus_public_keys: self.consensus_public_keys.clone(),
            observed_network_height: self.observed_network_height.clone(),
        }
    }

    /// Configures the authority ID and full validator set for DAG consensus.
    pub fn set_authorities(&mut self, authority_id: String, authorities: Vec<String>) {
        self.authority_id = normalize_consensus_authority_id(authority_id);
        self.authorities = authorities.into_iter().map(normalize_consensus_authority_id).collect();
        self.consensus_signing_key = None;
        self.consensus_public_keys.clear();
        match self.dag_engine.write() {
            Ok(mut guard) => *guard = None,
            Err(poisoned) => {
                log::error!("DAG engine lock poisoned in set_authorities, recovering...");
                *poisoned.into_inner() = None;
            }
        }
    }

    /// Returns this node's consensus authority ID.
    pub fn authority_id(&self) -> &str {
        &self.authority_id
    }

    /// Returns the list of all authority IDs in the network.
    pub fn authorities(&self) -> &[String] {
        &self.authorities
    }

    /// Returns true when the given consensus authority ID is part of the known validator set.
    pub fn is_validator_authority(&self, authority_id: &str) -> bool {
        let normalized = normalize_consensus_authority_id(authority_id);
        self.authorities.iter().any(|a| a == &normalized) || self.authority_id == normalized
    }

    /// Configures the consensus signing key and authority public keys.
    pub fn set_consensus_signing_key(
        &mut self,
        local_signing_key: ed25519_dalek::SigningKey,
        authority_public_keys: BTreeMap<String, Vec<u8>>,
    ) -> Result<()> {
        let authority_public_keys: BTreeMap<String, Vec<u8>> = authority_public_keys
            .into_iter()
            .map(|(authority, key)| (normalize_consensus_authority_id(authority), key))
            .collect();
        let local_public_key = local_signing_key.verifying_key().to_bytes().to_vec();
        let expected_public_key =
            authority_public_keys.get(&self.authority_id).ok_or_else(|| {
                anyhow::anyhow!(
                    "Missing consensus public key for local authority {}",
                    self.authority_id
                )
            })?;
        if *expected_public_key != local_public_key {
            anyhow::bail!("Consensus signing key does not match local authority public key");
        }
        for authority in &self.authorities {
            let key = authority_public_keys.get(authority).ok_or_else(|| {
                anyhow::anyhow!("Missing consensus public key for authority {}", authority)
            })?;
            let key_bytes: [u8; 32] = key.as_slice().try_into().map_err(|_| {
                anyhow::anyhow!("Invalid consensus public key length for {}", authority)
            })?;
            ed25519_dalek::VerifyingKey::from_bytes(&key_bytes).map_err(|e| {
                anyhow::anyhow!("Invalid consensus public key for {}: {}", authority, e)
            })?;
        }

        self.consensus_signing_key = Some(local_signing_key);
        self.consensus_public_keys = authority_public_keys;
        match self.dag_engine.write() {
            Ok(mut guard) => *guard = None,
            Err(poisoned) => {
                log::error!("DAG engine lock poisoned while replacing consensus key");
                *poisoned.into_inner() = None;
            }
        }

        Ok(())
    }

    /// Exports consensus metrics in Prometheus text format.
    pub fn export_consensus_metrics_prometheus(&self) -> Result<String> {
        let invalid_pending_drop_count = self.invalid_pending_drop_count.load(Ordering::Relaxed);
        let dag_engine_guard = match self.dag_engine.read() {
            Ok(guard) => guard,
            Err(poisoned) => {
                log::error!("DAG engine lock poisoned in export_consensus_metrics_prometheus");
                poisoned.into_inner()
            }
        };

        if let Some(dag_engine) = dag_engine_guard.as_ref() {
            return Ok(format!(
                "{}# HELP dropped_invalid_pending_tx_total Total invalid pending transactions dropped after deterministic execution failure\n\
                 # TYPE dropped_invalid_pending_tx_total counter\n\
                 dropped_invalid_pending_tx_total {}\n",
                dag_engine.metrics_prometheus(),
                invalid_pending_drop_count,
            ));
        }

        Ok(format!(
            "# HELP dropped_invalid_pending_tx_total Total invalid pending transactions dropped after deterministic execution failure\n\
             # TYPE dropped_invalid_pending_tx_total counter\n\
             dropped_invalid_pending_tx_total {}\n",
            invalid_pending_drop_count,
        ))
    }

    /// Records the count of invalid pending transactions that were dropped.
    pub(crate) fn record_invalid_pending_drop(&self, removed: usize) {
        self.invalid_pending_drop_count.fetch_add(removed as u64, Ordering::Relaxed);
    }
}

#[cfg(test)]
#[path = "../tests/unit/engine_tests.rs"]
mod tests;

#[cfg(test)]
#[path = "../tests/unit/engine_mutable_input_tests.rs"]
mod mutable_input_tests;

#[cfg(test)]
#[path = "../tests/unit/attack_tests.rs"]
mod attack_tests;
