// Copyright (c) KanariNetwork, Inc.
// SPDX-License-Identifier: Apache-2.0

use super::evaluate_windows_icacls_acl;

#[test]
fn accepts_owner_only_acl() {
    let out = "C:\\temp\\kanari.keystore LAPTOP\\Alice:(F)\nSuccessfully processed 1 files; Failed processing 0 files\n";
    assert!(evaluate_windows_icacls_acl(out, "LAPTOP\\Alice").is_ok());
}

#[test]
fn accepts_owner_with_logon_session_sid() {
    let out = "C:\\temp\\kanari.keystore NT AUTHORITY\\LOGONSESSIONID_0_123:(RX)\n                                 LAPTOP\\Alice:(F)\nSuccessfully processed 1 files; Failed processing 0 files\n";
    assert!(evaluate_windows_icacls_acl(out, "LAPTOP\\Alice").is_ok());
}

#[test]
fn rejects_inherited_users_ace() {
    let out = "C:\\temp\\kanari.keystore BUILTIN\\Users:(I)(RX)\n                                 LAPTOP\\Alice:(I)(F)\n";
    assert!(evaluate_windows_icacls_acl(out, "LAPTOP\\Alice").is_err());
}

#[test]
fn rejects_unknown_principal() {
    let out = "C:\\temp\\kanari.keystore BUILTIN\\Backup Operators:(F)\n                                 LAPTOP\\Alice:(F)\n";
    assert!(evaluate_windows_icacls_acl(out, "LAPTOP\\Alice").is_err());
}

#[test]
fn rejects_everyone_ace() {
    let out = "C:\\temp\\kanari.keystore Everyone:(F)\n                                 LAPTOP\\Alice:(F)\n";
    assert!(evaluate_windows_icacls_acl(out, "LAPTOP\\Alice").is_err());
}

#[test]
fn rejects_missing_user_ace() {
    let out = "C:\\temp\\kanari.keystore NT AUTHORITY\\SYSTEM:(F)\nSuccessfully processed 1 files; Failed processing 0 files\n";
    assert!(evaluate_windows_icacls_acl(out, "LAPTOP\\Alice").is_err());
}

#[test]
fn rejects_empty_acl_output() {
    assert!(evaluate_windows_icacls_acl("", "LAPTOP\\Alice").is_err());
}

#[test]
fn accepts_owner_and_system_full_control() {
    let out = "C:\\temp\\kanari.keystore NT AUTHORITY\\SYSTEM:(F)\n                                 LAPTOP\\Alice:(F)\nSuccessfully processed 1 files; Failed processing 0 files\n";
    assert!(evaluate_windows_icacls_acl(out, "LAPTOP\\Alice").is_ok());
}

#[test]
fn rejects_owner_read_only_ace() {
    let out = "C:\\temp\\kanari.keystore LAPTOP\\Alice:(R)\nSuccessfully processed 1 files; Failed processing 0 files\n";
    assert!(evaluate_windows_icacls_acl(out, "LAPTOP\\Alice").is_err());
}

#[test]
fn rejects_deny_ace() {
    let out = "C:\\temp\\kanari.keystore LAPTOP\\Alice:(DENY)(F)\n                                 LAPTOP\\Alice:(F)\nSuccessfully processed 1 files; Failed processing 0 files\n";
    assert!(evaluate_windows_icacls_acl(out, "LAPTOP\\Alice").is_err());
}

#[test]
fn rejects_logon_session_with_full_control() {
    let out = "C:\\temp\\kanari.keystore NT AUTHORITY\\LOGONSESSIONID_0_123:(F)\n                                 LAPTOP\\Alice:(F)\nSuccessfully processed 1 files; Failed processing 0 files\n";
    assert!(evaluate_windows_icacls_acl(out, "LAPTOP\\Alice").is_err());
}

#[test]
fn parser_never_panics_on_arbitrary_output() {
    // Deterministic pseudo-random fuzz over ACL-shaped fragments: the parser
    // must always return Ok/Err without panicking on slicing/indexing.
    let fragments = [
        "LAPTOP\\Alice:(F)",
        "NT AUTHORITY\\SYSTEM:(F)",
        "NT AUTHORITY\\LOGONSESSIONID_0_9:(RX)",
        "Everyone:(F)",
        "BUILTIN\\Users:(I)(RX)",
        ":(DENY)(F)",
        ":(oi)(ci)(f)",
        " ",
        "\n",
        ":",
        "(",
        ")",
        "\\",
        "Successfully processed 1 files; Failed processing 0 files",
    ];
    let mut state: u64 = 0x9e37_79b9_7f4a_7c15;
    let mut next = move || {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        state
    };
    for _ in 0..2_000 {
        let len = (next() % 12) as usize;
        let mut input = String::new();
        for _ in 0..len {
            input.push_str(fragments[(next() as usize) % fragments.len()]);
        }
        let _ = evaluate_windows_icacls_acl(&input, "LAPTOP\\Alice");
        let _ = evaluate_windows_icacls_acl(&input, "");
    }
}
