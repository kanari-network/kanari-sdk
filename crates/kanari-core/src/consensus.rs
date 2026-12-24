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
/// this binary. Version 4 adds checkpoint quorum certificates (authority
/// signatures over checkpoint hash). Older checkpoints are not replayed:
/// their execution/verification semantics differ. Operators must resync from
/// genesis or a snapshot.
pub const EXECUTION_PROTOCOL_VERSION: u8 = 4;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct CheckpointSignature {
    pub authority: String,
    pub signature: Vec<u8>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq, Eq)]
pub struct CheckpointCert {
    #[serde(default)]
    pub signatures: Vec<CheckpointSignature>,
}

impl CheckpointCert {
    pub fn is_empty(&self) -> bool {
        self.signatures.is_empty()
    }

    pub fn merge_from(&mut self, other: &CheckpointCert) {
        for sig in &other.signatures {
            if !self
                .signatures
                .iter()
                .any(|s| s.authority == sig.authority && s.signature == sig.signature)
            {
                self.signatures.push(sig.clone());
            }
        }
    }
}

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
    /// Quorum certificate (authority signatures over checkpoint hash).
    #[serde(default)]
    pub cert: CheckpointCert,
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
            cert: CheckpointCert::default(),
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
            // v2+ (including v4): hash is over checkpoint body; cert signs hash.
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

    pub fn cert_signing_message(hash: &[u8]) -> Vec<u8> {
        const DOMAIN: &[u8] = b"KANARI_CHECKPOINT_CERT_V1";
        let mut msg = Vec::with_capacity(DOMAIN.len() + hash.len());
        msg.extend_from_slice(DOMAIN);
        msg.extend_from_slice(hash);
        msg
    }

    pub fn quorum_threshold(committee_len: usize) -> usize {
        if committee_len == 0 {
            return 0;
        }
        // BFT-style quorum: 2f+1 for n = 3f+1 (floor form).
        (committee_len * 2).div_ceil(3)
    }

    pub fn sign_cert(
        &mut self,
        authority_id: &str,
        signing_key: &ed25519_dalek::SigningKey,
    ) -> Result<()> {
        use ed25519_dalek::Signer as _;
        let hash = self.hash()?;
        let msg = Self::cert_signing_message(&hash);
        let sig = signing_key.sign(&msg);
        let sig_bytes = sig.to_bytes().to_vec();
        if !self
            .cert
            .signatures
            .iter()
            .any(|s| s.authority == authority_id && s.signature == sig_bytes)
        {
            self.cert.signatures.push(CheckpointSignature {
                authority: authority_id.to_string(),
                signature: sig_bytes,
            });
        }
        Ok(())
    }

    pub fn verify_cert_signatures(
        &self,
        committee: &[String],
        public_keys: &std::collections::BTreeMap<String, Vec<u8>>,
    ) -> Result<usize> {
        use ed25519_dalek::Verifier as _;
        if self.sequence == 0 {
            return Ok(0);
        }
        anyhow::ensure!(!committee.is_empty(), "checkpoint cert verification requires committee");
        let hash = self.hash()?;
        let msg = Self::cert_signing_message(&hash);
        let mut seen = std::collections::BTreeSet::new();
        let mut valid = 0usize;
        for sig in &self.cert.signatures {
            let normalized = sig.authority.trim().to_ascii_lowercase();
            // Signatures from authorities outside the committee are
            // ignored; only committee members count toward quorum.
            if !committee.iter().any(|a| a == &normalized) {
                continue;
            }
            if !seen.insert(normalized.clone()) {
                // Duplicate authority: ignore extra signatures.
                continue;
            }
            let vk = Self::cert_verifying_key(&normalized, public_keys).map_err(|e| {
                anyhow::anyhow!(
                    "checkpoint {} cert authority key invalid: {}: {}",
                    self.sequence,
                    sig.authority,
                    e
                )
            })?;
            let sig_arr: [u8; 64] = sig.signature.as_slice().try_into().map_err(|_| {
                anyhow::anyhow!("checkpoint {} cert signature has invalid length", self.sequence)
            })?;
            let signature = ed25519_dalek::Signature::from_bytes(&sig_arr);
            vk.verify(&msg, &signature).map_err(|_| {
                anyhow::anyhow!(
                    "checkpoint {} cert signature invalid for {}",
                    self.sequence,
                    sig.authority
                )
            })?;
            valid += 1;
        }
        Ok(valid)
    }

    /// Resolve the verifying key for a cert authority. Production authority
    /// ids are `0x` + hex of the 32-byte Ed25519 public key; other ids fall
    /// back to the engine-provided public key map.
    fn cert_verifying_key(
        authority: &str,
        public_keys: &std::collections::BTreeMap<String, Vec<u8>>,
    ) -> Result<ed25519_dalek::VerifyingKey> {
        if let Some(hex_str) = authority.strip_prefix("0x")
            && let Ok(bytes) = hex::decode(hex_str)
            && bytes.len() == 32
        {
            let pk_arr: [u8; 32] = bytes
                .as_slice()
                .try_into()
                .map_err(|_| anyhow::anyhow!("checkpoint cert authority has invalid length"))?;
            return ed25519_dalek::VerifyingKey::from_bytes(&pk_arr)
                .map_err(|_| anyhow::anyhow!("checkpoint cert authority key invalid"));
        }
        let pk = public_keys
            .get(authority)
            .ok_or_else(|| anyhow::anyhow!("unknown cert authority key: {}", authority))?;
        let pk_arr: [u8; 32] = pk
            .as_slice()
            .try_into()
            .map_err(|_| anyhow::anyhow!("checkpoint cert authority has invalid length"))?;
        ed25519_dalek::VerifyingKey::from_bytes(&pk_arr)
            .map_err(|_| anyhow::anyhow!("checkpoint cert authority key invalid"))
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
            cert: CheckpointCert::default(),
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

#[cfg(test)]
mod adversarial_cert_tests {
    use super::*;
    use ed25519_dalek::SigningKey;
    use std::collections::BTreeMap;

    fn key(seed: u8) -> SigningKey {
        SigningKey::from_bytes(&[seed; 32])
    }

    fn committee(keys: &[(&str, &SigningKey)]) -> (Vec<String>, BTreeMap<String, Vec<u8>>) {
        let mut committee = Vec::new();
        let mut pks = BTreeMap::new();
        for (id, k) in keys {
            committee.push((*id).to_string());
            pks.insert((*id).to_string(), k.verifying_key().to_bytes().to_vec());
        }
        (committee, pks)
    }

    fn checkpoint(seq: u64, prev_byte: u8, state_byte: u8) -> Checkpoint {
        Checkpoint::new(
            seq,
            vec![],
            Vec::<SignedTransaction>::new(),
            vec![state_byte; 32],
            seq,
            vec![prev_byte; 32],
        )
    }

    #[test]
    fn cert_signature_does_not_verify_for_different_checkpoint_hash() {
        let k1 = key(1);
        let a1 = "0x1".to_string();
        let (committee, pks) = committee(&[("0x1", &k1)]);

        let mut cp_a = checkpoint(1, 1, 10);
        cp_a.sign_cert(&a1, &k1).unwrap();
        assert_eq!(cp_a.verify_cert_signatures(&committee, &pks).unwrap(), 1);

        // Move signature onto a different checkpoint (same seq, different state/hash).
        let mut cp_b = checkpoint(1, 1, 99);
        cp_b.cert = cp_a.cert.clone();
        let err = cp_b.verify_cert_signatures(&committee, &pks).unwrap_err().to_string();
        assert!(err.contains("signature invalid"), "stale/wrong-hash cert must not verify: {err}");
    }

    #[test]
    fn equivocation_same_authority_different_hash_does_not_inflate_quorum() {
        let k1 = key(1);
        let k2 = key(2);
        let k3 = key(3);
        let (committee, pks) = committee(&[("0x1", &k1), ("0x2", &k2), ("0x3", &k3)]);
        assert_eq!(Checkpoint::quorum_threshold(committee.len()), 2);

        let mut cp_target = checkpoint(7, 2, 20);
        // Valid sig from authority 1 for the target.
        cp_target.sign_cert("0x1", &k1).unwrap();

        // Authority 2 equivocates: signs a DIFFERENT checkpoint hash.
        let mut other = checkpoint(7, 2, 99);
        other.sign_cert("0x2", &k2).unwrap();
        // Merge the equivocated signature into the target cert.
        cp_target.cert.merge_from(&other.cert);

        // The equivocated sig is for a different hash: it must not verify for the target.
        // Because the first entry for authority 2 is the equivocated one (inserted by merge),
        // verification must fail (fail-closed) rather than counting it.
        let err = cp_target.verify_cert_signatures(&committee, &pks).unwrap_err().to_string();
        assert!(err.contains("signature invalid"), "equivocated sig must be rejected: {err}");

        // If the valid signature is present first, a later duplicate authority entry is ignored
        // (order-stable, no inflation).
        let mut safe = checkpoint(7, 2, 20);
        safe.sign_cert("0x1", &k1).unwrap();
        safe.sign_cert("0x2", &k2).unwrap(); // valid for target
        let valid_first = safe.cert.signatures[0].clone();
        safe.cert.signatures.push(valid_first); // duplicate authority+sig
        let valid = safe.verify_cert_signatures(&committee, &pks).unwrap();
        assert_eq!(valid, 2);
    }

    #[test]
    fn partial_gossip_merge_reaches_quorum_without_duplicates() {
        let k1 = key(1);
        let k2 = key(2);
        let k3 = key(3);
        let (committee, pks) = committee(&[("0x1", &k1), ("0x2", &k2), ("0x3", &k3)]);
        let quorum = Checkpoint::quorum_threshold(committee.len());
        assert_eq!(quorum, 2);

        let mut base = checkpoint(5, 3, 30);
        base.sign_cert("0x1", &k1).unwrap();
        assert_eq!(base.verify_cert_signatures(&committee, &pks).unwrap(), 1);

        // Partial gossip: deliver authority 2's cert.
        let mut from2 = checkpoint(5, 3, 30);
        from2.sign_cert("0x2", &k2).unwrap();
        base.cert.merge_from(&from2.cert);
        assert_eq!(base.verify_cert_signatures(&committee, &pks).unwrap(), 2);
        assert!(2 >= quorum);

        // Duplicate merge is idempotent.
        let before = base.cert.signatures.len();
        base.cert.merge_from(&from2.cert);
        assert_eq!(base.cert.signatures.len(), before);
        assert_eq!(base.verify_cert_signatures(&committee, &pks).unwrap(), 2);
    }

    #[test]
    fn signatures_from_outside_committee_are_ignored_for_quorum() {
        let k1 = key(1);
        let k_outsider = key(9);
        let (committee, pks) = committee(&[("0x1", &k1)]);
        let mut cp = checkpoint(2, 1, 11);
        cp.sign_cert("0x1", &k1).unwrap();
        // Outsider signs same checkpoint.
        cp.sign_cert("0xoutsider", &k_outsider).unwrap();
        let valid = cp.verify_cert_signatures(&committee, &pks).unwrap();
        assert_eq!(valid, 1, "outsider signature must not count toward quorum");
    }

    #[test]
    fn duplicate_authority_signature_does_not_count_twice() {
        let k1 = key(1);
        let (committee, pks) = committee(&[("0x1", &k1)]);
        let mut cp = checkpoint(3, 1, 12);
        cp.sign_cert("0x1", &k1).unwrap();
        // Force a duplicate entry (different object, same authority+sig would be deduped by merge_from;
        // this simulates a malformed cert carrying two entries for same authority).
        let dup = cp.cert.signatures[0].clone();
        cp.cert.signatures.push(dup);
        let valid = cp.verify_cert_signatures(&committee, &pks).unwrap();
        assert_eq!(valid, 1);
    }

    #[test]
    fn equivocated_duplicate_authority_after_valid_sig_is_ignored() {
        let k1 = key(1);
        let k2 = key(2);
        let k3 = key(3);
        let (committee, pks) = committee(&[("0x1", &k1), ("0x2", &k2), ("0x3", &k3)]);

        let mut cp_target = checkpoint(8, 2, 20);
        cp_target.sign_cert("0x1", &k1).unwrap();
        cp_target.sign_cert("0x2", &k2).unwrap(); // valid for target

        // Attacker appends an equivocated sig for authority 0x2 (signed different hash).
        let mut other = checkpoint(8, 2, 99);
        other.sign_cert("0x2", &k2).unwrap();
        let bad = other.cert.signatures[0].clone();
        cp_target.cert.signatures.push(bad);

        // First-seen valid sig wins; duplicate authority is ignored (no error, no inflation).
        let valid = cp_target.verify_cert_signatures(&committee, &pks).unwrap();
        assert_eq!(valid, 2);
    }

    #[test]
    fn quorum_threshold_matches_bft_expectation() {
        assert_eq!(Checkpoint::quorum_threshold(0), 0);
        assert_eq!(Checkpoint::quorum_threshold(1), 1);
        assert_eq!(Checkpoint::quorum_threshold(2), 2);
        assert_eq!(Checkpoint::quorum_threshold(3), 2);
        assert_eq!(Checkpoint::quorum_threshold(4), 3);
        assert_eq!(Checkpoint::quorum_threshold(5), 4);
    }
}
