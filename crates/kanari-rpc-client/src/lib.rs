// Copyright (c) KanariNetwork, Inc.
// SPDX-License-Identifier: Apache-2.0

//! Kanari RPC Client
//!
//! HTTP client for interacting with Kanari RPC server

use anyhow::{Context, Result};
use kanari_rpc_api::*;
use kanari_types::error::KanariUnwrapExt;
use kanari_types::transaction::ObjectRef;
use reqwest::Client;
use std::sync::atomic::{AtomicU64, Ordering};
use thiserror::Error;

#[derive(Debug, Error)]
#[error("{message}")]
pub struct RpcClientError {
    rpc_error: RpcError,
    message: String,
}

impl RpcClientError {
    pub fn new(rpc_error: RpcError) -> Self {
        let message = if let Some(reason) = rpc_error.transaction_error_reason() {
            format!(
                "RPC error: {} (code: {}, reason: {})",
                rpc_error.message, rpc_error.code, reason
            )
        } else {
            format!("RPC error: {} (code: {})", rpc_error.message, rpc_error.code)
        };
        Self { rpc_error, message }
    }

    pub fn rpc_error(&self) -> &RpcError {
        &self.rpc_error
    }

    pub fn transaction_error_details(&self) -> Option<TransactionErrorData> {
        self.rpc_error.transaction_error_details()
    }

    pub fn transaction_error_reason(&self) -> Option<TransactionErrorReason> {
        self.rpc_error.transaction_error_reason()
    }
}

pub fn as_rpc_client_error(error: &anyhow::Error) -> Option<&RpcClientError> {
    error.downcast_ref::<RpcClientError>()
}

pub fn transaction_error_details(error: &anyhow::Error) -> Option<TransactionErrorData> {
    as_rpc_client_error(error).and_then(|error| error.transaction_error_details())
}

pub fn transaction_error_reason(error: &anyhow::Error) -> Option<TransactionErrorReason> {
    as_rpc_client_error(error).and_then(|error| error.transaction_error_reason())
}

/// Preview failures carry the VM abort in `error_message`/`effects`;
/// surface it so callers don't get a bare "failed" status.
fn bail_on_preview_failure(result: &serde_json::Value) -> Result<()> {
    if result["success"].as_bool() == Some(false)
        && let Some(msg) =
            result.get("error_message").and_then(|m| m.as_str()).filter(|m| !m.is_empty())
    {
        anyhow::bail!("Preview failed: {}", msg);
    }
    Ok(())
}

/// Parse the shared submission-status payload returned by the submit/call
/// endpoints into a [`TransactionStatus`].
fn transaction_status_from_result(result: &serde_json::Value) -> Result<TransactionStatus> {
    Ok(TransactionStatus {
        hash: result["hash"].as_str().require("missing transaction hash")?.to_string(),
        status: result["status"].as_str().require("missing transaction status")?.to_string(),
        block_height: None,
        gas_used: result["gas_used"].as_u64(),
        success: result["success"].as_bool().unwrap_or(matches!(
            result["status"].as_str().unwrap_or_default(),
            "pending" | "executed" | "committed" | "simulated_pending"
        )),
        previewed: result["previewed"].as_bool().unwrap_or(false),
        submitted: result["submitted"].as_bool().unwrap_or(false),
        committed: result["committed"].as_bool().unwrap_or(false),
    })
}

/// A bearer token may travel only over HTTPS or plaintext to loopback.
/// Plaintext LAN is not considered safe (token sniffing).
fn token_transport_is_safe(url: &str) -> bool {
    // Parse, never string-split: `http://localhost:8080@evil.com/` has host
    // `evil.com` and userinfo `localhost:8080`.
    let Ok(url) = reqwest::Url::parse(url.trim()) else {
        return false;
    };
    if !url.username().is_empty() || url.password().is_some() {
        return false;
    }
    if url.scheme() == "https" {
        return true;
    }
    if url.scheme() != "http" {
        return false;
    }
    let host = url.host_str().unwrap_or_default();
    let host = host.strip_prefix('[').and_then(|h| h.strip_suffix(']')).unwrap_or(host);
    if host == "localhost" {
        return true;
    }
    host.parse::<std::net::IpAddr>().is_ok_and(|address| match address {
        std::net::IpAddr::V4(v4) => v4.is_loopback(),
        std::net::IpAddr::V6(v6) => {
            v6.is_loopback() || v6.to_ipv4_mapped().is_some_and(|v4| v4.is_loopback())
        }
    })
}

