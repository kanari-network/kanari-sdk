// Copyright (c) KanariNetwork, Inc.
// SPDX-License-Identifier: Apache-2.0

use kanari_crypto::wallet::{check_wallet_exists, get_selected_wallet, list_wallet_files};
use kanari_crypto::{get_keystore_path, keystore_exists};

#[test]
fn default_path_read_only_helpers_do_not_panic() {
    // Read-only coverage for global-path helpers (must not mutate user state).
    let path = get_keystore_path();
    assert!(path.to_string_lossy().contains("kanari.keystore"));

    let _exists = keystore_exists();
    let _has_wallets = check_wallet_exists();
    let _selected = get_selected_wallet();
    let listed = list_wallet_files();
    // If a real keystore exists it should parse; if not, empty/error is acceptable.
    if let Ok(items) = listed {
        for (addr, selected) in items {
            assert!(!addr.is_empty());
            let _ = selected;
        }
    }
}

#[test]
fn wallet_public_api_fail_closed_before_default_keystore_side_effects() {
    use kanari_crypto::wallet::{load_wallet, save_wallet};
    use laza_crypto::generate_keypair;
    use move_core_types::account_address::AccountAddress;
    use std::str::FromStr;

    let kp = generate_keypair(kanari_crypto::keys::CurveType::K256).expect("kp");
    let addr = AccountAddress::from_str(&kp.address).expect("addr");
    let priv_key = {
        let zk = kp.export_private_key_secure();
        zk.to_string()
    };

    // save_wallet validates inputs before loading default keystore.
    assert!(
        save_wallet(&addr, &priv_key, "seed", None, "", kanari_crypto::keys::CurveType::K256)
            .is_err()
    );
    assert!(
        save_wallet(
            &addr,
            "",
            "seed",
            None,
            "ValidPass123!xY9",
            kanari_crypto::keys::CurveType::K256
        )
        .is_err()
    );
    assert!(
        save_wallet(&addr, &priv_key, "seed", None, "short", kanari_crypto::keys::CurveType::K256)
            .is_err()
    );

    // load_wallet rejects bad inputs before loading default keystore.
    assert!(load_wallet("", "ValidPass123!xY9").is_err());
    assert!(load_wallet("0xabc", "").is_err());

    // mnemonic API fail-closed paths that do not require keystore mutation.
    use kanari_crypto::wallet::{load_mnemonic, save_mnemonic};
    assert!(save_mnemonic("", "ValidPass123!xY9", vec![]).is_err());
    assert!(save_mnemonic("mnemonic", "short", vec![]).is_err());
    assert!(load_mnemonic("").is_err());
}
