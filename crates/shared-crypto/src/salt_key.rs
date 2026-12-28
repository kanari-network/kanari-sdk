// Copyright (c) KanariNetwork, Inc.
// SPDX-License-Identifier: Apache-2.0

//! Salt master key file: encrypted at rest, atomic writes, owner-only
//! permissions, and passphrase resolution from the process environment
//! or a secret file.
//!
//! The salt service derives every served per-account salt statelessly
//! from this one key (`HMAC-SHA256`, see [`crate::salt_service`]), so
//! the file IS the root of trust for every zkLogin address on the
//! network. The on-disk format is therefore an authenticated-encrypted
//! document (AES-256-GCM + Argon2id via [`crate::encryption`]) and the
//! plaintext key never touches disk:
//!
//! - New keys are generated from OS randomness on first start and
//!   written encrypted; there is no plaintext mode.
//! - Legacy plaintext hex files are migrated in place with the SAME
//!   key bytes (derived addresses are unchanged) when a passphrase is
//!   available, and refused otherwise.
//! - Writes go through a sibling temp file followed by rename, and
//!   permissions are hardened before the rename, so a crash can never
//!   publish a copy with looser permissions.
//! - The passphrase comes from `KANARI_ZKLOGIN_SALT_PASSPHRASE` or a
//!   secret file named by `KANARI_ZKLOGIN_SALT_PASSPHRASE_FILE`
//!   (mounted Docker/Kubernetes secret, KMS-injected file). Exactly one
//!   source may be set; without a passphrase the service stays
//!   disabled (fail-closed).

use std::path::{Path, PathBuf};

use zeroize::Zeroizing;

use kanari_crypto::encryption::{EncryptedData, decrypt_data, encrypt_data};

/// Conventional key file name inside the service directory.
pub const SALT_KEY_FILE_NAME: &str = "salt-master.key";
/// Directory (beside the chain DB) that holds the salt-service secret.
pub const SALT_SERVICE_DIR_NAME: &str = "kanari-zklogin-salt";
/// Environment variable holding the passphrase directly.
pub const PASSPHRASE_ENV: &str = "KANARI_ZKLOGIN_SALT_PASSPHRASE";
/// Environment variable naming a file that holds the passphrase.
pub const PASSPHRASE_FILE_ENV: &str = "KANARI_ZKLOGIN_SALT_PASSPHRASE_FILE";
/// Chain data directory override (same variable the node uses).
pub const STATE_DB_ENV: &str = "KANARI_STATE_DB";

/// Salt master key failures. Every variant is fail-closed: callers
/// must not fall back to a different key or a plaintext file.
#[derive(Debug, thiserror::Error)]
pub enum SaltKeyError {
    #[error(
        "salt master key passphrase is not configured: set {PASSPHRASE_ENV} or {PASSPHRASE_FILE_ENV}"
    )]
    MissingPassphrase,
    #[error("both {PASSPHRASE_ENV} and {PASSPHRASE_FILE_ENV} are set; configure exactly one")]
    ConflictingPassphraseSources,
    #[error("cannot read salt master key passphrase file {path}: {source}")]
    PassphraseFile { path: String, source: std::io::Error },
    #[error("salt master key passphrase file {0} is empty")]
    EmptyPassphraseFile(String),
    #[error(
        "salt master key passphrase file {0} is readable by group/others; restrict it to the node \
         user (chmod 600) or use KANARI_ZKLOGIN_SALT_PASSPHRASE"
    )]
    PassphraseFilePermissions(String),
    #[error("cannot read salt master key file {path}: {source}")]
    Read { path: String, source: std::io::Error },
    #[error("salt master key file {0} is malformed")]
    Malformed(String),
    #[error("salt master key file {0} is an unsupported legacy encrypted format (version < 2)")]
    LegacyEncrypted(String),
    #[error("salt master key file is encrypted at rest; a passphrase is required to unlock it")]
    Locked,
    #[error("cannot decrypt salt master key (wrong passphrase?)")]
    WrongPassphrase,
    #[error("decrypted salt master key has the wrong length")]
    WrongLength,
    #[error("cannot encrypt salt master key: {0}")]
    Encrypt(String),
    #[error("cannot write salt master key file {path}: {source}")]
    Write { path: String, source: std::io::Error },
    #[error("cannot restrict permissions on {path}: {reason}")]
    Permissions { path: String, reason: String },
}

