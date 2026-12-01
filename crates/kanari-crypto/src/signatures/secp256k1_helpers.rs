// Copyright (c) KanariNetwork, Inc.
// SPDX-License-Identifier: Apache-2.0

//! secp256k1-native helpers that are not part of the wallet sign/verify pair.
//!
//! These back the K1 Move natives (`ecrecover`, `decompress_pubkey` and the
//! BIP-340 Schnorr branch of `verify`). They live outside `k256.rs` so that
//! module stays focused on `sign_message_k256` / `verify_signature_k256`.

use k256::{PublicKey as K256PublicKey, elliptic_curve::sec1::ToSec1Point};
use secp256k1::{
    Message as SecpMessage, XOnlyPublicKey,
    ecdsa::{RecoverableSignature as SecpRecoverableSignature, RecoveryId as SecpRecoveryId},
    schnorr::Signature as SchnorrSignature,
};

/// Errors from the classical secp256k1 native helpers, mapped to Move error
/// codes `1/2/3/5/6/7`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClassicalVerificationError {
    InvalidRecovery,
    InvalidSignature,
    InvalidPublicKey,
    InvalidXOnlyPublicKey,
    InvalidMessage,
    InvalidSchnorrSignature,
}

/// Lightweight SEC1 key-shape check before delegating to the ECDSA verifier.
///
/// The 32-byte x-only shape is accepted here only so the K1 native can route
/// it to the BIP-340 Schnorr branch; `verify_signature_k256`/`_p256` reject
/// x-only keys themselves to avoid two public keys sharing one identity.
#[must_use]
pub fn has_valid_sec1_pubkey_shape(public_key: &[u8]) -> bool {
    match public_key.len() {
        32 | 64 => true,
        33 => matches!(public_key[0], 0x02 | 0x03),
        65 => public_key[0] == 0x04,
        _ => false,
    }
}

/// Recover the compressed (33-byte) secp256k1 public key from a 65-byte
/// `r || s || v` signature over a 32-byte digest.
///
/// `v` accepts `0..=3` and the legacy Ethereum values `27/28`.
pub fn recover_secp256k1_public_key(
    signature: &[u8],
    msg_hash: &[u8],
) -> Result<Vec<u8>, ClassicalVerificationError> {
    if signature.len() != 65 {
        return Err(ClassicalVerificationError::InvalidSignature);
    }
    if msg_hash.len() != 32 {
        return Err(ClassicalVerificationError::InvalidMessage);
    }

    let mut sig64 = [0u8; 64];
    sig64.copy_from_slice(&signature[..64]);

    let v = signature[64];
    let recovery_id = if v <= 3 {
        SecpRecoveryId::try_from(v as i32)
    } else if v == 27 || v == 28 {
        SecpRecoveryId::try_from((v - 27) as i32)
    } else {
        return Err(ClassicalVerificationError::InvalidRecovery);
    }
    .map_err(|_| ClassicalVerificationError::InvalidRecovery)?;

    let recoverable = SecpRecoverableSignature::from_compact(&sig64, recovery_id)
        .map_err(|_| ClassicalVerificationError::InvalidRecovery)?;
    let msg32: [u8; 32] =
        msg_hash.try_into().map_err(|_| ClassicalVerificationError::InvalidMessage)?;
    let message = SecpMessage::from_digest(msg32);

    let public_key = recoverable
        .recover_ecdsa(message)
        .map_err(|_| ClassicalVerificationError::InvalidRecovery)?;
    Ok(public_key.serialize().to_vec())
}

/// Decompress a SEC1 public key into its 65-byte `0x04 || X || Y` form.
pub fn decompress_secp256k1_pubkey(
    public_key: &[u8],
) -> Result<Vec<u8>, ClassicalVerificationError> {
    let normalized = if public_key.len() == 64 {
        let mut prefixed = Vec::with_capacity(65);
        prefixed.push(0x04);
        prefixed.extend_from_slice(public_key);
        prefixed
    } else {
        public_key.to_vec()
    };
    let public_key = K256PublicKey::from_sec1_bytes(&normalized)
        .map_err(|_| ClassicalVerificationError::InvalidPublicKey)?;
    Ok(public_key.to_sec1_point(false).as_bytes().to_vec())
}

/// Verify a BIP-340 Schnorr signature with a 32-byte x-only public key.
pub fn verify_schnorr_secp256k1(
    public_key: &[u8],
    signature: &[u8],
    msg: &[u8],
) -> Result<bool, ClassicalVerificationError> {
    let msg32: [u8; 32] = msg.try_into().map_err(|_| ClassicalVerificationError::InvalidMessage)?;
    let public_key: [u8; 32] =
        public_key.try_into().map_err(|_| ClassicalVerificationError::InvalidXOnlyPublicKey)?;
    let signature: [u8; 64] =
        signature.try_into().map_err(|_| ClassicalVerificationError::InvalidSchnorrSignature)?;

    let public_key = XOnlyPublicKey::from_byte_array(public_key)
        .map_err(|_| ClassicalVerificationError::InvalidXOnlyPublicKey)?;
    let signature = SchnorrSignature::from_byte_array(signature);
    Ok(signature.verify(&msg32, &public_key).is_ok())
}
