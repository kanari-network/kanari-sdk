// Copyright (c) KanariNetwork, Inc.
// SPDX-License-Identifier: Apache-2.0

//! `kanari zklogin salt-key` — verify an encrypted salt master key file
//! (typically an offline backup) and print its public fingerprint.
//!
//! Read-only by construction: it never creates, migrates, or rewrites
//! the key file. Operators store the fingerprint with the backup so a
//! restore drill can prove the restored file holds the same key that
//! the network's zkLogin addresses were derived from — without ever
//! exposing the key itself.

use anyhow::{Context, Result};
use clap::Parser;
use shared_crypto::salt_key;

#[derive(Parser, Debug)]
pub struct SaltKey {
    /// Key file to verify (default: `<chain data dir>/../kanari-zklogin-salt/salt-master.key`).
    #[arg(long)]
    pub path: Option<String>,
}

impl SaltKey {
    pub fn execute(&self) -> Result<()> {
        let path = match &self.path {
            Some(path) => std::path::PathBuf::from(path),
            None => salt_key::default_key_path().context(
                "cannot determine the default salt key path (set --path or KANARI_STATE_DB)",
            )?,
        };
        eprintln!("key file:   {}", path.display());
        if !path.exists() {
            anyhow::bail!("salt master key file does not exist: {}", path.display());
        }

        // Passphrase: inline env or secret file, exactly one source.
        let passphrase = salt_key::resolve_passphrase().context(
            "no salt key passphrase configured (set KANARI_ZKLOGIN_SALT_PASSPHRASE or \
             KANARI_ZKLOGIN_SALT_PASSPHRASE_FILE)",
        )?;
        let passphrase = passphrase.context(
            "no salt key passphrase configured (set KANARI_ZKLOGIN_SALT_PASSPHRASE or \
             KANARI_ZKLOGIN_SALT_PASSPHRASE_FILE)",
        )?;

        let key = salt_key::verify_file(&path, passphrase.as_str())
            .context("salt master key verification failed")?;
        eprintln!("status:     unlocked (encrypted at rest)");
        eprintln!("fingerprint: {}", salt_key::key_fingerprint(&key));
        eprintln!(
            "note:       compare the fingerprint with the one recorded when the key was created; \
             a match proves this backup unlocks the same zkLogin addresses. Never share the key \
             or its passphrase."
        );
        Ok(())
    }
}
