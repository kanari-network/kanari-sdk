// Copyright (c) KanariNetwork, Inc.
// SPDX-License-Identifier: Apache-2.0

//! zkLogin session persistence.
//!
//! Sessions live under `<KANARI_HOME|~/.kanari>/zklogin/<address>.json` with
//! owner-only permissions on Unix. A session holds everything a later command
//! needs: the verified JWT, the salt (re-derives the address), and the
//! ephemeral secret (signs future transactions until `max_epoch`).

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

pub const SESSION_VERSION: u32 = 1;
const ENCRYPTED_SESSION_VERSION: u32 = 2;

#[derive(Debug, Clone, Serialize, Deserialize)]
struct EncryptedSessionFile {
    version: u32,
    encrypted: kanari_crypto::encryption::EncryptedData,
}

fn session_password_from_env_or_prompt(confirm: bool) -> Result<String> {
    if let Ok(pw) = std::env::var("KANARI_ZKLOGIN_SESSION_PASSWORD") {
        anyhow::ensure!(!pw.is_empty(), "KANARI_ZKLOGIN_SESSION_PASSWORD is empty");
        return Ok(pw);
    }
    let pw = rpassword::prompt_password("zkLogin session password: ")
        .context("failed to read session password")?;
    anyhow::ensure!(!pw.is_empty(), "session password cannot be empty");
    if confirm {
        let confirm_pw = rpassword::prompt_password("Confirm zkLogin session password: ")
            .context("failed to read session password confirmation")?;
        anyhow::ensure!(pw == confirm_pw, "session passwords do not match");
    }
    Ok(pw)
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ZkLoginSession {
    pub version: u32,
    pub provider: String,
    pub iss: String,
    pub aud: String,
    pub sub: String,
    /// Derived `0x`-hex address.
    pub address: String,
    /// 32-byte salt, hex (backs up address derivation).
    pub salt_hex: String,
    /// Ephemeral public key, hex.
    pub ephemeral_pubkey_hex: String,
    /// Ephemeral secret, hex. SENSITIVE — owner-only file, short-lived by
    /// design (`max_epoch` bounds it).
    pub ephemeral_secret_hex: String,
    pub max_epoch: u64,
    /// Nonce randomness, hex.
    pub randomness_hex: String,
    /// Raw `id_token` JWT from the provider.
    pub id_token: String,
    pub obtained_at_unix: u64,
    /// `exp` claim of the JWT, when present.
    pub id_token_expires_at_unix: Option<u64>,
}

pub fn session_dir() -> Result<PathBuf> {
    if let Ok(home) = std::env::var("KANARI_HOME") {
        return Ok(PathBuf::from(home).join("zklogin"));
    }
    #[cfg(windows)]
    let home = std::env::var("USERPROFILE").context("USERPROFILE is not set")?;
    #[cfg(not(windows))]
    let home = std::env::var("HOME").context("HOME is not set")?;
    Ok(PathBuf::from(home).join(".kanari").join("zklogin"))
}

pub(crate) fn session_path_in(dir: &std::path::Path, address: &str) -> Result<PathBuf> {
    let safe: String = address.chars().filter(|c| c.is_ascii_hexdigit()).collect();
    anyhow::ensure!(!safe.is_empty(), "invalid session address");
    Ok(dir.join(format!("{safe}.json")))
}

fn read_session_file(path: &std::path::Path) -> Result<String> {
    const MAX_SESSION_BYTES: u64 = 1024 * 1024;
    let metadata = std::fs::symlink_metadata(path)
        .with_context(|| format!("cannot inspect {}", path.display()))?;
    anyhow::ensure!(!metadata.file_type().is_symlink(), "session file must not be a symlink");
    anyhow::ensure!(metadata.is_file(), "session path is not a regular file");
    anyhow::ensure!(metadata.len() <= MAX_SESSION_BYTES, "session file is too large");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let mode = metadata.permissions().mode();
        anyhow::ensure!(
            mode & 0o077 == 0,
            "session file permissions are too open ({mode:o}); expected owner-only"
        );
    }
    std::fs::read_to_string(path).with_context(|| format!("cannot read {}", path.display()))
}