/// Result of loading or creating the key file.
pub struct LoadedSaltKey {
    /// 32-byte master key. Copied out by callers (the array is `Copy`) but
    /// zeroized when this value drops.
    pub key: [u8; 32],
    /// A fresh key was generated on this call.
    pub created: bool,
    /// A legacy plaintext key file was migrated to encrypted form
    /// (same key bytes, addresses unchanged).
    pub migrated_legacy_plaintext: bool,
}

impl Drop for LoadedSaltKey {
    fn drop(&mut self) {
        zeroize::Zeroize::zeroize(&mut self.key);
    }
}

/// Never print the master key: one `{:?}` in a log line would leak the
/// root secret of every zkLogin address.
impl std::fmt::Debug for LoadedSaltKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LoadedSaltKey")
            .field("key", &"REDACTED")
            .field("created", &self.created)
            .field("migrated_legacy_plaintext", &self.migrated_legacy_plaintext)
            .finish()
    }
}

/// Default key path: `<chain data dir>/../kanari-zklogin-salt/salt-master.key`.
///
/// The service directory sits beside (never inside) the chain database
/// so wiping the chain cannot rotate derived addresses.
#[must_use]
pub fn default_key_path() -> Option<PathBuf> {
    let db_dir = std::env::var(STATE_DB_ENV)
        .ok()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .or_else(default_data_dir)?;
    Some(service_dir(&db_dir).join(SALT_KEY_FILE_NAME))
}

/// Mirrors `kanari_node::app::default_data_dir` without depending on the
/// node crate: `$HOME/.kanari/db/kanari-db` (`%USERPROFILE%` on Windows).
fn default_data_dir() -> Option<PathBuf> {
    let home = std::env::var("HOME").or_else(|_| std::env::var("USERPROFILE")).ok()?;
    if home.trim().is_empty() {
        return None;
    }
    Some(PathBuf::from(home).join(".kanari").join("db").join("kanari-db"))
}

fn service_dir(db_dir: &Path) -> PathBuf {
    match db_dir.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent.join(SALT_SERVICE_DIR_NAME),
        _ => db_dir.join("..").join(SALT_SERVICE_DIR_NAME),
    }
}

/// Resolve the passphrase from the environment.
///
/// `KANARI_ZKLOGIN_SALT_PASSPHRASE` (inline) or
/// `KANARI_ZKLOGIN_SALT_PASSPHRASE_FILE` (path to a secret file, e.g.
/// a mounted Docker/Kubernetes secret). Setting both is an error; no
/// source means "not configured" (`Ok(None)`), which callers must treat
/// as "salt service disabled".
pub fn resolve_passphrase() -> Result<Option<Zeroizing<String>>, SaltKeyError> {
    let inline = std::env::var(PASSPHRASE_ENV).ok().map(|v| v.trim().to_string());
    let file = std::env::var(PASSPHRASE_FILE_ENV)
        .ok()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty());
    match (inline.filter(|v| !v.is_empty()), file) {
        (Some(_), Some(_)) => Err(SaltKeyError::ConflictingPassphraseSources),
        (Some(pass), None) => Ok(Some(Zeroizing::new(pass))),
        (None, Some(path)) => {
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt as _;
                let mode = std::fs::metadata(&path)
                    .map_err(|source| SaltKeyError::PassphraseFile { path: path.clone(), source })?
                    .permissions()
                    .mode();
                if mode & 0o077 != 0 {
                    return Err(SaltKeyError::PassphraseFilePermissions(path));
                }
            }
            // Windows: the file must be owner-only too. The passphrase is the
            // only secret protecting the master key file.
            #[cfg(windows)]
            verify_passphrase_file_acl(&path)?;
            let raw =
                Zeroizing::new(std::fs::read_to_string(&path).map_err(|source| {
                    SaltKeyError::PassphraseFile { path: path.clone(), source }
                })?);
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                return Err(SaltKeyError::EmptyPassphraseFile(path));
            }
            Ok(Some(Zeroizing::new(trimmed.to_string())))
        }
        (None, None) => Ok(None),
    }
}

