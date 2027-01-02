// Copyright (c) KanariNetwork, Inc.
// SPDX-License-Identifier: Apache-2.0

//! Configuration types for the metrics facade.

use std::collections::HashMap;

/// Standard labels for consistent metric tagging across the Kanari network.
#[derive(Debug, Clone, Default)]
pub struct StandardLabels {
    /// Deployment environment: "production", "staging", "development", "test"
    pub workspace: String,
    /// Network name: "mainnet", "testnet", "devnet"
    pub network: String,
    /// Unique node identifier
    pub node_id: String,
    /// Software version (semver)
    pub version: String,
    /// Instance identifier (hostname or pod name)
    pub instance: String,
}

impl StandardLabels {
    /// Create standard labels with minimal required fields.
    pub fn new(workspace: String, network: String, node_id: String, version: String) -> Self {
        #[cfg(not(target_arch = "wasm32"))]
        let instance = hostname::get()
            .ok()
            .and_then(|h| h.into_string().ok())
            .unwrap_or_else(|| "unknown".to_string());
        #[cfg(target_arch = "wasm32")]
        let instance = "unknown".to_string();
        Self { workspace, network, node_id, version, instance }
    }

    /// Convert to HashMap for use with `Metrics::with_const_labels`.
    pub fn to_map(&self) -> HashMap<String, String> {
        let mut map = HashMap::new();
        if !self.workspace.is_empty() {
            map.insert("workspace".to_string(), self.workspace.clone());
        }
        if !self.network.is_empty() {
            map.insert("network".to_string(), self.network.clone());
        }
        if !self.node_id.is_empty() {
            map.insert("node_id".to_string(), self.node_id.clone());
        }
        if !self.version.is_empty() {
            map.insert("version".to_string(), self.version.clone());
        }
        if !self.instance.is_empty() {
            map.insert("instance".to_string(), self.instance.clone());
        }
        map
    }
}

/// Security configuration for a metrics registry.
#[derive(Debug, Clone)]
pub struct SecurityConfig {
    /// Maximum number of distinct metric names per registry.
    pub max_metrics_per_registry: usize,
    /// Maximum number of unique label value combinations per `*Vec` metric.
    pub max_label_values_per_metric: usize,
    /// Maximum total number of time series across all metrics.
    pub max_total_series: usize,
    /// Metric name prefixes that should be excluded from public rendering.
    pub denied_metric_prefixes: Vec<String>,
    /// Label names that are forbidden for use in `*Vec` metrics.
    pub denied_label_names: Vec<String>,
    /// Whether to emit audit log events for registration/unregistration.
    pub enable_audit_log: bool,
}

impl Default for SecurityConfig {
    fn default() -> Self {
        Self {
            max_metrics_per_registry: 1000,
            max_label_values_per_metric: 1000,
            max_total_series: 10_000,
            denied_metric_prefixes: vec![
                "debug_".to_string(),
                "internal_".to_string(),
                "test_".to_string(),
                "private_".to_string(),
            ],
            denied_label_names: vec![
                "user_id".to_string(),
                "session_id".to_string(),
                "ip_address".to_string(),
                "client_ip".to_string(),
                "remote_addr".to_string(),
                "username".to_string(),
                "email".to_string(),
                "email_hash".to_string(),
                "wallet_address".to_string(),
                "account_id".to_string(),
                "address".to_string(),
                "peer_id".to_string(),
                "node_id".to_string(),
                "tx_hash".to_string(),
                "signature".to_string(),
                "public_key".to_string(),
                "private_key".to_string(),
                "secret".to_string(),
                "password".to_string(),
                "authorization".to_string(),
                "access_token".to_string(),
                "refresh_token".to_string(),
            ],
            enable_audit_log: true,
        }
    }
}

impl SecurityConfig {
    /// Create a permissive configuration (no limits, no deny list).
    #[must_use]
    pub fn permissive() -> Self {
        Self {
            max_metrics_per_registry: usize::MAX,
            max_label_values_per_metric: usize::MAX,
            max_total_series: usize::MAX,
            denied_metric_prefixes: vec![],
            denied_label_names: vec![],
            enable_audit_log: false,
        }
    }

    /// Create a strict configuration with tight limits.
    #[must_use]
    pub fn strict() -> Self {
        Self {
            max_metrics_per_registry: 200,
            max_label_values_per_metric: 100,
            max_total_series: 2000,
            denied_metric_prefixes: vec![
                "debug_".to_string(),
                "internal_".to_string(),
                "test_".to_string(),
                "private_".to_string(),
                "dev_".to_string(),
                "staging_".to_string(),
            ],
            denied_label_names: vec![
                "user_id".to_string(),
                "session_id".to_string(),
                "ip_address".to_string(),
                "client_ip".to_string(),
                "remote_addr".to_string(),
                "username".to_string(),
                "email".to_string(),
                "email_hash".to_string(),
                "wallet_address".to_string(),
                "account_id".to_string(),
                "address".to_string(),
                "peer_id".to_string(),
                "tx_hash".to_string(),
                "block_hash".to_string(),
                "request_id".to_string(),
                "trace_id".to_string(),
                "signature".to_string(),
                "public_key".to_string(),
                "private_key".to_string(),
                "secret".to_string(),
                "password".to_string(),
                "authorization".to_string(),
                "access_token".to_string(),
                "refresh_token".to_string(),
            ],
            enable_audit_log: true,
        }
    }

