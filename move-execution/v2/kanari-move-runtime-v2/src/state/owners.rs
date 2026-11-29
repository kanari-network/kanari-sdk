// Copyright (c) KanariNetwork, Inc.
// SPDX-License-Identifier: Apache-2.0

//! Owner lookups. Per-address metadata records are gone: an address is an
//! owner because it owns objects, and `owner_index` is only a derived cache of
//! those object owners.

use super::*;

impl StateManager {
    pub(crate) fn add_many_to_index_list<I>(&mut self, key: &[u8], values: I) -> Result<()>
    where
        I: IntoIterator<Item = String>,
    {
        let mut values = values.into_iter().peekable();
        if values.peek().is_none() {
            return Ok(());
        }

        let existing = self.load_index_list(key)?;
        let mut index: BTreeSet<String> = existing.into_iter().collect();
        let mut changed = false;

        for value in values {
            changed |= index.insert(value);
        }

        if changed {
            let sorted = index.into_iter().collect::<Vec<_>>();
            self.save_index_list(key, &sorted)?;
        }

        Ok(())
    }

    /// Get all addresses that own at least one object.
    pub fn owner_addresses(&self) -> Result<Vec<AccountAddress>> {
        let ids = self.load_owner_index_ids()?;
        ids.into_iter()
            .map(|id| {
                AccountAddress::from_hex_literal(&id)
                    .with_context(|| format!("Owner index contains invalid address {id}"))
            })
            .collect()
    }

    pub(crate) fn load_owner_index_ids(&self) -> Result<Vec<String>> {
        self.load_index_list(OWNER_INDEX_KEY)
    }
}
