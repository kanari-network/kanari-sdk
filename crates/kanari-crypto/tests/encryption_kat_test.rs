use kanari_crypto::encryption::{EncryptedData, decrypt_data, encrypt_data};

/// Project KAT/regression vector for the kanari-crypto encryption format (v2).
/// This pins the exact Argon2id+AES-256-GCM(+AAD) decode/decrypt behavior for a known payload.
#[test]
fn encryption_kat_v2_decrypts_known_vector() {
    let json = r#"{"ciphertext":"w3iWWltt/qTQQS+j7yEeKtr2Nf35nn+GEVC8rHw=","nonce":"mrGMUGRbsXpKL7KA","salt":"Xc03xJ7OM1VW+CkM3MmX6w==","version":2}"#;
    let enc: EncryptedData = serde_json::from_str(json).expect("parse KAT");
    let pt = decrypt_data(&enc, "ValidPass123!xY9").expect("decrypt KAT");
    assert_eq!(pt, b"kanari-kat-v2");
}

#[test]
fn encryption_kat_v2_wrong_password_fails_closed() {
    let json = r#"{"ciphertext":"w3iWWltt/qTQQS+j7yEeKtr2Nf35nn+GEVC8rHw=","nonce":"mrGMUGRbsXpKL7KA","salt":"Xc03xJ7OM1VW+CkM3MmX6w==","version":2}"#;
    let enc: EncryptedData = serde_json::from_str(json).expect("parse KAT");
    assert!(decrypt_data(&enc, "WrongPass123!xY9").is_err());
}

#[test]
fn encryption_kat_v2_tamper_fails_closed() {
    let json = r#"{"ciphertext":"w3iWWltt/qTQQS+j7yEeKtr2Nf35nn+GEVC8rHw=","nonce":"mrGMUGRbsXpKL7KA","salt":"Xc03xJ7OM1VW+CkM3MmX6w==","version":2}"#;
    let mut v: serde_json::Value = serde_json::from_str(json).expect("parse");
    v["ciphertext"] = serde_json::Value::String("A3iWWltt/qTQQS+j7yEeKtr2Nf35nn+GEVC8rHw=".into());
    let enc: EncryptedData = serde_json::from_value(v).expect("parse tampered");
    assert!(decrypt_data(&enc, "ValidPass123!xY9").is_err());
}

#[test]
fn encryption_roundtrip_shape_is_stable() {
    let enc = encrypt_data(b"kanari-kat-v2", "ValidPass123!xY9").expect("encrypt");
    let v = serde_json::to_value(&enc).expect("json");
    assert_eq!(v["version"], 2);
    assert!(v["ciphertext"].as_str().unwrap().len() > 10);
    assert!(v["nonce"].as_str().unwrap().len() > 10);
    assert!(v["salt"].as_str().unwrap().len() > 10);
}
