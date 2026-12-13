// Copyright (c) KanariNetwork, Inc.
// SPDX-License-Identifier: Apache-2.0

use super::super::test_fixtures::{
    jwks_fixture, sign_test_jwt, test_rsa_key, test_rsa_key_with_seed,
};
use super::*;
use crate::signatures::zklogin::{
    ISS_GOOGLE, decode_jwt_claims, derive_zklogin_address_v2, ephemeral_pubkey_hash,
};

const TEST_AUD: &str = "kanari-test-client";

fn fixture_ephemeral() -> (Vec<u8>, Vec<u8>) {
    // Same deterministic fixture as the Move tests: seed [42u8; 48].
    let kp = EphemeralKeypair::from_seed(&[42u8; 64]).unwrap();
    let msg = b"kanari ephemeral fixture";
    let sig = kp.sign(msg).unwrap();
    (kp.public_bytes(), sig)
}

/// Serializes tests that install the process-global admission policy.
static POLICY_TEST_MUTEX: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn fixture_jwks() -> JwksDocument {
    jwks_fixture("local-1")
}

/// Strict admission options for the JWT fixture: chain-pinned local
/// JWKS plus allow-lists covering exactly the fixture claims.
fn admit_jwt_opts() -> AdmitOptions {
    AdmitOptions {
        vk_pins: vec![],
        allowed_issuers: vec![ISS_GOOGLE.to_string()],
        allowed_audiences: vec![TEST_AUD.to_string()],
        pinned_jwks: Some(fixture_jwks()),
    }
}

/// Install the fixture JWT admission policy globally (dispatch path)
/// and return the serial-test guard. Callers MUST
/// [`clear_zklogin_admission_policy`] before dropping the guard.
fn install_fixture_jwt_policy() -> std::sync::MutexGuard<'static, ()> {
    let guard = POLICY_TEST_MUTEX.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    install_zklogin_admission_policy(ZkLoginAdmissionPolicy {
        vk_pins: vec![],
        allowed_issuers: vec![ISS_GOOGLE.to_string()],
        allowed_audiences: vec![TEST_AUD.to_string()],
        pinned_jwks: Some(fixture_jwks()),
        current_epoch: 0,
        // The dispatch path never consults the replay guard; TTL 0
        // keeps `record_zklogin_admission` (the admission boundary)
        // inert unless a test opts into the guard explicitly.
        replay_ttl_secs: 0,
    });
    guard
}

fn fixture_jwt_auth() -> JwtAuth {
    JwtAuth {
        jwt: mint_local_jwt(),
        jwks: fixture_jwks(),
        iss: ISS_GOOGLE.to_string(),
        aud: TEST_AUD.to_string(),
        randomness: [7u8; 32],
        salt: [9u8; 32],
    }
}

fn mint_local_jwt() -> String {
    let (_, _, der) = test_rsa_key();
    // Nonce binds the deterministic ephemeral fixture (epoch 1000).
    let (eph_pub, _) = fixture_ephemeral();
    let nonce = crate::signatures::zklogin::compute_nonce(&eph_pub, 1000, &[7u8; 32]);
    let claims = serde_json::json!({
        "iss": ISS_GOOGLE,
        "aud": TEST_AUD,
        "sub": "1234",
        "exp": 2000000000u64,
        "nonce": nonce,
    });
    sign_test_jwt(&der, "local-1", &claims.to_string())
}

#[test]
fn jwt_authenticator_roundtrip() {
    let (eph_pub, _) = fixture_ephemeral();
    let tx_hash = b"kanari-tx-hash-fixture-000000000001";
    // Sign the tx hash with the fixture ephemeral secret.
    let kp = EphemeralKeypair::from_seed(&[42u8; 64]).unwrap();
    let sig = kp.sign(tx_hash).unwrap();
    let auth = ZkLoginAuthenticator {
        ephemeral_pubkey: eph_pub,
        ephemeral_sig: sig,
        max_epoch: 1000,
        kind: ZkAuthKind::Jwt(fixture_jwt_auth()),
    };
    let verified = verify_zklogin_authenticator(tx_hash, &auth, 1_700_000_000).unwrap();
    // Cross-check against the direct derivation (no drift).
    let claims = decode_jwt_claims(&mint_local_jwt()).unwrap();
    let expected =
        derive_zklogin_address_v2(&claims.iss, TEST_AUD, &claims.sub, &[9u8; 32]).unwrap();
    assert_eq!(verified.address, expected);
    assert_eq!(verified.max_epoch, 1000);
}

