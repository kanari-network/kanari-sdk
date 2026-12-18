// Copyright (c) KanariNetwork, Inc.
// SPDX-License-Identifier: Apache-2.0

use kanari_crypto::keystore::{Keystore, KeystoreError};
use std::fs;
use std::path::Path;

fn harden_test_file(path: &Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        fs::set_permissions(path, fs::Permissions::from_mode(0o600)).unwrap();
    }
    #[cfg(windows)]
    {
        let user = std::env::var("USERNAME").unwrap_or_default();
        let domain = std::env::var("USERDOMAIN").unwrap_or_default();
        let principal = if domain.is_empty() { user } else { format!("{domain}\\{user}") };
        let out = std::process::Command::new("icacls")
            .arg(path)
            .args(["/inheritance:r", "/grant:r"])
            .arg(format!("{principal}:F"))
            .output()
            .expect("icacls");
        assert!(out.status.success(), "icacls harden failed");
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = path;
    }
}

#[test]
fn load_rejects_oversized_keystore_file() {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("big.keystore");
    // Larger than MAX_KEYSTORE_FILE_SIZE (16MB)
    let big = vec![b'a'; 16 * 1024 * 1024 + 1];
    fs::write(&path, &big).expect("write oversized");
    harden_test_file(&path);

    let err = match Keystore::load_from_path(&path) {
        Ok(_) => panic!("oversized file must be rejected"),
        Err(e) => e,
    };
    match err {
        KeystoreError::InvalidPath(msg) => assert!(msg.contains("too large"), "unexpected: {msg}"),
        other => panic!("unexpected error: {other:?}"),
    }
}

#[test]
fn load_rejects_non_regular_file() {
    let dir = tempfile::tempdir().expect("tempdir");
    let err = match Keystore::load_from_path(dir.path()) {
        Ok(_) => panic!("dir must be rejected"),
        Err(e) => e,
    };
    match err {
        KeystoreError::InsecurePermissions { reason, .. } => {
            assert!(reason.contains("regular file"), "unexpected: {reason}")
        }
        other => panic!("unexpected error: {other:?}"),
    }
}

#[test]
fn temp_file_is_not_left_behind_after_save() {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("k.keystore");
    let mut ks = Keystore::load_from_path(&path).expect("load");
    ks.is_password_empty = false;
    ks.save().expect("save");
    let tmp = path.with_extension("tmp");
    assert!(!tmp.exists(), "temp file must not remain after atomic save");
    assert!(path.exists(), "keystore file should exist");
}

#[test]
fn load_rejects_symlink_keystore_path() {
    let dir = tempfile::tempdir().expect("tempdir");
    let real = dir.path().join("real.keystore");
    fs::write(&real, "{}").expect("write");
    let link = dir.path().join("link.keystore");

    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(&real, &link).expect("symlink");
    }
    #[cfg(windows)]
    {
        // Creating symlinks may require privileges; skip if not permitted.
        match std::os::windows::fs::symlink_file(&real, &link) {
            Ok(()) => {}
            Err(e) => {
                eprintln!("skipping symlink test: {e}");
                return;
            }
        }
    }

    let err = match Keystore::load_from_path(&link) {
        Ok(_) => panic!("symlink must be rejected"),
        Err(e) => e,
    };
    match err {
        KeystoreError::InsecurePermissions { reason, .. } => {
            assert!(reason.to_lowercase().contains("symlink"), "unexpected: {reason}")
        }
        other => panic!("unexpected error: {other:?}"),
    }
}

