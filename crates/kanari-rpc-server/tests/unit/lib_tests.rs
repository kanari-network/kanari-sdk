#![allow(clippy::needless_borrow)]
// Copyright (c) KanariNetwork, Inc.
// SPDX-License-Identifier: Apache-2.0

use super::*;
use axum::{
    Router,
    body::{Body, to_bytes},
    http::{Method, Request, StatusCode},
    response::Response,
};
use kanari_core::kanari_move_runtime_v2::changeset::{ChangeSet, CreatedObject};
use kanari_core::kanari_move_runtime_v2::state::StateManager;
use kanari_crypto::keys::{CurveType, generate_keypair};
use kanari_rpc_api::methods;
use kanari_types::coin::CoinModule;
use kanari_types::error::KanariUnwrapExt;
use kanari_types::gas_coin::GAS_COIN;
use kanari_types::transaction::{SignedTransaction, Transaction};
use move_core_types::account_address::AccountAddress;
use std::net::IpAddr;
use std::sync::{
    OnceLock,
    atomic::{AtomicUsize, Ordering},
};
use std::time::Duration;
use tokio::sync::{Mutex, MutexGuard};
use tower::util::ServiceExt;

async fn test_guard() -> MutexGuard<'static, ()> {
    static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| Mutex::new(())).lock().await
}

fn coin_data(amount: u64) -> Vec<u8> {
    let mut data = vec![0u8; 40];
    data[32..40].copy_from_slice(&amount.to_le_bytes());
    data
}

/// Increase native issuance by updating the existing canonical
/// `TreasuryCap<KANARI>` object. `add_treasury` would create a second cap and
/// fail closed as a duplicate TreasuryCap object.
fn add_native_supply(state: &StateManager, changeset: &mut ChangeSet, amount: u64) {
    let cap_type = CoinModule::treasury_cap_type(GAS_COIN);
    let caps = state.get_objects_by_type(&cap_type).invariant("native treasury cap lookup");
    let (cap_id, mut cap) = caps.into_iter().next().invariant("single native treasury cap");
    let current = CoinModule::read_treasury_cap_supply(&cap.data).invariant("cap supply bytes");
    let next = current.checked_add(amount).invariant("native supply increase overflow");
    cap.data[32..40].copy_from_slice(&next.to_le_bytes());
    cap.version += 1;
    changeset.created_objects.push((cap_id, cap));
}

fn hex_ends_with(value: &serde_json::Value, suffix: &str) -> bool {
    value
        .as_str()
        .map(|s| s.trim_start_matches("0x").ends_with(suffix.trim_start_matches("0x")))
        .unwrap_or(false)
}

fn seed_runtime_state(state: &mut StateManager) {
    let owner = AccountAddress::from_hex_literal("0x1111").invariant("valid owner address");
    let coin_type = format!("0x2::coin::Coin<{}>", GAS_COIN);

    let mut cs = ChangeSet::new();
    add_native_supply(&state, &mut cs, 500);
    cs.created_objects.push((
        "0xaaa1".to_string(),
        CreatedObject {
            owner,
            owner_kind: kanari_types::transaction::ObjectOwnerKind::AddressOwner(
                owner.to_hex_literal(),
            ),
            uid: None,
            id: None,
            type_name: coin_type.clone(),
            data: coin_data(300),
            version: 1,
        },
    ));
    cs.created_objects.push((
        "0xaaa2".to_string(),
        CreatedObject {
            owner,
            owner_kind: kanari_types::transaction::ObjectOwnerKind::AddressOwner(
                owner.to_hex_literal(),
            ),
            uid: None,
            id: None,
            type_name: coin_type,
            data: coin_data(200),
            version: 2,
        },
    ));
    state.apply_changeset(&cs).invariant("seed runtime state changeset");
    // Balance is the sum of the two `Coin<KANARI>` objects above; no owner
    // ledger entry is written or consulted.
    assert_eq!(
        state.resolve_owner_token_balance(owner, GAS_COIN).invariant("seeded object balance"),
        500
    );
}

fn build_test_engine() -> Arc<BlockchainEngine> {
    let mut engine = BlockchainEngine::new_in_memory().invariant("in-memory engine");
    engine.set_authorities(
        "0x1".to_string(),
        vec!["0x1".to_string(), "0x2".to_string(), "0x3".to_string()],
    );
    let engine = Arc::new(engine);
    {
        let mut state = engine.state_write();
        seed_runtime_state(&mut state);
    }
    engine
}

fn build_test_router() -> Router {
    // Explicit token (none) instead of the environment: tests must not
    // depend on the operator's KANARI_RPC_AUTH_TOKEN.
    create_router_with_auth_token(RpcServerState::new(build_test_engine()), None)
}

fn krc1155_balance_data(token_type: &str, amount: u64) -> Vec<u8> {
    let token = AccountAddress::from_hex_literal(token_type).invariant("valid token type address");
    let mut data = vec![0u8; 72];
    data[32..64].copy_from_slice(token.as_ref());
    data[64..72].copy_from_slice(&amount.to_le_bytes());
    data
}

fn address_bytes(value: &str) -> serde_json::Value {
    serde_json::json!(
        AccountAddress::from_hex_literal(value)
            .invariant("valid address")
            .as_ref()
            .iter()
            .map(|byte| serde_json::json!(*byte))
            .collect::<Vec<_>>()
    )
}

