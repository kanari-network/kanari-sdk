// Copyright (c) KanariNetwork, Inc.
// SPDX-License-Identifier: Apache-2.0

//! DAG vertex transport type and DAG engine backed by mysticeti.
//!
//! [`DagVertex`] is a kanari-specific transport type that carries kanari
//! transactions over the network. All core DAG logic uses mysticeti types
//! (`mysticeti_dag::Block`, `mysticeti_consensus::protocol::Protocol`, etc.)
//! directly — no custom DAG wrappers.

use anyhow::{Context, Result};
use kanari_types::error::{KanariUnwrapExt, RwLockExt};
use kanari_types::protocol::{MAX_DAG_VERTEX_TRANSACTION_BYTES, MAX_DAG_VERTEX_TRANSACTIONS};
use log::info;
use mysticeti_consensus::{
    committer::Committer as MysticetiCommitter,
    protocol::{
        ConsensusProtocol as MysticetiConsensusProtocol, Protocol as MysticetiRuntimeProtocol,
    },
};
use mysticeti_dag::{
    authority::Authority as MysticetiAuthority,
    block::{
        Block, BlockReference as MysticetiBlockReference, RoundNumber as MysticetiRound,
        transaction::Transaction as MysticetiTransaction,
    },
    committee::{AuthorityInfo as MysticetiAuthorityInfo, Committee as MysticetiCommittee},
    consensus::{CommittedSubDag as MysticetiCommittedSubDag, Linearizer as MysticetiLinearizer},
    context::TokioCtx as MysticetiTokioCtx,
    core::{Core as MysticetiCore, block_handler::RealBlockHandler as MysticetiBlockHandler},
    crypto::{
        AsBytes, CryptoEngine as MysticetiCryptoEngine, PublicKey as MysticetiPublicKey,
        Signer as MysticetiSigner,
    },
    data::Data as MysticetiBlockData,
    metrics::Metrics as MysticetiMetrics,
    storage::Storage as MysticetiStorage,
};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::num::NonZeroUsize;
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};
use tokio::sync::mpsc;

use crate::consensus::Checkpoint;
use kanari_types::event::Event;
use kanari_types::hash::blake3;
use kanari_types::transaction::SignedTransaction;

use super::{BlockchainEngine, DAG_CHAIN_ID, DAG_CLEANUP_INTERVAL_SECS, NANOS_PER_MILLISECOND};

// ---------------------------------------------------------------------------
// Kanari-specific DAG transport type
// ---------------------------------------------------------------------------

/// A DAG vertex for network transport.
///
/// This is a kanari-specific type that carries kanari [`SignedTransaction`]s
/// so they can be serialised (BCS) and exchanged over gossip.  The core DAG
/// engine inside `DagEngine` uses `mysticeti_dag::Block` directly.
///
/// Each parent entry is `(author_hex_id, digest)` — the authority ID of the
/// parent vertex author and its 32-byte digest. This allows the receiving node
/// to reconstruct full mysticeti `BlockReference`s when feeding the vertex
/// into mysticeti's DAG storage.
pub type DagVertexReference = (String, u64, [u8; 32]);
const MAX_SYNC_MISSING_PARENT_REFERENCES: usize = 256;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DagVertex {
    pub id: [u8; 32],
    pub round: u64,
    pub author: String,
    pub chain_id: String,
    pub parents: Vec<DagVertexReference>,
    pub transactions: Arc<[SignedTransaction]>,
    pub timestamp: u64,
    pub signature: Vec<u8>,
    /// Canonical serialized encoding of the signed native Mysticeti block.
    #[serde(default)]
    pub native_block: Vec<u8>,
    #[serde(skip)]
    pub cached_serialized_data: Option<Vec<u8>>,
}

impl DagVertex {
    /// Creates a new DAG vertex with the given parameters.
    pub fn new<T>(
        round: u64,
        author: String,
        chain_id: String,
        parents: Vec<(String, u64, [u8; 32])>,
        transactions: T,
        timestamp: u64,
    ) -> Self
    where
        T: Into<Arc<[SignedTransaction]>>,
    {
        Self {
            id: [0u8; 32],
            round,
            author,
            chain_id,
            parents,
            transactions: transactions.into(),
            timestamp,
            signature: Vec::new(),
            native_block: Vec::new(),
            cached_serialized_data: None,
        }
    }

    /// Cache the exact BCS representation once. The field is `#[serde(skip)]`,
    /// so serializing the vertex to populate it cannot recurse, and sync/size
    /// checks can reuse the bytes instead of re-encoding the whole vertex.
    fn cache_serialized_bytes(&mut self) -> anyhow::Result<()> {
        if self.cached_serialized_data.is_none() {
            self.cached_serialized_data = Some(bcs::to_bytes(&*self)?);
        }
        Ok(())
    }
}

fn serialized_dag_vertex_bcs_size(vertex: &DagVertex) -> Result<usize> {
    bcs::serialized_size(vertex).context("Failed to size DAG vertex BCS")
}

// ---------------------------------------------------------------------------
// Checkpoint production info (public API)
// ---------------------------------------------------------------------------

/// Outcome of producing a single DAG vertex.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct CheckpointProductionInfo {
    pub vertex_id: String,
    pub round: u64,
    pub tx_count: usize,
    pub executed: usize,
    pub failed: usize,
    pub events: Vec<Event>,
    pub checkpoint: Option<CheckpointInfo>,
    pub vertex: Option<DagVertex>,
}

/// Summary of a committed checkpoint, returned as part of vertex production.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct CheckpointInfo {
    pub sequence: u64,
    pub vertex_count: usize,
    pub tx_count: usize,
}

// ---------------------------------------------------------------------------
// DAG production policy (public API)
// ---------------------------------------------------------------------------

/// Parameters controlling when the engine should produce or wait for a new
/// DAG vertex in the current round.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DagProductionPolicy {
    pub current_round: u64,
    pub parent_round: u64,
    pub target_round: u64,
    pub parent_ids: Vec<[u8; 32]>,
    pub parent_authors: Vec<String>,
    pub missing_parent_authors: Vec<String>,
    pub parent_author_count: usize,
    pub quorum_size: usize,
}

impl DagProductionPolicy {
    /// Returns whether the engine should wait for a quorum in the current round.
    #[must_use]
    pub const fn should_wait_for_current_round_quorum(&self) -> bool {
        self.current_round > 0
            && self.parent_round == self.current_round
            && self.parent_author_count < self.quorum_size
    }
}

// ---------------------------------------------------------------------------
// Mysticeti backend — thin wrapper around mysticeti's `Core`
// ---------------------------------------------------------------------------

