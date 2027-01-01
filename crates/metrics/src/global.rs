// Copyright (c) KanariNetwork, Inc.
// SPDX-License-Identifier: Apache-2.0

//! Process-global metrics registry.

use crate::cardinality::CardinalityReport;
use crate::config::SecurityConfig;
use crate::error::MetricsError;
use crate::registry::Metrics;
use crate::timer::Timer;
use prometheus::{Counter, Encoder, Gauge, Histogram, IntCounter, IntGauge, Registry};
use std::collections::HashMap;
use std::sync::OnceLock;

static GLOBAL: OnceLock<Metrics> = OnceLock::new();

pub(crate) fn global() -> &'static Metrics {
    GLOBAL.get_or_init(Metrics::new)
}

/// Initialize the process-global registry with constant labels.
///
/// # Errors
/// Returns [`MetricsError::GlobalAlreadyInitialized`] if the global registry
/// has already been initialized.
pub fn init_global_with_const_labels(labels: HashMap<String, String>) -> Result<(), MetricsError> {
    let metrics = Metrics::with_const_labels(labels)?;
    GLOBAL.set(metrics).map_err(|_| MetricsError::GlobalAlreadyInitialized)
}

/// Initialize the process-global registry with a custom security configuration.
pub fn init_global_with_security(config: SecurityConfig) -> Result<(), MetricsError> {
    let metrics = Metrics::new().with_security(config);
    GLOBAL.set(metrics).map_err(|_| MetricsError::GlobalAlreadyInitialized)
}

/// The process-global registry every free-function helper registers into.
pub fn registry() -> &'static Registry {
    global().registry()
}

/// Register (or fetch) a counter in the global registry. Idempotent.
pub fn counter(name: &str, help: &str) -> IntCounter {
    global().counter(name, help)
}

/// Register (or fetch) a gauge in the global registry. Idempotent.
pub fn gauge(name: &str, help: &str) -> IntGauge {
    global().gauge(name, help)
}

/// Register (or fetch) a histogram in the global registry. Idempotent.
pub fn histogram(name: &str, help: &str, buckets: Vec<f64>) -> Histogram {
    global().histogram(name, help, buckets)
}

/// Register (or fetch) a histogram with default latency buckets. Idempotent.
pub fn histogram_default(name: &str, help: &str) -> Histogram {
    global().histogram_default(name, help)
}

/// Start a latency timer in the global registry.
pub fn start_timer(name: &str, help: &str) -> Timer {
    global().start_timer(name, help)
}

/// Register (or fetch) a labeled histogram vector in the global registry.
/// The returned handle enforces cardinality quota on `with_label_values`.
pub fn histogram_vec(
    name: &str,
    help: &str,
    buckets: Vec<f64>,
    labels: &[&str],
) -> crate::registry::GuardedHistogramVec {
    global().histogram_vec(name, help, buckets, labels)
}

/// Register (or fetch) a labeled counter vector in the global registry.
/// The returned handle enforces cardinality quota on `with_label_values`.
pub fn counter_vec(name: &str, help: &str, labels: &[&str]) -> crate::registry::GuardedCounterVec {
    global().counter_vec(name, help, labels)
}

/// Register (or fetch) a labeled gauge vector in the global registry.
/// The returned handle enforces cardinality quota on `with_label_values`.
pub fn gauge_vec(name: &str, help: &str, labels: &[&str]) -> crate::registry::GuardedGaugeVec {
    global().gauge_vec(name, help, labels)
}

/// Register (or fetch) a floating-point counter in the global registry.
pub fn f64_counter(name: &str, help: &str) -> Counter {
    global().f64_counter(name, help)
}

/// Register (or fetch) a floating-point gauge in the global registry.
pub fn f64_gauge(name: &str, help: &str) -> Gauge {
    global().f64_gauge(name, help)
}

/// Register (or fetch) a labeled floating-point counter vector in the global registry.
pub fn f64_counter_vec(
    name: &str,
    help: &str,
    labels: &[&str],
) -> crate::registry::GuardedCounterVecF64 {
    global().f64_counter_vec(name, help, labels)
}

/// Register (or fetch) a labeled floating-point gauge vector in the global registry.
pub fn f64_gauge_vec(
    name: &str,
    help: &str,
    labels: &[&str],
) -> crate::registry::GuardedGaugeVecF64 {
    global().f64_gauge_vec(name, help, labels)
}

/// Register standard process metrics in the global registry.
pub fn register_process_metrics() -> crate::registry::ProcessMetrics {
    global().register_process_metrics()
}

/// Register `kanari_build_info{version,git_sha} = 1` in the global registry.
pub fn register_build_info(
    version: &str,
    git_sha: &str,
) -> Result<prometheus::IntGauge, MetricsError> {
    global().register_build_info(version, git_sha)
}

/// Fetch/create a global counter child with cardinality enforcement.
pub fn try_counter_vec_child(
    name: &str,
    help: &str,
    label_names: &[&str],
    values: &[&str],
) -> Result<prometheus::IntCounter, MetricsError> {
    global().try_counter_vec_child(name, help, label_names, values)
}

/// Fetch/create a global histogram child with cardinality enforcement.
pub fn try_histogram_vec_child(
    name: &str,
    help: &str,
    buckets: Vec<f64>,
    label_names: &[&str],
    values: &[&str],
) -> Result<Histogram, MetricsError> {
    global().try_histogram_vec_child(name, help, buckets, label_names, values)
}

/// Remove a metric from the global registry by name.
pub fn unregister(name: &str) -> Result<(), MetricsError> {
    global().unregister(name)
}

/// Render the global registry in Prometheus text exposition format.
pub fn render() -> String {
    global().render()
}

/// Render the global registry, excluding denied prefixes.
pub fn render_safe() -> String {
    global().render_safe()
}

/// Render the global registry with a filter.
pub fn render_filtered<F>(filter: F) -> String
where
    F: Fn(&str) -> bool,
{
    global().render_filtered(filter)
}

/// Encode the global registry into a writer.
pub fn render_to_writer<W: std::io::Write>(writer: &mut W) -> Result<(), MetricsError> {
    global().render_to_writer(writer)
}

/// Get a cardinality report for the global registry.
pub fn cardinality_report() -> CardinalityReport {
    global().cardinality_report()
}

/// Render multiple registries into one Prometheus text exposition payload.
///
/// Families with the same name are merged into a single family (their
/// samples are combined under the first-seen HELP/TYPE). If a later family
/// has the same name but a different type, it is dropped with a warning
/// instead of emitting an invalid exposition with duplicate TYPE lines.
pub fn render_registries(registries: &[&Registry]) -> String {
    use std::collections::BTreeMap;
    let mut merged: BTreeMap<String, prometheus::proto::MetricFamily> = BTreeMap::new();
    for registry in registries {
        for family in registry.gather() {
            let name = family.name().to_string();
            match merged.get_mut(&name) {
                None => {
                    merged.insert(name, family);
                }
                Some(existing) => {
                    if existing.get_field_type() != family.get_field_type() {
                        tracing::warn!(
                            metric = %name,
                            "dropping metric family with conflicting type across registries"
                        );
                        continue;
                    }
                    let mut samples = family.get_metric().to_vec();
                    existing.mut_metric().append(&mut samples);
                }
            }
        }
    }
    let families: Vec<_> = merged.into_values().collect();
    let mut buf = Vec::new();
    if let Err(e) = prometheus::TextEncoder::new().encode(&families, &mut buf) {
        tracing::warn!(error = %e, "failed to encode metrics exposition");
        return String::new();
    }
    String::from_utf8_lossy(&buf).into_owned()
}