#[tokio::test]
async fn build_krc1155_transfer_selects_balances_by_token_type() {
    let _guard = test_guard().await;
    let engine = build_test_engine();
    {
        let mut state = engine.state_write();
        let owner = AccountAddress::from_hex_literal("0x1111").invariant("valid owner address");
        let mut cs = ChangeSet::new();
        // Gas selection uses the active fee-unit divisor, so a gas_limit of 100
        // requires only 20 Mist at the default effective unit price.
        add_native_supply(&state, &mut cs, 100_000);
        cs.created_objects.push((
            "0xaaaf".to_string(),
            CreatedObject {
                owner,
                owner_kind: kanari_types::transaction::ObjectOwnerKind::AddressOwner(
                    owner.to_hex_literal(),
                ),
                uid: None,
                id: None,
                type_name: format!("0x2::coin::Coin<{GAS_COIN}>"),
                data: coin_data(100_000),
                version: 3,
            },
        ));
        for (id, version, amount) in [("0xbbb1", 1u64, 40u64), ("0xbbb2", 2u64, 60u64)] {
            cs.created_objects.push((
                id.to_string(),
                CreatedObject {
                    owner,
                    owner_kind: kanari_types::transaction::ObjectOwnerKind::AddressOwner(
                        owner.to_hex_literal(),
                    ),
                    uid: None,
                    id: None,
                    type_name: "0x2::krc_1155::Balance".to_string(),
                    data: krc1155_balance_data("0xa11ce", amount),
                    version,
                },
            ));
        }
        state.apply_changeset(&cs).invariant("seed krc-1155 balances");
    }
    let app = create_router_with_auth_token(RpcServerState::new(engine), None);

    // 40 + 60 covers exactly 100, so the RPC must spend both objects and
    // build the two-object `transfer_two` entry point.
    let built = rpc_call(
        app.clone(),
        methods::BUILD_KRC1155_TRANSFER,
        serde_json::json!({
            "sender": "0x1111",
            "recipient": "0x2222",
            "token_type": "0xa11ce",
            "amount": 100,
            "gas_limit": 100,
            "gas_price": 1,
            "execute_immediate": true
        }),
        71,
    )
    .await;

    assert_eq!(built["module"], "krc_1155");
    assert_eq!(built["function"], "transfer_two");

    let args = built["args"].as_array().expect("call args");
    assert_eq!(args.len(), 4);
    // Object ids come first in signature order (main, extra), then the
    // amount and the recipient as BCS bytes.
    assert_eq!(args[0], address_bytes("0xbbb2"), "main must be the largest balance");
    assert_eq!(args[1], address_bytes("0xbbb1"));
    assert_eq!(args[2], serde_json::json!([100u8, 0, 0, 0, 0, 0, 0, 0]));
    assert_eq!(args[3], address_bytes("0x2222"));

    let inputs = built["object_inputs"].as_array().expect("object inputs");
    let input_ids: Vec<&str> = inputs
        .iter()
        .map(|input| input["object_ref"]["object_id"].as_str().expect("object id"))
        .collect();
    // Object ids come back canonicalized to the full 64-hex spelling.
    assert!(hex_ends_with(&serde_json::json!(input_ids[0]), "bbb2"));
    assert!(hex_ends_with(&serde_json::json!(input_ids[1]), "bbb1"));
    assert!(inputs.iter().all(|input| input["mutable"] == true));

    // An unknown token type surfaces the selector's message instead of a
    // generic internal error.
    let failed = rpc_call_response(
        app,
        methods::BUILD_KRC1155_TRANSFER,
        serde_json::json!({
            "sender": "0x1111",
            "recipient": "0x2222",
            "token_type": "0xdead",
            "amount": 1,
            "gas_limit": 100,
            "gas_price": 1
        }),
        72,
    )
    .await;
    assert!(
        failed["error"]["message"]
            .as_str()
            .unwrap_or_default()
            .contains("No KRC-1155 balance object found"),
        "unexpected error: {failed}"
    );
}

async fn rpc_call(
    app: Router,
    method: &str,
    params: serde_json::Value,
    id: u64,
) -> serde_json::Value {
    let request = Request::builder()
        .method("POST")
        .uri("/rpc")
        .header("content-type", "application/json")
        .body(Body::from(
            serde_json::json!({
                "jsonrpc": "2.0",
                "method": method,
                "params": params,
                "id": id
            })
            .to_string(),
        ))
        .invariant("build rpc request");

    let response: Response = app.oneshot(request).await.invariant("rpc response");
    assert_eq!(response.status(), StatusCode::OK);
    let body = to_bytes(response.into_body(), usize::MAX).await.invariant("rpc body bytes");
    let json: serde_json::Value = serde_json::from_slice(&body).invariant("rpc json body");
    assert!(
        json.get("error").is_none() || json.get("error").invariant("rpc error field").is_null(),
        "unexpected rpc error: {json}"
    );
    json["result"].clone()
}

async fn rpc_call_response(
    app: Router,
    method: &str,
    params: serde_json::Value,
    id: u64,
) -> serde_json::Value {
    let request = Request::builder()
        .method("POST")
        .uri("/rpc")
        .header("content-type", "application/json")
        .body(Body::from(
            serde_json::json!({
                "jsonrpc": "2.0",
                "method": method,
                "params": params,
                "id": id
            })
            .to_string(),
        ))
        .invariant("build rpc request");

    let response: Response = app.oneshot(request).await.invariant("rpc response");
    assert_eq!(response.status(), StatusCode::OK);
    let body = to_bytes(response.into_body(), usize::MAX).await.invariant("rpc body bytes");
    serde_json::from_slice(&body).invariant("rpc json body")
}

async fn rpc_call_authed(
    app: Router,
    method: &str,
    params: serde_json::Value,
    id: u64,
    token: &str,
) -> serde_json::Value {
    let json = rpc_call_response_authed(app, method, params, id, token).await;
    assert!(
        json.get("error").is_none() || json.get("error").invariant("rpc error field").is_null(),
        "unexpected rpc error: {json}"
    );
    json["result"].clone()
}

async fn rpc_call_response_authed(
    app: Router,
    method: &str,
    params: serde_json::Value,
    id: u64,
    token: &str,
) -> serde_json::Value {
    let request = Request::builder()
        .method("POST")
        .uri("/rpc")
        .header("content-type", "application/json")
        .header("authorization", format!("Bearer {token}"))
        .body(Body::from(
            serde_json::json!({
                "jsonrpc": "2.0",
                "method": method,
                "params": params,
                "id": id
            })
            .to_string(),
        ))
        .invariant("build rpc request");

    let response: Response = app.oneshot(request).await.invariant("rpc response");
    assert_eq!(response.status(), StatusCode::OK);
    let body = to_bytes(response.into_body(), usize::MAX).await.invariant("rpc body bytes");
    serde_json::from_slice(&body).invariant("rpc json body")
}

async fn raw_rpc_request(app: Router, body: impl Into<Body>) -> Response {
    let request = Request::builder()
        .method("POST")
        .uri("/rpc")
        .header("content-type", "application/json")
        .body(body.into())
        .invariant("build raw rpc request");

    app.oneshot(request).await.invariant("raw rpc response")
}