#[test]
fn jwt_authenticator_rejects_wrong_tx_sig() {
    let (eph_pub, _) = fixture_ephemeral();
    let kp = EphemeralKeypair::from_seed(&[42u8; 64]).unwrap();
    // Signature over a DIFFERENT hash than the one being verified.
    let sig = kp.sign(b"something else entirely........").unwrap();
    let auth = ZkLoginAuthenticator {
        ephemeral_pubkey: eph_pub,
        ephemeral_sig: sig,
        max_epoch: 1000,
        kind: ZkAuthKind::Jwt(fixture_jwt_auth()),
    };
    assert!(
        verify_zklogin_authenticator(b"kanari-tx-hash-fixture-000000000001", &auth, 1_700_000_000)
            .is_err()
    );
}

#[test]
fn proof_authenticator_roundtrip_and_rejects() {
    use crate::signatures::groth16::{proof_to_bytes, vk_to_bytes};
    use crate::signatures::zklogin::{compute_nonce, derive_zklogin_address_v2};
    use crate::signatures::zklogin_circuit::{
        prove_binding, public_inputs_to_be_bytes, setup_binding_circuit,
    };
    use ark_std::rand::SeedableRng;

    let mut rng = ark_std::rand::rngs::StdRng::seed_from_u64(0xB10C5EED);
    let salt = [9u8; 32];
    let (eph_pub, _) = fixture_ephemeral();
    let kp = EphemeralKeypair::from_seed(&[42u8; 64]).unwrap();
    let tx_hash = b"kanari-proof-tx-000000000000000001";
    let sig = kp.sign(tx_hash).unwrap();
    let addr_hex = derive_zklogin_address_v2(ISS_GOOGLE, TEST_AUD, "1234", &salt).unwrap();
    let address: [u8; 32] = hex::decode(&addr_hex[2..]).unwrap().try_into().unwrap();
    let nonce_hex = compute_nonce(&eph_pub, 1000, &[7u8; 32]);
    let nonce: [u8; 32] = hex::decode(&nonce_hex).unwrap().try_into().unwrap();

    let (pk, vk) =
        setup_binding_circuit(ISS_GOOGLE.as_bytes(), TEST_AUD.as_bytes(), &mut rng).unwrap();
    let proof = prove_binding(
        &pk,
        ISS_GOOGLE.as_bytes(),
        TEST_AUD.as_bytes(),
        salt,
        b"1234",
        [7u8; 32],
        ephemeral_pubkey_hash(&eph_pub),
        1000,
        address,
        nonce,
        &mut rng,
    )
    .unwrap();
    let auth = ZkLoginAuthenticator {
        ephemeral_pubkey: eph_pub,
        ephemeral_sig: sig,
        max_epoch: 1000,
        kind: ZkAuthKind::Proof(ProofAuth {
            vk: vk_to_bytes(&vk).unwrap(),
            inputs: public_inputs_to_be_bytes(&address, &nonce),
            randomness: Some([7u8; 32]),
            proof: proof_to_bytes(&proof).unwrap(),
            expected_address: addr_hex.clone(),
        }),
    };
    let verified = verify_zklogin_authenticator(tx_hash, &auth, 1_700_000_000).unwrap();
    assert_eq!(verified.address, addr_hex);

    // Tampered expected address must fail.
    let mut bad = auth.clone();
    if let ZkAuthKind::Proof(p) = &mut bad.kind {
        p.expected_address =
            "0x0000000000000000000000000000000000000000000000000000000000000000".to_string();
    }
    assert!(verify_zklogin_authenticator(tx_hash, &bad, 1_700_000_000).is_err());

    let mut bad_epoch = auth.clone();
    bad_epoch.max_epoch += 1;
    assert!(verify_zklogin_authenticator(tx_hash, &bad_epoch, 1_700_000_000).is_err());

    let mut bad_randomness = auth.clone();
    if let ZkAuthKind::Proof(p) = &mut bad_randomness.kind {
        p.randomness = Some([8u8; 32]);
    }
    assert!(verify_zklogin_authenticator(tx_hash, &bad_randomness, 1_700_000_000).is_err());

    let mut missing_randomness = auth.clone();
    if let ZkAuthKind::Proof(p) = &mut missing_randomness.kind {
        p.randomness = None;
    }
    assert!(verify_zklogin_authenticator(tx_hash, &missing_randomness, 1_700_000_000).is_err());

    let other_key = EphemeralKeypair::from_seed(&[43u8; 64]).unwrap();
    let mut bad_key = auth;
    bad_key.ephemeral_pubkey = other_key.public_bytes();
    bad_key.ephemeral_sig = other_key.sign(tx_hash).unwrap();
    assert!(verify_zklogin_authenticator(tx_hash, &bad_key, 1_700_000_000).is_err());
}

#[test]
fn address_from_inputs_rejects_non_bytes() {
    let mut bad = vec![0u8; 64 * 32];
    bad[0] = 1; // top byte of first input nonzero => not a byte
    assert!(address_from_inputs(&bad).is_err());
    assert!(address_from_inputs(&[0u8; 10]).is_err());
    bad.fill(0);
    bad[32 * 32] = 1;
    assert!(public_input_byte_array(&bad, 32, "nonce").is_err());
}

