// Copyright (c) KanariNetwork, Inc.
// SPDX-License-Identifier: Apache-2.0

//! Cardinality tracking for preventing cardinality explosion.

use crate::config::SecurityConfig;
use crate::error::MetricsError;
use std::collections::{HashMap, HashSet};
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};

/// Tracks cardinality (number of *distinct* label combinations) per metric.
///
/// This is essential for preventing cardinality explosion attacks where
/// an attacker creates millions of unique label combinations to exhaust
/// memory and crash the process. Re-recording an already-seen combination
/// is a no-op (it does not consume quota).
#[derive(Debug, Default)]
pub(crate) struct CardinalityTracker {
    /// Per-metric set of distinct label-value combinations seen.
    per_metric: Mutex<HashMap<String, HashSet<String>>>,
    /// Total distinct series count across all metrics.
    total_series: AtomicUsize,
}

impl CardinalityTracker {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    /// Record a label-value combination for a metric, enforcing limits only
    /// for *new* distinct combinations. Returns `Err` if a limit would be exceeded.
    pub(crate) fn record_label_values(
        &self,
        metric_name: &str,
        values: &[&str],
        config: &SecurityConfig,
    ) -> Result<(), MetricsError> {
        // Length-prefixed key avoids ambiguity between ["ab","c"] and ["a","bc"].
        let mut key = String::new();
        for v in values {
            key.push_str(&v.len().to_string());
            key.push(':');
            key.push_str(v);
            key.push('\u{1f}');
        }
        let mut per_metric = self.per_metric.lock().unwrap_or_else(|p| p.into_inner());
        let seen = per_metric.entry(metric_name.to_string()).or_default();
        if seen.contains(&key) {
            return Ok(());
        }
        let current = seen.len();
        if current >= config.max_label_values_per_metric {
            return Err(MetricsError::CardinalityExceeded {
                name: metric_name.to_string(),
                current,
                limit: config.max_label_values_per_metric,
            });
        }
        let total = self.total_series.load(Ordering::Relaxed);
        if total >= config.max_total_series {
            return Err(MetricsError::TotalSeriesExceeded {
                current: total,
                limit: config.max_total_series,
            });
        }
        seen.insert(key);
        self.total_series.fetch_add(1, Ordering::Relaxed);
        Ok(())
    }

    /// Remove a metric's cardinality count (on unregister).
    pub(crate) fn remove_metric(&self, metric_name: &str) {
        let mut per_metric = self.per_metric.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(seen) = per_metric.remove(metric_name) {
            self.total_series.fetch_sub(seen.len(), Ordering::Relaxed);
        }
    }

    /// Clear all cardinality counts.
    pub(crate) fn clear(&self) {
        let mut per_metric = self.per_metric.lock().unwrap_or_else(|p| p.into_inner());
        per_metric.clear();
        self.total_series.store(0, Ordering::Relaxed);
    }

    /// Get a snapshot of cardinality per metric.
    pub(crate) fn snapshot(&self) -> HashMap<String, usize> {
        self.per_metric
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .iter()
            .map(|(k, v)| (k.clone(), v.len()))
            .collect()
    }

    /// Get total series count.
    pub(crate) fn total(&self) -> usize {
        self.total_series.load(Ordering::Relaxed)
    }
}

/// Report of cardinality usage across all metrics.
#[derive(Debug, Clone)]
pub struct CardinalityReport {
    /// Total number of distinct metric names.
    pub total_metrics: usize,
    /// Total number of time series (label combinations).
    pub total_series: usize,
    /// Top N metrics by cardinality (metric_name, count).
    pub top_metrics: Vec<(String, usize)>,
}