/// RPC client
pub struct RpcClient {
    client: Client,
    url: String,
    request_id: AtomicU64,
}

impl RpcClient {
    /// Create new RPC client
    pub fn new(url: impl Into<String>) -> Self {
        // Bounded client: an unresponsive or hostile node must not hang the
        // caller forever.
        let client = Client::builder()
            .timeout(std::time::Duration::from_secs(30))
            .connect_timeout(std::time::Duration::from_secs(10))
            // Never forward a bearer token to a redirect target.
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .expect("failed to build RPC HTTP client");
        Self { client, url: url.into(), request_id: AtomicU64::new(1) }
    }

    /// Get next request ID
    fn next_id(&self) -> u64 {
        self.request_id.fetch_add(1, Ordering::SeqCst)
    }

    /// Send RPC request
    async fn request(&self, method: &str, params: serde_json::Value) -> Result<RpcResponse> {
        let request = RpcRequest {
            jsonrpc: "2.0".to_string(),
            method: method.to_string(),
            params,
            id: self.next_id(),
        };

        let mut builder = self.client.post(&self.url).json(&request);
        // The node enforces KANARI_RPC_AUTH_TOKEN when configured: forward it
        // so CLI commands work against a secured node.
        if let Ok(token) = std::env::var("KANARI_RPC_AUTH_TOKEN")
            && !token.trim().is_empty()
            && token_transport_is_safe(&self.url)
        {
            builder = builder.bearer_auth(token.trim());
        }
        let mut response = builder.send().await.context("Failed to send request")?;

        // Cap the body while streaming: a hostile node could otherwise make
        // the client allocate without bound.
        const MAX_RPC_RESPONSE_BYTES: usize = 16 * 1024 * 1024;
        let mut body = Vec::new();
        while let Some(chunk) = response.chunk().await.context("Failed to read response")? {
            anyhow::ensure!(
                body.len().saturating_add(chunk.len()) <= MAX_RPC_RESPONSE_BYTES,
                "RPC response exceeds {MAX_RPC_RESPONSE_BYTES} bytes"
            );
            body.extend_from_slice(&chunk);
        }
        let rpc_response: RpcResponse =
            serde_json::from_slice(&body).context("Failed to parse response")?;

        if let Some(error) = rpc_response.error {
            return Err(RpcClientError::new(error).into());
        }

        Ok(rpc_response)
    }

    /// Get owner information
    pub async fn get_owner(&self, owner: &str) -> Result<OwnerInfo> {
        let response = self.request(methods::GET_OWNER, serde_json::json!(owner)).await?;

        let result = response.result.context("No result in response")?;
        serde_json::from_value(result).context("Failed to parse owner info")
    }

    /// Get all visible balances for an owner.
    pub async fn get_owner_balances(&self, owner: &str) -> Result<serde_json::Value> {
        let response = self
            .request(
                methods::GET_OWNER_BALANCES,
                serde_json::to_value(GetOwnerBalancesRequest { owner: owner.to_string() })?,
            )
            .await?;

        response.result.context("No result in response")
    }

    pub async fn get_object_by_ref(&self, object_ref: ObjectRef) -> Result<ObjectInfo> {
        let response = self
            .request(
                methods::GET_OBJECT_BY_REF,
                serde_json::to_value(GetObjectByRefRequest { object_ref })?,
            )
            .await?;

        let result = response.result.context("No result in response")?;
        serde_json::from_value(result).context("Failed to parse object info")
    }

    pub async fn get_object(&self, object_id: &str) -> Result<ObjectInfo> {
        let response = self
            .request(
                methods::GET_OBJECT,
                serde_json::to_value(GetObjectRequest { object_id: object_id.to_string() })?,
            )
            .await?;

        let result = response.result.context("No result in response")?;
        serde_json::from_value(result).context("Failed to parse object info")
    }

