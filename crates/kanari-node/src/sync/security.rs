use std::collections::BTreeMap;
use std::sync::Mutex;

use tracing::warn;

use super::metrics::SyncSecurityMetrics;
use crate::p2p::SyncRequestKind;

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct SyncSecurityConfig {
    pub max_total_per_sec: u32,
    pub max_submit_per_sec: u32,
    pub max_heavy_per_sec: u32,
    pub ban_base_secs: u64,
    pub ban_max_secs: u64,
    /// If true, only authority-mapped peers may submit transactions.
    pub submit_requires_authority: bool,
    /// If true, read/sync requests are allowed from any connected peer (still rate-limited).
    pub allow_peer_reads: bool,
    /// Strict outbound allowlist: when true, this node only pulls sync data
    /// from authority-mapped peers (`--peer-authority`). Default false keeps
    /// the ranked any-peer pull behavior; imported data is still verified
    /// against committee signatures either way.
    #[serde(default)]
    pub sync_requires_authority: bool,
}

impl Default for SyncSecurityConfig {
    fn default() -> Self {
        Self {
            max_total_per_sec: 120,
            max_submit_per_sec: 20,
            max_heavy_per_sec: 60,
            ban_base_secs: 5,
            ban_max_secs: 300,
            submit_requires_authority: true,
            allow_peer_reads: true,
            sync_requires_authority: false,
        }
    }
}

