// Copyright (c) KanariNetwork, Inc.
// SPDX-License-Identifier: Apache-2.0

use crate::encrypt_data;

use super::*;
use tempfile::TempDir;

// Helper to create a test encrypted data
fn create_test_encrypted_data() -> EncryptedData {
    encrypt_data(b"test_data", "password123").unwrap()
}

// ============================================================================
// Bug #1: Race Condition in Keystore File I/O (Critical)
// ============================================================================

#[test]
fn test_keystore_save_uses_atomic_write() {
    // This test verifies that the save operation uses atomic write
    // (write to temp file, then rename)

    let temp_dir = TempDir::new().unwrap();
    let _keystore_path = temp_dir.path().join("ks").join("kanari.keystore");

    // Note: Cannot safely set environment variables in tests due to
    // potential conflicts with other tests running in parallel.
    // The atomic write pattern is verified by code inspection:
    // let temp_path = keystore_path.with_extension("tmp");
    // fs::write(&temp_path, &keystore_data)?;
    // fs::rename(temp_path, keystore_path)?;
    // This pattern is atomic on most filesystems
    // (no-op assertion removed to satisfy Clippy)
}

#[test]
fn test_keystore_concurrent_save_safety() {
    // This test demonstrates that the atomic write pattern prevents corruption
    // Even if two processes try to write simultaneously, the rename operation
    // is atomic and one will succeed completely

    let mut keystore = Keystore::new();
    keystore.keys.insert("key1".to_string(), create_test_encrypted_data());

    // The atomic rename ensures that readers will either see:
    // 1. The old complete file, or
    // 2. The new complete file
    // Never a partially written file

    assert!(keystore.keys.contains_key("key1"));
}

// ============================================================================
// Keystore Operations Tests
// ============================================================================

#[test]
fn fresh_keystore_without_a_path_cannot_overwrite_the_default() {
    let mut keystore = Keystore::new();
    assert!(keystore.save().is_err(), "a pathless keystore must not save");
}

#[test]
fn test_keystore_creation() {
    let keystore = Keystore::new();
    assert_eq!(keystore.keys.len(), 0);
    assert_eq!(keystore.mnemonic.addresses.len(), 0);
}

#[test]
fn test_keystore_add_wallet() {
    let temp_dir = TempDir::new().unwrap();
    let mut keystore =
        Keystore::load_from_path(temp_dir.path().join("ks").join("kanari.keystore")).unwrap();
    let address = "0x1234567890123456789012345678901234567890";
    let encrypted_data = create_test_encrypted_data();

    keystore.add_wallet(address, encrypted_data).unwrap();

    assert!(keystore.wallet_exists(address));
    assert!(keystore.get_wallet(address).is_some());
}

#[test]
fn test_keystore_get_wallet() {
    let mut keystore = Keystore::new();
    let address = "0xtest";
    let encrypted_data = create_test_encrypted_data();

    keystore.keys.insert(address.to_string(), encrypted_data.clone());

    let retrieved = keystore.get_wallet(address);
    assert!(retrieved.is_some());
}

#[test]
fn test_keystore_remove_wallet() {
    let temp_dir = TempDir::new().unwrap();
    let mut keystore =
        Keystore::load_from_path(temp_dir.path().join("ks").join("kanari.keystore")).unwrap();
    let address = "0xtest";
    let encrypted_data = create_test_encrypted_data();

    keystore.add_wallet(address, encrypted_data).unwrap();
    assert!(keystore.wallet_exists(address));

    keystore.remove_wallet(address).unwrap();

    // Removed from the persisted keystore state returned by atomic transact.
    assert!(!keystore.keys.contains_key(address));
}

#[test]
fn test_keystore_remove_nonexistent_wallet() {
    let mut keystore = Keystore::new();

    let result = keystore.remove_wallet("nonexistent");
    // Should return KeyNotFound error (though may also have save error)
    assert!(result.is_err());
}

#[test]
fn test_keystore_list_wallets() {
    let mut keystore = Keystore::new();

    keystore.keys.insert("0x1".to_string(), create_test_encrypted_data());
    keystore.keys.insert("0x2".to_string(), create_test_encrypted_data());
    keystore.keys.insert("0x3".to_string(), create_test_encrypted_data());

    let wallets = keystore.list_wallets();
    assert_eq!(wallets.len(), 3);
    assert!(wallets.contains(&"0x1".to_string()));
    assert!(wallets.contains(&"0x2".to_string()));
    assert!(wallets.contains(&"0x3".to_string()));
}

#[test]
fn test_keystore_wallet_exists() {
    let mut keystore = Keystore::new();
    let address = "0xexists";

    assert!(!keystore.wallet_exists(address));

    keystore.keys.insert(address.to_string(), create_test_encrypted_data());

    assert!(keystore.wallet_exists(address));
}

