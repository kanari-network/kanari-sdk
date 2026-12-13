// Copyright (c) KanariNetwork, Inc.
// SPDX-License-Identifier: Apache-2.0

//! Frozen genesis publish allowlists.

/// Frozen genesis publish allowlists (module names per package).
///
/// Genesis canonical state is built from exactly these modules — the
/// set that produced the pinned genesis root. New framework modules
/// are deliberately NOT added here: they load into the VM at startup
/// like every framework upgrade and their objects are created lazily
/// post-genesis, so Move code changes never move the genesis root or
/// orphan existing databases. Adding a name here is a genesis-rebuild
/// decision: regenerate manifests and reset every DB on the network.
pub(super) const GENESIS_STDLIB_MODULES: &[&str] = &[
    "address",
    "ascii",
    "bcs",
    "bit_vector",
    "error",
    "fixed_point32",
    "hash",
    "option",
    "signer",
    "string",
    "type_name",
    "vector",
];

pub(super) const GENESIS_SYSTEM_MODULES: &[&str] = &[
    "address",
    "authenticator_state",
    "bag",
    "balance",
    "base64",
    "bcs",
    "clock",
    "coin",
    "collection",
    "deny_list",
    "dilithium2",
    "dilithium3",
    "dilithium5",
    "display",
    "dynamic_field",
    "dynamic_object_field",
    "ecdsa_k1",
    "ecdsa_r1",
    "ed25519",
    "ed25519_dilithium3",
    "event",
    "falcon1024",
    "falcon512",
    "gas_market",
    "groth16",
    "hex",
    "k256_dilithium3",
    "kanari",
    "kiosk",
    "kiosk_rule",
    "krc_1155",
    "krc_20",
    "krc_721",
    "linked_table",
    "math",
    "multisig",
    "object",
    "package",
    "pay",
    "royalty_rule",
    "rs256",
    "signature_multisig",
    "sphincs_plus_sha256_robust",
    "table",
    "transfer",
    "transfer_policy",
    "tx_context",
    "types",
    "url",
    "usd",
    "vec_map",
    "vec_set",
    "zklogin",
];

pub(super) const GENESIS_GOVERNANCE_MODULES: &[&str] = &["governance"];
