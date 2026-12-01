// Copyright (c) KanariNetwork, Inc.
// SPDX-License-Identifier: Apache-2.0

//! RS256 (RSASSA-PKCS#1 v1.5 with SHA-256) prehash verification.
//!
//! Public-key verification only. Do not extend this module to RSA private-key
//! decryption or signing; verification-only keeps the timing surface minimal.

use rsa::{
    BoxedUint, PublicKey as RsaPublicKey,
    pkcs1v15::{Signature as RsaSignature, VerifyingKey as RsaVerifyingKey},
    signature::hazmat::PrehashVerifier,
    traits::PublicKeyParts,
};
use sha2::Sha256;

const MIN_RSA_BYTES: usize = 256; // reject keys below 2048 bits
const MAX_RSA_BYTES: usize = 512; // 4096-bit max, reject 65536-bit DoS
const MIN_RSA_BITS: u32 = (MIN_RSA_BYTES * 8) as u32;
const MAX_RSA_BITS: u32 = (MAX_RSA_BYTES * 8) as u32;
const MAX_HASH_BYTES: usize = 64;

/// Verify an RS256 signature over an already-computed SHA-256 digest.
///
/// Returns `false` for malformed keys/signatures instead of aborting so callers
/// can fail closed.
#[must_use]
pub fn verify_signature_rs256(
    modulus_n: &[u8],
    exponent_e: &[u8],
    msg_hash: &[u8],
    signature: &[u8],
) -> bool {
    if modulus_n.len() < MIN_RSA_BYTES
        || modulus_n.len() > MAX_RSA_BYTES
        || exponent_e.is_empty()
        || exponent_e.len() > MAX_RSA_BYTES
        || signature.is_empty()
        || signature.len() > MAX_RSA_BYTES
        || msg_hash.is_empty()
        || msg_hash.len() > MAX_HASH_BYTES
    {
        return false;
    }

    // `from_be_hex` panics on hex size mismatch — pad to a 64-bit-aligned limb
    // width so short/odd-size keys never panic the verifier (fail closed).
    let Some(n) = boxed_from_be_bytes(modulus_n) else {
        return false;
    };
    let Some(e) = boxed_from_be_bytes(exponent_e) else {
        return false;
    };
    let Ok(public_key) = RsaPublicKey::new(n, e) else {
        return false;
    };
    // A 256-byte modulus with a leading zero byte is only ~2040 bits. The
    // native wrapper checks byte length; enforce the actual bit length here.
    if !(MIN_RSA_BITS..=MAX_RSA_BITS).contains(&public_key.n().bit_width()) {
        return false;
    }

    let verifying_key = RsaVerifyingKey::<Sha256>::new(public_key);
    let Ok(signature) = RsaSignature::try_from(signature) else {
        return false;
    };

    verifying_key.verify_prehash(msg_hash, &signature).is_ok()
}

fn boxed_from_be_bytes(bytes: &[u8]) -> Option<BoxedUint> {
    if bytes.is_empty() {
        return None;
    }
    let bits_precision = ((bytes.len() * 8) + 63) & !63;
    let expected = bits_precision / 4;
    let raw = hex::encode(bytes);
    let padded = format!("{:0>width$}", raw, width = expected);
    debug_assert_eq!(padded.len(), expected);
    BoxedUint::from_be_hex(&padded, bits_precision as u32).into_option()
}

#[cfg(test)]
mod tests {
    use super::*;
    use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
    use sha2::Digest;

    // RFC 7515 Appendix A.2 public test vector: RS256 verification only, no RSA
    // private-key operation is introduced.
    fn fixture() -> (Vec<u8>, Vec<u8>, Vec<u8>, Vec<u8>) {
        let n = URL_SAFE_NO_PAD.decode("ofgWCuLjybRlzo0tZWJjNiuSfb4p4fAkd_wWJcyQoTbji9k0l8W26mPddxHmfHQp-Vaw-4qPCJrcS2mJPMEzP1Pt0Bm4d4QlL-yRT-SFd2lZS-pCgNMsD1W_YpRPEwOWvG6b32690r2jZ47soMZo9wGzjb_7OMg0LOL-bSf63kpaSHSXndS5z5rexMdbBYUsLA9e-KXBdQOS-UTo7WTBEMa2R2CapHg665xsmtdVMTBQY4uDZlxvb3qCo5ZwKh9kG4LT6_I5IhlJH7aGhyxXFvUK-DWNmoudF8NAco9_h9iaGNj8q2ethFkMLs91kzk2PAcDTW9gb54h4FRWyuXpoQ").unwrap();
        let e = URL_SAFE_NO_PAD.decode("AQAB").unwrap();
        let signature = URL_SAFE_NO_PAD.decode("cC4hiUPoj9Eetdgtv3hF80EGrhuB__dzERat0XF9g2VtQgr9PJbu3XOiZj5RZmh7AAuHIm4Bh-0Qc_lF5YKt_O8W2Fp5jujGbds9uJdbF9CUAr7t1dnZcAcQjbKBYNX4BAynRFdiuB--f_nZLgrnbyTyWzO75vRK5h6xBArLIARNPvkSjtQBMHlb1L07Qe7K0GarZRmB_eSN9383LcOLn6_dO--xi12jzDwusC-eOkHWEsqtFZESc6BfI7noOPqvhJ1phCnvWh6IeYI2w9QOYEUipUTI8np6LbgGY9Fs98rqVt5AXLIhWkWywlVmtVrBp0igcN_IoypGlUPQGe77Rw").unwrap();
        let signing_input = b"eyJhbGciOiJSUzI1NiJ9.eyJpc3MiOiJqb2UiLA0KICJleHAiOjEzMDA4MTkzODAsDQogImh0dHA6Ly9leGFtcGxlLmNvbS9pc19yb290Ijp0cnVlfQ";
        let hash = Sha256::digest(signing_input).to_vec();
        (n, e, hash, signature)
    }

    #[test]
    fn verify_accepts_valid_signature() {
        let (n, e, hash, signature) = fixture();
        assert!(verify_signature_rs256(&n, &e, &hash, &signature));
    }

    #[test]
    fn verify_rejects_tampered_signature() {
        let (n, e, hash, mut signature) = fixture();
        signature[0] ^= 0xff;
        assert!(!verify_signature_rs256(&n, &e, &hash, &signature));
    }

    #[test]
    fn verify_fails_closed_on_invalid_inputs() {
        let (_, _, hash, signature) = fixture();
        assert!(!verify_signature_rs256(&[0u8; 16], &[1, 0, 1], &hash, &signature));
        assert!(!verify_signature_rs256(&[0u8; 256], &[], &hash, &signature));
        assert!(!verify_signature_rs256(&[0u8; 256], &[1, 0, 1], &[], &signature));
    }
}
