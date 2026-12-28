// Copyright (c) KanariNetwork, Inc.
// SPDX-License-Identifier: Apache-2.0

//! zkLogin application wiring: key/salt locations and the derived-salt
//! service construction.

use std::sync::Arc;

/// Chain data directory (set by node startup via `KANARI_STATE_DB`),
/// used for default zkLogin file locations. `None` in embedded/test
/// contexts without a data dir.
pub(crate) fn zklogin_data_dir_from_env() -> Option<std::path::PathBuf> {
    std::env::var("KANARI_STATE_DB")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .map(std::path::PathBuf::from)
}

pub(crate) fn zklogin_pk_path_from_env() -> Option<std::path::PathBuf> {
    if let Some(p) = std::env::var("KANARI_ZKLOGIN_PK_PATH").ok().filter(|s| !s.trim().is_empty()) {
        return Some(std::path::PathBuf::from(p));
    }
    // Enabled from the start: serve the conventional ceremony output
    // location when present (the handler 404s until the file exists).
    zklogin_data_dir_from_env().map(|d| d.join("zklogin").join("ceremony.pk"))
}

#[cfg(test)]
pub(crate) fn parse_master_key_hex(text: &str) -> Option<[u8; 32]> {
    hex::decode(text.trim()).ok().and_then(|b| b.try_into().ok())
}

/// Test seam: exercises the canonical salt-key module (`kanari_crypto`)
/// through the same entry point the node uses.
#[cfg(test)]
pub(crate) fn load_or_create_master_key_file(
    path: &std::path::Path,
    passphrase: Option<&str>,
) -> Result<[u8; 32], String> {
    shared_crypto::salt_key::load_or_create(path, passphrase)
        .map(|loaded| loaded.key)
        .map_err(|e| e.to_string())
}

/// Salt-service secret location: its own directory beside the chain DB
/// (`<data_dir>/../kanari-zklogin-salt/`), deliberately separate from
/// the chain database so wiping/recreating the chain does not rotate
/// derived addresses — the service secret outlives chain resets, like
/// Enoki's salt-service key.
fn salt_master_key_path() -> Option<std::path::PathBuf> {
    shared_crypto::salt_key::default_key_path()
}

/// Load the derived-salt service once at construction from the
/// service-held master key (created on first start when a passphrase is
/// configured). Fail-closed: any key error disables the endpoint
/// instead of deriving salts from a wrong key.
pub(crate) fn load_salt_service() -> Option<Arc<shared_crypto::salt_service::SaltService>> {
    use shared_crypto::salt_key::{self, SaltKeyError};
    use shared_crypto::salt_service::SaltService;

    let Some(key_path) = salt_master_key_path() else {
        tracing::info!("zkLogin salt service disabled: no chain data dir");
        return None;
    };
    let passphrase = match salt_key::resolve_passphrase() {
        Ok(passphrase) => passphrase,
        Err(err) => {
            tracing::error!("{err}; salt service disabled");
            return None;
        }
    };
    match salt_key::load_or_create(&key_path, passphrase.as_deref().map(String::as_str)) {
        Ok(loaded) => {
            if loaded.created {
                tracing::warn!(
                    "generated encrypted zkLogin salt master key at {} — BACK IT UP with its \
                     passphrase and never rotate it",
                    key_path.display()
                );
            }
            if loaded.migrated_legacy_plaintext {
                tracing::warn!(
                    "migrated legacy plaintext zkLogin salt master key at {} to encrypted form \
                     (same key material — addresses unchanged; back it up with its passphrase)",
                    key_path.display()
                );
            }
            tracing::info!(
                "zkLogin derived-salt service enabled (key fingerprint {})",
                salt_key::key_fingerprint(&loaded.key)
            );
            Some(Arc::new(SaltService::new(loaded.key)))
        }
        Err(SaltKeyError::MissingPassphrase | SaltKeyError::Locked) => {
            tracing::warn!(
                "zkLogin salt service disabled: passphrase not set (configure {} or {})",
                salt_key::PASSPHRASE_ENV,
                salt_key::PASSPHRASE_FILE_ENV
            );
            None
        }
        Err(err) => {
            tracing::error!("{err}; salt service disabled");
            None
        }
    }
}

use crate::{RpcServerState, constants::MAX_ZKLOGIN_PK_BYTES};
use axum::{
    Json,
    extract::State,
    http::{StatusCode, header},
    response::{IntoResponse, Response},
};
/// Serve the zkLogin Groth16 proving key. Proving keys are not secret, but
/// the endpoint is privileged-route gated (bearer token required when
/// configured) to limit unauthenticated egress. The operator points
/// `KANARI_ZKLOGIN_PK_PATH` at the ceremony PK file; unset/missing yields 404.
/// Cached proving key bytes: the file is immutable public material and can be
/// tens of MiB, so re-reading it per request (×128 concurrent) was an
/// unauthenticated memory-exhaustion vector.
static ZKLOGIN_PK_CACHE: std::sync::Mutex<Option<(std::path::PathBuf, axum::body::Bytes)>> =
    std::sync::Mutex::new(None);
