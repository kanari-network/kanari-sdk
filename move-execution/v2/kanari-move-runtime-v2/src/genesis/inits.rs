// Copyright (c) KanariNetwork, Inc.
// SPDX-License-Identifier: Apache-2.0

//! Framework `init` entries executed right after their module is published at genesis.

use kanari_types::authenticator_state::AuthenticatorStateModule;
use kanari_types::gas_market::GasMarketModule;
use kanari_types::genesis::GenesisModule;

/// One-time framework initializer executed right after its module is published.
pub(super) struct GenesisInit {
    /// Published module file that triggers this init (e.g. `"kanari.mv"`).
    pub(super) file_name: String,
    /// Module name of the `init` function (e.g. `"kanari"`).
    pub(super) module_name: &'static str,
    /// Pre-context entry arguments: empty witness encoding, or nothing.
    pub(super) args: Vec<Vec<u8>>,
    /// Domain-separation seed for the init pseudo transaction hash.
    pub(super) tx_hash_seed: &'static [u8],
}

/// `kanari::init(witness, ctx)` and `usd::init(witness, ctx)` run after their
/// modules are published and take an empty witness encoding. `gas_market::init(ctx)`
/// creates the empty shared `PriceTable` and caps; Rust genesis then seeds the
/// table from the protocol `GasPriceTable` and retargets the caps.
pub(super) fn system_inits() -> Vec<GenesisInit> {
    vec![
        GenesisInit {
            file_name: GenesisModule::module_file_name(
                kanari_types::gas_coin::GasModule::GAS_MODULE,
            ),
            module_name: kanari_types::gas_coin::GasModule::GAS_MODULE,
            args: GenesisModule::witness_args(),
            tx_hash_seed: GenesisModule::KANARI_INIT_TX_HASH_SEED,
        },
        GenesisInit {
            file_name: GenesisModule::module_file_name(
                kanari_types::usd_coin::UsdModule::USD_MODULE,
            ),
            module_name: kanari_types::usd_coin::UsdModule::USD_MODULE,
            args: GenesisModule::witness_args(),
            tx_hash_seed: GenesisModule::USD_INIT_TX_HASH_SEED,
        },
        GenesisInit {
            file_name: GenesisModule::module_file_name(GasMarketModule::GAS_MARKET_MODULE),
            module_name: GasMarketModule::GAS_MARKET_MODULE,
            args: GenesisModule::no_args(),
            tx_hash_seed: GenesisModule::GAS_MARKET_INIT_TX_HASH_SEED,
        },
        GenesisInit {
            file_name: GenesisModule::module_file_name(AuthenticatorStateModule::MODULE),
            module_name: AuthenticatorStateModule::MODULE,
            args: GenesisModule::no_args(),
            tx_hash_seed: GenesisModule::AUTHENTICATOR_STATE_INIT_TX_HASH_SEED,
        },
    ]
}

/// `governance::init(ctx)` takes no witness, hence empty args.
pub(super) fn governance_inits() -> Vec<GenesisInit> {
    vec![GenesisInit {
        file_name: GenesisModule::module_file_name(
            kanari_types::governance::GovernanceModule::GOVERNANCE_MODULE,
        ),
        module_name: kanari_types::governance::GovernanceModule::GOVERNANCE_MODULE,
        args: GenesisModule::no_args(),
        tx_hash_seed: GenesisModule::GOVERNANCE_INIT_TX_HASH_SEED,
    }]
}