/// End-to-end through the mempool admission function
/// (`SignedTransaction::verify_signature` -> tagged dispatch): a JWT
/// bundle for `ZkLogin:0x...` verifies under the installed chain
/// policy (pinned JWKS + allow-lists), and every tamper fails closed.
#[test]
fn tagged_dispatch_accepts_and_rejects() {
    use crate::signatures::verify_signature;

    let _guard = install_fixture_jwt_policy();
    // Fresh bundle per tx hash (the ephemeral signature binds the hash).
    let (bundle, sender) = admit_jwt_case(b"kanari-tx-hash-fixture-000000000002");
    let tagged = format!("ZkLogin:{sender}");

    // The exact path the mempool takes (tagged dispatch).
    assert!(verify_signature(&tagged, b"kanari-tx-hash-fixture-000000000002", &bundle).unwrap());

    // Wrong sender address must fail (binding enforced). Well-formed
    // but non-matching verifies return Ok(false), like other curves.
    // (Fresh hash: the replay guard must not be what rejects this.)
    let (bundle2, _) = admit_jwt_case(b"kanari-tx-hash-fixture-000000000007");
    assert!(
        !verify_signature(
            "ZkLogin:0x0000000000000000000000000000000000000000000000000000000000000000",
            b"kanari-tx-hash-fixture-000000000007",
            &bundle2
        )
        .unwrap()
    );
    // Corrupt JSON must fail, not default-accept.
    assert!(verify_signature(&tagged, b"kanari-tx-hash-fixture-000000000002", b"{nope").is_err());
    // Future bundle version must fail closed.
    let mut v2 = serde_json::from_slice::<serde_json::Value>(&bundle).unwrap();
    v2["v"] = serde_json::json!(3);
    assert!(
        verify_signature(
            &tagged,
            b"kanari-tx-hash-fixture-000000000002",
            serde_json::to_vec(&v2).unwrap().as_slice()
        )
        .is_err()
    );
    // Untagged address never routes here.
    assert!(verify_signature(&sender, b"kanari-tx-hash-fixture-000000000002", &bundle).is_err());
    clear_zklogin_admission_policy();
}

/// With no chain policy installed, the dispatch rejects every zkLogin
/// bundle — there is no trust root to verify against.
#[test]
fn dispatch_rejects_everything_without_policy() {
    use crate::signatures::verify_signature;

    let _guard = POLICY_TEST_MUTEX.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    clear_zklogin_admission_policy();
    let (jwt_bundle, jwt_sender) = admit_jwt_case(b"kanari-nopolicy-jwt-000000000001");
    assert!(
        verify_signature(
            &format!("ZkLogin:{jwt_sender}"),
            b"kanari-nopolicy-jwt-000000000001",
            &jwt_bundle
        )
        .is_err()
    );
    let proof_bundle = admit_proof_nosetup_bundle(b"kanari-nopolicy-proof-000000000001");
    assert!(
        verify_signature("ZkLogin:0xabc", b"kanari-nopolicy-proof-000000000001", &proof_bundle)
            .is_err()
    );
}

