// Copyright (c) KanariNetwork, Inc.
// SPDX-License-Identifier: Apache-2.0

//! Shared metrics facade for the Kanari SDK.
//!
//! One entry point for every crate that needs Prometheus-style metrics:
//! registration helpers ([`Metrics::counter`], [`Metrics::gauge`],
//! [`Metrics::histogram`]) with idempotent semantics, a process-global
//! instance ([`counter`], [`gauge`], [`histogram`], [`render`]) for simple
//! call sites, and a [`render`] helper that produces the Prometheus text
//! exposition format for an HTTP `/metrics` endpoint.
//!
//! Handles returned here are the underlying `prometheus` types (cheap
//! clones sharing one series), so callers can use the full upstream API
//! (`inc`, `set`, `observe`, ...) after registration. Components that own
//! a dedicated series set (e.g. the engine or the sync layer) should hold
//! a local [`Metrics`] instance instead of the global one.

use prometheus::{Histogram, Opts, Registry};
use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};

/// Re-exported `prometheus` types so callers only depend on this crate.
pub use prometheus::{
    Counter, Encoder, Gauge, IntCounter, IntCounterVec, IntGauge, IntGaugeVec, TextEncoder,
};

#[derive(Clone)]
enum MetricHandle {
    Counter(IntCounter),
    Gauge(IntGauge),
    Histogram(Histogram),
    CounterVec(IntCounterVec),
    GaugeVec(IntGaugeVec),
}

/// A local metrics registry: every series registered here renders together
/// via [`Metrics::render`], independent of the process-global registry.
pub struct Metrics {
    registry: Registry,
    handles: Mutex<HashMap<String, MetricHandle>>,
}

impl Default for Metrics {
    fn default() -> Self {
        Self::new()
    }
}

impl std::fmt::Debug for Metrics {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // try_lock (never blocking): Debug must not deadlock when called
        // while registration holds the lock. -1 = locked/unknown.
        let handles = self.handles.try_lock().map(|guard| guard.len() as i64).unwrap_or(-1);
        f.debug_struct("Metrics").field("handles", &handles).finish_non_exhaustive()
    }
}

/// Panic if `name` is already registered under a different metric kind.
/// The cache keys include the kind, but the underlying prometheus
/// registry namespace does not: the same name cannot be a counter and a
/// gauge at once. Same-kind hits are returned before this check.
fn assert_name_free(guard: &HashMap<String, MetricHandle>, name: &str) {
    for prefix in ["counter:", "gauge:", "histogram:", "counter_vec:", "gauge_vec:"] {
        if guard.contains_key(&format!("{prefix}{name}")) {
            panic!("metric {name} already registered as {prefix}; choose a unique name");
        }
    }
}

impl Metrics {
    /// Create an empty local registry.
    pub fn new() -> Self {
        Self { registry: Registry::new(), handles: Mutex::new(HashMap::new()) }
    }

    /// The `prometheus` registry backing this instance.
    pub fn registry(&self) -> &Registry {
        &self.registry
    }

    fn lock_handles(&self) -> std::sync::MutexGuard<'_, HashMap<String, MetricHandle>> {
        self.handles.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Register (or fetch) a monotonic integer counter in this registry.
    /// Registration is idempotent: the same name returns the same series.
    /// Runs under the handles lock so concurrent registration of the same
    /// name cannot race the underlying prometheus registry.
    ///
    /// # Panics
    /// If `name` is not a valid metric name, or is already registered
    /// under a different metric kind. Callers use static names.
    pub fn counter(&self, name: &str, help: &str) -> IntCounter {
        let mut guard = self.lock_handles();
        if let Some(MetricHandle::Counter(existing)) = guard.get(&format!("counter:{name}")) {
            return existing.clone();
        }
        assert_name_free(&guard, name);
        let metric = IntCounter::with_opts(Opts::new(name, help))
            .unwrap_or_else(|e| panic!("invalid counter {name}: {e}"));
        self.registry
            .register(Box::new(metric.clone()))
            .unwrap_or_else(|e| panic!("failed to register counter {name}: {e}"));
        guard.insert(format!("counter:{name}"), MetricHandle::Counter(metric.clone()));
        metric
    }

