// Copyright (c) KanariNetwork, Inc.
// SPDX-License-Identifier: Apache-2.0

//! Health check types for the metrics system.

/// Health status level.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HealthStatusLevel {
    Healthy,
    Warning,
    Critical,
}

/// Health status of the metrics system.
#[derive(Debug, Clone)]
pub struct HealthStatus {
    pub status: HealthStatusLevel,
    pub total_metrics: usize,
    pub total_series: usize,
    pub max_series: usize,
    pub security_violations: usize,
}
