// Copyright (c) KanariNetwork, Inc.
// SPDX-License-Identifier: Apache-2.0

pub mod address;
pub mod authenticator_state;
pub mod balance;
pub mod bcs_codec;
pub mod block;
pub mod clock;
pub mod coin;
pub mod collection;
pub mod decimal;
pub mod deny_list;
pub mod encoding;
pub mod env;
pub mod epoch_state;
pub mod error;
pub mod event;
pub mod gas_coin;
pub mod gas_market;
pub mod genesis;
pub mod governance;
pub mod hash;
pub mod krc_1155;
pub mod krc_721;
pub mod layout;
pub mod multisig;
pub mod object;
pub mod package;
pub mod pay;
pub mod protocol;
pub mod transaction;
pub mod transfer;
pub mod tx_context;
pub mod usd_coin;

/// Active gas model facade. Switch the selected implementation inside
/// [`gas`] while keeping downstream imports stable.
pub mod gas;
pub use gas::{
    GAS_FEE_UNIT_DIVISOR, GAS_MODEL, GasConfig, GasError, GasEstimate, GasMeter, GasOperation,
    TransactionGas, billable_gas_units, effective_gas_price, gas_fee_for_units, gas_price_is_valid,
};

// Move Standard Library bindings.
//
// Re-export Move stdlib bindings at crate root for easier access and to align
// Rust API names with Move module names.
pub mod stdlib;
pub use stdlib::*;
