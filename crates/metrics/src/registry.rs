// Copyright (c) KanariNetwork, Inc.
// SPDX-License-Identifier: Apache-2.0

//! Core metrics registry.

use crate::annotations::MetricAnnotations;
use crate::buckets::latency_buckets;
use crate::cardinality::{CardinalityReport, CardinalityTracker};
use crate::config::{SecurityConfig, StandardLabels};
use crate::error::MetricsError;
use crate::handle::MetricHandle;
use crate::health::{HealthStatus, HealthStatusLevel};
use crate::timer::Timer;
use crate::validator::MetricNameValidator;
use prometheus::{Encoder, HistogramOpts, Opts, Registry};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};

/// A local metrics registry.
#[derive(Clone)]
pub struct Metrics {
    inner: Arc<MetricsInner>,
}

pub(crate) struct MetricsInner {
    pub(crate) registry: Registry,
    pub(crate) handles: Mutex<HashMap<String, MetricHandle>>,
    pub(crate) name_index: Mutex<HashMap<String, String>>,
    pub(crate) security: SecurityConfig,
    pub(crate) cardinality: CardinalityTracker,
    pub(crate) annotations: Mutex<HashMap<String, MetricAnnotations>>,
    /// Process-metrics state once registered; refreshed on every render so
    /// scrapes always see current uptime (and, on Windows, cpu/memory).
    pub(crate) process: Mutex<Option<ProcessState>>,
    /// Serializes check-then-register so concurrent registration of the same
    /// metric cannot race into a duplicate-collector failure.
    pub(crate) registration_lock: Mutex<()>,
}

impl Clone for MetricsInner {
    fn clone(&self) -> Self {
        Self {
            registry: Registry::new(),
            handles: Mutex::new(self.handles.lock().unwrap_or_else(|p| p.into_inner()).clone()),
            name_index: Mutex::new(
                self.name_index.lock().unwrap_or_else(|p| p.into_inner()).clone(),
            ),
            security: self.security.clone(),
            cardinality: CardinalityTracker::new(),
            annotations: Mutex::new(
                self.annotations.lock().unwrap_or_else(|p| p.into_inner()).clone(),
            ),
            process: Mutex::new(self.process.lock().unwrap_or_else(|p| p.into_inner()).clone()),
            registration_lock: Mutex::new(()),
        }
    }
}

#[derive(Debug, Clone)]
pub(crate) struct ProcessState {
    pub(crate) start: std::time::Instant,
    pub(crate) uptime: prometheus::IntGauge,
    // Read only by the Windows/Unix refresh paths; Linux uses ProcessCollector.
    #[cfg(any(windows, all(unix, not(target_os = "linux"))))]
    pub(crate) cpu_seconds: Option<prometheus::Gauge>,
    #[cfg(any(windows, all(unix, not(target_os = "linux"))))]
    pub(crate) resident_bytes: Option<prometheus::IntGauge>,
}

/// Handle to registered process metrics; call [`ProcessMetrics::observe`]
/// periodically (rendering also refreshes uptime automatically).
#[derive(Debug, Clone)]
pub struct ProcessMetrics {
    start: std::time::Instant,
    uptime: prometheus::IntGauge,
}

impl ProcessMetrics {
    pub fn observe(&self) {
        self.uptime.set(self.start.elapsed().as_secs() as i64);
    }
}

/// Windows: refresh cpu-time and resident-memory gauges from the OS.
/// No-op elsewhere (Linux uses prometheus' ProcessCollector instead).
#[cfg(windows)]
fn refresh_windows_process_metrics(state: &ProcessState) {
    use windows_sys::Win32::Foundation::FILETIME;
    use windows_sys::Win32::System::ProcessStatus::{
        GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS,
    };
    use windows_sys::Win32::System::Threading::{GetCurrentProcess, GetProcessTimes};

    unsafe {
        let process = GetCurrentProcess();

        if let Some(cpu) = &state.cpu_seconds {
            let mut creation: FILETIME = std::mem::zeroed();
            let mut exit: FILETIME = std::mem::zeroed();
            let mut kernel: FILETIME = std::mem::zeroed();
            let mut user: FILETIME = std::mem::zeroed();
            if GetProcessTimes(process, &mut creation, &mut exit, &mut kernel, &mut user) != 0 {
                let ticks = |f: &FILETIME| -> u64 {
                    ((f.dwHighDateTime as u64) << 32) | f.dwLowDateTime as u64
                };
                // FILETIME ticks are 100ns units.
                let seconds = (ticks(&kernel) + ticks(&user)) as f64 / 10_000_000.0;
                cpu.set(seconds);
            }
        }

        if let Some(resident) = &state.resident_bytes {
            let mut counters: PROCESS_MEMORY_COUNTERS = std::mem::zeroed();
            counters.cb = std::mem::size_of::<PROCESS_MEMORY_COUNTERS>() as u32;
            if GetProcessMemoryInfo(process, &mut counters, counters.cb) != 0 {
                resident.set(counters.WorkingSetSize as i64);
            }
        }
    }
}

