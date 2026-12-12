use kanari_crypto::keys::{CurveType, KeyPair};
use kanari_crypto::signatures::{sign_message, verify_signature};
use std::str::FromStr;

#[test]
fn zklogin_sign_route_rejected_matches_model() {
    let err = sign_message("00", b"hello", CurveType::ZkLogin).unwrap_err();
    let msg = err.to_string().to_lowercase();
    assert!(msg.contains("zklogin"));
}

#[test]
fn mlkem_sign_route_rejected_matches_model() {
    // ML-KEM is a KEM: wallet keys exist, but signing must fail closed
    // at every parameter set.
    for curve in [CurveType::MlKem512, CurveType::MlKem768, CurveType::MlKem1024] {
        let err = sign_message("00", b"hello", curve).unwrap_err();
        let msg = err.to_string().to_lowercase();
        assert!(msg.contains("ml-kem"), "{curve}: {msg}");
        assert!(msg.contains("cannot sign"), "{curve}: {msg}");
    }
}

#[test]
fn verify_requires_tagged_address_matches_model() {
    // Model: verificationRequiresTaggedAddress = true
    let err = verify_signature("0xabc", b"hello", &[1, 2, 3]).unwrap_err();
    let msg = err.to_string().to_lowercase();
    assert!(msg.contains("tagged address"));
}

#[test]
fn parse_tagged_address_roundtrip_for_canonical_tags() {
    let cases = [
        "K256:0xabc",
        "P256:0xabc",
        "Ed25519:0xabc",
        "Dilithium2:0xabc",
        "Dilithium3:0xabc",
        "Dilithium5:0xabc",
        "SphincsPlusSha256Robust:0xabc",
        // Canonical Display spellings for the FN-DSA curves.
        "Falcon512:0xabc",
        "Falcon1024:0xabc",
        "MlKem512:0xabc",
        "MlKem768:0xabc",
        "MlKem1024:0xabc",
        "Ed25519Dilithium3:0xabc",
        "K256Dilithium3:0xabc",
        "ZkLogin:0xabc",
    ];
    for input in cases {
        let (curve, addr) = KeyPair::parse_tagged_address(input).expect("parse tagged");
        assert_eq!(addr, "0xabc");
        let rendered = format!("{}:{}", curve, addr);
        assert_eq!(rendered, input);
    }
}

#[test]
fn invalid_curve_tags_rejected_matches_model() {
    assert!(CurveType::from_str("UnknownCurve").is_err());
    assert!(KeyPair::parse_tagged_address("Bad:0xabc").is_none());
    assert!(KeyPair::parse_tagged_address("no-colon").is_none());
}

#[test]
fn malformed_inputs_not_accepted_on_any_verify_route() {
    // Not cryptographic correctness; malformed inputs must not verify as valid.
    let cases = [
        "K256:0xabc",
        "P256:0xabc",
        "Ed25519:0xabc",
        "Dilithium2:0xabc",
        "Dilithium3:0xabc",
        "Dilithium5:0xabc",
        "SphincsPlusSha256Robust:0xabc",
        // Canonical Display spellings for the FN-DSA curves.
        "Falcon512:0xabc",
        "Falcon1024:0xabc",
        "MlKem512:0xabc",
        "MlKem768:0xabc",
        "MlKem1024:0xabc",
        "Ed25519Dilithium3:0xabc:0xdef",
        "K256Dilithium3:0xabc:0xdef",
        "ZkLogin:0xabc",
    ];
    for tagged in cases {
        let res = verify_signature(tagged, b"msg", b"bad");
        assert!(!matches!(res, Ok(true)), "must not verify as valid: {tagged}");
    }
}
