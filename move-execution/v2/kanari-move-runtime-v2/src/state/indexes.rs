// Copyright (c) KanariNetwork, Inc.
// SPDX-License-Identifier: Apache-2.0

//! Derived index lists (owners, owned objects, collections).

use super::*;

impl StateManager {
    pub(crate) fn load_index_list(&self, key: &[u8]) -> Result<Vec<String>> {
        Ok(self.load_internal(key)?.unwrap_or_default())
    }

    pub(crate) fn save_index_list(&mut self, key: &[u8], ids: &[String]) -> Result<()> {
        self.save_internal(key, ids)
    }

    pub(crate) fn add_to_index_list(&mut self, key: &[u8], value: String) -> Result<()> {
        let mut index = self.load_index_list(key)?;
        let Err(pos) = index.binary_search(&value) else {
            return Ok(());
        };

        index.insert(pos, value);
        self.save_index_list(key, &index)?;
        Ok(())
    }

    pub(crate) fn remove_from_index_list(&mut self, key: &[u8], value: &str) -> Result<()> {
        let mut index = self.load_index_list(key)?;
        let Ok(pos) = index.binary_search_by(|entry| entry.as_str().cmp(value)) else {
            return Ok(());
        };

        index.remove(pos);
        self.save_index_list(key, &index)?;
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
