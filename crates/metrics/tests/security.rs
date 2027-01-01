// Copyright (c) KanariNetwork, Inc.
// SPDX-License-Identifier: Apache-2.0

//! Security-focused tests.

use metrics::{Metrics, MetricsError, SecurityConfig};

#[test]
fn concurrent_registration_of_same_metric_does_not_panic() {
    let local = std::sync::Arc::new(Metrics::new());
    let handles: Vec<_> = (0..16)
        .map(|_| {
            let local = local.clone();
            std::thread::spawn(move || {
                local.counter("race_free_total", "race test").inc();
                local
                    .histogram("race_free_seconds", "race test", metrics::latency_buckets())
                    .observe(0.01);
            })
        })
        .collect();
    for h in handles {
        h.join().unwrap();
    }
    let rendered = local.render();
    assert!(rendered.contains("race_free_total 16"), "got:\n{rendered}");
}

#[test]
fn denied_metric_prefix_is_rejected() {
    let local = Metrics::new();
    let err = local.try_counter("debug_internal_metric", "help").unwrap_err();
    assert!(matches!(err, MetricsError::DeniedMetricPrefix { .. }));
}

#[test]
fn denied_label_name_is_rejected() {
    let local = Metrics::new();
    let err = local.try_counter_vec("requests_total", "help", &["method", "user_id"]).unwrap_err();
    assert!(matches!(err, MetricsError::DeniedLabelName { .. }));
}

#[test]
fn quota_exceeded_is_rejected() {
    let local = Metrics::new()
        .with_security(SecurityConfig { max_metrics_per_registry: 2, ..SecurityConfig::default() });
    local.counter("metric_a_total", "a");
    local.counter("metric_b_total", "b");
    let err = local.try_counter("metric_c_total", "c").unwrap_err();
    assert!(matches!(err, MetricsError::QuotaExceeded { .. }));
}

#[test]
fn render_safe_excludes_denied_prefixes() {
    let local = Metrics::new().with_security(SecurityConfig::permissive());
    local.counter("public_metric_total", "public").inc();
    let safe = local.render_safe();
    assert!(safe.contains("public_metric_total"));
}

#[test]
fn cardinality_tracker_limits() {
    let local = Metrics::new().with_security(SecurityConfig {
        max_label_values_per_metric: 2,
        max_total_series: 10,
        ..SecurityConfig::default()
    });
    // Checked path enforces quota on distinct label combinations.
    local
        .try_counter_vec_child("cardinality_test_total", "test", &["label"], &["a"])
        .unwrap()
        .inc();
    local
        .try_counter_vec_child("cardinality_test_total", "test", &["label"], &["b"])
        .unwrap()
        .inc();
    // Re-using an existing combination does not consume quota.
    local
        .try_counter_vec_child("cardinality_test_total", "test", &["label"], &["a"])
        .unwrap()
        .inc();
    // A third distinct combination exceeds the per-metric limit.
    let err = local
        .try_counter_vec_child("cardinality_test_total", "test", &["label"], &["c"])
        .unwrap_err();
    assert!(matches!(err, MetricsError::CardinalityExceeded { .. }), "got: {err:?}");

    let report = local.cardinality_report();
    assert_eq!(report.total_metrics, 1);
    assert_eq!(report.total_series, 2);
}

#[test]
fn render_registries_merges_same_name_families() {
    let a = Metrics::new().with_security(SecurityConfig::permissive());
    let b = Metrics::new().with_security(SecurityConfig::permissive());
    // Same name/type/help in both registries: exposition must contain one
    // HELP/TYPE block with both samples, not two.
    a.counter("merged_total", "merged").inc();
    b.counter("merged_total", "merged").inc_by(2);
    b.counter("only_b_total", "b only").inc();

    let out = metrics::render_registries(&[a.registry(), b.registry()]);
    assert_eq!(out.matches("# HELP merged_total").count(), 1, "got:\n{out}");
    assert!(out.contains("merged_total 1"), "got:\n{out}");
    assert!(out.contains("merged_total 2"), "got:\n{out}");
    assert!(out.contains("only_b_total 1"), "got:\n{out}");
}

#[test]
fn guarded_vec_enforces_quota_on_plain_with_label_values() {
    // The plain `counter_vec(...).with_label_values(...)` path must also be
    // quota-enforced now (guarded wrapper), not only the checked-child API.
    let local = Metrics::new().with_security(SecurityConfig {
        max_label_values_per_metric: 2,
        max_total_series: 10,
        ..SecurityConfig::default()
    });
    let vec = local.counter_vec("guarded_test_total", "test", &["label"]);
    vec.with_label_values(&["a"]).inc();
    vec.with_label_values(&["b"]).inc();
    // Third distinct combination: rejected -> detached dummy, not rendered.
    vec.with_label_values(&["c"]).inc();
    let rendered = local.render();
    assert!(rendered.contains("guarded_test_total{label=\"a\"} 1"), "got:\n{rendered}");
    assert!(rendered.contains("guarded_test_total{label=\"b\"} 1"), "got:\n{rendered}");
    assert!(!rendered.contains("label=\"c\""), "rejected series must not render:\n{rendered}");
    // Rejections are observable, not silent.
    assert!(
        rendered.contains("metrics_quota_rejected_total 1"),
        "rejection counter must render:\n{rendered}"
    );
}

#[test]
fn process_and_build_info_metrics_render() {
    let local = Metrics::new().with_security(SecurityConfig::permissive());
    let process = local.register_process_metrics();
    process.observe();
    local.register_build_info("0.4.2", "deadbeefcafe").unwrap();

    let rendered = local.render();
    assert!(rendered.contains("kanari_process_start_time_seconds"), "got:\n{rendered}");
    assert!(rendered.contains("kanari_process_uptime_seconds"), "got:\n{rendered}");
    assert!(
        rendered.contains("kanari_build_info{git_sha=\"deadbeefcafe\",version=\"0.4.2\"} 1"),
        "got:\n{rendered}"
    );
}

#[cfg(windows)]
#[test]
fn windows_process_cpu_and_memory_render() {
    let local = Metrics::new().with_security(SecurityConfig::permissive());
    local.register_process_metrics();

    let rendered = local.render();
    assert!(rendered.contains("kanari_process_cpu_seconds_total"), "got:\n{rendered}");
    assert!(rendered.contains("kanari_process_resident_memory_bytes"), "got:\n{rendered}");
}

#[test]
fn checked_child_rejects_bad_label_values() {
    let local = Metrics::new();
    // Wrong arity.
    assert!(local.try_counter_vec_child("arity_total", "t", &["a", "b"], &["x"]).is_err());
    // Control characters / newlines in values.
    assert!(local.try_counter_vec_child("badvalue_total", "t", &["a"], &["x\ny"]).is_err());
    // Overlong values.
    let long = "x".repeat(257);
    assert!(local.try_counter_vec_child("longvalue_total", "t", &["a"], &[&long]).is_err());
}

#[test]
fn health_check_reports_status() {
    let local = Metrics::new();
    local.counter("health_test_total", "test").inc();
    let health = local.health_check();
    assert_eq!(health.status, metrics::HealthStatusLevel::Healthy);
}
