// Copyright (c) KanariNetwork, Inc.
// SPDX-License-Identifier: Apache-2.0

//! Error types for the metrics facade.

/// Errors from fallible metric registration/rendering.
#[derive(Debug)]
pub enum MetricsError {
    /// The metric name/options were rejected by prometheus.
    InvalidMetric { name: String, source: prometheus::Error },
    /// The same name was already registered under a different metric kind.
    AlreadyRegistered { name: String, existing_kind: &'static str },
    /// Registration with the registry failed (e.g. duplicate collector).
    Registry(prometheus::Error),
    /// Encoding the exposition format failed.
    Encode(prometheus::Error),
    /// The metric name was not found in the registry.
    NotFound { name: String },
    /// The metric name matches a denied prefix (security policy).
    DeniedMetricPrefix { name: String, prefix: String },
    /// A label name is in the denied list (security policy).
    DeniedLabelName { metric_name: String, label_name: String },
    /// The cardinality limit for this metric has been exceeded.
    CardinalityExceeded { name: String, current: usize, limit: usize },
    /// The total series limit has been exceeded.
    TotalSeriesExceeded { current: usize, limit: usize },
    /// The registration quota for this registry has been exceeded.
    QuotaExceeded { current: usize, limit: usize },
    /// The global registry has already been initialized.
    GlobalAlreadyInitialized,
    /// Invalid metric name format.
    InvalidMetricName { name: String, reason: String },
    /// HTTP server error.
    #[cfg(feature = "http-server")]
    HttpServer(String),
}

impl std::fmt::Display for MetricsError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            MetricsError::InvalidMetric { name, source } => {
                write!(f, "invalid metric {name}: {source}")
            }
            MetricsError::AlreadyRegistered { name, existing_kind } => {
                write!(
                    f,
                    "metric {name} already registered as {existing_kind}; choose a unique name"
                )
            }
            MetricsError::Registry(e) => write!(f, "metrics registry error: {e}"),
            MetricsError::Encode(e) => write!(f, "metrics encode error: {e}"),
            MetricsError::NotFound { name } => write!(f, "metric {name} not found in registry"),
            MetricsError::DeniedMetricPrefix { name, prefix } => {
                write!(f, "metric {name} denied: matches security prefix '{prefix}'")
            }
            MetricsError::DeniedLabelName { metric_name, label_name } => {
                write!(
                    f,
                    "label '{label_name}' for metric {metric_name} is denied by security policy"
                )
            }
            MetricsError::CardinalityExceeded { name, current, limit } => {
                write!(f, "cardinality limit exceeded for {name}: {current} > {limit}")
            }
            MetricsError::TotalSeriesExceeded { current, limit } => {
                write!(f, "total series limit exceeded: {current} > {limit}")
            }
            MetricsError::QuotaExceeded { current, limit } => {
                write!(f, "registration quota exceeded: {current} metrics > {limit}")
            }
            MetricsError::GlobalAlreadyInitialized => {
                write!(f, "global metrics registry already initialized")
            }
            MetricsError::InvalidMetricName { name, reason } => {
                write!(f, "invalid metric name '{name}': {reason}")
            }
            #[cfg(feature = "http-server")]
            MetricsError::HttpServer(e) => write!(f, "HTTP server error: {e}"),
        }
    }
}

impl std::error::Error for MetricsError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            MetricsError::InvalidMetric { source, .. } => Some(source),
            MetricsError::Registry(e) | MetricsError::Encode(e) => Some(e),
            _ => None,
        }
    }
}
