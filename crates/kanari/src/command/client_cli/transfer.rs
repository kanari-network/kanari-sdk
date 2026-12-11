// Copyright (c) KanariNetwork, Inc.
// SPDX-License-Identifier: Apache-2.0

use crate::command::common::{
    check_node_connection, get_rpc_endpoint, get_sender_for_tx, load_wallet_for,
    native_transfer_policy_hint, normalize_addr, resolve_sender, resolve_transaction_gas,
};
use crate::command::rpc_helpers::{
    should_wait_for_commit, sign_and_call_function, sign_object_transfer_request,
    wait_for_transaction_commit,
};
use crate::command::tx_output::print_transaction_status;
use anyhow::{Context, Result};
use clap::Parser;
use kanari_rpc_api::{BuildNativeCoinConsolidationRequest, BuildNativeTransferRequest};
use kanari_rpc_client::RpcClient;
use std::time::Duration;

#[derive(Parser, Debug)]
pub struct Transfer {
    #[arg(short, long)]
    pub from: Option<String>,
    #[arg(short, long)]
    pub to: String,
    #[arg(short, long)]
    /// Amount in Kanari (exact decimal, e.g. "12.5")
    pub amount: String,
    /// Wallet password. If omitted, KANARI_WALLET_PASSWORD or the interactive prompt is used.
    #[arg(short, long)]
    pub password: Option<String>,
    #[clap(long = "rpc")]
    pub rpc_endpoint: Option<String>,
}

impl Transfer {
    pub async fn execute(&self) -> Result<()> {
        let rpc = get_rpc_endpoint(self.rpc_endpoint.clone());
        let from_addr = resolve_sender(self.from.clone())?;
        let to_addr = normalize_addr(&self.to)?;
        let wallet = load_wallet_for(&from_addr, self.password.clone())?;
        let (gas_limit, gas_price) = resolve_transaction_gas(None, None);

        eprintln!("Transferring Kanari tokens...");
        eprintln!("  From: {}", from_addr);
        eprintln!("  To: {}", to_addr);
        eprintln!("  Amount: {} KANARI", self.amount);

        let amount_mist = kanari_types::gas_coin::GasModule::parse_kanari_to_mist(&self.amount)
            .with_context(|| format!("Invalid --amount {:?}", self.amount))?;
        eprintln!("  Amount (Mist): {}", amount_mist);

        let client = RpcClient::new(&rpc);
        check_node_connection(&client, &rpc).await?;

        let sender_tagged = get_sender_for_tx(&wallet, &from_addr)?;
        // Preview against the current object state before gossiping so
        // Move argument/object failures are returned to the user instead
        // of being committed as a failed transaction with unchanged balances.
        let build_request = BuildNativeTransferRequest {
            sender: sender_tagged.clone(),
            recipient: to_addr.clone(),
            amount: amount_mist,
            gas_limit,
            gas_price,
            excluded_object_ids: Vec::new(),
            execute_immediate: Some(true),
        };
        let prepared = match client.build_native_transfer(build_request).await {
            Ok(prepared) => prepared,
            Err(build_err) => {
                // No single coin covers amount (+gas): fall back to the
                // consolidation builder with a recipient, which joins the
                // selected coins and pays in ONE transaction
                // (`pay::join_vec_and_pay`) instead of failing or requiring
                // a separate consolidation transaction first.
                eprintln!(
                    "  Single-coin transfer unavailable ({build_err:#}); trying atomic join+pay..."
                );
                let join_prepared = client
                    .build_native_coin_consolidation(BuildNativeCoinConsolidationRequest {
                        sender: sender_tagged.clone(),
                        required_amount: amount_mist,
                        token_type: None,
                        recipient: Some(to_addr.clone()),
                        amount: Some(amount_mist),
                        excluded_object_ids: Vec::new(),
                        gas_limit,
                        gas_price,
                        execute_immediate: Some(true),
                    })
                    .await
                    .map_err(|join_err| {
                        let policy_suffix = native_transfer_policy_hint(&build_err)
                            .map(|summary| format!(" Policy: {}.", summary))
                            .unwrap_or_default();
                        anyhow::anyhow!(
                            "Failed to build native transfer transaction for sender {}: {:#}{} Join+pay also failed: {:#}",
                            from_addr,
                            build_err,
                            policy_suffix,
                            join_err
                        )
                    })?;
                eprintln!("  Gas Limit: {}", join_prepared.gas_limit);
                eprintln!("  Gas Price: {} Mist/gas", join_prepared.gas_price);
                let status = sign_and_call_function(&client, &wallet, join_prepared)
                    .await
                    .context("Failed to submit join+pay transaction")?;
                finish_transfer(&client, &status).await?;
                return Ok(());
            }
        };

        eprintln!("  Using coin object: {}", prepared.coin_object_id);
        if let Some(gas_payment) = &prepared.gas_payment
            && let Some(gas_object) = gas_payment.payment_objects.first()
        {
            eprintln!("  Gas payment object: {}", gas_object.object_id);
        }
        eprintln!("  Gas Limit: {}", prepared.gas_limit);
        eprintln!("  Gas Price: {} Mist/gas", prepared.gas_price);

        let signed = sign_object_transfer_request(prepared, &wallet)?;
        eprintln!("  Transaction signed");
        eprintln!("  Submitting transaction to node...");

        let status =
            client.submit_object_transfer(signed).await.context("Failed to submit transaction")?;
        finish_transfer(&client, &status).await
    }
}

/// Print the submit status, fail on preview failure, and wait for commit when
/// the node only previewed/submitted the transaction. Shared by the
/// single-coin and join+pay paths above.
async fn finish_transfer(
    client: &RpcClient,
    status: &kanari_rpc_api::TransactionStatus,
) -> Result<()> {
    print_transaction_status("  ", status);
    if !status.success {
        anyhow::bail!("Transfer preview failed (status: {})", status.status);
    }
    if should_wait_for_commit(status.success, status.previewed, status.submitted, status.committed)
    {
        eprintln!("  Waiting for transaction commit...");
        let committed = wait_for_transaction_commit(
            client,
            &status.hash,
            Duration::from_secs(20),
            Duration::from_millis(400),
        )
        .await?;
        print_transaction_status("  Final: ", &committed);
        if !committed.success {
            anyhow::bail!(
                "Transfer was committed but execution failed (status: {})",
                committed.status
            );
        }
    }
    Ok(())
}
