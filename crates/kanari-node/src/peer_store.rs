// Copyright (c) KanariNetwork, Inc.
// SPDX-License-Identifier: Apache-2.0

use anyhow::Result;
use kanari_core::{read_json_file, write_json_pretty_atomically};
use libp2p_core::{Multiaddr, PeerId};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::PathBuf;
use tracing::info;

const ONE_DAY_SECS: u64 = 24 * 60 * 60;
/// Hard bound on persisted peers: the store is filled from untrusted network
/// input, so without a cap a peer-churn flood grows the file (and every dial
/// pass) without limit.
const MAX_TRACKED_PEERS: usize = 512;
/// Hard bound on addresses kept per peer.
const MAX_ADDRESSES_PER_PEER: usize = 8;

/// Persistent peer information
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PeerInfo {
    pub peer_id: String,
    pub addresses: Vec<String>,
    pub last_seen: u64,
}

/// Persistent peer storage
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PeerStore {
    pub peers: BTreeMap<String, PeerInfo>,
    #[serde(skip)]
    pub file_path: PathBuf,
}

impl PeerStore {
    /// Create a new peer store with specified file path
    pub fn new(file_path: PathBuf) -> Self {
        Self { peers: BTreeMap::new(), file_path }
    }

    fn current_timestamp() -> u64 {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs()
    }

    /// Load peer store from disk and filter out old peers
    pub fn load(file_path: PathBuf) -> Result<Self> {
        if !file_path.exists() {
            info!("No existing peer store found, creating new one");
            return Ok(Self::new(file_path));
        }

        let mut store: PeerStore = read_json_file(&file_path)?;
        store.file_path = file_path;

        let old_count = store.peers.len();
        store.cleanup_old_peers(ONE_DAY_SECS);
        let new_count = store.peers.len();

        if old_count != new_count {
            info!(
                "Loaded {} peers from disk (discarded {} old peers)",
                new_count,
                old_count - new_count
            );
        } else {
            info!("Loaded {} peers from disk", store.peers.len());
        }

        Ok(store)
    }

    /// Save peer store to disk
    pub fn save(&self) -> Result<()> {
        write_json_pretty_atomically(&self.file_path, self)?;
        info!("Saved {} peers to disk", self.peers.len());
        Ok(())
    }

    /// Add or update a peer. Returns whether anything worth persisting
    /// changed (a new peer or a changed address set), so callers can avoid
    /// rewriting the whole JSON file on every connection/identify event.
    ///
    /// A non-empty address list replaces the stored one: Identify reports the
    /// peer's current listen addresses, and retaining addresses it no longer
    /// advertises would make every dial pass chase dead endpoints forever.
    pub fn add_peer(&mut self, peer_id: PeerId, addresses: Vec<Multiaddr>) -> bool {
        let peer_id_str = peer_id.to_string();
        let mut addr_strs: Vec<String> =
            addresses.iter().take(MAX_ADDRESSES_PER_PEER).map(|a| a.to_string()).collect();
        addr_strs.sort();
        addr_strs.dedup();
        let timestamp = Self::current_timestamp();

        // If peer exists, update it. An empty list only refreshes liveness.
        if let Some(existing) = self.peers.get_mut(&peer_id_str) {
            existing.last_seen = timestamp;
            if addr_strs.is_empty() {
                return false;
            }
            let changed = existing.addresses != addr_strs;
            existing.addresses = addr_strs;
            changed
        } else {
            // Evict the least recently seen peer before inserting beyond the
            // cap.
            if self.peers.len() >= MAX_TRACKED_PEERS
                && let Some(oldest) = self
                    .peers
                    .iter()
                    .min_by_key(|(_, peer)| peer.last_seen)
                    .map(|(id, _)| id.clone())
            {
                self.peers.remove(&oldest);
            }
            // New peer
            self.peers.insert(
                peer_id_str.clone(),
                PeerInfo { peer_id: peer_id_str, addresses: addr_strs, last_seen: timestamp },
            );
            true
        }
    }

    /// Clean up old peers (not seen in last 7 days)
    pub fn cleanup_old_peers(&mut self, max_age_secs: u64) {
        let now = Self::current_timestamp();

        let before_count = self.peers.len();
        self.peers.retain(|_, peer| now.saturating_sub(peer.last_seen) < max_age_secs);
        let removed = before_count - self.peers.len();

        if removed > 0 {
            info!("Cleaned up {} old peers", removed);
        }
    }

    /// Get default file path for peer store
    pub fn default_path(data_dir: &str) -> PathBuf {
        PathBuf::from(data_dir).join("peers.json")
    }
}

#[cfg(test)]
#[path = "../tests/unit/peer_store_tests.rs"]
mod tests;
