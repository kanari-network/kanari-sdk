// Copyright (c) KanariNetwork, Inc.
// SPDX-License-Identifier: Apache-2.0

//! Unified BIP39 seed derivation for every key family.
//!
//! Classical, post-quantum, and hybrid keys all derive domain-separated
//! sub-seeds with SHAKE256 (a NIST-approved XOF). Raw BIP39 seed material and
//! legacy BIP32 scalars are never reused as private keys:
//!
//! ```text
//! sub_seed = SHAKE256("Kanari-Mnemonic-v2" || 0x00 || label || 0x00 || bip39_seed)
//! ```
//!
//! `label` is the canonical curve/algorithm name. Hybrid classical halves use
//! the same label as standalone classical keys, while hybrid PQC halves use a
//! distinct `/PQC` label. There is no v1 derivation domain left in production.
//! Any future construction change must bump the domain string so old and new
//! derivations can never collide.

use zeroize::Zeroizing;

use crate::hashs::hash_data_shake256_custom_chunks;

/// Single domain separator for all mnemonic-to-key derivations.
///
/// Bump to `-v3` if the derivation construction ever changes.
pub(super) const MNEMONIC_DOMAIN: &str = "Kanari-Mnemonic-v2";

/// Derive `out_len` bytes from a BIP39 seed under an explicit domain/label.
fn derive_domain_seed(bip39_seed: &[u8], label: &str, out_len: usize) -> Zeroizing<Vec<u8>> {
    let out = hash_data_shake256_custom_chunks(
        &[MNEMONIC_DOMAIN.as_bytes(), &[0u8], label.as_bytes(), &[0u8], bip39_seed],
        out_len,
    );
    Zeroizing::new(out)
}

/// Derive deterministic seed material for any curve/algorithm.
pub(super) fn derive_mnemonic_seed(
    bip39_seed: &[u8],
    label: &str,
    out_len: usize,
) -> Zeroizing<Vec<u8>> {
    derive_domain_seed(bip39_seed, label, out_len)
}

/// Derive a 32-byte classical curve seed, domain-separated per curve.
///
/// `label` is the canonical curve name (`K256`, `P256`, `Ed25519`), also used
/// for the classical half of hybrid keys so those match standalone keys.
pub(super) fn derive_classical_seed(bip39_seed: &[u8], label: &str) -> Zeroizing<Vec<u8>> {
    derive_domain_seed(bip39_seed, label, 32)
}