struct MysticetiBackend {
    /// Retained so DAG-internal series can be rendered into the node's
    /// Prometheus export alongside the facade metrics.
    metrics: Arc<MysticetiMetrics>,
    core: MysticetiCore<MysticetiTokioCtx, MysticetiCommitter>,
    transaction_sender: mpsc::Sender<Vec<MysticetiTransaction>>,
    protocol: MysticetiRuntimeProtocol,
    /// Canonical ordered list of kanari authority IDs (hex).
    authorities: Vec<String>,
    committee: Arc<MysticetiCommittee>,
    linearizer: MysticetiLinearizer,
    submitted_tx_hashes: HashSet<Vec<u8>>,
    pending_committed_subdags: Vec<MysticetiCommittedSubDag>,
    last_cleanup: Instant,
}

impl MysticetiBackend {
    fn block_to_vertex(&self, block: &MysticetiBlockData<Block>) -> Result<DagVertex> {
        let author = self
            .authorities
            .get(block.author().index())
            .cloned()
            .ok_or_else(|| anyhow::anyhow!("Unknown Mysticeti block author"))?;
        let parents = block
            .includes()
            .iter()
            .map(|reference| {
                let parent_author = self
                    .authorities
                    .get(reference.authority.index())
                    .cloned()
                    .ok_or_else(|| anyhow::anyhow!("Unknown Mysticeti parent author"))?;
                Ok((parent_author, reference.round, mysticeti_reference_to_vertex_id(reference)))
            })
            .collect::<Result<Vec<_>>>()?;
        let transactions = block
            .transactions()
            .iter()
            .map(|transaction| {
                bcs::from_bytes(transaction.as_bytes())
                    .context("Mysticeti transaction is not a SignedTransaction")
            })
            .collect::<Result<Vec<SignedTransaction>>>()?;
        let mut vertex = DagVertex::new(
            block.round(),
            author,
            DAG_CHAIN_ID.to_string(),
            parents,
            transactions,
            block.timestamp_ns() / NANOS_PER_MILLISECOND,
        );
        vertex.id = mysticeti_reference_to_vertex_id(block.reference());
        vertex.signature = block.signature().as_ref().to_vec();
        vertex.native_block = block.serialized_bytes().to_vec();
        vertex.cache_serialized_bytes()?;
        Ok(vertex)
    }

    fn new(
        local_authority: &str,
        authorities: Vec<String>,
        local_signing_key: &ed25519_dalek::SigningKey,
        authority_public_keys: &BTreeMap<String, Vec<u8>>,
        wal_dir: Option<std::path::PathBuf>,
    ) -> Result<Self> {
        anyhow::ensure!(!authorities.is_empty(), "Mysticeti committee cannot be empty");
        let local_index =
            authorities.iter().position(|authority| authority == local_authority).ok_or_else(
                || anyhow::anyhow!("Local authority {local_authority} is not in committee"),
            )?;
        let local_authority = MysticetiAuthority::new(local_index as u64);
        let committee_members = authorities
            .iter()
            .map(|authority_id| {
                let bytes: [u8; 32] = authority_public_keys
                    .get(authority_id)
                    .ok_or_else(|| {
                        anyhow::anyhow!("Missing consensus public key for {authority_id}")
                    })?
                    .as_slice()
                    .try_into()
                    .map_err(|_| {
                        anyhow::anyhow!("Invalid consensus public key length for {authority_id}")
                    })?;
                let public_key = MysticetiPublicKey::from_bytes(bytes).map_err(|e| {
                    anyhow::anyhow!("Invalid consensus public key for {authority_id}: {e}")
                })?;
                Ok(MysticetiAuthorityInfo::new(1, public_key))
            })
            .collect::<Result<Vec<_>>>()?;
        let committee = MysticetiCommittee::new(committee_members);
        let authority_count = committee.len();
        let protocol_config = MysticetiConsensusProtocol::Mysticeti {
            leader_count: NonZeroUsize::new(authority_count.clamp(1, 2))
                .context("Mysticeti leader count must be non-zero")?,
        };
        let protocol = protocol_config
            .to_protocol(&committee)
            .map_err(|e| anyhow::anyhow!("Failed to build Mysticeti protocol: {e}"))?;
        let metrics = MysticetiMetrics::new_for_test(committee.len());
        let (storage, recovered) = if let Some(wal_dir) = wal_dir {
            std::fs::create_dir_all(&wal_dir)
                .context("Failed to create Mysticeti WAL directory")?;
            let wal_path = wal_dir.join(format!("mysticeti-{}.wal", local_authority.as_u64()));
            MysticetiStorage::open(local_authority, wal_path, metrics.clone(), committee.as_ref())
                .context("Failed to open persistent Mysticeti WAL")?
        } else {
            MysticetiStorage::ephemeral(local_authority, metrics.clone(), committee.as_ref())
        };
        let (block_handler, transaction_sender) =
            MysticetiBlockHandler::<MysticetiTokioCtx>::new(metrics.clone());
        // Re-derive protocol config for the committer to avoid consuming `protocol`
        // (Protocol does not implement Clone).
        let committer_protocol = protocol_config.to_protocol(&committee).map_err(|e| {
            anyhow::anyhow!("Failed to build Mysticeti protocol for committer: {e}")
        })?;
        let committer = MysticetiCommitter::new(
            committee.clone(),
            storage.block_reader().clone(),
            committer_protocol,
        );
        let metrics_for_export = metrics.clone();
        let mut core = MysticetiCore::open(
            block_handler,
            local_authority,
            committee.clone(),
            metrics,
            storage,
            recovered,
            // Durability: own blocks and commit records are fsynced. A
            // checkpoint acknowledged to the chain DB must not be re-decided
            // after a power loss.
            true,
            committer,
            MysticetiCryptoEngine::enabled(MysticetiSigner::from_bytes(
                local_signing_key.to_bytes(),
            )),
        );
        let mut linearizer = MysticetiLinearizer::new();
        linearizer.committed = core.take_recovered_committed_blocks();

        Ok(Self {
            metrics: metrics_for_export,
            core,
            transaction_sender,
            protocol,
            authorities,
            committee,
            linearizer,
            submitted_tx_hashes: HashSet::new(),
            pending_committed_subdags: Vec::new(),
            // The standard Mysticeti NetworkSyncer runs Core::cleanup every
            // ten seconds. This wrapper drives Core directly, so mirror that
            // maintenance task from the first producer tick.
            // `checked_sub` can fail on a freshly booted machine whose
            // monotonic-origin uptime is shorter than the cleanup interval;
            // fall back to "now" (first cleanup simply happens later).
            last_cleanup: Instant::now()
                .checked_sub(Duration::from_secs(DAG_CLEANUP_INTERVAL_SECS))
                .unwrap_or_else(Instant::now),
        })
    }