#[tokio::test]
async fn rpc_runtime_backed_endpoints_smoke() {
    let guard = test_guard().await;
    let token = "test-smoke-token";
    let app = create_router_with_auth_token(
        RpcServerState::new(build_test_engine()),
        Some(std::sync::Arc::from(token)),
    );

    let health = rpc_call(app.clone(), methods::HEALTH, serde_json::json!([]), 1).await;
    assert!(health["status"].as_str().is_some());
    assert!(health["persistent_storage_available"].is_boolean());
    assert!(health["supply_invariants_ok"].is_boolean());

    let gas_info = rpc_call(app.clone(), methods::GET_GAS_INFO, serde_json::json!([]), 3).await;
    assert_eq!(gas_info["model"], kanari_types::GAS_MODEL);
    assert!(gas_info["requested_gas_price"].is_u64());
    assert!(gas_info["effective_gas_price"].is_u64());
    assert_eq!(gas_info["gas_fee_unit_divisor"], kanari_types::GAS_FEE_UNIT_DIVISOR);

    let network_status =
        rpc_call(app.clone(), methods::GET_NETWORK_STATUS, serde_json::json!([]), 10).await;
    assert_eq!(network_status["local_authority_id"], "0x1");
    assert_eq!(network_status["authority_count"], 3);
    assert_eq!(network_status["authorities"][0]["authority_id"], "0x1");
    assert_eq!(network_status["authorities"][0]["local"], true);

    let stats = rpc_call(app.clone(), methods::GET_STATS, serde_json::json!([]), 2).await;
    assert!(stats["total_supply"].as_u64().invariant("total supply") >= 500);
    assert!(stats["total_owners"].as_u64().is_some());
    // `epoch` is derived from the latest checkpoint timestamp and must
    // be present as a number (its exact value depends on chain time).
    assert!(stats["epoch"].as_u64().is_some());

    let smt_status =
        rpc_call_authed(app.clone(), methods::GET_SMT_STATUS, serde_json::json!([]), 20, token)
            .await;
    assert_eq!(smt_status["enabled"], false);
    assert_eq!(smt_status["audit_requested"], false);
    assert_eq!(smt_status["audit_performed"], false);
    assert!(smt_status["effective_root"].as_str().is_some());
    // Fresh stores are stamped with the runtime schema version at startup,
    // so diagnostics report the current (expected) version.
    assert_eq!(
        smt_status["runtime_schema_version"].as_u64(),
        smt_status["expected_runtime_schema_version"].as_u64()
    );
    assert!(smt_status["expected_runtime_schema_version"].as_u64().is_some());

    let smt_audit = rpc_call_response_authed(
        app.clone(),
        methods::GET_SMT_STATUS,
        serde_json::json!({ "audit": true }),
        21,
        token,
    )
    .await;
    assert!(smt_audit["error"].is_null());
    assert_eq!(smt_audit["result"]["audit_requested"], true);
    assert!(smt_audit["result"]["audit_performed"].is_boolean());

    let height = rpc_call(app.clone(), methods::GET_BLOCK_HEIGHT, serde_json::json!([]), 3).await;
    assert!(height.as_u64().is_some());

    let owner = rpc_call(app.clone(), methods::GET_OWNER, serde_json::json!("0x1111"), 4).await;
    assert!(hex_ends_with(&owner["owner"], "1111"));
    assert_eq!(owner["balances"][GAS_COIN], 500);
    assert!(!owner["owned_objects"].as_array().invariant("json array").is_empty());

    let all_balances = rpc_call(
        app.clone(),
        methods::GET_OWNER_BALANCES,
        serde_json::json!({ "owner": "0x1111" }),
        5,
    )
    .await;
    let balances = all_balances["balances"].as_array().invariant("json array");
    assert_eq!(balances.len(), 1);
    assert_eq!(balances[0]["token_type"], GAS_COIN);
    assert_eq!(balances[0]["balance"], 500);

    let tokens = rpc_call(app.clone(), methods::LIST_TOKENS, serde_json::json!([]), 6).await;
    let token_list = tokens.as_array().invariant("json array");
    assert!(!token_list.is_empty());
    assert!(token_list.iter().any(|token| {
        token["token_type"].as_str().map(|ty| ty.contains("KANARI")).unwrap_or(false)
    }));

    let object =
        rpc_call(app.clone(), methods::GET_OBJECT, serde_json::json!({ "object_id": "0xaaa1" }), 7)
            .await;
    assert!(hex_ends_with(&object["id"], "aaa1"));
    assert_eq!(object["version"], 1);

    let snapshot = rpc_call_response_authed(
        app.clone(),
        methods::GET_CANONICAL_STATE_SNAPSHOT,
        serde_json::json!({}),
        70,
        token,
    )
    .await;
    assert!(snapshot["error"].is_null());
    assert!(snapshot["result"]["entries"].is_array());

    let diff = rpc_call_response_authed(
        app.clone(),
        methods::COMPARE_CANONICAL_STATE_SNAPSHOT,
        serde_json::json!({
            "entries": []
        }),
        71,
        token,
    )
    .await;
    assert!(diff["error"].is_null());
    assert!(diff["result"].is_object());

    let owned = rpc_call(
        app,
        methods::GET_OWNED_OBJECTS,
        serde_json::json!({
            "owner": "0x1111",
            "object_type": "::coin::Coin<"
        }),
        8,
    )
    .await;
    let objects = owned["objects"].as_array().invariant("json array");
    assert!(!objects.is_empty());
    assert!(objects.iter().all(|object| object["version"].as_u64().is_some()));
    drop(guard);
}