/// Verify on Windows that the passphrase file is readable only by its owner.
///
/// Uses `icacls` (available on every supported Windows) plus the shared ACL
/// evaluator. Fails closed on any unexpected ACE or command failure.
#[cfg(windows)]
fn verify_passphrase_file_acl(path: &str) -> Result<(), SaltKeyError> {
    let output = std::process::Command::new("icacls").arg(path).output().map_err(|error| {
        SaltKeyError::Permissions {
            path: path.to_string(),
            reason: format!("icacls failed to run: {error}"),
        }
    })?;
    if !output.status.success() {
        return Err(SaltKeyError::Permissions {
            path: path.to_string(),
            reason: "icacls returned an error".to_string(),
        });
    }
    let acl_text = String::from_utf8_lossy(&output.stdout);
    let user = current_windows_user()?;
    kanari_crypto::fuzz_eval_windows_icacls_acl(&acl_text, &user)
        .map_err(|_| SaltKeyError::PassphraseFilePermissions(path.to_string()))
}

/// SHA-256 fingerprint of the master key (hex). Safe to print, log, and
/// compare between a live file and an offline backup: it proves the
/// backup holds the same key without revealing the key itself.
#[must_use]
pub fn key_fingerprint(key: &[u8; 32]) -> String {
    use sha2::{Digest, Sha256};
    let mut hasher = Sha256::new();
    hasher.update(b"kanari-salt-master-key-fingerprint-v1");
    hasher.update(key);
    hex::encode(hasher.finalize())
}

/// Load an existing key file (verifying the passphrase) without ever
/// modifying it. Intended for backup drills:
///
/// ```text
/// kanari zklogin salt-key --passphrase-file /secure/db-backup-pass
/// ```
///
/// Returns the key so the caller can print [`key_fingerprint`].
pub fn verify_file(path: &Path, passphrase: &str) -> Result<[u8; 32], SaltKeyError> {
    let text = read_text(path)?;
    match parse_encrypted(&text)? {
        Some(_) => decrypt_master_key(&text, passphrase),
        None if parse_plaintext_hex(&text).is_some() => Err(SaltKeyError::Malformed(format!(
            "{} is a legacy plaintext key file; start the node once with a passphrase to migrate \
             it, then verify the migrated file",
            path.display()
        ))),
        None => Err(SaltKeyError::Malformed(path.display().to_string())),
    }
}

/// Load the key file, or create it (encrypted) when absent.
///
/// - Encrypted v2 document: needs the passphrase; wrong passphrase is
///   an error, never a new key.
/// - Legacy plaintext hex: migrated in place with the SAME key bytes
///   when a passphrase is supplied, refused otherwise.
/// - Absent: a fresh key from OS randomness, written encrypted. Without
///   a passphrase nothing is created.
pub fn load_or_create(
    path: &Path,
    passphrase: Option<&str>,
) -> Result<LoadedSaltKey, SaltKeyError> {
    if path.exists() {
        return load_existing(path, passphrase);
    }

    let pass = passphrase.ok_or(SaltKeyError::MissingPassphrase)?;
    // This passphrase protects every derived account salt, so it must not be
    // weaker than the generic encryption floor (8) just because that floor
    // accepts it. Only new keys are checked: an existing key must stay
    // loadable with the passphrase it was created with.
    if pass.chars().count() < 16 {
        return Err(SaltKeyError::Encrypt(
            "salt master key passphrase must be at least 16 characters".to_string(),
        ));
    }
    let key = kanari_crypto::signatures::zklogin::generate_randomness()
        .map_err(|e| SaltKeyError::Encrypt(format!("RNG failure: {e:?}")))?;
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|source| SaltKeyError::Write { path: parent.display().to_string(), source })?;
        harden_directory(parent)?;
    }
    let contents = encrypt_master_key(&key, pass)?;
    match write_key_file(path, &contents, KeyFileWriteMode::CreateNew)? {
        KeyFileWriteOutcome::Created => {
            Ok(LoadedSaltKey { key, created: true, migrated_legacy_plaintext: false })
        }
        // Another process created the key while we were generating ours.
        // Never overwrite it: its derived addresses are already in use, so
        // adopt the winner's key instead.
        KeyFileWriteOutcome::AlreadyExists => load_existing(path, passphrase),
    }
}

