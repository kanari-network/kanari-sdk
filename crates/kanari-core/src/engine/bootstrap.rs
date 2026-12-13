// Copyright (c) KanariNetwork, Inc.
// SPDX-License-Identifier: Apache-2.0

//! Blockchain engine bootstrap and initialization logic.
//! This module contains the logic for bootstrapping the blockchain engine, including loading the blockchain and state from persistent storage, initializing the Move runtime pool, and ensuring that the state root matches the expected checkpoint root. It also handles recovery from checkpoint metadata and ensures that the engine is ready to process transactions and checkpoints.
//!
//! The bootstrap process is designed to be robust and fail-safe, ensuring that the engine can recover from crashes or restarts without losing consistency. It verifies the integrity of the state and blockchain metadata, and it can create a fresh genesis state if necessary, while respecting the requirements for recoverable metadata.
//!
use super::{
    Arc, BTreeMap, Blockchain, BlockchainEngine, CHECKPOINT_METADATA_JSON_KEY_PREFIX,
    CHECKPOINT_METADATA_KEY_PREFIX, CHECKPOINT_TRANSACTIONS_KEY_PREFIX, Checkpoint, Context,
    DEFAULT_AUTHORITY_ID, DEFAULT_MAX_RUNTIME_WORKERS, DEFAULT_PROOF_CACHE_CAPACITY,
    GenesisAddresses, LruCache, MAX_RUNTIME_WORKERS, MempoolState, MoveRuntime, NonZeroUsize,
    PersistentStore, Result, RwLock, StateManager, ensure, error, info, num_cpus,
};

