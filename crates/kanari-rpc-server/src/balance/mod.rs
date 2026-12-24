// Copyright (c) KanariNetwork, Inc.
// SPDX-License-Identifier: Apache-2.0

use super::{
    RpcRequest, RpcResponse, RpcServerState, internal_error_response, parse_params,
    respond_with_serialize,
};
use kanari_adapter::state::StateManager;
use kanari_rpc_api::{
    FungibleAssetHolder, FungibleAssetHolderCursor, FungibleAssetHoldersResponse,
    FungibleAssetInfo, GetFungibleAssetHoldersRequest, GetFungibleAssetRequest,
    GetOwnerBalancesRequest, GetTokenBalanceRequest,
};
use kanari_types::coin::CoinModule;
use move_core_types::account_address::AccountAddress;
use serde_json;
use tracing::warn;

/// Protocol constants first (`KANARI = 9`, `USD = 6`), then on-chain
/// `CoinMetadata`. Any other token is `None` when metadata is not indexed —
/// callers must not invent decimals for it.
fn get_token_decimals(state_guard: &StateManager, token_type: &str) -> Option<u8> {
    if let Some(decimals) = CoinModule::settlement_token_decimals(token_type) {
        return Some(decimals);
    }
    state_guard.get_token_decimals(token_type).ok().flatten()
}

fn extract_symbol(token_type: &str) -> String {
    let inner = token_type.split('<').next_back().unwrap_or(token_type).trim_end_matches('>');

    inner.split("::").last().unwrap_or(inner).to_string()
}

fn build_balance_json(
    state_guard: &StateManager,
    token_type: String,
    balance: u64,
) -> serde_json::Value {
    let db_symbol = state_guard.get_token_symbol(&token_type).unwrap_or(None);
    let symbol = db_symbol.unwrap_or_else(|| extract_symbol(&token_type));

    let name =
        state_guard.get_token_name(&token_type).unwrap_or(None).unwrap_or_else(|| symbol.clone());

    let description = state_guard.get_token_description(&token_type).unwrap_or(None);
    let icon_url = state_guard.get_token_icon_url(&token_type).unwrap_or(None);

    serde_json::json!({
        "token_type": token_type,
        "balance": balance,
        "decimals": get_token_decimals(state_guard, &token_type),
        "symbol": symbol,
        "name": name,
        "description": description,
        "icon_url": icon_url
    })
}

/// A page of holders plus the cursor resuming after it (`None` on last page).
type HolderPage = (Vec<FungibleAssetHolder>, Option<FungibleAssetHolderCursor>);

/// Returns `true` when `(balance, owner_hex)` sorts strictly after `cursor`
/// under the holder ordering (balance DESC, owner ASC). The same comparison
/// backs both sorting and slicing, so pages never repeat or skip entries.
fn holder_after_cursor(balance: u64, owner_hex: &str, cursor: &FungibleAssetHolderCursor) -> bool {
    balance < cursor.balance || (balance == cursor.balance && owner_hex > cursor.owner.as_str())
}

