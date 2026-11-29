// Copyright (c) KanariNetwork, Inc.
// SPDX-License-Identifier: Apache-2.0

//! Calibration harness for crypto verify costs (ignored by default):
//! `cargo test -p kanari-system-natives --release crypto_calibrate -- --ignored --nocapture`
//!
//! Fixtures are generated fresh per run (keygen + sign in setup, never timed)
//! and every fixture is asserted valid before timing, so a passing run proves
//! the numbers measure the real accept-path verification cost.
#![allow(clippy::print_stdout, clippy::type_complexity)]

use std::hint::black_box;
use std::time::Instant;

fn bench<R>(name: &str, iters: u64, mut f: impl FnMut() -> R) {
    for _ in 0..10 {
        black_box(f());
    }
    let t = Instant::now();
    for _ in 0..iters {
        black_box(f());
    }
    println!("{name:32} {:12.1} ns/op", t.elapsed().as_nanos() as f64 / iters as f64);
}

#[test]
#[ignore]
fn crypto_calibrate() {
    use super::ecdsa_k1::{NativeEcdsaHash, native_ecdsa_message_hash};
    use kanari_crypto::keys::{CurveType, generate_keypair};
    use kanari_crypto::signatures::secp256k1_helpers::{
        decompress_secp256k1_pubkey, recover_secp256k1_public_key,
    };
    use kanari_crypto::signatures::{
        SignatureError, ed25519::verify_signature_ed25519, k256::verify_signature_k256,
        p256::verify_signature_p256, rs256::verify_signature_rs256, sign_message,
    };

    println!("--- crypto verify calibration ---");
    let msg = b"kanari move crypto calibration vector";

    // --- secp256k1 (k1): ecrecover / decompress / verify ---
    // Static vector from `crypto::ecdsa_k1` Move tests; no provider signing is
    // needed in this crate.
    let recover_msg = b"Hello, world!";
    let digest = native_ecdsa_message_hash(recover_msg, NativeEcdsaHash::Keccak256);
    let sig65: [u8; 65] = hex::decode("7e4237ebfbc36613e166bfc5f6229360a9c1949242da97ca04867e4de57b2df30c8340bcb320328cf46d71bda51fcb519e3ce53b348eec62de852e350edbd88600")
        .unwrap()
        .try_into()
        .unwrap();
    let k1_pub_c =
        hex::decode("02337cca2171fdbfcfd657fa59881f46269f1e590b5ffab6023686c7ad2ecc2c1c").unwrap();
    assert_eq!(recover_secp256k1_public_key(&sig65, &digest).unwrap(), k1_pub_c);
    bench("k1_ecrecover", 2_000, || {
        recover_secp256k1_public_key(black_box(&sig65), black_box(&digest)).unwrap()
    });
    bench("k1_decompress", 2_000, || decompress_secp256k1_pubkey(black_box(&k1_pub_c)).unwrap());
    // --- Classical verify paths via `kanari_crypto::signatures` ---
    // (same pattern as pqc.rs: sign with the wallet scheme, verify through the
    //  shared verifier functions used by the Move natives)
    let classical_cases: &[(
        &str,
        CurveType,
        fn(&str, &[u8], &[u8]) -> Result<bool, SignatureError>,
        u64,
    )] = &[
        ("k1_verify", CurveType::K256, verify_signature_k256, 2_000),
        ("r1_verify", CurveType::P256, verify_signature_p256, 2_000),
        ("ed25519_verify", CurveType::Ed25519, verify_signature_ed25519, 5_000),
    ];
    for (name, curve, verify, iters) in classical_cases {
        let kp = generate_keypair(*curve).expect("classical keygen");
        let sig = sign_message(&kp.private_key, msg, *curve).expect("classical sign");
        assert!(verify(&kp.public_key, msg, &sig).unwrap_or(false), "{name} fixture");
        bench(name, *iters, || {
            verify(black_box(&kp.public_key), black_box(msg), black_box(&sig)).unwrap()
        });
    }

    // --- Post-quantum + hybrids via wallet-compatible KeyPairs ---
    // (gas field, curve, sign fn, verify fn, iters)
    let pqc_cases: &[(
        &str,
        CurveType,
        fn(&str, &[u8]) -> Result<Vec<u8>, kanari_crypto::signatures::SignatureError>,
        fn(&str, &[u8], &[u8]) -> Result<bool, kanari_crypto::signatures::SignatureError>,
        u64,
    )] = &[
        (
            "dilithium2_verify",
            CurveType::Dilithium2,
            kanari_crypto::signatures::dilithium2::sign_message_dilithium2,
            kanari_crypto::signatures::dilithium2::verify_signature_dilithium2,
            200,
        ),
        (
            "dilithium3_verify",
            CurveType::Dilithium3,
            kanari_crypto::signatures::dilithium3::sign_message_dilithium3,
            kanari_crypto::signatures::dilithium3::verify_signature_dilithium3,
            200,
        ),
        (
            "dilithium5_verify",
            CurveType::Dilithium5,
            kanari_crypto::signatures::dilithium5::sign_message_dilithium5,
            kanari_crypto::signatures::dilithium5::verify_signature_dilithium5,
            100,
        ),
        (
            "sphincs_verify",
            CurveType::SphincsPlusSha256Robust,
            kanari_crypto::signatures::sphincs::sign_message_sphincs,
            kanari_crypto::signatures::sphincs::verify_signature_sphincs,
            10,
        ),
        (
            "falcon512_verify",
            CurveType::Falcon512,
            kanari_crypto::signatures::falcon::sign_message_falcon512,
            kanari_crypto::signatures::falcon::verify_signature_falcon512,
            100,
        ),
        (
            "falcon1024_verify",
            CurveType::Falcon1024,
            kanari_crypto::signatures::falcon::sign_message_falcon1024,
            kanari_crypto::signatures::falcon::verify_signature_falcon1024,
            50,
        ),
    ];
    for (name, curve, sign, verify, iters) in pqc_cases {
        let kp = generate_keypair(*curve).expect("pqc keygen");
        let sig = sign(&kp.private_key, msg).expect("pqc sign");
        // verify fns take the (prefixed) public key, not the hashed `address`.
        assert!(verify(&kp.public_key, msg, &sig).unwrap(), "{name} fixture");
        bench(name, *iters, || {
            verify(black_box(&kp.public_key), black_box(msg), black_box(&sig)).unwrap()
        });
    }
    let hybrid_cases: &[(
        &str,
        CurveType,
        fn(&str, &[u8]) -> Result<Vec<u8>, kanari_crypto::signatures::SignatureError>,
        fn(&str, &[u8], &[u8]) -> Result<bool, kanari_crypto::signatures::SignatureError>,
    )] = &[
        (
            "hybrid_ed25519_dilithium3",
            CurveType::Ed25519Dilithium3,
            kanari_crypto::signatures::hybrid::sign_message_hybrid_ed25519,
            kanari_crypto::signatures::hybrid::verify_ed25519dilithium3,
        ),
        (
            "hybrid_k256_dilithium3",
            CurveType::K256Dilithium3,
            kanari_crypto::signatures::hybrid::sign_message_hybrid_k256,
            kanari_crypto::signatures::hybrid::verify_k256dilithium3,
        ),
    ];
    for (name, curve, sign, verify) in hybrid_cases {
        let kp = generate_keypair(*curve).expect("hybrid keygen");
        let sig = sign(&kp.private_key, msg).expect("hybrid sign");
        // Hybrid verifiers expect "classical_pub:pqc_pub", not the hashed address.
        assert!(verify(&kp.public_key, msg, &sig).unwrap(), "{name} fixture");
        bench(name, 100, || {
            verify(black_box(&kp.public_key), black_box(msg), black_box(&sig)).unwrap()
        });
    }

    // --- RSASSA-PKCS1-v1_5 / SHA-256, RFC 7515 Appendix A vector ---
    // (keygen would need an RSA-compatible RNG; the repo's own Move tests
    // already pin this public vector, so reuse it directly.)
    {
        use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
        use sha2::Digest;
        let n = URL_SAFE_NO_PAD.decode("ofgWCuLjybRlzo0tZWJjNiuSfb4p4fAkd_wWJcyQoTbji9k0l8W26mPddxHmfHQp-Vaw-4qPCJrcS2mJPMEzP1Pt0Bm4d4QlL-yRT-SFd2lZS-pCgNMsD1W_YpRPEwOWvG6b32690r2jZ47soMZo9wGzjb_7OMg0LOL-bSf63kpaSHSXndS5z5rexMdbBYUsLA9e-KXBdQOS-UTo7WTBEMa2R2CapHg665xsmtdVMTBQY4uDZlxvb3qCo5ZwKh9kG4LT6_I5IhlJH7aGhyxXFvUK-DWNmoudF8NAco9_h9iaGNj8q2ethFkMLs91kzk2PAcDTW9gb54h4FRWyuXpoQ").unwrap();
        let e = URL_SAFE_NO_PAD.decode("AQAB").unwrap();
        let sig = URL_SAFE_NO_PAD.decode("cC4hiUPoj9Eetdgtv3hF80EGrhuB__dzERat0XF9g2VtQgr9PJbu3XOiZj5RZmh7AAuHIm4Bh-0Qc_lF5YKt_O8W2Fp5jujGbds9uJdbF9CUAr7t1dnZcAcQjbKBYNX4BAynRFdiuB--f_nZLgrnbyTyWzO75vRK5h6xBArLIARNPvkSjtQBMHlb1L07Qe7K0GarZRmB_eSN9383LcOLn6_dO--xi12jzDwusC-eOkHWEsqtFZESc6BfI7noOPqvhJ1phCnvWh6IeYI2w9QOYEUipUTI8np6LbgGY9Fs98rqVt5AXLIhWkWywlVmtVrBp0igcN_IoypGlUPQGe77Rw").unwrap();
        // RFC 7515 signing input (ASCII).
        let rfc_msg = b"eyJhbGciOiJSUzI1NiJ9.eyJpc3MiOiJqb2UiLA0KICJleHAiOjEzMDA4MTkzODAsDQogImh0dHA6Ly9leGFtcGxlLmNvbS9pc19yb290Ijp0cnVlfQ";
        let rfc_hash = sha2::Sha256::digest(rfc_msg).to_vec();
        assert!(verify_signature_rs256(&n, &e, &rfc_hash, &sig));
        bench("rs256_verify_rfc", 500, || {
            verify_signature_rs256(
                black_box(&n),
                black_box(&e),
                black_box(&rfc_hash),
                black_box(&sig),
            )
        });
        // Hash slope (the native hashes the full message, up to 1MB).
        let msg_1k = vec![9u8; 1024];
        let msg_1m = vec![9u8; 1_048_576];
        bench("sha256_1KB", 2_000, || sha2::Sha256::digest(black_box(&msg_1k)).to_vec());
        bench("sha256_1MB", 20, || sha2::Sha256::digest(black_box(&msg_1m)).to_vec());
        // PQC message-size slope check (1MB input): does verify time move?
        let big = vec![3u8; 1_048_576];
        let kp_d3 = generate_keypair(CurveType::Dilithium3).expect("d3 keygen");
        let sig_big = kanari_crypto::signatures::dilithium3::sign_message_dilithium3(
            &kp_d3.private_key,
            &big,
        )
        .expect("d3 big sign");
        assert!(
            kanari_crypto::signatures::dilithium3::verify_signature_dilithium3(
                &kp_d3.public_key,
                &big,
                &sig_big
            )
            .unwrap()
        );
        bench("dilithium3_verify_1MB", 20, || {
            kanari_crypto::signatures::dilithium3::verify_signature_dilithium3(
                black_box(&kp_d3.public_key),
                black_box(&big),
                black_box(&sig_big),
            )
            .unwrap()
        });
    }

    // zkLogin JWT calibration was removed with the RSA keygen fixture: this
    // crate performs no RSA private-key operations. RS256 public verification
    // and the Groth16 path are still calibrated above/below.

    // --- Groth16 binding-circuit verify (setup once, time verify only) ---
    {
        use ark_std::rand::SeedableRng;
        use kanari_crypto::signatures::groth16::{
            proof_to_bytes, verify_groth16_proof, vk_to_bytes,
        };
        use kanari_crypto::signatures::zklogin::{compute_nonce, derive_zklogin_address_v2};
        use kanari_crypto::signatures::zklogin_circuit::{
            prove_binding, public_inputs_to_be_bytes, setup_binding_circuit,
        };

        let iss = b"https://accounts.google.com";
        let aud = b"kanari-test-client";
        let salt = [9u8; 32];
        let eph_pub = [42u8; 32];
        let mut rng = ark_std::rand::rngs::StdRng::seed_from_u64(0xB10C5EED);
        let addr_hex = derive_zklogin_address_v2(
            "https://accounts.google.com",
            "kanari-test-client",
            "1234",
            &salt,
        )
        .unwrap();
        let address: [u8; 32] = hex::decode(&addr_hex[2..]).unwrap().try_into().unwrap();
        let nonce_hex = compute_nonce(&eph_pub, 1000, &[7u8; 32]);
        let nonce: [u8; 32] = hex::decode(&nonce_hex).unwrap().try_into().unwrap();
        let (pk, vk) = setup_binding_circuit(iss, aud, &mut rng).unwrap();
        let proof = prove_binding(
            &pk, iss, aud, salt, b"1234", [7u8; 32], eph_pub, 1000, address, nonce, &mut rng,
        )
        .unwrap();
        let vk_bytes = vk_to_bytes(&vk).unwrap();
        let inputs = public_inputs_to_be_bytes(&address, &nonce);
        let proof_bytes = proof_to_bytes(&proof).unwrap();
        assert!(verify_groth16_proof(&vk_bytes, &inputs, &proof_bytes).unwrap());
        bench("groth16_verify_binding", 20, || {
            verify_groth16_proof(black_box(&vk_bytes), black_box(&inputs), black_box(&proof_bytes))
                .unwrap()
        });
    }
}
