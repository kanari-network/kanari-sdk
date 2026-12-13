// Copyright (c) KanariNetwork, Inc.
// SPDX-License-Identifier: Apache-2.0

use super::super::test_fixtures::{
    jwks_fixture, sign_raw_payload_jwt, sign_test_jwt, test_rsa_key,
};
use super::*;

fn test_jwt() -> String {
    // header {"alg":"RS256"} . payload {"iss":...,"aud":"client123","sub":"user456","exp":9999999999}
    let payload = general_purpose::URL_SAFE_NO_PAD.encode(
            r#"{"iss":"https://accounts.google.com","aud":"client123","sub":"user456","exp":9999999999}"#,
        );
    format!("e30.{payload}.e30")
}

#[test]
fn decodes_claims() {
    let claims = decode_jwt_claims(&test_jwt()).unwrap();
    assert_eq!(claims.iss, ISS_GOOGLE);
    assert!(claims.aud.contains("client123"));
    assert_eq!(claims.sub, "user456");
}

#[test]
fn derives_stable_address_v2() {
    let salt = [7u8; 32];
    let a = derive_zklogin_address_v2(ISS_GOOGLE, "client123", "user456", &salt).unwrap();
    let b = derive_zklogin_address_v2(ISS_GOOGLE, "client123", "user456", &salt).unwrap();
    assert_eq!(a, b);
    assert!(a.starts_with("0x") && a.len() == 66);
    // Different sub => different address.
    let c = derive_zklogin_address_v2(ISS_GOOGLE, "client123", "other", &salt).unwrap();
    assert_ne!(a, c);
}

#[test]
fn generate_salt_is_random_32_bytes() {
    let a = generate_salt().unwrap();
    let b = generate_salt().unwrap();
    assert_eq!(a.len(), 32);
    assert_ne!(a, b);
    // Any fixed salt value feeds the address derivation end to end.
    let addr =
        derive_zklogin_address_v2("https://accounts.google.com", "kanari-test-client", "1234", &a)
            .unwrap();
    assert!(addr.starts_with("0x") && addr.len() == 66);
}

#[test]
fn rejects_bad_salt_and_empty_claims() {
    assert!(derive_zklogin_address_v2(ISS_GOOGLE, "a", "b", &[0u8; 16]).is_err());
    assert!(derive_zklogin_address_v2("", "a", "b", &[0u8; 32]).is_err());
    assert!(derive_zklogin_address_v2(ISS_GOOGLE, "a", &"x".repeat(65), &[0u8; 32]).is_err());
    assert!(derive_zklogin_address_v2(ISS_GOOGLE, &"y".repeat(97), "b", &[0u8; 32]).is_err());
}

#[test]
fn checks_expiry() {
    let claims = decode_jwt_claims(&test_jwt()).unwrap();
    assert!(verify_claims_timing(&claims, 1_000_000).is_ok());
    assert!(verify_claims_timing(&claims, 9_999_999_999 + 61).is_err());
}

#[test]
fn checks_iat_not_in_future() {
    let mut claims = decode_jwt_claims(&test_jwt()).unwrap();
    // No iat => no extra bound (exp still governs).
    assert!(verify_claims_timing(&claims, 1_000_000).is_ok());
    // iat within leeway (now + 60) is tolerated (clock skew).
    claims.iat = Some(1_000_000 + 60);
    assert!(verify_claims_timing(&claims, 1_000_000).is_ok());
    // iat beyond leeway in the future fails closed.
    claims.iat = Some(1_000_000 + 61);
    assert!(verify_claims_timing(&claims, 1_000_000).is_err());
}

