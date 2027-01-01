// Copyright (c) KanariNetwork, Inc.
// SPDX-License-Identifier: Apache-2.0

//! Predefined bucket presets for common metric types.

use prometheus::Histogram;
use std::time::Instant;

/// Latency buckets in seconds, tuned for sub-millisecond to multi-second ops.
#[must_use]
pub fn latency_buckets() -> Vec<f64> {
    vec![0.000_1, 0.000_5, 0.001, 0.005, 0.01, 0.05, 0.1, 0.25, 0.5, 1.0, 2.5, 5.0, 10.0]
}

/// Backwards-compatible alias for [`latency_buckets`].
#[must_use]
pub fn default_latency_buckets() -> Vec<f64> {
    latency_buckets()
}

/// Byte-size buckets (1 KiB .. 1 GiB), useful for payload/state/DB metrics.
#[must_use]
pub fn bytes_buckets() -> Vec<f64> {
    vec![
        1_024.0,
        4_096.0,
        16_384.0,
        65_536.0,
        262_144.0,
        1_048_576.0,
        4_194_304.0,
        16_777_216.0,
        67_108_864.0,
        268_435_456.0,
        1_073_741_824.0,
    ]
}

/// Cardinality/count buckets, useful for batch sizes, object counts, queue depth.
#[must_use]
pub fn count_buckets() -> Vec<f64> {
    vec![1.0, 2.0, 5.0, 10.0, 25.0, 50.0, 100.0, 250.0, 500.0, 1_000.0, 5_000.0, 10_000.0]
}

/// Observe `started.elapsed()` on `histogram` in seconds.
pub fn observe_duration(histogram: &Histogram, started: Instant) {
    histogram.observe(started.elapsed().as_secs_f64());
}
