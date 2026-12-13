// Copyright (c) KanariNetwork, Inc.
// SPDX-License-Identifier: Apache-2.0

//! Protocol-fixed genesis/init bindings shared with the Move runtime.
//!
//! These names, argument shapes and domain separators used to be inline magic
//! strings in `kanari-move-runtime-v2`. Keeping them here makes `kanari-types`
//! the single Rust source for the values the runtime consumes, without changing
//! any byte that reaches the VM.

/// Genesis and module-init bindings owned by `kanari-types`.
pub struct GenesisModule;

impl GenesisModule {
    /// Name of the one-time `init` entry point for framework modules.
    pub const INIT_FUNCTION: &'static str = "init";

    /// Suffix of embedded module bytecode files discovered at genesis.
    pub const MODULE_FILE_EXTENSION: &'static str = ".mv";

    /// Domain-separated pseudo transaction hash for `kanari::init`.
    pub const KANARI_INIT_TX_HASH_SEED: &'static [u8] = b"KANARI::GENESIS::INIT::KANARI";

    /// Domain-separated pseudo transaction hash for `usd::init`.
    pub const USD_INIT_TX_HASH_SEED: &'static [u8] = b"KANARI::GENESIS::INIT::USD";

    /// Domain-separated pseudo transaction hash for `gas_market::init`.
    pub const GAS_MARKET_INIT_TX_HASH_SEED: &'static [u8] = b"KANARI::GENESIS::INIT::GAS_MARKET";

    /// Domain-separated pseudo transaction hash for `authenticator_state::init`.
    pub const AUTHENTICATOR_STATE_INIT_TX_HASH_SEED: &'static [u8] =
        b"KANARI::GENESIS::INIT::AUTHENTICATOR_STATE";

    /// Domain-separated pseudo transaction hash for `governance::init`.
    pub const GOVERNANCE_INIT_TX_HASH_SEED: &'static [u8] = b"KANARI::GENESIS::INIT::GOVERNANCE";

    /// Domain separator for the genesis clock object id / pseudo transaction hash.
    pub const CLOCK_TX_HASH_SEED: &'static [u8] = b"KANARI::GENESIS::CLOCK";

    /// Domain separator for the embedded deny-list `Bag` object id.
    pub const DENY_LIST_BAG_TX_HASH_SEED: &'static [u8] = b"KANARI::GENESIS::DENY_LIST::BAG";

    /// Domain separator for the system epoch-state object id.
    pub const EPOCH_STATE_TX_HASH_SEED: &'static [u8] = b"KANARI::GENESIS::EPOCH_STATE";

    /// Timestamp carried by every genesis pseudo transaction.
    pub const GENESIS_TIMESTAMP_MS: u64 = 0;

    /// Initial ordinal used by deterministic object-id derivations.
    pub const INITIAL_ORDINAL: u64 = 0;

    /// Embedded bytecode file name for a Move module name.
    pub fn module_file_name(module_name: &str) -> String {
        if module_name.ends_with(Self::MODULE_FILE_EXTENSION) {
            module_name.to_owned()
        } else {
            format!("{module_name}{}", Self::MODULE_FILE_EXTENSION)
        }
    }

    /// Pre-context args for `init(witness, ctx)`.
    ///
    /// A zero-field one-time witness serializes to empty BCS bytes; the runtime
    /// also synthesizes the same bytes from the published module layout.
    pub fn witness_args() -> Vec<Vec<u8>> {
        vec![Vec::new()]
    }

    /// Pre-context args for `init(ctx)`. `TxContext` is appended by the runtime.
    pub fn no_args() -> Vec<Vec<u8>> {
        Vec::new()
    }
}
