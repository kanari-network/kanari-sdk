// Copyright (c) KanariNetwork, Inc.
// SPDX-License-Identifier: Apache-2.0

use crate::address::Address;
use anyhow::{Context, Result};
use move_core_types::{
    account_address::AccountAddress,
    identifier::Identifier,
    language_storage::{ModuleId, StructTag},
};
use serde::{Deserialize, Serialize};

/// Host-side mirror of the `value` embedded in a Move `Balance<T>` payload.
///
/// Balance is not a standalone store record; it lives inside `Coin<T>` or a
/// holder object and is decoded from that object's bytes.
#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct BalanceRecord {
    pub value: u64,
}

impl BalanceRecord {
    /// Create a new balance record
    pub fn new(value: u64) -> Self {
        Self { value }
    }

    /// Create a zero balance
    pub fn zero() -> Self {
        Self { value: 0 }
    }

    /// Check if balance is sufficient
    pub fn is_sufficient(&self, amount: u64) -> bool {
        self.value >= amount
    }

    /// Increase balance
    pub fn increase(&mut self, amount: u64) -> Result<()> {
        self.value =
            self.value.checked_add(amount).ok_or_else(|| anyhow::anyhow!("Balance overflow"))?;
        Ok(())
    }

    /// Decrease balance
    pub fn decrease(&mut self, amount: u64) -> Result<()> {
        if self.value < amount {
            anyhow::bail!("Insufficient balance");
        }
        self.value -= amount;
        Ok(())
    }

    /// Return current value
    pub fn value(&self) -> u64 {
        self.value
    }

    /// Transfer amount from this balance into `to`
    pub fn transfer(&mut self, to: &mut BalanceRecord, amount: u64) -> Result<()> {
        self.decrease(amount)?;
        to.increase(amount)?;
        Ok(())
    }

    /// Merge another balance into this one (consumes other), rejecting
    /// overflow instead of wrapping in release builds.
    pub fn merge(&mut self, other: BalanceRecord) -> Result<()> {
        self.increase(other.value)
    }

    /// Split off `amount` from this balance and return it as a new BalanceRecord
    pub fn split(&mut self, amount: u64) -> BalanceRecord {
        assert!(amount > 0, "zero amount");
        assert!(self.value >= amount, "insufficient balance");
        self.value -= amount;
        BalanceRecord::new(amount)
    }

    /// Consume the balance and return its numeric value
    pub fn destroy(self) -> u64 {
        self.value
    }
}

/// Balance module constants and utilities
pub struct BalanceModule;

impl BalanceModule {
    pub const BALANCE_MODULE: &'static str = "balance";
    /// Name of the Balance struct in Move
    pub const BALANCE_STRUCT: &'static str = "Balance";
    /// Name of the Supply struct in Move
    pub const SUPPLY_STRUCT: &'static str = "Supply";

    /// Whether a struct tag is the canonical `0x2::balance::Balance<T>`.
    #[must_use]
    pub fn is_balance_struct_tag(struct_tag: &StructTag) -> bool {
        struct_tag.address == Address::kanari_system_account_address()
            && struct_tag.module.as_str() == Self::BALANCE_MODULE
            && struct_tag.name.as_str() == Self::BALANCE_STRUCT
    }

    /// Whether a struct tag is the canonical `0x2::balance::Supply<T>`.
    #[must_use]
    pub fn is_supply_struct_tag(struct_tag: &StructTag) -> bool {
        struct_tag.address == Address::kanari_system_account_address()
            && struct_tag.module.as_str() == Self::BALANCE_MODULE
            && struct_tag.name.as_str() == Self::SUPPLY_STRUCT
    }

    /// Read a `Balance<T>` value from the tail of a blob.
    #[must_use]
    pub fn read_balance(data: &[u8]) -> Option<u64> {
        crate::layout::read_tail_u64(data)
    }

    /// Write a `Balance<T>` value to the tail of a blob.
    pub fn write_balance(data: &mut [u8], amount: u64) -> bool {
        crate::layout::write_tail_u64(data, amount)
    }

    /// Abort codes from `balance.move`.
    pub const ERR_INSUFFICIENT_BALANCE: u64 = 1;
    pub const ERR_OVERFLOW: u64 = 2;
    pub const ERR_ZERO_AMOUNT: u64 = 3;
    pub const ERR_INSUFFICIENT_SUPPLY: u64 = 4;

    /// Get the module ID for kanari_system::balance
    pub fn get_module_id() -> Result<ModuleId> {
        let address = AccountAddress::from_hex_literal(Address::KANARI_SYSTEM_ADDRESS)
            .context("Invalid system address")?;

        let module_name =
            Identifier::new(Self::BALANCE_MODULE).context("Invalid balance module name")?;

        Ok(ModuleId::new(address, module_name))
    }

    /// Get function names used in balance module
    pub fn function_names() -> BalanceFunctions {
        BalanceFunctions {
            zero: "zero",
            create: "create",
            value: "value",
            increase: "increase",
            decrease: "decrease",
            split: "split",
            merge: "merge",
            transfer: "transfer",
            has_sufficient: "has_sufficient",
            destroy: "destroy",
            new_supply: "new_supply",
            increase_supply: "increase_supply",
            destroy_supply_for_testing: "destroy_supply_for_testing",
            decrease_supply: "decrease_supply",
            supply_total: "supply_total",
        }
    }
}

/// Balance module function names
pub struct BalanceFunctions {
    pub zero: &'static str,
    pub create: &'static str,
    pub value: &'static str,
    pub increase: &'static str,
    pub decrease: &'static str,
    pub split: &'static str,
    pub merge: &'static str,
    pub transfer: &'static str,
    pub has_sufficient: &'static str,
    pub destroy: &'static str,
    pub new_supply: &'static str,
    pub increase_supply: &'static str,
    /// `#[test_only]` in `balance.move`.
    pub destroy_supply_for_testing: &'static str,
    pub decrease_supply: &'static str,
    pub supply_total: &'static str,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_balance_creation() {
        let balance = BalanceRecord::new(1000);
        assert_eq!(balance.value, 1000);
    }

    #[test]
    fn test_balance_operations() {
        let mut balance = BalanceRecord::new(1000);
        balance.increase(500).unwrap();
        assert_eq!(balance.value, 1500);

        balance.decrease(300).unwrap();
        assert_eq!(balance.value, 1200);
    }

    #[test]
    fn test_insufficient_balance() {
        let mut balance = BalanceRecord::new(100);
        let result = balance.decrease(200);
        assert!(result.is_err());
    }

    #[test]
    fn test_merge_rejects_overflow() {
        let mut balance = BalanceRecord::new(u64::MAX);
        let result = balance.merge(BalanceRecord::new(1));
        assert!(result.is_err(), "overflow must be an error, never a wrap");
        assert_eq!(balance.value, u64::MAX, "failed merge must not mutate");
    }
}
