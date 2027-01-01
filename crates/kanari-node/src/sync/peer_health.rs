use std::collections::BTreeMap;

#[derive(Debug, Clone, Default)]
pub struct PeerHealth {
    pub successes: u32,
    pub failures: u32,
    pub last_success_ms: u64,
    pub last_failure_ms: u64,
    pub backoff_until_ms: u64,
    pub last_rtt_ms: u64,
    pub avg_rtt_ms: u64,
    pub divergence_count: u32,
    pub score: i64,
    pub last_update_ms: u64,
}

#[derive(Debug, Clone, Copy)]
pub struct PeerScoreInput {
    pub now_ms: u64,
    pub peer_height: u64,
    pub local_height: u64,
    pub is_authority_mapped: bool,
    pub supports_range_sync: bool,
    pub supports_state_snapshot: bool,
    pub supports_object_snapshot: bool,
    pub sync_protocol_version: u16,
}

#[derive(Debug, Default)]
pub struct PeerHealthTracker {
    peers: BTreeMap<String, PeerHealth>,
}

impl PeerHealthTracker {
    pub fn record_success(&mut self, peer_id: &str, now_ms: u64, rtt_ms: u64) {
        let entry = self.peers.entry(peer_id.to_string()).or_default();
        entry.successes = entry.successes.saturating_add(1);
        entry.last_success_ms = now_ms;
        entry.last_rtt_ms = rtt_ms;
        entry.avg_rtt_ms =
            if entry.avg_rtt_ms == 0 { rtt_ms } else { (entry.avg_rtt_ms * 7 + rtt_ms) / 8 };
        entry.backoff_until_ms = 0;
        entry.failures = entry.failures.saturating_sub(1);
        self.recompute(peer_id, now_ms);
    }

    pub fn record_failure(&mut self, peer_id: &str, now_ms: u64) {
        let entry = self.peers.entry(peer_id.to_string()).or_default();
        entry.failures = entry.failures.saturating_add(1);
        entry.last_failure_ms = now_ms;
        let penalty = (entry.failures as u64).min(10);
        entry.backoff_until_ms = now_ms + (penalty * 1_000).min(30_000);
        self.recompute(peer_id, now_ms);
    }

    /// Timeout is weaker than a hard failure: the peer may be alive but slow.
    pub fn record_timeout(&mut self, peer_id: &str, now_ms: u64) {
        let entry = self.peers.entry(peer_id.to_string()).or_default();
        entry.failures = entry.failures.saturating_add(1);
        entry.last_failure_ms = now_ms;
        let penalty = (entry.failures as u64).min(5);
        entry.backoff_until_ms = now_ms + (penalty * 500).min(5_000);
        self.recompute(peer_id, now_ms);
    }

    pub fn is_backed_off(&self, peer_id: &str, now_ms: u64) -> bool {
        self.peers.get(peer_id).is_some_and(|p| p.backoff_until_ms > now_ms)
    }

    pub fn score_for(&self, peer_id: &str, input: PeerScoreInput) -> i64 {
        let Some(entry) = self.peers.get(peer_id) else {
            // Unknown peer: small base score, but still rank by height below.
            return if input.is_authority_mapped { 10 } else { 0 };
        };
        let mut score = entry.score;
        // Freshness
        if entry.last_success_ms > 0 {
            let age = input.now_ms.saturating_sub(entry.last_success_ms);
            score -= (age.min(120_000) / 1000) as i64;
        }
        // Height advantage / lag
        if input.peer_height >= input.local_height {
            score += ((input.peer_height - input.local_height).min(1024) as i64) * 5;
        } else {
            score -= ((input.local_height - input.peer_height).min(1024) as i64) * 2;
        }
        if input.is_authority_mapped {
            score += 25;
        }
        if input.supports_range_sync {
            score += 10;
        }
        if input.supports_state_snapshot {
            score += 5;
        }
        if input.supports_object_snapshot {
            score += 5;
        }
        score += i64::from(input.sync_protocol_version.min(10)) * 2;
        if entry.backoff_until_ms > input.now_ms {
            score -= 1000;
        }
        score
    }

    fn recompute(&mut self, peer_id: &str, now_ms: u64) {
        if let Some(entry) = self.peers.get_mut(peer_id) {
            let mut score = 0i64;
            // Decay old reputation so recent behavior dominates.
            let age_s = now_ms.saturating_sub(
                entry.last_update_ms.max(entry.last_success_ms).max(entry.last_failure_ms),
            ) / 1000;
            let decay = (age_s.min(600) as i64) / 30; // up to -20 over 10min idle
            score += i64::from(entry.successes.min(500)) * 8;
            score -= i64::from(entry.failures.min(500)) * 25;
            score -= i64::from(entry.divergence_count.min(100)) * 40;
            if entry.avg_rtt_ms > 0 {
                score -= (entry.avg_rtt_ms.min(10_000) / 50) as i64;
            }
            // success ratio window (simple reputation)
            let total = entry.successes.saturating_add(entry.failures).max(1);
            let ratio = (entry.successes as i64 * 100) / (total as i64);
            score += (ratio - 50) / 2;
            score -= decay;
            entry.last_update_ms = now_ms;
            entry.score = score;
        }
    }
}
