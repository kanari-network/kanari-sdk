use std::sync::atomic::{AtomicU64, Ordering};
use tracing::warn;

#[derive(Debug, Default)]
pub struct SyncSecurityMetrics {
    sec_unauthorized_submit: AtomicU64,
    sec_rate_limited: AtomicU64,
    sec_manifest_mismatch: AtomicU64,
    sec_quorum_reject: AtomicU64,
    sec_policy_mismatch: AtomicU64,
}

impl SyncSecurityMetrics {
    pub fn inc(&self, name: &'static str) {
        let v = match name {
            "unauthorized_submit" => {
                self.sec_unauthorized_submit.fetch_add(1, Ordering::Relaxed) + 1
            }
            "manifest_mismatch" => self.sec_manifest_mismatch.fetch_add(1, Ordering::Relaxed) + 1,
            "quorum_reject" => self.sec_quorum_reject.fetch_add(1, Ordering::Relaxed) + 1,
            "rate_limited" => self.sec_rate_limited.fetch_add(1, Ordering::Relaxed) + 1,
            "policy_mismatch" => self.sec_policy_mismatch.fetch_add(1, Ordering::Relaxed) + 1,
            _ => return,
        };
        #[cfg(feature = "otel")]
        {
            let meter = opentelemetry::global::meter("kanari.sync");
            let counter = meter.u64_counter(format!("kanari_sync_{name}_total")).build();
            counter.add(1, &[]);
        }
        if v == 1 || v % 25 == 0 {
            warn!(security_event = name, count = v, "sync security metric");
        }
    }

    pub fn export_prometheus(&self, peers: usize, inflight: usize, banned: usize) -> String {
        format!(
            concat!(
                "# HELP kanari_sync_peers_known Known sync peers.\n",
                "# TYPE kanari_sync_peers_known gauge\n",
                "kanari_sync_peers_known {}\n",
                "# HELP kanari_sync_inflight_requests Inflight outbound sync requests.\n",
                "# TYPE kanari_sync_inflight_requests gauge\n",
                "kanari_sync_inflight_requests {}\n",
                "# HELP kanari_sync_banned_peers Currently banned inbound peers.\n",
                "# TYPE kanari_sync_banned_peers gauge\n",
                "kanari_sync_banned_peers {}\n",
                "# HELP kanari_sync_unauthorized_submit_total Unauthorized submit attempts.\n",
                "# TYPE kanari_sync_unauthorized_submit_total counter\n",
                "kanari_sync_unauthorized_submit_total {}\n",
                "# HELP kanari_sync_rate_limited_total Rate-limited inbound requests.\n",
                "# TYPE kanari_sync_rate_limited_total counter\n",
                "kanari_sync_rate_limited_total {}\n",
                "# HELP kanari_sync_manifest_mismatch_total Manifest mismatch/reject events.\n",
                "# TYPE kanari_sync_manifest_mismatch_total counter\n",
                "kanari_sync_manifest_mismatch_total {}\n",
                "# HELP kanari_sync_quorum_reject_total Checkpoint quorum/apply reject events.\n",
                "# TYPE kanari_sync_quorum_reject_total counter\n",
                "kanari_sync_quorum_reject_total {}\n",
                "# HELP kanari_sync_policy_mismatch_total Security policy fingerprint mismatches.\n",
                "# TYPE kanari_sync_policy_mismatch_total counter\n",
                "kanari_sync_policy_mismatch_total {}\n"
            ),
            peers,
            inflight,
            banned,
            self.sec_unauthorized_submit.load(Ordering::Relaxed),
            self.sec_rate_limited.load(Ordering::Relaxed),
            self.sec_manifest_mismatch.load(Ordering::Relaxed),
            self.sec_quorum_reject.load(Ordering::Relaxed),
            self.sec_policy_mismatch.load(Ordering::Relaxed),
        )
    }
}