    fn cleanup_if_due(&mut self) {
        let cleanup_interval = Duration::from_secs(DAG_CLEANUP_INTERVAL_SECS);
        if self.last_cleanup.elapsed() >= cleanup_interval {
            self.core.cleanup();
            self.last_cleanup = Instant::now();
        }
    }

    fn propose_block(
        &mut self,
        transactions: &[SignedTransaction],
        _timestamp_ms: u64,
    ) -> Result<Option<MysticetiBlockSummary>> {
        self.cleanup_if_due();
        let mut candidates = Vec::new();
        let mut new_transactions = Vec::new();
        let mut transaction_bytes = 0usize;
        for tx in transactions {
            let hash = tx.transaction_hash().to_vec();
            if self.submitted_tx_hashes.contains(&hash) {
                continue;
            }
            if candidates.len() == MAX_DAG_VERTEX_TRANSACTIONS {
                break;
            }

            let native_transaction = signed_tx_to_mysticeti_transaction(tx)?;
            let transaction_size = native_transaction.as_bytes().len();
            anyhow::ensure!(
                transaction_size <= MAX_DAG_VERTEX_TRANSACTION_BYTES,
                "DAG transaction payload is {transaction_size} bytes, exceeds per-vertex limit {MAX_DAG_VERTEX_TRANSACTION_BYTES}"
            );
            let next_transaction_bytes = transaction_bytes
                .checked_add(transaction_size)
                .context("DAG vertex transaction byte count overflow")?;
            if next_transaction_bytes > MAX_DAG_VERTEX_TRANSACTION_BYTES {
                break;
            }

            transaction_bytes = next_transaction_bytes;
            candidates.push((tx, hash));
            new_transactions.push(native_transaction);
        }
        if !new_transactions.is_empty() {
            for (_, hash) in &candidates {
                self.submitted_tx_hashes.insert(hash.clone());
            }
            if let Err(error) = self.transaction_sender.try_send(new_transactions) {
                for (_, hash) in &candidates {
                    self.submitted_tx_hashes.remove(hash);
                }
                anyhow::bail!("Failed to submit transactions to Mysticeti Core: {error}");
            }
        }

        self.core.drain_submitted_transactions();
        let Some(block) = self.core.try_new_block() else {
            // The drain moved these transactions into Mysticeti's internal
            // pending queue. Keep the admission markers until commit;
            // re-submitting on every threshold-clock stall fills the bounded
            // channel with duplicates and can starve DAG rejoins.
            return Ok(None);
        };
        let reference = *block.reference();
        let block_transactions = block
            .transactions()
            .iter()
            .map(|transaction| {
                bcs::from_bytes(transaction.as_bytes())
                    .context("Proposed Mysticeti transaction is not a SignedTransaction")
            })
            .collect::<Result<Vec<SignedTransaction>>>()?;
        let parents: Vec<(String, u64, [u8; 32])> = block
            .includes()
            .iter()
            .map(|block_ref| {
                let digest = mysticeti_reference_to_vertex_id(block_ref);
                let author_id = self
                    .authorities
                    .get(block_ref.authority.index())
                    .cloned()
                    .unwrap_or_else(|| format!("auth{}", block_ref.authority.index() + 1));
                (author_id, block_ref.round, digest)
            })
            .collect();
        Ok(Some(MysticetiBlockSummary {
            vertex_id: mysticeti_reference_to_vertex_id(&reference),
            round: block.round(),
            parents,
            timestamp_ms: block.timestamp_ns() / NANOS_PER_MILLISECOND,
            signature: block.signature().as_ref().to_vec(),
            native_block: block.serialized_bytes().to_vec(),
            transactions: block_transactions,
        }))
    }

    /// Add a block received from the network into mysticeti's storage.
    ///
    /// Constructs a mysticeti `Block` from the kanari `DagVertex` and feeds it
    /// into `Core::add_blocks()`. This is critical for the threshold clock to
    /// advance — without blocks from other authorities the clock stays stuck
    /// and the node cannot produce rounds beyond its own first vertex.
    fn add_network_block(&mut self, vertex: &DagVertex) -> Result<bool> {
        anyhow::ensure!(!vertex.native_block.is_empty(), "Missing canonical Mysticeti block");
        let block = MysticetiBlockData::<Block>::from_bytes(minibytes::Bytes::copy_from_slice(
            &vertex.native_block,
        ))
        .context("Invalid canonical Mysticeti block encoding")?;
        block
            .verify(&self.committee, self.core.quorum_threshold(), &self.core.verifier())
            .map_err(|e| anyhow::anyhow!("Invalid canonical Mysticeti block: {e}"))?;
        // `Core::add_blocks` deliberately returns an empty list when this is a
        // duplicate *or* when it accepts the block into Mysticeti's own pending
        // dependency queue.  The latter is normal during unordered gossip and
        // recovery: `BlockManager` retains the block and automatically applies
        // it when its parents arrive.  Treating that accepted pending state as
        // an error made the outer sync layer keep a second buffer and repeatedly
        // re-inject the same vertices, which can starve checkpoint recovery.
        //
        // Validation above still rejects malformed or unauthenticated blocks;
        // from this point onward the core owns deduplication and ancestry
        // resolution.
        let processed = self.core.add_blocks(vec![block]);
        Ok(!processed.is_empty())
    }

    fn try_committed_batches(&mut self) -> Result<Vec<MysticetiCommittedBatch>> {
        if self.pending_committed_subdags.is_empty() {
            let leaders = self.core.try_commit();
            if leaders.is_empty() {
                return Ok(Vec::new());
            }
            self.pending_committed_subdags =
                self.linearizer.handle_commit(self.core.block_reader(), leaders);
            for subdag in &mut self.pending_committed_subdags {
                subdag.blocks.sort_by_key(|block| *block.reference());
            }
        }
        let mut batches = Vec::with_capacity(self.pending_committed_subdags.len());
        for subdag in &self.pending_committed_subdags {
            // Median, not the anchor's timestamp: one Byzantine authority
            // controls the anchor and could otherwise jump chain time by
            // centuries, skipping epoch committees. A median needs a majority
            // of dishonest blocks to move.
            let mut block_times: Vec<u64> = subdag
                .blocks
                .iter()
                .map(|block| block.timestamp_ns() / NANOS_PER_MILLISECOND)
                .collect();
            block_times.sort_unstable();
            let timestamp_ms = block_times.get(block_times.len() / 2).copied().unwrap_or_default();
            let mut transactions = Vec::new();
            let mut vertices = Vec::with_capacity(subdag.blocks.len());
            for block in &subdag.blocks {
                if block.round() > 0 {
                    vertices.push(mysticeti_reference_to_vertex_id(block.reference()));
                }
                for transaction in block.transactions() {
                    // A Byzantine authority can sign a block (valid block
                    // signature) containing a forged or undecodable
                    // transaction. Skipping it here is deterministic —
                    // every authority verifies the same signature — and
                    // prevents one bad transaction from halting checkpoint
                    // production over its committed sub-DAG forever.
                    let signed: SignedTransaction = match bcs::from_bytes(transaction.as_bytes()) {
                        Ok(signed) => signed,
                        Err(error) => {
                            log::warn!(
                                "[DAG v2] Skipping undecodable committed transaction from block {:?}: {error}",
                                block.reference(),
                            );
                            continue;
                        }
                    };
                    if let Err(error) = signed.verified_transaction_hash() {
                        log::warn!(
                            "[DAG v2] Skipping committed transaction with invalid signature from block {:?}: {error}",
                            block.reference(),
                        );
                        continue;
                    }
                    transactions.push(signed);
                }
            }
            batches.push(MysticetiCommittedBatch {
                anchor: mysticeti_reference_to_vertex_id(&subdag.anchor),
                vertices,
                transactions,
                timestamp_ms,
            });
        }
        Ok(batches)
    }

