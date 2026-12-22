// Copyright (c) KanariNetwork, Inc.
// SPDX-License-Identifier: Apache-2.0

pub(crate) fn env_usize_clamped(name: &str, default: usize, min: usize, max: usize) -> usize {
    std::env::var(name)
        .ok()
        .and_then(|value| value.parse::<usize>().ok())
        .map(|value| value.clamp(min, max))
        .unwrap_or(default)
}

pub(crate) struct NodeRuntimeConfig;

impl NodeRuntimeConfig {
    pub(crate) fn p2p_channel_capacity() -> usize {
        env_usize_clamped("KANARI_P2P_CHANNEL_CAPACITY", 1024, 16, 65_536)
    }

    pub(crate) fn max_concurrent_sync_messages() -> usize {
        env_usize_clamped("KANARI_MAX_CONCURRENT_SYNC_MESSAGES", 128, 1, 4096)
    }

    pub(crate) fn dag_vertices_per_response() -> usize {
        env_usize_clamped("KANARI_DAG_VERTICES_PER_RESPONSE", 8, 1, 64)
    }

    /// Absolute responder-side bound for authenticated DAG repair replies.
    /// Ordinary repair stays at `dag_vertices_per_response`; checkpoint
    /// recovery may request a larger bounded page to include a full quorum
    /// commit frontier after a restart.
    pub(crate) fn dag_vertices_max_response() -> usize {
        env_usize_clamped("KANARI_DAG_VERTICES_MAX_RESPONSE", 64, 1, 64)
    }

    pub(crate) fn p2p_max_inflight_chunked_payloads() -> usize {
        env_usize_clamped("KANARI_P2P_MAX_INFLIGHT_CHUNKED_PAYLOADS", 16, 1, 256)
    }

    pub(crate) fn p2p_max_inflight_chunked_payloads_per_peer() -> usize {
        env_usize_clamped("KANARI_P2P_MAX_INFLIGHT_CHUNKED_PAYLOADS_PER_PEER", 4, 1, 64)
    }

    pub(crate) fn p2p_max_concurrent_decompressions() -> usize {
        env_usize_clamped("KANARI_P2P_MAX_CONCURRENT_DECOMPRESSIONS", 8, 1, 128)
    }
}

/// Operator-facing YAML configuration for a node.
///
/// Values are normalized into the environment variables the engine and
/// runtime already read, applied once at process start before any thread is
/// spawned. Unset YAML keys leave the ambient environment untouched.
#[derive(Debug, Default, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct NodeConfigFile {
    #[serde(default)]
    pub(crate) p2p: P2pSection,
    #[serde(default)]
    pub(crate) storage: StorageSection,
    #[serde(default)]
    pub(crate) rpc: RpcSection,
    #[serde(default)]
    pub(crate) execution: ExecutionSection,
    #[serde(default)]
    pub(crate) consensus: ConsensusSection,
    #[serde(default)]
    pub(crate) sync: SyncSection,
}

#[derive(Debug, Default, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct P2pSection {
    pub(crate) channel_capacity: Option<usize>,
    pub(crate) max_concurrent_sync_messages: Option<usize>,
    pub(crate) dag_vertices_per_response: Option<usize>,
    pub(crate) dag_vertices_max_response: Option<usize>,
    pub(crate) max_inflight_chunked_payloads: Option<usize>,
    pub(crate) max_inflight_chunked_payloads_per_peer: Option<usize>,
    pub(crate) max_concurrent_decompressions: Option<usize>,
}

#[derive(Debug, Default, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct StorageSection {
    pub(crate) history_retention_checkpoints: Option<u64>,
    pub(crate) persist_tx_hash_index: Option<bool>,
    pub(crate) persist_blockchain_json: Option<bool>,
    pub(crate) state_cf_shards: Option<usize>,
}

#[derive(Debug, Default, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct RpcSection {
    pub(crate) auth_token: Option<String>,
    pub(crate) allow_insecure_public: Option<bool>,
    pub(crate) cors_origin: Option<String>,
    pub(crate) trust_proxy: Option<bool>,
}

#[derive(Debug, Default, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ExecutionSection {
    /// Enable the adaptive Block-STM estimation window.
    pub(crate) estimation_enabled: Option<bool>,
    /// Initial speculative window when estimation is enabled.
    pub(crate) estimation_window: Option<usize>,
    pub(crate) runtime_workers: Option<usize>,
    pub(crate) post_apply_supply_audit: Option<bool>,
}

