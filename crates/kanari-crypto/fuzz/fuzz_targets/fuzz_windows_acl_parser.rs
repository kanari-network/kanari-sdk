#![no_main]

use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    // ACL parser must never panic or mis-handle malformed/icacls-like output.
    let text = String::from_utf8_lossy(data);
    #[cfg(windows)]
    {
        let _ = kanari_crypto::fuzz_eval_windows_icacls_acl(&text, "LAPTOP\\Alice");
        let _ = kanari_crypto::fuzz_eval_windows_icacls_acl(&text, "");
    }
    #[cfg(not(windows))]
    {
        let _ = text;
    }
});