#[tokio::test]
async fn rpc_adversarial_inputs_are_rejected_without_server_error() {
    let guard = test_guard().await;
    let app = build_test_router();

    let malformed = raw_rpc_request(
        app.clone(),
        Body::from(r#"{"jsonrpc":"2.0","method":"kanari_getStats","params":"#),
    )
    .await;
    assert!(
        malformed.status().is_client_error(),
        "malformed JSON should be rejected before handler, got {}",
        malformed.status()
    );

    let unknown = rpc_call_response(
        app.clone(),
        "kanari_debugUnlockEverything",
        serde_json::json!({ "admin": true }),
        9_001,
    )
    .await;
    assert_eq!(unknown["error"]["code"], -32601);
    assert!(unknown["result"].is_null());

    let invalid_params = rpc_call_response(
        app.clone(),
        methods::GET_OBJECT,
        serde_json::json!({ "object_id": ["not", "a", "string"] }),
        9_002,
    )
    .await;
    assert_eq!(invalid_params["error"]["code"], -32602);
    assert!(invalid_params["result"].is_null());

    let oversized_params = rpc_call_response(
        app.clone(),
        methods::GET_STATS,
        serde_json::json!({ "blob": "x".repeat(1024 * 1024) }),
        9_003,
    )
    .await;
    assert!(
        oversized_params["error"].is_null() || oversized_params["error"]["code"].is_i64(),
        "oversized but valid JSON must not panic or produce malformed response: {oversized_params}"
    );

    let get_on_rpc = Request::builder()
        .method(Method::GET)
        .uri("/rpc")
        .body(Body::empty())
        .invariant("build GET /rpc request");
    let get_response: Response = app.oneshot(get_on_rpc).await.invariant("GET /rpc response");
    assert!(
        get_response.status().is_client_error(),
        "GET /rpc should not be accepted as JSON-RPC POST"
    );

    drop(guard);
}

#[tokio::test]
async fn privileged_rpc_methods_fail_closed_without_token() {
    let _guard = test_guard().await;
    let app = build_test_router(); // no token configured
    for (id, method, params) in [
        (1u64, methods::REQUEST_USD_FAUCET, serde_json::json!({"address":"0x1"})),
        (2, methods::GET_SMT_STATUS, serde_json::json!([])),
        (3, methods::GET_CANONICAL_STATE_SNAPSHOT, serde_json::json!({})),
        (4, methods::COMPARE_CANONICAL_STATE_SNAPSHOT, serde_json::json!({"entries": []})),
    ] {
        let response = post_json_request(
            app.clone(),
            "/rpc",
            serde_json::json!({"jsonrpc":"2.0","method":method,"params":params,"id":id}),
            None,
        )
        .await;
        assert_eq!(
            response.status(),
            StatusCode::UNAUTHORIZED,
            "method {method} must fail closed without token"
        );
    }

    // Public method remains open without token.
    let ok = post_json_request(
        app,
        "/rpc",
        serde_json::json!({"jsonrpc":"2.0","method":methods::HEALTH,"params":[],"id":99}),
        None,
    )
    .await;
    assert_eq!(ok.status(), StatusCode::OK);
}

#[tokio::test]
async fn privileged_rpc_methods_reject_wrong_token_but_public_still_open() {
    let _guard = test_guard().await;
    let token = "correct-token";
    let app = create_router_with_auth_token(
        RpcServerState::new(build_test_engine()),
        Some(std::sync::Arc::from(token)),
    );

    for (id, method, params) in [
        (1u64, methods::REQUEST_USD_FAUCET, serde_json::json!({"address":"0x1"})),
        (2, methods::GET_SMT_STATUS, serde_json::json!([])),
        (3, methods::GET_CANONICAL_STATE_SNAPSHOT, serde_json::json!({})),
        (4, methods::COMPARE_CANONICAL_STATE_SNAPSHOT, serde_json::json!({"entries": []})),
    ] {
        let wrong = post_json_request(
            app.clone(),
            "/rpc",
            serde_json::json!({"jsonrpc":"2.0","method":method,"params":params,"id":id}),
            Some("wrong-token"),
        )
        .await;
        assert_eq!(
            wrong.status(),
            StatusCode::UNAUTHORIZED,
            "method {method} must reject wrong token"
        );

        let ok = post_json_request(
            app.clone(),
            "/rpc",
            serde_json::json!({"jsonrpc":"2.0","method":method,"params":params,"id":id}),
            Some(token),
        )
        .await;
        // Auth passed (200); body may be app-level error for some methods, but not 401.
        assert_eq!(ok.status(), StatusCode::OK, "method {method} must accept correct token");
    }

    // Public method stays open even when server is token-configured and caller sends no auth.
    let public = post_json_request(
        app,
        "/rpc",
        serde_json::json!({"jsonrpc":"2.0","method":methods::HEALTH,"params":[],"id":99}),
        None,
    )
    .await;
    assert_eq!(public.status(), StatusCode::OK);
}

#[tokio::test]
async fn metrics_endpoint_exports_prometheus_text() {
    let guard = test_guard().await;
    let token = "test-metrics-token";
    let app = create_router_with_auth_token(
        RpcServerState::new(build_test_engine()),
        Some(std::sync::Arc::from(token)),
    );

    // Fail-closed: no token configured/ presented => denied.
    let denied_app = build_test_router();
    let denied = Request::builder()
        .method(Method::GET)
        .uri("/metrics")
        .body(Body::empty())
        .invariant("build metrics request");
    let denied_resp: Response = denied_app.oneshot(denied).await.invariant("rpc response");
    assert_eq!(denied_resp.status(), StatusCode::UNAUTHORIZED);

    let request = Request::builder()
        .method(Method::GET)
        .uri("/metrics")
        .header("authorization", format!("Bearer {token}"))
        .body(Body::empty())
        .invariant("build metrics request");

    let response: Response = app.oneshot(request).await.invariant("rpc response");
    assert_eq!(response.status(), StatusCode::OK);
    let content_type = response
        .headers()
        .get("content-type")
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default()
        .to_string();
    assert!(content_type.starts_with("text/plain"));

    let body = to_bytes(response.into_body(), usize::MAX).await.invariant("rpc body bytes");
    let text = String::from_utf8(body.to_vec()).invariant("metrics text utf8");
    assert!(text.contains("# HELP dropped_invalid_pending_tx_total"));
    assert!(text.contains("dropped_invalid_pending_tx_total"));
    drop(guard);
}

#[tokio::test]
async fn bearer_token_gates_privileged_endpoints_when_configured() {
    let guard = test_guard().await;
    let app = create_router_with_auth_token(
        RpcServerState::new(build_test_engine()),
        Some(std::sync::Arc::from("secret-token")),
    );

    // Public methods stay open without a token (Sui-style public RPC), so
    // CLI/app clients need no credential for reads or signed submits.
    let health = rpc_call_response(app.clone(), methods::HEALTH, serde_json::json!([]), 1).await;
    assert!(health.get("result").is_some(), "public health failed: {health}");

    // Privileged methods (here the USD faucet mint) require the token.
    let faucet = |auth: Option<&str>| {
        let mut builder = Request::builder()
            .method("POST")
            .uri("/rpc")
            .header("content-type", "application/json");
        if let Some(token) = auth {
            builder = builder.header("authorization", format!("Bearer {token}"));
        }
        builder
            .body(Body::from(
                serde_json::json!({
                    "jsonrpc": "2.0",
                    "method": methods::REQUEST_USD_FAUCET,
                    "params": {},
                    "id": 1
                })
                .to_string(),
            ))
            .invariant("build faucet request")
    };
    let response: Response = app.clone().oneshot(faucet(None)).await.invariant("rpc response");
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    let response: Response =
        app.clone().oneshot(faucet(Some("secret-token"))).await.invariant("rpc response");
    assert_eq!(response.status(), StatusCode::OK);

    let metrics = || {
        Request::builder()
            .method(Method::GET)
            .uri("/metrics")
            .body(Body::empty())
            .invariant("build metrics request")
    };

    // Missing token.
    let response: Response = app.clone().oneshot(metrics()).await.invariant("rpc response");
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    assert_eq!(
        response.headers().get("www-authenticate").and_then(|v| v.to_str().ok()),
        Some("Bearer")
    );

    // Wrong token.
    let mut request = metrics();
    request.headers_mut().insert("authorization", "Bearer wrong".parse().unwrap());
    let response: Response = app.clone().oneshot(request).await.invariant("rpc response");
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);

    // Correct token.
    let mut request = metrics();
    request.headers_mut().insert("authorization", "Bearer secret-token".parse().unwrap());
    let response: Response = app.oneshot(request).await.invariant("rpc response");
    assert_eq!(response.status(), StatusCode::OK);
    drop(guard);
}