/// Non-Linux Unix (macOS/BSD): refresh cpu-time and peak-resident gauges via
/// `getrusage(RUSAGE_SELF)`. (Linux uses prometheus' ProcessCollector instead.)
#[cfg(all(unix, not(target_os = "linux")))]
fn refresh_unix_process_metrics(state: &ProcessState) {
    let mut usage: libc::rusage = unsafe { std::mem::zeroed() };
    if unsafe { libc::getrusage(libc::RUSAGE_SELF, &mut usage) } != 0 {
        return;
    }
    if let Some(cpu) = &state.cpu_seconds {
        let seconds = |t: libc::timeval| t.tv_sec as f64 + t.tv_usec as f64 / 1_000_000.0;
        cpu.set(seconds(usage.ru_utime) + seconds(usage.ru_stime));
    }
    if let Some(resident) = &state.resident_bytes {
        // ru_maxrss is bytes on macOS/iOS, KiB on the BSDs.
        #[cfg(any(
            target_os = "freebsd",
            target_os = "netbsd",
            target_os = "openbsd",
            target_os = "dragonfly"
        ))]
        let kib = 1024;
        #[cfg(not(any(
            target_os = "freebsd",
            target_os = "netbsd",
            target_os = "openbsd",
            target_os = "dragonfly"
        )))]
        let kib = 1;
        resident.set(usage.ru_maxrss * kib);
    }
}

/// Guarded labeled counter vector: `with_label_values` enforces arity,
/// value sanity, and cardinality quota before creating a child series.
/// When quota is exceeded the call is rejected (logged) and a detached
/// dummy counter is returned, so the raw prometheus vec can never be
/// used to bypass quota through this facade.
#[derive(Debug, Clone)]
pub struct GuardedCounterVec {
    inner: prometheus::IntCounterVec,
    metrics: Metrics,
    name: String,
    label_names: Vec<String>,
    dummy: prometheus::IntCounter,
}

impl GuardedCounterVec {
    pub fn with_label_values(&self, values: &[&str]) -> prometheus::IntCounter {
        match self.metrics.check_label_values(&self.name, &self.label_names_refs(), values) {
            Ok(()) => self.inner.with_label_values(values),
            Err(e) => {
                tracing::warn!(metric = %self.name, error = %e, "label values rejected by metrics security policy");
                self.metrics.note_rejection();
                self.dummy.clone()
            }
        }
    }

    pub fn get_metric_with_label_values(
        &self,
        values: &[&str],
    ) -> Result<prometheus::IntCounter, prometheus::Error> {
        self.metrics
            .check_label_values(&self.name, &self.label_names_refs(), values)
            .map_err(|e| prometheus::Error::Msg(format!("{e}")))?;
        self.inner.get_metric_with_label_values(values)
    }

    fn label_names_refs(&self) -> Vec<&str> {
        self.label_names.iter().map(|s| s.as_str()).collect()
    }
}

/// Guarded labeled gauge vector (see [`GuardedCounterVec`]).
#[derive(Debug, Clone)]
pub struct GuardedGaugeVec {
    inner: prometheus::IntGaugeVec,
    metrics: Metrics,
    name: String,
    label_names: Vec<String>,
    dummy: prometheus::IntGauge,
}

impl GuardedGaugeVec {
    pub fn with_label_values(&self, values: &[&str]) -> prometheus::IntGauge {
        match self.metrics.check_label_values(&self.name, &self.label_names_refs(), values) {
            Ok(()) => self.inner.with_label_values(values),
            Err(e) => {
                tracing::warn!(metric = %self.name, error = %e, "label values rejected by metrics security policy");
                self.metrics.note_rejection();
                self.dummy.clone()
            }
        }
    }

    pub fn get_metric_with_label_values(
        &self,
        values: &[&str],
    ) -> Result<prometheus::IntGauge, prometheus::Error> {
        self.metrics
            .check_label_values(&self.name, &self.label_names_refs(), values)
            .map_err(|e| prometheus::Error::Msg(format!("{e}")))?;
        self.inner.get_metric_with_label_values(values)
    }

    fn label_names_refs(&self) -> Vec<&str> {
        self.label_names.iter().map(|s| s.as_str()).collect()
    }
}

/// Guarded labeled histogram vector (see [`GuardedCounterVec`]).
#[derive(Debug, Clone)]
pub struct GuardedHistogramVec {
    inner: prometheus::HistogramVec,
    metrics: Metrics,
    name: String,
    label_names: Vec<String>,
    dummy: prometheus::Histogram,
}

impl GuardedHistogramVec {
    pub fn with_label_values(&self, values: &[&str]) -> prometheus::Histogram {
        match self.metrics.check_label_values(&self.name, &self.label_names_refs(), values) {
            Ok(()) => self.inner.with_label_values(values),
            Err(e) => {
                tracing::warn!(metric = %self.name, error = %e, "label values rejected by metrics security policy");
                self.metrics.note_rejection();
                self.dummy.clone()
            }
        }
    }

    pub fn get_metric_with_label_values(
        &self,
        values: &[&str],
    ) -> Result<prometheus::Histogram, prometheus::Error> {
        self.metrics
            .check_label_values(&self.name, &self.label_names_refs(), values)
            .map_err(|e| prometheus::Error::Msg(format!("{e}")))?;
        self.inner.get_metric_with_label_values(values)
    }

    fn label_names_refs(&self) -> Vec<&str> {
        self.label_names.iter().map(|s| s.as_str()).collect()
    }
}

/// Guarded labeled f64 counter vector (see [`GuardedCounterVec`]).
#[derive(Debug, Clone)]
pub struct GuardedCounterVecF64 {
    inner: prometheus::CounterVec,
    metrics: Metrics,
    name: String,
    label_names: Vec<String>,
    dummy: prometheus::Counter,
}

