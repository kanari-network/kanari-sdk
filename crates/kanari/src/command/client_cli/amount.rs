// Copyright (c) KanariNetwork, Inc.
// SPDX-License-Identifier: Apache-2.0

use anyhow::{Context, Result};
use kanari_rpc_client::RpcClient;

pub(super) async fn parse_human_amount(
    client: &RpcClient,
    owner_normalized: &str,
    coin_type: &str,
    raw: &str,
) -> Result<u64> {
    let trimmed = raw.trim();
    if trimmed.starts_with("mist:") {
        return parse_amount_with_decimals(trimmed, 0, coin_type);
    }

    let decimals = coin_decimals(client, owner_normalized, coin_type).await?;
    parse_amount_with_decimals(trimmed, decimals, coin_type)
}

fn parse_amount_with_decimals(raw: &str, decimals: u8, coin_type: &str) -> Result<u64> {
    let trimmed = raw.trim();
    if let Some(raw_units) = trimmed.strip_prefix("mist:") {
        return raw_units
            .parse::<u64>()
            .with_context(|| format!("Invalid mist amount '{trimmed}'; use mist:<integer>"));
    }

    let label = coin_type.rsplit("::").next().filter(|s| !s.is_empty()).unwrap_or("token");
    kanari_types::decimal::parse_decimal(trimmed, u32::from(decimals), label)
        .with_context(|| format!("Invalid amount for {coin_type}"))
}

async fn coin_decimals(client: &RpcClient, owner_normalized: &str, coin_type: &str) -> Result<u8> {
    let want = kanari_types::coin::CoinModule::normalize_token_type(coin_type.trim());
    let want_inner =
        want.split_once('<').and_then(|(_, rest)| rest.strip_suffix('>')).unwrap_or(&want);
    if let Some(decimals) = kanari_types::coin::CoinModule::settlement_token_decimals(want_inner) {
        return Ok(decimals);
    }

    let value = client
        .get_owner_balances(owner_normalized)
        .await
        .context("Failed to fetch owner balances for token decimals")?;
    let balances =
        value.get("balances").and_then(|b| b.as_array()).context("Malformed balances response")?;
    for entry in balances {
        let entry_type = entry.get("token_type").and_then(|t| t.as_str()).unwrap_or("");
        let have = kanari_types::coin::CoinModule::normalize_token_type(entry_type);
        let entry_inner =
            have.split_once('<').and_then(|(_, rest)| rest.strip_suffix('>')).unwrap_or(&have);
        if (have == want || entry_inner == want)
            && let Some(decimals) = entry.get("decimals").and_then(|d| d.as_u64())
        {
            return u8::try_from(decimals)
                .context("Token decimals from owner balances exceed the supported range");
        }
    }

    anyhow::bail!(
        "No balance metadata for {} on {}; decimals unknown. Use mist:<integer> for raw base units",
        coin_type,
        owner_normalized
    )
}

#[cfg(test)]
mod tests {
    use super::parse_amount_with_decimals;

    #[test]
    fn parses_human_token_amount_using_shared_decimal_codec() {
        assert_eq!(parse_amount_with_decimals("1.234567", 6, "0x2::usd::USD").unwrap(), 1_234_567);
        assert_eq!(parse_amount_with_decimals(".5", 6, "0x2::usd::USD").unwrap(), 500_000);
    }

    #[test]
    fn keeps_explicit_raw_base_unit_amounts() {
        assert_eq!(
            parse_amount_with_decimals("mist:1234567", 6, "0x2::usd::USD").unwrap(),
            1_234_567
        );
    }

    #[test]
    fn rejects_amounts_with_excess_fraction_digits() {
        assert!(parse_amount_with_decimals("1.0000001", 6, "0x2::usd::USD").is_err());
    }
}
