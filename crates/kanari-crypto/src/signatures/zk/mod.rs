// Copyright (c) KanariNetwork, Inc.
// SPDX-License-Identifier: Apache-2.0

//! zkLogin (Google OIDC bound to an ephemeral hybrid key): JWT claims +
//! address derivation (`zklogin`), the canonical transaction authenticator
//! and admission policy (`zk_authenticator`), and the Groth16
//! session-binding circuit (`zklogin_circuit`). Generic Groth16 plumbing
//! stays in [`crate::signatures::groth16`].

pub mod salt_service;
#[cfg(test)]
#[path = "../../../tests/unit/zk_test_fixtures.rs"]
pub(crate) mod test_fixtures;
pub mod zk_authenticator;
pub mod zklogin;
pub mod zklogin_circuit;
