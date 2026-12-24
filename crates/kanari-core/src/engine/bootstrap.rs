// Copyright (c) KanariNetwork, Inc.
// SPDX-License-Identifier: Apache-2.0

//! Blockchain engine bootstrap and initialization logic.
//! This module contains the logic for bootstrapping the blockchain engine, including loading the blockchain and state from persistent storage, initializing the Move runtime pool, and ensuring that the state root matches the expected checkpoint root. It also handles recovery from checkpoint metadata and ensures that the engine is ready to process transactions and checkpoints.
//!
//! The bootstrap process is designed to be robust and fail-safe, ensuring that the engine can recover from crashes or restarts without losing consistency. It verifies the integrity of the state and blockchain metadata, and it can create a fresh genesis state if necessary, while respecting the requirements for recoverable metadata.
//!
use kanari_types::error::KanariUnwrapExt;

use super::{
    Arc, BTreeMap, Blockchain, BlockchainEngine, CHECKPOINT_METADATA_JSON_KEY_PREFIX,
    CHECKPOINT_METADATA_KEY_PREFIX, CHECKPOINT_TRANSACTIONS_KEY_PREFIX, Checkpoint, Context,
    DEFAULT_MAX_RUNTIME_WORKERS, DEFAULT_PROOF_CACHE_CAPACITY, GenesisAddresses, LruCache,
    MAX_RUNTIME_WORKERS, MempoolState, MoveRuntime, NonZeroUsize, PersistentStore, Result, RwLock,
    StateManager, ensure, info, num_cpus,
};

impl BlockchainEngine {
    fn recover_checkpoint_sequences_from_store(store: &PersistentStore) -> Result<Vec<u64>> {
        let mut sequences = Vec::new();
        // Enumerate keys per prefix instead of materializing every key/value
        // in the database just to read three key families.
        for prefix in [
            CHECKPOINT_METADATA_KEY_PREFIX,
            CHECKPOINT_METADATA_JSON_KEY_PREFIX,
            CHECKPOINT_TRANSACTIONS_KEY_PREFIX,
        ] {
            for key in store
                .list_raw_keys_with_prefix(prefix.as_bytes())
                .context("Failed to scan persistent store for checkpoint recovery")?
            {
                let Ok(key) = String::from_utf8(key) else { continue };
                let Some(suffix) = key.strip_prefix(prefix).and_then(|rest| rest.strip_prefix('/'))
                else {
                    continue;
                };
                let sequence = suffix.parse::<u64>().with_context(|| {
                    format!("Invalid checkpoint sequence in store key '{key}' during recovery")
                })?;
                sequences.push(sequence);
            }
        }
        sequences.sort_unstable();
        sequences.dedup();
        Ok(sequences)
    }

