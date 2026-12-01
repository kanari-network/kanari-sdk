// Copyright (c) KanariNetwork, Inc.
// SPDX-License-Identifier: Apache-2.0

//! USD stablecoin (`0x2::usd::USD`) constants and exact decimal helpers.
//!
//! The coin has 6 decimals (USDC-style). All string <-> base-unit conversion
//! uses pure integer string math — never float — mirroring
//! [`crate::gas_coin::GasModule`] for KANARI.

use crate::address::Address;
use anyhow::Result;

/// USD stablecoin module constants and utilities.
pub struct UsdModule;

pub const USD_COIN: &str = "0x2::usd::USD";

impl UsdModule {
    pub const USD_MODULE: &'static str = "usd";
    pub const USD_STRUCT: &'static str = "USD";

    /// Base units per whole USD (10^6).
    pub const UNITS_PER_USD: u64 = 1_000_000;

    /// USD decimals.
    pub const USD_DECIMALS: u32 = 6;

    /// Fully qualified Move module path for `0x2::usd`.
    pub fn module_path() -> String {
        format!("{}::{}", Address::KANARI_SYSTEM_ADDRESS, Self::USD_MODULE)
    }

    /// Fully qualified `transfer_amount` entry point used by the faucet.
    pub fn transfer_entry() -> (String, String) {
        (Self::module_path(), Self::function_names().transfer_amount.to_string())
    }

    /// Get function names used in `usd.move`.
    pub fn function_names() -> UsdFunctions {
        UsdFunctions {
            mint: "mint",
            transfer_amount: "transfer_amount",
            burn_amount: "burn_amount",
            units_per_usd: "units_per_usd",
        }
    }

    /// Parse a decimal USD amount (`"12.5"`) into exact base units.
    pub fn parse_usd_to_units(s: &str) -> Result<u64> {
        crate::decimal::parse_decimal(s, Self::USD_DECIMALS, "USD")
    }

    /// Format base units into exact USD (`2500000` -> `"2.5"`), trimming
    /// trailing zeros.
    pub fn format_units_to_usd(units: u64) -> String {
        crate::decimal::format_decimal(units, Self::USD_DECIMALS)
    }

    /// Human display (`1500000` -> `"1.5 USD"`).
    pub fn format_units(units: u64) -> String {
        format!("{} USD", Self::format_units_to_usd(units))
    }
}

/// USD module function names (all four public functions of `usd.move`).
pub struct UsdFunctions {
    pub mint: &'static str,
    pub transfer_amount: &'static str,
    pub burn_amount: &'static str,
    pub units_per_usd: &'static str,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn usd_function_names_match_move_module() {
        let fns = UsdModule::function_names();
        assert_eq!(fns.mint, "mint");
        assert_eq!(fns.transfer_amount, "transfer_amount");
        assert_eq!(fns.burn_amount, "burn_amount");
        assert_eq!(fns.units_per_usd, "units_per_usd");
        assert_eq!(
            UsdModule::transfer_entry(),
            ("0x2::usd".to_string(), "transfer_amount".to_string())
        );
    }

    #[test]
    fn usd_constants_match_move_module() {
        assert_eq!(UsdModule::UNITS_PER_USD, 1_000_000);
        assert_eq!(UsdModule::USD_DECIMALS, 6);
        assert_eq!(USD_COIN, "0x2::usd::USD");
    }

    #[test]
    fn usd_parsing_is_exact() {
        assert_eq!(UsdModule::parse_usd_to_units("0").unwrap(), 0);
        assert_eq!(UsdModule::parse_usd_to_units("1").unwrap(), 1_000_000);
        assert_eq!(UsdModule::parse_usd_to_units("10.5").unwrap(), 10_500_000);
        assert_eq!(UsdModule::parse_usd_to_units("0.000001").unwrap(), 1);
        assert_eq!(UsdModule::parse_usd_to_units("100").unwrap(), 100_000_000);
        assert!(UsdModule::parse_usd_to_units("").is_err());
        assert!(UsdModule::parse_usd_to_units("-1").is_err());
        assert!(UsdModule::parse_usd_to_units("1.0000001").is_err());
        assert!(UsdModule::parse_usd_to_units("abc").is_err());
    }

    #[test]
    fn usd_formatting_is_exact_and_trimmed() {
        assert_eq!(UsdModule::format_units_to_usd(0), "0");
        assert_eq!(UsdModule::format_units_to_usd(1), "0.000001");
        assert_eq!(UsdModule::format_units_to_usd(1_000_000), "1");
        assert_eq!(UsdModule::format_units_to_usd(2_500_000), "2.5");
        assert_eq!(UsdModule::format_units(1_500_000), "1.5 USD");
    }
}