fn collect_fungible_asset_holders(
    state_guard: &StateManager,
    token_type: &str,
    limit: Option<usize>,
    cursor: Option<&FungibleAssetHolderCursor>,
    compute_coin_count: bool,
) -> anyhow::Result<HolderPage> {
    if limit == Some(0) {
        return Ok((Vec::new(), None));
    }

    let token_type = CoinModule::normalize_token_type(token_type);

    // Holder membership is derived directly from canonical coin objects. One
    // resolution pass feeds both membership and balances (the previous code
    // resolved every holder twice: once for the set, once in parallel).
    let holder_balances = state_guard.token_holder_balances(&token_type)?;
    let mut balances: Vec<(AccountAddress, u64)> = holder_balances
        .into_iter()
        .filter(|(owner, _)| is_public_asset_holder(owner))
        .filter(|(owner, balance)| match cursor {
            Some(cursor) => holder_after_cursor(*balance, &owner.to_hex_literal(), cursor),
            None => true,
        })
        .collect();

    balances.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    // Fetch one extra to know whether another page exists.
    let fetch = limit.map(|limit| limit.saturating_add(1));
    if let Some(fetch) = fetch {
        balances.truncate(fetch);
    }
    let next_cursor = match limit {
        Some(limit) if balances.len() > limit => {
            let (owner, balance) = balances[limit - 1];
            balances.truncate(limit);
            Some(FungibleAssetHolderCursor { balance, owner: owner.to_hex_literal() })
        }
        _ => None,
    };

    // Hydrate coin counts only for survivors so a limit=10 query for a
    // rare token doesn't walk every owner's objects. Output identical to
    // before: truncated-away holders never appeared in the response.
    let mut holders = Vec::with_capacity(balances.len());
    for (owner, balance) in balances {
        let coin_object_count = if compute_coin_count {
            let mut count = 0usize;
            for object_id in state_guard.get_owned_objects(&owner)? {
                if let Some(object) = state_guard.get_object(&object_id)?
                    && CoinModule::is_coin_type_for(&object.type_name, &token_type)
                {
                    count += 1;
                }
            }
            count
        } else {
            0
        };

        holders.push(FungibleAssetHolder {
            owner: owner.to_hex_literal(),
            balance,
            coin_object_count,
        });
    }
    Ok((holders, next_cursor))
}

fn is_public_asset_holder(owner: &AccountAddress) -> bool {
    *owner != AccountAddress::ZERO
}

/// Handle get owner request
pub async fn handle_get_owner(state: &RpcServerState, request: &RpcRequest) -> RpcResponse {
    let owner: String = match parse_params(request.id, &request.params) {
        Ok(owner) => owner,
        Err(response) => return *response,
    };

    match state.engine.get_owner_info(&owner) {
        Some(info) => respond_with_serialize(request.id, info),
        None => internal_error_response(request.id, "Owner not found"),
    }
}

/// Handle get token balance request
pub async fn handle_get_token_balance(state: &RpcServerState, request: &RpcRequest) -> RpcResponse {
    let req_data: GetTokenBalanceRequest = match parse_params(request.id, &request.params) {
        Ok(data) => data,
        Err(response) => return *response,
    };

    let owner_info = match state.engine.get_owner_info(&req_data.owner) {
        Some(info) => info,
        None => return internal_error_response(request.id, "Owner not found"),
    };

    let target_token = CoinModule::normalize_token_type(&req_data.token_type);
    let final_balance = owner_info.balances.get(&target_token).copied().unwrap_or(0);
    let state_guard = state.engine.state_read();
    let decimals = get_token_decimals(&state_guard, &target_token);

    RpcResponse {
        jsonrpc: crate::constants::JSONRPC_VERSION.into(),
        result: Some(serde_json::json!({
            "token_type": req_data.token_type,
            "balance": final_balance,
            "decimals": decimals,
        })),
        error: None,
        id: request.id,
    }
}

/// Handle get owner balances request.
pub async fn handle_get_owner_balances(
    state: &RpcServerState,
    request: &RpcRequest,
) -> RpcResponse {
    let req_data: GetOwnerBalancesRequest = match parse_params(request.id, &request.params) {
        Ok(data) => data,
        Err(response) => return *response,
    };

    let owner_info = match state.engine.get_owner_info(&req_data.owner) {
        Some(info) => info,
        None => return internal_error_response(request.id, "Owner not found"),
    };

    let state_guard = state.engine.state_read();
    let balances: Vec<_> = owner_info
        .balances
        .into_iter()
        .filter(|(token_type, amount)| *amount > 0 || CoinModule::is_native_token_type(token_type))
        .map(|(token_type, balance)| build_balance_json(&state_guard, token_type, balance))
        .collect();

    RpcResponse {
        jsonrpc: crate::constants::JSONRPC_VERSION.into(),
        result: Some(serde_json::json!({ "owner": req_data.owner, "balances": balances })),
        error: None,
        id: request.id,
    }
}