    fn recover_blockchain_from_checkpoint_store(
        store: &PersistentStore,
    ) -> Result<Option<Blockchain>> {
        let checkpoint_sequences = Self::recover_checkpoint_sequences_from_store(store)?;

        if checkpoint_sequences.is_empty() {
            return Ok(None);
        }

        // Seed from the persisted genesis pair: a database created with
        // custom genesis addresses must recover against ITS genesis root.
        // (A database from a previous framework genesis still fails the
        // prev-hash check below and startup refuses with a reset
        // instruction - there is no legacy-boot opt-in.)
        let genesis_addresses = store
            .load::<GenesisAddresses>(Self::GENESIS_ADDRESSES_KEY)
            .context("Failed to load persisted genesis addresses during recovery")?
            .unwrap_or_else(GenesisAddresses::canonical);
        let mut blockchain = Blockchain::with_genesis(Checkpoint::genesis_with_state_root(
            crate::genesis_root_for_addresses(genesis_addresses),
        ));
        let mut expected_prev_hash: Option<Vec<u8>> = None;
        for sequence in checkpoint_sequences {
            if sequence == 0 {
                continue;
            }
            let mut checkpoint = if let Some(checkpoint) =
                Self::load_checkpoint_metadata(store, sequence)?
            {
                checkpoint
            } else {
                let transactions = Self::load_checkpoint_transactions(store, sequence)?
                        .with_context(|| {
                            format!(
                                "checkpoint {sequence} recovery entry had neither metadata nor transactions"
                            )
                        })?;
                let prev_hash = blockchain
                    .latest_checkpoint()
                    .hash()
                    .context("Failed to hash previous checkpoint during recovery")?;
                Checkpoint::new(
                    sequence,
                    Vec::new(),
                    transactions,
                    Vec::new(),
                    blockchain.latest_checkpoint().timestamp.saturating_add(1),
                    prev_hash,
                )
            };
            if checkpoint.transactions.is_empty()
                && let Some(transactions) = Self::load_checkpoint_transactions(store, sequence)?
            {
                checkpoint.transactions = transactions;
            }

            // A pruned checkpoint cannot recompute its hash (it commits to
            // the deleted transactions): use the hash recorded at pruning
            // time to validate the next checkpoint's prev-hash instead.
            let pruned_hash = if checkpoint.transactions.is_empty() {
                store.load::<Vec<u8>>(&Self::pruned_checkpoint_hash_key(sequence))?
            } else {
                None
            };
            if let Some(expected) = &expected_prev_hash
                && checkpoint.prev_checkpoint_hash != *expected
            {
                anyhow::bail!(
                    "Invalid previous checkpoint hash while recovering checkpoint {sequence}"
                );
            }
            let validate = expected_prev_hash.is_none();
            blockchain.add_checkpoint_with_validation(checkpoint, validate).with_context(|| {
                format!("Failed to recover checkpoint {sequence} from metadata store")
            })?;
            expected_prev_hash = match pruned_hash {
                Some(hash) => Some(hash),
                None => Some(
                    blockchain
                        .latest_checkpoint()
                        .hash()
                        .context("Failed to hash recovered checkpoint")?,
                ),
            };
        }

        blockchain.rebuild_tx_hash_index();
        // The full Blockchain blob is not written on RocksDB, so the lifetime
        // counter is loaded from its own entry after the index rebuild.
        if let Some(count) = store
            .load::<u64>(Self::transaction_count_key())
            .context("Failed to load persisted transaction count")?
        {
            blockchain.seed_lifetime_transaction_count(count);
        }
        // The retained window is bounded; the persisted recent-hash index
        // covers older transactions and is the permanent replay guard.
        if let Some(hashes) = store
            .load::<Vec<Vec<u8>>>(Self::recent_transaction_hashes_key())
            .context("Failed to load recent transaction index during recovery")?
        {
            blockchain.seed_executed_tx_hashes(hashes);
        }
        // Restore the persisted epoch state onto the recovered chain.
        // Seeding defaults (epoch 0 anchored at genesis) and letting the
        // recovery repersist overwrite epoch_state:v2 would corrupt it:
        // at height > 1 the first-checkpoint rebase no longer applies, so
        // the next commit would advance epoch by now/duration (~25000).
        let (epoch, epoch_start, epoch_duration) = Self::load_epoch_state(store)?
            .context(
                "missing persisted epoch state (epoch_state:v2) during checkpoint recovery; rebuild the database",
            )?;
        blockchain.set_epoch_state(epoch, epoch_start, epoch_duration);
        Ok(Some(blockchain))
    }

    const GENESIS_ADDRESSES_KEY: &[u8] = b"genesis_addresses";