#[derive(Debug, Default, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ConsensusSection {
    pub(crate) owned_fastpath_audit_interval: Option<u64>,
    pub(crate) owned_fastpath_audit_smt: Option<bool>,
    pub(crate) require_multi_authority: Option<bool>,
    pub(crate) hot_object_tx_cap: Option<usize>,
    pub(crate) owned_fast_checkpoint_max_txs: Option<usize>,
    pub(crate) dependency_apply_batch_cap: Option<usize>,
}

#[derive(Debug, Default, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct SyncSection {
    pub(crate) admission_lag: Option<u64>,
    pub(crate) dag_vertices_per_checkpoint_sync: Option<usize>,
}

impl NodeConfigFile {
    pub(crate) fn load(path: &std::path::Path) -> anyhow::Result<Self> {
        use anyhow::Context;
        let text = std::fs::read_to_string(path)
            .with_context(|| format!("Failed to read node config {}", path.display()))?;
        Self::from_yaml_str(&text)
            .with_context(|| format!("Invalid node config {}", path.display()))
    }

    pub(crate) fn from_yaml_str(text: &str) -> anyhow::Result<Self> {
        Ok(serde_yaml::from_str(text)?)
    }

    /// Env vars this config sets, in a stable order. `None` values are skipped.
    pub(crate) fn env_overrides(&self) -> Vec<(&'static str, String)> {
        let mut out = Vec::new();
        let mut push = |name: &'static str, value: Option<String>| {
            if let Some(value) = value {
                out.push((name, value));
            }
        };
        push("KANARI_P2P_CHANNEL_CAPACITY", self.p2p.channel_capacity.map(|v| v.to_string()));
        push(
            "KANARI_MAX_CONCURRENT_SYNC_MESSAGES",
            self.p2p.max_concurrent_sync_messages.map(|v| v.to_string()),
        );
        push(
            "KANARI_DAG_VERTICES_PER_RESPONSE",
            self.p2p.dag_vertices_per_response.map(|v| v.to_string()),
        );
        push(
            "KANARI_DAG_VERTICES_MAX_RESPONSE",
            self.p2p.dag_vertices_max_response.map(|v| v.to_string()),
        );
        push(
            "KANARI_P2P_MAX_INFLIGHT_CHUNKED_PAYLOADS",
            self.p2p.max_inflight_chunked_payloads.map(|v| v.to_string()),
        );
        push(
            "KANARI_P2P_MAX_INFLIGHT_CHUNKED_PAYLOADS_PER_PEER",
            self.p2p.max_inflight_chunked_payloads_per_peer.map(|v| v.to_string()),
        );
        push(
            "KANARI_P2P_MAX_CONCURRENT_DECOMPRESSIONS",
            self.p2p.max_concurrent_decompressions.map(|v| v.to_string()),
        );
        push(
            "KANARI_HISTORY_RETENTION_CHECKPOINTS",
            self.storage.history_retention_checkpoints.map(|v| v.to_string()),
        );
        push(
            "KANARI_PERSIST_TX_HASH_INDEX",
            self.storage.persist_tx_hash_index.map(|v| u8::from(v).to_string()),
        );
        push(
            "KANARI_PERSIST_BLOCKCHAIN_JSON",
            self.storage.persist_blockchain_json.map(|v| u8::from(v).to_string()),
        );
        push("KANARI_RPC_AUTH_TOKEN", self.rpc.auth_token.clone());
        push(
            "KANARI_RPC_ALLOW_INSECURE_PUBLIC",
            self.rpc.allow_insecure_public.map(|v| u8::from(v).to_string()),
        );
        push("KANARI_RPC_CORS_ORIGIN", self.rpc.cors_origin.clone());
        push("KANARI_RPC_TRUST_PROXY", self.rpc.trust_proxy.map(|v| u8::from(v).to_string()));
        push(
            "KANARI_BLOCKSTM_ESTIMATION",
            self.execution.estimation_enabled.map(|v| u8::from(v).to_string()),
        );
        push(
            "KANARI_BLOCKSTM_ESTIMATION_WINDOW",
            self.execution.estimation_window.map(|v| v.to_string()),
        );
        push("KANARI_RUNTIME_WORKERS", self.execution.runtime_workers.map(|v| v.to_string()));
        push(
            "KANARI_POST_APPLY_SUPPLY_AUDIT",
            self.execution.post_apply_supply_audit.map(|v| u8::from(v).to_string()),
        );
        push(
            "KANARI_OWNED_FASTPATH_AUDIT_INTERVAL",
            self.consensus.owned_fastpath_audit_interval.map(|v| v.to_string()),
        );
        push(
            "KANARI_OWNED_FASTPATH_AUDIT_SMT",
            self.consensus.owned_fastpath_audit_smt.map(|v| u8::from(v).to_string()),
        );
        push(
            "KANARI_REQUIRE_MULTI_AUTHORITY",
            self.consensus.require_multi_authority.map(|v| u8::from(v).to_string()),
        );
        push(
            "KANARI_DAG_HOT_OBJECT_TX_CAP",
            self.consensus.hot_object_tx_cap.map(|v| v.to_string()),
        );
        push(
            "KANARI_OWNED_FAST_CHECKPOINT_MAX_TXS",
            self.consensus.owned_fast_checkpoint_max_txs.map(|v| v.to_string()),
        );
        push(
            "KANARI_DEPENDENCY_APPLY_BATCH_CAP",
            self.consensus.dependency_apply_batch_cap.map(|v| v.to_string()),
        );
        push("KANARI_SYNC_ADMISSION_LAG", self.sync.admission_lag.map(|v| v.to_string()));
        push(
            "KANARI_DAG_VERTICES_PER_CHECKPOINT_SYNC",
            self.sync.dag_vertices_per_checkpoint_sync.map(|v| v.to_string()),
        );
        push("KANARI_STATE_CF_SHARDS", self.storage.state_cf_shards.map(|v| v.to_string()));
        out
    }

    /// Apply the YAML values to the process environment.
    ///
    /// Must be called from the single-threaded CLI path before the tokio
    /// runtime (or any other thread) exists.
    pub(crate) fn apply(&self) {
        for (name, value) in self.env_overrides() {
            // An explicitly exported variable wins over the config file: a
            // strong KANARI_RPC_AUTH_TOKEN must not be replaced by the
            // placeholder shipped in the example YAML.
            if std::env::var_os(name).is_some() {
                continue;
            }
            // SAFETY: called once at process start from the single-threaded CLI
            // path before any thread is spawned, so no concurrent env access.
            unsafe { std::env::set_var(name, value) };
        }
    }
}