#[tokio::test]
async fn submitted_transaction_hash_is_queryable() {
    let guard = test_guard().await;
    let app = build_test_router();

    let sender = generate_keypair(CurveType::Ed25519).invariant("sender keypair");
    let recipient = generate_keypair(CurveType::Ed25519).invariant("recipient keypair");
    let sender_tagged = sender.tagged_address();
    let recipient_address =
        move_core_types::account_address::AccountAddress::from_hex_literal(&recipient.address)
            .invariant("recipient account address")
            .to_hex_literal();

    let transaction = Transaction::new_transfer_with_object_ref_and_gas(
        sender_tagged.clone(),
        kanari_types::transaction::ObjectRef::new("0xaaaa", 1, "0xtest".to_string()),
        recipient_address.clone(),
        1,
        1_000_000,
        1,
    );
    let mut signed_tx = SignedTransaction::new(transaction);
    signed_tx.sign(&sender.private_key, sender.curve_type).invariant("sign transaction");

    let submitted = rpc_call(
        app.clone(),
        methods::SUBMIT_OBJECT_TRANSFER,
        serde_json::json!({
            "sender": sender_tagged,
            "coin_object_id": "0xaaaa",
            "coin_object_ref": {
                "object_id": "0xaaaa",
                "version": 1,
                "digest": "0xtest"
            },
            "recipient": recipient_address,
            "amount": 1,
            "gas_limit": 1_000_000,
            "gas_price": 1,
            "signature": signed_tx.signature,
        }),
        10,
    )
    .await;
    let hash = submitted["hash"].as_str().invariant("submitted tx hash").to_string();

    let fetched =
        rpc_call(app.clone(), methods::GET_TRANSACTION, serde_json::json!({ "hash": hash }), 11)
            .await;
    assert_eq!(fetched["hash"], format!("0x{}", hash));
    assert_eq!(fetched["status"], "pending");

    let all =
        rpc_call(app, methods::GET_ALL_TRANSACTIONS, serde_json::json!({ "limit": 10 }), 12).await;
    assert!(all.as_array().invariant("json array").iter().any(|tx| {
        tx["hash"].as_str().map(|candidate| candidate == format!("0x{}", hash)).unwrap_or(false)
    }));

    drop(guard);
}

#[tokio::test]
async fn transaction_cursor_walks_pages_without_repeats_or_gaps() {
    let guard = test_guard().await;
    let engine = build_test_engine();

    let sender = generate_keypair(CurveType::Ed25519).invariant("sender keypair");
    let recipient = generate_keypair(CurveType::Ed25519).invariant("recipient keypair");
    let sender_tagged = sender.tagged_address();
    let recipient_address =
        move_core_types::account_address::AccountAddress::from_hex_literal(&recipient.address)
            .invariant("recipient account address")
            .to_hex_literal();

    let mut submitted_hashes = Vec::new();
    let mut signed_batch = Vec::new();
    for object_index in 1..=3u64 {
        let transaction = Transaction::new_transfer_with_object_ref_and_gas(
            sender_tagged.clone(),
            // Distinct coin objects so the mempool never sees a conflict.
            kanari_types::transaction::ObjectRef::new(
                format!("0xaaa{object_index}"),
                1,
                "0xtest".to_string(),
            ),
            recipient_address.clone(),
            1,
            1_000_000,
            1,
        );
        let mut signed_tx = SignedTransaction::new(transaction);
        signed_tx.sign(&sender.private_key, sender.curve_type).invariant("sign transaction");
        submitted_hashes.push(format!("0x{}", hex::encode(signed_tx.transaction_hash())));
        signed_batch.push(signed_tx);
    }
    engine.submit_transactions_batch(signed_batch).invariant("submit pending batch");

    let app = create_router_with_auth_token(RpcServerState::new(engine), None);

    let page_one =
        rpc_call(app.clone(), methods::GET_ALL_TRANSACTIONS, serde_json::json!({ "limit": 2 }), 30)
            .await;
    let page_one = page_one.as_array().invariant("page one array");
    assert_eq!(page_one.len(), 2, "full page while older rows remain");
    let cursor = page_one[1]["hash"].as_str().invariant("cursor hash").to_string();

    let page_two = rpc_call(
        app.clone(),
        methods::GET_ALL_TRANSACTIONS,
        serde_json::json!({ "limit": 2, "cursor": cursor }),
        31,
    )
    .await;
    let page_two = page_two.as_array().invariant("page two array");
    assert_eq!(page_two.len(), 1, "remainder after the cursor");

    let mut seen: Vec<String> = Vec::new();
    for row in page_one.iter().chain(page_two.iter()) {
        let hash = row["hash"].as_str().invariant("row hash").to_string();
        assert!(!seen.contains(&hash), "row repeated across pages: {hash}");
        seen.push(hash);
    }
    assert_eq!(seen.len(), submitted_hashes.len(), "no row was skipped");
    for expected in &submitted_hashes {
        assert!(seen.contains(expected), "missing transaction {expected}");
    }

    let page_three = rpc_call(
        app.clone(),
        methods::GET_ALL_TRANSACTIONS,
        serde_json::json!({ "limit": 2, "cursor": page_two[0]["hash"].as_str().invariant("cursor hash") }),
        32,
    )
    .await;
    assert!(
        page_three.as_array().invariant("page three array").is_empty(),
        "walk stops once the cursor reaches the oldest row"
    );

    let invalid = rpc_call_response(
        app,
        methods::GET_ALL_TRANSACTIONS,
        serde_json::json!({ "limit": 2, "cursor": "not-a-hash" }),
        33,
    )
    .await;
    assert!(
        invalid["error"]["message"]
            .as_str()
            .map(|message| message.contains("cursor"))
            .unwrap_or(false),
        "malformed cursor must be rejected as invalid params: {invalid}"
    );

    drop(guard);
}

