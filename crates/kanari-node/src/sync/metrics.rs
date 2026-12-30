use metrics::{IntCounter, IntGauge, Metrics};
use tracing::warn;

/// Sync security counters and gauges, backed by the shared `metrics`
/// facade (one local registry rendered as Prometheus text).
#[derive(Debug)]
pub struct SyncSecurityMetrics {
    registry: Metrics,
    unauthorized_submit: IntCounter,
    rate_limited: IntCounter,
    manifest_mismatch: IntCounter,
    quorum_reject: IntCounter,
    policy_mismatch: IntCounter,
    peers_known: IntGauge,
    inflight_requests: IntGauge,
    banned_peers: IntGauge,
}

impl Default for SyncSecurityMetrics {
    fn default() -> Self {
        let registry = Metrics::new();
        let unauthorized_submit = registry
            .counter("kanari_sync_unauthorized_submit_total", "Unauthorized submit attempts.");
        let rate_limited =
            registry.counter("kanari_sync_rate_limited_total", "Rate-limited inbound requests.");
        let manifest_mismatch = registry
            .counter("kanari_sync_manifest_mismatch_total", "Manifest mismatch/reject events.");
        let quorum_reject = registry
            .counter("kanari_sync_quorum_reject_total", "Checkpoint quorum/apply reject events.");
        let policy_mismatch = registry.counter(
            "kanari_sync_policy_mismatch_total",
            "Security policy fingerprint mismatches.",
        );
        let peers_known = registry.gauge("kanari_sync_peers_known", "Known sync peers.");
        let inflight_requests =
            registry.gauge("kanari_sync_inflight_requests", "Inflight outbound sync requests.");
        let banned_peers =
            registry.gauge("kanari_sync_banned_peers", "Currently banned inbound peers.");
        Self {
            registry,
            unauthorized_submit,
            rate_limited,
            manifest_mismatch,
            quorum_reject,
            policy_mismatch,
            peers_known,
            inflight_requests,
            banned_peers,
        }
    }
}

impl SyncSecurityMetrics {
    pub fn inc(&self, name: &'static str) {
        let counter = match name {
            "unauthorized_submit" => &self.unauthorized_submit,
            "manifest_mismatch" => &self.manifest_mismatch,
            "quorum_reject" => &self.quorum_reject,
            "rate_limited" => &self.rate_limited,
            "policy_mismatch" => &self.policy_mismatch,
            _ => return,
        };
        counter.inc();
        let v = counter.get();
        #[cfg(feature = "otel")]
        {
            let meter = opentelemetry::global::meter("kanari.sync");
            let otel_counter = meter.u64_counter(format!("kanari_sync_{name}_total")).build();
            otel_counter.add(1, &[]);
        }
        if v == 1 || v % 25 == 0 {
            warn!(security_event = name, count = v, "sync security metric");
        }
    }

    pub fn export_prometheus(&self, peers: usize, inflight: usize, banned: usize) -> String {
        self.peers_known.set(peers as i64);
        self.inflight_requests.set(inflight as i64);
        self.banned_peers.set(banned as i64);
        self.registry.render()
    }
}
