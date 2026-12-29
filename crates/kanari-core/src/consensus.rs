// Copyright (c) KanariNetwork, Inc.
// SPDX-License-Identifier: Apache-2.0

//! Consensus types for kanari-core.
//!
//! DAG block primitives are imported directly from `mysticeti`.
//! This module only defines kanari-specific types such as [`Checkpoint`].

use anyhow::Result;
use kanari_adapter::state::StateManager;
use kanari_types::address::GenesisAddresses;
use kanari_types::error::KanariUnwrapExt;
use kanari_types::transaction::{
    ObjectChange, ObjectGraphEdge, SignedTransaction, TransactionEffects,
};
use serde::{Deserialize, Serialize};
use std::sync::{Arc, OnceLock};

/// Execution/consensus protocol version committed by checkpoints produced by
/// this binary. Version 3 selects the object-address fee-coin UID and the
/// Sui-style additive framework layout. Older checkpoints are not replayed:
/// their execution semantics differ, so a replay would silently compute a
/// different state root. Operators must resync from genesis or a snapshot.
pub const EXECUTION_PROTOCOL_VERSION: u8 = 3;

/// A canonical checkpoint committed to the blockchain.
///
/// Checkpoints are the kanari-level abstraction that groups DAG vertices
/// (from mysticeti) with their executed state root. They form an
/// append-only chain rooted at genesis.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Checkpoint {
    pub sequence: u64,
    pub vertices: Vec<[u8; 32]>,
    pub transactions: Arc<[SignedTransaction]>,
    #[serde(default)]
    pub transaction_effects: Arc<[TransactionEffects]>,
    #[serde(default)]
    pub object_changes: Arc<[ObjectChange]>,
    #[serde(default)]
    pub object_graph_edges: Arc<[ObjectGraphEdge]>,
    pub state_root: Vec<u8>,
    pub timestamp: u64,
    pub prev_checkpoint_hash: Vec<u8>,
    /// Hash schema version. Older persisted checkpoints deserialize as version 0.
    #[serde(default)]
    pub hash_version: u8,
    /// Authority signatures over [`Checkpoint::hash`] (authority id ->
    /// ed25519 signature), collected Sui-style: a passive fullnode only
    /// applies a pulled checkpoint once a quorum (>2/3 of the committee)
    /// has signed its hash. Signing never feeds back into the hash itself.
    /// Empty on genesis and on checkpoints produced before this field.
    #[serde(default)]
    pub signatures: std::collections::BTreeMap<String, Vec<u8>>,
}

impl Checkpoint {
    pub fn new<T>(
        sequence: u64,
        vertices: Vec<[u8; 32]>,
        transactions: T,
        state_root: Vec<u8>,
        timestamp: u64,
        prev_checkpoint_hash: Vec<u8>,
    ) -> Self
    where
        T: Into<Arc<[SignedTransaction]>>,
    {
        Self {
            hash_version: EXECUTION_PROTOCOL_VERSION,
            sequence,
            vertices,
            transactions: transactions.into(),
            transaction_effects: Vec::new().into(),
            object_changes: Vec::new().into(),
            object_graph_edges: Vec::new().into(),
            state_root,
            timestamp,
            prev_checkpoint_hash,
            signatures: std::collections::BTreeMap::new(),
        }
    }

    pub fn with_transaction_effects<T>(mut self, effects: T) -> Self
    where
        T: Into<Arc<[TransactionEffects]>>,
    {
        self.transaction_effects = effects.into();
        self
    }

    pub fn with_object_changes<T>(mut self, object_changes: T) -> Self
    where
        T: Into<Arc<[ObjectChange]>>,
    {
        self.object_changes = object_changes.into();
        self
    }

    pub fn with_object_graph_edges<T>(mut self, object_graph_edges: T) -> Self
    where
        T: Into<Arc<[ObjectGraphEdge]>>,
    {
        self.object_graph_edges = object_graph_edges.into();
        self
    }

    /// Merge certificate signatures, keeping any existing signature for an
    /// authority. Returns `true` when at least one new signature was added.
    /// This is the single merge rule shared by the durable checkpoint store
    /// and the in-memory serving view so both expose the same certificate.
    pub fn merge_signatures(
        &mut self,
        signatures: &std::collections::BTreeMap<String, Vec<u8>>,
    ) -> bool {
        let mut changed = false;
        for (authority, signature) in signatures {
            if !self.signatures.contains_key(authority) {
                self.signatures.insert(authority.clone(), signature.clone());
                changed = true;
            }
        }
        changed
    }

