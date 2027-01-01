// Copyright (c) KanariNetwork, Inc.
// SPDX-License-Identifier: Apache-2.0

//! Integration tests for the metrics facade.

use metrics::{Metrics, Timer, latency_buckets};

#[test]
fn counter_increments_and_renders() {
    let local = Metrics::new();
    let metric = local.counter("integration_counter_total", "test counter");
    metric.inc();
    metric.inc();
    assert_eq!(metric.get(), 2);
    let rendered = local.render();
    assert!(rendered.contains("integration_counter_total 2"));
}

#[test]
fn histogram_default_uses_latency_buckets() {
    let local = Metrics::new();
    let hist = local.histogram_default("integration_hist_seconds", "default buckets");
    hist.observe(0.05);
    let rendered = local.render();
    assert!(rendered.contains("integration_hist_seconds_bucket{le=\"0.05\"} 1"));
}

#[test]
fn timer_records_on_drop() {
    let local = Metrics::new();
    let hist = local.histogram("integration_timer_seconds", "timer", latency_buckets());
    {
        let _t = Timer::new(hist.clone());
        std::thread::sleep(std::time::Duration::from_millis(2));
    }
    let rendered = local.render();
    assert!(rendered.contains("integration_timer_seconds_count 1"), "got: {rendered}");
}

#[test]
fn counter_vec_labels_render() {
    let local = Metrics::new();
    let vec_metric =
        local.counter_vec("integration_rpc_requests_total", "requests", &["method", "status"]);
    vec_metric.with_label_values(&["kanari_getBlock", "ok"]).inc();
    vec_metric.with_label_values(&["kanari_getBlock", "error"]).inc_by(2);
    let rendered = local.render();
    assert!(
        rendered
            .contains("integration_rpc_requests_total{method=\"kanari_getBlock\",status=\"ok\"} 1")
    );
    assert!(
        rendered.contains(
            "integration_rpc_requests_total{method=\"kanari_getBlock\",status=\"error\"} 2"
        )
    );
}

#[test]
fn metrics_is_cloneable() {
    let local = Metrics::new();
    let cloned = local.clone();
    local.counter("integration_clone_total", "clone test").inc();
    let rendered_a = local.render();
    let rendered_b = cloned.render();
    assert!(rendered_a.contains("integration_clone_total 1"));
    assert!(rendered_b.contains("integration_clone_total 1"));
}