    fn ack_committed_batches(&mut self, ack_count: usize) {
        if ack_count == 0 {
            return;
        }
        let mut committed = std::mem::take(&mut self.pending_committed_subdags);
        // Keep the unprocessed tail pending so a failed batch is retried on the
        // next production round instead of being silently dropped.
        let remaining = committed.split_off(ack_count.min(committed.len()));
        for block in committed.iter().flat_map(|subdag| &subdag.blocks) {
            for transaction in block.transactions() {
                if let Ok(signed) = bcs::from_bytes::<SignedTransaction>(transaction.as_bytes()) {
                    self.submitted_tx_hashes.remove(signed.transaction_hash());
                }
            }
        }
        self.core.handle_committed_subdag(committed);
        self.pending_committed_subdags = remaining;
    }
}

struct MysticetiCommittedBatch {
    anchor: [u8; 32],
    vertices: Vec<[u8; 32]>,
    transactions: Vec<SignedTransaction>,
    timestamp_ms: u64,
}

struct MysticetiBlockSummary {
    vertex_id: [u8; 32],
    round: MysticetiRound,
    parents: Vec<(String, u64, [u8; 32])>,
    timestamp_ms: u64,
    signature: Vec<u8>,
    native_block: Vec<u8>,
    transactions: Vec<SignedTransaction>,
}

fn signed_tx_to_mysticeti_transaction(tx: &SignedTransaction) -> Result<MysticetiTransaction> {
    let bytes = bcs::to_bytes(tx).context("Failed to encode transaction for Mysticeti")?;
    Ok(MysticetiTransaction::new(minibytes::Bytes::from(bytes)))
}

pub fn mysticeti_reference_to_vertex_id(reference: &MysticetiBlockReference) -> [u8; 32] {
    let mut id = [0u8; 32];
    let digest = reference.digest.as_ref();
    if digest.len() >= 32 {
        id.copy_from_slice(&digest[..32]);
    } else {
        // Defensive: pad short digests instead of panicking on a crafted vertex.
        id[..digest.len()].copy_from_slice(digest);
    }
    id
}

// ---------------------------------------------------------------------------
// DagEngine — public API for DAG operations
// ---------------------------------------------------------------------------

/// Mutable state behind `DagEngine`'s read-write lock.
struct DagEngineState {
    mysticeti: MysticetiBackend,
    /// Network vertex ids already accepted into Mysticeti (including those
    /// still pending missing parents). Prevents re-inject/log spam when sync
    /// pulls the same window repeatedly.
    seen_network_vertex_ids: std::collections::BTreeSet<[u8; 32]>,
}

#[derive(Clone)]
pub struct DagEngine {
    engine: Arc<BlockchainEngine>,
    /// Consensus state (mysticeti backend + vertex cache) behind a
    /// read-write lock for thread-safe access.
    state: Arc<RwLock<DagEngineState>>,
    /// Serializes application checkpoint finalization across the producer and
    /// asynchronous network-ingest paths.
    finalization_lock: Arc<Mutex<()>>,
    /// Local authority ID (hex string).
    authority_id: String,
    /// All authorities in the committee (hex strings).
    authorities: Vec<String>,
    /// Local metrics registry for DAG production gauges, rendered via the
    /// shared `metrics` facade.
    metrics: Arc<metrics::Metrics>,
}

impl DagEngine {
    /// Creates a new DAG engine with cryptographic validation of the signing key.
    pub fn new_secure(
        engine: Arc<BlockchainEngine>,
        authority_id: String,
        authorities: Vec<String>,
        local_signing_key: ed25519_dalek::SigningKey,
        authority_public_keys: BTreeMap<String, Vec<u8>>,
        epoch: u64,
        wal_epoch_tagged: bool,
    ) -> Result<Self> {
        anyhow::ensure!(!authorities.is_empty(), "Consensus authority set cannot be empty");
        let unique_authorities = authorities.iter().collect::<BTreeSet<_>>();
        anyhow::ensure!(
            unique_authorities.len() == authorities.len(),
            "Consensus authority set contains duplicates"
        );
        let local_public_key = local_signing_key.verifying_key().to_bytes().to_vec();
        let expected_public_key = authority_public_keys
            .get(&authority_id)
            .ok_or_else(|| anyhow::anyhow!("Missing consensus public key for {authority_id}"))?;
        if *expected_public_key != local_public_key {
            anyhow::bail!("Consensus signing key does not match local authority public key");
        }
        Self::from_parts(
            engine,
            authority_id,
            authorities,
            local_signing_key,
            authority_public_keys,
            epoch,
            wal_epoch_tagged,
        )
    }

    fn from_parts(
        engine: Arc<BlockchainEngine>,
        authority_id: String,
        authorities: Vec<String>,
        local_signing_key: ed25519_dalek::SigningKey,
        authority_public_keys: BTreeMap<String, Vec<u8>>,
        epoch: u64,
        wal_epoch_tagged: bool,
    ) -> Result<Self> {
        // With an epoch schedule, each epoch's consensus instance gets
        // its own WAL subdir: block author indices are committee-relative,
        // so a fresh instance per epoch must never reinterpret another
        // epoch's WAL. Without a schedule the WAL path is unchanged.
        let wal_dir = engine
            .persistent_store
            .as_ref()
            .and_then(|_| std::env::var_os("KANARI_DAG_WAL_DIR"))
            .map(std::path::PathBuf::from)
            .map(|dir| if wal_epoch_tagged { dir.join(format!("epoch-{epoch}")) } else { dir });
        let mysticeti = MysticetiBackend::new(
            &authority_id,
            authorities.clone(),
            &local_signing_key,
            &authority_public_keys,
            wal_dir,
        )?;
        let dag_engine = Self {
            engine,
            state: Arc::new(RwLock::new(DagEngineState {
                mysticeti,
                seen_network_vertex_ids: std::collections::BTreeSet::new(),
            })),
            finalization_lock: Arc::new(Mutex::new(())),
            authority_id,
            authorities,
            metrics: Arc::new(metrics::Metrics::new()),
        };
        Ok(dag_engine)
    }

