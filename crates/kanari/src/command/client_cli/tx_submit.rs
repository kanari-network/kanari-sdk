// Copyright (c) KanariNetwork, Inc.
// SPDX-License-Identifier: Apache-2.0

//! Shared transaction submission helpers for client CLI modules that wrap
//! Move entry calls (governance, multisig, ...). Centralises the duplicated
//! `ResolvedTx` / `EntryObject` / `resolve_tx` / `submit_entry` / `bcs_*`
//! boilerplate so each module only keeps its command-specific logic.

use crate::command::common::{
    check_node_connection, get_rpc_endpoint, get_sender_for_tx, load_wallet_for, normalize_addr,
    resolve_sender, resolve_transaction_gas,
};
use crate::command::rpc_helpers::{
    object_input_from_object_id, should_wait_for_commit, sign_and_call_function,
    wait_for_transaction_commit,
};
use crate::command::tx_output::print_transaction_status;
use anyhow::{Context, Result};
use kanari_rpc_api::BuildCallFunctionRequest;
use kanari_rpc_client::RpcClient;

pub struct EntryObject {
    pub id: String,
    pub mutable: bool,
    /// When true, the object must be owned by the transaction sender (used for
    /// capability objects such as `GovernanceCap`); otherwise ownership is not
    /// enforced at the RPC layer (cross-owner objects such as shared proposals).
    pub owner_check: bool,
}

pub struct ResolvedTx {
    pub sender_normalized: String,
    pub sender_tagged: String,
    pub wallet: kanari_crypto::wallet::Wallet,
    pub gas_limit: u64,
    pub gas_price: u64,
}

pub async fn resolve_tx(
    from: Option<String>,
    password: Option<String>,
    rpc_endpoint: Option<String>,
    gas_limit: Option<u64>,
    gas_price: Option<u64>,
) -> Result<(ResolvedTx, RpcClient)> {
    let rpc = get_rpc_endpoint(rpc_endpoint);
    if is_plaintext_remote_endpoint(&rpc) {
        eprintln!(
            "Warning: RPC endpoint {rpc} uses plaintext HTTP on a non-loopback host. \
             A compromised or spoofed endpoint could alter prepared transactions \
             before signing. Prefer HTTPS or a loopback/tunneled endpoint."
        );
    }
    let sender_normalized = resolve_sender(from)?;
    let wallet = load_wallet_for(&sender_normalized, password)?;
    let (gas_limit, gas_price) = resolve_transaction_gas(gas_limit, gas_price);
    let client = RpcClient::new(&rpc);
    check_node_connection(&client, &rpc).await?;
    let sender_tagged = get_sender_for_tx(&wallet, &sender_normalized)?;
    Ok((ResolvedTx { sender_normalized, sender_tagged, wallet, gas_limit, gas_price }, client))
}

#[allow(clippy::too_many_arguments)]
pub async fn submit_entry(
    tx: &ResolvedTx,
    client: &RpcClient,
    package: &str,
    module: &str,
    function: &str,
    type_args: Vec<String>,
    args: Vec<Vec<u8>>,
    objects: Vec<EntryObject>,
) -> Result<()> {
    let mut object_inputs = Vec::with_capacity(objects.len());
    for entry in &objects {
        let normalized = normalize_addr(&entry.id)?;
        let expected = if entry.owner_check { Some(tx.sender_normalized.as_str()) } else { None };
        let mut input = object_input_from_object_id(client, &normalized, expected).await?;
        input.mutable = entry.mutable;
        object_inputs.push(input);
    }

    let prepared = client
        .build_call_function(BuildCallFunctionRequest {
            sender: tx.sender_tagged.clone(),
            package: package.to_string(),
            module: module.to_string(),
            function: function.to_string(),
            type_args,
            args,
            object_inputs: Some(object_inputs),
            gas_limit: tx.gas_limit,
            gas_price: tx.gas_price,
            execute_immediate: Some(true),
        })
        .await
        .context("Failed to build call function transaction")?;

    if let Some(inputs) = &prepared.object_inputs {
        for input in inputs {
            eprintln!("  Object input: {}", input.object_ref.object_id);
        }
    }
    eprintln!("  Gas Limit: {}", prepared.gas_limit);
    eprintln!("  Gas Price: {} Mist/gas", prepared.gas_price);

    let status = sign_and_call_function(client, &tx.wallet, prepared)
        .await
        .context("Failed to submit transaction")?;
    print_transaction_status("  ", &status);
    if !status.success {
        anyhow::bail!(
            "Transaction failed (status: {}, hash: {}). Preview did not commit; retry with --gas-limit higher or check node logs for the Move abort code.",
            status.status,
            status.hash
        );
    }
    Ok(())
}

