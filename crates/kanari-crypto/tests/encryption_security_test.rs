use kanari_crypto::encryption::{decrypt_data, encrypt_data};

#[test]
fn encrypt_decrypt_roundtrip_and_wrong_password_fails_closed() {
    let data = b"secret-payload";
    let password = "ValidPass123!xY9";
    let enc = encrypt_data(data, password).expect("encrypt");
    let dec = decrypt_data(&enc, password).expect("decrypt");
    assert_eq!(dec, data);

    let wrong = decrypt_data(&enc, "WrongPass123!xY9");
    assert!(wrong.is_err(), "wrong password must fail closed");
}

#[test]
fn encrypt_rejects_empty_password() {
    let err = encrypt_data(b"data", "").unwrap_err();
    let _ = err;
}

#[test]
fn decrypt_rejects_tampered_ciphertext() {
    let password = "ValidPass123!xY9";
    let enc = encrypt_data(b"secret-payload", password).expect("encrypt");
    let mut v = serde_json::to_value(&enc).expect("json");
    let ct = v.get("ciphertext").and_then(|x| x.as_str()).expect("ciphertext");
    let mut bytes = ct.as_bytes().to_vec();
    if let Some(b) = bytes.first_mut() {
        *b = if *b == b'A' { b'B' } else { b'A' };
    }
    v["ciphertext"] = serde_json::Value::String(String::from_utf8(bytes).expect("utf8"));
    let tampered: kanari_crypto::encryption::EncryptedData =
        serde_json::from_value(v).expect("deserialize");
    let res = decrypt_data(&tampered, password);
    assert!(res.is_err(), "tampered ciphertext must fail closed");
}

#[test]
fn decrypt_rejects_tampered_nonce() {
    let password = "ValidPass123!xY9";
    let enc = encrypt_data(b"secret-payload", password).expect("encrypt");
    let mut v = serde_json::to_value(&enc).expect("json");
    let nonce = v.get("nonce").and_then(|x| x.as_str()).expect("nonce");
    let mut bytes = nonce.as_bytes().to_vec();
    if let Some(b) = bytes.first_mut() {
        *b = if *b == b'A' { b'B' } else { b'A' };
    }
    v["nonce"] = serde_json::Value::String(String::from_utf8(bytes).expect("utf8"));
    let tampered: kanari_crypto::encryption::EncryptedData =
        serde_json::from_value(v).expect("deserialize");
    let res = decrypt_data(&tampered, password);
    assert!(res.is_err(), "tampered nonce must fail closed");
}

#[test]
fn decrypt_rejects_tampered_salt() {
    let password = "ValidPass123!xY9";
    let enc = encrypt_data(b"secret-payload", password).expect("encrypt");
    let mut v = serde_json::to_value(&enc).expect("json");
    let salt = v.get("salt").and_then(|x| x.as_str()).expect("salt");
    let mut bytes = salt.as_bytes().to_vec();
    if let Some(b) = bytes.first_mut() {
        *b = if *b == b'A' { b'B' } else { b'A' };
    }
    v["salt"] = serde_json::Value::String(String::from_utf8(bytes).expect("utf8"));
    let tampered: kanari_crypto::encryption::EncryptedData =
        serde_json::from_value(v).expect("deserialize");
    let res = decrypt_data(&tampered, password);
    assert!(res.is_err(), "tampered salt must fail closed");
}