    /// Query the DAG production policy from mysticeti's authoritative storage.
    #[must_use]
    pub fn production_policy(&self) -> DagProductionPolicy {
        let state = lock_read(&self.state);
        let block_reader = state.mysticeti.core.block_reader();
        let current_round = block_reader.highest_round();
        let parent_round = current_round;
        let target_round = current_round.saturating_add(1);

        let mysticeti_blocks = block_reader.get_blocks_by_round(parent_round);

        let parent_ids: Vec<[u8; 32]> = mysticeti_blocks
            .iter()
            .map(|block| mysticeti_reference_to_vertex_id(block.reference()))
            .collect();

        let parent_authors: Vec<String> = mysticeti_blocks
            .iter()
            .map(|block| self.authority_id(block.author()))
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect();

        let missing_parent_authors = self
            .authorities
            .iter()
            .filter(|authority| !parent_authors.contains(authority))
            .cloned()
            .collect();

        DagProductionPolicy {
            current_round,
            parent_round,
            target_round,
            parent_ids,
            parent_authors: parent_authors.clone(),
            missing_parent_authors,
            parent_author_count: parent_authors.len(),
            quorum_size: state.mysticeti.protocol.direct_commit_quorum as usize,
        }
    }

    /// Map a mysticeti `Authority` to the kanari authority ID string.
    fn authority_id(&self, authority: MysticetiAuthority) -> String {
        let idx = authority.index();
        self.authorities.get(idx).cloned().unwrap_or_else(|| format!("auth{}", idx + 1))
    }

    /// Export metrics as a Prometheus string via the shared `metrics`
    /// facade. Values are current totals (highest round / chain height),
    /// so they are gauges set on export rather than incremented counters.
    #[must_use]
    pub fn metrics_prometheus(&self) -> String {
        let state = lock_read(&self.state);
        let block_reader = state.mysticeti.core.block_reader();
        let round = block_reader.highest_round();
        let chain = lock_read(&self.engine.blockchain);
        let checkpoint_count = chain.height();
        self.metrics
            .gauge("dag_vertices_created_total", "Total DAG vertices created")
            .set(round as i64);
        self.metrics
            .gauge("dag_checkpoints_created_total", "Total DAG checkpoints created")
            .set(checkpoint_count as i64);
        let facade = self.metrics.render();
        // Append DAG-internal series (leader timeouts, commit latency, ...)
        // from the Mysticeti registry so one scrape covers both layers.
        let snapshot = state.mysticeti.metrics.collect();
        use metrics::Encoder as _;
        let mut dag_text = Vec::new();
        if metrics::TextEncoder::new().encode(snapshot.families(), &mut dag_text).is_err() {
            return facade;
        }
        let mut out = facade;
        if !out.is_empty() && !out.ends_with('\n') {
            out.push('\n');
        }
        out.push_str(&String::from_utf8_lossy(&dag_text));
        out
    }

    /// Produces a new DAG vertex containing pending transactions.
    pub fn produce_vertex(&self) -> Result<CheckpointProductionInfo> {
        let transactions = self.engine.pending_conflict_free_transactions_snapshot();

        // A network block can make a sub-DAG committable without advancing the
        // threshold clock far enough to produce our next block. Drain those
        // commits first; otherwise returning DAG_WAITING below can strand a
        // quorum-certified transaction indefinitely.
        let mut checkpoint_info = self.finalize_ready_commits()?;
        let timestamp = {
            let chain = lock_read(&self.engine.blockchain);
            chain
                .latest_checkpoint()
                .timestamp
                .saturating_add(1)
                .max(chain.height().saturating_add(1))
        };

        let (executed, failed) = (0, 0);
        let block = {
            let mut state = lock_write(&self.state);
            state.mysticeti.propose_block(&transactions, timestamp)?
        };
        let Some(block) = block else {
            if checkpoint_info.is_some() {
                let policy = self.production_policy();
                return Ok(CheckpointProductionInfo {
                    vertex_id: String::new(),
                    round: policy.target_round,
                    tx_count: 0,
                    executed,
                    failed,
                    events: Vec::new(),
                    checkpoint: checkpoint_info,
                    vertex: None,
                });
            }
            anyhow::bail!("DAG_WAITING: Mysticeti threshold clock has not advanced");
        };

        let mut vertex = DagVertex::new(
            block.round,
            self.authority_id.clone(),
            DAG_CHAIN_ID.to_string(),
            block.parents,
            block.transactions,
            block.timestamp_ms,
        );
        vertex.id = block.vertex_id;
        vertex.signature = block.signature;
        vertex.native_block = block.native_block;
        vertex.cache_serialized_bytes()?;
        let tx_count = vertex.transactions.len();

        if let Some(committed) = self.finalize_ready_commits()? {
            checkpoint_info = Some(committed);
        }

        let vertex_id_hex = hex::encode(vertex.id);
        if tx_count == 0 {
            log::debug!(
                "[DAG v2] Produced idle Mysticeti vertex {} round {}",
                vertex_id_hex,
                vertex.round
            );
        } else {
            info!(
                "[DAG v2] Produced Mysticeti-backed vertex {} round {} txs {}",
                vertex_id_hex, vertex.round, tx_count
            );
        }

        Ok(CheckpointProductionInfo {
            vertex_id: vertex_id_hex,
            round: vertex.round,
            tx_count,
            executed,
            failed,
            events: Vec::new(),
            checkpoint: checkpoint_info,
            vertex: Some(vertex),
        })
    }

