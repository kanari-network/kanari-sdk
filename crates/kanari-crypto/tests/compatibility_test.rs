// Copyright (c) KanariNetwork, Inc.
// SPDX-License-Identifier: Apache-2.0

use kanari_crypto::encryption::{decrypt_data, encrypt_data};
use kanari_crypto::keystore::Keystore;
use kanari_crypto::wallet::{Wallet, WalletStorageRecord};
use laza_crypto::keys::{CurveType, generate_keypair};
use serde_json::json;

const PASSWORD: &str = "StrongPassw0rd!";

#[test]
fn legacy_array_encrypted_payload_is_rejected() {
    let temp_dir = tempfile::tempdir().unwrap();
    let path = temp_dir.path().join("kanari.keystore");
    let keypair = generate_keypair(CurveType::K256).unwrap();
    let encrypted = encrypt_data(b"legacy wallet bytes", PASSWORD).unwrap();
    let encrypted_value = serde_json::to_value(encrypted).unwrap();

    let legacy_encrypted = json!({
        "ciphertext_array": encrypted_value["ciphertext"]
            .as_str()
            .and_then(|ciphertext| base64::Engine::decode(&base64::engine::general_purpose::STANDARD, ciphertext).ok())
            .unwrap(),
        "nonce_array": encrypted_value["nonce"]
            .as_str()
            .and_then(|nonce| base64::Engine::decode(&base64::engine::general_purpose::STANDARD, nonce).ok())
            .unwrap(),
        "salt": encrypted_value["salt"].clone(),
        "version": 1
    });

    std::fs::write(
        &path,
        serde_json::to_vec_pretty(&json!({
            "keys": { keypair.address.clone(): legacy_encrypted },
            "mnemonic": { "addresses": [keypair.address.clone()] }
        }))
        .unwrap(),
    )
    .unwrap();

    // The keystore loader rejects group/world-accessible files (Unix mode
    // bits, Windows ACL); a hand-written fixture must be owner-only so the
    // test reaches the legacy-payload rejection it actually asserts.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
    }
    #[cfg(windows)]
    {
        let user = format!(
            "{}\\{}",
            std::env::var("USERDOMAIN").unwrap_or_default(),
            std::env::var("USERNAME").unwrap_or_default()
        );
        let user =
            if user.starts_with('\\') { user.trim_start_matches('\\').to_string() } else { user };
        let output = std::process::Command::new("icacls")
            .arg(&path)
            .args(["/inheritance:r", "/grant:r"])
            .arg(format!("{user}:F"))
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "icacls harden failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    let keystore = Keystore::load_from_path(&path).unwrap();
    let loaded = keystore.get_wallet(&keypair.address).unwrap();
    assert!(decrypt_data(loaded, PASSWORD).is_err());
}

#[test]
fn legacy_v1_encrypted_payload_is_rejected() {
    let encrypted = encrypt_data(b"payload", PASSWORD).unwrap();
    let mut value = serde_json::to_value(encrypted).unwrap();
    value["version"] = json!(1);
    let legacy: kanari_crypto::encryption::EncryptedData = serde_json::from_value(value).unwrap();
    assert!(decrypt_data(&legacy, PASSWORD).is_err());
}

#[test]
fn legacy_wallet_toml_without_private_key_is_rejected_for_signing() {
    // A wallet missing private key material must not become signable.
    let wallet_toml = r#"
address = "0x1"
curve_type = "K256"
"#;
    let record: WalletStorageRecord = toml::from_str(wallet_toml).unwrap();
    let wallet = Wallet::from(record);
    assert!(wallet.sign(b"msg", PASSWORD).is_err());
}
