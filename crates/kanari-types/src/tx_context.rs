// Copyright (c) KanariNetwork, Inc.
// SPDX-License-Identifier: Apache-2.0

use crate::address::Address;
use anyhow::{Context, Result};
use move_core_types::{
    account_address::AccountAddress, identifier::Identifier, language_storage::ModuleId,
};
use serde::{Deserialize, Serialize};

/// Transaction context structure
#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct TxContextRecord {
    pub sender: crate::address::Address,
    pub tx_hash: Vec<u8>,
    pub epoch: u64,
    pub epoch_timestamp_ms: u64,
    pub ids_created: u64,
}

impl TxContextRecord {
    /// Create a new transaction context
    pub fn new(
        sender: crate::address::Address,
        tx_hash: Vec<u8>,
        epoch: u64,
        epoch_timestamp_ms: u64,
        ids_created: u64,
    ) -> Self {
        Self { sender, tx_hash, epoch, epoch_timestamp_ms, ids_created }
    }

    /// Create from AccountAddress
    pub fn from_address(
        sender: AccountAddress,
        tx_hash: Vec<u8>,
        epoch: u64,
        epoch_timestamp_ms: u64,
        ids_created: u64,
    ) -> Self {
        // Convert Move AccountAddress into canonical Address type
        let addr: crate::address::Address = sender.into();
        Self::new(addr, tx_hash, epoch, epoch_timestamp_ms, ids_created)
    }

    /// Get sender address
    pub fn sender(&self) -> &crate::address::Address {
        &self.sender
    }

    /// Get current epoch
    pub fn epoch(&self) -> u64 {
        self.epoch
    }
    /// Return tx hash bytes
    pub fn tx_hash(&self) -> &Vec<u8> {
        &self.tx_hash
    }

    /// Return epoch start time in milliseconds
    pub fn epoch_timestamp_ms(&self) -> u64 {
        self.epoch_timestamp_ms
    }

    /// Number of ids created in this transaction
    pub fn ids_created(&self) -> u64 {
        self.ids_created
    }
}

/// TxContext module constants and utilities
pub struct TxContextModule;

impl TxContextModule {
    pub const TX_CONTEXT_MODULE: &'static str = "tx_context";
    /// Name of the TxContext struct in Move
    pub const TX_CONTEXT_STRUCT: &'static str = "TxContext";

    /// Length of the transaction hash used to derive fresh object ids.
    pub const TX_HASH_LENGTH: u64 = 32;

    /// Domain separator for pseudo transaction hashes built for `TxContext`.
    pub const TX_HASH_DOMAIN: &'static [u8] = b"kanari-txctx-v1";

    /// Genesis epoch: `epoch_at_timestamp_ms(genesis_ts, genesis_ts)`.
    pub const DEFAULT_EPOCH: u64 = 0;

    /// Length of one epoch in milliseconds (24h, Sui-parity). The
    /// canonical protocol parameter lives in `crate::protocol`; stored
    /// epoch state carries its own duration snapshot.
    pub const EPOCH_DURATION_MS: u64 = crate::protocol::EPOCH_DURATION_MS;

    /// Epoch for a checkpoint timestamp: whole `EPOCH_DURATION_MS`
    /// units elapsed since `genesis_timestamp_ms` (the genesis
    /// checkpoint's recorded creation time), saturating at 0 before it.
    ///
    /// This is the single authoritative epoch derivation: the value in
    /// `tx_context::epoch` during execution, the mempool-admission
    /// zkLogin expiry clock, and the RPC-reported epoch are all this
    /// function applied to committed checkpoint timestamps. Scheduled
    /// boundaries from the genesis anchor make the derived value equal
    /// to a stored epoch that advances on schedule (Sui's model) at
    /// every checkpoint, while deriving from genesis-anchored
    /// timestamps keeps numbering starting at 0 and execution
    /// deterministic across validators — never the local clock.
    #[must_use]
    pub fn epoch_at_timestamp_ms(timestamp_ms: u64, genesis_timestamp_ms: u64) -> u64 {
        timestamp_ms.saturating_sub(genesis_timestamp_ms) / Self::EPOCH_DURATION_MS
    }

    /// Default epoch timestamp (milliseconds) for synthesized `TxContext`
    /// values on genesis/test runtimes that were not constructed with a
    /// chain timestamp.
    pub const DEFAULT_EPOCH_TIMESTAMP_MS: u64 = 0;

    /// Fresh `TxContext` values start with no ids created.
    pub const DEFAULT_IDS_CREATED: u64 = 0;

    /// Derive the fresh object address for `(tx_hash, ids_created)`, exactly
    /// as the `derive_id` native does (`0xf1 || tx_hash || counter`, Blake2b-256).
    /// Returns `None` unless `tx_hash` is a 32-byte transaction digest. Native
    /// PTB commands (e.g. `SplitCoins`) use this to mint ids that cannot
    /// collide with ids derived inside Move calls of the same transaction.
    pub fn derive_object_address(
        tx_hash: &[u8],
        ids_created: u64,
    ) -> Option<move_core_types::account_address::AccountAddress> {
        use blake2::{Blake2b, Digest};
        if tx_hash.len() != Self::TX_HASH_LENGTH as usize {
            return None;
        }
        let mut hasher = Blake2b::<blake2::digest::consts::U32>::new();
        hasher.update([0xf1]);
        hasher.update(tx_hash);
        hasher.update(ids_created.to_le_bytes());
        let digest = hasher.finalize();
        move_core_types::account_address::AccountAddress::from_bytes(digest.as_slice()).ok()
    }