/// Load (and possibly migrate) an existing key file.
fn load_existing(path: &Path, passphrase: Option<&str>) -> Result<LoadedSaltKey, SaltKeyError> {
    // Re-assert owner-only permissions before reading the root-of-trust key:
    // a restored backup or legacy install may carry a broader ACL.
    if let Some(parent) = path.parent() {
        harden_directory(parent)?;
    }
    // Reject the link BEFORE chmod/ACL calls: those follow links on Unix and
    // could otherwise tighten an arbitrary target.
    let metadata = std::fs::symlink_metadata(path)
        .map_err(|source| SaltKeyError::Read { path: path.display().to_string(), source })?;
    if metadata.file_type().is_symlink() {
        return Err(SaltKeyError::Permissions {
            path: path.display().to_string(),
            reason: "refusing to read a symlink/reparse point".to_string(),
        });
    }
    harden_permissions(path)?;
    let text = read_text(path)?;
    if parse_encrypted(&text)?.is_some() {
        let pass = passphrase.ok_or(SaltKeyError::Locked)?;
        let key = decrypt_master_key(&text, pass)?;
        return Ok(LoadedSaltKey { key, created: false, migrated_legacy_plaintext: false });
    }
    if let Some(key) = parse_plaintext_hex(&text) {
        let pass = passphrase.ok_or_else(|| {
            SaltKeyError::Malformed(format!(
                "{} is a legacy plaintext key file; set {PASSPHRASE_ENV} (or \
                 {PASSPHRASE_FILE_ENV}) to migrate it to encrypted form (same key material, \
                 addresses unchanged)",
                path.display()
            ))
        })?;
        if pass.chars().count() < 16 {
            return Err(SaltKeyError::Encrypt(
                "salt master key passphrase must be at least 16 characters".to_string(),
            ));
        }
        let contents = encrypt_master_key(&key, pass)?;
        write_key_file(path, &contents, KeyFileWriteMode::Replace)?;
        return Ok(LoadedSaltKey { key, created: false, migrated_legacy_plaintext: true });
    }
    Err(SaltKeyError::Malformed(path.display().to_string()))
}

fn read_text(path: &Path) -> Result<String, SaltKeyError> {
    // Never follow a symlink/reparse point planted in the key directory: the
    // caller would otherwise decrypt (or migrate) an attacker-chosen file.
    let metadata = std::fs::symlink_metadata(path)
        .map_err(|source| SaltKeyError::Read { path: path.display().to_string(), source })?;
    if metadata.file_type().is_symlink() {
        return Err(SaltKeyError::Permissions {
            path: path.display().to_string(),
            reason: "refusing to read a symlink/reparse point".to_string(),
        });
    }
    const MAX_KEY_FILE_BYTES: u64 = 1024 * 1024;
    if metadata.len() > MAX_KEY_FILE_BYTES {
        return Err(SaltKeyError::Malformed(format!(
            "{} exceeds {MAX_KEY_FILE_BYTES} bytes",
            path.display()
        )));
    }
    std::fs::read_to_string(path)
        .map_err(|source| SaltKeyError::Read { path: path.display().to_string(), source })
}

/// Parse an encrypted key document. `Ok(None)` means "not an encrypted
/// document" (caller decides whether it is a legacy hex file).
fn parse_encrypted(text: &str) -> Result<Option<EncryptedData>, SaltKeyError> {
    let Ok(encrypted) = serde_json::from_str::<EncryptedData>(text.trim()) else {
        return Ok(None);
    };
    if encrypted.version < 2 {
        return Err(SaltKeyError::LegacyEncrypted("salt master key file".to_string()));
    }
    Ok(Some(encrypted))
}

fn parse_plaintext_hex(text: &str) -> Option<[u8; 32]> {
    hex::decode(text.trim()).ok().and_then(|b| b.try_into().ok())
}

fn encrypt_master_key(key: &[u8; 32], passphrase: &str) -> Result<String, SaltKeyError> {
    let encrypted =
        encrypt_data(key, passphrase).map_err(|e| SaltKeyError::Encrypt(e.to_string()))?;
    serde_json::to_string(&encrypted).map_err(|e| SaltKeyError::Encrypt(e.to_string()))
}

fn decrypt_master_key(text: &str, passphrase: &str) -> Result<[u8; 32], SaltKeyError> {
    let encrypted: EncryptedData =
        serde_json::from_str(text.trim()).map_err(|_| SaltKeyError::WrongPassphrase)?;
    let mut bytes =
        decrypt_data(&encrypted, passphrase).map_err(|_| SaltKeyError::WrongPassphrase)?;
    let parsed: Result<[u8; 32], _> = bytes.as_slice().try_into();
    zeroize::Zeroize::zeroize(&mut bytes);
    parsed.map_err(|_| SaltKeyError::WrongLength)
}

/// Whether the key file must be created exclusively or may be replaced.
#[derive(Clone, Copy, PartialEq, Eq)]
enum KeyFileWriteMode {
    /// Publish only if no key file exists (first-start race safety).
    CreateNew,
    /// Replace the existing file (legacy migration: same key material).
    Replace,
}