    /// Resolve this deployment's genesis-address pair. A persisted pair is
    /// authoritative and immutable (later environment values are ignored
    /// with a warning). A fresh empty store takes the pair from
    /// `GenesisAddresses::from_env` (canonical unless overridden) and
    /// persists it before any chain state is created. A populated legacy
    /// store without a record backfills the canonical pair — its chain was
    /// created under canonical genesis by construction. In-memory engines
    /// always use the canonical pair.
    fn load_or_init_genesis_addresses(
        store: &Option<Arc<PersistentStore>>,
    ) -> Result<GenesisAddresses> {
        let Some(store) = store else {
            return Ok(GenesisAddresses::canonical());
        };
        if let Some(persisted) = store
            .load::<GenesisAddresses>(Self::GENESIS_ADDRESSES_KEY)
            .context("Failed to load persisted genesis addresses")?
        {
            persisted.validate().context("Persisted genesis addresses are invalid")?;
            if let Ok(env_addresses) = GenesisAddresses::from_env()
                && env_addresses != persisted
            {
                tracing::warn!(
                    "Genesis address environment overrides differ from the pair persisted at genesis; keeping the persisted pair"
                );
            }
            return Ok(persisted);
        }
        let addresses = if Self::persistent_store_has_logical_entries(store)? {
            tracing::warn!(
                "Persisted store has no genesis-address record; backfilling the canonical pair"
            );
            GenesisAddresses::canonical()
        } else {
            GenesisAddresses::from_env()
                .context("Invalid genesis address environment configuration")?
        };
        store
            .save(Self::GENESIS_ADDRESSES_KEY, &addresses)
            .context("Failed to persist genesis addresses")?;
        Ok(addresses)
    }

    fn persistent_store_has_logical_entries(store: &PersistentStore) -> Result<bool> {
        store
            .has_any_logical_entry()
            .context("Failed to inspect persistent store before genesis initialization")
    }

    fn persistent_store_can_use_fresh_genesis_metadata(
        store: &Arc<PersistentStore>,
        genesis_addresses: GenesisAddresses,
    ) -> Result<bool> {
        if !Self::persistent_store_has_logical_entries(store)? {
            return Ok(true);
        }

        if store
            .load::<Checkpoint>(Self::pending_checkpoint_commit_key())
            .context("Failed to inspect durable checkpoint recovery marker")?
            .is_some()
        {
            return Ok(true);
        }

        let state = StateManager::try_new_with_genesis_addresses(store.clone(), genesis_addresses)
            .context("Failed to verify existing state before genesis metadata initialization")?;
        let state_root = state.try_compute_state_root().context(
            "Failed to compute existing state root before genesis metadata initialization",
        )?;
        let fresh_root = crate::genesis_root_for_addresses(genesis_addresses);
        Ok(state_root == fresh_root)
    }

    fn fresh_genesis_if_allowed(
        store: &Arc<PersistentStore>,
        reason: &str,
        require_recoverable_metadata: bool,
        genesis_addresses: GenesisAddresses,
    ) -> Result<Arc<RwLock<Blockchain>>> {
        // Never create fresh genesis metadata over a populated store whose
        // root is not the canonical genesis root: the fresh checkpoint
        // could never match the existing state, and startup would abort
        // later with a confusing root mismatch after orphaning committed
        // state. This happens when the database was created under a
        // different genesis (framework bytecode changed the canonical
        // root) or metadata is corrupt. Snapshot import is unaffected:
        // it writes checkpoint metadata into the target store first, so
        // recovery above succeeds and this fallback is not taken.
        let can_use_fresh =
            Self::persistent_store_can_use_fresh_genesis_metadata(store, genesis_addresses)?;
        if !can_use_fresh {
            anyhow::bail!(
                "Refusing to create fresh genesis because persistent store contains state that does not match the canonical genesis root (database was created under a different genesis — framework changed — or metadata is corrupt): {reason}. Reset the database to rebuild genesis, or restore the previous binary."
            );
        }
        // Non-strict mode: warn but allow (snapshot import writes entries first,
        // then creates the engine).
        if Self::persistent_store_has_logical_entries(store)? {
            tracing::warn!("Creating fresh genesis over existing persistent store state: {reason}");
        }
        if require_recoverable_metadata {
            info!("No recoverable blockchain metadata found. Creating fresh genesis metadata.");
        } else {
            tracing::warn!(
                "No recoverable blockchain metadata found; creating fresh genesis metadata in non-strict mode: {reason}"
            );
        }
        let blockchain = Blockchain::with_genesis(Checkpoint::genesis_with_state_root(
            crate::genesis_root_for_addresses(genesis_addresses),
        ));
        // Persist the initial epoch state with genesis so later boots load
        // it directly (epoch loading has no fallback synthesis).
        store.save(
            Self::epoch_state_key(),
            &(
                blockchain.epoch(),
                blockchain.epoch_start_timestamp_ms(),
                blockchain.epoch_duration_ms(),
            ),
        )?;
        Ok(Arc::new(RwLock::new(blockchain)))
    }