#[tokio::test]
async fn transaction_count_matches_full_cursor_walk() {
    let guard = test_guard().await;
    let engine = build_test_engine();

    let sender = generate_keypair(CurveType::Ed25519).invariant("sender keypair");
    let recipient = generate_keypair(CurveType::Ed25519).invariant("recipient keypair");
    let sender_tagged = sender.tagged_address();
    let recipient_address =
        move_core_types::account_address::AccountAddress::from_hex_literal(&recipient.address)
            .invariant("recipient account address")
            .to_hex_literal();

    let mut signed_batch = Vec::new();
    for object_index in 1..=3u64 {
        let transaction = Transaction::new_transfer_with_object_ref_and_gas(
            sender_tagged.clone(),
            kanari_types::transaction::ObjectRef::new(
                format!("0xaaa{object_index}"),
                1,
                "0xtest".to_string(),
            ),
            recipient_address.clone(),
            1,
            1_000_000,
            1,
        );
        let mut signed_tx = SignedTransaction::new(transaction);
        signed_tx.sign(&sender.private_key, sender.curve_type).invariant("sign transaction");
        signed_batch.push(signed_tx);
    }
    engine.submit_transactions_batch(signed_batch).invariant("submit pending batch");

    let app = create_router_with_auth_token(RpcServerState::new(engine), None);

    // Unfiltered: the count equals a full cursor walk over the same rows.
    let count = rpc_call(app.clone(), methods::COUNT_TRANSACTIONS, serde_json::json!({}), 40).await;
    let count = count.as_u64().invariant("unfiltered count");
    assert_eq!(count, 3, "every pending transaction is counted once");

    let mut walked = 0u64;
    let mut cursor: Option<String> = None;
    loop {
        let mut params = serde_json::json!({ "limit": 2 });
        if let Some(cursor) = &cursor {
            params["cursor"] = serde_json::json!(cursor);
        }
        let page = rpc_call(app.clone(), methods::GET_ALL_TRANSACTIONS, params, 41 + walked).await;
        let page = page.as_array().invariant("walk page");
        walked += page.len() as u64;
        if page.len() < 2 {
            break;
        }
        cursor = Some(page[1]["hash"].as_str().invariant("row hash").to_string());
    }
    assert_eq!(count, walked, "count must match the paged walk exactly");

    // Owner filters: count tracks whatever the list handler would return.
    for owner in [sender.address.clone(), recipient.address.clone()] {
        let count = rpc_call(
            app.clone(),
            methods::COUNT_TRANSACTIONS,
            serde_json::json!({ "owner": owner }),
            60,
        )
        .await;
        let count = count.as_u64().invariant("owner count");
        let list = rpc_call(
            app.clone(),
            methods::GET_ALL_TRANSACTIONS,
            serde_json::json!({ "limit": 500, "owner": owner }),
            61,
        )
        .await;
        let list = list.as_array().invariant("owner list");
        assert_eq!(
            count,
            list.len() as u64,
            "count must match the filtered list length for {owner}"
        );
    }

    let unrelated = "0xdead00000000000000000000000000000000000000000000000000000000beef";
    let count = rpc_call(
        app.clone(),
        methods::COUNT_TRANSACTIONS,
        serde_json::json!({ "owner": unrelated }),
        62,
    )
    .await;
    assert_eq!(
        count.as_u64().invariant("unrelated count"),
        0,
        "an owner with no activity counts zero"
    );

    drop(guard);
}

#[tokio::test]
async fn submit_transaction_can_execute_immediately() {
    let guard = test_guard().await;
    let mut engine = BlockchainEngine::new_in_memory().invariant("in-memory engine");
    engine.set_authorities(
        "0x1".to_string(),
        vec!["0x1".to_string(), "0x2".to_string(), "0x3".to_string()],
    );

    let sender = generate_keypair(CurveType::Ed25519).invariant("sender keypair");
    let recipient = generate_keypair(CurveType::Ed25519).invariant("recipient keypair");

    let sender_tagged = sender.tagged_address();
    let recipient_address = recipient.address.clone();
    let transaction = Transaction::new_transfer_with_object_ref(
        sender_tagged.clone(),
        kanari_types::transaction::ObjectRef::new("0xaaaa", 1, "0xtest".to_string()),
        recipient_address.clone(),
        1,
    );
    let mut signed_tx = SignedTransaction::new(transaction);
    signed_tx.sign(&sender.private_key, sender.curve_type).invariant("sign transaction");

    let tx_hash = hex::encode(signed_tx.transaction_hash());
    engine
        .submit_transactions_batch_with_metadata(
            vec![signed_tx],
            kanari_core::engine::PendingTransactionMetadata {
                previewed: true,
                preview_gas_used: Some(42),
                preview_effects: Some(kanari_types::transaction::TransactionEffects {
                    status: "success".to_string(),
                    gas_used: 42,
                    gas_payment: None,
                    input_objects: Vec::new(),
                    shared_inputs: Vec::new(),
                    immutable_inputs: Vec::new(),
                    gas_object_refs: Vec::new(),
                    object_changes: Vec::new(),
                    created: Vec::new(),
                    mutated: Vec::new(),
                    deleted: Vec::new(),
                    transferred: Vec::new(),
                    causal_edges: Vec::new(),
                    error_message: None,
                    events: Vec::new(),
                }),
            },
        )
        .invariant("submit previewed pending transaction");

    let app = create_router_with_auth_token(RpcServerState::new(Arc::new(engine)), None);
    let fetched = rpc_call(
        app.clone(),
        methods::GET_TRANSACTION,
        serde_json::json!({ "hash": tx_hash.clone() }),
        20,
    )
    .await;

    assert_eq!(fetched["hash"], format!("0x{}", tx_hash));
    assert_eq!(fetched["status"], "simulated_pending");
    assert_eq!(fetched["previewed"], true);
    assert_eq!(fetched["submitted"], true);
    assert_eq!(fetched["committed"], false);
    assert_eq!(fetched["gas_used"], 42);
    assert!(fetched["effects"].is_object());
    assert_eq!(fetched["effects"]["gas_used"], 42);

    let all =
        rpc_call(app, methods::GET_ALL_TRANSACTIONS, serde_json::json!({ "limit": 10 }), 21).await;
    assert!(all.as_array().invariant("json array").iter().any(|tx| {
        tx["hash"].as_str().map(|candidate| candidate == format!("0x{}", tx_hash)).unwrap_or(false)
            && tx["previewed"] == true
            && tx["status"] == "simulated_pending"
            && tx["gas_used"] == 42
            && tx["effects"]["gas_used"] == 42
    }));

    drop(guard);
}

#[tokio::test]
async fn submit_transaction_rejects_missing_signature() {
    let guard = test_guard().await;
    let app = build_test_router();

    let response = rpc_call_response(
        app,
        methods::SUBMIT_OBJECT_TRANSFER,
        serde_json::json!({
            "sender": "0x1111",
            "coin_object_id": "0xaaaa",
            "recipient": "0x2222",
            "amount": 1,
            "gas_limit": 1_000_000,
            "gas_price": 1,
            "execute_immediate": true,
        }),
        30,
    )
    .await;

    assert_eq!(response["error"]["code"], -32602);
    assert_eq!(response["error"]["message"], "Missing or empty signature");
    assert!(response["result"].is_null());

    drop(guard);
}

#[tokio::test]
async fn rate_limiter_allows_budget_then_rejects_within_window() {
    let limiter = RpcRateLimiter::default();
    let ip = IpAddr::from([203, 0, 113, 7]);
    for _ in 0..RPC_RATE_LIMIT_PER_WINDOW {
        assert!(limiter.allow(ip), "request within budget must be allowed");
    }
    assert!(!limiter.allow(ip), "request over budget must be rejected");
}