enum KeyFileWriteOutcome {
    Created,
    AlreadyExists,
}

/// Write the encrypted document atomically with hardened permissions.
///
/// A sibling temp file is written, permissions are restricted, and only
/// then is it published. On failure the temp file is removed and any
/// existing key file is left untouched. In [`KeyFileWriteMode::CreateNew`]
/// the publish step never overwrites a concurrent winner.
fn write_key_file(
    path: &Path,
    contents: &str,
    mode: KeyFileWriteMode,
) -> Result<KeyFileWriteOutcome, SaltKeyError> {
    // Unique per writer: a shared temp path lets one process delete or
    // re-harden a sibling's temp file mid-write.
    static TMP_COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let unique = format!(
        "{}-{}",
        std::process::id(),
        TMP_COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    );
    let tmp = path.with_extension(format!("key.{unique}.tmp"));
    let write_err = |source| SaltKeyError::Write { path: tmp.display().to_string(), source };

    #[cfg(unix)]
    {
        use std::io::Write as _;
        use std::os::unix::fs::OpenOptionsExt as _;
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&tmp)
            .map_err(write_err)?;
        file.write_all(format!("{contents}\n").as_bytes()).map_err(write_err)?;
        file.sync_all().map_err(write_err)?;
    }
    #[cfg(not(unix))]
    {
        use std::io::Write as _;
        // `create_new` refuses an existing path, including a pre-planted
        // symlink, instead of following it like `fs::write` would.
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp)
            .map_err(write_err)?;
        file.write_all(format!("{contents}\n").as_bytes()).map_err(write_err)?;
        file.sync_all().map_err(write_err)?;
    }

    if let Err(err) = harden_permissions(&tmp) {
        let _ = std::fs::remove_file(&tmp);
        return Err(err);
    }

    if mode == KeyFileWriteMode::Replace {
        std::fs::rename(&tmp, path).map_err(|source| {
            let _ = std::fs::remove_file(&tmp);
            SaltKeyError::Write { path: path.display().to_string(), source }
        })?;
        return Ok(KeyFileWriteOutcome::Created);
    }

    // Create-if-absent publish: a hard link appears atomically and fails
    // when the target already exists (rename would silently overwrite).
    match std::fs::hard_link(&tmp, path) {
        Ok(()) => {
            let _ = std::fs::remove_file(&tmp);
            Ok(KeyFileWriteOutcome::Created)
        }
        Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {
            let _ = std::fs::remove_file(&tmp);
            Ok(KeyFileWriteOutcome::AlreadyExists)
        }
        Err(_) => {
            // Filesystem without hard links: exclusive create + copy.
            let mut target = match std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(path)
            {
                Ok(file) => file,
                Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {
                    let _ = std::fs::remove_file(&tmp);
                    return Ok(KeyFileWriteOutcome::AlreadyExists);
                }
                Err(source) => {
                    let _ = std::fs::remove_file(&tmp);
                    return Err(SaltKeyError::Write { path: path.display().to_string(), source });
                }
            };
            let copy_err =
                |source| SaltKeyError::Write { path: path.display().to_string(), source };
            let copied = (|| -> Result<(), SaltKeyError> {
                let mut source_file = std::fs::File::open(&tmp).map_err(copy_err)?;
                std::io::copy(&mut source_file, &mut target).map_err(copy_err)?;
                target.sync_all().map_err(copy_err)?;
                Ok(())
            })();
            if let Err(error) = copied {
                drop(target);
                // Do not leave a truncated key at the canonical path.
                let _ = std::fs::remove_file(path);
                let _ = std::fs::remove_file(&tmp);
                return Err(error);
            }
            drop(target);
            let _ = std::fs::remove_file(&tmp);
            harden_permissions(path)?;
            Ok(KeyFileWriteOutcome::Created)
        }
    }
}

/// Restrict the key directory to the owning user.
#[cfg(unix)]
fn harden_directory(path: &Path) -> Result<(), SaltKeyError> {
    use std::os::unix::fs::PermissionsExt as _;
    let metadata = std::fs::symlink_metadata(path).map_err(|source| SaltKeyError::Permissions {
        path: path.display().to_string(),
        reason: source.to_string(),
    })?;
    if metadata.file_type().is_symlink() {
        return Err(SaltKeyError::Permissions {
            path: path.display().to_string(),
            reason: "refusing to chmod a symlink/reparse point".to_string(),
        });
    }
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700)).map_err(|source| {
        SaltKeyError::Permissions { path: path.display().to_string(), reason: source.to_string() }
    })
}