    /// Abort codes from `tx_context.move`.
    pub const E_BAD_TX_HASH_LENGTH: u64 = 0;
    pub const E_NO_IDS_CREATED: u64 = 1;

    /// Get the module ID for kanari_system::tx_context
    pub fn get_module_id() -> Result<ModuleId> {
        let address = AccountAddress::from_hex_literal(Address::KANARI_SYSTEM_ADDRESS)
            .context("Invalid system address")?;

        let module_name =
            Identifier::new(Self::TX_CONTEXT_MODULE).context("Invalid tx_context module name")?;

        Ok(ModuleId::new(address, module_name))
    }

    /// Get function names used in tx_context module
    pub fn function_names() -> TxContextFunctions {
        TxContextFunctions {
            sender: "sender",
            epoch: "epoch",
            digest: "digest",
            epoch_timestamp_ms: "epoch_timestamp_ms",
            fresh_object_address: "fresh_object_address",
            derive_id: "derive_id",
            new: "new",
            new_from_hint: "new_from_hint",
            dummy: "dummy",
            get_ids_created: "get_ids_created",
            last_created_object_id: "last_created_object_id",
            increment_epoch_number: "increment_epoch_number",
            increment_epoch_timestamp: "increment_epoch_timestamp",
        }
    }
}

/// TxContext module function names
pub struct TxContextFunctions {
    pub sender: &'static str,
    pub epoch: &'static str,
    pub digest: &'static str,
    pub epoch_timestamp_ms: &'static str,
    pub fresh_object_address: &'static str,
    pub derive_id: &'static str,
    /// The remaining seven are `#[test_only]` in `tx_context.move`.
    pub new: &'static str,
    pub new_from_hint: &'static str,
    pub dummy: &'static str,
    pub get_ids_created: &'static str,
    pub last_created_object_id: &'static str,
    pub increment_epoch_number: &'static str,
    pub increment_epoch_timestamp: &'static str,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::address::Address as KanariAddress;

    #[test]
    fn test_tx_context_creation() {
        let tx_hash = vec![1, 2, 3, 4];

        let addr = AccountAddress::from_hex_literal(KanariAddress::STD_ADDRESS).unwrap();
        let ctx = TxContextRecord::from_address(addr, tx_hash.clone(), 5, 1_600_000_000, 2);
        let expected_addr: crate::address::Address = addr.into();
        assert_eq!(ctx.sender(), &expected_addr);
        assert_eq!(ctx.epoch(), 5);
        assert_eq!(ctx.tx_hash(), &tx_hash);
        assert_eq!(ctx.epoch_timestamp_ms(), 1_600_000_000);
        assert_eq!(ctx.ids_created(), 2);
    }

    #[test]
    fn epoch_derivation_is_pure_and_monotonic() {
        let day = TxContextModule::EPOCH_DURATION_MS;
        // Genesis-anchored numbering starts at 0 at genesis time.
        assert_eq!(TxContextModule::epoch_at_timestamp_ms(0, 0), 0);
        assert_eq!(TxContextModule::epoch_at_timestamp_ms(day - 1, 0), 0);
        assert_eq!(TxContextModule::epoch_at_timestamp_ms(day, 0), 1);
        assert_eq!(TxContextModule::epoch_at_timestamp_ms(2 * day + 5, 0), 2);
        let anchor = 1_700_000_000_000;
        assert_eq!(TxContextModule::epoch_at_timestamp_ms(anchor, anchor), 0);
        assert_eq!(TxContextModule::epoch_at_timestamp_ms(anchor + day - 1, anchor), 0);
        assert_eq!(TxContextModule::epoch_at_timestamp_ms(anchor + day, anchor), 1);
        // Timestamps before the anchor saturate to genesis epoch 0.
        assert_eq!(TxContextModule::epoch_at_timestamp_ms(anchor - 1, anchor), 0);
        assert_eq!(
            TxContextModule::epoch_at_timestamp_ms(
                TxContextModule::DEFAULT_EPOCH_TIMESTAMP_MS,
                TxContextModule::DEFAULT_EPOCH_TIMESTAMP_MS
            ),
            TxContextModule::DEFAULT_EPOCH
        );
    }

    #[test]
    fn derive_object_address_matches_sui_vector() {
        let tx_digest: Vec<u8> = (0..32).collect();
        let object_id =
            TxContextModule::derive_object_address(&tx_digest, 7).expect("valid digest");
        assert_eq!(
            object_id,
            AccountAddress::from_hex_literal(
                "0x8ed0605189df8c9a7532bdf2ca8d5287d20c5b569e30219263b04bccab9b23bd"
            )
            .unwrap()
        );
        assert!(TxContextModule::derive_object_address(&[0; 31], 0).is_none());
    }

    #[test]
    fn test_module_id() {
        let module_id = TxContextModule::get_module_id();
        assert!(module_id.is_ok());
    }
}
