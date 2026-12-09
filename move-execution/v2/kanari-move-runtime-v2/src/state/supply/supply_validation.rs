// Copyright (c) KanariNetwork, Inc.
// SPDX-License-Identifier: Apache-2.0

//! Supply invariant validation derived from canonical objects.

use super::{
    Arc, BTreeMap, BTreeSet, CoinModule, GAS_COIN, KanariUnwrapExt, ObjectSupplyInventory, Result,
    StateManager, ensure,
};

impl StateManager {
    fn tracked_fungible_token_types_from_inventory(
        &self,
        inventory: &ObjectSupplyInventory,
    ) -> Result<BTreeSet<String>> {
        let mut token_types = inventory
            .visible
            .keys()
            .map(|token_type| CoinModule::normalize_token_type(token_type))
            .collect::<BTreeSet<_>>();
        token_types.insert(GAS_COIN.to_string());
        token_types.extend(inventory.locked.keys().cloned());
        // A cap with no coins is still an auditable token type: strict
        // validation must check that its issued supply is zero rather than
        // silently ignoring it.
        token_types.extend(inventory.issued.keys().cloned());
        Ok(token_types)
    }

    fn validate_token_supply_bound(
        token_type: &str,
        total_supply: u64,
        wallet_visible_supply: u64,
        object_locked_supply: u64,
    ) -> Result<()> {
        let accounted_supply = wallet_visible_supply
            .checked_add(object_locked_supply)
            .require("Accounted token supply overflow")?;
        let label = if token_type == GAS_COIN { "native" } else { "fungible token" };
        ensure!(
            wallet_visible_supply <= total_supply && accounted_supply <= total_supply,
            "{label} supply overcount: token_type={token_type} total_supply={total_supply} accounted_supply={accounted_supply} wallet_visible_supply={wallet_visible_supply} object_locked_supply={object_locked_supply}"
        );
        Ok(())
    }

    /// Validate that no tokens are lost: `total_supply` == `wallet_visible` + `object_locked`
    /// for every known fungible token. Stricter than bounds-only validation and
    /// intended for checkpoint boundaries.
    ///
    /// This entry point always rescans canonical objects. Checkpoint execution
    /// uses [`Self::validate_no_lost_tokens_cached`] so a proven conservation
    /// batch can reuse the previously validated inventory.
    pub fn validate_no_lost_tokens(&self) -> Result<()> {
        let inventory = self.compute_object_supply_inventory()?;
        self.validate_supply_inventory(true, &inventory)
    }

    /// Strict checkpoint-boundary validation that reuses a previously validated
    /// object inventory when the caller proved that every intervening write
    /// conserved supply. A missing cache always forces a fresh canonical scan.
    pub fn validate_no_lost_tokens_cached(&mut self) -> Result<()> {
        if let Some(inventory) = self.supply_inventory_cache.as_ref().as_ref() {
            // Borrow the cached inventory: cloning tens of thousands of coin
            // balances on every checkpoint made the cache hit almost as slow
            // as the canonical scan it was meant to avoid.
            return self.validate_supply_inventory(true, inventory);
        }
        let inventory = self.compute_object_supply_inventory()?;
        self.set_object_supply_inventory_cache(inventory.clone());
        self.validate_supply_inventory(true, &inventory)
    }

    /// Unconditionally rescans canonical objects, enforces the strict no-lost
    /// invariant, and caches the validated inventory for a conservation-proof
    /// batch. Used at startup/funding boundaries that must never trust a cache.
    pub fn validate_no_lost_tokens_and_cache(&mut self) -> Result<()> {
        let inventory = self.compute_object_supply_inventory()?;
        self.validate_supply_inventory(true, &inventory)?;
        self.set_object_supply_inventory_cache(inventory);
        Ok(())
    }

    pub(crate) fn cached_object_supply_inventory(&self) -> Option<ObjectSupplyInventory> {
        (*self.supply_inventory_cache).clone()
    }

    pub(crate) fn set_object_supply_inventory_cache(&mut self, inventory: ObjectSupplyInventory) {
        self.supply_inventory_cache = Arc::new(Some(inventory));
    }

    /// Drop the validated inventory. Every ordinary object write calls this, so
    /// only an explicitly proven fast path can carry inventory state forward.
    pub(crate) fn invalidate_supply_inventory_cache(&mut self) {
        if self.supply_inventory_cache.is_some() {
            self.supply_inventory_cache = Arc::new(None);
        }
    }