impl BlockchainEngine {
    fn recover_checkpoint_sequences_from_store(store: &PersistentStore) -> Result<Vec<u64>> {
        let mut sequences = store
            .logical_entries()
            .context("Failed to scan persistent store for checkpoint recovery")?
            .into_iter()
            .filter_map(|(key, _)| {
                let key = String::from_utf8(key).ok()?;
                let sequence = key
                    .strip_prefix(CHECKPOINT_METADATA_KEY_PREFIX)
                    .or_else(|| key.strip_prefix(CHECKPOINT_METADATA_JSON_KEY_PREFIX))
                    .or_else(|| key.strip_prefix(CHECKPOINT_TRANSACTIONS_KEY_PREFIX))
                    .and_then(|rest| rest.strip_prefix('/'))?;
                sequence.parse::<u64>().ok()
            })
            .collect::<Vec<_>>();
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

        // Always seed from the canonical genesis: a database created under
        // a previous framework genesis (different canonical root) fails
        // the first checkpoint's prev-hash check below, recovery returns
        // None, and startup refuses with a reset instruction. There is no
        // legacy-boot opt-in: framework genesis changes require a rebuild.
        let mut blockchain = Blockchain::new();
        for sequence in checkpoint_sequences {
            if sequence == 0 {
                continue;
            }
            let mut checkpoint = if let Some(checkpoint) =
                Self::load_checkpoint_metadata(store, sequence)
            {
                checkpoint
            } else {
                let Some(transactions) = Self::load_checkpoint_transactions(store, sequence) else {
                    tracing::error!(
                        checkpoint = sequence,
                        "Checkpoint recovery entry had neither metadata nor transactions"
                    );
                    return Ok(None);
                };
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
                && let Some(transactions) = Self::load_checkpoint_transactions(store, sequence)
            {
                checkpoint.transactions = transactions;
            }

            if let Err(error) = blockchain.add_checkpoint_with_validation(checkpoint, true) {
                tracing::error!(
                    checkpoint = sequence,
                    "Failed to recover checkpoint from metadata store: {}",
                    error
                );
                return Ok(None);
            }
        }

        blockchain.rebuild_tx_hash_index();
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
        Ok(Arc::new(RwLock::new(Blockchain::new())))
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
            match opener() {
                Ok(store) => Ok(Some(Arc::new(store))),
                Err(e) => {
                    if Self::strict_persistence_required() {
                        anyhow::bail!(
                            "Failed to open {} persistent store in {} mode: {}",
                            context,
                            Self::network_name(),
                            e
                        );
                    }
                    tracing::warn!(
                        "Failed to open {} persistent store: {}. Falling back to in-memory mode.",
                        context,
                        e
                    );
                    Ok(None)
                }
            }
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
            let mut chain = blockchain.write().unwrap_or_else(|poisoned| {
                log::error!("Blockchain lock poisoned while bootstrapping genesis; recovering...");
                poisoned.into_inner()
            });
            match checkpoint.sequence.cmp(&chain.height()) {
                std::cmp::Ordering::Greater => {
                    chain
                        .add_checkpoint_with_validation(checkpoint.clone(), true)
                        .context("Failed to recover checkpoint metadata from durable marker")?;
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
            let mut state_guard = state.write().unwrap_or_else(std::sync::PoisonError::into_inner);
            // StateManager::try_new already rebuilt derived indexes from
            // live objects and committed the rebuild (tombstoning stale
            // persisted lists), so the overlay is clean here. Rebuilding
            // again would only stage uncommitted index writes.
            state_guard
                .validate_no_lost_tokens_and_cache()
                .context("Startup state violates the no-lost-token invariant")?;
        }
        let shared_runtime_store = {
            let state_guard = state.read().unwrap_or_else(|poisoned| {
                log::error!("State lock poisoned while bootstrapping schema; recovering...");
                poisoned.into_inner()
            });
            state_guard.store()
        };

        let workers = Self::runtime_worker_count();
        let mut runtime_pool = Vec::new();

        // Stamp startup synthesizes (system-module loads below) at the
        // latest committed checkpoint's timestamp, so they synthesize
        // `TxContext`s at the chain's current epoch after a restart
        // instead of genesis epoch 0. Per-transaction execution derives
        // its epoch from the checkpoint timestamp it is dispatched with.
        // Load the stored epoch state, migrating pre-epoch stores by
        // scheduling from the genesis anchor through the latest
        // checkpoint timestamp (the value derivation produced before
        // stored epochs existed), then persist the migrated state.
        let construction_epoch = {
            let mut chain = blockchain.write().unwrap_or_else(std::sync::PoisonError::into_inner);
            match persistent_store.as_ref().and_then(|store| Self::load_epoch_state(store)) {
                Some((epoch, epoch_start, epoch_duration)) => {
                    chain.set_epoch_state(epoch, epoch_start, epoch_duration)
                }
                None => {
                    let genesis_timestamp = chain.genesis_timestamp();
                    let latest_timestamp = chain.latest_checkpoint().timestamp;
                    chain.set_epoch_state(
                        kanari_types::tx_context::TxContextModule::DEFAULT_EPOCH,
                        genesis_timestamp,
                        kanari_types::protocol::EPOCH_DURATION_MS,
                    );
                    chain.advance_epoch_to_timestamp(latest_timestamp);
                    if let Some(store) = &persistent_store {
                        store.save(
                            Self::epoch_state_key(),
                            &(
                                chain.epoch(),
                                chain.epoch_start_timestamp_ms(),
                                chain.epoch_duration_ms(),
                            ),
                        )?;
                    }
                }
            }
            chain.epoch()
        };
        let construction_timestamp_ms = {
            let chain = blockchain.read().unwrap_or_else(std::sync::PoisonError::into_inner);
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
                let chain = blockchain.read().unwrap_or_else(std::sync::PoisonError::into_inner);
                let latest = chain.latest_checkpoint();
                (latest.sequence, latest.state_root.clone())
            };
            let computed_root = state
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .try_compute_state_root()
                .context("Failed to compute canonical state root at startup")?;
            let expected_genesis_root = crate::genesis_root_for_addresses(genesis_addresses);
            let chain = blockchain.read().unwrap_or_else(std::sync::PoisonError::into_inner);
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
        tracing::info!("Preparing mempool, proof cache, and authority defaults");

        let mempool = Arc::new(RwLock::new(MempoolState::default()));
        let proof_cache_capacity = NonZeroUsize::new(DEFAULT_PROOF_CACHE_CAPACITY)
            .ok_or_else(|| anyhow::anyhow!("proof cache capacity must be non-zero"))?;
        let proof_cache = Arc::new(RwLock::new(LruCache::new(proof_cache_capacity)));

        let authority_id = DEFAULT_AUTHORITY_ID.to_string();
        let authorities = vec![authority_id.clone()];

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
            persistent_store,
            genesis_addresses,
            runtime_pool,
            proof_cache,
            dag_engine: Arc::new(RwLock::new(None)),
            authority_id,
            authorities,
            consensus_signing_key: None,
            consensus_public_keys: BTreeMap::new(),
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

    fn runtime_worker_count() -> usize {
        // Runtime workers are a local execution resource knob: results are
        // collected by canonical input index and state writes are serialized,
        // so this value cannot change roots, tx order, quorum, or replay.
        if let Ok(raw) = std::env::var("KANARI_RUNTIME_WORKERS") {
            match raw.trim().parse::<usize>() {
                Ok(value) if value > 0 => return value.min(MAX_RUNTIME_WORKERS),
                _ => tracing::warn!(
                    "Ignoring invalid KANARI_RUNTIME_WORKERS='{}'. Using default.",
                    raw
                ),
            }
        }

        num_cpus::get().clamp(1, DEFAULT_MAX_RUNTIME_WORKERS)
    }

    fn load_blockchain(
        store: &Option<Arc<PersistentStore>>,
        require_recoverable_metadata: bool,
        genesis_addresses: GenesisAddresses,
    ) -> Result<Arc<RwLock<Blockchain>>> {
        if let Some(store) = store {
            match store.load::<Vec<u8>>(Self::blockchain_json_key()) {
                Ok(Some(json)) => match serde_json::from_slice::<Blockchain>(&json) {
                    Ok(mut blockchain) => {
                        let genesis_restored = blockchain.ensure_genesis_retained();
                        Self::hydrate_blockchain_transactions(store, &mut blockchain);
                        info!(
                            "Successfully loaded JSON blockchain metadata (height: {}, checkpoints: {})",
                            blockchain.height(),
                            blockchain.dag_checkpoints.len()
                        );
                        blockchain.rebuild_tx_hash_index();
                        if genesis_restored {
                            tracing::warn!(
                                "Restored deterministic genesis checkpoint missing from persisted retention"
                            );
                            if let Err(error) =
                                Self::persist_blockchain_snapshot_to_store(store, &blockchain)
                            {
                                tracing::warn!(
                                    "Failed to persist restored genesis checkpoint: {}",
                                    error
                                );
                            }
                        }
                        return Ok(Arc::new(RwLock::new(blockchain)));
                    }
                    Err(error) => {
                        error!("Failed to decode JSON blockchain metadata: {error}");
                    }
                },
                Ok(None) => {}
                Err(error) => {
                    error!("Failed to load JSON blockchain metadata: {error}");
                }
            }

            // Legacy `BLOCKCHAIN_KEY` BCS blobs are no longer read: no
            // current writer produces them (per-checkpoint metadata + tx
            // batches are the authoritative persistence, rebuilt by the
            // recovery path below). A store holding only a legacy blob has
            // a pre-pin genesis and is refused by the fresh-genesis root
            // check with reset guidance.
            if let Some(blockchain) = Self::recover_blockchain_from_checkpoint_store(store)? {
                if let Err(error) = Self::persist_blockchain_snapshot_to_store(store, &blockchain) {
                    tracing::warn!(
                        "Recovered blockchain but failed to repersist normalized snapshot: {}",
                        error
                    );
                }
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
