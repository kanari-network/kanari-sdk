// Copyright (c) KanariNetwork, Inc.
// SPDX-License-Identifier: Apache-2.0

//! Node protocol bounds, format versions and persistence keys.
//!
//! These values used to be inline literals in `kanari-core`. Keeping them here
//! makes the engine, mempool, DAG and query layers consume the same values as
//! the rest of the SDK without changing any byte, limit, or key that is
//! already persisted.

// ---------------------------------------------------------------------------
// Format versions
// ---------------------------------------------------------------------------

pub const GENESIS_MANIFEST_FORMAT_VERSION: u32 = 1;
/// Pinned Kanari chain protocol generation: the versioned object model
/// (immutable `objectv:<id>:<version>` entries named by
/// `object_latest:<id>` pointers, versioned conflict refs in execution).
/// This is the runtime state-schema generation — stores stamped with any
/// other version refuse to boot and must be rebuilt. It is a Kanari-local
/// pin, not a Sui wire/protocol compatibility claim.
pub const CHAIN_PROTOCOL_VERSION: u32 = 2;
pub const STATE_SCHEMA_VERSION: &str = "canonical-state-root-v7";
pub const STATE_SNAPSHOT_FORMAT_VERSION: u32 = 2;

// ---------------------------------------------------------------------------
// Transaction and DAG bounds
// ---------------------------------------------------------------------------

/// Keeps a DAG vertex comfortably below the node's bounded gossip frame limit.
pub const MAX_DAG_VERTEX_TRANSACTIONS: usize = 512;
/// Vertex JSON/hex encoding can approach 2x the BCS transaction bytes.
pub const MAX_DAG_VERTEX_TRANSACTION_BYTES: usize = 350 * 1024;
pub const DEFAULT_MAX_DAG_VERTEX_TXS_PER_HOT_OBJECT: usize = 64;
pub const DEFAULT_MAX_OWNED_FAST_CHECKPOINT_TRANSACTIONS: usize = 100_000;

pub const MAX_TRANSACTION_BYTES: usize = 256 * 1024;
pub const MAX_TRANSACTION_GAS_LIMIT: u64 = 10_000_000;
pub const MAX_TRANSACTION_OBJECTS: usize = 1_000;

/// Native transfers create one recipient `Coin<T>` object, matching
/// `0x2::pay::split_and_transfer`. DeFi calls can use that single coin as both
/// a mutable Move input and the gas coin (Sui-style gas coin overlap), so no
/// recipient-side fan-out is needed. Bounded by [`MAX_TRANSACTION_OBJECTS`].
pub const AUTO_NATIVE_TRANSFER_OUTPUT_PARTS: usize = 1;
/// Domain separator for deterministic native-transfer output object ids.
pub const NATIVE_TRANSFER_OUTPUT_ID_DOMAIN: &[u8] = b"kanari:native_transfer_output:v2:";

// ---------------------------------------------------------------------------
// Mempool and retention bounds
// ---------------------------------------------------------------------------

pub const MAX_MEMPOOL_SIZE: usize = 100_000;
pub const MAX_MEMPOOL_BYTES: usize = 256 * 1024 * 1024;
pub const MAX_PENDING_PER_PRIMARY_ACCESS_LANE: u64 = 64;
pub const MAX_PENDING_PER_SENDER: u64 = 256;
pub const MAX_PERSISTED_RECENT_TX_HASHES: usize = 100_000;
pub const DEFAULT_PROOF_CACHE_CAPACITY: usize = 1_000;

/// Length of one epoch in milliseconds (24h). Protocol parameter: the
/// stored epoch state carries the duration it was initialized with, so
/// changing this constant in a coordinated upgrade only affects future
/// boundaries — past epochs are never reinterpreted.
pub const EPOCH_DURATION_MS: u64 = 86_400_000;

pub const MAX_RETAINED_BLOCKS: usize = 1000;
pub const MAX_RETAINED_TX_HASHES: usize = 2_000_000;

// ---------------------------------------------------------------------------
// Query and sync bounds
// ---------------------------------------------------------------------------

pub const MAX_REMOTE_SNAPSHOT_ENTRIES: usize = 100_000;
pub const DEFAULT_MAX_SNAPSHOT_ENTRIES: usize = 4096;
pub const MAX_QUERY_RESULTS: usize = 1024;

pub const DEFAULT_MAX_RUNTIME_WORKERS: usize = 8;
pub const MAX_RUNTIME_WORKERS: usize = 64;
pub const DEFAULT_OWNED_FASTPATH_AUDIT_INTERVAL: u64 = 256;
pub const DEFAULT_SYNC_ADMISSION_LAG: u64 = 2;
pub const DEFAULT_DEPENDENCY_APPLY_BATCH_CAP: usize = 100_000;

// ---------------------------------------------------------------------------
// Consensus and time
// ---------------------------------------------------------------------------

pub const NANOS_PER_MILLISECOND: u64 = 1_000_000;
pub const DAG_CHAIN_ID: &str = "kanari-v2-mysticeti";
pub const DAG_CLEANUP_INTERVAL_SECS: u64 = 10;

pub const DEFAULT_NETWORK: &str = "testnet";
pub const DEFAULT_AUTHORITY_ID: &str = "0xDEFAULT_AUTHORITY";

// ---------------------------------------------------------------------------
// Core persistence keys (spellings are part of the on-disk format)
// ---------------------------------------------------------------------------

pub const CHECKPOINT_TRANSACTIONS_KEY_PREFIX: &str = "checkpoint_txs";
pub const CHECKPOINT_METADATA_KEY_PREFIX: &str = "checkpoint_meta";
/// Hash of a checkpoint whose transaction payload was pruned. Recovery
/// recomputes checkpoint hashes from transactions, so without this record a
/// pruned database could never validate the next checkpoint's prev-hash.
pub const PRUNED_CHECKPOINT_HASH_KEY_PREFIX: &str = "checkpoint_pruned_hash";

pub const PENDING_CHECKPOINT_COMMIT_KEY: &[u8] = b"runtime:pending_checkpoint_commit_v1";
pub const TX_PAYLOAD_KEY_PREFIX: &[u8] = b"tx_payload/";
pub const TX_INDEX_KEY_PREFIX: &[u8] = b"tx_index/";
pub const RECENT_TRANSACTION_HASHES_KEY: &[u8] = b"tx_recent";
pub const HISTORY_PRUNED_THROUGH_KEY: &[u8] = b"runtime:history_pruned_through";
pub const HISTORY_PERSISTED_THROUGH_KEY: &[u8] = b"runtime:history_persisted_through";