    /// Register (or fetch) an integer gauge in this registry. Idempotent,
    /// like [`Metrics::counter`].
    pub fn gauge(&self, name: &str, help: &str) -> IntGauge {
        let mut guard = self.lock_handles();
        if let Some(MetricHandle::Gauge(existing)) = guard.get(&format!("gauge:{name}")) {
            return existing.clone();
        }
        assert_name_free(&guard, name);
        let metric = IntGauge::with_opts(Opts::new(name, help))
            .unwrap_or_else(|e| panic!("invalid gauge {name}: {e}"));
        self.registry
            .register(Box::new(metric.clone()))
            .unwrap_or_else(|e| panic!("failed to register gauge {name}: {e}"));
        guard.insert(format!("gauge:{name}"), MetricHandle::Gauge(metric.clone()));
        metric
    }

    /// Register (or fetch) a histogram with explicit buckets in this
    /// registry. Idempotent, like [`Metrics::counter`]; buckets from the
    /// first registration win.
    pub fn histogram(&self, name: &str, help: &str, buckets: Vec<f64>) -> Histogram {
        let mut guard = self.lock_handles();
        if let Some(MetricHandle::Histogram(existing)) = guard.get(&format!("histogram:{name}")) {
            return existing.clone();
        }
        assert_name_free(&guard, name);
        let metric = Histogram::with_opts(prometheus::HistogramOpts {
            common_opts: Opts::new(name, help),
            buckets,
        })
        .unwrap_or_else(|e| panic!("invalid histogram {name}: {e}"));
        self.registry
            .register(Box::new(metric.clone()))
            .unwrap_or_else(|e| panic!("failed to register histogram {name}: {e}"));
        guard.insert(format!("histogram:{name}"), MetricHandle::Histogram(metric.clone()));
        metric
    }

    /// Register (or fetch) a labeled counter vector in this registry.
    /// Idempotent like [`Metrics::counter`]; label names from the first
    /// registration win. Callers must bound label cardinality themselves
    /// (never use raw user input as a label value).
    pub fn counter_vec(&self, name: &str, help: &str, labels: &[&str]) -> IntCounterVec {
        let mut guard = self.lock_handles();
        if let Some(MetricHandle::CounterVec(existing)) = guard.get(&format!("counter_vec:{name}"))
        {
            return existing.clone();
        }
        assert_name_free(&guard, name);
        let metric = IntCounterVec::new(Opts::new(name, help), labels)
            .unwrap_or_else(|e| panic!("invalid counter vec {name}: {e}"));
        self.registry
            .register(Box::new(metric.clone()))
            .unwrap_or_else(|e| panic!("failed to register counter vec {name}: {e}"));
        guard.insert(format!("counter_vec:{name}"), MetricHandle::CounterVec(metric.clone()));
        metric
    }

    /// Register (or fetch) a labeled gauge vector in this registry.
    /// Idempotent like [`Metrics::counter_vec`]; same cardinality warning.
    pub fn gauge_vec(&self, name: &str, help: &str, labels: &[&str]) -> IntGaugeVec {
        let mut guard = self.lock_handles();
        if let Some(MetricHandle::GaugeVec(existing)) = guard.get(&format!("gauge_vec:{name}")) {
            return existing.clone();
        }
        assert_name_free(&guard, name);
        let metric = IntGaugeVec::new(Opts::new(name, help), labels)
            .unwrap_or_else(|e| panic!("invalid gauge vec {name}: {e}"));
        self.registry
            .register(Box::new(metric.clone()))
            .unwrap_or_else(|e| panic!("failed to register gauge vec {name}: {e}"));
        guard.insert(format!("gauge_vec:{name}"), MetricHandle::GaugeVec(metric.clone()));
        metric
    }