#[tokio::test]
async fn rate_limiter_resets_after_window_elapses() {
    let limiter = RpcRateLimiter::default();
    let ip = IpAddr::from([203, 0, 113, 8]);
    for _ in 0..RPC_RATE_LIMIT_PER_WINDOW {
        assert!(limiter.allow(ip));
    }
    assert!(!limiter.allow(ip));
    tokio::time::sleep(RPC_RATE_LIMIT_WINDOW + Duration::from_millis(50)).await;
    assert!(limiter.allow(ip), "budget must reset once the window elapses");
}

#[tokio::test]
async fn rate_limiter_hard_bounds_ip_map_under_distributed_flood() {
    let limiter = RpcRateLimiter::default();
    // Keep every window active within the same second so expired-window
    // pruning alone cannot shrink the map; oldest-entry eviction must bound it.
    for i in 0..RPC_RATE_LIMITER_MAX_TRACKED_IPS + 1024 {
        let ip = IpAddr::from([10, (i >> 8) as u8, (i & 0xff) as u8, 1]);
        assert!(
            limiter.allow(ip),
            "a fresh source must still be admitted exactly once at capacity"
        );
    }
    let tracked = limiter.windows.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).len();
    assert!(
        tracked <= RPC_RATE_LIMITER_MAX_TRACKED_IPS,
        "tracked IP map grew past its hard bound: {tracked}"
    );
}

#[tokio::test]
async fn anti_spam_router_rejects_over_budget_requests_with_429() {
    let guard = test_guard().await;
    let token = "test-anti-spam-token";
    let app = create_router_with_anti_spam_and_auth_token(
        RpcServerState::new(build_test_engine()),
        Some(std::sync::Arc::from(token)),
    );

    let build_request = || {
        let mut request = Request::builder()
            .method(Method::GET)
            .uri("/metrics")
            .header("authorization", format!("Bearer {token}"))
            .body(Body::empty())
            .invariant("build rpc request");
        // Production serving supplies ConnectInfo; the rate limiter now
        // denies requests without a peer address instead of bucketing them.
        request.extensions_mut().insert(axum::extract::ConnectInfo(std::net::SocketAddr::from((
            [127, 0, 0, 1],
            12345,
        ))));
        request
    };

    for _ in 0..RPC_RATE_LIMIT_PER_WINDOW {
        let response: Response =
            app.clone().oneshot(build_request()).await.invariant("rpc response");
        assert_eq!(response.status(), StatusCode::OK);
    }

    let response: Response = app.oneshot(build_request()).await.invariant("rate limited response");
    assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS);
    let body = to_bytes(response.into_body(), usize::MAX).await.invariant("rate limit body bytes");
    let json: serde_json::Value = serde_json::from_slice(&body).invariant("rate limit json body");
    assert_eq!(json["error"]["code"], -32005);
    assert_eq!(
        json["id"], 0,
        "rate limit response must carry a numeric id (client RpcResponse.id is u64)"
    );

    drop(guard);
}

#[tokio::test]
async fn lightweight_rpc_remains_responsive_during_blocking_dispatch_load() {
    let _guard = test_guard().await;
    let started = Arc::new(AtomicUsize::new(0));
    let mut tasks = Vec::new();

    // Occupy most bounded dispatch slots with synchronous work, leaving room
    // for unrelated unit tests that exercise the blocking helpers.
    for _ in 0..24 {
        let started = Arc::clone(&started);
        tasks.push(tokio::spawn(run_rpc_dispatch(async move {
            started.fetch_add(1, Ordering::Release);
            std::thread::sleep(Duration::from_millis(300));
        })));
    }
    tokio::time::timeout(Duration::from_secs(5), async {
        while started.load(Ordering::Acquire) != 24 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("blocking dispatch tasks should occupy their slots");

    let app = build_test_router();
    let request = Request::builder()
        .method("POST")
        .uri("/rpc")
        .header("content-type", "application/json")
        .body(Body::from(
            serde_json::json!({
                "jsonrpc": "2.0",
                "method": methods::GET_GAS_INFO,
                "params": [],
                "id": 9
            })
            .to_string(),
        ))
        .invariant("build health-style rpc request");
    let response = tokio::time::timeout(Duration::from_secs(2), app.oneshot(request))
        .await
        .expect("RPC should not wait behind blocking work")
        .invariant("RPC response");
    assert_eq!(response.status(), StatusCode::OK);

    for task in tasks {
        task.await.invariant("blocking dispatch task join").expect("dispatch work");
    }
}

async fn get_request(app: Router, uri: &str, auth: Option<&str>) -> Response {
    let mut builder = Request::builder().method(Method::GET).uri(uri);
    if let Some(token) = auth {
        builder = builder.header("authorization", format!("Bearer {token}"));
    }
    let request = builder.body(Body::empty()).invariant("build get request");
    app.oneshot(request).await.invariant("get response")
}

#[tokio::test]
async fn zklogin_pk_endpoint_serves_configured_file_and_fails_closed() {
    let _guard = test_guard().await;
    let route = crate::constants::RPC_ROUTE_ZKLOGIN_PK;
    let token = "test-zklogin-token";

    // Missing configured file: 404 (clients fall back to JWT bundles).
    let missing = std::env::temp_dir().join("kanari-pk-endpoint-missing.pk");
    let _ = std::fs::remove_file(&missing);
    let app = create_router_with_auth_token(
        RpcServerState::new(build_test_engine()).with_zklogin_pk_path(missing.clone()),
        Some(std::sync::Arc::from(token)),
    );
    let response = get_request(app, route, Some(token)).await;
    assert_eq!(response.status(), StatusCode::NOT_FOUND);

    // Fail-closed: no token configured => privileged route denied.
    let app = create_router_with_auth_token(
        RpcServerState::new(build_test_engine()).with_zklogin_pk_path(missing),
        None,
    );
    let response = get_request(app, route, None).await;
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);

    // Configured file at/below the cap: served verbatim as octet-stream.
    let pk_bytes = b"fake-proving-key-bytes-for-endpoint-test";
    let pk_path =
        std::env::temp_dir().join(format!("kanari-pk-endpoint-{}.pk", std::process::id()));
    std::fs::write(&pk_path, pk_bytes).invariant("write pk fixture");
    let app = create_router_with_auth_token(
        RpcServerState::new(build_test_engine()).with_zklogin_pk_path(&pk_path),
        Some(std::sync::Arc::from(token)),
    );
    let response = get_request(app, route, Some(token)).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        response.headers().get("content-type").invariant("content-type header"),
        "application/octet-stream"
    );
    let body = to_bytes(response.into_body(), usize::MAX).await.invariant("pk body bytes");
    assert_eq!(&body[..], &pk_bytes[..]);
    let _ = std::fs::remove_file(&pk_path);

    // Oversized configured file: 413 instead of streaming unbounded bytes.
    let big_path =
        std::env::temp_dir().join(format!("kanari-pk-endpoint-big-{}.pk", std::process::id()));
    let file = std::fs::File::create(&big_path).invariant("create oversized pk fixture");
    file.set_len((crate::constants::MAX_ZKLOGIN_PK_BYTES + 1) as u64)
        .invariant("size oversized pk fixture");
    drop(file);
    let app = create_router_with_auth_token(
        RpcServerState::new(build_test_engine()).with_zklogin_pk_path(&big_path),
        Some(std::sync::Arc::from(token)),
    );
    let response = get_request(app, route, Some(token)).await;
    assert_eq!(response.status(), StatusCode::PAYLOAD_TOO_LARGE);
    let _ = std::fs::remove_file(&big_path);
}