#[cfg(windows)]
fn harden_directory(path: &Path) -> Result<(), SaltKeyError> {
    let metadata = std::fs::symlink_metadata(path).map_err(|source| SaltKeyError::Permissions {
        path: path.display().to_string(),
        reason: source.to_string(),
    })?;
    if metadata.file_type().is_symlink() {
        return Err(SaltKeyError::Permissions {
            path: path.display().to_string(),
            reason: "refusing to chmod a symlink/reparse point".to_string(),
        });
    }
    let user = current_windows_user()?;
    let output = std::process::Command::new("icacls")
        .arg(path)
        .args(["/inheritance:r", "/grant:r"])
        .arg(format!("{user}:(OI)(CI)F"))
        .output()
        .map_err(|source| SaltKeyError::Permissions {
            path: path.display().to_string(),
            reason: format!("cannot run icacls: {source}"),
        })?;
    if !output.status.success() {
        return Err(SaltKeyError::Permissions {
            path: path.display().to_string(),
            reason: String::from_utf8_lossy(&output.stderr).trim().to_string(),
        });
    }
    Ok(())
}

#[cfg(not(any(unix, windows)))]
fn harden_directory(_path: &Path) -> Result<(), SaltKeyError> {
    Err(SaltKeyError::Permissions {
        path: "-".to_string(),
        reason: "unsupported platform: cannot restrict key directory permissions".to_string(),
    })
}

/// Restrict the key file to the owning user.
///
/// Unix: created with mode 0600 already; re-assert it for migrated files.
/// Windows: remove inherited ACEs and grant only the current user, via
/// the OS `icacls` utility. Failure is fatal (fail-closed) — an
/// unrestricted key file must never be published.
#[cfg(unix)]
fn harden_permissions(path: &Path) -> Result<(), SaltKeyError> {
    use std::os::unix::fs::PermissionsExt as _;
    let metadata = std::fs::symlink_metadata(path).map_err(|source| SaltKeyError::Permissions {
        path: path.display().to_string(),
        reason: source.to_string(),
    })?;
    if metadata.file_type().is_symlink() {
        return Err(SaltKeyError::Permissions {
            path: path.display().to_string(),
            reason: "refusing to chmod a symlink/reparse point".to_string(),
        });
    }
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600)).map_err(|source| {
        SaltKeyError::Permissions { path: path.display().to_string(), reason: source.to_string() }
    })
}

#[cfg(windows)]
fn harden_permissions(path: &Path) -> Result<(), SaltKeyError> {
    let metadata = std::fs::symlink_metadata(path).map_err(|source| SaltKeyError::Permissions {
        path: path.display().to_string(),
        reason: source.to_string(),
    })?;
    if metadata.file_type().is_symlink() {
        return Err(SaltKeyError::Permissions {
            path: path.display().to_string(),
            reason: "refusing to chmod a symlink/reparse point".to_string(),
        });
    }
    let user = current_windows_user()?;
    let output = std::process::Command::new("icacls")
        .arg(path)
        .args(["/inheritance:r", "/grant:r"])
        .arg(format!("{user}:F"))
        .output()
        .map_err(|source| SaltKeyError::Permissions {
            path: path.display().to_string(),
            reason: format!("cannot run icacls: {source}"),
        })?;
    if !output.status.success() {
        return Err(SaltKeyError::Permissions {
            path: path.display().to_string(),
            reason: String::from_utf8_lossy(&output.stderr).trim().to_string(),
        });
    }
    Ok(())
}

#[cfg(windows)]
fn current_windows_user() -> Result<String, SaltKeyError> {
    // Derived from the process token SID, not USERNAME/USERDOMAIN: an
    // environment override must not redirect the key file ACL.
    kanari_crypto::keystore::current_windows_account_name()
        .map_err(|reason| SaltKeyError::Permissions { path: "-".to_string(), reason })
}

#[cfg(not(any(unix, windows)))]
fn harden_permissions(_path: &Path) -> Result<(), SaltKeyError> {
    Err(SaltKeyError::Permissions {
        path: "-".to_string(),
        reason: "unsupported platform: cannot restrict key file permissions".to_string(),
    })
}

#[cfg(test)]
#[path = "../tests/unit/salt_key_tests.rs"]
mod tests;
