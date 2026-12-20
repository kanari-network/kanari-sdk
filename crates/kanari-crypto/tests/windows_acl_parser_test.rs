//! Deterministic malformed/edge-case tests for the Windows icacls ACL parser.
//! The parser is fail-closed: only an inheritance-disabled ACL granting the
//! current user full control is accepted.

#![cfg(windows)]

use kanari_crypto::keystore::fuzz_eval_windows_icacls_acl;

#[test]
fn accepts_owner_only_full_control() {
    let user = r"PC\alice";
    let acl = "C:\\k.keystore PC\\alice:(F)\n";
    assert!(fuzz_eval_windows_icacls_acl(acl, user).is_ok());
}

#[test]
fn rejects_inherited_or_broad_aces() {
    let user = r"PC\alice";
    let inherited = "C:\\k.keystore NT AUTHORITY\\SYSTEM:(I)(F)\n PC\\alice:(F)\n";
    assert!(fuzz_eval_windows_icacls_acl(inherited, user).is_err());

    let inherited_oi = "C:\\k.keystore PC\\alice:(OI)(CI)(IO)(F)\n";
    assert!(fuzz_eval_windows_icacls_acl(inherited_oi, user).is_err());
}

#[test]
fn rejects_malformed_and_unexpected_aces() {
    let user = r"PC\alice";
    let cases = [
        "",                                       // empty
        "C:\\k.keystore",                         // no ACE
        "C:\\k.keystore PC\\alice:(RX)",          // not full control
        "C:\\k.keystore BUILTIN\\Users:(F)",      // wrong principal
        "C:\\k.keystore PC\\alice:(DENY)(F)",     // deny ACE
        "C:\\k.keystore *S-1-5-32-544:(F)",       // SID principal / unexpected
        "C:\\k.keystore PC\\alice:",              // malformed missing rights
        "C:\\k.keystore PC\\alice:(F\n)",         // malformed bracket
        "garbage\n::::\n",                        // garbage
        "C:\\k.keystore S-1-5-21-1-2-3-1001:(F)", // raw SID, not matching username
        "C:\\k.keystore PC\\alice2:(F)\n",        // similar username
        "C:\\k.keystore PC\\bob:(F)\n",           // different user
    ];

    for acl in cases {
        let res = fuzz_eval_windows_icacls_acl(acl, user);
        assert!(res.is_err(), "expected reject for malformed/unexpected ACL: {acl:?}, got {res:?}");
    }
}

#[test]
fn malformed_identity_inputs_are_rejected_fail_closed() {
    let cases = [
        ("C:\\k.keystore :(F)\n", ""),
        ("C:\\k.keystore PC\\alice:(F)\n", "   "),
        ("C:\\k.keystore PC\\alice:(F)\n", "PC\0alice"),
        ("C:\\k.keystore PC\\alice:(F)\n", "PC\nalice"),
    ];
    for (acl, user) in cases {
        let res = fuzz_eval_windows_icacls_acl(acl, user);
        assert!(
            res.is_err(),
            "malformed identity must be rejected: user={user:?} acl={acl:?} got {res:?}"
        );
    }
    // Valid user but wrong ACL principal still rejected.
    assert!(fuzz_eval_windows_icacls_acl("C:\\k.keystore PC\\alice:(F)\n", "PC\\mallory").is_err());
}

#[test]
fn rejects_ace_injection_like_lines() {
    let user = r"PC\alice";
    let acl = "C:\\k.keystore PC\\alice:(F)\nPC\\mallory:(F)\n";
    assert!(fuzz_eval_windows_icacls_acl(acl, user).is_err());
}

#[test]
fn rejects_deny_and_excessive_logon_session_aces() {
    let user = r"PC\alice";
    let deny = "C:\\k.keystore PC\\alice:(DENY)(F)\n PC\\alice:(F)\n";
    assert!(fuzz_eval_windows_icacls_acl(deny, user).is_err());

    let bad_logon = "C:\\k.keystore PC\\alice:(F)\n NT AUTHORITY\\LOGONSESSIONId_0_123:(F)\n";
    assert!(fuzz_eval_windows_icacls_acl(bad_logon, user).is_err());
}

#[test]
fn accepts_owner_with_system_and_readonly_logon_session() {
    let user = r"PC\alice";
    let acl = "C:\\k.keystore NT AUTHORITY\\SYSTEM:(F)\n PC\\alice:(F)\n NT AUTHORITY\\LOGONSESSIONId_0_123:(RX)\n";
    assert!(fuzz_eval_windows_icacls_acl(acl, user).is_ok());
}
