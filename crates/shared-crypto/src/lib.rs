// Copyright (c) KanariNetwork, Inc.
// SPDX-License-Identifier: Apache-2.0

//! Shared crypto services used by the node, RPC server, and CLI.
//!
//! This crate owns the operator-facing zkLogin salt machinery:
//!
//! - [`salt_service`]: the stateless derived-salt service
//!   (`HMAC-SHA256(master_key, domain || len||iss || len||aud || len||sub)`)
//!   plus the authenticated salt request type.
//! - [`salt_key`]: load-or-create for the AES-256-GCM + Argon2id encrypted
//!   salt master key file, passphrase resolution, atomic owner-only writes,
//!   and the public key fingerprint used by backup drills.
//!
//! The cryptographic primitives themselves (JWT verification, ephemeral
//! hybrid keys, encryption) live in `kanari-crypto`; this crate is the
//! single authoritative home for the salt trust-root lifecycle so the node,
//! RPC server, and CLI never re-implement it.

pub mod salt_key;
pub mod salt_service;

#[cfg(test)]
#[path = "../tests/unit/zk_test_fixtures.rs"]
pub(crate) mod test_fixtures;
