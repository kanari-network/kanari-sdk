// Copyright (c) KanariNetwork, Inc.
// SPDX-License-Identifier: Apache-2.0

//! Pull-based sync (Sui-style).
//!
//! Validators keep producing checkpoints with the local Mysticeti DAG, but
//! catch-up no longer rides gossip: this node *pulls* missing DAG vertices
//! and checkpoints from configured authority RPC endpoints
//! (provided by node config/CLI) and applies checkpoints passively through
//! [`BlockchainEngine::apply_checkpoint`], which re-executes the checkpoint
//! transactions and refuses to commit unless the computed state root matches
//! the checkpoint's advertised root. There is no checkpoint/vertex buffer,
//! no request correlation, no chunked reassembly, and no compression path.
//!
//! Gossip remains only for transaction propagation and peer-height
//! advertisements (`PeerInfo`), which are small and bounded.

use crate::p2p::{AuthenticatedP2PMessage, P2PMessage, PeerInfoMsg, QueuedP2PMessage};
use anyhow::{Context, anyhow};
use kanari_core::{BlockchainEngine, Checkpoint, DagVertex, decode_hex_exact};
use kanari_rpc_api::FullBlockData;
use kanari_types::transaction::SignedTransaction;
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::mpsc;
use tracing::{debug, error, info, warn};

const MAX_TRACKED_PEERS: usize = 2_048;
/// Bound the height a peer may claim so one bogus advertisement cannot latch
/// transaction admission far into the future.
const MAX_PLAUSIBLE_PEER_LEAD: u64 = 1_000_000;
/// Max checkpoints one pull tick will apply per authority pass.
const MAX_PULL_CHECKPOINTS_PER_TICK: usize = 256;
const PULL_TICK_INTERVAL: Duration = Duration::from_millis(500);
const RPC_TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Debug, Clone)]
struct DivergentPeerInfo {
    height: u64,
    last_seen_ms: u64,
    latest_state_root: String,
}

pub struct SyncManager {
    engine: Arc<BlockchainEngine>,
    network_tx: mpsc::Sender<QueuedP2PMessage>,
    local_peer_id: String,
    /// Fullnode mode: no local DAG — DAG vertices are never pulled or
    /// produced; only quorum-certified checkpoints are pulled and applied.
    fullnode: bool,
    /// libp2p PeerId -> consensus authority ID, used only for admission gating.
    /// This map must never be applied to the consensus committee.
    peer_authorities: BTreeMap<String, String>,
    /// Optional indexer for blockchain data indexing
    indexer: Option<Arc<Mutex<kanari_indexer::Indexer>>>,
    /// Authority RPC base URLs pull-sync fetches checkpoints/vertices from.
    authority_rpc_urls: Vec<String>,
    http: reqwest::Client,
    /// Last advertised height by peer id (trusted validator peers only).
    peer_heights: Mutex<BTreeMap<String, u64>>,
    divergent_peers: Mutex<BTreeMap<String, DivergentPeerInfo>>,
    /// Per-peer budget for gossiped transactions.
    incoming_tx_budget: Mutex<BTreeMap<String, (u64, u32)>>,
}

impl SyncManager {
    pub fn new(
        engine: Arc<BlockchainEngine>,
        network_tx: mpsc::Sender<QueuedP2PMessage>,
        local_peer_id: String,
        indexer: Option<Arc<Mutex<kanari_indexer::Indexer>>>,
        peer_authorities: BTreeMap<String, String>,
        authority_rpc_urls: Vec<String>,
        fullnode: bool,
    ) -> Self {
        let http = reqwest::Client::builder()
            .timeout(RPC_TIMEOUT)
            .build()
            .expect("failed to build pull-sync HTTP client");
        Self {
            engine,
            network_tx,
            local_peer_id,
            fullnode,
            peer_authorities,
            indexer,
            authority_rpc_urls,
            http,
            peer_heights: Mutex::new(BTreeMap::new()),
            divergent_peers: Mutex::new(BTreeMap::new()),
            incoming_tx_budget: Mutex::new(BTreeMap::new()),
        }
    }

