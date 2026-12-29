// Copyright (c) KanariNetwork, Inc.
// SPDX-License-Identifier: Apache-2.0

//! Core RPC data types.

use kanari_types::event::Event;
use kanari_types::transaction::{
    ObjectChange, ObjectGraphEdge, ObjectOwnerKind, SignedTransaction, TransactionEffects,
};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// Owner info response
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OwnerInfo {
    pub owner: String,
    pub modules: Vec<String>,
    pub balances: BTreeMap<String, u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub owned_object_count: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub owned_objects: Option<Vec<ObjectInfo>>,
}

/// Checkpoint-backed block view response.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BlockInfo {
    pub height: u64,
    pub timestamp: u64,
    pub hash: String,
    pub prev_hash: String,
    pub tx_count: usize,
    pub state_root: String,
    pub events: Vec<RpcEvent>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BlockchainStats {
    pub height: u64,
    /// Current stored epoch, advanced at checkpoint commit on scheduled
    /// boundaries from the genesis anchor. This is the same value
    /// stamped into `tx_context::epoch` during execution and used by
    /// mempool admission for zkLogin `max_epoch` expiry.
    pub epoch: u64,
    /// Start timestamp (ms) of the current epoch.
    pub epoch_start_timestamp_ms: u64,
    /// Length of one epoch in milliseconds (stored protocol parameter).
    pub epoch_duration_ms: u64,
    /// Authorities in effect for the current epoch (scheduled roster
    /// when a schedule is installed, else the configured roster). The
    /// scheduling epoch is `epoch` itself.
    pub committee_authorities: Vec<String>,
    pub total_blocks: usize,
    pub total_transactions: usize,
    pub pending_transactions: usize,
    pub total_owners: usize,
    pub total_supply: u64,
    pub state_root: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ObjectInfo {
    pub id: String,
    pub owner: String,
    pub owner_kind: ObjectOwnerKind,
    pub type_name: String,
    pub data: Vec<u8>,
    pub version: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub digest: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum RpcObjectOwnerKindFilter {
    Address,
    Shared,
    Immutable,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BlockData {
    pub height: u64,
    pub timestamp: u64,
    pub hash: String,
    pub prev_hash: String,
    pub state_root: String,
    pub tx_count: usize,
    pub events: Vec<Event>,
    #[serde(skip_serializing_if = "Vec::is_empty", default)]
    pub transaction_effects: Vec<TransactionEffects>,
    #[serde(skip_serializing_if = "Vec::is_empty", default)]
    pub object_changes: Vec<ObjectChange>,
    #[serde(skip_serializing_if = "Vec::is_empty", default)]
    pub object_graph_edges: Vec<ObjectGraphEdge>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FullBlockData {
    pub height: u64,
    pub timestamp: u64,
    pub hash: String,
    pub prev_hash: String,
    pub state_root: String,
    pub tx_count: usize,
    pub events: Vec<Event>,
    pub transactions: Vec<SignedTransaction>,
    #[serde(skip_serializing_if = "Vec::is_empty", default)]
    pub transaction_effects: Vec<TransactionEffects>,
    #[serde(skip_serializing_if = "Vec::is_empty", default)]
    pub object_changes: Vec<ObjectChange>,
    #[serde(skip_serializing_if = "Vec::is_empty", default)]
    pub object_graph_edges: Vec<ObjectGraphEdge>,
    pub vertices: Vec<String>,
    /// Authority signatures over the checkpoint hash (quorum certificate),
    /// merged by pull-sync clients across authority endpoints.
    #[serde(default)]
    pub signatures: std::collections::BTreeMap<String, Vec<u8>>,
}

/// Event emitted by Move runtime (RPC representation)
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RpcEvent {
    pub key: Vec<u8>,
    pub sequence_number: u64,
    pub type_tag: String,
    pub event_data: Vec<u8>,
}