/// Rogue-JWKS impersonation (CWE-345): the attacker mints claims under
/// their OWN key — victim `iss`/`sub`, victim `salt` scraped from an
/// earlier on-chain bundle, nonce bound to the attacker's session key —
/// and derives the victim address. The raw offline verifier accepts the
/// self-consistent bundle, but admission under the chain-pinned JWKS
/// rejects it (unknown `kid`).
#[test]
fn dispatch_rejects_rogue_jwks_impersonation() {
    use crate::signatures::verify_signature;

    // Attacker RSA key: DIFFERENT seed from the fixture (pinned) key.
    let (a_n, a_e, a_der) = test_rsa_key_with_seed(0xBAD);
    let attacker_jwks: JwksDocument = serde_json::from_str(&format!(
            "{{\"keys\":[{{\"kty\":\"RSA\",\"kid\":\"attacker-1\",\"alg\":\"RS256\",\"n\":\"{a_n}\",\"e\":\"{a_e}\"}}]}}"
        ))
        .unwrap();

    // Attacker's session key; victim's sub + salt (public on-chain).
    let attacker_kp = EphemeralKeypair::from_seed(&[43u8; 64]).unwrap();
    let attacker_pub = attacker_kp.public_bytes();
    let attacker_rand = [11u8; 32];
    let victim_salt = [9u8; 32];
    let victim_address =
        derive_zklogin_address_v2(ISS_GOOGLE, TEST_AUD, "1234", &victim_salt).unwrap();
    let nonce = crate::signatures::zklogin::compute_nonce(&attacker_pub, 1000, &attacker_rand);
    let mut header = jsonwebtoken::Header::new(jsonwebtoken::Algorithm::RS256);
    header.kid = Some("attacker-1".to_string());
    let claims = serde_json::json!({
        "iss": ISS_GOOGLE,
        "aud": TEST_AUD,
        "sub": "1234",
        "exp": 2000000000u64,
        "nonce": nonce,
    });
    let attacker_jwt =
        jsonwebtoken::encode(&header, &claims, &jsonwebtoken::EncodingKey::from_rsa_der(&a_der))
            .unwrap();

    let tx_hash = b"kanari-rogue-jwks-attack-000000000001";
    let auth = ZkLoginAuthenticator {
        ephemeral_pubkey: attacker_pub,
        ephemeral_sig: attacker_kp.sign(tx_hash).unwrap(),
        max_epoch: 1000,
        kind: ZkAuthKind::Jwt(JwtAuth {
            jwt: attacker_jwt,
            jwks: attacker_jwks,
            iss: ISS_GOOGLE.to_string(),
            aud: TEST_AUD.to_string(),
            randomness: attacker_rand,
            salt: victim_salt,
        }),
    };
    // The raw offline verifier sees a self-consistent bundle and
    // recovers the VICTIM address: this is the impersonation primitive.
    let raw = verify_zklogin_authenticator(tx_hash, &auth, 1_700_000_000).unwrap();
    assert_eq!(raw.address, victim_address);
    let bundle = encode_zklogin_tx_signature(&auth).unwrap();

    // Admission under the chain-pinned JWKS rejects it.
    let _guard = install_fixture_jwt_policy();
    assert!(verify_signature(&format!("ZkLogin:{victim_address}"), tx_hash, &bundle).is_err());
    clear_zklogin_admission_policy();
}

/// Allow-list enforcement: fixture-valid bundles are rejected when the
/// chain policy does not list their `iss`/`aud`.
#[test]
fn dispatch_rejects_disallowed_issuer_and_audience() {
    use crate::signatures::verify_signature;

    let _guard = POLICY_TEST_MUTEX.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    // Policy allows a DIFFERENT issuer/audience than the bundle's.
    install_zklogin_admission_policy(ZkLoginAdmissionPolicy {
        vk_pins: vec![],
        allowed_issuers: vec!["https://other.example".to_string()],
        allowed_audiences: vec!["other-client".to_string()],
        pinned_jwks: Some(fixture_jwks()),
        current_epoch: 0,
        replay_ttl_secs: 0,
    });
    let (bundle, sender) = admit_jwt_case(b"kanari-allowlist-000000000000000001");
    assert!(
        verify_signature(
            &format!("ZkLogin:{sender}"),
            b"kanari-allowlist-000000000000000001",
            &bundle
        )
        .is_err()
    );
    clear_zklogin_admission_policy();
}

/// `max_epoch` is enforced on the dispatch path (an expired session
/// never admits), while RE-verification of the same bundle must keep
/// succeeding there: every later stage (mempool after simulation,
/// gossip, vertex validation, commit) verifies a fresh deserialized
/// copy. The replay guard lives at the admission boundary instead
/// (`record_zklogin_admission`): first record fresh, second rejected.
#[test]
fn dispatch_enforces_expiry_and_admission_records_replay() {
    use crate::signatures::verify_signature;

    let _guard = POLICY_TEST_MUTEX.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    install_zklogin_admission_policy(ZkLoginAdmissionPolicy {
        vk_pins: vec![],
        allowed_issuers: vec![ISS_GOOGLE.to_string()],
        allowed_audiences: vec![TEST_AUD.to_string()],
        pinned_jwks: Some(fixture_jwks()),
        // Fixture bundles carry max_epoch 1000: already expired here.
        current_epoch: 1001,
        replay_ttl_secs: 3600,
    });
    let (expired_bundle, expired_sender) = admit_jwt_case(b"kanari-expired-000000000000000001");
    assert!(matches!(
        verify_signature(
            &format!("ZkLogin:{expired_sender}"),
            b"kanari-expired-000000000000000001",
            &expired_bundle
        ),
        Err(SignatureError::Expired)
    ));

    // Live epoch: verification succeeds on every call — no false replay.
    set_zklogin_chain_epoch(1000);
    let (bundle, sender) = admit_jwt_case(b"kanari-replay-dispatch-000000000001");
    let tagged = format!("ZkLogin:{sender}");
    let tx_hash = b"kanari-replay-dispatch-000000000001";
    assert!(verify_signature(&tagged, tx_hash, &bundle).unwrap());
    assert!(verify_signature(&tagged, tx_hash, &bundle).unwrap());

    // The admission boundary records once and rejects the resubmission.
    assert!(record_zklogin_admission(tx_hash));
    assert!(!record_zklogin_admission(tx_hash));
    clear_zklogin_admission_policy();
}

