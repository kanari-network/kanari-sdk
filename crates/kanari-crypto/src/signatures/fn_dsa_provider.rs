// Copyright (c) KanariNetwork, Inc.
// SPDX-License-Identifier: Apache-2.0

use zeroize::Zeroizing;

use crate::SignatureError;

pub const FN_DSA512_PUBLIC_KEY_BYTES: usize = 897;
pub const FN_DSA512_PRIVATE_KEY_BYTES: usize = 1_345;
pub const FN_DSA512_MAX_SIGNATURE_BYTES: usize = 1_024;
pub const FN_DSA1024_PUBLIC_KEY_BYTES: usize = 1_793;
pub const FN_DSA1024_PRIVATE_KEY_BYTES: usize = 2_369;
pub const FN_DSA1024_MAX_SIGNATURE_BYTES: usize = 2_048;

#[cfg(feature = "fn-dsa")]
use fn_dsa::{KeyPairGenerator, SigningKey, VerifyingKey};
#[cfg(feature = "fn-dsa")]
use shake::digest::XofReader;

/// OS randomness for fn-dsa's `rand_core` 0.6 traits, sourced directly
/// from the OS via `getrandom` (our `rand` crate is a newer rand_core
/// whose traits are incompatible with fn-dsa's).
#[cfg(feature = "fn-dsa")]
struct OsBridgeRng;

#[cfg(feature = "fn-dsa")]
impl fn_dsa::RngCore for OsBridgeRng {
    fn next_u32(&mut self) -> u32 {
        let mut buf = [0u8; 4];
        self.fill_bytes(&mut buf);
        u32::from_le_bytes(buf)
    }
    fn next_u64(&mut self) -> u64 {
        let mut buf = [0u8; 8];
        self.fill_bytes(&mut buf);
        u64::from_le_bytes(buf)
    }
    fn fill_bytes(&mut self, dest: &mut [u8]) {
        getrandom::fill(dest).expect("OS RNG failed to fill bytes");
    }
    fn try_fill_bytes(&mut self, dest: &mut [u8]) -> Result<(), fn_dsa::RngError> {
        self.fill_bytes(dest);
        Ok(())
    }
}

#[cfg(feature = "fn-dsa")]
impl fn_dsa::CryptoRng for OsBridgeRng {}

/// Deterministic byte stream over `SHAKE256(seed)` for seeded keygen.
#[cfg(feature = "fn-dsa")]
struct ShakeStreamRng(Box<dyn XofReader + Send>);

#[cfg(feature = "fn-dsa")]
impl fn_dsa::RngCore for ShakeStreamRng {
    fn next_u32(&mut self) -> u32 {
        let mut buf = [0u8; 4];
        self.0.read(&mut buf);
        u32::from_le_bytes(buf)
    }
    fn next_u64(&mut self) -> u64 {
        let mut buf = [0u8; 8];
        self.0.read(&mut buf);
        u64::from_le_bytes(buf)
    }
    fn fill_bytes(&mut self, dest: &mut [u8]) {
        self.0.read(dest);
    }
    fn try_fill_bytes(&mut self, dest: &mut [u8]) -> Result<(), fn_dsa::RngError> {
        self.fill_bytes(dest);
        Ok(())
    }
}

#[cfg(feature = "fn-dsa")]
impl fn_dsa::CryptoRng for ShakeStreamRng {}

#[cfg(feature = "fn-dsa")]
fn shake_rng(seed: &[u8]) -> ShakeStreamRng {
    use shake::digest::{ExtendableOutput, Update};
    let mut hasher = shake::Shake256::default();
    hasher.update(seed);
    ShakeStreamRng(Box::new(hasher.finalize_xof()))
}

pub fn generate_fndsa512_keypair_bytes() -> Result<(Vec<u8>, Zeroizing<Vec<u8>>), SignatureError> {
    generate_keypair_bytes(9, "FN-DSA-512")
}

