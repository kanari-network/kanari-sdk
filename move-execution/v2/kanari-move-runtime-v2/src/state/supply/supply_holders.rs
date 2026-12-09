// Copyright (c) KanariNetwork, Inc.
// SPDX-License-Identifier: Apache-2.0

//! Per-token holder lookup derived directly from canonical coin objects.

use super::{AccountAddress, BTreeSet, CoinModule, Result, StateManager};

impl StateManager {
    /// Returns every address with a positive balance of `token_type`.
    ///
    /// Holders are resolved from owned `Coin<T>`/`Balance<T>` objects on every
    /// call. There is no persisted holder index to invalidate or rebuild.
    pub fn token_holder_set(&self, token_type: &str) -> Result<BTreeSet<AccountAddress>> {
        let normalized = CoinModule::normalize_token_type(token_type);
        let mut holders = BTreeSet::new();
        for owner in self.owner_addresses()? {
            if self.resolve_owner_token_balance(owner, &normalized)? > 0 {
                holders.insert(owner);
            }
        }
        Ok(holders)
    }
}
