use crate::p2p::protocol::MAX_DAG_SYNC_RESPONSE_BYTES;
use crate::p2p::{
    CheckpointArtifactItem, CheckpointArtifactManifest, ObjectSnapshotArtifactManifest,
    ObjectSnapshotData, StateSnapshotData, SyncRequestKind, SyncRequestMsg, SyncResponseKind,
    SyncResponseMsg,
};
use anyhow::anyhow;
use futures::future::join_all;
use kanari_core::{BlockchainEngine, Checkpoint, DagVertex, DagVertexReference, decode_hex_exact};
use kanari_rpc_api::FullBlockData;
use kanari_types::protocol::MAX_DAG_VERTEX_TRANSACTIONS;
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::{mpsc, oneshot};
use tracing::{debug, info, warn};

use super::peer_health::PeerHealthTracker;

const MAX_PLAUSIBLE_PEER_LEAD: u64 = 1_000_000;
const MAX_PULL_CHECKPOINTS_PER_TICK: usize = 256;
const PULL_TICK_INTERVAL: Duration = Duration::from_millis(500);
const SYNC_REQUEST_TIMEOUT: Duration = Duration::from_secs(15);
const MAX_INFLIGHT_SYNC_REQUESTS: usize = 32;
const MAX_SYNC_RETRIES: usize = 3;
const MAX_DAG_PARENT_REFERENCES: usize = 16;
const MAX_DAG_PARENT_ROUNDS_PER_TICK: usize = 4;
const MAX_DAG_PARENT_SYNC_PEERS: usize = 4;
const MAX_DAG_PARENT_ROUND_WINDOW: usize = 16;

#[derive(Debug, Clone, Default)]
struct PeerCaps {
    supports_range_sync: bool,
    supports_state_snapshot: bool,
    supports_object_snapshot: bool,
    sync_protocol_version: u16,
}

pub struct SyncManager {
    pub(crate) engine: Arc<BlockchainEngine>,
    local_peer_id: String,
    fullnode: bool,
    peer_authorities: BTreeMap<String, String>,
    peer_heights: Mutex<BTreeMap<String, u64>>,
    peer_caps: Mutex<BTreeMap<String, PeerCaps>>,
    pending_sync: Mutex<BTreeMap<u64, oneshot::Sender<SyncResponseKind>>>,
    next_request_id: AtomicU64,
    sync_cmd_tx: Mutex<Option<mpsc::Sender<crate::p2p::SyncCommand>>>,
    peer_health: Mutex<PeerHealthTracker>,
    security: super::security::SyncSecurityState,
}

#[derive(Debug)]
pub enum SyncServiceCommand {
    Inbound(crate::p2p::SyncInbound),
}

