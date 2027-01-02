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
/// Privileged endpoint: requires the configured RPC bearer token (the same
/// token that gates privileged JSON-RPC methods). Fail-closed by default —
/// with no token configured this endpoint is denied so operational counts
/// are not exposed by a forgotten/miswired config.
pub(crate) async fn handle_metrics(
    State(state): State<RpcServerState>,
    headers: axum::http::HeaderMap,
) -> Response {
    let Some(expected) = state.rpc_auth_token.as_deref() else {
        return (StatusCode::UNAUTHORIZED, [(header::WWW_AUTHENTICATE, "Bearer")], "unauthorized")
            .into_response();
    };
    if !crate::rpc_limits::bearer_token_is_valid(
        headers.get(header::AUTHORIZATION).and_then(|v| v.to_str().ok()),
        Some(expected),
    ) {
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
        Ok(Ok(metrics)) => {
            let extra = state.extra_metrics_provider.as_ref().map(|p| p());
            // Process-global facade series (e.g. RPC request counters).
            // render_safe excludes denied prefixes (debug_/internal_/test_).
            let global = metrics::render_safe();
            let parts: Vec<&str> = std::iter::once(metrics.as_str())
                .chain(extra.as_deref())
                .chain(Some(global.as_str()))
                .filter(|s| !s.trim().is_empty())
                .collect();
            let metrics = merge_prometheus_texts(&parts);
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
        gas_fee_unit_divisor: kanari_types::gas::GAS_FEE_UNIT_DIVISOR,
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

/// Merge several Prometheus text expositions, dropping duplicate metric
/// families (same name in a later part) so the result never contains two
/// `# HELP`/`# TYPE` blocks — or two sample sets — for one family. Within
/// one exposition, families are grouped (HELP, TYPE, samples), so a
/// duplicate is detected at its HELP/TYPE header and its samples skipped
/// until the next family header.
pub(crate) fn merge_prometheus_texts(parts: &[&str]) -> String {
    use std::collections::HashSet;
    let mut seen: HashSet<String> = HashSet::new();
    let mut out = String::new();
    let mut dropping = false;
    // (family name, type_line_emitted)
    let mut current: Option<(String, bool)> = None;
    for part in parts {
        for line in part.lines() {
            if let Some(rest) = line.strip_prefix("# HELP ") {
                let name = rest.split_whitespace().next().unwrap_or("").to_string();
                if current.as_ref().is_some_and(|(cur, _)| cur == &name) {
                    // Duplicate HELP inside the family we are emitting: drop.
                    dropping = true;
                    current = None;
                } else if seen.contains(&name) {
                    dropping = true;
                    current = None;
                } else {
                    seen.insert(name.clone());
                    dropping = false;
                    current = Some((name, false));
                    out.push_str(line);
                    out.push('\n');
                }
                continue;
            }
            if let Some(rest) = line.strip_prefix("# TYPE ") {
                let name = rest.split_whitespace().next().unwrap_or("").to_string();
                if dropping {
                    continue;
                }
                if let Some((cur, type_emitted)) = current.as_mut()
                    && cur == &name
                {
                    if *type_emitted {
                        // Duplicate TYPE for current family.
                        dropping = true;
                        current = None;
                    } else {
                        *type_emitted = true;
                        out.push_str(line);
                        out.push('\n');
                    }
                    continue;
                }
                if seen.contains(&name) {
                    // Duplicate family (already emitted earlier): drop.
                    dropping = true;
                    current = None;
                } else {
                    // First-seen TYPE-only family.
                    seen.insert(name.clone());
                    dropping = false;
                    current = Some((name, true));
                    out.push_str(line);
                    out.push('\n');
                }
                continue;
            }
            if dropping {
                continue;
            }
            out.push_str(line);
            out.push('\n');
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::merge_prometheus_texts;

    #[test]
    fn merge_drops_duplicate_families_across_parts() {
        let a = "# HELP foo_total Foo\n# TYPE foo_total counter\nfoo_total 1\n# HELP bar Bar\n# TYPE bar gauge\nbar 2\n";
        let b = "# HELP foo_total Foo again\n# TYPE foo_total counter\nfoo_total 99\n# HELP baz Baz\n# TYPE baz counter\nbaz_total 3\n";
        let merged = merge_prometheus_texts(&[a, b]);
        assert_eq!(merged.matches("# HELP foo_total").count(), 1, "got:\n{merged}");
        assert!(merged.contains("foo_total 1"), "got:\n{merged}");
        assert!(!merged.contains("foo_total 99"), "duplicate samples must be dropped:\n{merged}");
        assert!(merged.contains("bar 2"), "got:\n{merged}");
        assert!(merged.contains("baz_total 3"), "got:\n{merged}");
    }

    #[test]
    fn merge_handles_missing_trailing_newline_and_empty_parts() {
        let merged = merge_prometheus_texts(&["", "# HELP a A\n# TYPE a gauge\na 1"]);
        assert!(merged.contains("a 1"));
        assert!(merged.ends_with('\n'));
        assert_eq!(merge_prometheus_texts(&[]), "");
    }

    #[test]
    fn merge_drops_duplicate_type_only_family() {
        let a = "# TYPE m0 gauge\nm0 1\n";
        let b = "# TYPE m0 gauge\nm0 2\n";
        let merged = merge_prometheus_texts(&[a, b, a]);
        assert_eq!(merged.matches("# TYPE m0 ").count(), 1, "got:\n{merged}");
        assert_eq!(merged.matches("m0 1").count(), 1, "got:\n{merged}");
        assert!(!merged.contains("m0 2"), "duplicate sample must be dropped:\n{merged}");
    }

    #[test]
    fn merge_is_idempotent_and_keeps_unique_families() {
        let a = "# HELP a A\n# TYPE a gauge\na 1\n";
        let b = "# HELP b B\n# TYPE b counter\nb_total 2\n";
        let merged = merge_prometheus_texts(&[a, b, a, b]);
        assert_eq!(merged.matches("# HELP a ").count(), 1);
        assert_eq!(merged.matches("# TYPE a ").count(), 1);
        assert_eq!(merged.matches("a 1").count(), 1);
        assert_eq!(merged.matches("# HELP b ").count(), 1);
        assert_eq!(merged.matches("b_total 2").count(), 1);
        let merged2 = merge_prometheus_texts(&[&merged, &merged]);
        assert_eq!(merged2, merged);
    }

    #[test]
    fn merge_fuzz_never_duplicates_family_headers() {
        // Deterministic pseudo-random fuzz: merged output must never contain
        // duplicate HELP/TYPE for any family name, and first-seen samples win.
        let mut state: u64 = 0xC0FFEE;
        let mut rand = || {
            state = state.wrapping_mul(6364136223846793005).wrapping_add(1);
            state
        };
        for _ in 0..200 {
            let family_count = (rand() % 8 + 1) as usize;
            let names: Vec<String> = (0..family_count).map(|i| format!("m{i}")).collect();
            let mut parts: Vec<String> = Vec::new();
            let part_count = (rand() % 5 + 1) as usize;
            for _ in 0..part_count {
                let mut s = String::new();
                let picks = (rand() % family_count as u64 + 1) as usize;
                for k in 0..picks {
                    let name = &names[k % names.len()];
                    if rand() % 3 != 0 {
                        s.push_str(&format!("# HELP {name} help\n"));
                    }
                    if rand() % 3 != 0 {
                        s.push_str(&format!("# TYPE {name} gauge\n"));
                    }
                    s.push_str(&format!("{name} {}\n", rand() % 100));
                }
                parts.push(s);
            }
            let refs: Vec<&str> = parts.iter().map(|s| s.as_str()).collect();
            let merged = merge_prometheus_texts(&refs);
            for name in &names {
                let help = format!("# HELP {name} ");
                let typ = format!("# TYPE {name} ");
                assert!(merged.matches(&help).count() <= 1, "dup HELP {name} in:\n{merged}");
                assert!(merged.matches(&typ).count() <= 1, "dup TYPE {name} in:\n{merged}");
            }
        }
    }
}
