// Copyright (c) KanariNetwork, Inc.
// SPDX-License-Identifier: Apache-2.0

//! Shared exact decimal string codec for the fixed-decimal settlement coins.
//!
//! Both KANARI (9 decimals) and USD (6 decimals) use the same pure-integer
//! parse/format algorithm. Keeping it here avoids two drifting copies while
//! `GasModule` and `UsdModule` retain their public wrappers and error labels.

use anyhow::{Context, Result};

/// Parse `s` into base units with `decimals` fraction digits.
pub(crate) fn parse_decimal(s: &str, decimals: u32, label: &str) -> Result<u64> {
    let trimmed = s.trim();
    if trimmed.is_empty() || trimmed.starts_with('-') {
        anyhow::bail!("invalid {label} amount: {s:?}");
    }
    let mut parts = trimmed.split('.');
    let int_part = parts.next().unwrap_or("0");
    let frac_part = parts.next().unwrap_or("");
    if parts.next().is_some() {
        anyhow::bail!("invalid {label} amount: {s:?}");
    }
    let int_digits = if int_part.is_empty() { "0" } else { int_part };
    if !int_digits.bytes().all(|b| b.is_ascii_digit())
        || !frac_part.bytes().all(|b| b.is_ascii_digit())
    {
        anyhow::bail!("invalid {label} amount: {s:?}");
    }
    if frac_part.len() > decimals as usize {
        anyhow::bail!("too many fraction digits (max {decimals}): {s:?}");
    }
    let mut frac_padded = frac_part.to_string();
    while frac_padded.len() < decimals as usize {
        frac_padded.push('0');
    }
    let combined = format!("{int_digits}{frac_padded}");
    let normalized = combined.trim_start_matches('0');
    let normalized = if normalized.is_empty() { "0" } else { normalized };
    normalized.parse::<u64>().with_context(|| format!("{label} amount overflows u64: {s:?}"))
}

/// Format base units as a decimal string with `decimals` fraction digits,
/// trimming trailing zeros.
pub(crate) fn format_decimal(units: u64, decimals: u32) -> String {
    let digits = units.to_string();
    let scale = decimals as usize;
    if digits.len() <= scale {
        let frac = format!("{:0>width$}", digits, width = scale);
        let trimmed = frac.trim_end_matches('0');
        if trimmed.is_empty() {
            return "0".to_string();
        }
        return format!("0.{trimmed}");
    }
    let split = digits.len() - scale;
    let (int_part, frac_part) = digits.split_at(split);
    let trimmed = frac_part.trim_end_matches('0');
    if trimmed.is_empty() { int_part.to_string() } else { format!("{int_part}.{trimmed}") }
}