/// One bounded read at a time: concurrent first requests must not each buffer
/// the (large) proving key before the cache is populated.
static ZKLOGIN_PK_READ_PERMIT: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(1);

pub(crate) async fn handle_zklogin_pk(State(state): State<RpcServerState>) -> Response {
    let Some(path) = state.zklogin_pk_path.as_ref() else {
        return (
            StatusCode::NOT_FOUND,
            [(header::CONTENT_TYPE, "text/plain; charset=utf-8")],
            "proving key not configured on this node",
        )
            .into_response();
    };
    let cached = {
        let guard = ZKLOGIN_PK_CACHE.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        guard
            .as_ref()
            .filter(|(cached_path, _)| cached_path == path)
            .map(|(_, bytes)| bytes.clone())
    };
    let bytes = match cached {
        Some(bytes) => bytes,
        None => {
            let _permit = match ZKLOGIN_PK_READ_PERMIT.acquire().await {
                Ok(permit) => permit,
                Err(_) => {
                    return (
                        StatusCode::SERVICE_UNAVAILABLE,
                        [(header::CONTENT_TYPE, "text/plain; charset=utf-8")],
                        "proving key reader unavailable",
                    )
                        .into_response();
                }
            };
            // Another request may have filled the cache while we waited.
            let cached = {
                let guard =
                    ZKLOGIN_PK_CACHE.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
                guard
                    .as_ref()
                    .filter(|(cached_path, _)| cached_path == path)
                    .map(|(_, bytes)| bytes.clone())
            };
            if let Some(bytes) = cached {
                bytes
            } else {
                use tokio::io::AsyncReadExt as _;
                let file = match tokio::fs::File::open(path).await {
                    Ok(file) => file,
                    Err(_) => {
                        return (
                            StatusCode::NOT_FOUND,
                            [(header::CONTENT_TYPE, "text/plain; charset=utf-8")],
                            "proving key file not found",
                        )
                            .into_response();
                    }
                };
                // Size check and read on the same handle close the TOCTOU
                // window, and `take` hard-caps the allocation.
                let meta = match file.metadata().await {
                    Ok(meta) if meta.len() <= MAX_ZKLOGIN_PK_BYTES as u64 => meta,
                    Ok(_) => {
                        return (
                            StatusCode::PAYLOAD_TOO_LARGE,
                            [(header::CONTENT_TYPE, "text/plain; charset=utf-8")],
                            "configured proving key exceeds size cap",
                        )
                            .into_response();
                    }
                    Err(_) => {
                        return (
                            StatusCode::NOT_FOUND,
                            [(header::CONTENT_TYPE, "text/plain; charset=utf-8")],
                            "proving key file not found",
                        )
                            .into_response();
                    }
                };
                let mut file_bytes = Vec::with_capacity(meta.len() as usize);
                if file
                    .take(MAX_ZKLOGIN_PK_BYTES as u64 + 1)
                    .read_to_end(&mut file_bytes)
                    .await
                    .is_err()
                    || file_bytes.len() > MAX_ZKLOGIN_PK_BYTES
                {
                    return (
                        StatusCode::PAYLOAD_TOO_LARGE,
                        [(header::CONTENT_TYPE, "text/plain; charset=utf-8")],
                        "configured proving key exceeds size cap",
                    )
                        .into_response();
                }
                let bytes = axum::body::Bytes::from(file_bytes);
                let mut guard =
                    ZKLOGIN_PK_CACHE.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
                *guard = Some((path.clone(), bytes.clone()));
                bytes
            }
        }
    };
    (StatusCode::OK, [(header::CONTENT_TYPE, "application/octet-stream")], bytes).into_response()
}

/// Salt-service request body (hex fields decode fail-closed).
#[derive(serde::Deserialize)]
pub(crate) struct SaltRequestJson {
    jwt: String,
    ephemeral_pubkey: String,
    randomness: String,
    max_epoch: u64,
    ephemeral_sig: String,
}