pub fn save_session(session: &ZkLoginSession) -> Result<PathBuf> {
    save_session_in(&session_dir()?, session, None)
}

pub(crate) fn save_session_in(
    dir: &std::path::Path,
    session: &ZkLoginSession,
    password: Option<&str>,
) -> Result<PathBuf> {
    std::fs::create_dir_all(dir).with_context(|| format!("cannot create {}", dir.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))
            .context("cannot restrict session directory permissions")?;
    }
    let path = session_path_in(dir, &session.address)?;
    if let Ok(meta) = std::fs::symlink_metadata(&path) {
        anyhow::ensure!(!meta.file_type().is_symlink(), "session file must not be a symlink");
        anyhow::ensure!(meta.is_file(), "session path is not a regular file");
    }

    let password = match password {
        Some(pw) => pw.to_string(),
        None => session_password_from_env_or_prompt(true)?,
    };
    let plaintext = serde_json::to_vec(session).context("cannot serialize session")?;
    let encrypted = kanari_crypto::encryption::encrypt_data(&plaintext, &password)
        .map_err(|e| anyhow::anyhow!("cannot encrypt session: {e}"))?;
    let wrapper = EncryptedSessionFile { version: ENCRYPTED_SESSION_VERSION, encrypted };
    let json =
        serde_json::to_string_pretty(&wrapper).context("cannot serialize encrypted session")?;

    let tmp = path.with_extension("json.tmp");
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(&tmp).with_context(|| format!("cannot open {}", tmp.display()))?;
    use std::io::Write as _;
    file.write_all(json.as_bytes()).with_context(|| format!("cannot write {}", tmp.display()))?;
    file.sync_all().with_context(|| format!("cannot sync {}", tmp.display()))?;
    drop(file);

    #[cfg(windows)]
    {
        let user = kanari_crypto::keystore::current_windows_account_name()
            .map_err(|error| anyhow::anyhow!("cannot resolve Windows account: {error}"))?;
        let status = std::process::Command::new("icacls")
            .arg(&tmp)
            .args(["/inheritance:r", "/grant:r"])
            .arg(format!("{user}:F"))
            .status()
            .context("cannot run icacls for session file")?;
        anyhow::ensure!(status.success(), "cannot restrict session file ACL");
    }

    std::fs::rename(&tmp, &path)
        .with_context(|| format!("cannot atomically replace {}", path.display()))?;
    Ok(path)
}

pub fn load_session(address: &str) -> Result<ZkLoginSession> {
    load_session_in(&session_dir()?, address, None)
}

pub(crate) fn load_session_in(
    dir: &std::path::Path,
    address: &str,
    password: Option<&str>,
) -> Result<ZkLoginSession> {
    let path = session_path_in(dir, address)?;
    let json = read_session_file(&path).with_context(|| {
        format!("no session at {} (run `kanari zklogin login` first)", path.display())
    })?;
    let wrapper: EncryptedSessionFile =
        serde_json::from_str(&json).context("session file is corrupt or unsupported")?;
    anyhow::ensure!(
        wrapper.version == ENCRYPTED_SESSION_VERSION,
        "unsupported encrypted zkLogin session version {} (expected {})",
        wrapper.version,
        ENCRYPTED_SESSION_VERSION
    );
    let password = match password {
        Some(pw) => pw.to_string(),
        None => session_password_from_env_or_prompt(false)?,
    };
    let plaintext = kanari_crypto::encryption::decrypt_data(&wrapper.encrypted, &password)
        .map_err(|_| {
            anyhow::anyhow!("cannot decrypt zkLogin session (wrong password or corrupt file)")
        })?;
    let session: ZkLoginSession =
        serde_json::from_slice(&plaintext).context("decrypted session payload is corrupt")?;
    anyhow::ensure!(
        session.version == SESSION_VERSION,
        "unsupported zkLogin session payload version {}",
        session.version
    );
    Ok(session)
}

