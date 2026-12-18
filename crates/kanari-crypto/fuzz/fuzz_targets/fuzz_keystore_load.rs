#![no_main]

use libfuzzer_sys::fuzz_target;
use std::io::Write;

fuzz_target!(|data: &[u8]| {
    // Keystore parser/load must never panic on attacker-controlled file bytes.
    let mut f = tempfile::NamedTempFile::new().expect("tempfile");
    if f.write_all(data).is_err() {
        return;
    }
    let path = f.path().to_path_buf();
    // Best-effort permission hardening so Windows ACL checks don't dominate.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600));
    }
    let _ = kanari_crypto::keystore::Keystore::load_from_path(&path);
});
