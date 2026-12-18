use kanari_crypto::keys::{CurveType, generate_keypair};
use kanari_crypto::wallet::Wallet;
use move_core_types::account_address::AccountAddress;
use std::str::FromStr;

fn test_wallet() -> (Wallet, String) {
    let kp = generate_keypair(CurveType::Ed25519).expect("keypair");
    let addr = AccountAddress::from_str(kp.address.trim_start_matches("0x")).expect("addr");
    let wallet =
        Wallet::new(addr, kp.private_key.to_string(), String::new(), None, CurveType::Ed25519);
    (wallet, kp.private_key.to_string())
}

#[test]
fn sign_requires_bound_password_and_lock_clears_state() {
    let (mut wallet, _pk) = test_wallet();
    let msg = b"hello";

    // no password bound => fail closed
    let err = wallet.sign(msg, "ValidPass123!xY9").unwrap_err();
    let _ = err.to_string();

    wallet.bind_password("ValidPass123!xY9").expect("bind");
    let sig = wallet.sign(msg, "ValidPass123!xY9").expect("sign");
    assert!(wallet.verify(msg, &sig).expect("verify"));

    // wrong password
    assert!(wallet.sign(msg, "WrongPass123!xY9").is_err());
    // empty password
    assert!(wallet.sign(msg, "").is_err());
    // empty message/signature
    assert!(wallet.sign(&[], "ValidPass123!xY9").is_err());
    assert!(wallet.verify(&[], &sig).is_err());
    assert!(wallet.verify(msg, &[]).is_err());

    // tampered signature
    let mut bad = sig.clone();
    bad[0] ^= 0x01;
    assert!(!wallet.verify(msg, &bad).expect("verify tampered"));

    // lock clears sensitive state
    assert!(!wallet.is_locked());
    wallet.lock();
    assert!(wallet.is_locked());
    assert!(wallet.sign(msg, "ValidPass123!xY9").is_err());
    assert!(wallet.verify(msg, &sig).is_err());
}

#[test]
fn bind_password_rejects_weak_or_empty_password() {
    let (mut wallet, _) = test_wallet();
    assert!(wallet.bind_password("").is_err());
    assert!(wallet.bind_password("short").is_err());
    assert!(wallet.bind_password("alllowercasealllowercase").is_err());
}