#[test]
fn load_rejects_symlink_parent_directory() {
    let dir = tempfile::tempdir().expect("tempdir");
    let real_dir = dir.path().join("real");
    fs::create_dir(&real_dir).expect("mkdir");
    let link_dir = dir.path().join("linkdir");

    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(&real_dir, &link_dir).expect("symlink dir");
    }
    #[cfg(windows)]
    {
        match std::os::windows::fs::symlink_dir(&real_dir, &link_dir) {
            Ok(()) => {}
            Err(e) => {
                eprintln!("skipping symlink dir test: {e}");
                return;
            }
        }
    }

    let target = link_dir.join("kanari.keystore");
    // create a real file through the real dir so path exists
    fs::write(real_dir.join("kanari.keystore"), "{}").expect("write");
    let err = match Keystore::load_from_path(&target) {
        Ok(_) => panic!("symlinked parent must be rejected"),
        Err(e) => e,
    };
    match err {
        KeystoreError::InsecurePermissions { reason, .. } => {
            assert!(reason.to_lowercase().contains("symlink"), "unexpected: {reason}")
        }
        other => panic!("unexpected error: {other:?}"),
    }
}

#[test]
fn load_rejects_existing_directory_path() {
    let dir = tempfile::tempdir().expect("tempdir");
    let err = match Keystore::load_from_path(dir.path()) {
        Ok(_) => panic!("dir must be rejected"),
        Err(e) => e,
    };
    match err {
        KeystoreError::InsecurePermissions { reason, .. } => {
            assert!(reason.contains("regular file"), "unexpected: {reason}")
        }
        other => panic!("unexpected error: {other:?}"),
    }
}

#[test]
fn transact_rejects_existing_directory_path() {
    let dir = tempfile::tempdir().expect("tempdir");
    let err = match Keystore::transact(dir.path(), |_ks| Ok(())) {
        Ok(_) => panic!("dir must be rejected"),
        Err(e) => e,
    };
    match err {
        KeystoreError::InsecurePermissions { reason, .. } => {
            assert!(reason.contains("regular file"), "unexpected: {reason}")
        }
        other => panic!("unexpected error: {other:?}"),
    }
}

#[test]
fn load_rejects_broken_symlink_path() {
    let dir = tempfile::tempdir().expect("tempdir");
    let target = dir.path().join("missing.keystore");
    let link = dir.path().join("broken.keystore");
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(&target, &link).expect("symlink");
    }
    #[cfg(windows)]
    {
        match std::os::windows::fs::symlink_file(&target, &link) {
            Ok(()) => {}
            Err(e) => {
                eprintln!("skipping broken symlink test: {e}");
                return;
            }
        }
    }
    let err = match Keystore::load_from_path(&link) {
        Ok(_) => panic!("broken symlink must be rejected"),
        Err(e) => e,
    };
    match err {
        KeystoreError::InsecurePermissions { reason, .. } => {
            assert!(reason.to_lowercase().contains("symlink"), "unexpected: {reason}")
        }
        other => panic!("unexpected error: {other:?}"),
    }
}

#[test]
fn transact_rejects_broken_symlink_path() {
    let dir = tempfile::tempdir().expect("tempdir");
    let target = dir.path().join("missing.keystore");
    let link = dir.path().join("broken.keystore");
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(&target, &link).expect("symlink");
    }
    #[cfg(windows)]
    {
        match std::os::windows::fs::symlink_file(&target, &link) {
            Ok(()) => {}
            Err(e) => {
                eprintln!("skipping broken symlink test: {e}");
                return;
            }
        }
    }
    let err = match Keystore::transact(&link, |_ks| Ok(())) {
        Ok(_) => panic!("broken symlink must be rejected"),
        Err(e) => e,
    };
    match err {
        KeystoreError::InsecurePermissions { reason, .. } => {
            assert!(reason.to_lowercase().contains("symlink"), "unexpected: {reason}")
        }
        other => panic!("unexpected error: {other:?}"),
    }
}

#[test]
fn transact_rejects_symlink_parent_directory() {
    let dir = tempfile::tempdir().expect("tempdir");
    let real_dir = dir.path().join("real");
    fs::create_dir(&real_dir).expect("mkdir");
    let link_dir = dir.path().join("linkdir");

    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(&real_dir, &link_dir).expect("symlink dir");
    }
    #[cfg(windows)]
    {
        match std::os::windows::fs::symlink_dir(&real_dir, &link_dir) {
            Ok(()) => {}
            Err(e) => {
                eprintln!("skipping symlink dir test: {e}");
                return;
            }
        }
    }

    let target = link_dir.join("kanari.keystore");
    let err = match Keystore::transact(&target, |_ks| Ok(())) {
        Ok(_) => panic!("symlinked parent must be rejected"),
        Err(e) => e,
    };
    match err {
        KeystoreError::InsecurePermissions { reason, .. } => {
            assert!(reason.to_lowercase().contains("symlink"), "unexpected: {reason}")
        }
        other => panic!("unexpected error: {other:?}"),
    }
}