    fn finalize_ready_commits(&self) -> Result<Option<CheckpointInfo>> {
        // A post-commit finalize failure latches the engine as halted (see
        // `BlockchainEngine::finalize_checkpoint`): production must stop
        // instead of re-executing against the advanced state.
        self.engine.ensure_checkpoint_finalization_healthy()?;
        let _finalization_guard = self.finalization_lock.lock().invariant("lock poisoned");
        let committed_batches = {
            let mut state = lock_write(&self.state);
            state.mysticeti.try_committed_batches()?
        };
        if committed_batches.is_empty() {
            return Ok(None);
        }

        let mut checkpoint_info = None;
        let mut ack_count = 0usize;
        let mut first_error = None;
        for batch in committed_batches {
            match self.finalize_committed_batch(batch) {
                Ok(Some(info)) => {
                    checkpoint_info = Some(info);
                    ack_count += 1;
                }
                Ok(None) => ack_count += 1,
                Err(error) => {
                    // A post-commit failure is fatal, not retryable: the
                    // checkpoint state is already committed and installed, so
                    // retrying would re-execute against advanced state. Keep
                    // the batch pending (a concurrent finalize may have set
                    // the latch without this batch committing) but surface the
                    // halt; the next attempt is refused before execution, and
                    // a restart reconciles the batch through duplicate
                    // detection and the durable commit marker.
                    if let Err(halted) = self.engine.ensure_checkpoint_finalization_healthy() {
                        first_error = Some(halted);
                        break;
                    }
                    // Otherwise the failure is not provably deterministic:
                    // transient I/O errors and local state inconsistencies are
                    // indistinguishable from a genuinely poisoned batch by
                    // this layer. Ack only the prefix that finalized and keep
                    // the failed batch pending for retry (the node loop logs
                    // the error and retries). Silently dropping committed
                    // transactions would diverge this node from the network.
                    first_error = Some(error.context(
                        "Failed to finalize a committed Mysticeti batch; it stays pending for retry",
                    ));
                    break;
                }
            }
        }
        lock_write(&self.state).mysticeti.ack_committed_batches(ack_count);
        if first_error.is_some() {
            metrics::counter(
                "kanari_core_checkpoint_finalize_failures_total",
                "Checkpoint batch finalizations that failed (batch stays pending for retry)",
            )
            .inc();
        } else if ack_count > 0 {
            metrics::counter(
                "kanari_core_checkpoint_finalized_batches_total",
                "Committed batches finalized into checkpoints",
            )
            .inc_by(ack_count as u64);
            if let Some(info) = &checkpoint_info {
                metrics::gauge("kanari_checkpoint_height", "Latest finalized checkpoint sequence")
                    .set(info.sequence as i64);
            }
        }
        if let Some(error) = first_error {
            return Err(error);
        }
        Ok(checkpoint_info)
    }

    fn finalize_committed_batch(
        &self,
        batch: MysticetiCommittedBatch,
    ) -> Result<Option<CheckpointInfo>> {
        // O(1) duplicate detection via vertex-set hash index instead of O(n)
        // linear scan of dag_checkpoints comparing full vertex vectors.
        let vertex_set_hash =
            blake3(&batch.vertices.iter().flat_map(|v| v.iter().copied()).collect::<Vec<u8>>());
        let chain = lock_read(&self.engine.blockchain);
        if let Some(existing_seq) = chain.committed_vertex_sets.get(&vertex_set_hash)
            && let Some(existing) = chain.get_checkpoint(*existing_seq)
        {
            return Ok(Some(CheckpointInfo {
                sequence: existing.sequence,
                vertex_count: existing.vertices.len(),
                tx_count: existing.transactions.len(),
            }));
        }
        drop(chain);
        // One committed-index lookup for the whole DAG instead of one
        // persistent get per transaction. Duplicate hashes keep their own
        // result slots, so the `seen` filter below behaves exactly as before.
        let hashes =
            batch.transactions.iter().map(|tx| tx.transaction_hash().to_vec()).collect::<Vec<_>>();
        let committed = self.engine.try_are_transactions_committed(&hashes)?;
        let mut seen = HashSet::new();
        let mut transactions = Vec::with_capacity(batch.transactions.len());
        for (tx, is_committed) in batch.transactions.into_iter().zip(committed) {
            let hash = tx.transaction_hash().to_vec();
            if seen.insert(hash) && !is_committed {
                transactions.push(tx);
            }
        }
        if transactions.is_empty() {
            info!(
                "[DAG v2] Committed empty sub-DAG anchor {} without creating a blockchain checkpoint",
                hex::encode(batch.anchor)
            );
            return Ok(None);
        }
        let (sequence, prev_hash, timestamp_ms) = {
            let chain = lock_read(&self.engine.blockchain);
            (
                chain.latest_checkpoint().sequence.saturating_add(1),
                chain.latest_checkpoint().hash()?,
                batch.timestamp_ms.max(chain.latest_checkpoint().timestamp.saturating_add(1)),
            )
        };
        let mut checkpoint = Checkpoint::new(
            sequence,
            batch.vertices,
            transactions,
            Vec::new(),
            timestamp_ms,
            prev_hash,
        );
        let prepared = self.engine.prepare_consensus_checkpoint_state(&checkpoint)?;
        checkpoint.state_root = prepared.state_root;
        checkpoint.transaction_effects = prepared.effects.into();
        let requires_runtime_side_effect_persistence =
            BlockchainEngine::requires_runtime_side_effect_persistence(&prepared.transactions);
        let checkpoint_info = CheckpointInfo {
            sequence: checkpoint.sequence,
            vertex_count: checkpoint.vertices.len(),
            tx_count: checkpoint.transactions.len(),
        };
        // `prepare_checkpoint_state` already ran the strict no-lost-token check
        // after execution on this exact state. Finalize only persists that
        // verified snapshot and does not mutate canonical objects, so a third
        // full inventory scan here would be redundant. Externally supplied
        // checkpoints still go through `apply_checkpoint`, which validates at
        // finalize.
        self.engine.apply_prepared_checkpoint(
            checkpoint,
            prepared.state,
            requires_runtime_side_effect_persistence,
            true,
        )?;
        info!(
            "[DAG v2] Finalized committed sub-DAG anchor {} as checkpoint {}",
            hex::encode(batch.anchor),
            checkpoint_info.sequence
        );
        Ok(Some(checkpoint_info))
    }

    /// Returns the latest vertices produced by this authority, up to the given limit.
    pub fn latest_own_vertices(&self, limit: usize) -> Result<Vec<DagVertex>> {
        if limit == 0 {
            return Ok(Vec::new());
        }
        let state = lock_read(&self.state);
        let block_reader = state.mysticeti.core.block_reader();
        let blocks = block_reader.get_latest_own_blocks(limit);
        blocks
            .iter()
            .map(|block| {
                state
                    .mysticeti
                    .block_to_vertex(block)
                    .context("Failed to convert local Mysticeti block for DAG gossip")
            })
            .collect()
    }

    /// Sorts vertices into the canonical sync order: round, then author,
    /// then id. Every sync query must agree on this order or peers derive
    /// different sync windows.
    fn sort_vertices_for_sync(vertices: &mut [DagVertex]) {
        vertices.sort_by(|left, right| {
            left.round
                .cmp(&right.round)
                .then_with(|| left.author.cmp(&right.author))
                .then_with(|| left.id.cmp(&right.id))
        });
    }

