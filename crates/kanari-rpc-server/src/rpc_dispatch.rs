// Copyright (c) KanariNetwork, Inc.
// SPDX-License-Identifier: Apache-2.0

//! JSON-RPC request dispatch: parse, guard, route by method name.

use super::*;
use crate::constants::{
    DEFAULT_RPC_ID, JSON_MEDIA_TYPE, MAX_RPC_BODY_BYTES, UNAUTHORIZED_ERROR_CODE,
};
use crate::rpc_health::{handle_gas_info, handle_health, handle_network_status};
use crate::rpc_limits::*;
use crate::rpc_runtime::{VM_RPC_PERMIT, is_vm_heavy_rpc, run_rpc_dispatch};
use axum::{
    Json,
    body::to_bytes,
    extract::{Request, State},
    http::{StatusCode, header},
    response::IntoResponse,
};
use tracing::debug;

use crate::{
    balance::{
        handle_get_fungible_asset, handle_get_fungible_asset_holders, handle_get_owner,
        handle_get_owner_balances, handle_get_token_balance, handle_list_tokens,
    },
    block::{
        handle_compare_canonical_state_snapshot, handle_get_block, handle_get_block_height,
        handle_get_canonical_state_snapshot, handle_get_dag_vertices_through_round,
        handle_get_full_block, handle_get_smt_status, handle_get_stats,
    },
    krc_1155::{handle_get_krc1155_token_type, handle_get_owned_krc1155_balances},
    module::{
        handle_get_account_packages, handle_get_module, handle_get_object,
        handle_get_object_by_ref, handle_get_objects, handle_get_objects_by_type,
        handle_get_owned_objects, handle_list_modules, handle_verify_module,
    },
    nft::{handle_get_nfts_by_collection, handle_get_owned_nfts, handle_list_collections},
    transaction::{
        faucet::{handle_faucet_usd_status, handle_request_usd_faucet},
        handle_build_call_function, handle_build_krc1155_transfer,
        handle_build_native_coin_consolidation, handle_build_native_transfer,
        handle_build_nft_transfer, handle_build_programmable_transaction,
        handle_build_publish_module, handle_build_publish_package, handle_build_token_transfer,
        handle_call_function, handle_dry_run_programmable_transaction,
        handle_get_fungible_asset_transactions, handle_get_transaction, handle_publish_module,
        handle_publish_package, handle_submit_object_transfer,
        handle_submit_programmable_transaction, handle_view_function,
    },
};

