// Copyright (c) KanariNetwork, Inc.
// SPDX-License-Identifier: Apache-2.0

/// BN254 Groth16 proof verification.
///
/// `verify_groth16_proof` is the single Move entry point for Groth16
/// verification: length guards abort `E_INVALID_PROOF` before any
/// pairing work, then the native checks the serialized proof against
/// the serialized verifying key and public inputs. Callers that need a
/// trust root must pin the VK themselves (see
/// `kanari_system::zklogin::verify_pinned_proof`, which delegates here
/// after its pin check): an unpinned verifier accepts proofs from any
/// setup, including locally generated toxic-waste ones.
module kanari_system::groth16 {

    use std::vector;

    /// Verifying key or proof malformed (length guards here or in the native).
    const E_INVALID_PROOF: u64 = 1;

    const MAX_VK_BYTES: u64 = 32768;
    const MAX_PROOF_BYTES: u64 = 1024;
    /// 64 public inputs x 32-byte big-endian field elements.
    const MAX_INPUTS_BYTES: u64 = 2048;

    /// Returns the maximum verifying-key size accepted here.
    public fun max_vk_bytes(): u64 {
        MAX_VK_BYTES
    }

    /// Returns the maximum serialized proof size accepted here.
    public fun max_proof_bytes(): u64 {
        MAX_PROOF_BYTES
    }

    /// Returns the maximum public-inputs size accepted here.
    public fun max_inputs_bytes(): u64 {
        MAX_INPUTS_BYTES
    }

    /// Verify a BN254 Groth16 proof (non-aborting on well-formed input:
    /// `false` for a well-formed but unsatisfying proof; aborts
    /// `E_INVALID_PROOF` on empty/oversized key, inputs, or proof).
    ///
    /// Argument order is (vk, inputs, proof): the native pops `proof`,
    /// then `inputs`, then `vk` off the call stack, so the first
    /// declared parameter binds to the verifying key.
    public fun verify_groth16_proof(
        vk_bytes: &vector<u8>,
        public_inputs_bytes: &vector<u8>,
        proof_bytes: &vector<u8>
    ): bool {
        assert!(
            vector::length(vk_bytes) > 0 && vector::length(vk_bytes) <= MAX_VK_BYTES,
            E_INVALID_PROOF
        );
        assert!(
            vector::length(proof_bytes) > 0 && vector::length(proof_bytes) <= MAX_PROOF_BYTES,
            E_INVALID_PROOF
        );
        assert!(
            vector::length(public_inputs_bytes) > 0
                && vector::length(public_inputs_bytes) <= MAX_INPUTS_BYTES,
            E_INVALID_PROOF
        );
        native_verify_groth16_proof(vk_bytes, public_inputs_bytes, proof_bytes)
    }

    native fun native_verify_groth16_proof(
        vk_bytes: &vector<u8>,
        public_inputs_bytes: &vector<u8>,
        proof_bytes: &vector<u8>
    ): bool;

    #[test]
    fun test_constants() {
        assert!(max_vk_bytes() == 32768, 0);
        assert!(max_proof_bytes() == 1024, 1);
        assert!(max_inputs_bytes() == 2048, 2);
    }

    #[test]
    #[expected_failure(abort_code = E_INVALID_PROOF)]
    fun test_rejects_empty_vk() {
        verify_groth16_proof(&x"", &x"00", &x"00");
    }

    #[test]
    #[expected_failure(abort_code = E_INVALID_PROOF)]
    fun test_rejects_empty_proof() {
        verify_groth16_proof(&x"00", &x"00", &x"");
    }

    #[test]
    #[expected_failure(abort_code = E_INVALID_PROOF)]
    fun test_rejects_empty_inputs() {
        verify_groth16_proof(&x"00", &x"", &x"00");
    }

    #[test]
    #[expected_failure(abort_code = E_INVALID_PROOF)]
    fun test_rejects_malformed_input() {
        // Well-formed lengths, garbage contents: deserialization fails in
        // the native and aborts — never a false positive.
        verify_groth16_proof(&x"00", &x"00", &x"00");
    }

}
