// Copyright (c) KanariNetwork, Inc.
// SPDX-License-Identifier: Apache-2.0
module kanari_system::ecdsa_r1 {

    use std::vector;

    /// Compressed public key length for P-256
    const ECDSA_R1_COMPRESSED_PUBKEY_LENGTH: u64 = 33;

    /// Typical maximum DER length for a P-256 signature (r and s are 32 bytes each).
    const ECDSA_R1_DER_SIGNATURE_MAX_LENGTH: u64 = 72;

    // Error codes
    const ErrorInvalidSignature: u64 = 1;
    const ErrorInvalidPubKey: u64 = 2;

    // Hash type
    const HASH_TYPE_SHA256: u8 = 1;

    /// Verifies a DER-encoded ECDSA signature over secp256r1 (P-256).
    /// The message follows Kanari's wallet scheme in `kanari_crypto`:
    /// `SHA3-256(msg)` is signed/verified directly via ECDSA `PrehashVerifier`
    /// (no extra SHA-256), with low-S normalization. The Keccak selector is
    /// rejected.
    public fun verify(
        signature: &vector<u8>,
        public_key: &vector<u8>,
        msg: &vector<u8>
    ): bool {
        assert!(vector::length(signature) > 0, ErrorInvalidSignature);
        assert!(
            vector::length(public_key) == ECDSA_R1_COMPRESSED_PUBKEY_LENGTH,
            ErrorInvalidPubKey
        );
        native_verify(signature, public_key, msg, HASH_TYPE_SHA256)
    }

    native fun native_verify(
        signature: &vector<u8>,
        public_key: &vector<u8>,
        msg: &vector<u8>,
        hash_type: u8
    ): bool;

    /// Returns the public key length for P-256 ECDSA.
    public fun public_key_length(): u64 {
        ECDSA_R1_COMPRESSED_PUBKEY_LENGTH
    }

    /// Legacy accessor: reports the typical maximum DER signature length.
    public fun raw_signature_length(): u64 {
        ECDSA_R1_DER_SIGNATURE_MAX_LENGTH
    }

    #[test]
    fun test_verify_success() {
        // Test case with valid signature
        let msg = b"hello world";
        // This is a valid P-256 public key
        let pubkey = x"033ad3861a95621392516bb593ef05583ed2e5866f5cb6260a3017237fd89b90af";
        // This is a valid P-256 signature for the message
        let sig = x"30450221008c45bc9433f97501461e41686b2288a7524b23c687608bc5e194c65fe026986602204faab682ceb0faedbb9d7f9ba95fe2307557288bcc2372b18c7347572e3babee";
        let result = verify(&sig, &pubkey, &msg);
        assert!(result, 0);
    }

    #[test]
    #[expected_failure(location = Self, abort_code = ErrorInvalidSignature)]
    fun test_verify_fails_empty_sig() {
        // Empty signatures are rejected before verification.
        let msg = b"hello world";
        let pubkey = x"033ad3861a95621392516bb593ef05583ed2e5866f5cb6260a3017237fd89b90af";
        let sig = x"";
        verify(&sig, &pubkey, &msg);
    }

    #[test]
    fun test_verify_malformed_signature_returns_false() {
        // Malformed DER signatures are verification failures, not aborts.
        let msg = b"hello world";
        let pubkey = x"033ad3861a95621392516bb593ef05583ed2e5866f5cb6260a3017237fd89b90af";
        let sig = x"0000";
        assert!(!verify(&sig, &pubkey, &msg), 0);
    }

    #[test]
    #[expected_failure(location = Self, abort_code = ErrorInvalidPubKey)]
    fun test_verify_fails_invalid_pubkey() {
        // Test case with invalid public key length
        let msg = b"hello world";
        let pubkey = x"0000"; // Invalid length
        let sig = x"30450221008c45bc9433f97501461e41686b2288a7524b23c687608bc5e194c65fe026986602204faab682ceb0faedbb9d7f9ba95fe2307557288bcc2372b18c7347572e3babee";
        verify(&sig, &pubkey, &msg);
    }

    #[test]
    fun test_verify_with_different_message() {
        // Test case with different message
        let msg = b"different message";
        let pubkey = x"033ad3861a95621392516bb593ef05583ed2e5866f5cb6260a3017237fd89b90af";
        let sig = x"30450221008c45bc9433f97501461e41686b2288a7524b23c687608bc5e194c65fe026986602204faab682ceb0faedbb9d7f9ba95fe2307557288bcc2372b18c7347572e3babee";
        let result = verify(&sig, &pubkey, &msg);
        assert!(!result, 0);
    }

    #[test]
    fun test_verify_with_empty_message() {
        // Test case with empty message
        let msg = b"";
        let pubkey = x"033ad3861a95621392516bb593ef05583ed2e5866f5cb6260a3017237fd89b90af";
        let sig = x"30450221008c45bc9433f97501461e41686b2288a7524b23c687608bc5e194c65fe026986602204faab682ceb0faedbb9d7f9ba95fe2307557288bcc2372b18c7347572e3babee";
        let result = verify(&sig, &pubkey, &msg);
        assert!(!result, 0);
    }

    #[test]
    fun test_verify_with_long_message() {
        // Test case with a longer message
        let msg = x"000102030405060708090a0b0c0d0e0f101112131415161718191a1b1c1d1e1f202122232425262728292a2b2c2d2e2f303132333435363738393a3b3c3d3e3f";
        let pubkey = x"033ad3861a95621392516bb593ef05583ed2e5866f5cb6260a3017237fd89b90af";
        let sig = x"30450221008c45bc9433f97501461e41686b2288a7524b23c687608bc5e194c65fe026986602204faab682ceb0faedbb9d7f9ba95fe2307557288bcc2372b18c7347572e3babee";
        let result = verify(&sig, &pubkey, &msg);
        assert!(!result, 0);
    }

}
