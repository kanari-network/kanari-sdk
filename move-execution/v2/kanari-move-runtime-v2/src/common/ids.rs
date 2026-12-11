// Copyright (c) KanariNetwork, Inc.
// SPDX-License-Identifier: Apache-2.0

//! Shared identifier utilities for object and module IDs.
//!
//! The canonical object-id spelling is defined exactly once in the SDK —
//! [`kanari_types::object::canonical_object_id`] (full 64-hex lowercase).
//! This module only delegates to it. There are no alternate spellings and no
//! lookup variants: an id that does not canonicalize never names an object.

use anyhow::Context;
use kanari_types::genesis::GenesisModule;
use kanari_types::object as object_ids;
use move_core_types::account_address::AccountAddress;
use sha3::Digest;

/// Deterministic address of a host-created genesis sub-object.
///
/// blake3 of the domain seed, extended with the genesis ordinal through
/// SHA3-256. The system clock and the deny-list `Bag` sub-object are
/// derived this way, so distinct domain seeds cannot collide and the ids
/// stay reproducible on every node. Single implementation: genesis
/// creation and late derivation (e.g. the system clock lookup) must never
/// drift apart.
pub fn derive_genesis_object_id(domain_seed: &[u8]) -> anyhow::Result<AccountAddress> {
    let mut hasher = sha3::Sha3_256::new();
    hasher.update(kanari_types::hash::blake3(domain_seed));
    hasher.update(GenesisModule::INITIAL_ORDINAL.to_le_bytes());
    let digest = hasher.finalize();
    AccountAddress::from_bytes(&digest[..AccountAddress::LENGTH])
        .context("failed to derive genesis object id")
}

/// Canonical object id string for an address (full 64-hex).
pub use kanari_types::object::object_id_for_address;

/// Canonicalize an object ID to the full 64-hex form.
/// Returns `None` if the ID is not a valid hex-encoded Move address.
pub fn canonical_object_id(id: &str) -> Option<String> {
    object_ids::canonical_object_id(id)
}

/// Canonicalize an object id, asserting the input is a valid address.
///
/// Only for call sites where the id is valid by construction (storage keys,
/// derived ids, RPC-validated payloads). Invalid input is a programmer error.
pub fn canonical_object_id_invariant(id: &str) -> String {
    kanari_types::error::KanariUnwrapExt::invariant(
        object_ids::canonical_object_id(id),
        "object id must be a valid hex address",
    )
}
