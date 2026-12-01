// Copyright (c) KanariNetwork, Inc.
// SPDX-License-Identifier: Apache-2.0

//! Derived index lists (owners, owned objects, collections).

use super::*;

impl StateManager {
    pub(crate) fn load_index_list(&self, key: &[u8]) -> Result<Vec<String>> {
        if let Some(cached) = self.index_cache.get(key) {
            return Ok(cached.iter().cloned().collect());
        }
        Ok(self.load_internal(key)?.unwrap_or_default())
    }

    /// Read an index as a set through the write buffer. Index mutators use this
    /// so repeated additions in one batch do not rebuild the whole list per tx.
    pub(crate) fn load_index_set_cached(&mut self, key: &[u8]) -> Result<&mut BTreeSet<String>> {
        if !self.index_cache.contains_key(key) {
            let ids: Vec<String> = self.load_internal(key)?.unwrap_or_default();
            self.index_cache.insert(key.to_vec(), ids.into_iter().collect());
        }
        Ok(self.index_cache.get_mut(key).expect("index cache entry was just ensured"))
    }

    /// Persist the cached set immediately, or mark it for one flush at the end
    /// of the current index batch.
    pub(crate) fn mark_index_dirty(&mut self, key: &[u8]) -> Result<()> {
        if self.index_batch_depth == 0 {
            self.dirty_indexes.remove(key);
            let ids = self
                .index_cache
                .get(key)
                .map(|set| set.iter().cloned().collect::<Vec<_>>())
                .unwrap_or_default();
            self.save_internal_without_index_invalidation(key, &ids)?;
        } else {
            self.dirty_indexes.insert(key.to_vec());
        }
        Ok(())
    }

    /// Buffer derived-index writes for one batch apply. Every object write still
    /// goes through the overlay immediately; only the derived lists are folded
    /// once per batch instead of once per transaction.
    pub fn begin_index_batch(&mut self) {
        self.index_batch_depth = self.index_batch_depth.saturating_add(1);
    }

    pub fn finish_index_batch(&mut self) -> Result<()> {
        ensure!(self.index_batch_depth > 0, "index batch is not active");
        self.index_batch_depth -= 1;
        if self.index_batch_depth == 0 {
            self.flush_index_updates()?;
        }
        Ok(())
    }

    pub(crate) fn flush_index_updates(&mut self) -> Result<()> {
        let dirty = std::mem::take(&mut self.dirty_indexes);
        for key in dirty {
            let Some(ids) = self.index_cache.get(&key) else {
                continue;
            };
            let ids = ids.iter().cloned().collect::<Vec<_>>();
            self.save_internal_without_index_invalidation(&key, &ids)?;
        }
        Ok(())
    }

    pub(crate) fn add_to_index_list(&mut self, key: &[u8], value: String) -> Result<()> {
        let changed = self.load_index_set_cached(key)?.insert(value);
        if changed {
            self.mark_index_dirty(key)?;
        }
        Ok(())
    }

    pub(crate) fn remove_from_index_list(&mut self, key: &[u8], value: &str) -> Result<()> {
        let changed = self.load_index_set_cached(key)?.remove(value);
        if changed {
            self.mark_index_dirty(key)?;
        }
        Ok(())
    }

    /// Retrieves all Collection IDs from the index
    pub fn try_get_all_collection_ids(&self) -> Result<Vec<String>> {
        self.load_index_list(b"nft_collection_index")
    }

    /// Retrieve all collection IDs from the index.
    pub fn get_all_collection_ids(&self) -> Vec<String> {
        self.try_get_all_collection_ids()
            .unwrap_or_else(|error| Self::log_index_read_error("nft_collection_index", error))
    }

    /// Retrieves NFT IDs for the specified collection from the index
    pub fn try_get_collection_nft_ids(&self, collection_id: &str) -> Result<Vec<String>> {
        self.load_index_list(&collection_members_key(collection_id))
    }

    /// Retrieve NFT IDs for the specified collection.
    pub fn get_collection_nft_ids(&self, collection_id: &str) -> Vec<String> {
        self.try_get_collection_nft_ids(collection_id).unwrap_or_else(|error| {
            Self::log_index_read_error(&format!("collection_members:{collection_id}"), error)
        })
    }

    pub(crate) fn log_index_read_error(index_name: &str, error: anyhow::Error) -> Vec<String> {
        log::error!("[StateManager] Failed to load index {index_name}: {error:#}");
        Vec::new()
    }
}