async fn post_json_request(
    app: Router,
    uri: &str,
    body: serde_json::Value,
    auth: Option<&str>,
) -> Response {
    let mut builder =
        Request::builder().method(Method::POST).uri(uri).header("content-type", "application/json");
    if let Some(token) = auth {
        builder = builder.header("authorization", format!("Bearer {token}"));
    }
    let request = builder.body(Body::from(body.to_string())).invariant("build post json request");
    app.oneshot(request).await.invariant("post json response")
}

#[tokio::test]
async fn zklogin_salt_endpoint_fails_closed_when_unconfigured() {
    let _guard = test_guard().await;
    // This test must start from "no salt service configured" even on a
    // developer machine where the operator env vars are set (they make
    // RpcServerState auto-load a salt service, yielding 503 not 404).
    let prev_passphrase = std::env::var("KANARI_ZKLOGIN_SALT_PASSPHRASE").ok();
    let prev_passphrase_file = std::env::var("KANARI_ZKLOGIN_SALT_PASSPHRASE_FILE").ok();
    // SAFETY: test_guard serializes every env-mutating test in this file.
    unsafe {
        std::env::remove_var("KANARI_ZKLOGIN_SALT_PASSPHRASE");
        std::env::remove_var("KANARI_ZKLOGIN_SALT_PASSPHRASE_FILE");
    }
    let route = crate::constants::RPC_ROUTE_ZKLOGIN_SALT;
    let well_formed = serde_json::json!({
        "jwt": "aaa.bbb.ccc",
        "ephemeral_pubkey": "00".repeat(1984),
        "randomness": "00".repeat(32),
        "max_epoch": 1000,
        "ephemeral_sig": "00".repeat(3375),
    });

    let token = "test-zklogin-salt-token";
    // No salt service configured on the node: 404, never a salt.
    let app = create_router_with_auth_token(
        RpcServerState::new(build_test_engine()),
        Some(std::sync::Arc::from(token)),
    );
    let response = post_json_request(app, route, well_formed.clone(), Some(token)).await;
    assert_eq!(response.status(), StatusCode::NOT_FOUND);

    // Fail-closed: no token configured => privileged route denied.
    let app = build_test_router();
    let response = post_json_request(app, route, well_formed.clone(), None).await;
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);

    // Service configured but no admission policy (no pinned JWKS):
    // 503 fail-closed instead of verifying against operator-supplied keys.
    kanari_crypto::signatures::zk_authenticator::clear_zklogin_admission_policy();
    let svc = shared_crypto::salt_service::SaltService::new([9u8; 32]);
    let app = create_router_with_auth_token(
        RpcServerState::new(build_test_engine()).with_zklogin_salt_service(svc),
        Some(std::sync::Arc::from(token)),
    );
    let response = post_json_request(app.clone(), route, well_formed, Some(token)).await;
    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);

    // Malformed body never reaches the service: axum's Json extractor
    // rejects incomplete bodies with 422 before the handler runs.
    let response = post_json_request(app, route, serde_json::json!({}), Some(token)).await;
    assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);

    unsafe {
        if let Some(v) = prev_passphrase {
            std::env::set_var("KANARI_ZKLOGIN_SALT_PASSPHRASE", v);
        }
        if let Some(v) = prev_passphrase_file {
            std::env::set_var("KANARI_ZKLOGIN_SALT_PASSPHRASE_FILE", v);
        }
    }
}

#[test]
fn salt_master_key_file_is_created_once_and_stable() {
    let dir = std::env::temp_dir().join(format!("kanari-salt-key-test-{}", std::process::id()));
    let path = dir.join("kanari-zklogin-salt").join("salt-master.key");
    let _ = std::fs::remove_dir_all(&dir);

    let pass = "test-salt-passphrase";
    let hex_of = |k: &[u8; 32]| k.iter().map(|b| format!("{b:02x}")).collect::<String>();

    // First call creates the file with a fresh key (encrypted at rest)...
    let k1 = load_or_create_master_key_file(&path, Some(pass)).invariant("create master key file");
    assert!(path.exists());
    // ...second call loads the same key back (restart stability).
    let k2 = load_or_create_master_key_file(&path, Some(pass)).invariant("reload master key file");
    assert_eq!(k1, k2);
    // File content must NOT contain the plaintext key: it is an
    // encrypted document now, never a bare hex secret.
    let text = std::fs::read_to_string(&path).invariant("read master key file");
    assert_eq!(parse_master_key_hex(&text), None);
    assert!(!text.contains(&hex_of(&k1)), "key material must not appear in plaintext");
    // Wrong or missing passphrase fails closed (never mints a new key).
    assert!(load_or_create_master_key_file(&path, Some("wrong-passphrase")).is_err());
    assert!(load_or_create_master_key_file(&path, None).is_err());

    // Legacy plaintext hex files: refused without a passphrase, and
    // migrated in place to encrypted form with the SAME key bytes
    // (addresses unchanged) when one is supplied.
    std::fs::write(&path, hex_of(&k1)).invariant("write legacy plaintext key file");
    assert!(load_or_create_master_key_file(&path, None).is_err());
    let migrated =
        load_or_create_master_key_file(&path, Some(pass)).invariant("migrate legacy key");
    assert_eq!(migrated, k1);
    let text = std::fs::read_to_string(&path).invariant("read migrated key file");
    assert_eq!(parse_master_key_hex(&text), None);
    let k3 = load_or_create_master_key_file(&path, Some(pass)).invariant("reload migrated key");
    assert_eq!(k3, k1);

    // A malformed existing file fails closed instead of minting a new key.
    std::fs::write(&path, "not-hex").invariant("corrupt master key file");
    assert!(load_or_create_master_key_file(&path, Some(pass)).is_err());

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn page_params_default_is_bounded() {
    let default = PageParams::default();
    assert_eq!(default.effective_limit(), crate::constants::DEFAULT_OBJECT_PAGE_SIZE);
    let too_large = PageParams { limit: Some(usize::MAX), cursor: None };
    assert_eq!(too_large.effective_limit(), crate::constants::MAX_OBJECT_PAGE_SIZE);
    let zero = PageParams { limit: Some(0), cursor: None };
    assert_eq!(zero.effective_limit(), 1);
}