    pub fn new_dir(dir: &str) -> Result<Self> {
        let persistent_store = Self::try_open_store(
            || PersistentStore::open_with_path(Some(std::path::PathBuf::from(dir))),
            &format!("at '{dir}'"),
        )?;
        Self::init(persistent_store, false)
    }

    /// Opens an engine backed by the requested directory without permitting an
    /// in-memory initialization. Administrative operations such as snapshot export
    /// must fail when the source database cannot be opened; otherwise they can
    /// silently export a newly initialized genesis state instead of the real
    /// node state.
    pub fn new_dir_required(dir: &str) -> Result<Self> {
        if cfg!(miri) {
            anyhow::bail!("persistent storage is unavailable under Miri");
        }

        let store = PersistentStore::open_with_path(Some(std::path::PathBuf::from(dir))).map_err(
            |error| anyhow::anyhow!("Failed to open required persistent store at '{dir}': {error}"),
        )?;
        Self::init(Some(Arc::new(store)), true)
    }

    pub fn new() -> Result<Self> {
        let persistent_store = Self::try_open_store(PersistentStore::open_default, "default")?;
        Self::init(persistent_store, Self::strict_persistence_required())
    }

    pub fn new_in_memory() -> Result<Self> {
        Self::init(None, false)
    }

    fn try_open_store<F>(opener: F, context: &str) -> Result<Option<Arc<PersistentStore>>>
    where
        F: FnOnce() -> Result<PersistentStore>,
    {
        if cfg!(miri) {
            Ok(None)
        } else {
            // No in-memory fallback: a failed store open is an error.
            // (In-memory engines are explicit via `new_in_memory`.)
            opener().map(|store| Some(Arc::new(store))).with_context(|| {
                format!(
                    "Failed to open {} persistent store in {} mode",
                    context,
                    Self::network_name()
                )
            })
        }
    }

