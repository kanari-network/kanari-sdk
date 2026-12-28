// Copyright (c) KanariNetwork, Inc.
// SPDX-License-Identifier: Apache-2.0

use kanari_crypto::keys::CurveType;
use kanari_crypto::keystore::Keystore;
use kanari_crypto::wallet::{load_wallet_from_keystore, save_wallet_to_keystore};
use laza_crypto::generate_keypair;
use move_core_types::account_address::AccountAddress;
#[cfg(unix)]
use std::fs;
use std::str::FromStr;

mod common;

#[cfg(windows)]
fn harden_test_dir(path: &std::path::Path) {
    common::harden_with_current_user_sid(path);
}

#[cfg(unix)]
fn harden_test_dir(path: &std::path::Path) {
    use std::os::unix::fs::PermissionsExt as _;
    fs::set_permissions(path, fs::Permissions::from_mode(0o700))
        .expect("set owner-only directory permissions");
}

#[cfg(not(any(unix, windows)))]
fn harden_test_dir(_path: &std::path::Path) {}

#[test]
fn wallet_save_load_roundtrip_with_temp_keystore() {
    let dir = tempfile::tempdir().expect("tempdir");
    harden_test_dir(dir.path());
    let path = dir.path().join("k.keystore");
    let mut keystore = Keystore::load_from_path(&path).expect("load");

    let kp = generate_keypair(CurveType::K256).expect("kp");
    let addr = AccountAddress::from_str(&kp.address).expect("addr");
    let priv_key = {
        let zk = kp.export_private_key_secure();
        zk.to_string()
    };
    let password = "ValidPass123!xY9";

    let stored = save_wallet_to_keystore(
        &mut keystore,
        &addr,
        &priv_key,
        "seed phrase words",
        Some("m/44'/637'/0'/0'/0'"),
        password,
        CurveType::K256,
    )
    .expect("save");
    keystore.save().expect("persist");

    let loaded = load_wallet_from_keystore(&keystore, &stored, password).expect("load wallet");
    assert_eq!(loaded.curve_type, CurveType::K256);
    assert_eq!(loaded.address, addr);
    assert!(!loaded.is_locked());

    // wrong password
    let err = load_wallet_from_keystore(&keystore, &stored, "WrongPass123!xY9").unwrap_err();
    let _ = format!("{err:?}");

    // missing address
    assert!(load_wallet_from_keystore(&keystore, "0xdeadbeef", password).is_err());

    // empty inputs
    assert!(load_wallet_from_keystore(&keystore, "", password).is_err());
    assert!(load_wallet_from_keystore(&keystore, &stored, "").is_err());

    // save rejects bad inputs before mutating
    let mut ks2 = Keystore::load_from_path(dir.path().join("k2.keystore")).expect("load2");
    assert!(
        save_wallet_to_keystore(&mut ks2, &addr, "", "seed", None, password, CurveType::K256)
            .is_err()
    );
    assert!(
        save_wallet_to_keystore(&mut ks2, &addr, &priv_key, "seed", None, "short", CurveType::K256)
            .is_err()
    );
}

#[test]
fn mnemonic_keystore_helpers_roundtrip_and_fail_closed() {
    use kanari_crypto::wallet::{
        get_mnemonic_addresses_from_keystore, load_mnemonic_from_keystore,
        mnemonic_exists_in_keystore, remove_mnemonic_from_keystore, save_mnemonic_to_keystore,
    };

    let dir = tempfile::tempdir().expect("tempdir");
    harden_test_dir(dir.path());
    let path = dir.path().join("k.keystore");
    let mut keystore = Keystore::load_from_path(&path).expect("load");

    assert!(!mnemonic_exists_in_keystore(&keystore));
    assert!(load_mnemonic_from_keystore(&keystore, "ValidPass123!xY9").is_err());

    let mnemonic = "abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon about";
    let password = "ValidPass123!xY9";
    save_mnemonic_to_keystore(&mut keystore, mnemonic, password, vec!["0xabc".into()])
        .expect("save");
    assert!(mnemonic_exists_in_keystore(&keystore));
    assert_eq!(get_mnemonic_addresses_from_keystore(&keystore), vec!["0xabc".to_string()]);

    let loaded = load_mnemonic_from_keystore(&keystore, password).expect("load mnemonic");
    assert_eq!(loaded.as_str(), mnemonic);

    // wrong password / bad inputs
    assert!(load_mnemonic_from_keystore(&keystore, "WrongPass123!xY9").is_err());
    assert!(load_mnemonic_from_keystore(&keystore, "").is_err());
    assert!(save_mnemonic_to_keystore(&mut keystore, "", password, vec![]).is_err());
    assert!(save_mnemonic_to_keystore(&mut keystore, mnemonic, "short", vec![]).is_err());
    assert!(
        save_mnemonic_to_keystore(
            &mut keystore,
            mnemonic,
            password,
            vec!["0xabc".into(), "0xabc".into()]
        )
        .is_err()
    );

    remove_mnemonic_from_keystore(&mut keystore).expect("remove");
    assert!(!mnemonic_exists_in_keystore(&keystore));
}