/// Attacker-ceremony impersonation (CWE-347): the attacker runs their
/// own Groth16 setup, encodes the VICTIM address in the public inputs,
/// and proves under the attacker VK. The pairing math checks out, but
/// admission rejects it: the VK fingerprint is not the ceremony pin —
/// with no pin configured at all, and with the wrong pin.
#[test]
fn proof_mode_rejects_attacker_ceremony_end_to_end() {
    use crate::signatures::groth16::{
        proof_to_bytes, verify_groth16_proof, vk_fingerprint, vk_to_bytes,
    };
    use crate::signatures::zklogin::{compute_nonce, derive_zklogin_address_v2};
    use crate::signatures::zklogin_circuit::{
        prove_binding, public_inputs_to_be_bytes, setup_binding_circuit,
    };
    use ark_std::rand::SeedableRng;

    let _guard = POLICY_TEST_MUTEX.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    clear_zklogin_admission_policy();

    let salt = [9u8; 32];
    let victim_address = derive_zklogin_address_v2(ISS_GOOGLE, TEST_AUD, "1234", &salt).unwrap();
    let address: [u8; 32] = hex::decode(&victim_address[2..]).unwrap().try_into().unwrap();
    // Ceremony setup (the deployment's trusted one) vs attacker setup.
    let mut ceremony_rng = ark_std::rand::rngs::StdRng::seed_from_u64(0xC0FFEE);
    let (_ceremony_pk, ceremony_vk) =
        setup_binding_circuit(ISS_GOOGLE.as_bytes(), TEST_AUD.as_bytes(), &mut ceremony_rng)
            .unwrap();
    let ceremony_pin = vk_fingerprint(&ceremony_vk).unwrap();
    // Attacker setup (same circuit, independent toxic-waste randomness).
    // Its proving key proves, its VK verifies the math — but its
    // fingerprint differs from the ceremony pin, which is what saves us.
    let mut attacker_rng = ark_std::rand::rngs::StdRng::seed_from_u64(0xBAD5EED);
    let (attacker_pk, attacker_vk) =
        setup_binding_circuit(ISS_GOOGLE.as_bytes(), TEST_AUD.as_bytes(), &mut attacker_rng)
            .unwrap();
    assert_ne!(
        vk_fingerprint(&attacker_vk).unwrap(),
        ceremony_pin,
        "distinct setups must have distinct fingerprints"
    );
    // Attacker proves VICTIM address + attacker-session nonce under the
    // attacker VK with the matching attacker proving key.
    let attacker_eph = EphemeralKeypair::from_seed(&[43u8; 64]).unwrap();
    let attacker_pub = attacker_eph.public_bytes();
    let nonce_hex = compute_nonce(&attacker_pub, 1000, &[7u8; 32]);
    let nonce: [u8; 32] = hex::decode(&nonce_hex).unwrap().try_into().unwrap();
    let attacker_proof = prove_binding(
        &attacker_pk,
        ISS_GOOGLE.as_bytes(),
        TEST_AUD.as_bytes(),
        salt,
        b"1234",
        [7u8; 32],
        ephemeral_pubkey_hash(&attacker_pub),
        1000,
        address,
        nonce,
        &mut attacker_rng,
    )
    .unwrap();
    let attacker_vk_bytes = vk_to_bytes(&attacker_vk).unwrap();
    let inputs = public_inputs_to_be_bytes(&address, &nonce);
    let proof_bytes = proof_to_bytes(&attacker_proof).unwrap();
    // The math verifies under the attacker VK: without pinning, the
    // node would accept this as the victim. This assertion pins down
    // the exploit primitive the fix defends against.
    assert!(verify_groth16_proof(&attacker_vk_bytes, &inputs, &proof_bytes).unwrap());

    let tx_hash = b"kanari-attacker-ceremony-000000000001";
    let auth = ZkLoginAuthenticator {
        ephemeral_pubkey: attacker_pub.clone(),
        ephemeral_sig: attacker_eph.sign(tx_hash).unwrap(),
        max_epoch: 1000,
        kind: ZkAuthKind::Proof(ProofAuth {
            vk: attacker_vk_bytes,
            inputs,
            randomness: Some([7u8; 32]),
            proof: proof_bytes,
            expected_address: victim_address.clone(),
        }),
    };
    let bundle = encode_zklogin_tx_signature(&auth).unwrap();
    let tagged = format!("ZkLogin:{victim_address}");

    // No policy installed: rejected (fail-closed).
    assert!(crate::signatures::verify_signature(&tagged, tx_hash, &bundle).is_err());

    // Ceremony pin installed, attacker VK presented: rejected.
    install_zklogin_admission_policy(ZkLoginAdmissionPolicy {
        vk_pins: vec![ceremony_pin],
        allowed_issuers: vec![],
        allowed_audiences: vec![],
        pinned_jwks: None,
        current_epoch: 1000,
        replay_ttl_secs: 0,
    });
    assert!(crate::signatures::verify_signature(&tagged, tx_hash, &bundle).is_err());

    // Direct admission with the wrong pin: rejected as well.
    let mut cache = ReplayCache::new(3600);
    assert!(
        admit_zklogin_tx(
            &tagged,
            b"kanari-attacker-ceremony-000000000002",
            &encode_zklogin_tx_signature(&ZkLoginAuthenticator {
                ephemeral_pubkey: attacker_pub,
                ephemeral_sig: attacker_eph.sign(b"kanari-attacker-ceremony-000000000002").unwrap(),
                max_epoch: 1000,
                kind: auth.kind.clone(),
            })
            .unwrap(),
            &AdmitOptions {
                vk_pins: vec![[9u8; 32]],
                allowed_issuers: vec![],
                allowed_audiences: vec![],
                pinned_jwks: None,
            },
            &mut cache,
            1_700_000_000,
            1000,
        )
        .is_err()
    );
    clear_zklogin_admission_policy();
}