/// Handle list tokens request. Token types are derived from canonical `Coin<T>`
/// objects plus treasury indexes; no supply cache is consulted.
pub async fn handle_list_tokens(state: &RpcServerState, request: &RpcRequest) -> RpcResponse {
    let _permit = match crate::block::acquire_expensive_rpc(request.id).await {
        Ok(permit) => permit,
        Err(response) => return *response,
    };
    let page = match crate::PageParams::parse(request.id, &request.params) {
        Ok(page) => page,
        Err(response) => return *response,
    };
    // Snapshot-clone and release the live state lock immediately: the two full
    // object scans below must not block checkpoint/state writes.
    let state_snapshot = {
        let state_guard = state.engine.state_read();
        state_guard.clone()
    };

    let token_types = state_snapshot.known_token_types().unwrap_or_default();

    // Batch: one object pass for all tokens instead of one full scan each.
    // Sorted + paged so the response and the per-token hydration stay bounded.
    let mut ordered_types: Vec<String> = token_types.into_iter().collect();
    ordered_types.sort();
    let ordered_types: Vec<String> = ordered_types
        .into_iter()
        .filter(|token_type| !page.is_before_or_at_cursor(token_type))
        .take(page.effective_limit())
        .collect();
    let summaries = match state_snapshot.token_supply_summaries(&ordered_types) {
        Ok(summaries) => summaries,
        Err(e) => {
            warn!("[RPC] Failed to build supply summaries: {}", e);
            return respond_with_serialize(request.id, Vec::<serde_json::Value>::new());
        }
    };
    let vals: Vec<serde_json::Value> = summaries
        .into_iter()
        .map(|summary| {
            let token_type = summary.token_type.clone();
            let db_symbol = state_snapshot.get_token_symbol(&token_type).unwrap_or(None);
            let symbol = db_symbol.unwrap_or_else(|| extract_symbol(&token_type));

            let name = state_snapshot
                .get_token_name(&token_type)
                .unwrap_or(None)
                .unwrap_or_else(|| symbol.clone());

            let description = state_snapshot.get_token_description(&token_type).unwrap_or(None);

            let icon_url = state_snapshot.get_token_icon_url(&token_type).unwrap_or(None);

            serde_json::json!({
                "token_type": summary.token_type,
                "total_supply": summary.total_supply,
                "wallet_visible_supply": summary.wallet_visible_supply,
                "circulating_supply": summary.wallet_visible_supply,
                "object_locked_supply": summary.object_locked_supply,
                "accounted_supply": summary.accounted_supply,
                "decimals": get_token_decimals(&state_snapshot, &token_type),
                "symbol": symbol,
                "name": name,
                "description": description,
                "icon_url": icon_url
            })
        })
        .collect();

    respond_with_serialize(request.id, vals)
}