impl GuardedCounterVecF64 {
    pub fn with_label_values(&self, values: &[&str]) -> prometheus::Counter {
        match self.metrics.check_label_values(&self.name, &self.label_names_refs(), values) {
            Ok(()) => self.inner.with_label_values(values),
            Err(e) => {
                tracing::warn!(metric = %self.name, error = %e, "label values rejected by metrics security policy");
                self.metrics.note_rejection();
                self.dummy.clone()
            }
        }
    }

    fn label_names_refs(&self) -> Vec<&str> {
        self.label_names.iter().map(|s| s.as_str()).collect()
    }
}

/// Guarded labeled f64 gauge vector (see [`GuardedCounterVec`]).
#[derive(Debug, Clone)]
pub struct GuardedGaugeVecF64 {
    inner: prometheus::GaugeVec,
    metrics: Metrics,
    name: String,
    label_names: Vec<String>,
    dummy: prometheus::Gauge,
}

impl GuardedGaugeVecF64 {
    pub fn with_label_values(&self, values: &[&str]) -> prometheus::Gauge {
        match self.metrics.check_label_values(&self.name, &self.label_names_refs(), values) {
            Ok(()) => self.inner.with_label_values(values),
            Err(e) => {
                tracing::warn!(metric = %self.name, error = %e, "label values rejected by metrics security policy");
                self.metrics.note_rejection();
                self.dummy.clone()
            }
        }
    }

    fn label_names_refs(&self) -> Vec<&str> {
        self.label_names.iter().map(|s| s.as_str()).collect()
    }
}

impl Default for Metrics {
    fn default() -> Self {
        Self::new()
    }
}

impl std::fmt::Debug for Metrics {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let handles = self.inner.handles.try_lock().map(|guard| guard.len() as i64).unwrap_or(-1);
        f.debug_struct("Metrics")
            .field("handles", &handles)
            .field("security", &self.inner.security)
            .finish_non_exhaustive()
    }
}

impl Metrics {
    pub fn new() -> Self {
        Self {
            inner: Arc::new(MetricsInner {
                registry: Registry::new(),
                handles: Mutex::new(HashMap::new()),
                name_index: Mutex::new(HashMap::new()),
                security: SecurityConfig::default(),
                cardinality: CardinalityTracker::new(),
                annotations: Mutex::new(HashMap::new()),
                process: Mutex::new(None),
                registration_lock: Mutex::new(()),
            }),
        }
    }

    pub fn with_const_labels(labels: HashMap<String, String>) -> Result<Self, MetricsError> {
        let registry = Registry::new_custom(None, Some(labels)).map_err(MetricsError::Registry)?;
        Ok(Self {
            inner: Arc::new(MetricsInner {
                registry,
                handles: Mutex::new(HashMap::new()),
                name_index: Mutex::new(HashMap::new()),
                security: SecurityConfig::default(),
                cardinality: CardinalityTracker::new(),
                annotations: Mutex::new(HashMap::new()),
                process: Mutex::new(None),
                registration_lock: Mutex::new(()),
            }),
        })
    }

    pub fn with_standard_labels(labels: StandardLabels) -> Result<Self, MetricsError> {
        Self::with_const_labels(labels.to_map())
    }

    #[must_use]
    pub fn with_security(mut self, config: SecurityConfig) -> Self {
        let inner = Arc::make_mut(&mut self.inner);
        inner.security = config;
        self
    }

    pub fn security_config(&self) -> &SecurityConfig {
        &self.inner.security
    }

    /// Register standard process metrics:
    /// - `kanari_process_start_time_seconds` (gauge, set once)
    /// - `kanari_process_uptime_seconds` (gauge, refreshed on every render
    ///   and via [`ProcessMetrics::observe`])
    /// - on Linux also the prometheus process collector (`kanari_process_*`:
    ///   cpu/open-fds/vsize/rss/threads/...), registered once.
    pub fn register_process_metrics(&self) -> ProcessMetrics {
        let start = std::time::Instant::now();
        let uptime = self.gauge("kanari_process_uptime_seconds", "Process uptime in seconds");
        uptime.set(0);

        let start_secs = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs_f64())
            .unwrap_or(0.0);
        self.gauge_f64("kanari_process_start_time_seconds", "Process start time (unix seconds)")
            .set(start_secs);

        #[cfg(any(windows, all(unix, not(target_os = "linux"))))]
        let (cpu_seconds, resident_bytes) = (
            Some(self.gauge_f64(
                "kanari_process_cpu_seconds_total",
                "Total user and system CPU time spent in seconds",
            )),
            Some(self.gauge("kanari_process_resident_memory_bytes", "Resident memory in bytes")),
        );
        {
            let mut slot = self.inner.process.lock().unwrap_or_else(|p| p.into_inner());
            *slot = Some(ProcessState {
                start,
                uptime: uptime.clone(),
                #[cfg(any(windows, all(unix, not(target_os = "linux"))))]
                cpu_seconds,
                #[cfg(any(windows, all(unix, not(target_os = "linux"))))]
                resident_bytes,
            });
        }

        #[cfg(target_os = "linux")]
        {
            // Register at most once per registry: tracked via name_index.
            let already = {
                let idx = self.lock_name_index();
                idx.contains_key("process_collector")
            };
            if !already {
                let collector = prometheus::process_collector::ProcessCollector::new(
                    std::process::id() as i32,
                    "kanari",
                );
                if let Err(e) = self.inner.registry.register(Box::new(collector)) {
                    tracing::warn!(error = %e, "failed to register process collector");
                } else {
                    self.lock_name_index()
                        .insert("process_collector".to_string(), "collector".to_string());
                }
            }
        }

