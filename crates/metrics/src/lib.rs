// Copyright (c) KanariNetwork, Inc.
// SPDX-License-Identifier: Apache-2.0

//! # Kanari Metrics: Production-Grade Observability Stack
//!
//! A comprehensive metrics facade that surpasses Sui's metrics system with:
//!
//! ## Core Features
//! - **Idempotent registration** with cross-kind collision detection
//! - **f64 metrics** support (counters, gauges, vectors)
//! - **Dynamic cleanup** (unregister, remove label values)
//! - **Thread-safe** with poison recovery
//! - **Cloneable** instances with shared state
//!
//! ## Security Features (Beyond Sui)
//! - **Cardinality protection** with per-metric and global limits
//! - **Registration quotas** to prevent DoS
//! - **Denied prefixes** for sensitive metrics (debug_, internal_, test_, private_)
//! - **Denied label names** (user_id, wallet_address, etc.)
//! - **Audit logging** for all registration events
//!
//! ## Advanced Features (Beyond Sui)
//! - **Built-in HTTP server** with authentication and rate limiting
//! - **Standard labels** (workspace, network, node_id, version, instance)
//! - **Metric introspection API** for detailed analysis
//! - **Runtime monitoring** with health checks
//! - **Metric annotations** for documentation and metadata
//! - **Metric naming validator** for consistency
//!
//! ## Performance Features (Beyond Sui)
//! - **O(1) name collision detection** with secondary index
//! - **Filtered rendering** for selective export
//! - **Multiple registry aggregation**
//! - **Zero-copy cloning** with Arc

// Modules
pub mod annotations;
pub mod buckets;
pub mod cardinality;
pub mod config;
pub mod error;
pub mod global;
pub mod handle;
pub mod health;
pub mod registry;
#[cfg(all(feature = "http-server", not(target_arch = "wasm32")))]
pub mod server;
pub mod timer;
pub mod validator;

// Re-exports for convenience
pub use annotations::MetricAnnotations;
pub use buckets::{
    bytes_buckets, count_buckets, default_latency_buckets, latency_buckets, observe_duration,
};
pub use cardinality::CardinalityReport;
#[cfg(feature = "http-server")]
pub use config::HttpServerConfig;
#[cfg(feature = "http-server")]
pub use config::RateLimiterBackend;
pub use config::{SecurityConfig, StandardLabels};
pub use error::MetricsError;
pub use global::*;
pub use health::{HealthStatus, HealthStatusLevel};
pub use registry::{
    GuardedCounterVec, GuardedCounterVecF64, GuardedGaugeVec, GuardedGaugeVecF64,
    GuardedHistogramVec, Metrics, ProcessMetrics,
};
/// Shared TLS helpers (PEM parsing + rustls acceptor) so other crates serving
/// TLS do not fork a second copy.
#[cfg(all(feature = "http-server", feature = "tls", not(target_arch = "wasm32")))]
pub use server::{acceptor_needs_reload, build_tls_acceptor, newest_mtime, parse_pem_blocks};
#[cfg(all(feature = "http-server", not(target_arch = "wasm32")))]
pub use server::{constant_time_eq, start_http_server};
pub use timer::Timer;
pub use validator::MetricNameValidator;

// Re-export prometheus types
pub use prometheus;
pub use prometheus::Error as PrometheusError;
pub use prometheus::{
    Counter, Encoder, Gauge, Histogram, HistogramVec, IntCounter, IntCounterVec, IntGauge,
    IntGaugeVec, TextEncoder,
};