#[test]
fn checks_nbf_not_in_future() {
    let mut claims = decode_jwt_claims(&test_jwt()).unwrap();
    // nbf at/before now passes.
    claims.nbf = Some(1_000_000);
    assert!(verify_claims_timing(&claims, 1_000_000).is_ok());
    // nbf exactly at the leeway boundary is tolerated.
    claims.nbf = Some(1_000_000 + 60);
    assert!(verify_claims_timing(&claims, 1_000_000).is_ok());
    // nbf in the future beyond leeway fails closed.
    claims.nbf = Some(1_000_000 + 61);
    assert!(verify_claims_timing(&claims, 1_000_000).is_err());
}

#[test]
fn ephemeral_secret_public_mismatch_is_rejected() {
    let a = EphemeralKeypair::from_seed(&[21u8; 64]).unwrap();
    let b = EphemeralKeypair::from_seed(&[22u8; 64]).unwrap();
    // Crossed pair (secret of A, public of B) must not restore.
    assert!(
        EphemeralKeypair::from_secret_and_public(&a.secret_bytes(), &b.public_bytes()).is_err()
    );
    // Truncated/wrong-size inputs fail closed without panic.
    assert!(EphemeralKeypair::from_secret(&a.secret_bytes()[..32]).is_err());
    assert!(
        EphemeralKeypair::from_secret_and_public(&a.secret_bytes(), &b.public_bytes()[..100])
            .is_err()
    );
    // Correct pair restores and signs/verifies.
    let restored =
        EphemeralKeypair::from_secret_and_public(&a.secret_bytes(), &a.public_bytes()).unwrap();
    let sig = restored.sign(b"probe").unwrap();
    assert!(EphemeralKeypair::verify(&a.public_bytes(), b"probe", &sig).is_ok());
    // Signing-only instance signs; public is empty by design.
    let signing_only = EphemeralKeypair::from_secret(&a.secret_bytes()).unwrap();
    assert!(signing_only.public_bytes().is_empty());
    let sig2 = signing_only.sign(b"probe").unwrap();
    assert!(EphemeralKeypair::verify(&a.public_bytes(), b"probe", &sig2).is_ok());
}

#[test]
fn ephemeral_sign_verify_roundtrip() {
    let kp = EphemeralKeypair::from_seed(&[9u8; 64]).unwrap();
    let msg = b"kanari zklogin ephemeral test";
    let sig = kp.sign(msg).unwrap();
    assert!(EphemeralKeypair::verify(&kp.public_bytes(), msg, &sig).is_ok());
    assert!(EphemeralKeypair::verify(&kp.public_bytes(), b"other", &sig).is_err());
}

