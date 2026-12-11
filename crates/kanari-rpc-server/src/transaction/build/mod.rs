// Copyright (c) KanariNetwork, Inc.
// SPDX-License-Identifier: Apache-2.0

//! Build handlers: assemble unsigned requests with gas selection.
//!
//! The publish, transfer, and call entry points live in the submodules; this
//! module holds the helpers they share.

use super::*;

mod call;
mod programmable;
mod publish;
mod transfer;

pub use call::handle_build_call_function;
pub use programmable::handle_build_programmable_transaction;
pub use publish::{handle_build_publish_module, handle_build_publish_package};
pub use transfer::{
    handle_build_krc1155_transfer, handle_build_native_coin_consolidation,
    handle_build_native_transfer, handle_build_nft_transfer, handle_build_token_transfer,
};

fn get_owned_objects(
    state: &RpcServerState,
    request_id: u64,
    sender: &str,
) -> Result<Vec<kanari_rpc_api::ObjectInfo>, Box<RpcResponse>> {
    let owner_info = state
        .engine
        .get_owner_info(sender)
        .ok_or_else(|| Box::new(internal_error_response(request_id, "Owner not found")))?;
    owner_info.owned_objects.ok_or_else(|| {
        Box::new(internal_error_response(request_id, "Owner has no owned object list"))
    })
}

/// Fail-fast gas validation shared by every build handler: a zero/invalid
/// gas price or limit can never produce an admissible transaction (the engine
/// rejects it), so tell the caller immediately instead of building a doomed
/// request. This also migrates zero-fee-era clients to paid gas with a clear
/// message. Returns `Some(error_response)` when the request must be rejected.
fn invalid_build_gas_response(
    request_id: u64,
    gas_limit: u64,
    gas_price: u64,
) -> Option<RpcResponse> {
    if gas_limit == 0 {
        return Some(invalid_params_response(request_id, "gas_limit must be non-zero"));
    }
    if !gas_price_is_valid(gas_price) {
        return Some(invalid_params_response(
            request_id,
            format!(
                "gas_price {gas_price} is not valid for the active gas model ({}); minimum is 1 Mist",
                kanari_types::gas::GAS_MODEL,
            ),
        ));
    }
    None
}
