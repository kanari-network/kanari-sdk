// Copyright (c) KanariNetwork, Inc.
// SPDX-License-Identifier: Apache-2.0

use super::*;

fn temp_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "kanari-salt-key-{tag}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("clock")
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).expect("create temp dir");
    dir
}

const PASS: &str = "correct horse battery staple";

#[test]
fn refuses_to_create_a_key_with_a_short_passphrase() {
    let dir = temp_dir("short-pass");
    let path = dir.join(SALT_KEY_FILE_NAME);

    assert!(matches!(load_or_create(&path, Some("short")), Err(SaltKeyError::Encrypt(_))));
    assert!(!path.exists(), "a rejected passphrase must not create a key file");

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn creates_encrypted_key_once_and_reloads_stable() {
    let dir = temp_dir("create");
    let path = dir.join(SALT_KEY_FILE_NAME);

    let created = load_or_create(&path, Some(PASS)).expect("create key");
    assert!(created.created);
    assert!(!created.migrated_legacy_plaintext);

    // Never plaintext: neither a bare hex secret nor a substring of it.
    let text = std::fs::read_to_string(&path).expect("read key file");
    assert!(parse_plaintext_hex(&text).is_none());
    assert!(!text.contains(&hex::encode(created.key)));

    let reloaded = load_or_create(&path, Some(PASS)).expect("reload key");
    assert!(!reloaded.created);
    assert_eq!(created.key, reloaded.key);

    // Wrong or missing passphrase fails closed; no new key is minted.
    assert!(matches!(load_or_create(&path, Some("wrong")), Err(SaltKeyError::WrongPassphrase)));
    assert!(matches!(load_or_create(&path, None), Err(SaltKeyError::Locked)));
    assert_eq!(load_or_create(&path, Some(PASS)).expect("still stable").key, created.key);

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn concurrent_first_start_converges_on_one_key() {
    use std::sync::{Arc, Barrier};
    use std::thread;

    let dir = temp_dir("race");
    let path = dir.join(SALT_KEY_FILE_NAME);
    let threads = 2usize;
    let barrier = Arc::new(Barrier::new(threads));
    let handles: Vec<_> = (0..threads)
        .map(|_| {
            let path = path.clone();
            let barrier = Arc::clone(&barrier);
            thread::spawn(move || {
                barrier.wait();
                load_or_create(&path, Some(PASS)).expect("load or create").key
            })
        })
        .collect();
    let keys: Vec<_> = handles.into_iter().map(|handle| handle.join().unwrap()).collect();
    assert_eq!(
        keys[0], keys[1],
        "a concurrent first start must adopt the winner's key, never overwrite it"
    );
    assert_eq!(load_or_create(&path, Some(PASS)).expect("reload").key, keys[0]);

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn migrates_legacy_plaintext_in_place_with_same_key() {
    let dir = temp_dir("migrate");
    let path = dir.join(SALT_KEY_FILE_NAME);
    let legacy = [7u8; 32];
    std::fs::write(&path, hex::encode(legacy)).expect("write legacy file");

    // Without a passphrase the legacy file is refused, never used.
    assert!(load_or_create(&path, None).is_err());

    let migrated = load_or_create(&path, Some(PASS)).expect("migrate legacy file");
    assert!(migrated.migrated_legacy_plaintext);
    assert_eq!(migrated.key, legacy);

    // The file is now an encrypted document and reloads with the same key.
    let text = std::fs::read_to_string(&path).expect("read migrated file");
    assert!(parse_plaintext_hex(&text).is_none());
    assert_eq!(load_or_create(&path, Some(PASS)).expect("reload").key, legacy);
    // No temp file is left behind on success.
    assert!(!path.with_extension("key.tmp").exists());

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn malformed_and_legacy_encrypted_files_fail_closed() {
    let dir = temp_dir("malformed");
    let path = dir.join(SALT_KEY_FILE_NAME);

    std::fs::write(&path, "not a key").expect("write garbage");
    assert!(matches!(load_or_create(&path, Some(PASS)), Err(SaltKeyError::Malformed(_))));

    // v1 encrypted documents are explicitly unsupported for the salt key.
    let mut v1 = encrypt_data(&[9u8; 32], PASS).expect("encrypt");
    v1.version = 1;
    std::fs::write(&path, serde_json::to_string(&v1).expect("serialize")).expect("write v1");
    assert!(matches!(load_or_create(&path, Some(PASS)), Err(SaltKeyError::LegacyEncrypted(_))));

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn verify_file_is_read_only_and_reports_fingerprints() {
    let dir = temp_dir("verify");
    let path = dir.join(SALT_KEY_FILE_NAME);
    let created = load_or_create(&path, Some(PASS)).expect("create key");
    let before = std::fs::read(&path).expect("read before");

    let verified = verify_file(&path, PASS).expect("verify key");
    assert_eq!(verified, created.key);
    assert_eq!(key_fingerprint(&verified), key_fingerprint(&created.key));
    assert_ne!(key_fingerprint(&verified), hex::encode(verified));

    // Read-only: verification never rewrites the file.
    let after = std::fs::read(&path).expect("read after");
    assert_eq!(before, after);

    assert!(matches!(verify_file(&path, "wrong"), Err(SaltKeyError::WrongPassphrase)));

    // A plaintext legacy file is reported as such, not silently accepted.
    std::fs::write(&path, hex::encode([1u8; 32])).expect("write legacy");
    assert!(matches!(verify_file(&path, PASS), Err(SaltKeyError::Malformed(_))));

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn default_key_path_sits_beside_the_chain_db() {
    let path = default_key_path().expect("default key path");
    assert_eq!(path.file_name().and_then(|n| n.to_str()), Some(SALT_KEY_FILE_NAME));
    let service = path.parent().expect("service dir");
    assert_eq!(service.file_name().and_then(|n| n.to_str()), Some(SALT_SERVICE_DIR_NAME));
    // The service directory is a sibling of the chain data dir, never
    // nested inside it: wiping the chain must not delete the salt key.
    let db_dir_name =
        service.parent().and_then(|p| p.file_name()).and_then(|n| n.to_str()).unwrap_or_default();
    assert!(!path.to_string_lossy().contains("kanari-db"));
    assert_ne!(db_dir_name, SALT_SERVICE_DIR_NAME);
}