    fn init(
        persistent_store: Option<Arc<PersistentStore>>,
        require_recoverable_metadata: bool,
    ) -> Result<Self> {
        let genesis_addresses = Self::load_or_init_genesis_addresses(&persistent_store)?;
        tracing::info!("Loading blockchain checkpoints");
        let blockchain = Self::load_blockchain(
            &persistent_store,
            require_recoverable_metadata,
            genesis_addresses,
        )?;
        if let Some(store) = &persistent_store
            && let Some(checkpoint) = store
                .load::<Checkpoint>(Self::pending_checkpoint_commit_key())
                .context("Failed to load pending checkpoint commit marker")?
        {
            let mut chain = blockchain
                .write()
                .invariant("blockchain lock poisoned while bootstrapping genesis");
            match checkpoint.sequence.cmp(&chain.height()) {
                std::cmp::Ordering::Greater => {
                    chain
                        .add_checkpoint_with_validation(checkpoint.clone(), true)
                        .context("Failed to recover checkpoint metadata from durable marker")?;
                    // The marker recovery must replay the epoch advance too:
                    // the checkpoint may have crossed a boundary, and the
                    // persisted epoch state still predates it.
                    chain.advance_epoch_to_timestamp(checkpoint.timestamp);
                }
                std::cmp::Ordering::Equal => {
                    anyhow::ensure!(
                        chain.latest_checkpoint().hash()? == checkpoint.hash()?,
                        "Pending checkpoint marker conflicts with persisted checkpoint {}",
                        checkpoint.sequence
                    );
                }
                std::cmp::Ordering::Less => anyhow::bail!(
                    "Pending checkpoint marker {} is behind persisted chain height {}",
                    checkpoint.sequence,
                    chain.height()
                ),
            }
            Self::persist_blockchain_snapshot_to_store(store, &chain)
                .context("Failed to recover blockchain metadata from durable checkpoint marker")?;
            drop(chain);
            store
                .delete(Self::pending_checkpoint_commit_key())
                .context("Failed to clear recovered checkpoint commit marker")?;
            tracing::warn!(
                checkpoint = checkpoint.sequence,
                "Recovered checkpoint metadata from durable state-commit marker"
            );
        }
        tracing::info!("Opening state database");
        let state = Self::load_state(&persistent_store, genesis_addresses)?;
        {
            // Startup is the canonical fail-closed boundary for inherited state.
            // Checkpoint execution re-checks after apply; repeating the same
            // full inventory scan before every checkpoint only adds latency.
            let mut state_guard =
                state.write().invariant("state lock poisoned while validating startup state");
            // StateManager::try_new already rebuilt derived indexes from
            // live objects and committed the rebuild (tombstoning stale
            // persisted lists), so the overlay is clean here. Rebuilding
            // again would only stage uncommitted index writes.
            state_guard
                .validate_no_lost_tokens_and_cache()
                .context("Startup state violates the no-lost-token invariant")?;
        }
        let shared_runtime_store = {
            let state_guard =
                state.read().invariant("state lock poisoned while bootstrapping schema");
            state_guard.store()
        };

        let workers = Self::runtime_worker_count()?;
        let mut runtime_pool = Vec::new();

        // Stamp startup synthesizes (system-module loads below) at the
        // latest committed checkpoint's timestamp, so they synthesize
        // `TxContext`s at the chain's current epoch after a restart
        // instead of genesis epoch 0. Per-transaction execution derives
        // its epoch from the checkpoint timestamp it is dispatched with.
        // Load the stored epoch state. No fallback: a persistent store
        // must carry epoch_state:v2 (written at genesis creation and with
        // every checkpoint commit); a missing entry means the database
        // predates stored epochs or is corrupt — fail closed and rebuild.
        // In-memory engines keep Blockchain::new()'s genesis defaults.
        let construction_epoch = {
            let mut chain =
                blockchain.write().invariant("blockchain lock poisoned while loading epoch state");
            if let Some(store) = &persistent_store {
                let (epoch, epoch_start, epoch_duration) = Self::load_epoch_state(store)?.context(
                    "missing persisted epoch state (epoch_state:v2); rebuild the database",
                )?;
                // A synthetic (0, 0) start at height > 1 can never be a
                // committed state: the first checkpoint rebases epoch 0's
                // start to its timestamp. Accepting it would make the next
                // commit advance epoch by now/duration (~25000).
                anyhow::ensure!(
                    !(epoch_start == 0
                        && chain.genesis_timestamp() == 0
                        && chain.height() > 1
                        && chain.latest_checkpoint().timestamp > 0),
                    "persisted epoch state is synthetic (epoch_start=0 at height {}); rebuild the database",
                    chain.height()
                );
                chain.set_epoch_state(epoch, epoch_start, epoch_duration);
                if let Some(count) = store
                    .load::<u64>(Self::transaction_count_key())
                    .context("Failed to load persisted transaction count")?
                {
                    chain.seed_lifetime_transaction_count(count);
                }
            }
            chain.epoch()
        };
        let construction_timestamp_ms = {
            let chain = blockchain
                .read()
                .invariant("blockchain lock poisoned while reading construction timestamp");
            chain.latest_checkpoint().timestamp
        };

        // Persistent nodes intentionally load framework bytecode from disk so
        // on-disk framework upgrades take effect. Only in-memory engines use
        // the embedded snapshot; tests use that snapshot too for determinism.
        let base_runtime = match if persistent_store.is_some() {
            MoveRuntime::new_with_kanari_natives_and_store_at_epoch(
                shared_runtime_store,
                construction_timestamp_ms,
                construction_epoch,
            )
        } else {
            MoveRuntime::new_with_kanari_natives_and_store_with_embedded_frameworks_at_epoch(
                shared_runtime_store,
                construction_timestamp_ms,
                construction_epoch,
            )
        } {
            Ok(rt) => rt,
            Err(e) => {
                log::error!("FATAL: Failed to initialize base MoveRuntime: {e}");
                anyhow::bail!("Failed to initialize runtime pool: {e}");
            }
        };

        log::info!("Initializing runtime pool with {workers} workers (independent VMs sharing DB)");
        let verbose_startup = Self::env_flag_enabled("KANARI_VERBOSE_STARTUP");
        tracing::info!(workers, "Move runtime pool initializing");
        runtime_pool.push(base_runtime.clone());

        for i in 1..workers {
            if verbose_startup {
                tracing::info!(worker = i + 1, workers, "Starting Move runtime worker");
            }
            match base_runtime.spawn_worker() {
                Ok(rt) => {
                    runtime_pool.push(rt);
                    if verbose_startup {
                        tracing::info!(worker = i + 1, workers, "Move runtime worker ready");
                    }
                }
                Err(e) => {
                    log::error!("Failed to spawn worker runtime #{i}: {e}");
                    anyhow::bail!("Failed to initialize runtime pool: {e}");
                }
            }
        }
        tracing::info!(workers = runtime_pool.len(), "Move runtime pool ready");
        // Verify committed state against the checkpoint root instead of
        // updating a DB-backed SMT inline, which made large checkpoints orders of
        // magnitude slower and is no longer part of the hot commit path.
        // Genesis is no exception: it pins the same canonical object root.
        {
            let (sequence, expected_root) = {
                let chain = blockchain
                    .read()
                    .invariant("blockchain lock poisoned while verifying startup root");
                let latest = chain.latest_checkpoint();
                latest.require_current_protocol()?;
                (latest.sequence, latest.state_root.clone())
            };
            let computed_root = state
                .read()
                .invariant("state lock poisoned while computing startup root")
                .try_compute_state_root()
                .context("Failed to compute canonical state root at startup")?;
            let expected_genesis_root = crate::genesis_root_for_addresses(genesis_addresses);
            let chain = blockchain
                .read()
                .invariant("blockchain lock poisoned while verifying genesis root");
            let genesis = chain.get_checkpoint(0).context("Genesis checkpoint is missing")?;
            if genesis.state_root != expected_genesis_root {
                anyhow::bail!(
                    "Legacy genesis root detected; rebuild the database instead of migrating roots: persisted={} expected={}",
                    hex::encode(&genesis.state_root),
                    hex::encode(&expected_genesis_root)
                );
            }
            ensure!(
                computed_root == expected_root,
                "Persistent state root mismatch at startup (checkpoint={}): computed={} checkpoint={}",
                sequence,
                hex::encode(&computed_root),
                hex::encode(&expected_root)
            );
            if let Some(first) = chain.get_checkpoint(1) {
                ensure!(
                    first.prev_checkpoint_hash == genesis.hash()?,
                    "Checkpoint one does not chain from the canonical genesis checkpoint"
                );
            }
        }
        // Staged framework bytes are the effective module view for this run.
        // Fold them into the live overlay only AFTER the persisted checkpoint
        // root has been verified, so startup never compares a new framework
        // against an old checkpoint. The next checkpoint commits this overlay.
        {
            let mut state_guard =
                state.write().invariant("state lock poisoned while applying staged framework");
            state_guard
                .apply_pending_framework_updates()
                .context("Failed to apply staged framework upgrade at startup")?;
        }

        tracing::info!("Preparing mempool, proof cache, and authority defaults");

        let mempool = Arc::new(RwLock::new(MempoolState::default()));
        let proof_cache_capacity = NonZeroUsize::new(DEFAULT_PROOF_CACHE_CAPACITY)
            .ok_or_else(|| anyhow::anyhow!("proof cache capacity must be non-zero"))?;
        let proof_cache = Arc::new(RwLock::new(LruCache::new(proof_cache_capacity)));

        // Deterministic dev signing key so single-authority checkpoints are cert-signed.
        let dev_signing = ed25519_dalek::SigningKey::from_bytes(&[7u8; 32]);
        let dev_pk = dev_signing.verifying_key().to_bytes().to_vec();
        let authority_id = format!("0x{}", hex::encode(&dev_pk));
        let authorities = vec![authority_id.clone()];
        let mut consensus_public_keys = BTreeMap::new();
        consensus_public_keys.insert(authority_id.clone(), dev_pk);

        tracing::warn!(
            "SINGLE-AUTHORITY MODE: Only one authority configured. This is suitable for \
             development and testing only. Production deployments MUST use multiple \
             authorities with DAG consensus to prevent equivocation and ensure safety. \
             Trust assumptions in this mode: the KANARI TreasuryCap (mint authority) \
             is held by dev address {} and all gas fees accrue to DAO collector {}; \
             whoever controls those keys controls minting and fee custody. Set \
             KANARI_REQUIRE_MULTI_AUTHORITY=1 to refuse checkpoint production until \
             multiple authorities are configured.",
            genesis_addresses.dev().to_hex_literal(),
            genesis_addresses.dao().to_hex_literal()
        );

        let engine = Self {
            blockchain,
            state,
            mempool,
            invalid_pending_drop_count: Arc::new(std::sync::atomic::AtomicU64::new(0)),
            blockstm_reexecuted_txs: Arc::new(std::sync::atomic::AtomicU64::new(0)),
            blockstm_serial_retry_txs: Arc::new(std::sync::atomic::AtomicU64::new(0)),
            persistent_store,
            genesis_addresses,
            runtime_pool,
            proof_cache,
            dag_engine: Arc::new(RwLock::new(None)),
            dag_engine_epoch: Arc::new(std::sync::atomic::AtomicU64::new(0)),
            authority_id,
            authorities,
            consensus_signing_key: Some(dev_signing),
            consensus_public_keys,
            pending_quorum_checkpoint: Arc::new(RwLock::new(None)),
            epoch_committees: Arc::new(RwLock::new(Vec::new())),
            observed_network_height: Arc::new(std::sync::atomic::AtomicU64::new(0)),
        };

        let loaded_pending = engine.reload_persisted_pending_transactions()?;
        if loaded_pending > 0 {
            info!("Reloaded {loaded_pending} persisted pending transactions");
        }

        let stats = engine.get_stats();
        tracing::info!(
            height = stats.height,
            txs = stats.total_transactions,
            owners = stats.total_owners,
            pending = stats.pending_transactions,
            "Kanari engine ready"
        );
        Ok(engine)
    }