/// Admission-grade JWT checks without the global: missing trust roots
/// fail closed even when the bundle is self-consistent.
#[test]
fn admit_jwt_mode_requires_pinned_jwks_and_allow_lists() {
    let tx = b"kanari-admit-jwt-strict-000000000001";
    let (bundle, sender) = admit_jwt_case(tx);
    let mut cache = ReplayCache::new(3600);
    // No trust roots at all: rejected.
    assert!(
        admit_zklogin_tx(
            &sender,
            tx,
            &bundle,
            &AdmitOptions {
                vk_pins: vec![],
                allowed_issuers: vec![],
                allowed_audiences: vec![],
                pinned_jwks: None,
            },
            &mut cache,
            1_700_000_000,
            1000,
        )
        .is_err()
    );
    // Pinned JWKS but issuer not listed: rejected.
    let mut cache = ReplayCache::new(3600);
    assert!(
        admit_zklogin_tx(
            &sender,
            tx,
            &bundle,
            &AdmitOptions {
                vk_pins: vec![],
                allowed_issuers: vec!["https://other.example".to_string()],
                allowed_audiences: vec![TEST_AUD.to_string()],
                pinned_jwks: Some(fixture_jwks()),
            },
            &mut cache,
            1_700_000_000,
            1000,
        )
        .is_err()
    );
    // Pinned JWKS but audience not listed: rejected.
    let mut cache = ReplayCache::new(3600);
    assert!(
        admit_zklogin_tx(
            &sender,
            tx,
            &bundle,
            &AdmitOptions {
                vk_pins: vec![],
                allowed_issuers: vec![ISS_GOOGLE.to_string()],
                allowed_audiences: vec!["other-client".to_string()],
                pinned_jwks: Some(fixture_jwks()),
            },
            &mut cache,
            1_700_000_000,
            1000,
        )
        .is_err()
    );
    // Fully pinned (chain JWKS + listed iss/aud): accepted.
    let mut cache = ReplayCache::new(3600);
    assert!(
        admit_zklogin_tx(&sender, tx, &bundle, &admit_jwt_opts(), &mut cache, 1_700_000_000, 1000)
            .is_ok()
    );
}

