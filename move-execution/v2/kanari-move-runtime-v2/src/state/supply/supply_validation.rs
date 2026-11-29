// Copyright (c) KanariNetwork, Inc.
// SPDX-License-Identifier: Apache-2.0

//! Supply invariant validation derived from canonical objects.

use super::*;

impl StateManager {
    fn tracked_fungible_token_types(&self) -> Result<BTreeSet<String>> {
        let mut token_types = self
            .compute_wallet_supply_index()?
            .keys()
            .map(|token_type| CoinModule::normalize_token_type(token_type))
            .collect::<BTreeSet<_>>();
        token_types.insert(GAS_COIN.to_string());

        // Locked token types come from the canonical inventory, which decodes
        // embedded `Coin<T>`/`Balance<T>` bytes from holder objects. The stored
        // object-locked coin key is dropped at startup and never read.
        let inventory = self.compute_object_supply_inventory()?;
        token_types.extend(inventory.locked.keys().cloned());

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
            "{} supply overcount: token_type={} total_supply={} accounted_supply={} wallet_visible_supply={} object_locked_supply={}",
            label,
            token_type,
            total_supply,
            accounted_supply,
            wallet_visible_supply,
            object_locked_supply
        );
        Ok(())
    }

    /// Validate that no tokens are lost: total_supply == wallet_visible + object_locked
    /// for every known fungible token. Stricter than bounds-only validation and
    /// intended for checkpoint boundaries.
    pub fn validate_no_lost_tokens(&self) -> Result<()> {
        self.validate_supply_invariants_inner(true)
    }

    /// Enumerate all known fungible token types (tracked + canonical index keys).
    /// Prefer passing an already-computed canonical index when available.
    pub fn known_token_types(&self) -> Result<BTreeSet<String>> {
        let canonical_index = self.compute_wallet_supply_index()?;
        Ok(Self::known_token_types_from_index(
            &canonical_index,
            &self.tracked_fungible_token_types()?,
        ))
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
        self.validate_supply_invariants_inner(false)
    }

    fn validate_supply_invariants_inner(&self, strict_no_lost: bool) -> Result<()> {
        let canonical_index = self.compute_wallet_supply_index()?;
        let tracked = self.tracked_fungible_token_types()?;
        let token_types = Self::known_token_types_from_index(&canonical_index, &tracked);

        // Batch summaries perform one canonical object pass for every token.
        // Calling `token_supply_summary` per token repeated that pass and made
        // checkpoint validation O(tokens * objects). The returned numbers are
        // identical, so every bound/index/no-lost comparison below is unchanged.
        let summaries =
            self.token_supply_summaries(&token_types.into_iter().collect::<Vec<_>>())?;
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