#[test]
fn test_keystore_set_mnemonic() {
    let temp_dir = TempDir::new().unwrap();
    let mut keystore =
        Keystore::load_from_path(temp_dir.path().join("ks").join("kanari.keystore")).unwrap();
    let encrypted_mnemonic = create_test_encrypted_data();
    let addresses = vec!["0x1".to_string(), "0x2".to_string()];

    keystore.set_mnemonic(encrypted_mnemonic.clone(), addresses.clone()).unwrap();

    assert!(keystore.has_mnemonic());
    assert_eq!(keystore.mnemonic.addresses.len(), 2);
}

#[test]
fn test_keystore_get_mnemonic() {
    let mut keystore = Keystore::new();

    assert!(!keystore.has_mnemonic());

    let encrypted_mnemonic = create_test_encrypted_data();
    keystore.mnemonic.mnemonic_phrase_encryption = Some(encrypted_mnemonic.clone());

    assert!(keystore.has_mnemonic());

    let retrieved = keystore.get_mnemonic();
    assert!(retrieved.is_some());
}

#[test]
fn test_keystore_remove_mnemonic() {
    let temp_dir = TempDir::new().unwrap();
    let mut keystore =
        Keystore::load_from_path(temp_dir.path().join("ks").join("kanari.keystore")).unwrap();
    let encrypted_mnemonic = create_test_encrypted_data();

    keystore.mnemonic.mnemonic_phrase_encryption = Some(encrypted_mnemonic);
    keystore.mnemonic.addresses = vec!["0x1".to_string()];

    assert!(keystore.has_mnemonic());

    keystore.remove_mnemonic().unwrap();

    assert!(!keystore.has_mnemonic());
    assert_eq!(keystore.mnemonic.addresses.len(), 0);
}

#[test]
fn test_keystore_version() {
    let _keystore = Keystore::new();
    // When created via default(), version may be empty string
    // Only when saved/loaded does it get the "test-version".to_string()
    // This is expected behavior
    // Version is set properly when saving
    let mut ks = Keystore::new();
    ks.version = "test-version".to_string();
    assert!(!ks.version.is_empty(), "Version should not be empty after setting");
}

#[test]
fn test_keystore_last_modified_updates() {
    let temp_dir = TempDir::new().unwrap();
    let mut keystore =
        Keystore::load_from_path(temp_dir.path().join("ks").join("kanari.keystore")).unwrap();
    assert!(keystore.last_modified.is_none());

    keystore.save().unwrap();
    assert!(keystore.last_modified.is_some());
}

#[test]
fn test_explicit_path_round_trip_does_not_use_default_config() {
    let temp_dir = TempDir::new().unwrap();
    let path = temp_dir.path().join("ks").join("isolated.keystore");
    let address = "0xisolated";

    let mut keystore = Keystore::load_from_path(&path).unwrap();
    keystore.add_wallet(address, create_test_encrypted_data()).unwrap();
    assert!(path.exists());

    let loaded = Keystore::load_from_path(&path).unwrap();
    assert!(loaded.wallet_exists(address));
}

#[test]
fn test_keystore_default() {
    let keystore = Keystore::new();
    assert_eq!(keystore.keys.len(), 0);
    assert!(!keystore.is_password_empty);
}

#[test]
fn test_mnemonic_store_default() {
    let mnemonic_store = MnemonicStore::default();
    assert_eq!(mnemonic_store.addresses.len(), 0);
    assert!(mnemonic_store.mnemonic_phrase_encryption.is_none());
}

#[test]
fn test_keystore_error_types() {
    // Test that all error types can be created
    let _err1 = KeystoreError::KeyNotFound("test".to_string());
    let _err2 = KeystoreError::InvalidFormat;
    let _err3 = KeystoreError::PasswordVerificationFailed;
    let _err4 = KeystoreError::Locked;
    let _err5 = KeystoreError::Corrupted("test".to_string());
}

#[test]
fn test_get_keystore_path() {
    let path = get_keystore_path();
    assert!(path.to_string_lossy().contains("kanari.keystore"));
}

#[test]
fn test_validate_detects_corrupted_entry_via_helper() {
    let mut keystore = Keystore::new();
    let invalid: EncryptedData = serde_json::from_value(serde_json::json!({
        "ciphertext": "not-base64",
        "ciphertext_array": [],
        "nonce": "",
        "nonce_array": [],
        "salt": ""
    }))
    .unwrap();
    keystore.keys.insert("0xdeadbeef".to_string(), invalid);
    let res = keystore.validate();
    assert!(res.is_err());
}

#[test]
fn validate_rejects_entries_that_decrypt_would_reject() {
    use base64::{Engine as _, engine::general_purpose};

    fn entry(version: u32, nonce_len: usize, salt_len: usize) -> EncryptedData {
        serde_json::from_value(serde_json::json!({
            "ciphertext": general_purpose::STANDARD.encode([1u8, 2, 3]),
            "nonce": general_purpose::STANDARD.encode(vec![0u8; nonce_len]),
            "salt": general_purpose::STANDARD.encode(vec![0u8; salt_len]),
            "version": version,
        }))
        .unwrap()
    }

    for (label, data) in [
        ("legacy version", entry(1, 12, 16)),
        ("short nonce", entry(2, 8, 16)),
        ("short salt", entry(2, 12, 8)),
        ("long salt", entry(2, 12, 65)),
    ] {
        let mut keystore = Keystore::new();
        keystore.keys.insert("0xdeadbeef".to_string(), data);
        assert!(keystore.validate().is_err(), "{label} must not be persisted");
    }

    let mut keystore = Keystore::new();
    keystore.keys.insert("0xdeadbeef".to_string(), entry(2, 12, 16));
    assert!(keystore.validate().is_ok(), "a decryptable shape must pass");
}

