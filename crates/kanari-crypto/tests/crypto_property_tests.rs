use kanari_crypto::encryption::{EncryptedData, decrypt_data, encrypt_data};
use kanari_crypto::keys::keypair_from_private_key;
use kanari_crypto::keys::{CurveType, generate_keypair};
use kanari_crypto::signatures::{sign_message, verify_signature_with_keypair};
use kanari_crypto::wallet::Wallet;
use move_core_types::account_address::AccountAddress;
use std::str::FromStr;

#[test]
fn decrypt_table_driven_fail_closed() {
    let password = "ValidPass123!xY9";
    let enc = encrypt_data(b"kanari-kat", password).expect("encrypt");
    let base = serde_json::to_value(&enc).expect("json");

    let mut bad_nonce = base.clone();
    bad_nonce["nonce"] = serde_json::Value::String("AAAA".into());
    let mut bad_salt = base.clone();
    bad_salt["salt"] = serde_json::Value::String("AAAA".into());
    let mut bad_cipher = base.clone();
    bad_cipher["ciphertext"] = serde_json::Value::String("AAAA".into());
    let mut bad_version = base.clone();
    bad_version["version"] = serde_json::Value::from(999u64);

    let cases: Vec<(&str, serde_json::Value, &str)> = vec![
        ("bad_nonce", bad_nonce, password),
        ("bad_salt", bad_salt, password),
        ("bad_cipher", bad_cipher, password),
        ("bad_version", bad_version, password),
        ("wrong_password", base.clone(), "WrongPass123!xY9"),
    ];

    for (name, v, pw) in cases {
        let parsed: Result<EncryptedData, _> = serde_json::from_value(v);
        // A parse-layer rejection is acceptable fail-closed behavior too.
        if let Ok(ed) = parsed {
            assert!(decrypt_data(&ed, pw).is_err(), "case {name} must fail");
        }
    }
}

#[test]
fn signing_table_driven_fail_closed() {
    let kp = generate_keypair(CurveType::Ed25519).expect("kp");
    let msg = b"hello";
    let sig = sign_message(&kp.private_key, msg, CurveType::Ed25519).expect("sign");
    let kp2 = keypair_from_private_key(&kp.private_key, CurveType::Ed25519).expect("kp2");

    let mut bad_sig = sig.clone();
    bad_sig[0] ^= 0xFF;

    let cases = vec![
        ("ok", msg.as_slice(), sig.as_slice(), true),
        ("bad_sig", msg.as_slice(), bad_sig.as_slice(), false),
        ("empty_msg", [].as_slice(), sig.as_slice(), false),
        ("empty_sig", msg.as_slice(), [].as_slice(), false),
    ];

    for (name, m, s, expect_ok) in cases {
        let res = verify_signature_with_keypair(&kp2, m, s);
        if expect_ok {
            assert!(res.expect("verify"), "case {name}");
        } else {
            assert!(res.is_err() || !res.unwrap(), "case {name} must fail closed");
        }
    }
}

#[test]
fn wallet_verify_rejects_tampered_signature_table_driven() {
    let kp = generate_keypair(CurveType::Ed25519).expect("kp");
    let mut wallet = Wallet::new(
        AccountAddress::from_str(kp.address.trim_start_matches("0x")).unwrap(),
        kp.private_key.to_string(),
        String::new(),
        None,
        CurveType::Ed25519,
    );
    wallet.bind_password("ValidPass123!xY9").unwrap();
    let msg = b"hello";
    let sig = wallet.sign(msg, "ValidPass123!xY9").unwrap();

    let mut tampered = sig.clone();
    tampered[0] ^= 0x01;
    let truncated = sig[..sig.len() - 1].to_vec();

    let cases = vec![
        ("ok", msg.to_vec(), sig.clone(), true, true),
        ("tampered", msg.to_vec(), tampered, true, false),
        ("truncated", msg.to_vec(), truncated, false, false),
        ("empty_sig", msg.to_vec(), vec![], false, false),
        ("empty_msg", vec![], sig.clone(), false, false),
    ];

    for (name, m, s, expect_result_ok, expect_verify_true) in cases {
        let res = wallet.verify(&m, &s);
        if expect_result_ok {
            assert_eq!(res.unwrap(), expect_verify_true, "case {name}");
        } else {
            assert!(res.is_err(), "case {name} should error");
        }
    }
}

#[test]
fn encryption_rng_produces_distinct_nonce_salt_and_ciphertext() {
    let password = "ValidPass123!xY9";
    let a = encrypt_data(b"same-plaintext", password).expect("a");
    let b = encrypt_data(b"same-plaintext", password).expect("b");
    let va = serde_json::to_value(&a).expect("va");
    let vb = serde_json::to_value(&b).expect("vb");
    assert_ne!(va["nonce"], vb["nonce"], "nonce must be fresh per encryption");
    assert_ne!(va["salt"], vb["salt"], "salt must be fresh per encryption");
    assert_ne!(va["ciphertext"], vb["ciphertext"], "ciphertext must differ under fresh nonce");
    assert_eq!(decrypt_data(&a, password).expect("dec a"), b"same-plaintext");
    assert_eq!(decrypt_data(&b, password).expect("dec b"), b"same-plaintext");
}

#[test]
fn mnemonic_generation_is_random_and_well_formed() {
    let a = kanari_crypto::keys::generate_mnemonic(12).expect("a");
    let b = kanari_crypto::keys::generate_mnemonic(12).expect("b");
    assert_ne!(a, b, "mnemonic generation must use fresh entropy");
    assert_eq!(a.split_whitespace().count(), 12);
}