/// Handle RPC request
pub(crate) async fn handle_rpc(
    State(state): State<RpcServerState>,
    req: Request,
) -> impl IntoResponse {
    // Read the client IP straight from the request extensions: `Option<T>`
    // extractors are not supported for `ConnectInfo` in axum 0.8, and a
    // required `ConnectInfo` extractor would 500 every router-level test that
    // posts without connect info.
    // Always carry a bucket: when connect info is missing every request shares
    // the zero-address bucket (same as the rate limiter), so a deployment
    // without `ConnectInfo` cannot silently disable the faucet's IP cooldown.
    let is_json =
        req.headers().get(header::CONTENT_TYPE).and_then(|value| value.to_str().ok()).is_some_and(
            |value| {
                value.split(';').next().is_some_and(|media_type| {
                    media_type.trim().eq_ignore_ascii_case(JSON_MEDIA_TYPE)
                })
            },
        );
    if !is_json {
        return (
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            Json(jsonrpc_error_body(
                DEFAULT_RPC_ID,
                RpcError::parse_error("Content-Type must be application/json").code,
                "Content-Type must be application/json",
            )),
        )
            .into_response();
    }
    let client_ip = client_ip(&req).to_string();
    // Captured before the body is consumed: privileged methods (faucet
    // mint, snapshots) are authorized against it after parsing, while
    // public methods ignore it entirely (Sui-style open RPC).
    let authorization = req
        .headers()
        .get(header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .map(str::to_owned);
    let body = match to_bytes(req.into_body(), MAX_RPC_BODY_BYTES).await {
        Ok(body) => body,
        Err(error) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(jsonrpc_error_body(
                    DEFAULT_RPC_ID,
                    RpcError::parse_error(format!("Unable to read request body: {error}")).code,
                    format!("Unable to read request body: {error}"),
                )),
            )
                .into_response();
        }
    };
    let request =
        match run_rpc_dispatch(async move { serde_json::from_slice::<RpcRequest>(&body) }).await {
            Ok(Ok(request)) => request,
            Ok(Err(error)) => {
                return (
                    StatusCode::BAD_REQUEST,
                    Json(jsonrpc_error_body(
                        DEFAULT_RPC_ID,
                        RpcError::parse_error(format!("Invalid JSON-RPC request: {error}")).code,
                        format!("Invalid JSON-RPC request: {error}"),
                    )),
                )
                    .into_response();
            }
            Err(error) => {
                return (StatusCode::SERVICE_UNAVAILABLE, Json(internal_error_response(0, error)))
                    .into_response();
            }
        };
    debug!("RPC request: method={}, id={}", request.method, request.id);
    if request.jsonrpc != crate::constants::JSONRPC_VERSION {
        let error = RpcError::invalid_request(format!(
            "Unsupported JSON-RPC version {:?}",
            request.jsonrpc
        ));
        return (
            StatusCode::BAD_REQUEST,
            Json(jsonrpc_error_body(request.id, error.code, error.message)),
        )
            .into_response();
    }

    // Privileged methods require the server-configured bearer token.
    // Fail-closed by default: with no token configured these methods are
    // denied (no loopback/unspecified bypass) so a forgotten config does not
    // expose mint/snapshot/node-internal endpoints.
    if is_privileged_rpc(&request.method) {
        let Some(expected) = state.rpc_auth_token.as_deref() else {
            return (
                StatusCode::UNAUTHORIZED,
                [(header::WWW_AUTHENTICATE, "Bearer")],
                Json(jsonrpc_error_body(
                    request.id,
                    UNAUTHORIZED_ERROR_CODE,
                    "Unauthorized: privileged endpoint requires bearer token (set KANARI_RPC_AUTH_TOKEN)",
                )),
            )
                .into_response();
        };
        if !bearer_token_is_valid(authorization.as_deref(), Some(expected)) {
            return (
                StatusCode::UNAUTHORIZED,
                [(header::WWW_AUTHENTICATE, "Bearer")],
                Json(jsonrpc_error_body(
                    request.id,
                    UNAUTHORIZED_ERROR_CODE,
                    "Unauthorized: missing or invalid bearer token",
                )),
            )
                .into_response();
        }
    }

    let request_id = request.id;
    let rpc_started_at = std::time::Instant::now();
    let method_name = request.method.clone();
    let is_vm_heavy = is_vm_heavy_rpc(&request.method);
    let dispatch = async move {
        // Hold the VM permit for the duration of the work, not of the HTTP
        // handler: a timed-out request keeps running in the blocking pool and
        // must keep accounting for its slot.
        let _vm_permit = if is_vm_heavy {
            match VM_RPC_PERMIT.try_acquire() {
                Ok(permit) => Some(permit),
                Err(_) => {
                    return invalid_params_response(
                        request.id,
                        crate::constants::VM_RPC_CAPACITY_ERROR,
                    );
                }
            }
        } else {
            None
        };
        // Dispatch the request to the appropriate handler based on the method name
        match request.method.as_str() {
            // Account & Balance
            methods::GET_OWNER => handle_get_owner(&state, &request).await,
            methods::GET_TOKEN_BALANCE => handle_get_token_balance(&state, &request).await,
            methods::LIST_TOKENS => handle_list_tokens(&state, &request).await,
            methods::GET_OWNER_BALANCES => handle_get_owner_balances(&state, &request).await,
            methods::GET_FUNGIBLE_ASSET => handle_get_fungible_asset(&state, &request).await,
            methods::GET_FUNGIBLE_ASSET_HOLDERS => {
                handle_get_fungible_asset_holders(&state, &request).await
            }
            methods::GET_FUNGIBLE_ASSET_TRANSACTIONS => {
                handle_get_fungible_asset_transactions(&state, &request).await
            }

            // Blocks & Transactions
            methods::GET_BLOCK => handle_get_block(&state, &request).await,
            methods::GET_FULL_BLOCK => handle_get_full_block(&state, &request).await,
            methods::GET_DAG_VERTICES_THROUGH_ROUND => {
                handle_get_dag_vertices_through_round(&state, &request).await
            }
            methods::GET_TRANSACTION => handle_get_transaction(&state, &request).await,
            methods::GET_ALL_TRANSACTIONS => {
                transaction::handle_get_all_transactions(&state, &request).await
            }
            methods::COUNT_TRANSACTIONS => {
                transaction::handle_count_transactions(&state, &request).await
            }
            methods::GET_BLOCK_HEIGHT => handle_get_block_height(&state, &request).await,
            methods::GET_STATS => handle_get_stats(&state, &request).await,
            methods::GET_SMT_STATUS => handle_get_smt_status(&state, &request).await,
            methods::GET_CANONICAL_STATE_SNAPSHOT => {
                handle_get_canonical_state_snapshot(&state, &request).await
            }
            methods::COMPARE_CANONICAL_STATE_SNAPSHOT => {
                handle_compare_canonical_state_snapshot(&state, &request).await
            }
            methods::BUILD_NATIVE_TRANSFER => handle_build_native_transfer(&state, &request).await,
            methods::BUILD_NATIVE_COIN_CONSOLIDATION => {
                handle_build_native_coin_consolidation(&state, &request).await
            }
            methods::SUBMIT_OBJECT_TRANSFER => {
                handle_submit_object_transfer(&state, &request).await
            }

            // Health
            methods::HEALTH => handle_health(&state, &request).await,
            methods::GET_GAS_INFO => handle_gas_info(&request).await,
            methods::GET_NETWORK_STATUS => handle_network_status(&state, &request).await,

            // Module operations
            methods::BUILD_PUBLISH_MODULE | methods::BUILD_UPGRADE_MODULE => {
                handle_build_publish_module(&state, &request).await
            }
            methods::PUBLISH_MODULE | methods::UPGRADE_MODULE => {
                handle_publish_module(&state, &request).await
            }
            methods::BUILD_PUBLISH_PACKAGE | methods::BUILD_UPGRADE_PACKAGE => {
                handle_build_publish_package(&state, &request).await
            }
            methods::PUBLISH_PACKAGE | methods::UPGRADE_PACKAGE => {
                handle_publish_package(&state, &request).await
            }
            methods::GET_MODULE => handle_get_module(&state, &request).await,
            methods::LIST_MODULES => handle_list_modules(&state, &request).await,
            methods::GET_ACCOUNT_PACKAGES => handle_get_account_packages(&state, &request).await,
            methods::VERIFY_MODULE => handle_verify_module(&state, &request).await,

            // Function calls
            methods::BUILD_CALL_FUNCTION => handle_build_call_function(&state, &request).await,
            methods::BUILD_TOKEN_TRANSFER => handle_build_token_transfer(&state, &request).await,
            methods::BUILD_NFT_TRANSFER => handle_build_nft_transfer(&state, &request).await,
            methods::BUILD_KRC1155_TRANSFER => {
                handle_build_krc1155_transfer(&state, &request).await
            }
            methods::CALL_FUNCTION => handle_call_function(&state, &request).await,
            methods::BUILD_PROGRAMMABLE_TRANSACTION => {
                handle_build_programmable_transaction(&state, &request).await
            }
            methods::SUBMIT_PROGRAMMABLE_TRANSACTION => {
                handle_submit_programmable_transaction(&state, &request).await
            }
            methods::DRY_RUN_PROGRAMMABLE_TRANSACTION => {
                handle_dry_run_programmable_transaction(&state, &request).await
            }
            methods::VIEW_FUNCTION => handle_view_function(&state, &request).await,

            // Web USD faucet: fixed 100 USD claim as one coin object.
            methods::REQUEST_USD_FAUCET => {
                handle_request_usd_faucet(&state, &request, Some(client_ip.as_str())).await
            }
            methods::GET_USD_FAUCET_STATUS => handle_faucet_usd_status(&request).await,

            // Object queries
            methods::GET_OBJECT => handle_get_object(&state, &request).await,
            methods::GET_OBJECT_BY_REF => handle_get_object_by_ref(&state, &request).await,
            methods::GET_OBJECTS => handle_get_objects(&state, &request).await,
            methods::GET_OWNED_OBJECTS => handle_get_owned_objects(&state, &request).await,
            methods::GET_OBJECTS_BY_TYPE => handle_get_objects_by_type(&state, &request).await,

            // NFT queries
            methods::GET_OWNED_NFTS => handle_get_owned_nfts(&state, &request).await,

            // KRC-1155 queries
            methods::GET_OWNED_KRC1155_BALANCES => {
                handle_get_owned_krc1155_balances(&state, &request).await
            }
            methods::GET_KRC1155_TOKEN_TYPE => {
                handle_get_krc1155_token_type(&state, &request).await
            }

            // collection queries
            methods::LIST_COLLECTIONS => handle_list_collections(&state, &request).await,
            methods::GET_NFTS_BY_COLLECTION => {
                handle_get_nfts_by_collection(&state, &request).await
            }

            _ => error_response(request.id, RpcError::method_not_found(&request.method)),
        }
    };
    let response = match run_rpc_dispatch(dispatch).await {
        Ok(response) => response,
        Err(error) => {
            metrics::histogram_vec(
                "kanari_rpc_request_seconds",
                "JSON-RPC request latency in seconds by method",
                metrics::latency_buckets(),
                &["method"],
            )
            .with_label_values(&["unknown"])
            .observe(rpc_started_at.elapsed().as_secs_f64());
            return (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(internal_error_response(request_id, error)),
            )
                .into_response();
        }
    };

    // Method/outcome counters via the shared metrics facade (global
    // registry, rendered by the /metrics endpoint). Unknown methods are
    // bucketed as "unknown" so client-supplied method strings cannot
    // explode series cardinality.
    let (method_label, status_label) = match &response.error {
        Some(e) if e.code == kanari_rpc_api::METHOD_NOT_FOUND_CODE => ("unknown", "error"),
        Some(_) => (method_name.as_str(), "error"),
        None => (method_name.as_str(), "ok"),
    };
    metrics::counter_vec(
        "kanari_rpc_requests_total",
        "Total JSON-RPC requests by method and outcome",
        &["method", "status"],
    )
    .with_label_values(&[method_label, status_label])
    .inc();
    metrics::histogram_vec(
        "kanari_rpc_request_seconds",
        "JSON-RPC request latency in seconds by method",
        metrics::latency_buckets(),
        &["method"],
    )
    .with_label_values(&[method_label])
    .observe(rpc_started_at.elapsed().as_secs_f64());

    (StatusCode::OK, Json(response)).into_response()
}
