// Copyright (c) KanariNetwork, Inc.
// SPDX-License-Identifier: Apache-2.0

use sha3::{Digest, Sha3_256};

use p256::{
    SecretKey as P256SecretKey,
    ecdsa::{
        Signature as P256Signature, SigningKey, VerifyingKey,
        signature::hazmat::{PrehashSigner, PrehashVerifier},
    },
};

use zeroize::Zeroize;

use crate::{
    SignatureError,
    signatures::{RAW_XY_LEN, SEC1_COMPRESSED_LEN, SEC1_UNCOMPRESSED_LEN, X_ONLY_LEN},
};

/// Verify a signature using P256 (secp256r1).
///
/// **⚠️ Kanari P256 signs the SHA3-256 prehash directly**
///
/// - `prehash = SHA3-256(message)`
/// - `verify_prehash(prehash, signature)` — no second SHA-256 digest
/// - DER, low-S only, P256 rejects the Keccak Move selector
///
/// **`verify_prehash` migration (consensus-breaking when deployed):** older
/// Kanari releases added the curve's SHA-256 digest on top of SHA3 via
/// `Verifier::verify`. Wallets using this crate follow the new prehash path
/// automatically; existing chains need coordinated migration of framework
/// hashes and fixed Move vectors.
pub fn verify_signature_p256(
    address_hex: &str,
    message: &[u8],
    signature: &[u8],
) -> Result<bool, SignatureError> {
    // Parse the signature. Re-encoding must reproduce the exact input: this
    // rejects non-minimal length/INTEGER encodings as well as trailing bytes.
    let raw_signature = signature;
    let signature = P256Signature::from_der(raw_signature)
        .map_err(|_| SignatureError::InvalidFormat("Invalid signature format".to_string()))?;
    if signature.to_der().as_bytes() != raw_signature {
        return Err(SignatureError::InvalidFormat("Non-canonical DER encoding".to_string()));
    }

    if bool::from(p256::elliptic_curve::scalar::IsHigh::is_high(&signature.s())) {
        return Err(SignatureError::InvalidFormat(
            "High S value - malleable signature".to_string(),
        ));
    }

    // ⚠️ KANARI-SPECIFIC: SHA3-256 prehash, signed/verified directly via the
    // ECDSA prehash API (no extra SHA-256 digest).
    let message_hash = Sha3_256::digest(message);

    // Normalize and decode the address hex (may be raw sec1 bytes or X/Y without prefix)
    let raw_key = crate::keys::extract_raw_key(address_hex);
    let decoded_hex = match hex::decode(raw_key) {
        Ok(v) => v,
        Err(_) => {
            return Err(SignatureError::InvalidPublicKey("Invalid address format".to_string()));
        }
    };

    // Accept these input shapes:
    // - 65 bytes: full SEC1 (0x04 || X || Y)
    // - 33 bytes: compressed SEC1 (0x02/0x03 || X)
    // - 64 bytes: raw X||Y (add 0x04)
    //
    // x-only (32-byte) keys are ambiguous (two possible Y parities), so ECDSA
    // rejects them instead of trying both.
    if decoded_hex.len() == X_ONLY_LEN {
        return Err(SignatureError::InvalidPublicKey(
            "x-only ECDSA keys are ambiguous; use SEC1".to_string(),
        ));
    }
    if decoded_hex.len() == SEC1_UNCOMPRESSED_LEN
        && let Ok(verifying_key) = VerifyingKey::from_sec1_bytes(&decoded_hex)
        && verifying_key.verify_prehash(&message_hash, &signature).is_ok()
    {
        return Ok(true);
    }

    // Try compressed SEC1 if present (33 bytes)
    if decoded_hex.len() == SEC1_COMPRESSED_LEN {
        if decoded_hex[0] == 0x02 || decoded_hex[0] == 0x03 {
            if let Ok(verifying_key) = VerifyingKey::from_sec1_bytes(&decoded_hex)
                && verifying_key.verify_prehash(&message_hash, &signature).is_ok()
            {
                return Ok(true);
            }
        } else {
            return Err(SignatureError::InvalidPublicKey("Invalid address format".to_string()));
        }
    }

    // Try raw uncompressed (X||Y) of 64 bytes by adding 0x04 prefix
    if decoded_hex.len() == RAW_XY_LEN {
        let mut public_key_bytes = Vec::with_capacity(65);
        public_key_bytes.push(0x04);
        public_key_bytes.extend_from_slice(&decoded_hex);
        if let Ok(verifying_key) = VerifyingKey::from_sec1_bytes(&public_key_bytes)
            && verifying_key.verify_prehash(&message_hash, &signature).is_ok()
        {
            return Ok(true);
        }
    }

    Ok(false)
}

/// Sign a message using P256 (secp256r1) private key
///
/// **⚠️ IMPORTANT: Kanari-Specific Pre-Hashing (Same as K256)**
///
/// This function automatically hashes the message with SHA3-256 BEFORE signing.
/// - Input: Raw message bytes
/// - Internal: `message_hash = SHA3-256(message)`
/// - Operation: Sign the hash, not the raw message
///
/// **CRITICAL - DO NOT DOUBLE-HASH:**
/// ✅ Correct: `sign_message(key, message, P256)`
/// ❌ Wrong:   `sign_message(key, sha256(message), P256)` ← Results in signature mismatch!
///
/// **NOTE: P256 Strategy Matches K256**
/// Both feed the SHA3-256 digest straight into ECDSA `PrehashSigner` (no extra
/// SHA-256). `verify_signature_p256` and the Move natives mirror it exactly.
pub fn sign_message_p256(private_key_hex: &str, message: &[u8]) -> Result<Vec<u8>, SignatureError> {
    // ⚠️ KANARI-SPECIFIC: SHA3-256 prehash signed directly, same as K256.
    let message_hash = Sha3_256::digest(message);

    // Convert hex private key to bytes with zeroization
    let mut private_key_bytes = hex::decode(private_key_hex)
        .map_err(|_| SignatureError::InvalidPrivateKey("Invalid private key".to_string()))?;

    // Create signing key from private key
    let secret_key = P256SecretKey::from_slice(&private_key_bytes)
        .map_err(|_| SignatureError::InvalidPrivateKey("Invalid private key".to_string()))?;
    let signing_key = SigningKey::from(secret_key);

    // Zeroize private key bytes immediately after use
    private_key_bytes.zeroize();

    // Sign the SHA3 prehash directly and enforce low-S.
    let mut signature: P256Signature = signing_key
        .sign_prehash(&message_hash)
        .map_err(|_| SignatureError::InvalidPrivateKey("Failed to sign prehash".to_string()))?;
    if bool::from(p256::elliptic_curve::scalar::IsHigh::is_high(&signature.s())) {
        let r_bytes = signature.r().to_bytes();
        let s_low = (-signature.s()).to_bytes();
        signature = P256Signature::from_scalars(r_bytes, s_low)
            .map_err(|_| SignatureError::InvalidFormat("Failed to normalize S".to_string()))?;
    }

    // Convert DER signature to bytes correctly
    let der_bytes = signature.to_der();
    Ok(der_bytes.as_bytes().to_vec())
}
