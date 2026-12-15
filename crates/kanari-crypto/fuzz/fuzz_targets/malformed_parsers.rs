// Copyright (c) KanariNetwork, Inc.
// SPDX-License-Identifier: Apache-2.0

#![no_main]
// Disabled on Windows MSVC (requires LLVM/ASAN which is not available).
// Linux CI runs this via cargo-fuzz; deterministic equivalents run
// everywhere as `cargo test -p kanari-crypto --test malformed_corpus_test`.

use kanari_crypto::encryption::EncryptedData;
use kanari_crypto::signatures::groth16::public_inputs_from_be_bytes;
use kanari_crypto::signatures::zklogin::{JwksDocument, decode_jwt_claims};
use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    // Attacker-controlled text encodings: JWT headers/claims, JWKS
    // documents, encrypted-data JSON and audit-log JSON lines all arrive
    // from untrusted sources. Every parser must return Ok/Err, never panic.
    if let Ok(text) = std::str::from_utf8(&data[..data.len().min(8192)]) {
        let _ = decode_jwt_claims(text);
        let _ = serde_json::from_str::<JwksDocument>(text);

        if let Ok(encrypted) = serde_json::from_str::<EncryptedData>(text) {
            let _ = encrypted.get_ciphertext();
            let _ = encrypted.get_nonce();
        }

    }

    // Proof public-input decoding: fixed-size/range checked, never panic.
    let _ = public_inputs_from_be_bytes(&data[..data.len().min(65 * 32)]);
});