pub fn generate_fndsa1024_keypair_bytes() -> Result<(Vec<u8>, Zeroizing<Vec<u8>>), SignatureError> {
    generate_keypair_bytes(10, "FN-DSA-1024")
}

/// Deterministically generate an FN-DSA-512 key pair from `seed`.
///
/// The seed is absorbed into SHAKE256 internally, so any seed length works;
/// callers should pass at least 32 bytes of domain-separated entropy.
///
/// NOTE (provider swap): derivation follows the fn-dsa keygen consumption
/// of the SHAKE256(seed) stream. Seeds previously expanded by falcon-rs
/// derive different keys (breaking for mnemonic-only FnDsa restorations),
/// while stored secret keys remain compatible: both providers share the
/// same encoded key and signature formats (verified cross-implementation).
pub fn generate_fndsa512_keypair_bytes_from_seed(
    seed: &[u8],
) -> Result<(Vec<u8>, Zeroizing<Vec<u8>>), SignatureError> {
    generate_keypair_bytes_from_seed(seed, 9, "FN-DSA-512")
}

/// Deterministically generate an FN-DSA-1024 key pair from `seed`.
///
/// See [`generate_fndsa512_keypair_bytes_from_seed`] for seed requirements.
pub fn generate_fndsa1024_keypair_bytes_from_seed(
    seed: &[u8],
) -> Result<(Vec<u8>, Zeroizing<Vec<u8>>), SignatureError> {
    generate_keypair_bytes_from_seed(seed, 10, "FN-DSA-1024")
}

pub fn sign_fndsa512(secret_key_bytes: &[u8], message: &[u8]) -> Result<Vec<u8>, SignatureError> {
    sign(secret_key_bytes, message, FN_DSA512_PRIVATE_KEY_BYTES, "FN-DSA-512")
}

pub fn sign_fndsa1024(secret_key_bytes: &[u8], message: &[u8]) -> Result<Vec<u8>, SignatureError> {
    sign(secret_key_bytes, message, FN_DSA1024_PRIVATE_KEY_BYTES, "FN-DSA-1024")
}

pub fn verify_fndsa512(
    public_key_bytes: &[u8],
    message: &[u8],
    signature: &[u8],
) -> Result<bool, SignatureError> {
    verify(
        public_key_bytes,
        message,
        signature,
        FN_DSA512_PUBLIC_KEY_BYTES,
        FN_DSA512_MAX_SIGNATURE_BYTES,
        "FN-DSA-512",
    )
}

pub fn verify_fndsa1024(
    public_key_bytes: &[u8],
    message: &[u8],
    signature: &[u8],
) -> Result<bool, SignatureError> {
    verify(
        public_key_bytes,
        message,
        signature,
        FN_DSA1024_PUBLIC_KEY_BYTES,
        FN_DSA1024_MAX_SIGNATURE_BYTES,
        "FN-DSA-1024",
    )
}

pub fn validate_fndsa512_secret_public(
    secret_key_bytes: &[u8],
    public_key_bytes: &[u8],
) -> Result<(), SignatureError> {
    validate_secret_public(
        secret_key_bytes,
        public_key_bytes,
        FN_DSA512_PRIVATE_KEY_BYTES,
        "FN-DSA-512",
    )
}

pub fn validate_fndsa1024_secret_public(
    secret_key_bytes: &[u8],
    public_key_bytes: &[u8],
) -> Result<(), SignatureError> {
    validate_secret_public(
        secret_key_bytes,
        public_key_bytes,
        FN_DSA1024_PRIVATE_KEY_BYTES,
        "FN-DSA-1024",
    )
}

#[cfg(feature = "fn-dsa")]
fn generate_keypair_bytes(
    logn: u32,
    _label: &str,
) -> Result<(Vec<u8>, Zeroizing<Vec<u8>>), SignatureError> {
    let mut kg = fn_dsa::KeyPairGeneratorStandard::default();
    let mut sk = vec![0u8; fn_dsa::sign_key_size(logn)];
    let mut vk = vec![0u8; fn_dsa::vrfy_key_size(logn)];
    kg.keygen(logn, &mut OsBridgeRng, &mut sk, &mut vk);
    Ok((vk, Zeroizing::new(sk)))
}