/// Chain policy wiring: env/map parsing is fail-closed (malformed pins
/// error, nothing configured yields no policy) and install/set-epoch
/// round-trip through the global.
#[test]
fn admission_policy_config_roundtrip() {
    use std::collections::HashMap;

    // Nothing configured: no policy (dispatch stays fully rejecting).
    let empty: HashMap<String, String> = HashMap::new();
    assert!(zklogin_admission_policy_from_map(|k| empty.get(k).cloned()).unwrap().is_none());
    // Conflicting JWKS sources fail closed.
    let mut both: HashMap<String, String> = HashMap::new();
    both.insert("KANARI_ZKLOGIN_JWKS_JSON".to_string(), "{\"keys\":[]}".to_string());
    both.insert("KANARI_ZKLOGIN_JWKS_PATH".to_string(), "/tmp/whatever.json".to_string());
    assert!(zklogin_admission_policy_from_map(|k| both.get(k).cloned()).is_err());

    // Full config parses: allow-lists + inline JWKS + ttl/epoch.
    // (VK pins are state-sourced, never env — asserted empty below.)
    let jwks_json = serde_json::to_string(&fixture_jwks()).unwrap();
    let mut full: HashMap<String, String> = HashMap::new();
    full.insert(
        "KANARI_ZKLOGIN_ALLOWED_ISSUERS".to_string(),
        "https://accounts.google.com, https://appleid.apple.com".to_string(),
    );
    full.insert("KANARI_ZKLOGIN_ALLOWED_AUDIENCES".to_string(), "client-a".to_string());
    full.insert("KANARI_ZKLOGIN_JWKS_JSON".to_string(), jwks_json);
    full.insert("KANARI_ZKLOGIN_REPLAY_TTL_SECS".to_string(), "60".to_string());
    full.insert("KANARI_ZKLOGIN_CHAIN_EPOCH".to_string(), "7".to_string());
    let policy = zklogin_admission_policy_from_map(|k| full.get(k).cloned())
        .unwrap()
        .expect("full config must parse");
    assert!(policy.vk_pins.is_empty(), "env must not supply VK pins (state is authoritative)");
    assert_eq!(
        policy.allowed_issuers,
        vec!["https://accounts.google.com".to_string(), "https://appleid.apple.com".to_string()]
    );
    assert_eq!(policy.allowed_audiences, vec!["client-a".to_string()]);
    assert!(policy.pinned_jwks.is_some());
    assert_eq!(policy.replay_ttl_secs, 60);
    assert_eq!(policy.current_epoch, 7);

    // Install + epoch advance round-trip through the global.
    let _guard = POLICY_TEST_MUTEX.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    install_zklogin_admission_policy(policy);
    assert!(zklogin_admission_policy().is_some());
    set_zklogin_chain_epoch(9);
    assert_eq!(zklogin_admission_policy().unwrap().current_epoch, 9);
    set_zklogin_chain_epoch(0);
    clear_zklogin_admission_policy();
    assert!(zklogin_admission_policy().is_none());
}

fn admit_jwt_case(tx_hash: &[u8]) -> (Vec<u8>, String) {
    let (eph_pub, _) = fixture_ephemeral();
    let kp = EphemeralKeypair::from_seed(&[42u8; 64]).unwrap();
    let sig = kp.sign(tx_hash).unwrap();
    let auth = ZkLoginAuthenticator {
        ephemeral_pubkey: eph_pub,
        ephemeral_sig: sig,
        max_epoch: 1000,
        kind: ZkAuthKind::Jwt(fixture_jwt_auth()),
    };
    let verified = verify_zklogin_authenticator(tx_hash, &auth, 1_700_000_000).unwrap();
    let bundle = encode_zklogin_tx_signature(&auth).unwrap();
    (bundle, verified.address)
}

/// Proof bundle with a VALID ephemeral sig but garbage VK: reaches the
/// pin gate without an expensive real setup.
fn admit_proof_nosetup_bundle(tx_hash: &[u8]) -> Vec<u8> {
    use crate::signatures::zklogin::compute_nonce;
    use crate::signatures::zklogin_circuit::public_inputs_to_be_bytes;

    let (eph_pub, _) = fixture_ephemeral();
    let kp = EphemeralKeypair::from_seed(&[42u8; 64]).unwrap();
    let sig = kp.sign(tx_hash).unwrap();
    let randomness = [7u8; 32];
    let nonce: [u8; 32] =
        hex::decode(compute_nonce(&eph_pub, 1000, &randomness)).unwrap().try_into().unwrap();
    let auth = ZkLoginAuthenticator {
        ephemeral_pubkey: eph_pub,
        ephemeral_sig: sig,
        max_epoch: 1000,
        kind: ZkAuthKind::Proof(ProofAuth {
            vk: vec![7u8; 64],
            inputs: public_inputs_to_be_bytes(&[0u8; 32], &nonce),
            randomness: Some(randomness),
            proof: vec![9u8; 128],
            expected_address: "0xabc".to_string(),
        }),
    };
    encode_zklogin_tx_signature(&auth).unwrap()
}

#[test]
fn admit_accepts_fresh_matching_sender() {
    let tx = b"kanari-admit-tx-000000000000000001";
    let (bundle, sender) = admit_jwt_case(tx);
    let mut cache = ReplayCache::new(3600);
    let out =
        admit_zklogin_tx(&sender, tx, &bundle, &admit_jwt_opts(), &mut cache, 1_700_000_000, 1000)
            .unwrap();
    assert_eq!(out.address, sender);
    assert_eq!(cache.len(), 1);
}

#[test]
fn admit_rejects_replay_and_still_takes_new_tx() {
    let tx1 = b"kanari-admit-tx-000000000000000002";
    let tx2 = b"kanari-admit-tx-000000000000000003";
    let (bundle1, sender1) = admit_jwt_case(tx1);
    let (bundle2, sender2) = admit_jwt_case(tx2);
    let mut cache = ReplayCache::new(3600);
    let opts = admit_jwt_opts();
    assert!(
        admit_zklogin_tx(&sender1, tx1, &bundle1, &opts, &mut cache, 1_700_000_000, 1000).is_ok()
    );
    // Same tx again inside the TTL: replay, even though it is valid.
    assert!(
        admit_zklogin_tx(&sender1, tx1, &bundle1, &opts, &mut cache, 1_700_000_001, 1000).is_err()
    );
    // A different tx still admits.
    assert!(
        admit_zklogin_tx(&sender2, tx2, &bundle2, &opts, &mut cache, 1_700_000_001, 1000).is_ok()
    );
}