#[test]
fn load_rejects_malformed_contents_without_panicking() {
    let dir = tempfile::tempdir().expect("tempdir");
    let malformed: Vec<Vec<u8>> = vec![
        Vec::new(),
        b"not json at all".to_vec(),
        b"{}".to_vec(),
        br#"{"keys":null,"mnemonic":null}"#.to_vec(),
        vec![0xff, 0xfe, 0x00, 0x01, 0x80],
        vec![b'a'; 4096],
        br#"{"keys":{"0x1":"garbage"},"mnemonic":{"addresses":[]}}"#.to_vec(),
    ];
    for (i, payload) in malformed.iter().enumerate() {
        let path = dir.path().join(format!("bad{i}.keystore"));
        fs::write(&path, payload).expect("write malformed");
        harden_test_file(&path);
        // Must be Err (or at most a parse error) - never a panic.
        assert!(Keystore::load_from_path(&path).is_err(), "payload {i} must be rejected");
    }

    // A well-formed empty keystore must still load (proves the hardened
    // fixture reaches the parser rather than failing on ACL alone).
    let path = dir.path().join("empty.keystore");
    fs::write(&path, br#"{"keys":{},"mnemonic":{"addresses":[]},"version":"0.4.2"}"#)
        .expect("write empty keystore");
    harden_test_file(&path);
    let ks = Keystore::load_from_path(&path).expect("well-formed empty keystore must load");
    assert!(ks.list_wallets().is_empty());
}

fn dummy_encrypted() -> kanari_crypto::encryption::EncryptedData {
    serde_json::from_value(serde_json::json!({
        "ciphertext": "AAAA",
        "nonce": "AAAAAAAAAAAAAAAA",
        "salt": "AAAAAAAAAAAAAAAAAAAAAA==",
        "version": 2,
    }))
    .expect("dummy EncryptedData must deserialize")
}

#[test]
fn transact_error_leaves_file_unchanged() {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("atomic.keystore");
    let mut ks = Keystore::load_from_path(&path).expect("load empty");
    ks.save().expect("save initial");
    let before = fs::read(&path).expect("read before");

    let err = match Keystore::transact(&path, |ks| {
        ks.keys.insert("0xevil".to_string(), dummy_encrypted());
        Err(KeystoreError::InvalidFormat)
    }) {
        Ok(_) => panic!("failing closure must abort transact"),
        Err(e) => e,
    };
    assert!(matches!(err, KeystoreError::InvalidFormat), "unexpected: {err:?}");

    let after = fs::read(&path).expect("read after");
    assert_eq!(before, after, "failed transact must not modify the file");
    let reloaded = Keystore::load_from_path(&path).expect("reload");
    assert!(reloaded.get_wallet("0xevil").is_none(), "aborted mutation must not persist");
}

#[test]
fn keystore_key_limit_boundary_is_enforced() {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("full.keystore");
    let dummy = dummy_encrypted();
    Keystore::transact(&path, |ks| {
        for i in 0..10_000 {
            ks.keys.insert(format!("0x{i}"), dummy.clone());
        }
        Ok(())
    })
    .expect("seed at-limit keystore");

    // New key at the limit must be rejected; overwriting an existing key is allowed.
    let mut ks = Keystore::load_from_path(&path).expect("load full");
    assert!(matches!(ks.add_wallet("0xnew", dummy.clone()), Err(KeystoreError::InvalidFormat)));
    ks.add_wallet("0x0", dummy).expect("overwrite at limit must succeed");
    assert_eq!(Keystore::load_from_path(&path).expect("reload").keys.len(), 10_000);
}