#[cfg(not(feature = "fn-dsa"))]
fn generate_keypair_bytes(
    _logn: u32,
    label: &str,
) -> Result<(Vec<u8>, Zeroizing<Vec<u8>>), SignatureError> {
    Err(SignatureError::InvalidPrivateKey(format!("{label} requires fn-dsa or pqc feature")))
}

#[cfg(feature = "fn-dsa")]
fn generate_keypair_bytes_from_seed(
    seed: &[u8],
    logn: u32,
    _label: &str,
) -> Result<(Vec<u8>, Zeroizing<Vec<u8>>), SignatureError> {
    let mut kg = fn_dsa::KeyPairGeneratorStandard::default();
    let mut sk = vec![0u8; fn_dsa::sign_key_size(logn)];
    let mut vk = vec![0u8; fn_dsa::vrfy_key_size(logn)];
    kg.keygen(logn, &mut shake_rng(seed), &mut sk, &mut vk);
    Ok((vk, Zeroizing::new(sk)))
}

#[cfg(not(feature = "fn-dsa"))]
fn generate_keypair_bytes_from_seed(
    _seed: &[u8],
    _logn: u32,
    label: &str,
) -> Result<(Vec<u8>, Zeroizing<Vec<u8>>), SignatureError> {
    Err(SignatureError::InvalidPrivateKey(format!("{label} requires fn-dsa or pqc feature")))
}

#[cfg(feature = "fn-dsa")]
fn sign(
    secret_key_bytes: &[u8],
    message: &[u8],
    expected_secret_len: usize,
    label: &str,
) -> Result<Vec<u8>, SignatureError> {
    if secret_key_bytes.len() != expected_secret_len {
        return Err(SignatureError::InvalidPrivateKey(format!(
            "Invalid {label} private key length"
        )));
    }
    let mut sk = fn_dsa::SigningKeyStandard::decode(secret_key_bytes)
        .ok_or_else(|| SignatureError::InvalidPrivateKey(format!("Invalid {label} key")))?;
    let mut signature = vec![0u8; fn_dsa::signature_size(sk.get_logn())];
    sk.sign(&mut OsBridgeRng, &fn_dsa::DOMAIN_NONE, &fn_dsa::HASH_ID_RAW, message, &mut signature)
        .map(|()| signature)
        .ok_or_else(|| SignatureError::InvalidFormat(format!("{label} signing failed")))
}

#[cfg(not(feature = "fn-dsa"))]
fn sign(
    _secret_key_bytes: &[u8],
    _message: &[u8],
    _expected_secret_len: usize,
    label: &str,
) -> Result<Vec<u8>, SignatureError> {
    Err(SignatureError::InvalidPrivateKey(format!("{label} requires fn-dsa or pqc feature")))
}

#[cfg(feature = "fn-dsa")]
fn verify(
    public_key_bytes: &[u8],
    message: &[u8],
    signature: &[u8],
    expected_public_len: usize,
    max_signature_len: usize,
    label: &str,
) -> Result<bool, SignatureError> {
    if public_key_bytes.len() != expected_public_len {
        return Err(SignatureError::InvalidPublicKey(format!("Invalid {label} public key length")));
    }
    if signature.is_empty() || signature.len() > max_signature_len {
        return Err(SignatureError::InvalidFormat(format!("Invalid {label} signature length")));
    }
    let vk = fn_dsa::VerifyingKeyStandard::decode(public_key_bytes).ok_or_else(|| {
        SignatureError::InvalidPublicKey(format!("Invalid {label} public key encoding"))
    })?;
    Ok(vk.verify(signature, &fn_dsa::DOMAIN_NONE, &fn_dsa::HASH_ID_RAW, message))
}

