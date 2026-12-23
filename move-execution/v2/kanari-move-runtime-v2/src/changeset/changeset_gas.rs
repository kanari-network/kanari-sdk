// Copyright (c) KanariNetwork, Inc.
// SPDX-License-Identifier: Apache-2.0

//! Object-derived gas accounting on a changeset.
//!
//! There is no fee amount, recipient or settlement-coin metadata here. The
//! engine creates a real DAO-owned `Coin<T>` object for every non-zero fee and
//! records only its id. Every consumer reads the amount/owner/type from those
//! objects, so a fee can never exist as a ledger-only credit.

use crate::changeset::{ChangeSet, CreatedObject};
use kanari_types::coin::CoinModule;
use kanari_types::gas_coin::GAS_COIN;
use kanari_types::genesis::GenesisModule;
use kanari_types::layout::{MOVE_U64_BYTES, MOVE_UID_BYTES};
use kanari_types::object::INITIAL_OBJECT_VERSION;
use move_core_types::account_address::AccountAddress;
use std::sync::atomic::{AtomicU64, Ordering};

/// Test/helper-only seed: distinct calls must not collapse onto one fee object.
/// Consensus execution uses the transaction hash through
/// `add_gas_fee_coin_object` and never touches this counter.
static HELPER_FEE_SEED: AtomicU64 = AtomicU64::new(0);

fn next_helper_fee_seed() -> [u8; MOVE_U64_BYTES] {
    HELPER_FEE_SEED.fetch_add(1, Ordering::Relaxed).to_le_bytes()
}

impl ChangeSet {
    /// Create a real `Coin<T>` object for a fee and reference it from this
    /// changeset. `seed` must make the id unique per transaction (the engine
    /// uses the transaction hash); tests pass a fixed seed.
    pub fn add_gas_fee_coin_object(
        &mut self,
        collector: AccountAddress,
        coin_type: &str,
        amount: u64,
        seed: &[u8],
    ) -> String {
        let normalized = CoinModule::normalize_token_type(coin_type);
        let object_type = CoinModule::coin_type(&normalized);
        let mut ordinal = GenesisModule::INITIAL_ORDINAL;
        let object_address = loop {
            let mut input = CoinModule::FEE_COIN_OBJECT_ID_DOMAIN.to_vec();
            input.extend_from_slice(seed);
            input.extend_from_slice(collector.as_ref());
            input.extend_from_slice(normalized.as_bytes());
            input.extend_from_slice(&amount.to_le_bytes());
            input.extend_from_slice(&ordinal.to_le_bytes());
            let candidate = AccountAddress::new(kanari_types::hash::blake3(&input));
            // Compare canonical spellings: created objects store canonical ids,
            // while `to_hex_literal` can drop leading zero bytes.
            let candidate_id = crate::common::ids::object_id_for_address(&candidate);
            if !self.created_objects.iter().any(|(id, _)| id == &candidate_id) {
                break candidate;
            }
            ordinal = ordinal.saturating_add(1);
        };
        let object_id = crate::common::ids::object_id_for_address(&object_address);
        // The coin's UID is its own object address. A zero UID would make every
        // fee coin share the same UID, so any Move code deriving from it would
        // alias them. There is no legacy mode: old checkpoints must be
        // re-synced from a snapshot/genesis rather than re-executed with
        // different semantics.
        let mut data = Vec::with_capacity(MOVE_UID_BYTES + MOVE_U64_BYTES);
        data.extend_from_slice(object_address.as_ref());
        data.extend_from_slice(&amount.to_le_bytes());
        self.add_created_object(
            collector,
            object_type,
            data,
            INITIAL_OBJECT_VERSION,
            None,
            None,
            Some(object_id.clone()),
        );
        self.add_gas_fee_coin(object_id.clone());
        object_id
    }

    /// Convenience for native-gas callers and tests.
    pub fn collect_gas(&mut self, collector: AccountAddress, amount: u64) -> String {
        self.add_gas_fee_coin_object(collector, GAS_COIN, amount, &next_helper_fee_seed())
    }

    /// Convenience for non-native-gas callers and tests.
    pub fn collect_gas_for_coin(
        &mut self,
        collector: AccountAddress,
        coin_type: &str,
        amount: u64,
    ) -> String {
        self.add_gas_fee_coin_object(collector, coin_type, amount, &next_helper_fee_seed())
    }

    /// The canonical fee coin objects created by these effects.
    pub fn gas_fee_coin_objects(&self) -> impl Iterator<Item = &CreatedObject> {
        self.gas_fee_coins.iter().filter_map(|fee_id| {
            let canonical = crate::common::ids::canonical_object_id(fee_id)?;
            self.created_objects.iter().find_map(|(object_id, object)| {
                (crate::common::ids::canonical_object_id(object_id).as_deref()
                    == Some(canonical.as_str()))
                .then_some(object)
            })
        })
    }

    /// Record the canonical id of a newly created fee coin object.
    pub fn add_gas_fee_coin(&mut self, object_id: String) {
        if !self.gas_fee_coins.contains(&object_id) {
            self.gas_fee_coins.push(object_id);
        }
    }

    /// Total fee, summed from the referenced `Coin<T>` objects.
    #[must_use]
    pub fn gas_fee_total(&self) -> u64 {
        self.gas_fee_coin_objects()
            .filter_map(|object| CoinModule::read_balance(&object.data))
            .fold(0u64, u64::saturating_add)
    }

    /// Fee recipient, read from the first referenced object's owner.
    #[must_use]
    pub fn gas_fee_collector(&self) -> Option<AccountAddress> {
        self.gas_fee_coin_objects().next().map(|object| object.owner)
    }

    /// Settlement coin, read from the first referenced object's `Coin<T>` type.
    #[must_use]
    pub fn gas_coin_type(&self) -> &str {
        let Some(object) = self.gas_fee_coin_objects().next() else {
            return GAS_COIN;
        };
        if !CoinModule::is_coin_object_type(&object.type_name) {
            return GAS_COIN;
        }
        let (Some(start), Some(end)) = (object.type_name.find('<'), object.type_name.rfind('>'))
        else {
            return GAS_COIN;
        };
        if end <= start {
            return GAS_COIN;
        }
        &object.type_name[start + 1..end]
    }

    /// Whether gas settles in native KANARI.
    #[must_use]
    pub fn is_native_gas(&self) -> bool {
        CoinModule::normalize_token_type(self.gas_coin_type()) == GAS_COIN
    }

    /// Sets the total gas consumed by this execution.
    pub const fn set_gas_used(&mut self, gas: u64) {
        self.gas_used = gas;
    }

    /// Marks this execution as failed with the given error message.
    pub fn mark_failed(&mut self, error: String) {
        self.success = false;
        self.error_message = Some(error);
    }
}