    /// Render this registry in Prometheus text exposition format.
    pub fn render(&self) -> String {
        let families = self.registry.gather();
        let mut buf = Vec::new();
        if let Err(e) = TextEncoder::new().encode(&families, &mut buf) {
            tracing::warn!(error = %e, "failed to encode metrics exposition");
            return String::new();
        }
        String::from_utf8_lossy(&buf).into_owned()
    }
}

static GLOBAL: OnceLock<Metrics> = OnceLock::new();

fn global() -> &'static Metrics {
    GLOBAL.get_or_init(Metrics::new)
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

/// Register (or fetch) a labeled counter vector in the global registry.
pub fn counter_vec(name: &str, help: &str, labels: &[&str]) -> IntCounterVec {
    global().counter_vec(name, help, labels)
}

/// Register (or fetch) a labeled gauge vector in the global registry.
pub fn gauge_vec(name: &str, help: &str, labels: &[&str]) -> IntGaugeVec {
    global().gauge_vec(name, help, labels)
}

/// Render the global registry in Prometheus text exposition format.
pub fn render() -> String {
    global().render()
}

#[cfg(test)]
mod tests {
    use super::*;

    // Names are unique per test for the global-registry tests: that
    // registry is process-global. Local-instance tests use their own names.
    #[test]
    fn counter_increments_and_renders() {
        let metric = counter("test_counter_total", "test counter");
        metric.inc();
        metric.inc();
        assert_eq!(metric.get(), 2);
        let rendered = render();
        assert!(rendered.contains("# HELP test_counter_total test counter"));
        assert!(rendered.contains("test_counter_total 2"));
    }

    #[test]
    fn duplicate_registration_returns_same_series() {
        let first = counter("test_dup_counter_total", "dup counter");
        let second = counter("test_dup_counter_total", "different help ignored");
        first.inc();
        assert_eq!(second.get(), 1);
    }

    #[test]
    fn gauge_sets_and_renders() {
        let metric = gauge("test_gauge", "test gauge");
        metric.set(42);
        let rendered = render();
        assert!(rendered.contains("test_gauge 42"));
    }

    #[test]
    fn histogram_observes_and_renders() {
        let metric = histogram("test_histogram_seconds", "test histogram", vec![0.1, 0.5, 1.0]);
        metric.observe(0.25);
        metric.observe(0.75);
        let rendered = render();
        assert!(rendered.contains("test_histogram_seconds_bucket"));
        assert!(rendered.contains("test_histogram_seconds_count 2"));
        assert!(rendered.contains("test_histogram_seconds_sum 1"));
    }

    #[test]
    fn counter_vec_labels_render() {
        let local = Metrics::new();
        let vec_metric = local.counter_vec("rpc_requests_total", "requests", &["method", "status"]);
        vec_metric.with_label_values(&["kanari_getBlock", "ok"]).inc();
        vec_metric.with_label_values(&["kanari_getBlock", "error"]).inc_by(2);
        let rendered = local.render();
        assert!(
            rendered.contains("rpc_requests_total{method=\"kanari_getBlock\",status=\"ok\"} 1")
        );
        assert!(
            rendered.contains("rpc_requests_total{method=\"kanari_getBlock\",status=\"error\"} 2")
        );
    }

    #[test]
    #[should_panic(expected = "already registered")]
    fn cross_kind_name_collision_panics() {
        let local = Metrics::new();
        let _ = local.counter("collision_total", "first registration");
        let _ = local.gauge("collision_total", "same name, different kind");
    }

    #[test]
    fn debug_does_not_block_on_locked_handles() {
        let local = Metrics::new();
        let _guard = local.handles.lock().unwrap();
        let rendered = format!("{local:?}");
        assert!(rendered.contains("handles: -1"), "got: {rendered}");
    }

    #[test]
    fn local_instance_is_isolated_from_global() {
        let local = Metrics::new();
        let metric = local.counter("local_only_total", "local only");
        metric.inc_by(3);
        let rendered = local.render();
        assert!(rendered.contains("local_only_total 3"));
        assert!(!render().contains("local_only_total"));
    }
}
