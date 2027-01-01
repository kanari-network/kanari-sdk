// Copyright (c) KanariNetwork, Inc.
// SPDX-License-Identifier: Apache-2.0

//! Metric annotations for documentation and metadata.

use std::collections::HashMap;

/// Metadata annotations for a metric.
#[derive(Debug, Clone, Default)]
pub struct MetricAnnotations {
    /// Unit of measurement (e.g., "seconds", "bytes", "requests")
    pub unit: Option<String>,
    /// Stability level: "stable", "experimental", "deprecated"
    pub stability: Option<String>,
    /// Owner team or person
    pub owner: Option<String>,
    /// Additional custom metadata
    pub custom: HashMap<String, String>,
}
