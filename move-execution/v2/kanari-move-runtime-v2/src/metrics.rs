// Copyright (c) KanariNetwork, Inc.
// SPDX-License-Identifier: Apache-2.0

use metrics::{Histogram, IntCounter};

fn latency_buckets() -> Vec<f64> {
    vec![0.000_1, 0.000_5, 0.001, 0.005, 0.01, 0.05, 0.1, 0.25, 0.5, 1.0, 2.5, 5.0]
}

pub fn commit_guard_reject_total() -> IntCounter {
    metrics::counter(
        "kanari_runtime_v2_commit_guard_reject_total",
        "Runtime v2 commits rejected by pointer/blob safety guards",
    )
}

pub fn commits_total() -> IntCounter {
    metrics::counter("kanari_runtime_v2_commits_total", "Runtime v2 commits applied successfully")
}

pub fn pruned_object_versions_total() -> IntCounter {
    metrics::counter(
        "kanari_runtime_v2_pruned_object_versions_total",
        "Versioned object blobs pruned by runtime v2 retention",
    )
}

pub fn apply_changesets_total() -> IntCounter {
    metrics::counter(
        "kanari_runtime_v2_apply_changesets_total",
        "Runtime v2 changesets applied to state overlay",
    )
}

pub fn apply_changeset_seconds() -> Histogram {
    metrics::histogram(
        "kanari_runtime_v2_apply_changeset_seconds",
        "Runtime v2 apply_changeset latency in seconds",
        latency_buckets(),
    )
}

pub fn commit_seconds() -> Histogram {
    metrics::histogram(
        "kanari_runtime_v2_commit_seconds",
        "Runtime v2 commit latency in seconds",
        latency_buckets(),
    )
}
