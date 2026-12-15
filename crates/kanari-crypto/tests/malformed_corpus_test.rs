// Copyright (c) KanariNetwork, Inc.
// SPDX-License-Identifier: Apache-2.0

//! Deterministic malformed-input corpus regression tests.
//!
//! The same classes of input are fuzzed continuously by the
//! `malformed-parsers` cargo-fuzz target (nightly CI). These fixtures pin
//! the fail-closed behavior in the normal test suite so regressions are
//! caught on every PR: parsers/verifiers must return Err, never panic
//! and never accept.

use kanari_crypto::encryption::{EncryptedData, decrypt_data};
use laza_crypto::signatures::groth16::public_inputs_from_be_bytes;
use laza_crypto::signatures::zklogin::{JwksDocument, decode_jwt_claims};
use std::path::PathBuf;

fn fixture(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/malformed").join(name)
}

#[test]
fn corpus_bad_jwt_is_rejected() {
    let text = std::fs::read_to_string(fixture("bad_jwt.txt")).unwrap();
    assert!(decode_jwt_claims(text.trim()).is_err());
}

#[test]
fn corpus_bad_jwks_is_rejected() {
    let text = std::fs::read_to_string(fixture("bad_jwks.json")).unwrap();
    assert!(serde_json::from_str::<JwksDocument>(&text).is_err());
}

#[test]
fn corpus_bad_encrypted_payload_is_rejected() {
    let text = std::fs::read_to_string(fixture("bad_encrypted.json")).unwrap();
    let encrypted: EncryptedData = serde_json::from_str(&text).unwrap();
    assert!(encrypted.get_ciphertext().is_err());
    assert!(encrypted.get_nonce().is_err());
    assert!(decrypt_data(&encrypted, "StrongPassw0rd!").is_err());
}

#[test]
fn corpus_wrong_length_proof_inputs_are_rejected() {
    assert!(public_inputs_from_be_bytes(&[0u8; 63]).is_err());
    assert!(public_inputs_from_be_bytes(&[0u8; 65 * 32 + 1]).is_err());
}
