#![no_main]

use kanari_crypto::EncryptedData;
use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    // Attacker-controlled serialized payload must never panic on parse/decrypt.
    if let Ok(s) = std::str::from_utf8(data) {
        if let Ok(parsed) = serde_json::from_str::<EncryptedData>(s) {
            let _ = kanari_crypto::decrypt_data(&parsed, "SecurePass123!xY9");
        }
    }
    // Also fuzz raw JSON-shape fields.
    if data.len() <= 4096 {
        let value = serde_json::json!({
            "ciphertext": String::from_utf8_lossy(data),
            "nonce": "AAAAAAAAAAAAAAAA",
            "salt": "AAAAAAAAAAAAAAAAAAAAAA==",
            "version": 2,
        });
        if let Ok(parsed) = serde_json::from_value::<EncryptedData>(value) {
            let _ = kanari_crypto::decrypt_data(&parsed, "SecurePass123!xY9");
        }
    }
});