        ProcessMetrics { start, uptime }
    }

    /// Register `kanari_build_info{version,git_sha} = 1` for dashboards/alerts.
    pub fn register_build_info(
        &self,
        version: &str,
        git_sha: &str,
    ) -> Result<prometheus::IntGauge, MetricsError> {
        let gauge = self.try_gauge_vec_child(
            "kanari_build_info",
            "Build information (version, git sha)",
            &["version", "git_sha"],
            &[version, git_sha],
        )?;
        gauge.set(1);
        Ok(gauge)
    }

    fn refresh_process_uptime(&self) {
        let slot = self.inner.process.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(state) = &*slot {
            state.uptime.set(state.start.elapsed().as_secs() as i64);
            #[cfg(windows)]
            refresh_windows_process_metrics(state);
            #[cfg(all(unix, not(target_os = "linux")))]
            refresh_unix_process_metrics(state);
        }
    }

    pub fn registry(&self) -> &Registry {
        &self.inner.registry
    }

    pub fn gather(&self) -> Vec<prometheus::proto::MetricFamily> {
        self.inner.registry.gather()
    }

    pub fn len(&self) -> usize {
        self.lock_handles().len()
    }

    pub fn is_empty(&self) -> bool {
        self.lock_handles().is_empty()
    }

    pub fn list_metrics(&self) -> Vec<String> {
        self.lock_handles()
            .keys()
            .filter_map(|key| key.split_once(':').map(|(_, name)| name.to_string()))
            .collect()
    }

    pub fn get_metric_kind(&self, name: &str) -> Option<String> {
        self.lock_name_index().get(name).cloned()
    }

    pub fn cardinality_report(&self) -> CardinalityReport {
        let per_metric = self.inner.cardinality.snapshot();
        let mut entries: Vec<_> = per_metric.into_iter().collect();
        entries.sort_by_key(|a| std::cmp::Reverse(a.1));
        let top_metrics = entries.into_iter().take(10).collect();
        CardinalityReport {
            total_metrics: self.len(),
            total_series: self.inner.cardinality.total(),
            top_metrics,
        }
    }

    pub fn annotate(&self, name: &str, annotations: MetricAnnotations) {
        let mut ann = self.inner.annotations.lock().unwrap_or_else(|p| p.into_inner());
        ann.insert(name.to_string(), annotations);
    }

    pub fn get_annotations(&self, name: &str) -> Option<MetricAnnotations> {
        self.inner.annotations.lock().unwrap_or_else(|p| p.into_inner()).get(name).cloned()
    }

    pub fn health_check(&self) -> HealthStatus {
        let cardinality = self.cardinality_report();
        let config = &self.inner.security;

        let status = if cardinality.total_series > config.max_total_series {
            HealthStatusLevel::Critical
        } else if cardinality.total_series > config.max_total_series * 90 / 100 {
            HealthStatusLevel::Warning
        } else {
            HealthStatusLevel::Healthy
        };

        HealthStatus {
            status,
            total_metrics: cardinality.total_metrics,
            total_series: cardinality.total_series,
            max_series: config.max_total_series,
            security_violations: 0,
        }
    }

    pub(crate) fn lock_handles(&self) -> std::sync::MutexGuard<'_, HashMap<String, MetricHandle>> {
        self.inner.handles.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    pub(crate) fn lock_name_index(&self) -> std::sync::MutexGuard<'_, HashMap<String, String>> {
        self.inner.name_index.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn check_name_free(&self, name: &str) -> Result<(), MetricsError> {
        let name_index = self.lock_name_index();
        if let Some(existing_kind) = name_index.get(name) {
            return Err(MetricsError::AlreadyRegistered {
                name: name.to_string(),
                existing_kind: match existing_kind.as_str() {
                    "counter" => "counter",
                    "gauge" => "gauge",
                    "histogram" => "histogram",
                    "counter_vec" => "counter_vec",
                    "gauge_vec" => "gauge_vec",
                    "histogram_vec" => "histogram_vec",
                    "f64_counter" => "f64_counter",
                    "f64_gauge" => "f64_gauge",
                    "f64_counter_vec" => "f64_counter_vec",
                    "f64_gauge_vec" => "f64_gauge_vec",
                    _ => "unknown",
                },
            });
        }
        Ok(())
    }

    fn security_check(&self, name: &str, labels: Option<&[&str]>) -> Result<(), MetricsError> {
        MetricNameValidator::validate(name)?;

        if let Some(prefix) = self.inner.security.is_denied_metric(name) {
            return Err(MetricsError::DeniedMetricPrefix {
                name: name.to_string(),
                prefix: prefix.to_string(),
            });
        }

        if let Some(labels) = labels
            && let Some(denied) = self.inner.security.find_denied_label(labels)
        {
            return Err(MetricsError::DeniedLabelName {
                metric_name: name.to_string(),
                label_name: denied.to_string(),
            });
        }

        let current_count = self.len();
        if current_count >= self.inner.security.max_metrics_per_registry {
            return Err(MetricsError::QuotaExceeded {
                current: current_count,
                limit: self.inner.security.max_metrics_per_registry,
            });
        }

        Ok(())
    }

    fn register_handle(&self, key: String, name: String, kind: &'static str, handle: MetricHandle) {
        let mut handles = self.lock_handles();
        let mut name_index = self.lock_name_index();
        handles.insert(key, handle);
        name_index.insert(name.clone(), kind.to_string());

        if self.inner.security.enable_audit_log {
            tracing::info!(
                metric_name = %name,
                metric_kind = kind,
                total_metrics = handles.len(),
                "metric registered"
            );
        }
    }

    fn validate_vec_labels(&self, name: &str, labels: &[&str]) -> Result<(), MetricsError> {
        // Registration alone is not a series: quota is enforced when a label
        // combination is actually used, via `check_label_values`.
        self.security_check(name, Some(labels))
    }

    /// Validate one label-value combination and enforce cardinality quota.
    /// Call this before creating/fetching a child series from a `*Vec` metric
    /// when label values may be influenced by untrusted input.
    /// Record a quota/policy rejection so it is observable via scrape
    /// (`metrics_quota_rejected_total`) instead of silently vanishing into
    /// a detached dummy child.
    pub(crate) fn note_rejection(&self) {
        if let Ok(counter) = self.try_counter(
            "metrics_quota_rejected_total",
            "Label values rejected by metrics security/quota policy",
        ) {
            counter.inc();
        }
    }

    fn check_label_values(
        &self,
        name: &str,
        label_names: &[&str],
        values: &[&str],
    ) -> Result<(), MetricsError> {
        if values.len() != label_names.len() {
            return Err(MetricsError::InvalidMetricName {
                name: name.to_string(),
                reason: format!(
                    "expected {} label values, got {}",
                    label_names.len(),
                    values.len()
                ),
            });
        }
        for v in values {
            if v.len() > 256 || v.bytes().any(|b| b == 0 || b == b'\n' || b == b'\r') {
                return Err(MetricsError::InvalidMetricName {
                    name: name.to_string(),
                    reason: "label value too long or contains control characters".to_string(),
                });
            }
        }
        self.inner.cardinality.record_label_values(name, values, &self.inner.security)
    }

    /// Fetch/create a counter child with cardinality enforcement.
    pub fn try_counter_vec_child(
        &self,
        name: &str,
        help: &str,
        label_names: &[&str],
        values: &[&str],
    ) -> Result<prometheus::IntCounter, MetricsError> {
        let vec = self.try_counter_vec(name, help, label_names)?;
        self.check_label_values(name, label_names, values)?;
        Ok(vec.with_label_values(values))
    }

    /// Fetch/create a gauge child with cardinality enforcement.
    pub fn try_gauge_vec_child(
        &self,
        name: &str,
        help: &str,
        label_names: &[&str],
        values: &[&str],
    ) -> Result<prometheus::IntGauge, MetricsError> {
        let vec = self.try_gauge_vec(name, help, label_names)?;
        self.check_label_values(name, label_names, values)?;
        Ok(vec.with_label_values(values))
    }

    /// Fetch/create a histogram child with cardinality enforcement.
    pub fn try_histogram_vec_child(
        &self,
        name: &str,
        help: &str,
        buckets: Vec<f64>,
        label_names: &[&str],
        values: &[&str],
    ) -> Result<prometheus::Histogram, MetricsError> {
        let vec = self.try_histogram_vec(name, help, buckets, label_names)?;
        self.check_label_values(name, label_names, values)?;
        Ok(vec.with_label_values(values))
    }

    /// Fetch/create an f64 counter child with cardinality enforcement.
    pub fn try_f64_counter_vec_child(
        &self,
        name: &str,
        help: &str,
        label_names: &[&str],
        values: &[&str],
    ) -> Result<prometheus::Counter, MetricsError> {
        let vec = self.try_f64_counter_vec(name, help, label_names)?;
        self.check_label_values(name, label_names, values)?;
        Ok(vec.with_label_values(values))
    }

    /// Fetch/create an f64 gauge child with cardinality enforcement.
    pub fn try_f64_gauge_vec_child(
        &self,
        name: &str,
        help: &str,
        label_names: &[&str],
        values: &[&str],
    ) -> Result<prometheus::Gauge, MetricsError> {
        let vec = self.try_f64_gauge_vec(name, help, label_names)?;
        self.check_label_values(name, label_names, values)?;
        Ok(vec.with_label_values(values))
    }

    // ... (rest of the methods - counter, gauge, histogram, etc.)
    // Due to length, I'll provide the key methods. Add the rest following the same pattern.

    pub fn counter(&self, name: &str, help: &str) -> prometheus::IntCounter {
        self.try_counter(name, help).unwrap_or_else(|e| panic!("{e}"))
    }

    pub fn try_counter(
        &self,
        name: &str,
        help: &str,
    ) -> Result<prometheus::IntCounter, MetricsError> {
        let _registration_guard =
            self.inner.registration_lock.lock().unwrap_or_else(|p| p.into_inner());
        let key = format!("counter:{name}");
        {
            let guard = self.lock_handles();
            if let Some(MetricHandle::Counter(existing)) = guard.get(&key) {
                return Ok(existing.clone());
            }
        }
        self.security_check(name, None)?;
        self.check_name_free(name)?;
        let metric = prometheus::IntCounter::with_opts(Opts::new(name, help))
            .map_err(|source| MetricsError::InvalidMetric { name: name.to_string(), source })?;
        self.inner.registry.register(Box::new(metric.clone())).map_err(MetricsError::Registry)?;
        self.register_handle(
            key,
            name.to_string(),
            "counter",
            MetricHandle::Counter(metric.clone()),
        );
        Ok(metric)
    }

    pub fn gauge(&self, name: &str, help: &str) -> prometheus::IntGauge {
        self.try_gauge(name, help).unwrap_or_else(|e| panic!("{e}"))
    }

    pub fn try_gauge(&self, name: &str, help: &str) -> Result<prometheus::IntGauge, MetricsError> {
        let _registration_guard =
            self.inner.registration_lock.lock().unwrap_or_else(|p| p.into_inner());
        let key = format!("gauge:{name}");
        {
            let guard = self.lock_handles();
            if let Some(MetricHandle::Gauge(existing)) = guard.get(&key) {
                return Ok(existing.clone());
            }
        }
        self.security_check(name, None)?;
        self.check_name_free(name)?;
        let metric = prometheus::IntGauge::with_opts(Opts::new(name, help))
            .map_err(|source| MetricsError::InvalidMetric { name: name.to_string(), source })?;
        self.inner.registry.register(Box::new(metric.clone())).map_err(MetricsError::Registry)?;
        self.register_handle(key, name.to_string(), "gauge", MetricHandle::Gauge(metric.clone()));
        Ok(metric)
    }

    pub fn histogram(&self, name: &str, help: &str, buckets: Vec<f64>) -> prometheus::Histogram {
        self.try_histogram(name, help, buckets).unwrap_or_else(|e| panic!("{e}"))
    }

    pub fn histogram_default(&self, name: &str, help: &str) -> prometheus::Histogram {
        self.histogram(name, help, latency_buckets())
    }

    pub fn try_histogram(
        &self,
        name: &str,
        help: &str,
        buckets: Vec<f64>,
    ) -> Result<prometheus::Histogram, MetricsError> {
        let _registration_guard =
            self.inner.registration_lock.lock().unwrap_or_else(|p| p.into_inner());
        let key = format!("histogram:{name}");
        {
            let guard = self.lock_handles();
            if let Some(MetricHandle::Histogram(existing)) = guard.get(&key) {
                return Ok(existing.clone());
            }
        }
        self.security_check(name, None)?;
        self.check_name_free(name)?;
        let metric =
            prometheus::Histogram::with_opts(HistogramOpts::new(name, help).buckets(buckets))
                .map_err(|source| MetricsError::InvalidMetric { name: name.to_string(), source })?;
        self.inner.registry.register(Box::new(metric.clone())).map_err(MetricsError::Registry)?;
        self.register_handle(
            key,
            name.to_string(),
            "histogram",
            MetricHandle::Histogram(metric.clone()),
        );
        Ok(metric)
    }

    pub fn start_timer(&self, name: &str, help: &str) -> Timer {
        Timer::new(self.histogram_default(name, help))
    }

    pub fn counter_vec(&self, name: &str, help: &str, labels: &[&str]) -> GuardedCounterVec {
        self.try_counter_vec(name, help, labels).unwrap_or_else(|e| panic!("{e}"))
    }

    pub fn try_counter_vec(
        &self,
        name: &str,
        help: &str,
        labels: &[&str],
    ) -> Result<GuardedCounterVec, MetricsError> {
        let _registration_guard =
            self.inner.registration_lock.lock().unwrap_or_else(|p| p.into_inner());
        let key = format!("counter_vec:{name}");
        let wrap = |inner: prometheus::IntCounterVec| GuardedCounterVec {
            inner,
            metrics: self.clone(),
            name: name.to_string(),
            label_names: labels.iter().map(|s| s.to_string()).collect(),
            dummy: prometheus::IntCounter::with_opts(Opts::new(
                "metrics_quota_rejected_total",
                "Detached counter for label values rejected by quota (not rendered)",
            ))
            .expect("static dummy metric name is valid"),
        };
        {
            let guard = self.lock_handles();
            if let Some(MetricHandle::CounterVec(existing)) = guard.get(&key) {
                return Ok(wrap(existing.clone()));
            }
        }
        self.validate_vec_labels(name, labels)?;
        self.check_name_free(name)?;
        let metric = prometheus::IntCounterVec::new(Opts::new(name, help), labels)
            .map_err(|source| MetricsError::InvalidMetric { name: name.to_string(), source })?;
        self.inner.registry.register(Box::new(metric.clone())).map_err(MetricsError::Registry)?;
        self.register_handle(
            key,
            name.to_string(),
            "counter_vec",
            MetricHandle::CounterVec(metric.clone()),
        );
        Ok(wrap(metric))
    }

    pub fn gauge_vec(&self, name: &str, help: &str, labels: &[&str]) -> GuardedGaugeVec {
        self.try_gauge_vec(name, help, labels).unwrap_or_else(|e| panic!("{e}"))
    }

    pub fn try_gauge_vec(
        &self,
        name: &str,
        help: &str,
        labels: &[&str],
    ) -> Result<GuardedGaugeVec, MetricsError> {
        let _registration_guard =
            self.inner.registration_lock.lock().unwrap_or_else(|p| p.into_inner());
        let key = format!("gauge_vec:{name}");
        let wrap = |inner: prometheus::IntGaugeVec| GuardedGaugeVec {
            inner,
            metrics: self.clone(),
            name: name.to_string(),
            label_names: labels.iter().map(|s| s.to_string()).collect(),
            dummy: prometheus::IntGauge::with_opts(Opts::new(
                "metrics_quota_rejected",
                "Detached gauge for label values rejected by quota (not rendered)",
            ))
            .expect("static dummy metric name is valid"),
        };
        {
            let guard = self.lock_handles();
            if let Some(MetricHandle::GaugeVec(existing)) = guard.get(&key) {
                return Ok(wrap(existing.clone()));
            }
        }
        self.validate_vec_labels(name, labels)?;
        self.check_name_free(name)?;
        let metric = prometheus::IntGaugeVec::new(Opts::new(name, help), labels)
            .map_err(|source| MetricsError::InvalidMetric { name: name.to_string(), source })?;
        self.inner.registry.register(Box::new(metric.clone())).map_err(MetricsError::Registry)?;
        self.register_handle(
            key,
            name.to_string(),
            "gauge_vec",
            MetricHandle::GaugeVec(metric.clone()),
        );
        Ok(wrap(metric))
    }

    pub fn histogram_vec(
        &self,
        name: &str,
        help: &str,
        buckets: Vec<f64>,
        labels: &[&str],
    ) -> GuardedHistogramVec {
        self.try_histogram_vec(name, help, buckets, labels).unwrap_or_else(|e| panic!("{e}"))
    }

    pub fn try_histogram_vec(
        &self,
        name: &str,
        help: &str,
        buckets: Vec<f64>,
        labels: &[&str],
    ) -> Result<GuardedHistogramVec, MetricsError> {
        let _registration_guard =
            self.inner.registration_lock.lock().unwrap_or_else(|p| p.into_inner());
        let key = format!("histogram_vec:{name}");
        let wrap_buckets = buckets.clone();
        let wrap = |inner: prometheus::HistogramVec| GuardedHistogramVec {
            inner,
            metrics: self.clone(),
            name: name.to_string(),
            label_names: labels.iter().map(|s| s.to_string()).collect(),
            dummy: prometheus::Histogram::with_opts(
                HistogramOpts::new(
                    "metrics_quota_rejected",
                    "Detached histogram for label values rejected by quota (not rendered)",
                )
                .buckets(wrap_buckets.clone()),
            )
            .expect("static dummy metric name is valid"),
        };
        {
            let guard = self.lock_handles();
            if let Some(MetricHandle::HistogramVec(existing)) = guard.get(&key) {
                return Ok(wrap(existing.clone()));
            }
        }
        self.validate_vec_labels(name, labels)?;
        self.check_name_free(name)?;
        let metric =
            prometheus::HistogramVec::new(HistogramOpts::new(name, help).buckets(buckets), labels)
                .map_err(|source| MetricsError::InvalidMetric { name: name.to_string(), source })?;
        self.inner.registry.register(Box::new(metric.clone())).map_err(MetricsError::Registry)?;
        self.register_handle(
            key,
            name.to_string(),
            "histogram_vec",
            MetricHandle::HistogramVec(metric.clone()),
        );
        Ok(wrap(metric))
    }

    pub fn counter_f64(&self, name: &str, help: &str) -> prometheus::Counter {
        self.try_counter_f64(name, help).unwrap_or_else(|e| panic!("{e}"))
    }

    pub fn try_counter_f64(
        &self,
        name: &str,
        help: &str,
    ) -> Result<prometheus::Counter, MetricsError> {
        let _registration_guard =
            self.inner.registration_lock.lock().unwrap_or_else(|p| p.into_inner());
        let key = format!("f64_counter:{name}");
        {
            let guard = self.lock_handles();
            if let Some(MetricHandle::F64Counter(existing)) = guard.get(&key) {
                return Ok(existing.clone());
            }
        }
        self.security_check(name, None)?;
        self.check_name_free(name)?;
        let metric = prometheus::Counter::with_opts(Opts::new(name, help))
            .map_err(|source| MetricsError::InvalidMetric { name: name.to_string(), source })?;
        self.inner.registry.register(Box::new(metric.clone())).map_err(MetricsError::Registry)?;
        self.register_handle(
            key,
            name.to_string(),
            "f64_counter",
            MetricHandle::F64Counter(metric.clone()),
        );
        Ok(metric)
    }

    pub fn gauge_f64(&self, name: &str, help: &str) -> prometheus::Gauge {
        self.try_gauge_f64(name, help).unwrap_or_else(|e| panic!("{e}"))
    }

    pub fn try_gauge_f64(&self, name: &str, help: &str) -> Result<prometheus::Gauge, MetricsError> {
        let _registration_guard =
            self.inner.registration_lock.lock().unwrap_or_else(|p| p.into_inner());
        let key = format!("f64_gauge:{name}");
        {
            let guard = self.lock_handles();
            if let Some(MetricHandle::F64Gauge(existing)) = guard.get(&key) {
                return Ok(existing.clone());
            }
        }
        self.security_check(name, None)?;
        self.check_name_free(name)?;
        let metric = prometheus::Gauge::with_opts(Opts::new(name, help))
            .map_err(|source| MetricsError::InvalidMetric { name: name.to_string(), source })?;
        self.inner.registry.register(Box::new(metric.clone())).map_err(MetricsError::Registry)?;
        self.register_handle(
            key,
            name.to_string(),
            "f64_gauge",
            MetricHandle::F64Gauge(metric.clone()),
        );
        Ok(metric)
    }

    pub fn f64_counter(&self, name: &str, help: &str) -> prometheus::Counter {
        self.counter_f64(name, help)
    }

    pub fn f64_gauge(&self, name: &str, help: &str) -> prometheus::Gauge {
        self.gauge_f64(name, help)
    }

    pub fn f64_counter_vec(&self, name: &str, help: &str, labels: &[&str]) -> GuardedCounterVecF64 {
        self.try_f64_counter_vec(name, help, labels).unwrap_or_else(|e| panic!("{e}"))
    }

    pub fn try_f64_counter_vec(
        &self,
        name: &str,
        help: &str,
        labels: &[&str],
    ) -> Result<GuardedCounterVecF64, MetricsError> {
        let _registration_guard =
            self.inner.registration_lock.lock().unwrap_or_else(|p| p.into_inner());
        let key = format!("f64_counter_vec:{name}");
        let wrap = |inner: prometheus::CounterVec| GuardedCounterVecF64 {
            inner,
            metrics: self.clone(),
            name: name.to_string(),
            label_names: labels.iter().map(|s| s.to_string()).collect(),
            dummy: prometheus::Counter::with_opts(Opts::new(
                "metrics_quota_rejected_total",
                "Detached counter for label values rejected by quota (not rendered)",
            ))
            .expect("static dummy metric name is valid"),
        };
        {
            let guard = self.lock_handles();
            if let Some(MetricHandle::F64CounterVec(existing)) = guard.get(&key) {
                return Ok(wrap(existing.clone()));
            }
        }
        self.validate_vec_labels(name, labels)?;
        self.check_name_free(name)?;
        let metric = prometheus::CounterVec::new(Opts::new(name, help), labels)
            .map_err(|source| MetricsError::InvalidMetric { name: name.to_string(), source })?;
        self.inner.registry.register(Box::new(metric.clone())).map_err(MetricsError::Registry)?;
        self.register_handle(
            key,
            name.to_string(),
            "f64_counter_vec",
            MetricHandle::F64CounterVec(metric.clone()),
        );
        Ok(wrap(metric))
    }

    pub fn f64_gauge_vec(&self, name: &str, help: &str, labels: &[&str]) -> GuardedGaugeVecF64 {
        self.try_f64_gauge_vec(name, help, labels).unwrap_or_else(|e| panic!("{e}"))
    }

    pub fn try_f64_gauge_vec(
        &self,
        name: &str,
        help: &str,
        labels: &[&str],
    ) -> Result<GuardedGaugeVecF64, MetricsError> {
        let _registration_guard =
            self.inner.registration_lock.lock().unwrap_or_else(|p| p.into_inner());
        let key = format!("f64_gauge_vec:{name}");
        let wrap = |inner: prometheus::GaugeVec| GuardedGaugeVecF64 {
            inner,
            metrics: self.clone(),
            name: name.to_string(),
            label_names: labels.iter().map(|s| s.to_string()).collect(),
            dummy: prometheus::Gauge::with_opts(Opts::new(
                "metrics_quota_rejected",
                "Detached gauge for label values rejected by quota (not rendered)",
            ))
            .expect("static dummy metric name is valid"),
        };
        {
            let guard = self.lock_handles();
            if let Some(MetricHandle::F64GaugeVec(existing)) = guard.get(&key) {
                return Ok(wrap(existing.clone()));
            }
        }
        self.validate_vec_labels(name, labels)?;
        self.check_name_free(name)?;
        let metric = prometheus::GaugeVec::new(Opts::new(name, help), labels)
            .map_err(|source| MetricsError::InvalidMetric { name: name.to_string(), source })?;
        self.inner.registry.register(Box::new(metric.clone())).map_err(MetricsError::Registry)?;
        self.register_handle(
            key,
            name.to_string(),
            "f64_gauge_vec",
            MetricHandle::F64GaugeVec(metric.clone()),
        );
        Ok(wrap(metric))
    }

    pub fn unregister(&self, name: &str) -> Result<(), MetricsError> {
        let kind = { self.lock_name_index().get(name).cloned() };
        let Some(kind) = kind else {
            return Err(MetricsError::NotFound { name: name.to_string() });
        };
        let key = format!("{kind}:{name}");
        self.lock_handles().remove(&key);
        self.lock_name_index().remove(name);
        self.inner.cardinality.remove_metric(name);
        Ok(())
    }

    pub fn clear(&self) {
        self.lock_handles().clear();
        self.lock_name_index().clear();
        self.inner.cardinality.clear();
    }

    pub fn render(&self) -> String {
        let mut buf = Vec::new();
        if let Err(e) = self.render_to_writer(&mut buf) {
            tracing::warn!(error = %e, "failed to encode metrics exposition");
            return String::new();
        }
        String::from_utf8_lossy(&buf).into_owned()
    }

    pub fn render_safe(&self) -> String {
        let security = &self.inner.security;
        self.render_filtered(|name| security.is_denied_metric(name).is_none())
    }

    pub fn render_filtered<F>(&self, filter: F) -> String
    where
        F: Fn(&str) -> bool,
    {
        let families = self.inner.registry.gather();
        let filtered: Vec<_> =
            families.into_iter().filter(|family| filter(family.name())).collect();

        let mut buf = Vec::new();
        if let Err(e) = prometheus::TextEncoder::new().encode(&filtered, &mut buf) {
            tracing::warn!(error = %e, "failed to encode filtered metrics");
            return String::new();
        }
        String::from_utf8_lossy(&buf).into_owned()
    }

    pub fn render_to_writer<W: std::io::Write>(&self, writer: &mut W) -> Result<(), MetricsError> {
        self.refresh_process_uptime();
        let families = self.inner.registry.gather();
        prometheus::TextEncoder::new().encode(&families, writer).map_err(MetricsError::Encode)
    }
}