fn sync_artifacts_dir() -> std::path::PathBuf {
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

impl SyncSecurityConfig {
    fn config_path() -> std::path::PathBuf {
        sync_artifacts_dir().join("sync_security_policy.json")
    }

    pub fn load_or_default() -> Self {
        let path = Self::config_path();
        match std::fs::read(&path) {
            Ok(bytes) => {
                // No fallback: a corrupt policy file is a startup error, not
                // a reason to silently reset (and overwrite) the policy.
                serde_json::from_slice::<Self>(&bytes).unwrap_or_else(|e| {
                    panic!("invalid sync security policy {}: {e}", path.display())
                })
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                let cfg = Self::default();
                if let Some(parent) = path.parent() {
                    let _ = std::fs::create_dir_all(parent);
                }
                if let Ok(bytes) = serde_json::to_vec_pretty(&cfg) {
                    let _ = std::fs::write(path, bytes);
                }
                cfg
            }
            Err(e) => panic!("cannot read sync security policy {}: {e}", path.display()),
        }
    }
}

#[derive(Debug)]
pub struct SyncSecurityState {
    cfg: SyncSecurityConfig,
    inbound_req_budget: Mutex<BTreeMap<String, (u64, u32, u32, u32)>>, // (window_start_ms,total,submit,heavy)
    inbound_violations: Mutex<BTreeMap<String, (u32, u64)>>,           // (count, ban_until_ms)
    metrics: SyncSecurityMetrics,
}

impl SyncSecurityState {
    pub fn new(cfg: SyncSecurityConfig) -> Self {
        Self {
            cfg,
            inbound_req_budget: Mutex::new(BTreeMap::new()),
            inbound_violations: Mutex::new(BTreeMap::new()),
            metrics: SyncSecurityMetrics::default(),
        }
    }

    fn now_ms() -> u64 {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0)
    }

    pub fn peer_role<'a>(peer_authorities: &BTreeMap<String, String>, peer_id: &str) -> &'a str {
        if peer_authorities.contains_key(peer_id) { "authority" } else { "peer" }
    }

    pub fn is_kind_allowed_for_role(&self, role: &str, kind: &SyncRequestKind) -> bool {
        match kind {
            SyncRequestKind::SubmitTransaction { .. } => {
                !self.cfg.submit_requires_authority || role == "authority"
            }
            SyncRequestKind::SubmitCheckpointSignatures { .. } => role == "authority",
            SyncRequestKind::SubmitDagVertex { .. } => role == "authority",
            SyncRequestKind::SecurityPolicy => role == "authority",
            SyncRequestKind::BlockHeight
            | SyncRequestKind::FullBlock { .. }
            | SyncRequestKind::FullBlockRange { .. }
            | SyncRequestKind::CheckpointArtifactManifest { .. }
            | SyncRequestKind::CheckpointSignatures { .. }
            | SyncRequestKind::DagVerticesThroughRound { .. }
            | SyncRequestKind::DagVerticesByReferences { .. }
            | SyncRequestKind::StateSnapshot { .. }
            | SyncRequestKind::ObjectSnapshot { .. }
            | SyncRequestKind::ObjectSnapshotArtifactManifest { .. } => {
                self.cfg.allow_peer_reads || role == "authority"
            }
        }
    }

    fn request_kind_class(kind: &SyncRequestKind) -> &'static str {
        match kind {
            SyncRequestKind::SubmitTransaction { .. } => "submit_tx",
            SyncRequestKind::SubmitCheckpointSignatures { .. } => "heavy",
            SyncRequestKind::SubmitDagVertex { .. } => "heavy",
            SyncRequestKind::SecurityPolicy => "normal",
            SyncRequestKind::ObjectSnapshot { .. }
            | SyncRequestKind::ObjectSnapshotArtifactManifest { .. }
            | SyncRequestKind::CheckpointSignatures { .. }
            | SyncRequestKind::StateSnapshot { .. }
            | SyncRequestKind::DagVerticesThroughRound { .. }
            | SyncRequestKind::DagVerticesByReferences { .. }
            | SyncRequestKind::FullBlockRange { .. }
            | SyncRequestKind::CheckpointArtifactManifest { .. } => "heavy",
            _ => "normal",
        }
    }

    fn note_violation(&self, peer_id: &str, now: u64) {
        let mut m = self.inbound_violations.lock().unwrap_or_else(|e| e.into_inner());
        let e = m.entry(peer_id.to_string()).or_insert((0, 0));
        e.0 = e.0.saturating_add(1);
        let shift = e.0.min(6).saturating_sub(1);
        let secs =
            (self.cfg.ban_base_secs.saturating_mul(1u64 << shift)).min(self.cfg.ban_max_secs);
        e.1 = now.saturating_add(secs * 1000);
        warn!(security_event = "peer_banned", peer = %peer_id, violations = e.0, ban_ms = secs * 1000, "temporary inbound ban applied");
        self.persist();
    }

    fn is_banned(&self, peer_id: &str, now: u64) -> bool {
        let m = self.inbound_violations.lock().unwrap_or_else(|e| e.into_inner());
        m.get(peer_id).map(|(_, until)| *until > now).unwrap_or(false)
    }

    pub fn allow_inbound_request(
        &self,
        peer_authorities: &BTreeMap<String, String>,
        peer_id: &str,
        kind: &SyncRequestKind,
    ) -> bool {
        let now = Self::now_ms();
        if self.is_banned(peer_id, now) {
            self.metrics.inc("rate_limited");
            return false;
        }
        let role = Self::peer_role(peer_authorities, peer_id);
        if !self.is_kind_allowed_for_role(role, kind) {
            self.note_violation(peer_id, now);
            return false;
        }
        let mut m = self.inbound_req_budget.lock().unwrap_or_else(|e| e.into_inner());
        let entry = m.entry(peer_id.to_string()).or_insert((now, 0, 0, 0));
        if now.saturating_sub(entry.0) >= 1000 {
            *entry = (now, 0, 0, 0);
        }
        entry.1 += 1;
        match Self::request_kind_class(kind) {
            "submit_tx" => entry.2 += 1,
            "heavy" => entry.3 += 1,
            _ => {}
        }
        let ok = entry.1 <= self.cfg.max_total_per_sec
            && entry.2 <= self.cfg.max_submit_per_sec
            && entry.3 <= self.cfg.max_heavy_per_sec;
        if !ok {
            self.metrics.inc("rate_limited");
            self.note_violation(peer_id, now);
        }
        ok
    }

    pub fn sync_requires_authority(&self) -> bool {
        self.cfg.sync_requires_authority
    }

    pub fn metric(&self, name: &'static str) {
        self.metrics.inc(name);
    }

    /// Stable fingerprint used to detect policy drift between authorities.
    pub fn policy_digest(&self) -> String {
        use sha3::{Digest, Sha3_256};
        let bytes = serde_json::to_vec(&self.cfg).unwrap_or_default();
        hex::encode(Sha3_256::digest(bytes))
    }

    pub fn banned_count(&self) -> usize {
        let now = Self::now_ms();
        let m = self.inbound_violations.lock().unwrap_or_else(|e| e.into_inner());
        m.values().filter(|(_, until)| *until > now).count()
    }

    pub fn export_prometheus_metrics(&self, peers: usize, inflight: usize) -> String {
        self.metrics.export_prometheus(peers, inflight, self.banned_count())
    }

    fn persist_path() -> std::path::PathBuf {
        sync_artifacts_dir().join("inbound_violations.json")
    }

    fn persist(&self) {
        let path = Self::persist_path();
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let map = self.inbound_violations.lock().unwrap_or_else(|e| e.into_inner()).clone();
        if let Ok(bytes) = serde_json::to_vec(&map) {
            let _ = std::fs::write(path, bytes);
        }
    }

    pub fn load_persisted(&self) {
        let path = Self::persist_path();
        let Ok(bytes) = std::fs::read(path) else {
            return;
        };
        let Ok(map) = serde_json::from_slice::<BTreeMap<String, (u32, u64)>>(&bytes) else {
            return;
        };
        let now = Self::now_ms();
        let mut m = self.inbound_violations.lock().unwrap_or_else(|e| e.into_inner());
        for (k, v) in map {
            if v.1 > now || v.0 > 0 {
                m.insert(k, v);
            }
        }
    }
}
