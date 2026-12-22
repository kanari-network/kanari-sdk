// Copyright (c) KanariNetwork, Inc.
// SPDX-License-Identifier: Apache-2.0

//! Per-token holder lookup derived directly from canonical coin objects.

use super::{AccountAddress, BTreeSet, CoinModule, Result, StateManager};

impl StateManager {
    /// Returns every address with a positive balance of `token_type`, and the
    /// balance itself.
    ///
    /// Holders are resolved from owned `Coin<T>`/`Balance<T>` objects on every
    /// call. There is no persisted holder index to invalidate or rebuild.
    pub fn token_holder_balances(
        &self,
        token_type: &str,
    ) -> Result<std::collections::BTreeMap<AccountAddress, u64>> {
        let normalized = CoinModule::normalize_token_type(token_type);
        let mut balances = std::collections::BTreeMap::new();
        for owner in self.owner_addresses()? {
            let balance = self.resolve_owner_token_balance(owner, &normalized)?;
            if balance > 0 {
                balances.insert(owner, balance);
            }
        }
        Ok(balances)
    }

    /// Returns every address with a positive balance of `token_type`.
    ///
    /// Holders are resolved from owned `Coin<T>`/`Balance<T>` objects on every
    /// call. There is no persisted holder index to invalidate or rebuild.
    pub fn token_holder_set(&self, token_type: &str) -> Result<BTreeSet<AccountAddress>> {
        Ok(self.token_holder_balances(token_type)?.into_keys().collect())
    }
}