#[cfg(test)]
mod tests {
    use super::NodeConfigFile;

    #[test]
    fn yaml_config_maps_to_env_overrides() {
        let config = NodeConfigFile::from_yaml_str(
            "p2p:\n  channel_capacity: 2048\nstorage:\n  history_retention_checkpoints: 500\nrpc:\n  cors_origin: \"https://example.org\"\nexecution:\n  estimation_enabled: true\n  estimation_window: 8\nconsensus:\n  require_multi_authority: true\nsync:\n  admission_lag: 64\n",
        )
        .unwrap();
        let overrides = config.env_overrides();
        assert!(overrides.contains(&("KANARI_P2P_CHANNEL_CAPACITY", "2048".to_string())));
        assert!(overrides.contains(&("KANARI_HISTORY_RETENTION_CHECKPOINTS", "500".to_string())));
        assert!(overrides.contains(&("KANARI_BLOCKSTM_ESTIMATION", "1".to_string())));
        assert!(overrides.contains(&("KANARI_BLOCKSTM_ESTIMATION_WINDOW", "8".to_string())));
        assert!(overrides.contains(&("KANARI_REQUIRE_MULTI_AUTHORITY", "1".to_string())));
        assert!(overrides.contains(&("KANARI_RPC_CORS_ORIGIN", "https://example.org".to_string())));
        assert!(overrides.contains(&("KANARI_SYNC_ADMISSION_LAG", "64".to_string())));
        assert!(!overrides.iter().any(|(name, _)| *name == "KANARI_RPC_AUTH_TOKEN"));
    }

    #[test]
    fn yaml_config_rejects_unknown_keys() {
        assert!(NodeConfigFile::from_yaml_str("unknown_section: 1").is_err());
        assert!(NodeConfigFile::from_yaml_str("p2p:\n  unknown_key: 1").is_err());
    }

    #[test]
    fn shipped_example_configs_parse() {
        // Keep `config/node/*.yaml` valid against the typed schema.
        let validator =
            NodeConfigFile::from_yaml_str(include_str!("../../../config/node/validator.yaml"))
                .expect("validator example");
        assert!(validator.consensus.require_multi_authority.unwrap_or(false));
    }

    #[test]
    fn empty_yaml_sets_nothing() {
        let config = NodeConfigFile::from_yaml_str("{}").unwrap();
        assert!(config.env_overrides().is_empty());
    }
}
