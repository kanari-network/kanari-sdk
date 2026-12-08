use kanari_crypto::keys::CurveType;
use std::str::FromStr;

#[test]
fn curve_classification_matches_model() {
    // Classical
    for c in [CurveType::K256, CurveType::P256, CurveType::Ed25519] {
        assert!(!c.is_post_quantum());
        assert!(!c.is_hybrid());
        assert!(c.security_level() > 0);
    }

    // Pure PQ
    for c in [
        CurveType::Dilithium2,
        CurveType::Dilithium3,
        CurveType::Dilithium5,
        CurveType::SphincsPlusSha256Robust,
        CurveType::Falcon512,
        CurveType::Falcon1024,
    ] {
        assert!(c.is_post_quantum());
        assert!(!c.is_hybrid());
    }

    // Hybrid (also PQ)
    for c in [CurveType::Ed25519Dilithium3, CurveType::K256Dilithium3] {
        assert!(c.is_hybrid());
        assert!(c.is_post_quantum());
    }

    // ZkLogin special case
    assert!(!CurveType::ZkLogin.is_post_quantum());
    assert!(!CurveType::ZkLogin.is_hybrid());
    assert_eq!(CurveType::ZkLogin.security_level(), 5);
}

#[test]
fn curve_tag_parse_roundtrip_matches_model() {
    let cases = [
        ("K256", CurveType::K256),
        ("P256", CurveType::P256),
        ("Ed25519", CurveType::Ed25519),
        ("Dilithium2", CurveType::Dilithium2),
        ("Dilithium3", CurveType::Dilithium3),
        ("Dilithium5", CurveType::Dilithium5),
        ("SphincsPlusSha256Robust", CurveType::SphincsPlusSha256Robust),
        ("Falcon512", CurveType::Falcon512),
        ("Falcon1024", CurveType::Falcon1024),
        ("Ed25519Dilithium3", CurveType::Ed25519Dilithium3),
        ("K256Dilithium3", CurveType::K256Dilithium3),
        ("ZkLogin", CurveType::ZkLogin),
    ];
    for (tag, curve) in cases {
        assert_eq!(CurveType::from_str(tag).unwrap(), curve);
        assert_eq!(curve.to_string(), tag);
    }

    // Aliases mirrored by Lean model
    assert_eq!(CurveType::from_str("FnDsa512").unwrap(), CurveType::Falcon512);
    assert_eq!(CurveType::from_str("FN-DSA-512").unwrap(), CurveType::Falcon512);
    assert_eq!(CurveType::from_str("FnDsa1024").unwrap(), CurveType::Falcon1024);
    assert_eq!(CurveType::from_str("FN-DSA-1024").unwrap(), CurveType::Falcon1024);
}

#[test]
fn quantum_resistant_policy_model_decisions() {
    // Mirrors Lean Policy decisions.
    let pq_only_accept = [
        CurveType::Dilithium2,
        CurveType::Dilithium3,
        CurveType::Dilithium5,
        CurveType::SphincsPlusSha256Robust,
        CurveType::Falcon512,
        CurveType::Falcon1024,
    ];
    for c in pq_only_accept {
        assert!(c.is_post_quantum());
        assert!(!c.is_hybrid());
    }

    let rejected_by_pq_only = [
        CurveType::K256,
        CurveType::P256,
        CurveType::Ed25519,
        CurveType::Ed25519Dilithium3,
        CurveType::K256Dilithium3,
        CurveType::ZkLogin,
    ];
    for c in rejected_by_pq_only {
        assert!(!(c.is_post_quantum() && !c.is_hybrid()));
    }
}