    pub async fn get_objects(&self, request: GetObjectsRequest) -> Result<OwnedObjectsResponse> {
        let response = self.request(methods::GET_OBJECTS, serde_json::to_value(request)?).await?;

        let result = response.result.context("No result in response")?;
        serde_json::from_value(result).context("Failed to parse object query response")
    }

    /// Get block by height
    pub async fn get_block(&self, height: u64) -> Result<BlockInfo> {
        let response = self.request(methods::GET_BLOCK, serde_json::json!(height)).await?;

        let result = response.result.context("No result in response")?;
        serde_json::from_value(result).context("Failed to parse block info")
    }

    /// Get full block by height (including transactions and vertices)
    pub async fn get_full_block(&self, height: u64) -> Result<FullBlockData> {
        let response = self.request(methods::GET_FULL_BLOCK, serde_json::json!(height)).await?;

        let result = response.result.context("No result in response")?;
        serde_json::from_value(result).context("Failed to parse full block data")
    }

    /// Get current block height
    pub async fn get_block_height(&self) -> Result<u64> {
        let response = self.request(methods::GET_BLOCK_HEIGHT, serde_json::json!(null)).await?;

        let result = response.result.context("No result in response")?;
        serde_json::from_value(result).context("Failed to parse block height")
    }

    /// Get transaction details by hash.
    pub async fn get_transaction(&self, hash: &str) -> Result<TransactionDetails> {
        let response =
            self.request(methods::GET_TRANSACTION, serde_json::json!({ "hash": hash })).await?;

        let result = response.result.context("No result in response")?;
        serde_json::from_value(result).context("Failed to parse transaction details")
    }

    /// Get blockchain statistics
    pub async fn get_stats(&self) -> Result<BlockchainStats> {
        let response = self.request(methods::GET_STATS, serde_json::json!(null)).await?;

        let result = response.result.context("No result in response")?;
        serde_json::from_value(result).context("Failed to parse stats")
    }

    /// Submit an object transfer request.
    pub async fn submit_object_transfer(
        &self,
        tx: kanari_rpc_api::ObjectTransferData,
    ) -> Result<TransactionStatus> {
        let response =
            self.request(methods::SUBMIT_OBJECT_TRANSFER, serde_json::to_value(tx)?).await?;

        let result = response.result.context("No result in response")?;

        let status = transaction_status_from_result(&result)?;

        Ok(status)
    }

    pub async fn build_native_transfer(
        &self,
        request: BuildNativeTransferRequest,
    ) -> Result<ObjectTransferData> {
        let response =
            self.request(methods::BUILD_NATIVE_TRANSFER, serde_json::to_value(request)?).await?;

        let result = response.result.context("No result in response")?;
        serde_json::from_value(result).context("Failed to parse prepared native transfer")
    }

    pub async fn build_native_coin_consolidation(
        &self,
        request: BuildNativeCoinConsolidationRequest,
    ) -> Result<CallFunctionRequest> {
        let response = self
            .request(methods::BUILD_NATIVE_COIN_CONSOLIDATION, serde_json::to_value(request)?)
            .await?;

        let result = response.result.context("No result in response")?;
        serde_json::from_value(result)
            .context("Failed to parse prepared native coin consolidation step")
    }

    /// Publish Move module
    pub async fn publish_module(&self, request: PublishModuleRequest) -> Result<TransactionStatus> {
        let response =
            self.request(methods::PUBLISH_MODULE, serde_json::to_value(request)?).await?;

        let result = response.result.context("No result in response")?;

        let status = transaction_status_from_result(&result)?;

        Ok(status)
    }

    pub async fn build_publish_module(
        &self,
        request: BuildPublishModuleRequest,
    ) -> Result<PublishModuleRequest> {
        let response =
            self.request(methods::BUILD_PUBLISH_MODULE, serde_json::to_value(request)?).await?;

        let result = response.result.context("No result in response")?;
        serde_json::from_value(result).context("Failed to parse prepared publish request")
    }