/// Wait for a submitted transaction to commit when the node only previewed
/// or submitted it, printing the final status. Shared by every client_cli
/// command that submits then finalizes a transaction.
pub async fn wait_for_commit_if_needed(
    client: &RpcClient,
    status: &kanari_rpc_api::TransactionStatus,
    label: &str,
) -> Result<()> {
    wait_for_commit_with_timeout(client, status, label, std::time::Duration::from_secs(20)).await?;
    Ok(())
}

/// Like [`wait_for_commit_if_needed`] but with a caller-chosen timeout and
/// returning the final status (the input status unchanged when no wait was
/// needed), for long-running maintenance flows such as consolidation
/// batches on slow nodes.
pub async fn wait_for_commit_with_timeout(
    client: &RpcClient,
    status: &kanari_rpc_api::TransactionStatus,
    label: &str,
    timeout: std::time::Duration,
) -> Result<kanari_rpc_api::TransactionStatus> {
    if should_wait_for_commit(status.success, status.previewed, status.submitted, status.committed)
    {
        let committed = wait_for_transaction_commit(
            client,
            &status.hash,
            timeout,
            std::time::Duration::from_millis(400),
        )
        .await
        .with_context(|| format!("{label} transaction did not commit in time"))?;
        print_transaction_status(&format!("  {label} Final: "), &committed);
        Ok(committed)
    } else {
        Ok(status.clone())
    }
}

pub fn bcs_addr(addr_normalized: &str) -> Result<Vec<u8>> {
    bcs::to_bytes(
        &move_core_types::account_address::AccountAddress::from_hex_literal(addr_normalized)
            .map_err(|e| anyhow::anyhow!("Invalid address {}: {:?}", addr_normalized, e))?,
    )
    .context("Failed to BCS-encode address")
}

pub fn bcs_u64(v: u64) -> Result<Vec<u8>> {
    bcs::to_bytes(&v).context("Failed to BCS-encode u64")
}

pub fn bcs_bool(v: bool) -> Result<Vec<u8>> {
    bcs::to_bytes(&v).context("Failed to BCS-encode bool")
}

pub fn bcs_string(s: &str) -> Result<Vec<u8>> {
    bcs::to_bytes(&s.as_bytes().to_vec()).context("Failed to BCS-encode string")
}

/// True when `endpoint` is plaintext HTTP to a non-loopback host (the
/// signing flows would send prepared transactions to it unsigned-response
/// blind). Loopback and HTTPS endpoints are not flagged.
pub(crate) fn is_plaintext_remote_endpoint(endpoint: &str) -> bool {
    let Ok(url) = reqwest::Url::parse(endpoint) else {
        // Unknown/garbage URL: warn rather than silently assuming it is local.
        return true;
    };
    if url.scheme() != "http" {
        return false;
    }
    let host = url.host_str().unwrap_or_default();
    let host = host.strip_prefix('[').and_then(|h| h.strip_suffix(']')).unwrap_or(host);
    if host.eq_ignore_ascii_case("localhost") {
        return false;
    }
    !host
        .parse::<std::net::IpAddr>()
        .map(|ip| match ip {
            std::net::IpAddr::V4(v4) => v4.is_loopback(),
            std::net::IpAddr::V6(v6) => {
                v6.is_loopback() || v6.to_ipv4_mapped().is_some_and(|v4| v4.is_loopback())
            }
        })
        .unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use super::is_plaintext_remote_endpoint;

    #[test]
    fn plaintext_remote_detection() {
        // Loopback / HTTPS are fine.
        assert!(!is_plaintext_remote_endpoint("http://127.0.0.1:6767"));
        assert!(!is_plaintext_remote_endpoint("http://127.0.0.2:6767"));
        assert!(!is_plaintext_remote_endpoint("http://localhost:6767"));
        assert!(!is_plaintext_remote_endpoint("http://[::1]:6767"));
        assert!(!is_plaintext_remote_endpoint("https://node.example.com:443"));
        // Plaintext to a LAN/remote host is flagged.
        assert!(is_plaintext_remote_endpoint("http://192.168.1.100:19001"));
        assert!(is_plaintext_remote_endpoint("http://node.example.com:6767"));
        assert!(is_plaintext_remote_endpoint("http://0.0.0.0:6767"));
    }
}