    fn peer_heights_guard(&self) -> std::sync::MutexGuard<'_, BTreeMap<String, u64>> {
        self.peer_heights.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn divergent_peers_guard(
        &self,
    ) -> std::sync::MutexGuard<'_, BTreeMap<String, DivergentPeerInfo>> {
        self.divergent_peers.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn now_ms() -> u64 {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|elapsed| elapsed.as_millis() as u64)
            .unwrap_or(0)
    }

    fn current_timestamp() -> u64 {
        Self::now_ms()
    }

    /// A peer height may arm transaction admission only when the authenticated
    /// libp2p peer ID is explicitly mapped to a known validator authority.
    fn is_trusted_height_source(&self, peer_id: &str) -> bool {
        self.peer_authorities
            .get(peer_id)
            .is_some_and(|authority| self.engine.is_validator_authority(authority))
    }

    /// Start the periodic pull-sync task.
    pub async fn start(self: Arc<Self>) {
        let sync = self.clone();
        tokio::spawn(async move {
            loop {
                sync.pull_tick().await;
                tokio::time::sleep(PULL_TICK_INTERVAL).await;
            }
        });
    }

    async fn run_engine_blocking<T, F>(&self, op: F) -> anyhow::Result<T>
    where
        T: Send + 'static,
        F: FnOnce(Arc<BlockchainEngine>) -> anyhow::Result<T> + Send + 'static,
    {
        let engine = self.engine.clone();
        tokio::task::spawn_blocking(move || op(engine))
            .await
            .map_err(|e| anyhow!("sync engine task failed: {e}"))?
    }

    fn send_network_message(&self, msg: P2PMessage, context: &str) -> bool {
        match self.network_tx.try_send(QueuedP2PMessage::new(msg)) {
            Ok(_) => true,
            Err(mpsc::error::TrySendError::Full(_)) => {
                debug!("{}: outbound queue is full; bounded retry will handle it", context);
                false
            }
            Err(mpsc::error::TrySendError::Closed(_)) => {
                error!("{}: outbound network task is closed", context);
                false
            }
        }
    }

    // ------------------------------------------------------------------
    // Pull sync
    // ------------------------------------------------------------------

    /// One pull pass: DAG vertices for quorum first (so checkpoint
    /// production can advance), then sequential checkpoint catch-up.
    async fn pull_tick(&self) {
        // Keep the tx-admission signal grounded in still-eligible peers.
        self.engine.set_observed_network_height(self.max_eligible_peer_height());
        if !self.fullnode {
            self.pull_dag_vertices().await;
        }
        self.pull_checkpoints().await;
    }

    async fn pull_dag_vertices(&self) {
        if self.authority_rpc_urls.is_empty() {
            return;
        }
        let (round, limit) = match self
            .run_engine_blocking(|engine| {
                let policy = engine.dag_production_policy()?;
                // Pull newest vertices (bounded). Do not gate on quorum-wait:
                // on restart/bootstrap the local round can lag behind peers.
                let _ = policy; // keep policy read for future use
                let round = u64::MAX;
                Ok((round, crate::config::NodeRuntimeConfig::dag_vertices_max_response()))
            })
            .await
        {
            Ok(v) => v,
            Err(e) => {
                debug!("[PULL] Failed to read DAG production policy: {e}");
                return;
            }
        };
        for url in &self.authority_rpc_urls {
            let vertices: Vec<DagVertex> = match self
                .rpc_call(
                    url,
                    "kanari_getDagVerticesThroughRound",
                    serde_json::json!({"round": round, "limit": limit}),
                )
                .await
            {
                Ok(vertices) => vertices,
                Err(e) => {
                    debug!("[PULL] DAG vertex pull from {url} failed: {e:#}");
                    continue;
                }
            };
            if vertices.is_empty() {
                continue;
            }
            let accepted = self
                .run_engine_blocking(move |engine| {
                    let mut accepted = 0usize;
                    for vertex in vertices {
                        match engine.add_network_dag_vertex(vertex) {
                            Ok(()) => accepted += 1,
                            Err(e) => debug!("[PULL] Rejected pulled DAG vertex: {e:#}"),
                        }
                    }
                    Ok(accepted)
                })
                .await
                .unwrap_or(0);
            if accepted > 0 {
                debug!("[PULL] Imported {accepted} DAG vertices through round {round} from {url}");
            }
        }
    }

    async fn pull_checkpoints(&self) {
        if self.authority_rpc_urls.is_empty() {
            return;
        }
        for _ in 0..MAX_PULL_CHECKPOINTS_PER_TICK {
            let height =
                match self.run_engine_blocking(|engine| Ok(engine.get_stats().height)).await {
                    Ok(height) => height,
                    Err(_) => return,
                };
            let next = height + 1;
            match self.pull_one_checkpoint(height, next).await {
                Ok(true) => continue,
                Ok(false) => return,
                Err(e) => {
                    debug!("[PULL] Checkpoint {next} pull failed: {e:#}");
                    return;
                }
            }
        }
    }

    /// Fetch checkpoint `next` (local height `height`) from the configured
    /// authorities, merge their quorum signatures, verify a >2/3 quorum
    /// certificate, and only then passively apply it. `Ok(false)` means no
    /// authority has the checkpoint yet; an uncertified checkpoint is an
    /// error, never applied on a fallback basis.
    async fn pull_one_checkpoint(&self, height: u64, next: u64) -> anyhow::Result<bool> {
        let local_tip_hash = self
            .run_engine_blocking(move |engine| engine.checkpoint_hash(height))
            .await?
            .ok_or_else(|| anyhow!("local checkpoint {height} missing during pull"))?;
        let mut candidate: Option<Checkpoint> = None;
        let mut merged_signatures: BTreeMap<String, Vec<u8>> = BTreeMap::new();
        let mut fetched_any = false;
        for url in &self.authority_rpc_urls {
            let peer_height: u64 =
                match self.rpc_call(url, "kanari_getBlockHeight", serde_json::json!([])).await {
                    Ok(h) => h,
                    Err(e) => {
                        debug!("[PULL] Height query to {url} failed: {e:#}");
                        continue;
                    }
                };
            if peer_height < next {
                continue;
            }
            let full: FullBlockData =
                match self.rpc_call(url, "kanari_getFullBlock", serde_json::json!(next)).await {
                    Ok(full) => full,
                    Err(e) => {
                        debug!("[PULL] Checkpoint {next} fetch from {url} failed: {e:#}");
                        continue;
                    }
                };
            if full.height != next {
                debug!("[PULL] Authority {url} served height {} for requested {next}", full.height);
                continue;
            }
            let checkpoint = match checkpoint_from_full_block(&full) {
                Ok(cp) => cp,
                Err(e) => {
                    debug!("[PULL] Invalid checkpoint {next} served by {url}: {e:#}");
                    continue;
                }
            };
            if checkpoint.prev_checkpoint_hash != local_tip_hash {
                debug!("[PULL] Checkpoint {next} from {url} does not chain to local tip");
                continue;
            }
            let served_hash = match decode_hex_exact("checkpoint hash", &full.hash, 32) {
                Ok(h) => h,
                Err(e) => {
                    debug!("[PULL] Bad served hash from {url}: {e:#}");
                    continue;
                }
            };
            if checkpoint.hash()? != served_hash {
                debug!("[PULL] Checkpoint {next} from {url} hash does not match served hash");
                continue;
            }
            if let Some(existing) = &candidate {
                anyhow::ensure!(
                    existing.hash()? == checkpoint.hash()?,
                    "authorities disagree on checkpoint {next} hash"
                );
            } else {
                candidate = Some(checkpoint.clone());
            }
            merged_signatures
                .extend(checkpoint.signatures.iter().map(|(k, v)| (k.clone(), v.clone())));
            fetched_any = true;
            let mut with_sigs = candidate.clone().expect("candidate set above");
            with_sigs.signatures = merged_signatures.clone();
            let for_verify = with_sigs.clone();
            let verified = self
                .run_engine_blocking(move |engine| engine.verify_checkpoint_quorum(&for_verify))
                .await;
            if verified.is_ok() {
                let sig_count = merged_signatures.len();
                self.run_engine_blocking(move |engine| engine.apply_checkpoint(with_sigs)).await?;
                info!(
                    "[PULL] Applied quorum-certified checkpoint #{next} ({sig_count} authority signatures)"
                );
                self.index_checkpoint_if_needed(next);
                return Ok(true);
            }
        }
        if fetched_any {
            anyhow::bail!("checkpoint {next} fetched but no quorum certificate collected");
        }
        Ok(false)
    }

    async fn rpc_call<T: serde::de::DeserializeOwned>(
        &self,
        base_url: &str,
        method: &str,
        params: serde_json::Value,
    ) -> anyhow::Result<T> {
        #[derive(serde::Deserialize)]
        struct Envelope<T> {
            result: Option<T>,
            error: Option<serde_json::Value>,
        }
        let body = serde_json::json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": method,
            "params": params,
        });
        let resp = self.http.post(base_url).json(&body).send().await?;
        anyhow::ensure!(resp.status().is_success(), "RPC {method} HTTP {}", resp.status());
        let envelope: Envelope<T> = resp.json().await?;
        if let Some(error) = envelope.error {
            anyhow::bail!("RPC {method} error: {error}");
        }
        envelope.result.ok_or_else(|| anyhow!("RPC {method} returned no result"))
    }

    // ------------------------------------------------------------------
    // Gossip handling (transactions + peer info only)
    // ------------------------------------------------------------------

    /// Process incoming P2P messages. Checkpoint/DAG catch-up is pull-based
    /// now; gossip carries transactions and peer advertisements only.
    pub async fn handle_message(&self, received: AuthenticatedP2PMessage) {
        let authenticated_peer_id = received.source.to_string();
        match received.message {
            P2PMessage::NewTransaction(tx_data) => {
                info!("[P2P] Received NewTransaction");
                self.handle_new_transaction(tx_data, Some(&authenticated_peer_id)).await;
            }
            P2PMessage::PeerInfo(peer_info) => {
                if peer_info.peer_id != authenticated_peer_id {
                    warn!("[P2P] Rejected PeerInfo with spoofed peer identity");
                    return;
                }
                debug!("[P2P] Received PeerInfo from {}", peer_info.peer_id);
                self.handle_peer_info(peer_info).await;
            }
        }
    }

    async fn handle_new_transaction(&self, tx_data: Vec<u8>, source_peer_id: Option<&str>) {
        if let Some(peer_id) = source_peer_id
            && !self.allow_incoming_transaction(peer_id, Self::current_timestamp())
        {
            warn!(
                "[P2P] Dropping NewTransaction from {}: per-peer gossip budget exhausted",
                peer_id
            );
            return;
        }
        let signed_tx: SignedTransaction = match bcs::from_bytes(&tx_data) {
            Ok(tx) => tx,
            Err(e) => {
                warn!("[P2P] Failed to BCS-decode gossiped transaction: {e}");
                return;
            }
        };
        let result = self
            .run_engine_blocking(move |engine| engine.submit_transactions_batch(vec![signed_tx]))
            .await;
        match result {
            Ok(tx_hashes) => {
                debug!("Received transaction from network: 0x{}", hex::encode(&tx_hashes[0]));
            }
            Err(e) => {
                warn!("Failed to submit transaction from network: {}", e);
            }
        }
    }

    fn allow_incoming_transaction(&self, peer_id: &str, now: u64) -> bool {
        const MAX_INCOMING_TX_PER_WINDOW: u32 = 200;
        const INCOMING_TX_WINDOW_MS: u64 = 1_000;

        let mut budgets = self.incoming_tx_budget.lock().unwrap_or_else(|e| e.into_inner());
        if budgets.len() >= MAX_TRACKED_PEERS
            && !budgets.contains_key(peer_id)
            && let Some(oldest) =
                budgets.iter().min_by_key(|(_, (start, _))| *start).map(|(id, _)| id.clone())
        {
            budgets.remove(&oldest);
        }
        let entry = budgets.entry(peer_id.to_string()).or_insert((now, 0));
        if now.saturating_sub(entry.0) >= INCOMING_TX_WINDOW_MS {
            *entry = (now, 0);
        }
        if entry.1 >= MAX_INCOMING_TX_PER_WINDOW {
            return false;
        }
        entry.1 += 1;
        true
    }

    async fn handle_peer_info(&self, peer_info: PeerInfoMsg) {
        let stats = match self.run_engine_blocking(|engine| Ok(engine.get_stats())).await {
            Ok(stats) => stats,
            Err(e) => {
                warn!("[SYNC] Failed to read stats for peer info: {}", e);
                return;
            }
        };
        let height = stats.height;
        let (local_checkpoint_hash, local_state_root) = self
            .run_engine_blocking(move |engine| {
                let identity = engine.get_block(height).map(|b| (b.hash, b.state_root));
                Ok(identity.unwrap_or_else(|| {
                    (engine.latest_checkpoint_hash_hex(), engine.latest_checkpoint_state_root_hex())
                }))
            })
            .await
            .unwrap_or_else(|_| {
                (
                    self.engine.latest_checkpoint_hash_hex(),
                    self.engine.latest_checkpoint_state_root_hex(),
                )
            });

        let peer_is_validator = self.is_trusted_height_source(&peer_info.peer_id);

        if peer_info.peer_id != self.local_peer_id {
            self.clear_peer_divergence_if_recovered(
                &peer_info,
                stats.height,
                &local_checkpoint_hash,
                &local_state_root,
            );
        }

        if peer_info.height == stats.height {
            if let Some(kind) =
                Self::divergence_kind(&local_checkpoint_hash, &local_state_root, &peer_info)
            {
                warn!(
                    "[SYNC] Diverged state detected with peer {} at height {} (kind={}). local_checkpoint_hash={}, peer_checkpoint_hash={}, local_state_root={}, peer_state_root={}, local_txs={}, peer_txs={}",
                    peer_info.peer_id,
                    stats.height,
                    kind,
                    local_checkpoint_hash,
                    peer_info.latest_checkpoint_hash,
                    local_state_root,
                    peer_info.latest_state_root,
                    stats.total_transactions,
                    peer_info.total_transactions
                );
                self.mark_peer_divergent(&peer_info);
            } else if peer_info.peer_id != self.local_peer_id && peer_is_validator {
                self.record_peer_height(peer_info.peer_id.clone(), peer_info.height);
            }
        } else if peer_info.peer_id != self.local_peer_id
            && peer_is_validator
            && !self.is_peer_divergent(&peer_info.peer_id)
        {
            self.record_peer_height(peer_info.peer_id.clone(), peer_info.height);
        }
        self.engine.set_observed_network_height(self.max_eligible_peer_height());
    }

    /// Broadcast local chain height to peers
    pub async fn broadcast_peer_info(&self) {
        let stats = match self.run_engine_blocking(|engine| Ok(engine.get_stats())).await {
            Ok(stats) => stats,
            Err(e) => {
                warn!("[SYNC] Failed to read stats for peer info broadcast: {}", e);
                return;
            }
        };
        let timestamp = Self::current_timestamp();
        let (latest_checkpoint_hash, latest_state_root) = self
            .run_engine_blocking(|engine| {
                Ok((engine.latest_checkpoint_hash_hex(), engine.latest_checkpoint_state_root_hex()))
            })
            .await
            .unwrap_or_else(|_| (String::new(), String::new()));

        let msg = P2PMessage::PeerInfo(PeerInfoMsg {
            height: stats.height,
            peer_id: self.local_peer_id.clone(),
            timestamp,
            latest_checkpoint_hash,
            latest_state_root,
            total_transactions: stats.total_transactions,
        });

        self.send_network_message(msg, "Failed to broadcast peer info");
    }

    // ------------------------------------------------------------------
    // Peer height / divergence bookkeeping
    // ------------------------------------------------------------------

    fn divergence_kind(
        local_checkpoint_hash: &str,
        local_state_root: &str,
        peer_info: &PeerInfoMsg,
    ) -> Option<&'static str> {
        let state_root_mismatch = peer_info.latest_state_root != local_state_root;
        if state_root_mismatch {
            if peer_info.latest_checkpoint_hash != local_checkpoint_hash {
                Some("checkpoint-history-and-state-root")
            } else {
                Some("state-root")
            }
        } else {
            None
        }
    }

    fn max_eligible_peer_height(&self) -> u64 {
        let peers = self.peer_heights_guard();
        let divergent_peers = self.divergent_peers_guard();
        peers
            .iter()
            .filter(|(peer_id, _)| !divergent_peers.contains_key(peer_id.as_str()))
            .map(|(_, height)| *height)
            .max()
            .unwrap_or(0)
    }

    fn record_peer_height(&self, peer_id: String, height: u64) {
        let local_height = self.engine.get_stats().height;
        let height = height.min(local_height.saturating_add(MAX_PLAUSIBLE_PEER_LEAD));
        let mut peers = self.peer_heights_guard();
        if !peers.contains_key(&peer_id)
            && peers.len() >= MAX_TRACKED_PEERS
            && let Some(oldest) = peers.keys().next().cloned()
        {
            peers.remove(&oldest);
        }
        peers.insert(peer_id, height);
    }

    fn refresh_observed_network_height(&self) {
        self.engine.reset_observed_network_height(self.max_eligible_peer_height());
    }

    fn mark_peer_divergent(&self, peer_info: &PeerInfoMsg) {
        {
            let mut divergent = self.divergent_peers_guard();
            if !divergent.contains_key(&peer_info.peer_id)
                && divergent.len() >= MAX_TRACKED_PEERS
                && let Some(oldest) = divergent
                    .iter()
                    .min_by_key(|(_, info)| info.last_seen_ms)
                    .map(|(id, _)| id.clone())
            {
                divergent.remove(&oldest);
            }
            divergent.insert(
                peer_info.peer_id.clone(),
                DivergentPeerInfo {
                    height: peer_info.height,
                    last_seen_ms: Self::now_ms(),
                    latest_state_root: peer_info.latest_state_root.clone(),
                },
            );
        }

        self.peer_heights_guard().remove(&peer_info.peer_id);
        self.refresh_observed_network_height();
    }

    fn clear_peer_divergence_if_recovered(
        &self,
        peer_info: &PeerInfoMsg,
        local_height: u64,
        local_checkpoint_hash: &str,
        local_state_root: &str,
    ) {
        let recorded = self.divergent_peers_guard().get(&peer_info.peer_id).cloned();
        let exact_tip_match = peer_info.height == local_height
            && peer_info.latest_checkpoint_hash == local_checkpoint_hash
            && peer_info.latest_state_root == local_state_root;
        let advertised_root_is_canonical = peer_info.height <= local_height
            && self
                .engine
                .get_block(peer_info.height)
                .is_some_and(|block| block.state_root == peer_info.latest_state_root);
        let recorded_root_is_canonical = recorded.as_ref().is_some_and(|divergence| {
            divergence.height <= local_height
                && self
                    .engine
                    .get_block(divergence.height)
                    .is_some_and(|block| block.state_root == divergence.latest_state_root)
        });
        if !exact_tip_match && !advertised_root_is_canonical && !recorded_root_is_canonical {
            return;
        }

        let mut divergent = self.divergent_peers_guard();
        if divergent.remove(&peer_info.peer_id).is_some() {
            info!(
                "[SYNC] Peer {} now matches local checkpoint/state again. Clearing divergence quarantine.",
                peer_info.peer_id
            );
        }
    }

    fn is_peer_divergent(&self, peer_id: &str) -> bool {
        self.divergent_peers_guard().contains_key(peer_id)
    }

    // ------------------------------------------------------------------
    // Indexer
    // ------------------------------------------------------------------

    fn index_checkpoint_if_needed(&self, sequence: u64) {
        if let Some(ref indexer) = self.indexer
            && let Some(materialized_block_view) = self.engine.get_full_block(sequence)
            && let Err(e) = self.index_checkpoint_with_indexer(indexer, &materialized_block_view)
        {
            error!("[INDEXER] Failed to index checkpoint #{}: {}", sequence, e);
        }
    }

    /// Index a committed checkpoint using the indexer via its materialized block view.
    fn index_checkpoint_with_indexer(
        &self,
        indexer: &Arc<Mutex<kanari_indexer::Indexer>>,
        materialized_block_view: &kanari_core::FullBlockData,
    ) -> anyhow::Result<()> {
        let materialized_block =
            BlockchainEngine::try_block_from_full_data(materialized_block_view)
                .context("Failed to materialize block view for indexer")?;
        let idx =
            indexer.lock().map_err(|e| anyhow::anyhow!("Failed to acquire indexer lock: {}", e))?;
        idx.index_block(&materialized_block)?;

        Ok(())
    }
}

