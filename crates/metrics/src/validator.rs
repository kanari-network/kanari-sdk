// Copyright (c) KanariNetwork, Inc.
// SPDX-License-Identifier: Apache-2.0

//! Metric name validation.

use crate::error::MetricsError;

/// Validates metric names according to Prometheus naming conventions.
pub struct MetricNameValidator;

impl MetricNameValidator {
    /// Validate a metric name.
    ///
    /// # Rules
    /// - Must not be empty
    /// - Must be <= 255 characters
    /// - Must match `[a-zA-Z_:][a-zA-Z0-9_:]*`
    pub fn validate(name: &str) -> Result<(), MetricsError> {
        if name.is_empty() {
            return Err(MetricsError::InvalidMetricName {
                name: name.to_string(),
                reason: "name cannot be empty".to_string(),
            });
        }

        if name.len() > 255 {
            return Err(MetricsError::InvalidMetricName {
                name: name.to_string(),
                reason: "name too long (max 255 chars)".to_string(),
            });
        }

        let mut chars = name.chars();
        let first = chars.next().unwrap();
        if !first.is_ascii_alphabetic() && first != '_' && first != ':' {
            return Err(MetricsError::InvalidMetricName {
                name: name.to_string(),
                reason: "must start with [a-zA-Z_:]".to_string(),
            });
        }

        for c in chars {
            if !c.is_ascii_alphanumeric() && c != '_' && c != ':' {
                return Err(MetricsError::InvalidMetricName {
                    name: name.to_string(),
                    reason: "must contain only [a-zA-Z0-9_:]".to_string(),
                });
            }
        }

        Ok(())
    }
}
