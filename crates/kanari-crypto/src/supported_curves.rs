// Copyright (c) KanariNetwork, Inc.
// SPDX-License-Identifier: Apache-2.0

use std::sync::LazyLock;

use crate::keys::CurveType;

/// Key-establishment curves upstream keeps out of `CurveType::ALL` (which
/// lists signature algorithms only). These materialize keypairs through
/// this gateway but never sign; the gateway must decide explicitly whether
/// a new KEM variant joins this list.
pub const SUPPORTED_KEM_CURVES: &[CurveType] =
    &[CurveType::MlKem512, CurveType::MlKem768, CurveType::MlKem1024, CurveType::P384MlKem1024];

/// Every curve that can materialize a keypair through this gateway.
///
/// Built, not maintained by hand: signature curves come straight from
/// upstream's `CurveType::ALL` (so a new signing variant shows up here
/// automatically) and KEM curves come from [`SUPPORTED_KEM_CURVES`].
/// `CurveType::ZkLogin` is deliberately excluded - it is a session
/// identity with no key material to generate (`generate_keypair` rejects
/// it); it remains parseable via `FromStr` for tagged-address routing.
/// Names come from `CurveType`'s `Display` and are accepted back through
/// `FromStr`.
pub static SUPPORTED_CURVES: LazyLock<Vec<CurveType>> = LazyLock::new(|| {
    let mut curves = CurveType::ALL.to_vec();
    curves.extend_from_slice(SUPPORTED_KEM_CURVES);
    curves
});

#[cfg(test)]
mod tests {
    use std::str::FromStr;

    use super::{CurveType, SUPPORTED_CURVES, SUPPORTED_KEM_CURVES};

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
    fn registry_covers_every_keypair_capable_variant_exactly_once() {
        use std::collections::HashSet;

        let seen: HashSet<&CurveType> = SUPPORTED_CURVES.iter().collect();
        assert_eq!(seen.len(), SUPPORTED_CURVES.len(), "registry must not repeat a curve");

        // Completeness against upstream: every signing curve upstream
        // publishes must be reachable through the gateway, and every KEM
        // curve the gateway opts into must exist upstream. A new upstream
        // signing variant therefore cannot silently miss the registry -
        // it arrives via `CurveType::ALL` automatically.
        for curve in CurveType::ALL {
            assert!(seen.contains(curve), "registry is missing upstream signing curve {curve:?}");
        }
        for curve in SUPPORTED_KEM_CURVES {
            assert!(seen.contains(curve), "KEM allowlist entry {curve:?} missing from registry");
            assert!(
                !CurveType::ALL.contains(curve),
                "{curve:?} is in both ALL and the KEM allowlist; deduplicate the sources"
            );
        }
        assert!(
            !seen.contains(&CurveType::ZkLogin),
            "ZkLogin has no key material and must stay out of the registry"
        );
        assert_eq!(CurveType::from_str("ZkLogin").ok(), Some(CurveType::ZkLogin));
        assert_eq!(
            SUPPORTED_CURVES.len(),
            CurveType::ALL.len() + SUPPORTED_KEM_CURVES.len(),
            "registry size must equal upstream signing curves + gateway KEM opt-ins"
        );
    }
}