/// Most recently obtained session (by `obtained_at_unix`), if any.
pub fn latest_session() -> Result<Option<ZkLoginSession>> {
    latest_session_in(&session_dir()?, None)
}

pub(crate) fn latest_session_in(
    dir: &std::path::Path,
    password: Option<&str>,
) -> Result<Option<ZkLoginSession>> {
    let mut best: Option<ZkLoginSession> = None;
    let entries = match std::fs::read_dir(dir) {
        Ok(e) => e,
        Err(_) => return Ok(None),
    };
    let mut password: Option<String> = password.map(|p| p.to_string());
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some("json") {
            continue;
        }
        let Ok(json) = read_session_file(&path) else {
            continue;
        };
        let Ok(wrapper) = serde_json::from_str::<EncryptedSessionFile>(&json) else {
            continue; // legacy/unknown files are ignored here
        };
        if wrapper.version != ENCRYPTED_SESSION_VERSION {
            continue;
        }
        if password.is_none() {
            password = Some(session_password_from_env_or_prompt(false)?);
        }
        let Some(pw) = password.as_deref() else {
            continue;
        };
        let Ok(plaintext) = kanari_crypto::encryption::decrypt_data(&wrapper.encrypted, pw) else {
            continue;
        };
        let Ok(session) = serde_json::from_slice::<ZkLoginSession>(&plaintext) else {
            continue;
        };
        if session.version != SESSION_VERSION {
            continue;
        }
        let newer =
            best.as_ref().map(|b| session.obtained_at_unix > b.obtained_at_unix).unwrap_or(true);
        if newer {
            best = Some(session);
        }
    }
    Ok(best)
}

pub fn delete_session(address: &str) -> Result<bool> {
    delete_session_in(&session_dir()?, address)
}

pub(crate) fn delete_session_in(dir: &std::path::Path, address: &str) -> Result<bool> {
    let path = session_path_in(dir, address)?;
    if !path.exists() {
        return Ok(false);
    }
    std::fs::remove_file(&path).with_context(|| format!("cannot delete {}", path.display()))?;
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> ZkLoginSession {
        ZkLoginSession {
            version: SESSION_VERSION,
            provider: "google".to_string(),
            iss: "https://accounts.google.com".to_string(),
            aud: "client123".to_string(),
            sub: "user456".to_string(),
            address: "0xabc123".to_string(),
            salt_hex: "00".repeat(32),
            ephemeral_pubkey_hex: "11".repeat(32),
            ephemeral_secret_hex: "22".repeat(32),
            max_epoch: 1000,
            randomness_hex: "33".repeat(32),
            id_token: "header.payload.sig".to_string(),
            obtained_at_unix: 1_700_000_000,
            id_token_expires_at_unix: Some(1_700_003_600),
        }
    }

    #[test]
    fn session_json_roundtrip() {
        let s = sample();
        let json = serde_json::to_string(&s).unwrap();
        let back: ZkLoginSession = serde_json::from_str(&json).unwrap();
        assert_eq!(back.address, s.address);
        assert_eq!(back.max_epoch, 1000);
        assert_eq!(back.id_token_expires_at_unix, Some(1_700_003_600));
    }

    #[test]
    fn session_path_sanitizes_address() {
        // Explicit dir, no env involved.
        let dir = std::path::PathBuf::from("testdir");
        let p = session_path_in(&dir, "0xabc123").unwrap();
        assert_eq!(p, dir.join("0abc123.json"));
        assert!(session_path_in(&dir, "").is_err());
        // Only hex survives: no traversal possible, ever.
        // ("../../etc/passwd" keeps e,c from "etc" and a,d from "passwd".)
        assert_eq!(session_path_in(&dir, "../../etc/passwd").unwrap(), dir.join("ecad.json"));
    }
}