#[cfg(not(feature = "fn-dsa"))]
fn verify(
    _public_key_bytes: &[u8],
    _message: &[u8],
    _signature: &[u8],
    _expected_public_len: usize,
    _expected_signature_len: usize,
    label: &str,
) -> Result<bool, SignatureError> {
    Err(SignatureError::InvalidFormat(format!("{label} requires fn-dsa or pqc feature")))
}

#[cfg(feature = "fn-dsa")]
fn validate_secret_public(
    secret_key_bytes: &[u8],
    public_key_bytes: &[u8],
    expected_secret_len: usize,
    label: &str,
) -> Result<(), SignatureError> {
    if secret_key_bytes.len() != expected_secret_len {
        return Err(SignatureError::InvalidPrivateKey(format!(
            "Invalid {label} private key length"
        )));
    }
    let mut sk = fn_dsa::SigningKeyStandard::decode(secret_key_bytes)
        .ok_or_else(|| SignatureError::InvalidPrivateKey(format!("Invalid {label} key")))?;
    // fn-dsa exposes no direct public-key derivation from a signing key;
    // prove the pair matches by signing a probe message with a fixed
    // deterministic RNG stream and verifying it under the supplied
    // public key (a mismatch cannot pass verification).
    let probe_message = b"kanari-falcon-validate";
    let mut signature = vec![0u8; fn_dsa::signature_size(sk.get_logn())];
    sk.sign(
        &mut shake_rng(&[0u8; 32]),
        &fn_dsa::DOMAIN_NONE,
        &fn_dsa::HASH_ID_RAW,
        probe_message,
        &mut signature,
    )
    .ok_or_else(|| SignatureError::InvalidPrivateKey(format!("Invalid {label} key")))?;
    let vk = fn_dsa::VerifyingKeyStandard::decode(public_key_bytes).ok_or_else(|| {
        SignatureError::InvalidPublicKey(format!("Invalid {label} public key encoding"))
    })?;
    if !vk.verify(&signature, &fn_dsa::DOMAIN_NONE, &fn_dsa::HASH_ID_RAW, probe_message) {
        return Err(SignatureError::InvalidPublicKey(format!(
            "{label} public key does not match private key"
        )));
    }
    Ok(())
}

#[cfg(not(feature = "fn-dsa"))]
fn validate_secret_public(
    _secret_key_bytes: &[u8],
    _public_key_bytes: &[u8],
    _expected_secret_len: usize,
    label: &str,
) -> Result<(), SignatureError> {
    Err(SignatureError::InvalidPrivateKey(format!("{label} requires fn-dsa or pqc feature")))
}

#[cfg(all(test, feature = "fn-dsa"))]
mod tests {
    use super::*;

    #[test]
    fn fn_dsa_sign_verify_roundtrip_and_seed_determinism() {
        let (pub512, sk512) = generate_fndsa512_keypair_bytes().unwrap();
        assert_eq!(pub512.len(), FN_DSA512_PUBLIC_KEY_BYTES);
        assert_eq!(sk512.len(), FN_DSA512_PRIVATE_KEY_BYTES);
        let sig = sign_fndsa512(&sk512, b"message").unwrap();
        assert!(verify_fndsa512(&pub512, b"message", &sig).unwrap());
        assert!(!verify_fndsa512(&pub512, b"other", &sig).unwrap());
        validate_fndsa512_secret_public(&sk512, &pub512).unwrap();
        let (other_pub, _) = generate_fndsa512_keypair_bytes().unwrap();
        assert!(validate_fndsa512_secret_public(&sk512, &other_pub).is_err());

        let seed = [9u8; 32];
        let (pub_a, sk_a) = generate_fndsa512_keypair_bytes_from_seed(&seed).unwrap();
        let (pub_b, sk_b) = generate_fndsa512_keypair_bytes_from_seed(&seed).unwrap();
        assert_eq!(pub_a, pub_b);
        assert_eq!(&*sk_a, &*sk_b);
    }
}
