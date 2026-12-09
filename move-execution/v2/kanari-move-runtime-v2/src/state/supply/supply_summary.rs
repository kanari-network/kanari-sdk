// Copyright (c) KanariNetwork, Inc.
// SPDX-License-Identifier: Apache-2.0

//! Per-token supply summaries (total, visible, locked, accounted). All values
//! are derived from canonical `Coin<T>`/`TreasuryCap<T>` objects; a strict
//! no-lost check rejects any remainder instead of reporting it as a usable
//! balance.

use super::{
    CoinModule, KanariUnwrapExt, ObjectSupplyInventory, Result, StateManager, TokenSupplySummary,
};

impl StateManager {
    /// Get the object-derived total, visible, locked, and accounted supply for a token.
    pub fn token_supply_summary(&self, token_type: &str) -> Result<TokenSupplySummary> {
        let token_type = CoinModule::normalize_token_type(token_type);
        let inventory = self.compute_object_supply_inventory()?;
        self.summary_from_inventory(&token_type, &inventory)
    }

    /// Batch version of [`Self::token_supply_summary`] that performs ONE
    /// canonical object pass for all requested tokens. Numbers are identical
    /// to calling `token_supply_summary` per token: both read the same
    /// object-derived inventory and the same `TreasuryCap<T>` supply.
    pub fn token_supply_summaries(
        &self,
        token_types: &[String],
    ) -> Result<Vec<TokenSupplySummary>> {
        let inventory = self.compute_object_supply_inventory()?;
        self.token_supply_summaries_from_inventory(token_types, &inventory)
    }

    /// Summarize tokens from an inventory the caller already computed. Used by
    /// strict validation so it does not repeat the canonical object scan.
    pub(crate) fn token_supply_summaries_from_inventory(
        &self,
        token_types: &[String],
        inventory: &ObjectSupplyInventory,
    ) -> Result<Vec<TokenSupplySummary>> {
        token_types
            .iter()
            .map(|token_type| {
                let token_type = CoinModule::normalize_token_type(token_type);
                self.summary_from_inventory(&token_type, inventory)
            })
            .collect()
    }

    fn summary_from_inventory(
        &self,
        token_type: &str,
        inventory: &ObjectSupplyInventory,
    ) -> Result<TokenSupplySummary> {
        // `issued` came from the same canonical object pass as `visible`/`locked`.
        // Calling `issued_supply_for_token()` here would rescan every object for
        // each token, which is the redundant pass Sui's accumulator avoids.
        let total_supply = inventory.issued.get(token_type).copied().unwrap_or(0);
        let wallet_visible_supply = inventory.visible.get(token_type).copied().unwrap_or(0);
        let object_locked_supply = inventory.locked.get(token_type).copied().unwrap_or(0);
        let accounted_supply = wallet_visible_supply
            .checked_add(object_locked_supply)
            .require("Accounted token supply overflow")?;

        Ok(TokenSupplySummary {
            token_type: token_type.to_string(),
            total_supply,
            wallet_visible_supply,
            object_locked_supply,
            accounted_supply,
        })
    }
}
