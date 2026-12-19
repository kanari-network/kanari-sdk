// Copyright (c) KanariNetwork, Inc.
// SPDX-License-Identifier: Apache-2.0

use std::sync::LazyLock;

use crate::keys::CurveType;

/// Curves frontends may offer for wallet creation: signing curves only
/// (upstream `CurveType::ALL`). KEM-only curves (ML-KEM,
/// P384r1MLKEM1024) are deliberately excluded: they encapsulate secrets
/// but cannot sign, so a wallet on them can never send funds.
/// `CurveType::ZkLogin` is also excluded — it has no key material
/// (`generate_keypair` rejects it) but remains parseable for
/// tagged-address routing. Names are `CurveType` Display spellings,
/// accepted back through `FromStr`.
pub static SUPPORTED_CURVES: LazyLock<Vec<CurveType>> = LazyLock::new(|| CurveType::ALL.to_vec());

#[cfg(test)]
mod tests {
    use std::str::FromStr;

    use super::{CurveType, SUPPORTED_CURVES};

    #[test]
    fn every_supported_curve_round_trips_through_display_and_from_str() {
        for curve in SUPPORTED_CURVES.iter() {
            let name = curve.to_string();
            assert_eq!(
                CurveType::from_str(&name).ok(),
                Some(*curve),
                "Display spelling {name} must parse back to {curve:?}"
            );
        }
    }

    #[test]
    fn registry_is_exactly_the_upstream_signing_curves() {
        assert_eq!(SUPPORTED_CURVES.as_slice(), CurveType::ALL);
        assert!(
            !SUPPORTED_CURVES.contains(&CurveType::ZkLogin),
            "ZkLogin has no key material and must stay out of the registry"
        );
        assert_eq!(CurveType::from_str("ZkLogin").ok(), Some(CurveType::ZkLogin));
    }
}
