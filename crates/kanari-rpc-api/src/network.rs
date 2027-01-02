// Copyright (c) KanariNetwork, Inc.
// SPDX-License-Identifier: Apache-2.0

//! System health and network status types.

use serde::{Deserialize, Serialize};

/// Health check response
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HealthStatus {
    pub status: String,
    pub version: String,
    pub uptime_seconds: u64,
    pub sync_status: String,
    pub network: String,
    pub supply_invariants_ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub supply_invariant_error: Option<String>,
    pub fail_fast_enabled: bool,
    pub strict_persistence_required: bool,
    pub strict_checkpoint_roots: bool,
    pub persistent_storage_available: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NetworkAuthorityStatus {
    pub authority_id: String,
    pub local: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NetworkStatus {
    pub local_authority_id: String,
    pub authority_count: usize,
    pub authorities: Vec<NetworkAuthorityStatus>,
}

/// Gas model and pricing info.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GasInfoResponse {
    pub model: String,
    pub requested_gas_price: u64,
    pub effective_gas_price: u64,
    /// Raw gas units are divided by this value (rounding up) for fee billing.
    #[serde(default = "default_gas_fee_unit_divisor")]
    pub gas_fee_unit_divisor: u64,
    pub minimum_gas_price: u64,
    pub gas_limit: u64,
    pub storage_price_per_byte: u64,
    pub storage_rebate_rate: u8,
}

fn default_gas_fee_unit_divisor() -> u64 {
    1
}

#[cfg(test)]
mod tests {
    use super::GasInfoResponse;

    #[test]
    fn older_gas_info_responses_default_to_no_fee_unit_discount() {
        let response: GasInfoResponse = serde_json::from_value(serde_json::json!({
            "model": "v3.1",
            "requested_gas_price": 1,
            "effective_gas_price": 1,
            "minimum_gas_price": 1,
            "gas_limit": 100_000,
            "storage_price_per_byte": 1,
            "storage_rebate_rate": 99
        }))
        .unwrap();

        assert_eq!(response.gas_fee_unit_divisor, 1);
    }
}
