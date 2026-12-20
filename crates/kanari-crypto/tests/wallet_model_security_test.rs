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

#[test]
fn locked_wallet_cannot_be_resurrected_for_signing() {
    let (mut wallet, _) = test_wallet();
    let msg = b"state-machine";
    wallet.bind_password("ValidPass123!xY9").expect("bind");
    let _sig = wallet.sign(msg, "ValidPass123!xY9").expect("sign before lock");

    wallet.lock();
    assert!(wallet.is_locked());
    // Fail-closed: locked wallet cannot bind password or sign.
    assert!(wallet.bind_password("ValidPass123!xY9").is_err());
    let err = wallet.sign(msg, "ValidPass123!xY9").unwrap_err();
    let _ = err.to_string();
    assert!(wallet.is_locked());
}

#[test]
fn lock_is_idempotent_fail_closed() {
    let (mut wallet, _) = test_wallet();
    wallet.bind_password("ValidPass123!xY9").expect("bind");
    wallet.lock();
    assert!(wallet.is_locked());
    wallet.lock();
    assert!(wallet.is_locked());
    assert!(wallet.sign(b"msg", "ValidPass123!xY9").is_err());
}

#[test]
fn wallet_state_machine_table_driven_fail_closed() {
    struct Case {
        name: &'static str,
        bind_before: bool,
        lock_before: bool,
        password: &'static str,
        message_empty: bool,
        expect_sign_ok: bool,
    }

    let cases = [
        Case {
            name: "ok_bound_unlocked",
            bind_before: true,
            lock_before: false,
            password: "ValidPass123!xY9",
            message_empty: false,
            expect_sign_ok: true,
        },
        Case {
            name: "reject_unbound",
            bind_before: false,
            lock_before: false,
            password: "ValidPass123!xY9",
            message_empty: false,
            expect_sign_ok: false,
        },
        Case {
            name: "reject_wrong_password",
            bind_before: true,
            lock_before: false,
            password: "WrongPass123!xY9",
            message_empty: false,
            expect_sign_ok: false,
        },
        Case {
            name: "reject_empty_password",
            bind_before: true,
            lock_before: false,
            password: "",
            message_empty: false,
            expect_sign_ok: false,
        },
        Case {
            name: "reject_empty_message",
            bind_before: true,
            lock_before: false,
            password: "ValidPass123!xY9",
            message_empty: true,
            expect_sign_ok: false,
        },
        Case {
            name: "reject_locked",
            bind_before: true,
            lock_before: true,
            password: "ValidPass123!xY9",
            message_empty: false,
            expect_sign_ok: false,
        },
    ];

    for c in cases {
        let (mut wallet, _) = test_wallet();
        if c.bind_before {
            wallet.bind_password("ValidPass123!xY9").expect("bind");
        }
        if c.lock_before {
            wallet.lock();
        }
        let msg: &[u8] = if c.message_empty { b"" } else { b"hello" };
        let res = wallet.sign(msg, c.password);
        assert_eq!(res.is_ok(), c.expect_sign_ok, "case {}", c.name);

        // Verify path state-machine checks
        if c.expect_sign_ok {
            let sig = res.expect("sig");
            assert!(wallet.verify(b"hello", &sig).expect("verify"), "case {}", c.name);
            assert!(wallet.verify(b"", &sig).is_err(), "case {} empty msg verify", c.name);
            assert!(wallet.verify(b"hello", &[]).is_err(), "case {} empty sig verify", c.name);
        } else if c.lock_before {
            assert!(
                wallet.verify(b"hello", &[1, 2, 3]).is_err(),
                "case {} locked verify must fail",
                c.name
            );
        }
    }
}