#[test]
fn rejected_admission_does_not_consume_replay_hash() {
    let tx = b"kanari-admit-tx-000000000000000007";
    let (bundle, sender) = admit_jwt_case(tx);
    let mut invalid_auth: ZkLoginTxSignature = serde_json::from_slice(&bundle).unwrap();
    invalid_auth.auth.ephemeral_sig[0] ^= 1;
    let invalid_bundle = encode_zklogin_tx_signature(&invalid_auth.auth).unwrap();
    let mut cache = ReplayCache::new(3600);
    let opts = admit_jwt_opts();

    assert!(
        admit_zklogin_tx(&sender, tx, &invalid_bundle, &opts, &mut cache, 1_700_000_000, 1000,)
            .is_err()
    );
    assert!(
        admit_zklogin_tx(
            "0x0000000000000000000000000000000000000000000000000000000000000000",
            tx,
            &bundle,
            &opts,
            &mut cache,
            1_700_000_000,
            1000,
        )
        .is_err()
    );
    assert!(cache.is_empty());
    assert!(
        admit_zklogin_tx(&sender, tx, &bundle, &opts, &mut cache, 1_700_000_000, 1000,).is_ok()
    );
}

#[test]
fn admit_rejects_expired_epoch_and_wrong_sender() {
    let tx = b"kanari-admit-tx-000000000000000004";
    let (bundle, sender) = admit_jwt_case(tx);
    let mut cache = ReplayCache::new(3600);
    let opts = admit_jwt_opts();
    // max_epoch (1000) < current epoch: the ONLY timeliness bound proof
    // mode has, enforced for both modes here.
    assert!(matches!(
        admit_zklogin_tx(&sender, tx, &bundle, &opts, &mut cache, 1_700_000_000, 1001),
        Err(SignatureError::Expired)
    ));
    assert!(check_max_epoch(1000, 1000).is_ok());
    assert!(check_max_epoch(999, 1000).is_err());
    // Right bundle, wrong sender never admits.
    assert!(
        admit_zklogin_tx(
            "0x0000000000000000000000000000000000000000000000000000000000000000",
            tx,
            &bundle,
            &opts,
            &mut cache,
            1_700_000_000,
            1000,
        )
        .is_err()
    );
}

#[test]
fn admit_proof_mode_requires_pin() {
    let tx = b"kanari-admit-tx-000000000000000005";
    let bundle = admit_proof_nosetup_bundle(tx);
    let mut cache = ReplayCache::new(3600);
    // No pin: rejected at the gate before any VK bytes are touched.
    assert!(
        admit_zklogin_tx(
            "0xabc",
            tx,
            &bundle,
            &AdmitOptions {
                vk_pins: vec![],
                allowed_issuers: vec![],
                allowed_audiences: vec![],
                pinned_jwks: None,
            },
            &mut cache,
            1_700_000_000,
            1000,
        )
        .is_err()
    );
    // Pin present: flow continues into VK parsing, which fails closed
    // on the garbage VK (InvalidFormat, not a silent false).
    let tx2 = b"kanari-admit-tx-000000000000000006";
    let bundle2 = admit_proof_nosetup_bundle(tx2);
    assert!(matches!(
        admit_zklogin_tx(
            "0xabc",
            tx2,
            &bundle2,
            &AdmitOptions {
                vk_pins: vec![[1u8; 32]],
                allowed_issuers: vec![],
                allowed_audiences: vec![],
                pinned_jwks: None,
            },
            &mut cache,
            1_700_000_000,
            1000,
        ),
        Err(SignatureError::InvalidFormat(_))
    ));
}

#[test]
fn replay_cache_ttl_sweeps_expired_entries() {
    let mut cache = ReplayCache::new(10);
    assert!(cache.check_and_insert(b"tx-a", 100));
    assert_eq!(cache.len(), 1);
    assert!(!cache.check_and_insert(b"tx-a", 105));
    assert!(cache.check_and_insert(b"tx-b", 105));
    assert_eq!(cache.len(), 2);
    // tx-a expired at 110: sweep drops it, re-admission succeeds.
    assert!(cache.check_and_insert(b"tx-a", 111));
    assert_eq!(cache.len(), 2);
}

#[test]
fn zklogin_has_no_signing_path() {
    use crate::keys::CurveType;
    use crate::signatures::sign_message;
    assert!(sign_message("00", b"m", CurveType::ZkLogin).is_err());
    assert!(crate::keys::generate_keypair(CurveType::ZkLogin).is_err());
}