impl SyncManager {
    pub fn new(
        engine: Arc<BlockchainEngine>,
        local_peer_id: String,
        peer_authorities: BTreeMap<String, String>,
        fullnode: bool,
    ) -> Self {
        let security = super::security::SyncSecurityState::new(
            super::security::SyncSecurityConfig::load_or_default(),
        );
        security.load_persisted();
        Self {
            engine,
            local_peer_id,
            fullnode,
            peer_authorities,
            peer_heights: Mutex::new(BTreeMap::new()),
            peer_caps: Mutex::new(BTreeMap::new()),
            pending_sync: Mutex::new(BTreeMap::new()),
            next_request_id: AtomicU64::new(1),
            sync_cmd_tx: Mutex::new(None),
            peer_health: Mutex::new(PeerHealthTracker::default()),
            security,
        }
    }
    fn peer_heights_guard(&self) -> std::sync::MutexGuard<'_, BTreeMap<String, u64>> {
        self.peer_heights.lock().unwrap_or_else(|e| e.into_inner())
    }
    fn pending_sync_guard(
        &self,
    ) -> std::sync::MutexGuard<'_, BTreeMap<u64, oneshot::Sender<SyncResponseKind>>> {
        self.pending_sync.lock().unwrap_or_else(|e| e.into_inner())
    }
    fn peer_health_guard(&self) -> std::sync::MutexGuard<'_, PeerHealthTracker> {
        self.peer_health.lock().unwrap_or_else(|e| e.into_inner())
    }
    fn peer_caps_guard(&self) -> std::sync::MutexGuard<'_, BTreeMap<String, PeerCaps>> {
        self.peer_caps.lock().unwrap_or_else(|e| e.into_inner())
    }
    async fn broadcast_sync_request(
        &self,
        kind: SyncRequestKind,
        limit: usize,
    ) -> Vec<(libp2p_identity::PeerId, anyhow::Result<SyncResponseKind>)> {
        let mut responses = Vec::new();
        for peer in self.ranked_sync_peers().into_iter().take(limit) {
            let response = self.request_sync_from_peer(peer, kind.clone()).await;
            responses.push((peer, response));
        }
        responses
    }
    fn now_ms() -> u64 {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0)
    }
    fn allow_inbound_request(&self, peer_id: &str, kind: &SyncRequestKind) -> bool {
        self.security.allow_inbound_request(&self.peer_authorities, peer_id, kind)
    }
    fn sec_metric(&self, name: &'static str) {
        self.security.metric(name);
    }

    pub fn export_prometheus_metrics(&self) -> String {
        let peers = self.peer_heights_guard().len();
        let inflight = self.pending_sync_guard().len();
        self.security.export_prometheus_metrics(peers, inflight)
    }
    fn valid_snapshot_cursor(cursor: &Option<String>) -> bool {
        cursor
            .as_ref()
            .map(|c| {
                c.len() <= 128
                    && c.chars().all(|ch| ch.is_ascii_hexdigit() || ch == 'x' || ch == '_')
            })
            .unwrap_or(true)
    }
    fn valid_filter(s: &Option<String>, max: usize) -> bool {
        s.as_ref().map(|v| v.len() <= max).unwrap_or(true)
    }
    fn object_page_digest(
        height: u64,
        state_root: &str,
        checkpoint_hash: &str,
        cursor: &Option<String>,
        objects: &[kanari_rpc_api::ObjectInfo],
    ) -> String {
        use sha3::{Digest, Sha3_256};
        let mut h = Sha3_256::new();
        h.update(height.to_le_bytes());
        h.update(state_root.as_bytes());
        h.update(checkpoint_hash.as_bytes());
        if let Some(c) = cursor {
            h.update(c.as_bytes());
        }
        for o in objects {
            h.update(o.id.as_bytes());
            h.update(o.version.to_le_bytes());
            if let Some(d) = &o.digest {
                h.update(d.as_bytes());
            }
            h.update(format!("{:?}", o.owner_kind).as_bytes());
        }
        hex::encode(h.finalize())
    }
    pub(crate) fn checkpoint_manifest_digest(
        start_height: u64,
        items: &[CheckpointArtifactItem],
    ) -> String {
        use sha3::{Digest, Sha3_256};
        let mut h = Sha3_256::new();
        h.update(start_height.to_le_bytes());
        for it in items {
            h.update(it.height.to_le_bytes());
            h.update(it.checkpoint_hash.as_bytes());
            h.update(it.state_root.as_bytes());
        }
        hex::encode(h.finalize())
    }

    fn object_manifest_digest(
        height: u64,
        state_root: &str,
        checkpoint_hash: &str,
        expected_pages: u64,
    ) -> String {
        use sha3::{Digest, Sha3_256};
        let mut h = Sha3_256::new();
        h.update(height.to_le_bytes());
        h.update(state_root.as_bytes());
        h.update(checkpoint_hash.as_bytes());
        h.update(expected_pages.to_le_bytes());
        hex::encode(h.finalize())
    }

    fn artifact_dir() -> std::path::PathBuf {
        std::env::var_os("KANARI_STATE_DB")
            .map(std::path::PathBuf::from)
            .unwrap_or_else(|| {
                let home = std::env::var("HOME")
                    .or_else(|_| std::env::var("USERPROFILE"))
                    .unwrap_or_else(|_| ".".to_string());
                std::path::PathBuf::from(home).join(".kanari").join("db").join("kanari-db")
            })
            .join("sync_artifacts")
    }

    fn persist_manifest_bytes(name: &str, bytes: &[u8]) {
        let dir = Self::artifact_dir();
        if std::fs::create_dir_all(&dir).is_err() {
            return;
        }
        let _ = std::fs::write(dir.join(name), bytes);
    }
    pub fn set_sync_command_sender(&self, tx: mpsc::Sender<crate::p2p::SyncCommand>) {
        *self.sync_cmd_tx.lock().unwrap_or_else(|e| e.into_inner()) = Some(tx);
    }

    pub fn spawn_service(self: Arc<Self>) -> mpsc::Sender<SyncServiceCommand> {
        let (tx, mut rx) = mpsc::channel::<SyncServiceCommand>(1024);
        tokio::spawn(async move {
            let mut ticker = tokio::time::interval(PULL_TICK_INTERVAL);
            ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            let pulling = Arc::new(std::sync::atomic::AtomicBool::new(false));
            tokio::time::sleep(Duration::from_millis(500)).await;
            loop {
                tokio::select! {
                    _ = ticker.tick() => {
                        if pulling.swap(true, Ordering::SeqCst) {
                            continue;
                        }
                        let me = Arc::clone(&self);
                        let pulling = Arc::clone(&pulling);
                        tokio::spawn(async move {
                            me.pull_tick().await;
                            pulling.store(false, Ordering::SeqCst);
                        });
                    }
                    Some(cmd) = rx.recv() => {
                        let me = Arc::clone(&self);
                        tokio::spawn(async move {
                            match cmd {
                                SyncServiceCommand::Inbound(inbound) => me.handle_sync_inbound(inbound).await,
                            }
                        });
                    }
                    else => break,
                }
            }
        });
        tx
    }

    pub(crate) async fn pull_tick(&self) {
        self.engine.set_observed_network_height(self.max_eligible_peer_height());
        if !self.fullnode {
            self.pull_dag_vertices().await;
        }
        self.pull_checkpoints().await;
        self.harvest_checkpoint_signatures().await;
        self.broadcast_local_checkpoint_signatures().await;
        self.verify_state_snapshot().await;
        self.sync_object_snapshot_probe().await;
    }

    async fn pull_dag_vertices(&self) {
        let round = u64::MAX;
        let limit = 512usize;
        let peers = self.ranked_sync_peers();
        if peers.is_empty() {
            warn!("[PULL] DAG vertex pull skipped: no eligible sync peer discovered");
            return;
        }
        let mut any_accepted = 0usize;
        let mut any_rejected = 0usize;

        let missing_references = self
            .run_engine_blocking(move |engine| {
                engine.dag_missing_parent_references_for_sync(MAX_DAG_PARENT_REFERENCES)
            })
            .await;
        match missing_references {
            Ok(references) if !references.is_empty() => {
                let requests = peers
                    .iter()
                    .take(MAX_DAG_PARENT_SYNC_PEERS)
                    .map(|peer| {
                        let peer = *peer;
                        let references = references.clone();
                        async move {
                            let response = self
                                .pull_missing_dag_vertices_from_peer(peer, references)
                                .await;
                            (peer, response)
                        }
                    })
                    .collect::<Vec<_>>();
                let mut vertices = Vec::new();
                for (peer, response) in join_all(requests).await {
                    match response {
                        Ok(mut found) => {
                            vertices.append(&mut found);
                        }
                        Err(error) => {
                            debug!(
                                "[PULL] Missing DAG parent lookup failed from {peer}: {error:#}"
                            );
                        }
                    }
                }
                if !vertices.is_empty() {
                    vertices.sort_by(|left, right| {
                        left.round
                            .cmp(&right.round)
                            .then_with(|| left.author.cmp(&right.author))
                            .then_with(|| left.id.cmp(&right.id))
                    });
                    match self.import_pulled_dag_vertices(vertices, "targeted").await {
                        Ok((accepted, rejected)) => {
                            any_accepted += accepted;
                            any_rejected += rejected;
                        }
                        Err(error) => {
                            warn!("[PULL] Failed to import requested DAG parents: {error:#}");
                        }
                    }
                }
            }
            Ok(_) => {}
            Err(error) => {
                warn!("[PULL] Failed to inspect missing DAG parents: {error:#}");
            }
        }

        for peer in peers.into_iter().take(2) {
            let vertices = match self
                .request_sync_from_peer(
                    peer,
                    SyncRequestKind::DagVerticesThroughRound { round, limit },
                )
                .await
            {
                Ok(SyncResponseKind::DagVerticesThroughRound(v)) => v,
                Ok(SyncResponseKind::Error(e)) => {
                    warn!("[PULL] DAG vertex pull error response from {peer}: {e}");
                    continue;
                }
                Ok(other) => {
                    warn!(
                        "[PULL] Unexpected DAG vertex pull response from {peer}: {:?}",
                        std::mem::discriminant(&other)
                    );
                    continue;
                }
                Err(e) => {
                    warn!("[PULL] DAG vertex pull request failed from {peer}: {e:#}");
                    continue;
                }
            };
            if vertices.is_empty() {
                continue;
            }
            match self.import_pulled_dag_vertices(vertices, "range").await {
                Ok((accepted, rejected)) => {
                    any_accepted += accepted;
                    any_rejected += rejected;
                }
                Err(error) => {
                    warn!("[PULL] Failed to import DAG vertices from {peer}: {error:#}");
                }
            }
        }
        if any_accepted > 0 {
            metrics::counter(
                "kanari_node_sync_dag_vertices_accepted_total",
                "DAG vertices accepted via pull sync",
            )
            .inc_by(any_accepted as u64);
        }
        if any_rejected > 0 {
            metrics::counter(
                "kanari_node_sync_dag_vertices_rejected_total",
                "DAG vertices rejected during pull sync import",
            )
            .inc_by(any_rejected as u64);
        }
        if any_accepted > 0 || any_rejected > 0 {
            info!("[PULL] Imported DAG vertices accepted={any_accepted} rejected={any_rejected}");
        }
    }

    async fn pull_missing_dag_vertices_from_peer(
        &self,
        peer: libp2p_identity::PeerId,
        references: Vec<DagVertexReference>,
    ) -> anyhow::Result<Vec<DagVertex>> {
        let primary_result = self
            .request_sync_from_peer(
                peer,
                SyncRequestKind::DagVerticesByReferences { references: references.clone() },
            )
            .await;
        match primary_result {
            Ok(SyncResponseKind::DagVerticesByReferences(vertices)) => return Ok(vertices),
            Ok(SyncResponseKind::Error(error)) => {
                debug!("[PULL] Peer {peer} rejected optional DAG parent lookup: {error}");
            }
            Ok(other) => {
                debug!(
                    "[PULL] Peer {peer} returned an unexpected optional DAG parent response: {:?}",
                    std::mem::discriminant(&other)
                );
            }
            Err(error) => {
                debug!("[PULL] Optional DAG parent lookup failed from {peer}: {error:#}");
            }
        }

        let rounds = references
            .iter()
            .map(|(_, round, _)| *round)
            .collect::<std::collections::BTreeSet<_>>()
            .into_iter()
            .take(MAX_DAG_PARENT_ROUNDS_PER_TICK);
        let mut fallback_vertices = Vec::new();
        for round in rounds {
            match self
                .request_sync_from_peer(
                    peer,
                    SyncRequestKind::DagVerticesThroughRound {
                        round,
                        limit: MAX_DAG_PARENT_ROUND_WINDOW,
                    },
                )
                .await
            {
                Ok(SyncResponseKind::DagVerticesThroughRound(mut vertices)) => {
                    fallback_vertices.append(&mut vertices);
                }
                Ok(SyncResponseKind::Error(error)) => {
                    debug!("[PULL] DAG parent round fallback {round} rejected by {peer}: {error}");
                }
                Ok(other) => {
                    debug!(
                        "[PULL] Unexpected DAG parent round fallback response from {peer}: {:?}",
                        std::mem::discriminant(&other)
                    );
                }
                Err(error) => {
                    debug!(
                        "[PULL] DAG parent round fallback {round} failed from {peer}: {error:#}"
                    );
                }
            }
        }
        if fallback_vertices.is_empty() {
            anyhow::bail!("peer does not provide requested DAG parents")
        }
        Ok(fallback_vertices)
    }

    async fn import_pulled_dag_vertices(
        &self,
        vertices: Vec<DagVertex>,
        source: &'static str,
    ) -> anyhow::Result<(usize, usize)> {
        self.run_engine_blocking(move |engine| {
            let mut accepted = 0usize;
            let mut rejected = 0usize;
            for vertex in vertices {
                let id = hex::encode(vertex.id);
                let round = vertex.round;
                match engine.add_network_dag_vertex(vertex) {
                    Ok(true) => accepted += 1,
                    Ok(false) => {}
                    Err(error) => {
                        warn!("[PULL] Rejected {source} DAG vertex {id} round {round}: {error:#}");
                        rejected += 1;
                    }
                }
            }
            Ok((accepted, rejected))
        })
        .await
    }

    async fn broadcast_local_checkpoint_signatures(&self) {
        let local_height = self.engine.get_stats().height;
        if local_height == 0 {
            return;
        }
        let Some(block) = self.engine.get_full_block(local_height) else {
            return;
        };
        let bundle = crate::p2p::protocol::CheckpointSignatureBundle {
            height: block.height,
            checkpoint_hash: block.hash.clone(),
            signatures: block.signatures.clone(),
        };
        for (peer, response) in self
            .broadcast_sync_request(
                SyncRequestKind::SubmitCheckpointSignatures { bundle: bundle.clone() },
                16,
            )
            .await
        {
            match response {
                Ok(SyncResponseKind::SubmitCheckpointSignaturesAck { accepted: true, .. }) => {}
                Ok(SyncResponseKind::SubmitCheckpointSignaturesAck { accepted: false, error }) => {
                    warn!(
                        "[SYNC] checkpoint signature submit rejected by {} height={} err={}",
                        peer,
                        bundle.height,
                        error.unwrap_or_else(|| "unknown".to_string())
                    );
                }
                Ok(other) => {
                    warn!(
                        "[SYNC] unexpected checkpoint signature ack from {} height={}: {:?}",
                        peer, bundle.height, other
                    );
                }
                Err(e) => {
                    warn!(
                        "[SYNC] checkpoint signature submit failed to {} height={}: {e:#}",
                        peer, bundle.height
                    );
                }
            }
        }
    }

    async fn harvest_checkpoint_signatures(&self) {
        let local_height = self.engine.get_stats().height;
        if local_height == 0 {
            return;
        }
        let start = local_height.saturating_sub(32).max(1);
        let peers: Vec<_> = self.ranked_sync_peers().into_iter().take(16).collect();
        let mut merged = 0usize;
        for peer in peers {
            let peer_for_log = peer.to_string();
            let resp = match self
                .request_sync_from_peer(
                    peer,
                    SyncRequestKind::CheckpointSignatures { start_height: start, limit: 64 },
                )
                .await
            {
                Ok(SyncResponseKind::CheckpointSignatures(v)) => v,
                _ => continue,
            };
            if resp.is_empty() {
                continue;
            }
            let accepted = self
                .run_engine_blocking(move |engine| {
                    let mut count = 0usize;
                    for b in resp {
                        match engine.merge_or_buffer_checkpoint_signatures(
                            b.height,
                            &b.checkpoint_hash,
                            &b.signatures,
                        ) {
                            Ok("merged") => count += 1,
                            Ok("duplicate") | Ok("buffered") => {}
                            Ok(reason) => {
                                tracing::warn!(
                                    security_event = "checkpoint_signature_merge_reject",
                                    peer = %peer_for_log,
                                    height = b.height,
                                    checkpoint_hash = %b.checkpoint_hash,
                                    reason,
                                    "checkpoint signature bundle not merged"
                                );
                            }
                            Err(e) => {
                                tracing::warn!(
                                    security_event = "checkpoint_signature_merge_error",
                                    peer = %peer_for_log,
                                    height = b.height,
                                    checkpoint_hash = %b.checkpoint_hash,
                                    error = %e,
                                    "checkpoint signature bundle merge failed"
                                );
                            }
                        }
                    }
                    Ok::<usize, anyhow::Error>(count)
                })
                .await
                .unwrap_or(0);
            merged += accepted;
        }
        if merged > 0 {
            info!(
                "[SYNC] merged checkpoint signature bundles={merged} up_to_height={local_height}"
            );
        }
    }

    async fn pull_checkpoints(&self) {
        let local_height = self.engine.get_stats().height;
        let mut best_height = local_height;
        for _ in 0..2 {
            match self.request_sync(SyncRequestKind::BlockHeight).await {
                Ok(SyncResponseKind::BlockHeight(Some(h))) if h > best_height => best_height = h,
                _ => {}
            }
        }
        if best_height <= local_height {
            return;
        }
        let target = best_height.min(local_height + MAX_PULL_CHECKPOINTS_PER_TICK as u64);
        let mut next = local_height + 1;
        let mut manifest_items: std::collections::BTreeMap<u64, CheckpointArtifactItem> =
            BTreeMap::new();
        if next <= target {
            let manifest_limit = ((target - next + 1) as usize).clamp(1, 128);
            match self
                .request_sync_with_retry(SyncRequestKind::CheckpointArtifactManifest {
                    start_height: next,
                    limit: manifest_limit,
                })
                .await
            {
                Ok(SyncResponseKind::CheckpointArtifactManifest(manifest)) => {
                    let expected =
                        Self::checkpoint_manifest_digest(manifest.start_height, &manifest.items);
                    if expected != manifest.manifest_digest {
                        self.sec_metric("manifest_mismatch");
                        warn!("[PULL] Checkpoint artifact manifest digest mismatch");
                        return;
                    }
                    for (expected_h, item) in (manifest.start_height..).zip(manifest.items.iter()) {
                        if item.height != expected_h
                            || item.checkpoint_hash.len() != 64
                            || item.state_root.len() != 64
                        {
                            self.sec_metric("manifest_mismatch");
                            warn!("[PULL] Invalid checkpoint artifact manifest from peer");
                            return;
                        }
                        manifest_items.insert(item.height, item.clone());
                    }
                    if let Ok(bytes) = bcs::to_bytes(&manifest) {
                        Self::persist_manifest_bytes(
                            &format!(
                                "checkpoint_manifest_{}_{}.bcs",
                                manifest.start_height,
                                manifest.items.len()
                            ),
                            &bytes,
                        );
                    }
                    info!(
                        "[PULL] Verified checkpoint artifact manifest start={} count={}",
                        manifest.start_height,
                        manifest.items.len()
                    );
                }
                Ok(_) => {
                    warn!("[PULL] Unexpected response for checkpoint artifact manifest");
                    return;
                }
                Err(e) => {
                    warn!("[PULL] manifest preflight failed: {e:#}");
                    return;
                }
            }
        }
        while next <= target {
            if !manifest_items.contains_key(&next) {
                let manifest_limit = ((target - next + 1) as usize).clamp(1, 128);
                match self
                    .request_sync_with_retry(SyncRequestKind::CheckpointArtifactManifest {
                        start_height: next,
                        limit: manifest_limit,
                    })
                    .await
                {
                    Ok(SyncResponseKind::CheckpointArtifactManifest(manifest)) => {
                        let expected = Self::checkpoint_manifest_digest(
                            manifest.start_height,
                            &manifest.items,
                        );
                        if expected != manifest.manifest_digest {
                            self.sec_metric("manifest_mismatch");
                            warn!("[PULL] Checkpoint artifact manifest digest mismatch");
                            return;
                        }
                        for (expected_h, item) in
                            (manifest.start_height..).zip(manifest.items.iter())
                        {
                            if item.height != expected_h
                                || item.checkpoint_hash.len() != 64
                                || item.state_root.len() != 64
                            {
                                self.sec_metric("manifest_mismatch");
                                warn!("[PULL] Invalid checkpoint artifact manifest from peer");
                                return;
                            }
                            manifest_items.insert(item.height, item.clone());
                        }
                        if let Ok(bytes) = bcs::to_bytes(&manifest) {
                            Self::persist_manifest_bytes(
                                &format!(
                                    "checkpoint_manifest_{}_{}.bcs",
                                    manifest.start_height,
                                    manifest.items.len()
                                ),
                                &bytes,
                            );
                        }
                    }
                    Ok(_) => {
                        warn!("[PULL] Unexpected response for checkpoint artifact manifest");
                        return;
                    }
                    Err(e) => {
                        warn!("[PULL] manifest preflight failed: {e:#}");
                        return;
                    }
                }
            }
            let remaining = (target - next + 1) as usize;
            let batch_limit = remaining.clamp(1, 64);
            let mut blocks = match self
                .request_sync_with_retry(SyncRequestKind::FullBlockRange {
                    start_height: next,
                    limit: batch_limit,
                })
                .await
            {
                Ok(SyncResponseKind::FullBlockRange(blocks)) if !blocks.is_empty() => blocks,
                _ => match self
                    .request_sync_with_retry(SyncRequestKind::FullBlock { height: next })
                    .await
                {
                    Ok(SyncResponseKind::FullBlock(Some(block))) => vec![block],
                    _ => break,
                },
            };
            blocks.sort_by_key(|b| b.height);
            let mut progressed = false;
            for block in blocks {
                if block.height != next {
                    break;
                }
                let h = block.height;
                if let Some(expected) = manifest_items.get(&h) {
                    if block.hash != expected.checkpoint_hash
                        || block.state_root != expected.state_root
                    {
                        warn!(
                            height = h,
                            "[PULL] Block does not match checkpoint artifact manifest"
                        );
                        return;
                    }
                } else {
                    warn!(
                        height = h,
                        "[PULL] Missing checkpoint artifact manifest entry for block"
                    );
                    return;
                }
                let sig_height = block.height;
                let sig_hash = block.hash.clone();
                let sigs = block.signatures.clone();
                let _ = self
                    .run_engine_blocking(move |engine| {
                        let _ = engine.merge_checkpoint_signatures(sig_height, &sig_hash, &sigs);
                        Ok::<(), anyhow::Error>(())
                    })
                    .await;
                match checkpoint_from_full_block(&block) {
                    Ok(checkpoint) => {
                        let expected_hash = block.hash.clone();
                        let expected_root = block.state_root.clone();
                        let applied = self
                            .run_engine_blocking(move |engine| {
                                engine.verify_checkpoint_quorum(&checkpoint)?;
                                // bind checkpoint payload to manifest/fetched block identity
                                if hex::encode(checkpoint.hash()?) != expected_hash {
                                    return Err(anyhow!("checkpoint hash mismatch manifest/block"));
                                }
                                if hex::encode(&checkpoint.state_root) != expected_root {
                                    return Err(anyhow!(
                                        "checkpoint state_root mismatch manifest/block"
                                    ));
                                }
                                engine.apply_checkpoint(checkpoint)
                            })
                            .await;
                        match applied {
                            Ok(()) => {
                                info!("[PULL] Applied certified checkpoint height={h}");
                                next += 1;
                                progressed = true;
                            }
                            Err(e) => {
                                self.sec_metric("quorum_reject");
                                warn!("[PULL] Rejected pulled checkpoint height={h}: {e:#}");
                                return;
                            }
                        }
                    }
                    Err(e) => {
                        warn!("[PULL] Invalid pulled block height={h}: {e:#}");
                        return;
                    }
                }
            }
            if !progressed {
                break;
            }
        }
    }

    async fn verify_state_snapshot(&self) {
        let local_height = self.engine.get_stats().height;
        if local_height == 0 {
            return;
        }
        let max_peer = self.max_eligible_peer_height();
        if max_peer > local_height {
            return;
        }
        let resp = match self
            .request_sync_with_retry(SyncRequestKind::StateSnapshot { height: Some(local_height) })
            .await
        {
            Ok(r) => r,
            Err(_) => return,
        };
        let Some(snapshot) = (match resp {
            SyncResponseKind::StateSnapshot(s) => s,
            _ => return,
        }) else {
            return;
        };
        let local_root = self.engine.latest_checkpoint_state_root_hex();
        let local_hash = self.engine.latest_checkpoint_hash_hex();
        if snapshot.height == local_height
            && (snapshot.state_root != local_root || snapshot.checkpoint_hash != local_hash)
        {
            warn!(
                security_event = "state_snapshot_mismatch",
                height = local_height,
                "State snapshot mismatch against peer"
            );
            return;
        }
        let hash_bytes =
            match decode_hex_exact("snapshot checkpoint hash", &snapshot.checkpoint_hash, 32) {
                Ok(b) => b,
                Err(e) => {
                    warn!("[SYNC] invalid state snapshot checkpoint hash: {e:#}");
                    return;
                }
            };
        if snapshot.height > 0 {
            let verify = self
                .run_engine_blocking(move |engine| {
                    engine.verify_checkpoint_quorum_for_hash(
                        snapshot.height,
                        &hash_bytes,
                        &snapshot.checkpoint_signatures,
                    )
                })
                .await;
            if let Err(e) = verify {
                self.sec_metric("quorum_reject");
                warn!(
                    security_event = "state_snapshot_quorum_reject",
                    height = snapshot.height,
                    "{e:#}"
                );
            }
        }
    }

    async fn sync_object_snapshot_probe(&self) {
        let mut cursor: Option<String> = None;
        let mut pages = 0usize;
        let mut total_objects = 0usize;
        while pages < 4 {
            let req = SyncRequestKind::ObjectSnapshot {
                owner: None,
                type_filter: None,
                cursor: cursor.clone(),
                limit: 100,
            };
            let resp = match self.request_sync_with_retry(req).await {
                Ok(r) => r,
                Err(_) => return,
            };
            let page = match resp {
                SyncResponseKind::ObjectSnapshot(p) => p,
                _ => return,
            };
            let expected = Self::object_page_digest(
                page.height,
                &page.state_root,
                &page.checkpoint_hash,
                &cursor,
                &page.objects,
            );
            if expected != page.page_digest {
                warn!("[SYNC] Object snapshot page digest mismatch; dropping peer response");
                return;
            }
            let local_height = self.engine.get_stats().height;
            let local_root = self.engine.latest_checkpoint_state_root_hex();
            let local_hash = self.engine.latest_checkpoint_hash_hex();
            let matches_local = page.height == local_height
                && page.state_root == local_root
                && page.checkpoint_hash == local_hash;
            if page.height == local_height && !matches_local {
                warn!(
                    "[SYNC] Object snapshot page does not match local certified checkpoint state"
                );
                return;
            }
            let hash_bytes = match decode_hex_exact(
                "object snapshot checkpoint hash",
                &page.checkpoint_hash,
                32,
            ) {
                Ok(b) => b,
                Err(e) => {
                    warn!("[SYNC] invalid object snapshot checkpoint hash: {e:#}");
                    return;
                }
            };
            let sigs = page.checkpoint_signatures.clone();
            let seq = page.height;
            if page.height > 0 {
                let verify = self
                    .run_engine_blocking(move |engine| {
                        engine.verify_checkpoint_quorum_for_hash(seq, &hash_bytes, &sigs)
                    })
                    .await;
                if let Err(e) = verify {
                    self.sec_metric("quorum_reject");
                    warn!(
                        security_event = "object_snapshot_quorum_reject",
                        height = page.height,
                        "{e:#}"
                    );
                    return;
                }
            }
            total_objects += page.objects.len();
            pages += 1;
            match page.next_cursor {
                Some(next) if cursor.as_deref() != Some(next.as_str()) => cursor = Some(next),
                _ => break,
            }
        }
        if pages > 0 {
            debug!("[SYNC] Object snapshot probe completed pages={pages} objects={total_objects}");
        }
    }

    fn ranked_sync_peers(&self) -> Vec<libp2p_identity::PeerId> {
        let now = Self::now_ms();
        let local_height = self.engine.get_stats().height;
        let health = self.peer_health_guard();
        let heights = self.peer_heights_guard().clone();
        let caps = self.peer_caps_guard().clone();
        let mut candidates: Vec<(String, i64)> = heights
            .into_iter()
            .map(|(peer, h)| {
                let cap = caps.get(&peer).cloned().unwrap_or_default();
                let score = health.score_for(
                    &peer,
                    super::peer_health::PeerScoreInput {
                        now_ms: now,
                        peer_height: h,
                        local_height,
                        is_authority_mapped: self.peer_authorities.contains_key(&peer),
                        supports_range_sync: cap.supports_range_sync,
                        supports_state_snapshot: cap.supports_state_snapshot,
                        supports_object_snapshot: cap.supports_object_snapshot,
                        sync_protocol_version: cap.sync_protocol_version,
                    },
                );
                (peer, score)
            })
            .collect();
        candidates.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        let authorities_only = self.security.sync_requires_authority();
        let mut out = Vec::new();
        for (peer_id, _score) in candidates {
            if authorities_only && !self.peer_authorities.contains_key(&peer_id) {
                continue;
            }
            if health.is_backed_off(&peer_id, now) {
                continue;
            }
            if let Ok(pid) = peer_id.parse::<libp2p_identity::PeerId>() {
                out.push(pid);
            }
        }
        out
    }

    fn select_sync_peer(&self) -> anyhow::Result<libp2p_identity::PeerId> {
        self.ranked_sync_peers()
            .into_iter()
            .next()
            .ok_or_else(|| anyhow!("no eligible sync peer discovered"))
    }

    async fn request_sync_with_retry(
        &self,
        kind: SyncRequestKind,
    ) -> anyhow::Result<SyncResponseKind> {
        let peers = self.ranked_sync_peers();
        if peers.is_empty() {
            return Err(anyhow!("no eligible sync peer discovered"));
        }
        let mut last_err = None;
        let attempts = peers.len().min(MAX_SYNC_RETRIES.max(1));
        for peer in peers.into_iter().take(attempts) {
            match self.request_sync_from_peer(peer, kind.clone()).await {
                Ok(r) => return Ok(r),
                Err(e) => last_err = Some(e),
            }
        }
        Err(last_err.unwrap_or_else(|| anyhow!("sync request failed")))
    }

    pub async fn submit_transaction_to_peer(&self, tx_bcs: Vec<u8>) -> anyhow::Result<()> {
        let resp =
            self.request_sync_with_retry(SyncRequestKind::SubmitTransaction { tx_bcs }).await?;
        match resp {
            SyncResponseKind::SubmitTransactionAck { accepted: true, .. } => Ok(()),
            SyncResponseKind::SubmitTransactionAck { accepted: false, error } => {
                Err(anyhow!(error.unwrap_or_else(|| "transaction rejected".to_string())))
            }
            SyncResponseKind::Error(e) => Err(anyhow!(e)),
            _ => Err(anyhow!("unexpected sync response")),
        }
    }

    pub async fn broadcast_dag_vertex(&self, vertex: kanari_core::DagVertex) -> anyhow::Result<()> {
        let mut accepted = 0usize;
        let mut rejected = 0usize;
        for (peer, response) in self
            .broadcast_sync_request(SyncRequestKind::SubmitDagVertex { vertex: vertex.clone() }, 16)
            .await
        {
            match response {
                Ok(SyncResponseKind::SubmitDagVertexAck { accepted: true, .. }) => {
                    accepted = accepted.saturating_add(1);
                }
                Ok(SyncResponseKind::SubmitDagVertexAck { accepted: false, error }) => {
                    rejected = rejected.saturating_add(1);
                    warn!(
                        "[SYNC] DAG vertex push rejected by {} round={} err={}",
                        peer,
                        vertex.round,
                        error.unwrap_or_else(|| "unknown".to_string())
                    );
                }
                Ok(other) => {
                    rejected = rejected.saturating_add(1);
                    warn!(
                        "[SYNC] unexpected DAG vertex ack from {} round={} {:?}",
                        peer,
                        vertex.round,
                        std::mem::discriminant(&other)
                    );
                }
                Err(error) => {
                    rejected = rejected.saturating_add(1);
                    warn!(
                        "[SYNC] DAG vertex push failed to {} round={} err={error:#}",
                        peer, vertex.round
                    );
                }
            }
        }
        if accepted > 0 {
            metrics::counter(
                "kanari_node_sync_dag_vertex_push_accepted_total",
                "DAG vertices accepted by remote authorities",
            )
            .inc_by(accepted as u64);
        }
        if rejected > 0 {
            metrics::counter(
                "kanari_node_sync_dag_vertex_push_rejected_total",
                "DAG vertices rejected or failed by remote authorities",
            )
            .inc_by(rejected as u64);
        }
        Ok(())
    }

    async fn request_sync(&self, kind: SyncRequestKind) -> anyhow::Result<SyncResponseKind> {
        let peer = self.select_sync_peer()?;
        self.request_sync_from_peer(peer, kind).await
    }

    async fn request_sync_from_peer(
        &self,
        peer: libp2p_identity::PeerId,
        kind: SyncRequestKind,
    ) -> anyhow::Result<SyncResponseKind> {
        if self.pending_sync_guard().len() >= MAX_INFLIGHT_SYNC_REQUESTS {
            return Err(anyhow!("sync backpressure: too many inflight requests"));
        }
        let request_id = self.next_request_id.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = oneshot::channel();
        self.pending_sync_guard().insert(request_id, tx);
        let request = SyncRequestMsg {
            protocol_version: crate::p2p::protocol::SYNC_PROTOCOL_VERSION,
            request_id,
            requester_peer_id: self.local_peer_id.clone(),
            kind,
        };
        let cmd_tx =
            self.sync_cmd_tx.lock().unwrap_or_else(|e| e.into_inner()).clone().ok_or_else(
                || {
                    self.pending_sync_guard().remove(&request_id);
                    anyhow!("sync transport not configured (P2P request-response channel missing)")
                },
            )?;
        let started = std::time::Instant::now();
        match tokio::time::timeout(
            Duration::from_secs(5),
            cmd_tx.send(crate::p2p::SyncCommand::SendRequest { peer, request }),
        )
        .await
        {
            Ok(Ok(())) => {}
            Ok(Err(_)) => {
                self.pending_sync_guard().remove(&request_id);
                self.peer_health_guard().record_failure(&peer.to_string(), Self::now_ms());
                return Err(anyhow!("sync command channel closed"));
            }
            Err(_) => {
                self.pending_sync_guard().remove(&request_id);
                self.peer_health_guard().record_timeout(&peer.to_string(), Self::now_ms());
                return Err(anyhow!("sync command send timed out"));
            }
        }
        match tokio::time::timeout(SYNC_REQUEST_TIMEOUT, rx).await {
            Ok(Ok(resp)) => {
                self.peer_health_guard().record_success(
                    &peer.to_string(),
                    Self::now_ms(),
                    started.elapsed().as_millis() as u64,
                );
                Ok(resp)
            }
            Ok(Err(_)) => {
                self.pending_sync_guard().remove(&request_id);
                self.peer_health_guard().record_failure(&peer.to_string(), Self::now_ms());
                Err(anyhow!("sync response channel closed"))
            }
            Err(_) => {
                self.pending_sync_guard().remove(&request_id);
                self.peer_health_guard().record_timeout(&peer.to_string(), Self::now_ms());
                Err(anyhow!("sync request timed out"))
            }
        }
    }

    pub async fn handle_sync_inbound(&self, inbound: crate::p2p::SyncInbound) {
        match inbound {
            crate::p2p::SyncInbound::Request { peer, request, channel } => {
                if request.protocol_version != crate::p2p::protocol::SYNC_PROTOCOL_VERSION {
                    let response = SyncResponseMsg {
                        protocol_version: crate::p2p::protocol::SYNC_PROTOCOL_VERSION,
                        request_id: request.request_id,
                        requester_peer_id: request.requester_peer_id.clone(),
                        kind: SyncResponseKind::Error(
                            "unsupported sync protocol version".to_string(),
                        ),
                    };
                    let cmd_tx = self.sync_cmd_tx.lock().unwrap_or_else(|e| e.into_inner()).clone();
                    if let Some(tx) = cmd_tx {
                        let _ = tx
                            .send(crate::p2p::SyncCommand::SendResponse { channel, response })
                            .await;
                    }
                    return;
                }
                if !self.allow_inbound_request(&peer.to_string(), &request.kind) {
                    let response = SyncResponseMsg {
                        protocol_version: crate::p2p::protocol::SYNC_PROTOCOL_VERSION,
                        request_id: request.request_id,
                        requester_peer_id: request.requester_peer_id.clone(),
                        kind: SyncResponseKind::Error("rate limited".to_string()),
                    };
                    let cmd_tx = self.sync_cmd_tx.lock().unwrap_or_else(|e| e.into_inner()).clone();
                    if let Some(tx) = cmd_tx {
                        let _ = tx
                            .send(crate::p2p::SyncCommand::SendResponse { channel, response })
                            .await;
                    }
                    return;
                }
                let response_kind = match request.kind {
                    SyncRequestKind::BlockHeight => self
                        .run_engine_blocking(|engine| {
                            Ok(SyncResponseKind::BlockHeight(Some(engine.get_stats().height)))
                        })
                        .await
                        .unwrap_or_else(|e| SyncResponseKind::Error(e.to_string())),
                    SyncRequestKind::FullBlock { height } => self
                        .run_engine_blocking(move |engine| {
                            Ok(SyncResponseKind::FullBlock(engine.get_full_block(height)))
                        })
                        .await
                        .unwrap_or_else(|e| SyncResponseKind::Error(e.to_string())),
                    SyncRequestKind::FullBlockRange { start_height, limit } => self
                        .run_engine_blocking(move |engine| {
                            let limit = limit.clamp(1, 128);
                            let mut blocks = Vec::new();
                            for h in start_height..start_height.saturating_add(limit as u64) {
                                match engine.get_full_block(h) {
                                    Some(b) => blocks.push(b),
                                    None => break,
                                }
                            }
                            Ok(SyncResponseKind::FullBlockRange(blocks))
                        })
                        .await
                        .unwrap_or_else(|e| SyncResponseKind::Error(e.to_string())),
                    SyncRequestKind::CheckpointArtifactManifest { start_height, limit } => self
                        .run_engine_blocking(move |engine| {
                            let limit = limit.clamp(1, 256);
                            let mut items = Vec::new();
                            for h in start_height..start_height.saturating_add(limit as u64) {
                                let Some(block) = engine.get_full_block(h) else {
                                    break;
                                };
                                items.push(CheckpointArtifactItem {
                                    height: h,
                                    checkpoint_hash: block.hash.clone(),
                                    state_root: block.state_root.clone(),
                                });
                            }
                            let manifest_digest =
                                SyncManager::checkpoint_manifest_digest(start_height, &items);
                            Ok(SyncResponseKind::CheckpointArtifactManifest(
                                CheckpointArtifactManifest { start_height, items, manifest_digest },
                            ))
                        })
                        .await
                        .unwrap_or_else(|e| SyncResponseKind::Error(e.to_string())),
                    SyncRequestKind::DagVerticesThroughRound { round, limit } => self
                        .run_engine_blocking(move |engine| {
                            // Peer-supplied limit: clamp to the same bound the
                            // honest pull client uses, otherwise one request
                            // can force materializing the whole vertex history
                            // into a single response.
                            let limit = limit.clamp(1, 1024);
                            Ok(SyncResponseKind::DagVerticesThroughRound(
                                engine.dag_vertices_through_round_for_sync_bounded(
                                    round,
                                    limit,
                                    MAX_DAG_SYNC_RESPONSE_BYTES,
                                )?,
                            ))
                        })
                        .await
                        .unwrap_or_else(|e| SyncResponseKind::Error(e.to_string())),
                    SyncRequestKind::DagVerticesByReferences { references } => self
                        .run_engine_blocking(move |engine| {
                            if references.len() > MAX_DAG_PARENT_REFERENCES
                                || references.iter().any(|(authority, round, _)| {
                                    authority.len() > 128 || *round == 0
                                })
                            {
                                return Ok(SyncResponseKind::Error(
                                    "invalid DAG parent reference request".to_string(),
                                ));
                            }
                            Ok(SyncResponseKind::DagVerticesByReferences(
                                engine.dag_vertices_for_references_for_sync_bounded(
                                    &references,
                                    MAX_DAG_PARENT_REFERENCES,
                                    MAX_DAG_SYNC_RESPONSE_BYTES,
                                )?,
                            ))
                        })
                        .await
                        .unwrap_or_else(|e| SyncResponseKind::Error(e.to_string())),
                    SyncRequestKind::StateSnapshot { height } => self
                        .run_engine_blocking(move |engine| {
                            let stats = engine.get_stats();
                            let h = height.unwrap_or(stats.height);
                            let Some(block) = engine.get_full_block(h) else {
                                return Ok(SyncResponseKind::StateSnapshot(None));
                            };
                            Ok(SyncResponseKind::StateSnapshot(Some(StateSnapshotData {
                                height: h,
                                state_root: block.state_root.clone(),
                                checkpoint_hash: block.hash.clone(),
                                total_transactions: stats.total_transactions,
                                checkpoint_signatures: block.signatures.clone(),
                            })))
                        })
                        .await
                        .unwrap_or_else(|e| SyncResponseKind::Error(e.to_string())),
                    SyncRequestKind::ObjectSnapshot { owner, type_filter, cursor, limit } => self
                        .run_engine_blocking(move |engine| {
                            if !SyncManager::valid_snapshot_cursor(&cursor)
                                || !SyncManager::valid_filter(&owner, 128)
                                || !SyncManager::valid_filter(&type_filter, 256)
                            {
                                return Ok(SyncResponseKind::Error(
                                    "invalid object snapshot request".to_string(),
                                ));
                            }
                            let limit = Some(limit.clamp(1, 100));
                            let (objects, next_cursor) = engine.query_objects_paged(
                                owner.as_deref(),
                                None,
                                type_filter.as_deref(),
                                None,
                                None,
                                limit,
                                cursor.as_deref(),
                            )?;
                            if !SyncManager::valid_snapshot_cursor(&next_cursor) {
                                return Ok(SyncResponseKind::Error(
                                    "invalid object snapshot cursor".to_string(),
                                ));
                            }
                            let height = engine.get_stats().height;
                            let state_root = engine.latest_checkpoint_state_root_hex();
                            let checkpoint_hash = engine.latest_checkpoint_hash_hex();
                            let page_digest = SyncManager::object_page_digest(
                                height,
                                &state_root,
                                &checkpoint_hash,
                                &cursor,
                                &objects,
                            );
                            let checkpoint_signatures = engine
                                .get_full_block(height)
                                .map(|b| b.signatures)
                                .unwrap_or_default();
                            Ok(SyncResponseKind::ObjectSnapshot(ObjectSnapshotData {
                                height,
                                state_root,
                                checkpoint_hash,
                                objects,
                                next_cursor,
                                page_digest,
                                checkpoint_signatures,
                            }))
                        })
                        .await
                        .unwrap_or_else(|e| SyncResponseKind::Error(e.to_string())),
                    SyncRequestKind::CheckpointSignatures { start_height, limit } => self
                        .run_engine_blocking(move |engine| {
                            let limit = limit.clamp(1, 256);
                            let mut out = Vec::new();
                            for h in start_height..start_height.saturating_add(limit as u64) {
                                let Some(block) = engine.get_full_block(h) else {
                                    break;
                                };
                                out.push(crate::p2p::protocol::CheckpointSignatureBundle {
                                    height: h,
                                    checkpoint_hash: block.hash.clone(),
                                    signatures: block.signatures.clone(),
                                });
                            }
                            Ok(SyncResponseKind::CheckpointSignatures(out))
                        })
                        .await
                        .unwrap_or_else(|e| SyncResponseKind::Error(e.to_string())),
                    SyncRequestKind::ObjectSnapshotArtifactManifest { height, page_limit } => self
                        .run_engine_blocking(move |engine| {
                            let stats = engine.get_stats();
                            let h = height.unwrap_or(stats.height);
                            let Some(_block) = engine.get_full_block(h) else {
                                return Ok(SyncResponseKind::Error(
                                    "snapshot height not found".to_string(),
                                ));
                            };
                            let state_root = engine.latest_checkpoint_state_root_hex();
                            let checkpoint_hash = engine.latest_checkpoint_hash_hex();
                            let page_limit = page_limit.clamp(1, 1000) as u64;
                            let mut cursor: Option<String> = None;
                            let mut pages = 0u64;
                            loop {
                                let (objs, next) = engine.query_objects_paged(
                                    None,
                                    None,
                                    None,
                                    None,
                                    None,
                                    Some(100),
                                    cursor.as_deref(),
                                )?;
                                if objs.is_empty() && next.is_none() {
                                    break;
                                }
                                pages += 1;
                                if pages >= page_limit {
                                    break;
                                }
                                match next {
                                    Some(n) if cursor.as_deref() != Some(n.as_str()) => {
                                        cursor = Some(n)
                                    }
                                    _ => break,
                                }
                            }
                            let manifest_digest = SyncManager::object_manifest_digest(
                                h,
                                &state_root,
                                &checkpoint_hash,
                                pages,
                            );
                            let checkpoint_signatures =
                                engine.get_full_block(h).map(|b| b.signatures).unwrap_or_default();
                            Ok(SyncResponseKind::ObjectSnapshotArtifactManifest(
                                ObjectSnapshotArtifactManifest {
                                    height: h,
                                    state_root,
                                    checkpoint_hash,
                                    expected_pages: pages,
                                    manifest_digest,
                                    checkpoint_signatures,
                                },
                            ))
                        })
                        .await
                        .unwrap_or_else(|e| SyncResponseKind::Error(e.to_string())),
                    SyncRequestKind::SubmitCheckpointSignatures { bundle } => {
                        let peer_s = peer.to_string();
                        let is_mapped_authority = self.peer_authorities.contains_key(&peer_s);
                        let valid_bundle = bundle.checkpoint_hash.len() == 64
                            && bundle.signatures.len() <= 256
                            && bundle.signatures.values().all(|sig| sig.len() == 64);
                        if !is_mapped_authority {
                            self.sec_metric("unauthorized_submit");
                            warn!(security_event = "cert_submit_unauthorized_peer", peer = %peer_s, "Rejected SubmitCheckpointSignatures from unmapped peer");
                            SyncResponseKind::SubmitCheckpointSignaturesAck {
                                accepted: false,
                                error: Some("unauthorized peer".to_string()),
                            }
                        } else if !valid_bundle {
                            self.sec_metric("manifest_mismatch");
                            warn!(
                                security_event = "invalid_checkpoint_signature_bundle",
                                peer = %peer_s,
                                "Rejected malformed checkpoint signature bundle"
                            );
                            SyncResponseKind::SubmitCheckpointSignaturesAck {
                                accepted: false,
                                error: Some("invalid checkpoint signature bundle".to_string()),
                            }
                        } else {
                            let height = bundle.height;
                            let hash = bundle.checkpoint_hash.clone();
                            let sigs = bundle.signatures.clone();
                            let res = self
                                .run_engine_blocking(move |engine| {
                                    let status = engine.merge_or_buffer_checkpoint_signatures(
                                        height, &hash, &sigs,
                                    )?;
                                    match status {
                                        "merged" | "buffered" | "duplicate" => Ok(status),
                                        "store_unavailable" => {
                                            anyhow::bail!("checkpoint signature store unavailable")
                                        }
                                        other => anyhow::bail!(
                                            "checkpoint signature merge failed: {other}"
                                        ),
                                    }
                                })
                                .await;
                            match res {
                                Ok(_status) => SyncResponseKind::SubmitCheckpointSignaturesAck {
                                    accepted: true,
                                    error: None,
                                },
                                Err(e) => SyncResponseKind::SubmitCheckpointSignaturesAck {
                                    accepted: false,
                                    error: Some(e.to_string()),
                                },
                            }
                        }
                    }
                    SyncRequestKind::SubmitDagVertex { vertex } => {
                        let peer_s = peer.to_string();
                        if !self.peer_authorities.contains_key(&peer_s) {
                            self.sec_metric("unauthorized_submit");
                            warn!(security_event = "dag_vertex_submit_unauthorized_peer", peer = %peer_s, "Rejected SubmitDagVertex from unmapped peer");
                            SyncResponseKind::SubmitDagVertexAck {
                                accepted: false,
                                error: Some("unauthorized peer".to_string()),
                            }
                        } else if vertex.transactions.len() > MAX_DAG_VERTEX_TRANSACTIONS {
                            SyncResponseKind::SubmitDagVertexAck {
                                accepted: false,
                                error: Some("invalid DAG vertex payload".to_string()),
                            }
                        } else {
                            match self
                                .run_engine_blocking(move |engine| {
                                    engine.add_network_dag_vertex(vertex)
                                })
                                .await
                            {
                                Ok(_) => SyncResponseKind::SubmitDagVertexAck {
                                    accepted: true,
                                    error: None,
                                },
                                Err(error) => SyncResponseKind::SubmitDagVertexAck {
                                    accepted: false,
                                    error: Some(error.to_string()),
                                },
                            }
                        }
                    }
                    SyncRequestKind::SecurityPolicy => {
                        SyncResponseKind::SecurityPolicy { digest: self.security.policy_digest() }
                    }
                    SyncRequestKind::SubmitTransaction { tx_bcs } => {
                        let peer_s = peer.to_string();
                        let is_mapped_authority = self.peer_authorities.contains_key(&peer_s);
                        if !is_mapped_authority {
                            warn!(security_event = "submit_tx_unauthorized_peer", peer = %peer_s, "Rejected SubmitTransaction from unmapped peer");
                            SyncResponseKind::SubmitTransactionAck {
                                accepted: false,
                                error: Some(
                                    "unauthorized peer for transaction submission".to_string(),
                                ),
                            }
                        } else if tx_bcs.len() > 2 * 1024 * 1024 {
                            SyncResponseKind::SubmitTransactionAck {
                                accepted: false,
                                error: Some("tx too large".to_string()),
                            }
                        } else {
                            self.run_engine_blocking(move |engine| {
                                let tx = bcs::from_bytes::<
                                    kanari_types::transaction::SignedTransaction,
                                >(&tx_bcs)?;
                                engine.submit_transactions_batch(vec![tx])?;
                                Ok(SyncResponseKind::SubmitTransactionAck {
                                    accepted: true,
                                    error: None,
                                })
                            })
                            .await
                            .unwrap_or_else(|e| {
                                SyncResponseKind::SubmitTransactionAck {
                                    accepted: false,
                                    error: Some(e.to_string()),
                                }
                            })
                        }
                    }
                };
                let response = SyncResponseMsg {
                    protocol_version: crate::p2p::protocol::SYNC_PROTOCOL_VERSION,
                    request_id: request.request_id,
                    requester_peer_id: request.requester_peer_id,
                    kind: response_kind,
                };
                let cmd_tx = self.sync_cmd_tx.lock().unwrap_or_else(|e| e.into_inner()).clone();
                if let Some(tx) = cmd_tx {
                    let _ =
                        tx.send(crate::p2p::SyncCommand::SendResponse { channel, response }).await;
                }
            }
            crate::p2p::SyncInbound::Response { peer, response } => {
                let peer_s = peer.to_string();
                if response.protocol_version != crate::p2p::protocol::SYNC_PROTOCOL_VERSION {
                    self.peer_health_guard().record_failure(&peer_s, Self::now_ms());
                    return;
                }
                if response.requester_peer_id == self.local_peer_id {
                    let kind = response.kind;
                    self.observe_peer_response(&peer_s, &kind);
                    if let Some(tx) = self.pending_sync_guard().remove(&response.request_id) {
                        let _ = tx.send(kind);
                    }
                    self.peer_health_guard().record_success(&peer_s, Self::now_ms(), 0);
                }
            }
            crate::p2p::SyncInbound::Failure { peer, error } => {
                let peer_s = peer.to_string();
                warn!("[SYNC] request failed with {peer}: {error}");
                self.peer_health_guard().record_failure(&peer_s, Self::now_ms());
                self.peer_heights_guard().entry(peer_s).or_insert(0);
            }
            crate::p2p::SyncInbound::PeerSeen { peer } => {
                let peer_s = peer.to_string();
                self.peer_heights_guard().entry(peer_s.clone()).or_insert(0);
                self.peer_caps_guard().entry(peer_s).or_insert(PeerCaps {
                    supports_range_sync: true,
                    supports_state_snapshot: true,
                    supports_object_snapshot: true,
                    sync_protocol_version: crate::p2p::protocol::SYNC_PROTOCOL_VERSION,
                });
                // push-like cert exchange on peer discovery
                let local_height = self.engine.get_stats().height;
                if local_height > 0
                    && let Some(block) = self.engine.get_full_block(local_height)
                {
                    let bundle = crate::p2p::protocol::CheckpointSignatureBundle {
                        height: block.height,
                        checkpoint_hash: block.hash,
                        signatures: block.signatures,
                    };
                    let _ = self
                        .request_sync_from_peer(
                            peer,
                            SyncRequestKind::SubmitCheckpointSignatures { bundle },
                        )
                        .await;
                }
                if let Ok(SyncResponseKind::SecurityPolicy { digest }) =
                    self.request_sync_from_peer(peer, SyncRequestKind::SecurityPolicy).await
                {
                    let local = self.security.policy_digest();
                    if digest != local {
                        self.sec_metric("policy_mismatch");
                        warn!(
                            security_event = "security_policy_mismatch",
                            peer = %peer,
                            local = %local,
                            remote = %digest,
                            "Authority peers are using different sync security policies"
                        );
                    }
                }
            }
        }
    }

    async fn run_engine_blocking<T, F>(&self, operation: F) -> anyhow::Result<T>
    where
        T: Send + 'static,
        F: FnOnce(Arc<BlockchainEngine>) -> anyhow::Result<T> + Send + 'static,
    {
        let engine = Arc::clone(&self.engine);
        tokio::task::spawn_blocking(move || operation(engine))
            .await
            .map_err(|e| anyhow!("engine blocking task failed: {e}"))?
    }

    fn max_eligible_peer_height_with(&self, heights: &BTreeMap<String, u64>) -> u64 {
        heights.values().copied().max().unwrap_or(0)
    }
    fn max_eligible_peer_height(&self) -> u64 {
        let heights = self.peer_heights_guard();
        self.max_eligible_peer_height_with(&heights)
    }

    fn observe_peer_response(&self, peer_id: &str, kind: &SyncResponseKind) {
        let mut observed_height = None;
        let mut caps = self.peer_caps_guard().get(peer_id).cloned().unwrap_or(PeerCaps {
            supports_range_sync: true,
            supports_state_snapshot: true,
            supports_object_snapshot: true,
            sync_protocol_version: crate::p2p::protocol::SYNC_PROTOCOL_VERSION,
        });
        match kind {
            SyncResponseKind::BlockHeight(Some(h)) => observed_height = Some(*h),
            SyncResponseKind::FullBlock(Some(b)) => observed_height = Some(b.height),
            SyncResponseKind::FullBlockRange(blocks) => {
                caps.supports_range_sync = true;
                observed_height = blocks.iter().map(|b| b.height).max();
            }
            SyncResponseKind::CheckpointArtifactManifest(m) => {
                caps.supports_range_sync = true;
                observed_height = m.items.iter().map(|i| i.height).max();
            }
            SyncResponseKind::StateSnapshot(Some(s)) => {
                caps.supports_state_snapshot = true;
                observed_height = Some(s.height);
            }
            SyncResponseKind::ObjectSnapshot(s) => {
                caps.supports_object_snapshot = true;
                observed_height = Some(s.height);
            }
            _ => {}
        }
        self.peer_caps_guard().insert(peer_id.to_string(), caps);
        if let Some(h) = observed_height {
            let max_plausible =
                self.engine.get_stats().height.saturating_add(MAX_PLAUSIBLE_PEER_LEAD);
            if h <= max_plausible {
                self.peer_heights_guard().insert(peer_id.to_string(), h);
            }
        }
    }
}

pub(crate) fn checkpoint_from_full_block(full: &FullBlockData) -> anyhow::Result<Checkpoint> {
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
#[path = "../../tests/unit/sync_tests.rs"]
mod tests;
