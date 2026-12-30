// Copyright (c) KanariNetwork, Inc.
// SPDX-License-Identifier: Apache-2.0

//! Read-only RPC handlers: health, gas info, network status, metrics.

use super::*;
use crate::rpc_runtime::run_rpc_dispatch;
use axum::{
    extract::State,
    http::{StatusCode, header},
    response::{IntoResponse, Response},
};
use kanari_types::{GAS_MODEL, GasConfig, effective_gas_price};

/// Handle Prometheus metrics.
///
/// When an RPC auth token is configured, the same bearer token required
/// for privileged methods also gates this endpoint (operational counts
/// are not public data). With no token configured the endpoint stays
/// open for local Prometheus scraping, matching prior behavior.
pub(crate) async fn handle_metrics(
    State(state): State<RpcServerState>,
    headers: axum::http::HeaderMap,
) -> Response {
    if let Some(expected) = state.rpc_auth_token.as_deref()
        && !crate::rpc_limits::bearer_token_is_valid(
            headers.get(header::AUTHORIZATION).and_then(|v| v.to_str().ok()),
            Some(expected),
        )
    {
        return (StatusCode::UNAUTHORIZED, [(header::WWW_AUTHENTICATE, "Bearer")], "unauthorized")
            .into_response();
    }
    let result =
        run_rpc_dispatch(async move { state.engine.export_consensus_metrics_prometheus() }).await;
    match result {
        Err(error) => {
            tracing::error!("metrics dispatch failed: {error}");
            (
                StatusCode::SERVICE_UNAVAILABLE,
                [(header::CONTENT_TYPE, "text/plain; charset=utf-8")],
                "metrics unavailable",
            )
                .into_response()
        }
        Ok(Err(error)) => {
            tracing::error!("failed to export metrics: {error}");
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                [(header::CONTENT_TYPE, "text/plain; charset=utf-8")],
                "failed to export metrics",
            )
                .into_response()
        }
        Ok(Ok(mut metrics)) => {
            if let Some(extra) = &state.extra_metrics_provider {
                let extra = extra();
                if !extra.is_empty() {
                    if !metrics.ends_with('\n') {
                        metrics.push('\n');
                    }
                    metrics.push_str(&extra);
                }
            }
            // Process-global facade series (e.g. RPC request counters).
            let global = metrics::render();
            if !global.is_empty() {
                if !metrics.ends_with('\n') {
                    metrics.push('\n');
                }
                metrics.push_str(&global);
            }
            (
                StatusCode::OK,
                [(header::CONTENT_TYPE, "text/plain; version=0.0.4; charset=utf-8")],
                metrics,
            )
                .into_response()
        }
    }
}

/// Handle health check
pub(crate) async fn handle_health(state: &RpcServerState, request: &RpcRequest) -> RpcResponse {
    // Full-state supply/owner scan: serialize with other expensive reads.
    let _permit = match crate::block::acquire_expensive_rpc(request.id).await {
        Ok(permit) => permit,
        Err(response) => return *response,
    };
    let report = state.engine.runtime_health_report();

    let health = HealthStatus {
        status: report.status().to_string(),
        version: env!("CARGO_PKG_VERSION").to_string(),
        uptime_seconds: state.started_at.elapsed().as_secs(),
        sync_status: if report.guards.network == "local" {
            "local".to_string()
        } else {
            "unknown".to_string()
        },
        network: report.guards.network,
        supply_invariants_ok: report.supply_invariants_ok,
        supply_invariant_error: report.supply_invariant_error,
        fail_fast_enabled: report.guards.fail_fast_supply_enabled,
        strict_persistence_required: report.guards.strict_persistence_required,
        strict_checkpoint_roots: report.guards.strict_checkpoint_roots,
        persistent_storage_available: report.guards.persistent_storage_available,
    };

    respond_with_serialize(request.id, health)
}

pub(crate) async fn handle_gas_info(request: &RpcRequest) -> RpcResponse {
    let config = GasConfig::default();
    let requested = config.default_transaction_gas_price();
    let response = GasInfoResponse {
        model: GAS_MODEL.to_string(),
        requested_gas_price: requested,
        effective_gas_price: effective_gas_price(requested),
        minimum_gas_price: config.min_gas_price,
        gas_limit: config.max_gas_per_tx,
        storage_price_per_byte: config.storage_price_per_byte,
        storage_rebate_rate: config.storage_rebate_rate,
    };
    respond_with_serialize(request.id, response)
}

pub(crate) async fn handle_network_status(
    state: &RpcServerState,
    request: &RpcRequest,
) -> RpcResponse {
    let local_authority_id = state.engine.authority_id().to_string();
    let authorities = state
        .engine
        .authorities()
        .iter()
        .map(|authority_id| NetworkAuthorityStatus {
            authority_id: authority_id.clone(),
            local: authority_id == &local_authority_id,
        })
        .collect::<Vec<_>>();

    let status =
        NetworkStatus { local_authority_id, authority_count: authorities.len(), authorities };

    respond_with_serialize(request.id, status)
}