    /// Return a bounded, parent-first slice ending at `target_round`.
    ///
    /// A rejoin request names the round it is missing. Serving the newest local
    /// vertices instead can never close an older gap and creates retry traffic.
    pub fn vertices_through_round_for_sync(
        &self,
        target_round: u64,
        limit: usize,
    ) -> Result<Vec<DagVertex>> {
        self.vertices_through_round_for_sync_with_byte_limit(
            target_round,
            limit,
            None,
            serialized_dag_vertex_bcs_size,
        )
    }

    /// Return a parent-first DAG slice whose serialized vertices fit a byte budget.
    pub fn vertices_through_round_for_sync_bounded(
        &self,
        target_round: u64,
        limit: usize,
        max_bytes: usize,
    ) -> Result<Vec<DagVertex>> {
        self.vertices_through_round_for_sync_with_byte_limit(
            target_round,
            limit,
            Some(max_bytes),
            serialized_dag_vertex_bcs_size,
        )
    }

    fn vertices_through_round_for_sync_with_byte_limit(
        &self,
        target_round: u64,
        limit: usize,
        max_bytes: Option<usize>,
        size_of: fn(&DagVertex) -> Result<usize>,
    ) -> Result<Vec<DagVertex>> {
        if target_round == 0 || limit == 0 || max_bytes == Some(0) {
            return Ok(Vec::new());
        }

        let state = lock_read(&self.state);
        let reader = state.mysticeti.core.block_reader();
        let target_round = target_round.min(reader.highest_round());
        // `limit` may come from a peer sync request (or a test passing
        // usize::MAX): never pre-allocate from it directly. At most one
        // block per authority per round can exist, which bounds the hint.
        let capacity_hint = usize::try_from(target_round)
            .unwrap_or(usize::MAX)
            .saturating_mul(self.authorities.len())
            .min(limit);
        let mut vertices = Vec::with_capacity(capacity_hint);
        let mut serialized_bytes = 0usize;
        'rounds: for round in (1..=target_round).rev() {
            let mut blocks = reader.get_blocks_by_round(round);
            blocks.sort_by_key(|block| block.author().index());
            for block in blocks {
                let vertex = state.mysticeti.block_to_vertex(&block).with_context(|| {
                    format!("Failed to convert Mysticeti block from round {round} for DAG rejoin")
                })?;
                if let Some(max_bytes) = max_bytes {
                    let vertex_size = size_of(&vertex)?;
                    let next_size = serialized_bytes
                        .checked_add(vertex_size)
                        .context("DAG sync response byte count overflow")?;
                    if next_size > max_bytes {
                        if vertices.is_empty() {
                            anyhow::bail!(
                                "DAG vertex at round {round} is {vertex_size} bytes, exceeds sync response budget {max_bytes}"
                            );
                        }
                        break 'rounds;
                    }
                    serialized_bytes = next_size;
                }
                vertices.push(vertex);
                if vertices.len() == limit {
                    break;
                }
            }
            if vertices.len() == limit {
                break;
            }
        }
        Self::sort_vertices_for_sync(&mut vertices);
        Ok(vertices)
    }

    /// Return parent references currently blocking pending Mysticeti vertices.
    pub fn missing_parent_references_for_sync(
        &self,
        limit: usize,
    ) -> Result<Vec<DagVertexReference>> {
        let limit = limit.min(MAX_SYNC_MISSING_PARENT_REFERENCES);
        if limit == 0 {
            return Ok(Vec::new());
        }

        let state = lock_read(&self.state);
        let mut references = BTreeSet::new();
        for (authority_index, missing) in
            state.mysticeti.core.block_manager().missing_blocks().iter().enumerate()
        {
            let authority = self
                .authorities
                .get(authority_index)
                .ok_or_else(|| anyhow::anyhow!("Unknown Mysticeti missing-parent authority"))?;
            for reference in missing.iter().filter(|reference| reference.round > 0) {
                references.insert((
                    reference.round,
                    authority.clone(),
                    mysticeti_reference_to_vertex_id(reference),
                ));
                if references.len() > limit
                    && let Some(last) = references.iter().next_back().cloned()
                {
                    references.remove(&last);
                }
            }
        }
        Ok(references
            .into_iter()
            .map(|(round, authority, digest)| (authority, round, digest))
            .collect())
    }

    /// Return locally stored vertices matching exact parent references.
    pub fn vertices_for_references_for_sync(
        &self,
        references: &[DagVertexReference],
        limit: usize,
    ) -> Result<Vec<DagVertex>> {
        self.vertices_for_references_for_sync_with_byte_limit(
            references,
            limit,
            None,
            serialized_dag_vertex_bcs_size,
        )
    }

    /// Return exact DAG references whose serialized vertices fit a byte budget.
    pub fn vertices_for_references_for_sync_bounded(
        &self,
        references: &[DagVertexReference],
        limit: usize,
        max_bytes: usize,
    ) -> Result<Vec<DagVertex>> {
        self.vertices_for_references_for_sync_with_byte_limit(
            references,
            limit,
            Some(max_bytes),
            serialized_dag_vertex_bcs_size,
        )
    }

    fn vertices_for_references_for_sync_with_byte_limit(
        &self,
        references: &[DagVertexReference],
        limit: usize,
        max_bytes: Option<usize>,
        size_of: fn(&DagVertex) -> Result<usize>,
    ) -> Result<Vec<DagVertex>> {
        if limit == 0 || references.is_empty() || max_bytes == Some(0) {
            return Ok(Vec::new());
        }

        let references = references.iter().take(limit).cloned().collect::<BTreeSet<_>>();
        let state = lock_read(&self.state);
        let reader = state.mysticeti.core.block_reader();
        let mut vertices = Vec::with_capacity(references.len());
        let mut serialized_bytes = 0usize;

        for (author, round, id) in references {
            let Some(authority_index) =
                self.authorities.iter().position(|authority| authority == &author)
            else {
                continue;
            };
            let authority_index = u64::try_from(authority_index)
                .context("Mysticeti authority index does not fit in u64")?;
            let authority = MysticetiAuthority::new(authority_index);
            let committed_blocks = reader.get_blocks_at_authority_round(authority, round);
            let block = committed_blocks
                .iter()
                .find(|block| mysticeti_reference_to_vertex_id(block.reference()) == id)
                .or_else(|| {
                    state
                        .mysticeti
                        .core
                        .block_manager()
                        .pending_blocks_at_authority_round(authority, round)
                        .find(|block| mysticeti_reference_to_vertex_id(block.reference()) == id)
                });
            if let Some(block) = block {
                let vertex = state.mysticeti.block_to_vertex(block).with_context(|| {
                    format!("Failed to convert requested Mysticeti parent at round {round}")
                })?;
                if let Some(max_bytes) = max_bytes {
                    let vertex_size = size_of(&vertex)?;
                    let next_size = serialized_bytes
                        .checked_add(vertex_size)
                        .context("DAG sync response byte count overflow")?;
                    if next_size > max_bytes {
                        if vertices.is_empty() {
                            anyhow::bail!(
                                "requested DAG vertex at round {round} is {vertex_size} bytes, exceeds sync response budget {max_bytes}"
                            );
                        }
                        break;
                    }
                    serialized_bytes = next_size;
                }
                vertices.push(vertex);
            }
        }

        Self::sort_vertices_for_sync(&mut vertices);
        Ok(vertices)
    }

    /// Validate a network `DagVertex` against both kanari rules and mysticeti storage.
    ///
    /// Parent existence is checked against mysticeti's authoritative `block_reader()`
    /// rather than the local kanari vertex cache, ensuring DAG integrity is
    /// verified against the actual consensus state.
    fn validate_network_vertex(&self, state: &DagEngineState, vertex: &DagVertex) -> Result<()> {
        if vertex.chain_id != DAG_CHAIN_ID {
            anyhow::bail!("Invalid DAG vertex chain id: {}", vertex.chain_id);
        }
        if vertex.round == 0 {
            anyhow::bail!("Invalid DAG vertex round 0");
        }
        if !self.authorities.contains(&vertex.author) {
            anyhow::bail!("Unknown DAG vertex author: {}", vertex.author);
        }
        // Apply the same payload bounds as the propose path BEFORE decoding the
        // block: a Byzantine authority could otherwise sign an oversized
        // vertex that gets fully decoded and re-encoded here.
        anyhow::ensure!(
            vertex.transactions.len() <= MAX_DAG_VERTEX_TRANSACTIONS,
            "DAG vertex carries {} transactions, exceeds limit {}",
            vertex.transactions.len(),
            MAX_DAG_VERTEX_TRANSACTIONS
        );
        let mut transaction_bytes = 0usize;
        for transaction in vertex.transactions.iter() {
            let size = bcs::serialized_size(transaction)
                .context("Failed to size transported DAG transaction")?;
            transaction_bytes = transaction_bytes
                .checked_add(size)
                .context("DAG vertex transaction bytes overflow")?;
        }
        anyhow::ensure!(
            transaction_bytes <= MAX_DAG_VERTEX_TRANSACTION_BYTES,
            "DAG vertex carries {transaction_bytes} transaction bytes, exceeds limit {MAX_DAG_VERTEX_TRANSACTION_BYTES}"
        );
        anyhow::ensure!(!vertex.native_block.is_empty(), "Missing canonical Mysticeti block");
        let block = MysticetiBlockData::<Block>::from_bytes(minibytes::Bytes::copy_from_slice(
            &vertex.native_block,
        ))
        .context("Invalid canonical Mysticeti block encoding")?;
        block
            .verify(
                &state.mysticeti.committee,
                state.mysticeti.core.quorum_threshold(),
                &state.mysticeti.core.verifier(),
            )
            .map_err(|e| anyhow::anyhow!("Invalid canonical Mysticeti block: {e}"))?;

        anyhow::ensure!(
            self.authority_id(block.author()) == vertex.author,
            "Mysticeti block author does not match transport author"
        );
        anyhow::ensure!(block.round() == vertex.round, "Mysticeti block round mismatch");
        anyhow::ensure!(
            mysticeti_reference_to_vertex_id(block.reference()) == vertex.id,
            "Mysticeti block digest mismatch"
        );
        anyhow::ensure!(
            block.signature().as_ref() == vertex.signature.as_slice(),
            "Mysticeti block signature mismatch"
        );
        anyhow::ensure!(
            block.timestamp_ns() / NANOS_PER_MILLISECOND == vertex.timestamp,
            "Mysticeti block timestamp mismatch"
        );
        let canonical_parents = block
            .includes()
            .iter()
            .map(|reference| {
                (
                    self.authority_id(reference.authority),
                    reference.round,
                    mysticeti_reference_to_vertex_id(reference),
                )
            })
            .collect::<Vec<_>>();
        anyhow::ensure!(
            canonical_parents == vertex.parents,
            "Mysticeti block parents do not match transport parents"
        );
        anyhow::ensure!(
            block.transactions().len() == vertex.transactions.len(),
            "Mysticeti block transaction count mismatch"
        );
        for (native, transported) in block.transactions().iter().zip(vertex.transactions.iter()) {
            let encoded =
                bcs::to_bytes(transported).context("Failed to encode transported transaction")?;
            anyhow::ensure!(
                native.as_bytes() == encoded.as_slice(),
                "Mysticeti block transaction payload mismatch"
            );
            transported.verified_transaction_hash()?;
        }
        Ok(())
    }

    /// Validates and injects a vertex received from the network into mysticeti storage.
    pub fn add_network_vertex(&self, vertex: DagVertex) -> Result<bool> {
        {
            let mut state = lock_write(&self.state);
            let already_in_mysticeti = state
                .mysticeti
                .core
                .block_reader()
                .get_blocks_by_round(vertex.round)
                .iter()
                .any(|block| mysticeti_reference_to_vertex_id(block.reference()) == vertex.id);
            if already_in_mysticeti || state.seen_network_vertex_ids.contains(&vertex.id) {
                return Ok(false);
            }
            self.validate_network_vertex(&state, &vertex)?;
            let processed = state.mysticeti.add_network_block(&vertex).context(
                "Failed to inject network vertex into Mysticeti (missing parents or duplicate)",
            )?;
            if !processed {
                tracing::warn!(
                    "[DAG v2 SYNC] Injected vertex {} round {} is pending in BlockManager (missing parents / not processed yet)",
                    hex::encode(vertex.id),
                    vertex.round
                );
            }
            if state.seen_network_vertex_ids.len() > 100_000 {
                // Coarse bound: block_reader catches committed vertices; a few
                // pending vertices may be re-checked/logged once after clear.
                state.seen_network_vertex_ids.clear();
            }
            state.seen_network_vertex_ids.insert(vertex.id);
        }
        info!(
            "[DAG v2 SYNC] Accepted + injected network vertex {} round {} txs {}",
            hex::encode(vertex.id),
            vertex.round,
            vertex.transactions.len()
        );
        self.finalize_ready_commits()?;
        Ok(true)
    }
}

// ---------------------------------------------------------------------------
// Lock helpers (fail-closed on poison)
// ---------------------------------------------------------------------------

fn lock_read<T>(lock: &RwLock<T>) -> std::sync::RwLockReadGuard<'_, T> {
    lock.read_invariant("rwlock poisoned (read)")
}

fn lock_write<T>(lock: &RwLock<T>) -> std::sync::RwLockWriteGuard<'_, T> {
    lock.write_invariant("rwlock poisoned (write)")
}

#[cfg(test)]
#[path = "../../../tests/unit/produce_dag_vertex_tests.rs"]
mod tests;