    /// Check if a metric name is denied by the configured prefixes.
    pub(crate) fn is_denied_metric(&self, name: &str) -> Option<&str> {
        self.denied_metric_prefixes
            .iter()
            .find(|prefix| name.starts_with(prefix.as_str()))
            .map(|s| s.as_str())
    }

    /// Check if any label name is denied.
    pub(crate) fn find_denied_label<'a>(&self, labels: &[&'a str]) -> Option<&'a str> {
        labels
            .iter()
            .find(|label| self.denied_label_names.iter().any(|denied| denied.as_str() == **label))
            .copied()
    }
}

/// Pluggable rate-limit backend. The built-in in-memory limiter is per-process;
/// multi-instance deployments can supply a shared backend (e.g. Redis) here.
#[cfg(feature = "http-server")]
pub trait RateLimiterBackend: Send + Sync {
    /// Returns `true` if the request from `ip` is allowed.
    fn allow(&self, ip: std::net::IpAddr) -> bool;
}

/// Configuration for the built-in HTTP metrics server.
#[cfg(feature = "http-server")]
#[derive(Clone)]
pub struct HttpServerConfig {
    /// Address to bind to. Default is loopback (`127.0.0.1:9090`).
    pub addr: std::net::SocketAddr,
    /// Bearer authentication token (minimum 16 chars when set). Authentication
    /// is REQUIRED in all cases except a loopback bind with
    /// `allow_anonymous_on_loopback = true` (enforced at startup).
    pub auth_token: Option<String>,
    /// Previous tokens still accepted during rotation (each >= 16 chars).
    /// Remove a token here once clients have migrated to `auth_token`.
    pub previous_auth_tokens: Vec<String>,
    /// Allow unauthenticated access ONLY when bound to a loopback address.
    /// Default `false`: a token is always required.
    pub allow_anonymous_on_loopback: bool,
    /// Enable CORS headers (GET-only, any origin, no credentials).
    pub enable_cors: bool,
    /// Rate limit in requests per second per client IP (`0` disables).
    /// Ignored when `rate_limit_backend` is set.
    pub rate_limit: u32,
    /// Optional shared rate-limit backend (e.g. Redis); defaults to in-memory.
    pub rate_limit_backend: Option<std::sync::Arc<dyn RateLimiterBackend>>,
    /// Per-request timeout in seconds (`0` disables). Default 10.
    pub request_timeout_secs: u64,
    /// Maximum concurrent in-flight requests (`0` disables). Bounds render
    /// stampedes on expensive scrapes. Default 64.
    pub max_concurrent_requests: usize,
    /// Enable health check endpoint
    pub enable_health: bool,
    /// PEM certificate chain path for TLS (requires `tls` feature; must be
    /// set together with `tls_key_path`). When unset, plain HTTP is served.
    pub tls_cert_path: Option<std::path::PathBuf>,
    /// PEM private key path for TLS (see `tls_cert_path`).
    pub tls_key_path: Option<std::path::PathBuf>,
    /// Optional PEM CA bundle path enabling mTLS: clients must present a
    /// certificate chaining to this CA. Requires `tls_cert_path`+`tls_key_path`.
    pub tls_client_ca_path: Option<std::path::PathBuf>,
    /// Optional PEM CRL path checked against client certificates (requires
    /// `tls_client_ca_path`). Certificates with unknown revocation status
    /// are rejected.
    pub tls_client_crl_path: Option<std::path::PathBuf>,
}

#[cfg(feature = "http-server")]
impl std::fmt::Debug for HttpServerConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HttpServerConfig")
            .field("addr", &self.addr)
            .field("auth_token", &self.auth_token.as_ref().map(|_| "<redacted>"))
            .field(
                "previous_auth_tokens",
                &self.previous_auth_tokens.iter().map(|_| "<redacted>").collect::<Vec<_>>(),
            )
            .field("allow_anonymous_on_loopback", &self.allow_anonymous_on_loopback)
            .field("enable_cors", &self.enable_cors)
            .field("rate_limit", &self.rate_limit)
            .field("rate_limit_backend", &self.rate_limit_backend.as_ref().map(|_| "<custom>"))
            .field("request_timeout_secs", &self.request_timeout_secs)
            .field("max_concurrent_requests", &self.max_concurrent_requests)
            .field("enable_health", &self.enable_health)
            .field("tls_cert_path", &self.tls_cert_path)
            .field("tls_key_path", &self.tls_key_path)
            .field("tls_client_ca_path", &self.tls_client_ca_path)
            .field("tls_client_crl_path", &self.tls_client_crl_path)
            .finish()
    }
}

#[cfg(feature = "http-server")]
impl Default for HttpServerConfig {
    fn default() -> Self {
        Self {
            // Loopback by default: never expose metrics on all interfaces
            // unless the operator explicitly binds elsewhere (with a token).
            addr: "127.0.0.1:9090".parse().unwrap(),
            auth_token: None,
            previous_auth_tokens: Vec::new(),
            allow_anonymous_on_loopback: false,
            enable_cors: false,
            rate_limit: 100,
            rate_limit_backend: None,
            request_timeout_secs: 10,
            max_concurrent_requests: 64,
            enable_health: true,
            tls_cert_path: None,
            tls_key_path: None,
            tls_client_ca_path: None,
            tls_client_crl_path: None,
        }
    }
}