/// Custodial salt recovery (`POST /zklogin/salt`): returns the caller's
/// per-account random salt after JWT + nonce + ephemeral-possession
/// verification (see `shared_crypto::salt_service` for the
/// trust model). Unconfigured service answers 404; an uninstalled
/// admission policy (no pinned JWKS/allowlists) answers 503.
pub(crate) async fn handle_zklogin_salt(
    State(state): State<RpcServerState>,
    Json(req): Json<SaltRequestJson>,
) -> Response {
    use kanari_crypto::SignatureError;
    use shared_crypto::salt_service::SaltServiceRequest;

    let Some(service) = state.zklogin_salt_service.clone() else {
        return (
            StatusCode::NOT_FOUND,
            [(header::CONTENT_TYPE, "text/plain; charset=utf-8")],
            "salt service not configured on this node",
        )
            .into_response();
    };
    let Some(policy) = kanari_crypto::signatures::zk_authenticator::zklogin_admission_policy()
    else {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            [(header::CONTENT_TYPE, "text/plain; charset=utf-8")],
            "zkLogin admission policy not installed on this node",
        )
            .into_response();
    };
    let Some(pinned_jwks) = policy.pinned_jwks.clone() else {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            [(header::CONTENT_TYPE, "text/plain; charset=utf-8")],
            "zkLogin admission policy has no pinned JWKS",
        )
            .into_response();
    };

    let decode_hex = |s: &str| hex::decode(s.trim().trim_start_matches("0x"));
    let (ephemeral_pubkey, ephemeral_sig) =
        match (decode_hex(&req.ephemeral_pubkey), decode_hex(&req.ephemeral_sig)) {
            (Ok(p), Ok(s)) => (p, s),
            _ => {
                return (
                    StatusCode::BAD_REQUEST,
                    [(header::CONTENT_TYPE, "text/plain; charset=utf-8")],
                    "hex fields must be hex-encoded",
                )
                    .into_response();
            }
        };
    let randomness: [u8; 32] =
        match decode_hex(&req.randomness).ok().and_then(|b| b.try_into().ok()) {
            Some(r) => r,
            None => {
                return (
                    StatusCode::BAD_REQUEST,
                    [(header::CONTENT_TYPE, "text/plain; charset=utf-8")],
                    "randomness must be 32 bytes",
                )
                    .into_response();
            }
        };

    let now_secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let current_epoch = match state.engine.try_get_stats() {
        Ok(stats) => stats.epoch,
        Err(error) => {
            tracing::error!("failed to read chain epoch for zkLogin salt: {error:#}");
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                [(header::CONTENT_TYPE, "text/plain; charset=utf-8")],
                "failed to read chain epoch",
            )
                .into_response();
        }
    };

    // Bound max_epoch to a small window: prevents unbounded-validity
    // sessions/proofs and rejects absurd future epochs.
    const MAX_ZKLOGIN_EPOCH_WINDOW: u64 = 30;
    if req.max_epoch > current_epoch.saturating_add(MAX_ZKLOGIN_EPOCH_WINDOW) {
        return (
            StatusCode::BAD_REQUEST,
            [(header::CONTENT_TYPE, "text/plain; charset=utf-8")],
            "max_epoch is too far in the future",
        )
            .into_response();
    }

    let salt_req = SaltServiceRequest {
        jwt: req.jwt,
        ephemeral_pubkey,
        randomness,
        max_epoch: req.max_epoch,
        ephemeral_sig,
    };

    // Bound concurrency: this unauthenticated route shares the blocking pool
    // with RPC dispatch and sync engine work, so it must not be able to occupy
    // the whole pool with RSA verifications.
    static SALT_VERIFY_PERMITS: std::sync::LazyLock<tokio::sync::Semaphore> =
        std::sync::LazyLock::new(|| tokio::sync::Semaphore::new(4));
    let permit = match SALT_VERIFY_PERMITS.try_acquire() {
        Ok(permit) => permit,
        Err(_) => {
            return (
                StatusCode::TOO_MANY_REQUESTS,
                [(header::CONTENT_TYPE, "text/plain; charset=utf-8")],
                "too many concurrent salt requests",
            )
                .into_response();
        }
    };

    // Run the CPU-bound JWT/RSA verification on the blocking pool: this route
    // is not dispatched through `run_rpc_dispatch`. `resolve_salt` takes
    // `&self` (it only reads the master key), so concurrent requests run in
    // parallel on the pool instead of queueing behind one global mutex.
    let service_for_task = service.clone();
    let allowed_issuers = policy.allowed_issuers.clone();
    let allowed_audiences = policy.allowed_audiences.clone();
    let verified = tokio::task::spawn_blocking(move || {
        let _permit = permit;
        service_for_task.resolve_salt(
            &salt_req,
            &pinned_jwks,
            &allowed_issuers,
            &allowed_audiences,
            now_secs,
            current_epoch,
        )
    })
    .await
    .unwrap_or_else(|error| {
        Err(SignatureError::InvalidFormat(format!("salt verification task failed: {error}")))
    });
    match verified {
        Ok(salt) => Json(serde_json::json!({ "salt_hex": hex::encode(salt) })).into_response(),
        Err(SignatureError::InvalidFormat(_)) | Err(SignatureError::InvalidPublicKey(_)) => (
            StatusCode::BAD_REQUEST,
            [(header::CONTENT_TYPE, "text/plain; charset=utf-8")],
            "malformed salt request",
        )
            .into_response(),
        Err(_) => (
            StatusCode::UNAUTHORIZED,
            [(header::CONTENT_TYPE, "text/plain; charset=utf-8")],
            "salt request rejected",
        )
            .into_response(),
    }
}