    /// Refuse checkpoints produced under different execution semantics.
    /// Genesis (sequence 0) is exempt: it is the anchor, not re-executed work.
    pub fn require_current_protocol(&self) -> Result<()> {
        if self.sequence > 0 && self.hash_version != EXECUTION_PROTOCOL_VERSION {
            anyhow::bail!(
                "Checkpoint {} uses protocol version {}, but this binary executes version {}. Resync from genesis or a snapshot instead of replaying legacy state.",
                self.sequence,
                self.hash_version,
                EXECUTION_PROTOCOL_VERSION
            );
        }
        Ok(())
    }

    pub fn hash(&self) -> Result<Vec<u8>> {
        let tx_hashes: Vec<Vec<u8>> =
            self.transactions.iter().map(|tx| tx.transaction_hash().to_vec()).collect();
        let serialized = if self.hash_version == 0 {
            bcs::to_bytes(&(
                self.sequence,
                &tx_hashes,
                &self.state_root,
                &self.prev_checkpoint_hash,
            ))?
        } else if self.hash_version == 1 {
            bcs::to_bytes(&(
                self.hash_version,
                self.sequence,
                &self.vertices,
                &tx_hashes,
                &self.transaction_effects,
                &self.object_changes,
                &self.object_graph_edges,
                &self.state_root,
                self.timestamp,
                &self.prev_checkpoint_hash,
            ))?
        } else {
            bcs::to_bytes(&(
                self.hash_version,
                self.sequence,
                &self.vertices,
                &tx_hashes,
                &self.transaction_effects,
                &self.state_root,
                self.timestamp,
                &self.prev_checkpoint_hash,
            ))?
        };
        Ok(kanari_types::hash::blake3(&serialized).to_vec())
    }

    /// Checkpoint zero carries the canonical object-derived state root, just
    /// like every later checkpoint. There is no empty-root genesis exception
    /// and no root migration path.
    #[must_use]
    pub fn genesis() -> Self {
        Self::genesis_with_state_root(canonical_genesis_state_root().to_vec())
    }

    #[must_use]
    pub fn genesis_with_state_root(state_root: Vec<u8>) -> Self {
        Self {
            hash_version: 0,
            sequence: 0,
            vertices: Vec::new(),
            transactions: Vec::new().into(),
            transaction_effects: Vec::new().into(),
            object_changes: Vec::new().into(),
            object_graph_edges: Vec::new().into(),
            state_root,
            // Placeholder timestamp (0) until a genesis manifest pin
            // replaces it at height 0 (see `genesis_timestamp_ms`):
            // epoch boundaries derive from checkpoint timestamps
            // relative to genesis, so the anchor must never depend on
            // which node initialized the chain or when. The v0 genesis
            // hash excludes the timestamp and the state root is
            // timestamp-independent, so this changes neither.
            timestamp: genesis_timestamp_ms(),
            prev_checkpoint_hash: vec![0u8; 32],
            signatures: std::collections::BTreeMap::new(),
        }
    }
}

/// Genesis timestamp for checkpoints constructed without a manifest
/// pin (in-process/test genesis): zero — the placeholder epoch anchor.
/// Production nodes initializing from a genesis manifest replace it
/// with the manifest-pinned actual creation time
/// (`GenesisManifest::genesis_timestamp_ms`, applied at height 0 via
/// `Blockchain::pin_genesis_timestamp`) before any checkpoint commits;
/// the first committed checkpoint rebases epoch 0's start to its own
/// consensus timestamp either way. There is deliberately no fallback
/// anchor constant: the manifest is the single source of genesis time.
fn genesis_timestamp_ms() -> u64 {
    0
}

/// Compute once from a fresh canonical object state. Cached because many
/// constructors ask for genesis during engine startup and tests.
fn canonical_genesis_state_root() -> &'static [u8] {
    static ROOT: OnceLock<Vec<u8>> = OnceLock::new();
    ROOT.get_or_init(|| {
        StateManager::new_in_memory()
            .try_compute_state_root()
            .invariant("failed to compute canonical genesis state root")
    })
}

/// Canonical genesis root for validation outside the checkpoint constructor.
#[must_use]
pub fn canonical_genesis_root() -> Vec<u8> {
    canonical_genesis_state_root().to_vec()
}

/// Expected genesis root for a deployment genesis-address pair. The
/// canonical pair uses the cached canonical root; a custom pair computes
/// the root of a fresh genesis state created with those addresses, which
/// is the only genesis such a deployment may boot (startup-only cost).
#[must_use]
pub fn genesis_root_for_addresses(genesis_addresses: GenesisAddresses) -> Vec<u8> {
    if genesis_addresses.is_canonical() {
        return canonical_genesis_root();
    }
    StateManager::try_new_in_memory_with_genesis_addresses(genesis_addresses)
        .invariant("failed to compute deployment genesis state")
        .try_compute_state_root()
        .invariant("failed to compute deployment genesis state root")
}