/// Reconstruct the exact [`Checkpoint`] from a served full block so its hash
/// can be verified against the served hash before passive application.
fn checkpoint_from_full_block(full: &FullBlockData) -> anyhow::Result<Checkpoint> {
    let decode32 = |label: &str, value: &str| -> anyhow::Result<Vec<u8>> {
        decode_hex_exact(label, value, 32)
    };
    let vertices = full
        .vertices
        .iter()
        .map(|v| {
            decode_hex_exact("checkpoint vertex id", v, 32)
                .and_then(|b| b.try_into().map_err(|_| anyhow!("vertex id length")))
        })
        .collect::<anyhow::Result<Vec<[u8; 32]>>>()?;
    let mut checkpoint = Checkpoint::new(
        full.height,
        vertices,
        full.transactions.clone(),
        decode32("state root", &full.state_root)?,
        full.timestamp,
        decode32("prev hash", &full.prev_hash)?,
    )
    .with_transaction_effects(full.transaction_effects.clone())
    .with_object_changes(full.object_changes.clone())
    .with_object_graph_edges(full.object_graph_edges.clone());
    checkpoint.signatures.clone_from(&full.signatures);
    Ok(checkpoint)
}

#[cfg(test)]
#[path = "../tests/unit/sync_tests.rs"]
mod tests;