    /// Call Move function
    pub async fn call_function(&self, request: CallFunctionRequest) -> Result<TransactionStatus> {
        let response = self.request(methods::CALL_FUNCTION, serde_json::to_value(request)?).await?;

        let result = response.result.context("No result in response")?;
        bail_on_preview_failure(&result)?;

        let status = transaction_status_from_result(&result)?;

        Ok(status)
    }

    pub async fn build_call_function(
        &self,
        request: BuildCallFunctionRequest,
    ) -> Result<CallFunctionRequest> {
        let response =
            self.request(methods::BUILD_CALL_FUNCTION, serde_json::to_value(request)?).await?;

        let result = response.result.context("No result in response")?;
        serde_json::from_value(result).context("Failed to parse prepared call request")
    }

    pub async fn build_programmable_transaction(
        &self,
        request: BuildProgrammableTransactionRequest,
    ) -> Result<ProgrammableTransactionData> {
        let response = self
            .request(methods::BUILD_PROGRAMMABLE_TRANSACTION, serde_json::to_value(request)?)
            .await?;

        let result = response.result.context("No result in response")?;
        serde_json::from_value(result).context("Failed to parse prepared programmable transaction")
    }

    /// Submit a signed programmable transaction (BCS hex of the
    /// `SignedTransaction`).
    pub async fn submit_programmable_transaction(
        &self,
        request: SubmitProgrammableTransactionRequest,
    ) -> Result<TransactionStatus> {
        let response = self
            .request(methods::SUBMIT_PROGRAMMABLE_TRANSACTION, serde_json::to_value(request)?)
            .await?;

        let result = response.result.context("No result in response")?;
        bail_on_preview_failure(&result)?;

        transaction_status_from_result(&result)
    }

    /// Dry-run a signed programmable transaction against a snapshot:
    /// executes it and reports the outcome without submitting.
    pub async fn dry_run_programmable_transaction(
        &self,
        request: DryRunProgrammableTransactionRequest,
    ) -> Result<TransactionResult> {
        let response = self
            .request(methods::DRY_RUN_PROGRAMMABLE_TRANSACTION, serde_json::to_value(request)?)
            .await?;

        let result = response.result.context("No result in response")?;
        serde_json::from_value(result).context("Failed to parse dry-run result")
    }

    pub async fn build_token_transfer(
        &self,
        request: BuildTokenTransferRequest,
    ) -> Result<CallFunctionRequest> {
        let response =
            self.request(methods::BUILD_TOKEN_TRANSFER, serde_json::to_value(request)?).await?;

        let result = response.result.context("No result in response")?;
        serde_json::from_value(result).context("Failed to parse prepared token transfer request")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn test_client_creation() {
        let client = RpcClient::new("http://localhost:19001");
        assert_eq!(client.url, "http://localhost:19001");
    }

    #[test]
    fn token_transport_rejects_userinfo_and_non_loopback_http() {
        assert!(token_transport_is_safe("https://node.example"));
        assert!(token_transport_is_safe("http://127.0.0.1:6767"));
        assert!(token_transport_is_safe("http://[::1]:6767"));
        assert!(!token_transport_is_safe("http://192.168.1.100:19001"));
        assert!(!token_transport_is_safe("http://localhost:8080@evil.com/"));
        assert!(!token_transport_is_safe("http://node.example.com"));
        assert!(!token_transport_is_safe("http://8.8.8.8:19001"));
        assert!(!token_transport_is_safe("ftp://127.0.0.1"));
    }

    #[test]
    fn rpc_client_error_preserves_structured_transaction_reason() {
        let error = RpcClientError::new(RpcError::transaction_error_structured(
            "Native transfer policy not satisfied",
            TransactionErrorData::with_native_transfer_policy(
                TransactionErrorReason::NativeTransferPolicyNotSatisfied,
            ),
        ));
        let anyhow_error = anyhow::Error::new(error);
        assert_eq!(
            transaction_error_reason(&anyhow_error),
            Some(TransactionErrorReason::NativeTransferPolicyNotSatisfied)
        );
        assert!(
            transaction_error_details(&anyhow_error)
                .and_then(|details| details.native_transfer_policy)
                .is_some()
        );
    }
}