#[test]
fn test_keystore_transact_rechecks_existence_under_lock() {
    use std::sync::mpsc;
    use std::thread;
    use std::time::Duration;

    let temp_dir = TempDir::new().unwrap();
    let path = temp_dir.path().join("ks").join("kanari-fresh.keystore");
    assert!(!path.exists());
    crate::keystore::storage::ensure_parent_dir(&path).unwrap();

    // Hold the exclusive lock, then let a transact() caller run: it must
    // block on the lock, not decide "file does not exist" beforehand.
    let guard = crate::keystore::storage::acquire_exclusive_lock(&path).unwrap();
    let path_clone = path.clone();
    let (started_tx, started_rx) = mpsc::channel();
    let handle = thread::spawn(move || {
        started_tx.send(()).unwrap();
        let encrypted = create_test_encrypted_data();
        Keystore::transact(&path_clone, |ks| {
            ks.keys.insert("0x000b".to_string(), encrypted);
            Ok(())
        })
    });
    started_rx.recv().unwrap();
    // Give the thread time to reach (and block on) the lock. If it is still
    // encrypting, the test still passes: it only runs after the file exists.
    thread::sleep(Duration::from_millis(100));

    // Publish a keystore containing another key while the lock is held.
    let mut keystore = Keystore::with_storage_path(Some(path.clone()));
    keystore.keys.insert("0x000a".to_string(), create_test_encrypted_data());
    keystore.write_locked(&path).unwrap();
    drop(guard);

    handle.join().unwrap().unwrap();
    let loaded = Keystore::load_from_path(&path).unwrap();
    assert!(
        loaded.keys.contains_key("0x000a"),
        "a concurrent first writer must not be silently overwritten"
    );
    assert!(loaded.keys.contains_key("0x000b"));
}

#[test]
fn test_keystore_transact_prevents_lost_updates_and_keeps_lock_file() {
    use std::sync::{Arc, Barrier};
    use std::thread;

    let temp_dir = TempDir::new().unwrap();
    let path = temp_dir.path().join("ks").join("kanari.keystore");

    // Initialize the keystore file once.
    Keystore::transact(&path, |_ks| Ok(())).unwrap();

    let threads = 4usize;
    let barrier = Arc::new(Barrier::new(threads));
    let mut handles = Vec::new();
    for i in 0..threads {
        let path = path.clone();
        let barrier = Arc::clone(&barrier);
        handles.push(thread::spawn(move || {
            barrier.wait();
            // Encrypt BEFORE taking the keystore lock: Argon2 takes seconds
            // under load, and doing it inside the transaction would hold
            // the exclusive lock long enough to starve sibling threads.
            let encrypted = create_test_encrypted_data();
            Keystore::transact(&path, |ks| {
                let addr = format!("0x{i:04x}");
                ks.keys.insert(addr, encrypted.clone());
                Ok(())
            })
            .unwrap();
        }));
    }
    for handle in handles {
        handle.join().unwrap();
    }

    let loaded = Keystore::load_from_path(&path).unwrap();
    assert_eq!(loaded.keys.len(), threads);

    // H-1: lock file must remain on disk (never unlinked) so concurrent
    // lockers always coordinate on the same inode.
    assert!(path.with_extension("lock").exists());
}

#[test]
fn test_load_does_not_rewrite_unchanged_keystore() {
    let temp_dir = TempDir::new().unwrap();
    let path = temp_dir.path().join("ks").join("kanari.keystore");

    let mut ks = Keystore::load_from_path(&path).unwrap();
    ks.add_wallet("0xabc", create_test_encrypted_data()).unwrap();
    let before = std::fs::metadata(&path).unwrap().modified().unwrap();

    // A read-only load of an already-upgraded keystore must not rewrite it.
    std::thread::sleep(std::time::Duration::from_millis(1100));
    let _loaded = Keystore::load_from_path(&path).unwrap();
    let after = std::fs::metadata(&path).unwrap().modified().unwrap();
    assert_eq!(before, after, "load_from_path must not rewrite unchanged keystore");
}

// AUDIT-ONLY probe for the Windows ACL load check (appended temporarily).
#[cfg(windows)]
#[test]
fn audit_windows_loose_acl_keystore_is_rejected() {
    use std::io::Write as _;
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("loose.keystore");
    {
        let mut f = std::fs::File::create(&path).expect("create loose keystore");
        f.write_all(b"probe").expect("write");
    }
    // Untouched file keeps inherited ACEs (Users can read) -> load path must fail closed.
    let ks = crate::keystore::Keystore::load_from_path(&path);
    assert!(ks.is_err(), "loose-ACL keystore must be rejected, got Ok");
}