    /// Deployment genesis addresses fixed at this chain's genesis creation.
    #[must_use]
    pub fn genesis_addresses(&self) -> GenesisAddresses {
        self.genesis_addresses
    }

    fn runtime_worker_count() -> Result<usize> {
        // Runtime workers are a local execution resource knob: results are
        // collected by canonical input index and state writes are serialized,
        // so this value cannot change roots, tx order, quorum, or replay.
        // A present-but-invalid setting is a configuration error, not a
        // reason to silently use a different value.
        if let Ok(raw) = std::env::var("KANARI_RUNTIME_WORKERS") {
            let value: usize = raw
                .trim()
                .parse()
                .with_context(|| format!("Invalid KANARI_RUNTIME_WORKERS='{raw}'"))?;
            anyhow::ensure!(value > 0, "KANARI_RUNTIME_WORKERS must be positive");
            return Ok(value.min(MAX_RUNTIME_WORKERS));
        }

        Ok(num_cpus::get().clamp(1, DEFAULT_MAX_RUNTIME_WORKERS))
    }

    fn load_blockchain(
        store: &Option<Arc<PersistentStore>>,
        require_recoverable_metadata: bool,
        genesis_addresses: GenesisAddresses,
    ) -> Result<Arc<RwLock<Blockchain>>> {
        if let Some(store) = store {
            // A present JSON snapshot must load and decode. Corruption is an
            // error, never a silent switch to another source. An absent
            // snapshot goes to authoritative recovery below.
            if let Some(json) = store
                .load::<Vec<u8>>(Self::blockchain_json_key())
                .context("Failed to load JSON blockchain metadata")?
            {
                let mut blockchain = serde_json::from_slice::<Blockchain>(&json)
                    .context("Failed to decode JSON blockchain metadata")?;
                // Restore genesis before any `height()` call: an older snapshot
                // may have an empty checkpoint list and `height()` has a
                // non-empty invariant (it would panic instead of recovering).
                let genesis_restored = blockchain.ensure_genesis_retained();
                // A stale JSON snapshot must not shadow newer per-checkpoint
                // metadata (the JSON blob is only refreshed on the snapshot
                // path, so it can lag behind the real height).
                let metadata_height = Self::recover_checkpoint_sequences_from_store(store)?
                    .last()
                    .copied()
                    .unwrap_or(0);
                if blockchain.height() < metadata_height {
                    tracing::warn!(
                        json_height = blockchain.height(),
                        metadata_height,
                        "Ignoring stale JSON blockchain metadata in favor of checkpoint metadata"
                    );
                } else {
                    Self::hydrate_blockchain_transactions(store, &mut blockchain)
                        .context("Failed to hydrate blockchain transactions")?;
                    info!(
                        "Successfully loaded JSON blockchain metadata (height: {}, checkpoints: {})",
                        blockchain.height(),
                        blockchain.dag_checkpoints.len()
                    );
                    blockchain.rebuild_tx_hash_index();
                    // Same replay seed as the checkpoint-store path: the
                    // retained window is bounded, so the persisted recent
                    // hash index must be loaded or a restart re-admits old
                    // transactions.
                    if let Some(hashes) = store
                        .load::<Vec<Vec<u8>>>(Self::recent_transaction_hashes_key())
                        .context("Failed to load recent transaction index during recovery")?
                    {
                        blockchain.seed_executed_tx_hashes(hashes);
                    }
                    if genesis_restored {
                        tracing::warn!(
                            "Restored deterministic genesis checkpoint missing from persisted retention"
                        );
                        Self::persist_blockchain_snapshot_to_store(store, &blockchain)
                            .context("Failed to persist restored genesis checkpoint")?;
                    }
                    return Ok(Arc::new(RwLock::new(blockchain)));
                }
            }

            // Legacy `BLOCKCHAIN_KEY` BCS blobs are no longer read: no
            // current writer produces them (per-checkpoint metadata + tx
            // batches are the authoritative persistence, rebuilt by the
            // recovery path below). A store holding only a legacy blob has
            // a pre-pin genesis and is refused by the fresh-genesis root
            // check with reset guidance.
            if let Some(blockchain) = Self::recover_blockchain_from_checkpoint_store(store)? {
                Self::persist_blockchain_snapshot_to_store(store, &blockchain)
                    .context("Failed to repersist recovered blockchain snapshot")?;
                info!(
                    "Recovered blockchain from checkpoint metadata (height: {}, checkpoints: {})",
                    blockchain.height(),
                    blockchain.dag_checkpoints.len()
                );
                Ok(Arc::new(RwLock::new(blockchain)))
            } else {
                Self::fresh_genesis_if_allowed(
                    store,
                    "no blockchain metadata or checkpoint recovery records were present",
                    require_recoverable_metadata,
                    genesis_addresses,
                )
            }
        } else {
            info!("Running in-memory mode: No persistent store provided for blockchain.");
            Ok(Arc::new(RwLock::new(Blockchain::new())))
        }
    }

    fn load_state(
        store: &Option<Arc<PersistentStore>>,
        genesis_addresses: GenesisAddresses,
    ) -> Result<Arc<RwLock<StateManager>>> {
        let store = match store.clone() {
            Some(store) => store,
            None => Arc::new(PersistentStore::open_in_memory()?),
        };
        info!("Initializing StateManager with persistent store support (RocksDB)");
        Ok(Arc::new(RwLock::new(StateManager::try_new_with_genesis_addresses(
            store,
            genesis_addresses,
        )?)))
    }
}