pub async fn handle_get_fungible_asset(
    state: &RpcServerState,
    request: &RpcRequest,
) -> RpcResponse {
    let req_data: GetFungibleAssetRequest = match parse_params(request.id, &request.params) {
        Ok(data) => data,
        Err(response) => return *response,
    };
    // Full-state supply + holder scan.
    let _permit = match crate::block::acquire_expensive_rpc(request.id).await {
        Ok(permit) => permit,
        Err(response) => return *response,
    };

    // Snapshot-clone the state (cheap: Arc-shared overlay/caches) so a
    // full holder scan never holds the live state read lock against
    // writers/executors. The response is a point-in-time view.
    let state_guard = {
        let guard = state.engine.state_read();
        (*guard).clone()
    };
    let token_type = CoinModule::normalize_token_type(&req_data.token_type);
    let summary = match state_guard.token_supply_summary(&token_type) {
        Ok(summary) => summary,
        Err(e) => return internal_error_response(request.id, e.to_string()),
    };
    // Only the count is needed: skip the sort/hydration that
    // `collect_fungible_asset_holders` does for a full page.
    let holders_count = match state_guard.token_holder_balances(&token_type) {
        Ok(balances) => {
            balances.into_iter().filter(|(owner, _)| is_public_asset_holder(owner)).count()
        }
        Err(e) => return internal_error_response(request.id, e.to_string()),
    };

    let db_symbol = state_guard.get_token_symbol(&token_type).unwrap_or(None);
    let symbol = db_symbol.unwrap_or_else(|| extract_symbol(&token_type));
    let name =
        state_guard.get_token_name(&token_type).unwrap_or(None).unwrap_or_else(|| symbol.clone());
    let description = state_guard.get_token_description(&token_type).unwrap_or(None);
    let icon_url = state_guard.get_token_icon_url(&token_type).unwrap_or(None);

    respond_with_serialize(
        request.id,
        FungibleAssetInfo {
            token_type: summary.token_type,
            name,
            symbol,
            decimals: get_token_decimals(&state_guard, &token_type),
            description,
            icon_url,
            total_supply: summary.total_supply,
            wallet_visible_supply: summary.wallet_visible_supply,
            circulating_supply: summary.wallet_visible_supply,
            object_locked_supply: summary.object_locked_supply,
            accounted_supply: summary.accounted_supply,
            holders_count,
            verified: CoinModule::is_native_token_type(&token_type),
        },
    )
}

pub async fn handle_get_fungible_asset_holders(
    state: &RpcServerState,
    request: &RpcRequest,
) -> RpcResponse {
    let req_data: GetFungibleAssetHoldersRequest = match parse_params(request.id, &request.params) {
        Ok(data) => data,
        Err(response) => return *response,
    };
    let _permit = match crate::block::acquire_expensive_rpc(request.id).await {
        Ok(permit) => permit,
        Err(response) => return *response,
    };

    // Snapshot-clone (see handle_get_fungible_asset): the holder scan can
    // walk every owner's coins and must not stall writers behind the
    // live state read lock.
    let state_guard = {
        let guard = state.engine.state_read();
        (*guard).clone()
    };
    let token_type = CoinModule::normalize_token_type(&req_data.token_type);
    let holder_limit = req_data.limit.unwrap_or(100).min(500);
    let (holders, next_cursor) = match collect_fungible_asset_holders(
        &state_guard,
        &token_type,
        Some(holder_limit),
        req_data.cursor.as_ref(),
        true,
    ) {
        Ok(page) => page,
        Err(e) => return internal_error_response(request.id, e.to_string()),
    };

    respond_with_serialize(
        request.id,
        FungibleAssetHoldersResponse { token_type, holders, next_cursor },
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn public_asset_holders_exclude_zero_system_address() {
        assert!(!is_public_asset_holder(&AccountAddress::ZERO));
    }

    #[test]
    fn public_asset_holders_include_regular_wallet_address() {
        let owner = AccountAddress::from_hex_literal(
            "0x3141a487d7a5382bb435c0ad39a6060067765e60e45b50953a0050bcf24b03a3",
        )
        .expect("valid wallet address");

        assert!(is_public_asset_holder(&owner));
    }

    fn holder_cursor(balance: u64, owner: &str) -> FungibleAssetHolderCursor {
        FungibleAssetHolderCursor { balance, owner: owner.to_string() }
    }

    #[test]
    fn holder_cursor_orders_by_balance_desc_then_owner_asc() {
        let cursor = holder_cursor(100, "0xbbb");
        // Lower balance sorts after, whatever the owner.
        assert!(holder_after_cursor(99, "0xaaa", &cursor));
        // Higher balance never sorts after.
        assert!(!holder_after_cursor(101, "0xzzz", &cursor));
        // Equal balance: only lexicographically greater owners continue.
        assert!(holder_after_cursor(100, "0xccc", &cursor));
        assert!(!holder_after_cursor(100, "0xbbb", &cursor));
        assert!(!holder_after_cursor(100, "0xaaa", &cursor));
    }
}
