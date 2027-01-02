// Copyright (c) KanariNetwork, Inc.
// SPDX-License-Identifier: Apache-2.0

//! Gas v3.2: preserves raw gas metering while billing only one fifth of the
//! metered units. This reduces monetary fees by 80% without changing execution
//! limits or resource accounting.

pub use super::gas_v1::{GasConfig, GasError, GasEstimate, GasMeter, GasOperation, TransactionGas};

pub const V3_2_PRICE_DISCOUNT: u64 = 5;
pub const GAS_FEE_UNIT_DIVISOR: u64 = 5;
pub const GAS_MODEL: &str = "v3.2";

pub fn effective_gas_price(requested: u64) -> u64 {
    if requested == 0 {
        return 0;
    }
    (requested / V3_2_PRICE_DISCOUNT).max(1)
}

pub fn billable_gas_units(gas_units: u64) -> u64 {
    gas_units / GAS_FEE_UNIT_DIVISOR + u64::from(!gas_units.is_multiple_of(GAS_FEE_UNIT_DIVISOR))
}

pub fn gas_price_is_valid(requested: u64) -> bool {
    requested > 0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn discounts_fee_units_and_rounds_nonzero_usage_up() {
        assert_eq!(billable_gas_units(213_725), 42_745);
        assert_eq!(billable_gas_units(6), 2);
        assert_eq!(billable_gas_units(1), 1);
        assert_eq!(billable_gas_units(0), 0);
    }

    #[test]
    fn keeps_existing_price_discount_and_nonzero_floor() {
        assert_eq!(effective_gas_price(100), 20);
        assert_eq!(effective_gas_price(1), 1);
        assert_eq!(effective_gas_price(0), 0);
        assert!(gas_price_is_valid(1));
        assert!(!gas_price_is_valid(0));
    }
}
