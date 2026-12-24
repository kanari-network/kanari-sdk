// Copyright (c) KanariNetwork, Inc.
// SPDX-License-Identifier: Apache-2.0

use crate::command::common::{read_secret_arg, read_secret_opt};
use anyhow::{Context, Result};
use clap::Parser;
use kanari_crypto::hd_wallet::derive_keypair_from_path;
use kanari_crypto::keys::{CurveType, ImportedWallet};
use kanari_crypto::wallet::save_wallet;
use kanari_types::error::KanariUnwrapExt;
use move_core_types::account_address::AccountAddress;
use std::str::FromStr;

#[derive(Parser, Debug)]
pub struct AddWallet {
    /// Import using a raw private key (hex with or without kanari prefix; use '-' for stdin)
    #[arg(long)]
    pub private_key: Option<String>,
    /// Import using a BIP39 seed phrase (use '-' for stdin)
    #[arg(long)]
    pub seed: Option<String>,
    /// Password for wallet encryption (use '-' for stdin; literal argv is rejected)
    #[arg(short, long)]
    pub password: Option<String>,
    /// Curve type (ed25519, k256, p256, ed25519+dilithium3, k256+dilithium3,
    /// dilithium2, dilithium3, dilithium5, fndsa512, fndsa1024,
    /// sphincs-plus-sha256-robust)
    #[arg(short, long, default_value = "ed25519")]
    pub curve: String,
    /// BIP44-shaped path label (default: m/44'/637'/0'/0/0)
    #[arg(long, default_value = "m/44'/637'/0'/0/0")]
    pub path: String,
    /// Print the private key and seed phrase (dangerous: terminal history/logs)
    #[arg(long, default_value_t = false)]
    pub show_secrets: bool,
}

impl AddWallet {
    pub fn execute(&self) -> Result<()> {
        let password = read_secret_opt(
            self.password.clone(),
            "password",
            "KANARI_WALLET_PASSWORD",
            "Wallet password: ",
        )?;
        let curve_type = match self.curve.to_lowercase().as_str() {
            "ed25519" => CurveType::Ed25519,
            "k256" | "secp256k1" => CurveType::K256,
            "p256" | "secp256r1" => CurveType::P256,
            "ed25519+dilithium3" | "ed25519_dilithium3" => CurveType::Ed25519Dilithium3,
            "k256+dilithium3" | "k256_dilithium3" => CurveType::K256Dilithium3,
            "dilithium2" => CurveType::Dilithium2,
            "dilithium3" => CurveType::Dilithium3,
            "dilithium5" => CurveType::Dilithium5,
            "falcon512" | "fndsa512" | "fn-dsa-512" => CurveType::FnDsa512,
            "falcon1024" | "fndsa1024" | "fn-dsa-1024" => CurveType::FnDsa1024,
            "sphincs-plus-sha256-robust" => CurveType::SphincsPlusSha256Robust,
            other => {
                eprintln!("Unknown curve '{}', falling back to Ed25519", other);
                CurveType::Ed25519
            }
        };

        if self.private_key.is_none() && self.seed.is_none() {
            return Err(anyhow::anyhow!(
                "Please provide either --private-key or --seed to import a wallet"
            ));
        }

        if let Some(pk) = &self.private_key {
            let pk = read_secret_arg(pk, "private key")?;
            let imported: ImportedWallet =
                kanari_crypto::keys::import_from_private_key(&pk, curve_type)
                    .require("Import from private key failed")?;

            let address =
                AccountAddress::from_str(&imported.address).context("Generated invalid address")?;

            save_wallet(&address, &imported.private_key, "", None, &password, curve_type)
                .context("Failed to save imported private-key wallet")?;

            eprintln!("Imported wallet from private key: {}", imported.address);
            if self.show_secrets {
                eprintln!("Private Key: {}", *imported.private_key);
            }
            eprintln!("Curve Type: {:?}", curve_type);
        } else if let Some(seed_phrase) = &self.seed {
            let seed_phrase = read_secret_arg(seed_phrase, "seed phrase")?;
            // BIP39 seed import works for all curves (classical, PQC, hybrid).
            let kp = derive_keypair_from_path(&seed_phrase, "", &self.path, curve_type)
                .require("Import from seed phrase failed")?;

            let address_str = kp.address.clone();
            let zk = kp.export_private_key_secure();
            let privk = zk.to_string();

            let address =
                AccountAddress::from_str(&address_str).context("Generated invalid address")?;

            save_wallet(&address, &privk, &seed_phrase, Some(&self.path), &password, curve_type)
                .context("Failed to save imported seed wallet")?;

            eprintln!("Imported wallet from seed phrase: {}", address_str);
            if self.show_secrets {
                eprintln!("Private Key: {}", privk);
                eprintln!("Seed Phrase: {}", seed_phrase);
            }
            eprintln!("Derivation Path: {}", self.path);
            eprintln!("Curve Type: {:?}", curve_type);
        }

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn show_secrets_is_opt_in() {
        let default = AddWallet::try_parse_from(["add", "--password", "pw"]).unwrap();
        assert!(!default.show_secrets);
        let explicit =
            AddWallet::try_parse_from(["add", "--password", "pw", "--show-secrets"]).unwrap();
        assert!(explicit.show_secrets);
    }
}
