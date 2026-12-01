// Copyright (c) KanariNetwork, Inc.
// SPDX-License-Identifier: Apache-2.0

use sha3::{Digest, Sha3_256};

use k256::{
    SecretKey as K256SecretKey,
    ecdsa::{
        Signature as K256Signature, SigningKey as K256SigningKey, VerifyingKey as K256VerifyingKey,
        signature::hazmat::{PrehashSigner, PrehashVerifier},
    },
};

use zeroize::Zeroize;

use crate::{
    SignatureError,
    signatures::{RAW_XY_LEN, SEC1_COMPRESSED_LEN, X_ONLY_LEN},
};

/// Verify a signature using K256 (secp256k1).
///
/// **⚠️ Kanari K256 signs the SHA3-256 prehash directly**
///
/// - `prehash = SHA3-256(message)`
/// - `verify_prehash(prehash, signature)` — no second SHA-256 digest
/// - DER, low-S only
///
/// **`verify_prehash` migration (consensus-breaking when deployed):** older
/// Kanari releases applied `Verifier::verify` to the SHA3 digest, which added
/// the curve's SHA-256 digest (`SHA256(SHA3(message))`). This verifier now
/// uses the canonical prehash API. Wallets signing through this crate follow
/// automatically; existing chains need a coordinated framework/vector upgrade.
///
/// **Integration Warning:** external signers must use SHA3-256 + ECDSA
/// `PrehashSigner`, not standard `SHA256(message)` secp256k1 signing.
pub fn verify_signature_k256(
    address_hex: &str,
    message: &[u8],
    signature: &[u8],
) -> Result<bool, SignatureError> {
    // Try to parse the signature from DER format. Re-encoding must reproduce
    // the exact input: this rejects any non-minimal length/INTEGER encoding
    // that a permissive parser could otherwise accept.
    let raw_signature = signature;
    let signature = K256Signature::from_der(raw_signature)
        .map_err(|_| SignatureError::InvalidFormat("Invalid signature format".to_string()))?;
    if signature.to_der().as_bytes() != raw_signature {
        return Err(SignatureError::InvalidFormat("Non-canonical DER encoding".to_string()));
    }

    // Enforce low-S to prevent malleability
    if bool::from(k256::elliptic_curve::scalar::IsHigh::is_high(&signature.s())) {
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
    // x-only (32-byte) keys are NOT accepted for ECDSA: trying both Y parities
    // makes one identity match two public keys. BIP-340 Schnorr has its own
    // explicitly x-only verifier.
    if decoded_hex.len() == X_ONLY_LEN {
        return Err(SignatureError::InvalidPublicKey(
            "x-only ECDSA keys are ambiguous; use SEC1".to_string(),
        ));
    }

    // Try full SEC1 if present
    if decoded_hex.len() == 65
        && let Ok(verifying_key) = K256VerifyingKey::from_sec1_bytes(&decoded_hex)
        && verifying_key.verify_prehash(&message_hash, &signature).is_ok()
    {
        return Ok(true);
    }

    // Try compressed SEC1 if present (33 bytes)
    if decoded_hex.len() == SEC1_COMPRESSED_LEN {
        if decoded_hex[0] == 0x02 || decoded_hex[0] == 0x03 {
            if let Ok(verifying_key) = K256VerifyingKey::from_sec1_bytes(&decoded_hex)
                && verifying_key.verify_prehash(&message_hash, &signature).is_ok()
            {
                return Ok(true);
            }
        } else {
            // If 33 bytes but no prefix, treat as invalid
            return Err(SignatureError::InvalidPublicKey("Invalid address format".to_string()));
        }
    }

    // Try raw uncompressed (X||Y) of 64 bytes by adding 0x04 prefix
    if decoded_hex.len() == RAW_XY_LEN {
        let mut public_key_bytes = Vec::with_capacity(65);
        public_key_bytes.push(0x04);
        public_key_bytes.extend_from_slice(&decoded_hex);
        if let Ok(verifying_key) = K256VerifyingKey::from_sec1_bytes(&public_key_bytes)
            && verifying_key.verify_prehash(&message_hash, &signature).is_ok()
        {
            return Ok(true);
        }
    }

    // None matched
    Ok(false)
}

/// Sign a message using K256 (secp256k1) private key
///
/// **⚠️ IMPORTANT: Kanari-Specific Pre-Hashing**
///
/// This function automatically hashes the message with SHA3-256 BEFORE signing.
/// - Input: Raw message bytes
/// - Internal: `message_hash = SHA3-256(message)`
/// - Operation: Sign the hash, not the raw message
///
/// **CRITICAL - DO NOT DOUBLE-HASH:**
/// ✅ Correct: `sign_message(key, message, K256)`
/// ❌ Wrong:   `sign_message(key, sha256(message), K256)` ← Results in signature mismatch!
///
/// This pre-hashing strategy is **Kanari-specific** for domain separation across curves.
/// The SHA3 digest is passed straight to ECDSA `PrehashSigner` (no extra SHA-256);
/// `verify_signature_k256` and the Move natives mirror it exactly.
pub fn sign_message_k256(private_key_hex: &str, message: &[u8]) -> Result<Vec<u8>, SignatureError> {
    // ⚠️ KANARI-SPECIFIC: SHA3-256 prehash signed directly, for domain separation.
    let message_hash = Sha3_256::digest(message);

    // Convert hex private key to bytes with zeroization
    let mut private_key_bytes = hex::decode(private_key_hex)
        .map_err(|_| SignatureError::InvalidPrivateKey("Invalid private key".to_string()))?;

    // Create signing key from private key
    let secret_key = K256SecretKey::from_slice(&private_key_bytes)
        .map_err(|_| SignatureError::InvalidPrivateKey("Invalid private key".to_string()))?;
    let signing_key = K256SigningKey::from(secret_key);

    // Zeroize private key bytes immediately after use
    private_key_bytes.zeroize();

    // Sign the SHA3 prehash directly and enforce low-S (BIP-0062).
    let mut signature: K256Signature = signing_key
        .sign_prehash(&message_hash)
        .map_err(|_| SignatureError::InvalidPrivateKey("Failed to sign prehash".to_string()))?;
    if bool::from(k256::elliptic_curve::scalar::IsHigh::is_high(&signature.s())) {
        let r_bytes = signature.r().to_bytes();
        let s_low = (-signature.s()).to_bytes();
        signature = K256Signature::from_scalars(r_bytes, s_low)
            .map_err(|_| SignatureError::InvalidFormat("Failed to normalize S".to_string()))?;
    }

    // Use to_vec() from SignatureEncoding trait to get DER formatted bytes
    let der_bytes = signature.to_der();
    Ok(der_bytes.as_bytes().to_vec())
}
