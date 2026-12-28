// Copyright (c) KanariNetwork, Inc.
// SPDX-License-Identifier: Apache-2.0

use kanari_crypto::hd_wallet::{HdError, derive_multiple_addresses};
use kanari_crypto::keys::CurveType;
use std::env;

fn main() -> Result<(), HdError> {
    // Never embed a seed phrase in the binary, even a well-known test vector:
    // it teaches users to run the example with a public mnemonic. Read it from
    // the environment instead.
    let mnemonic = env::var("KANARI_WALLET_EXAMPLE_MNEMONIC").unwrap_or_else(|_| {
        eprintln!("KANARI_WALLET_EXAMPLE_MNEMONIC is required (a BIP39 seed phrase)");
        std::process::exit(2);
    });
    let password = env::var("KANARI_WALLET_EXAMPLE_PASSWORD").unwrap_or_default();

    // BIP44 derivation path template: m/44'/637'/0'/0/{index}
    // 637 is the assumed coin type for Kanari
    let path_template = "m/44'/637'/0'/0/{index}";

    // Using P256 (secp256r1) curve
    let curve = CurveType::P256;

    // Number of wallets to generate
    let count = 10;
    let show_secrets = env::var("KANARI_WALLET_EXAMPLE_SHOW_SECRETS")
        .map(|value| value == "1" || value.eq_ignore_ascii_case("true"))
        .unwrap_or(false);

    eprintln!("--- HD Wallet Generation System ---");
    // The mnemonic is never echoed, even when secrets are requested.
    eprintln!("Seed Phrase: <redacted>");
    eprintln!("Derivation Path Template: {}", path_template);
    eprintln!("Curve Type: {:?}", curve);
    eprintln!("--------------------------------------------------");

    // Generate multiple KeyPairs from the template
    let keypairs = derive_multiple_addresses(&mnemonic, &password, path_template, curve, count)?;

    for (i, kp) in keypairs.iter().enumerate() {
        eprintln!("Wallet #{}:", i + 1);
        eprintln!("  1. Address: {}", kp.address);
        if show_secrets {
            // Securely export the Private Key (data will be zeroized after use)
            let private_key = kp.export_private_key_secure();
            eprintln!("  2. Private Key (PK): {}", *private_key);
        } else {
            eprintln!("  2. Private Key (PK): <redacted>");
        }
        eprintln!("--------------------------------------------------");
    }

    Ok(())
}
