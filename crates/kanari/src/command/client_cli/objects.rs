// Copyright (c) KanariNetwork, Inc.
// SPDX-License-Identifier: Apache-2.0

use crate::command::common::{get_rpc_endpoint, resolve_sender};
use anyhow::{Context, Result};
use clap::Parser;
use kanari_rpc_api::{
    GetOwnedObjectsRequest, OwnedObjectsResponse, RpcRequest, RpcResponse, methods,
};

/// Format token type for display - shows full type string
fn format_token_type(type_name: &str) -> String {
    // Always show full token type for consistency
    type_name.to_string()
}

/// List objects owned by one owner
#[derive(Parser, Debug)]
pub struct Objects {
    /// Owner address to query (optional). If omitted, uses selected wallet in config.
    #[clap(long = "owner")]
    pub owner: Option<String>,

    /// Object type to filter by (optional)
    #[clap(long = "type")]
    pub object_type: Option<String>,

    /// RPC endpoint URL
    #[clap(long = "rpc")]
    pub rpc_endpoint: Option<String>,

    /// Show detailed information
    #[clap(long = "detailed", short = 'd')]
    pub detailed: bool,
}

impl Objects {
    pub async fn execute(&self) -> Result<()> {
        let rpc = get_rpc_endpoint(self.rpc_endpoint.clone());
        let owner_address = resolve_sender(self.owner.clone())?;

        eprintln!("Querying owner objects...");
        eprintln!("   Owner: {}", owner_address);
        if let Some(ref obj_type) = self.object_type {
            eprintln!("   Type filter: {}", obj_type);
        }
        eprintln!("   RPC: {}\n", rpc);

        let http_client = reqwest::Client::new();
        let mut objects = Vec::new();
        let mut cursor: Option<String> = None;
        loop {
            let request = GetOwnedObjectsRequest {
                owner: owner_address.clone(),
                object_type: self.object_type.clone(),
                limit: Some(1000),
                cursor: cursor.clone(),
            };

            let rpc_request = RpcRequest {
                jsonrpc: "2.0".to_string(),
                method: methods::GET_OWNED_OBJECTS.to_string(),
                params: serde_json::to_value(request).unwrap_or(serde_json::json!(null)),
                id: 1,
            };

            let response = http_client
                .post(&rpc)
                .json(&rpc_request)
                .send()
                .await
                .context("Failed to send RPC request")?;

            let rpc_response: RpcResponse =
                response.json().await.context("Failed to parse RPC response")?;

            if let Some(error) = rpc_response.error {
                anyhow::bail!("RPC error {}: {}", error.code, error.message);
            }
            let result = rpc_response.result.context("No result returned from RPC")?;
            let page: OwnedObjectsResponse =
                serde_json::from_value(result).context("Unexpected owned-objects response")?;
            objects.extend(page.objects);

            match page.next_cursor {
                Some(next) if cursor.as_deref() != Some(next.as_str()) => cursor = Some(next),
                // `None` is the end; a repeated cursor means a broken server and
                // must not spin forever.
                _ => break,
            }
        }

        if objects.is_empty() {
            eprintln!("No objects found.");
            return Ok(());
        }

        eprintln!("OWNED OBJECTS");
        eprintln!("------------------------------");

        for (i, obj) in objects.iter().enumerate() {
            eprintln!("Object #{}:", i + 1);
            eprintln!("  ID: {}", obj.id);
            eprintln!("  Owner: {}", obj.owner);
            eprintln!("  Type: {}", format_token_type(&obj.type_name));
            eprintln!("  Version: {}", obj.version);
            if self.detailed
                && let Some(digest) = &obj.digest
            {
                eprintln!("  Digest: {}", digest);
            }

            if self.detailed {
                let data = &obj.data;
                eprintln!("  Data ({} bytes):", data.len());
                // Display first 32 bytes and last 32 bytes if data is long
                if data.len() <= 64 {
                    let hex_data: Vec<String> = data.iter().map(|b| format!("{b:02x}")).collect();
                    eprintln!("    {}", hex_data.join(" "));
                } else {
                    let first_32: Vec<String> =
                        data.iter().take(32).map(|b| format!("{b:02x}")).collect();
                    let last_32: Vec<String> =
                        data.iter().rev().take(32).rev().map(|b| format!("{b:02x}")).collect();
                    eprintln!("    {} ... {}", first_32.join(" "), last_32.join(" "));
                    eprintln!("    ({} bytes total)", data.len());
                }
            }
            eprintln!();
        }

        eprintln!("Total: {} object(s)", objects.len());
        Ok(())
    }
}