    /// Enumerate all known fungible token types (tracked + canonical index keys).
    /// Prefer passing an already-computed canonical index when available.
    pub fn known_token_types(&self) -> Result<BTreeSet<String>> {
        let inventory = self.compute_object_supply_inventory()?;
        let tracked = self.tracked_fungible_token_types_from_inventory(&inventory)?;
        Ok(Self::known_token_types_from_index(&inventory.visible, &tracked))
    }

    fn known_token_types_from_index(
        canonical_index: &BTreeMap<String, u64>,
        tracked: &BTreeSet<String>,
    ) -> BTreeSet<String> {
        let mut token_types = tracked.clone();
        token_types.extend(
            canonical_index.keys().map(|token_type| CoinModule::normalize_token_type(token_type)),
        );
        token_types
    }

    /// Validate supply bounds for every known fungible token using canonical object
    /// state.
    pub fn validate_supply_invariants(&self) -> Result<()> {
        let inventory = self.compute_object_supply_inventory()?;
        self.validate_supply_inventory(false, &inventory)
    }

    fn validate_supply_inventory(
        &self,
        strict_no_lost: bool,
        inventory: &ObjectSupplyInventory,
    ) -> Result<()> {
        // One canonical object pass feeds the token list, the visible index
        // cross-check and every per-token summary. Re-reading the inventory for
        // each of those made strict checkpoint validation scan objects four
        // times; all compared numbers are still derived from the same objects.
        let canonical_index = &inventory.visible;
        let tracked = self.tracked_fungible_token_types_from_inventory(inventory)?;
        let token_types = Self::known_token_types_from_index(canonical_index, &tracked);

        let summaries = self.token_supply_summaries_from_inventory(
            &token_types.into_iter().collect::<Vec<_>>(),
            inventory,
        )?;
        for summary in summaries {
            let token_type = summary.token_type;
            Self::validate_token_supply_bound(
                &token_type,
                summary.total_supply,
                summary.wallet_visible_supply,
                summary.object_locked_supply,
            )?;

            let canonical_visible = canonical_index.get(&token_type).copied().unwrap_or(0);
            ensure!(
                canonical_visible == summary.wallet_visible_supply,
                "wallet supply inventory mismatch: token_type={} indexed={} derived={}",
                token_type,
                canonical_visible,
                summary.wallet_visible_supply
            );

            if strict_no_lost {
                let accounted = summary
                    .wallet_visible_supply
                    .checked_add(summary.object_locked_supply)
                    .require("Accounted token supply overflow")?;
                ensure!(
                    accounted == summary.total_supply,
                    "Lost tokens detected: token_type={} total_supply={} accounted={} wallet_visible={} object_locked={}",
                    token_type,
                    summary.total_supply,
                    accounted,
                    summary.wallet_visible_supply,
                    summary.object_locked_supply
                );
            }
        }

        Ok(())
    }

    /// Exposes the canonical supply bound check for property tests.
    pub fn validate_token_supply_bound_for_test(
        total: u64,
        wallet: u64,
        locked: u64,
    ) -> Result<()> {
        Self::validate_token_supply_bound("test", total, wallet, locked)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Differential test: the Rust bound check must accept exactly the rows
    /// generated by `scripts/GenerateVectors.lean`, including `u64::MAX`
    /// overflow cases.
    #[test]
    fn lean_vectors_match_rust() {
        let rows = include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/kanari-move-runtime-v2/testdata/token_bound_vectors.tsv"
        ));
        let mut checked = 0usize;
        for (index, line) in rows.lines().enumerate() {
            if line.trim().is_empty() {
                continue;
            }
            let columns: Vec<&str> = line.split('\t').collect();
            assert_eq!(columns.len(), 4, "malformed vector on line {}", index + 1);
            let total: u64 = columns[0].parse().unwrap();
            let wallet: u64 = columns[1].parse().unwrap();
            let locked: u64 = columns[2].parse().unwrap();
            let expected: u8 = columns[3].parse().unwrap();
            let actual =
                StateManager::validate_token_supply_bound_for_test(total, wallet, locked).is_ok();
            assert_eq!(
                u8::from(actual),
                expected,
                "Lean/Rust mismatch on line {} ({}, {}, {})",
                index + 1,
                total,
                wallet,
                locked
            );
            checked += 1;
        }
        assert_eq!(checked, 216, "unexpected vector count");
    }
}
