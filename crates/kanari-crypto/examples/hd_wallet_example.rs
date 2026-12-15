#![allow(clippy::print_stdout)]
// Copyright (c) KanariNetwork, Inc.
// SPDX-License-Identifier: Apache-2.0

// cargo run -p kanari-crypto --example hd_wallet_example
use kanari_crypto::wallet::{Wallet, create_hd_wallet, load_wallet, save_hd_wallet, save_mnemonic};
use laza_crypto::keys::{CurveType, generate_mnemonic};
use std::error::Error;

fn main() -> Result<(), Box<dyn Error>> {
    println!("🔐 Kanari Crypto v2.0 - HD Wallet Example");
    println!("==========================================");
    println!("\nℹ️  Paths are BIP44-shaped labels bound with Kanari-HD-v2 SHAKE256.");
    println!("   No BIP32 scalar derivation; every curve gets independent key material.\n");

    // 1) Generate a mnemonic (for demo only)
    let mnemonic = generate_mnemonic(12)?;
    println!("Generated mnemonic: {}", mnemonic);

    // Example addresses vector (empty initially)
    let addresses: Vec<String> = Vec::new();

    // 2) Save mnemonic into keystore with a strong password
    //    The library enforces a minimum-strength policy, so use mixed case,
    //    digits, and special characters.
    let password_env = std::env::var("KANARI_EXAMPLE_PASSWORD")
        .expect("set KANARI_EXAMPLE_PASSWORD to a demo password for this example");
    let password = password_env.as_str();
    save_mnemonic(&mnemonic, password, addresses)?;
    println!("Saved mnemonic into keystore (encrypted)");

    // 3) Derive an HD child wallet (example: Ethereum-like path)
    let path = "m/44'/60'/0'/0/0";
    let curve = CurveType::K256;

    let child_wallet: Wallet = create_hd_wallet(password, path, curve)?;
    println!("Derived child wallet for path {} -> address {}", path, child_wallet.address);

    // 4) Persist the child wallet into keystore
    save_hd_wallet(&child_wallet, password)?;
    println!("Saved derived child wallet to keystore");

    // 5) Load the wallet back to verify
    let loaded = load_wallet(&child_wallet.address.to_string(), password)?;
    println!("Loaded wallet from keystore: {}", loaded.address);

    println!("\n✅ HD Wallet example completed successfully!");
    println!("\n💡 Note:");
    println!("   - Classical, PQC, and hybrid curves all support path derivation");
    println!("   - One path never reuses scalar material across curves");
    println!("   - Derivation domain: Kanari-HD-v2 (no legacy BIP32/v1 domain)");

    Ok(())
}