#[test]
fn nonce_claim_is_enforced_on_the_standard_path() {
    // Nonce binding is enforced inside `verify_jwt_with_jwks` (the same
    // call login, the app, and the chain all use) — no separate helper.
    let (_, _, der) = test_rsa_key();
    let jwks = jwks_fixture("test-key-1");
    let kp = EphemeralKeypair::from_seed(&[3u8; 64]).unwrap();
    let randomness = [5u8; 32];
    let good_nonce = compute_nonce(&kp.public_bytes(), 42, &randomness);
    let mint = |nonce_json: &str| {
        sign_test_jwt(
            &der,
            "test-key-1",
            &format!(
                r#"{{"iss":"https://accounts.google.com","aud":"client123","sub":"user456","exp":9999999999,"nonce":{nonce_json}}}"#,
            ),
        )
    };
    // Matching nonce passes.
    let jwt = mint(&format!(r#""{good_nonce}""#));
    assert!(
        verify_jwt_with_jwks(&jwt, &jwks, ISS_GOOGLE, "client123", Some(&good_nonce), 1_000_000)
            .is_ok()
    );
    // Wrong epoch => different nonce => fail.
    let bad_nonce = compute_nonce(&kp.public_bytes(), 43, &randomness);
    assert!(
        verify_jwt_with_jwks(&jwt, &jwks, ISS_GOOGLE, "client123", Some(&bad_nonce), 1_000_000)
            .is_err()
    );
    // Missing nonce fails closed when one is expected...
    let bare = mint("null");
    assert!(
        verify_jwt_with_jwks(&bare, &jwks, ISS_GOOGLE, "client123", Some(&good_nonce), 1_000_000)
            .is_err()
    );
    // ...and passes when the caller does not bind one.
    assert!(verify_jwt_with_jwks(&bare, &jwks, ISS_GOOGLE, "client123", None, 1_000_000).is_ok());
}

#[test]
fn verifies_jwt_against_jwks() {
    let (_, _, der) = test_rsa_key();
    let jwks = jwks_fixture("test-key-1");
    let jwt = sign_test_jwt(
        &der,
        "test-key-1",
        r#"{"iss":"https://accounts.google.com","aud":"client123","sub":"user456","exp":9999999999}"#,
    );
    let claims =
        verify_jwt_with_jwks(&jwt, &jwks, ISS_GOOGLE, "client123", None, 1_000_000).unwrap();
    assert_eq!(claims.sub, "user456");
}

#[test]
fn rejects_unknown_kid_and_tampered_sig() {
    let (_, _, der) = test_rsa_key();
    let jwks = jwks_fixture("test-key-1");
    let jwt = sign_test_jwt(
        &der,
        "test-key-1",
        r#"{"iss":"https://accounts.google.com","aud":"client123","sub":"user456","exp":9999999999}"#,
    );
    // Unknown kid.
    let mut parts: Vec<&str> = jwt.split('.').collect();
    let bad_kid_header =
        general_purpose::URL_SAFE_NO_PAD.encode(r#"{"alg":"RS256","kid":"nope","typ":"JWT"}"#);
    let bad_kid = format!("{}.{}.{}", bad_kid_header, parts[1], parts[2]);
    assert!(
        verify_jwt_with_jwks(&bad_kid, &jwks, ISS_GOOGLE, "client123", None, 1_000_000).is_err()
    );
    // Tampered signature.
    parts[2] = "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA";
    let bad_sig = parts.join(".");
    assert!(
        verify_jwt_with_jwks(&bad_sig, &jwks, ISS_GOOGLE, "client123", None, 1_000_000).is_err()
    );
    // Wrong audience.
    assert!(verify_jwt_with_jwks(&jwt, &jwks, ISS_GOOGLE, "other", None, 1_000_000).is_err());
}

#[test]
fn rejects_empty_sub() {
    let (_, _, der) = test_rsa_key();
    let jwks = jwks_fixture("test-key-1");
    for sub in [r#""#.to_string(), "   ".to_string()] {
        let jwt = sign_raw_payload_jwt(
            &der,
            "test-key-1",
            &format!(
                r#"{{"iss":"https://accounts.google.com","aud":"client123","sub":{sub},"exp":9999999999}}"#
            ),
        );
        assert!(
            verify_jwt_with_jwks(&jwt, &jwks, ISS_GOOGLE, "client123", None, 1_000_000).is_err(),
            "empty/blank sub must be rejected"
        );
    }
}

#[test]
fn full_client_flow() {
    // iss/aud/sub from JWT + standard salt => address; ephemeral nonce
    // binding re-derives exactly (checked via `compute_nonce`).
    let claims = decode_jwt_claims(&test_jwt()).unwrap();
    let salt: [u8; 32] = [7u8; 32];
    let addr = derive_zklogin_address_v2(&claims.iss, "client123", &claims.sub, &salt).unwrap();
    assert!(addr.starts_with("0x"));
    let kp = EphemeralKeypair::from_seed(&[13u8; 64]).unwrap();
    let randomness = [17u8; 32];
    let nonce = compute_nonce(&kp.public_bytes(), 100, &randomness);
    let mut with_nonce = claims.clone();
    with_nonce.nonce = Some(nonce);
    assert_eq!(
        compute_nonce(&kp.public_bytes(), 100, &randomness),
        with_nonce.nonce.clone().unwrap()
    );
    assert!(verify_claims_timing(&with_nonce, 1_000_000).is_ok());
}
