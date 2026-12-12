// Copyright (c) KanariNetwork, Inc.
// SPDX-License-Identifier: Apache-2.0

#[cfg(feature = "ml-kem")]
use ml_kem::{
    DecapsulationKey, EncapsulationKey, KeyExport as _, MlKem512, MlKem768, MlKem1024,
    TryKeyInit as _,
    kem::{Decapsulate, Encapsulate, Kem as _},
};
use zeroize::Zeroizing;

use crate::SignatureError;

pub const ML_KEM_512_PUBLIC_KEY_BYTES: usize = 800;
pub const ML_KEM_768_PUBLIC_KEY_BYTES: usize = 1_184;
pub const ML_KEM_1024_PUBLIC_KEY_BYTES: usize = 1_568;
pub const ML_KEM_SEED_BYTES: usize = 64;
pub const ML_KEM_SHARED_SECRET_BYTES: usize = 32;
pub const ML_KEM_512_CIPHERTEXT_BYTES: usize = 768;
pub const ML_KEM_768_CIPHERTEXT_BYTES: usize = 1_088;
pub const ML_KEM_1024_CIPHERTEXT_BYTES: usize = 1_568;

#[cfg(feature = "ml-kem")]
pub fn generate_mlkem512_keypair_bytes() -> Result<(Vec<u8>, Zeroizing<Vec<u8>>), SignatureError> {
    let (dk, ek) = MlKem512::generate_keypair();
    Ok((public_key_bytes(&ek), Zeroizing::new(dk.to_bytes().as_slice().to_vec())))
}

#[cfg(not(feature = "ml-kem"))]
pub fn generate_mlkem512_keypair_bytes() -> Result<(Vec<u8>, Zeroizing<Vec<u8>>), SignatureError> {
    Err(SignatureError::InvalidPrivateKey("ML-KEM-512 requires ml-kem or pqc feature".to_string()))
}

#[cfg(feature = "ml-kem")]
pub fn generate_mlkem768_keypair_bytes() -> Result<(Vec<u8>, Zeroizing<Vec<u8>>), SignatureError> {
    let (dk, ek) = MlKem768::generate_keypair();
    Ok((public_key_bytes(&ek), Zeroizing::new(dk.to_bytes().as_slice().to_vec())))
}

#[cfg(not(feature = "ml-kem"))]
pub fn generate_mlkem768_keypair_bytes() -> Result<(Vec<u8>, Zeroizing<Vec<u8>>), SignatureError> {
    Err(SignatureError::InvalidPrivateKey("ML-KEM-768 requires ml-kem or pqc feature".to_string()))
}

#[cfg(feature = "ml-kem")]
pub fn generate_mlkem1024_keypair_bytes() -> Result<(Vec<u8>, Zeroizing<Vec<u8>>), SignatureError> {
    let (dk, ek) = MlKem1024::generate_keypair();
    Ok((public_key_bytes(&ek), Zeroizing::new(dk.to_bytes().as_slice().to_vec())))
}

#[cfg(not(feature = "ml-kem"))]
pub fn generate_mlkem1024_keypair_bytes() -> Result<(Vec<u8>, Zeroizing<Vec<u8>>), SignatureError> {
    Err(SignatureError::InvalidPrivateKey("ML-KEM-1024 requires ml-kem or pqc feature".to_string()))
}

#[cfg(feature = "ml-kem")]
pub fn mlkem512_keypair_from_seed(
    seed: &[u8],
) -> Result<(Vec<u8>, Zeroizing<Vec<u8>>), SignatureError> {
    let dk = DecapsulationKey::<MlKem512>::from_seed(seed_array(seed, "ML-KEM-512")?);
    Ok((public_key_bytes(dk.encapsulation_key()), Zeroizing::new(seed.to_vec())))
}

#[cfg(not(feature = "ml-kem"))]
pub fn mlkem512_keypair_from_seed(
    _seed: &[u8],
) -> Result<(Vec<u8>, Zeroizing<Vec<u8>>), SignatureError> {
    Err(SignatureError::InvalidPrivateKey("ML-KEM-512 requires ml-kem or pqc feature".to_string()))
}

#[cfg(feature = "ml-kem")]
pub fn mlkem768_keypair_from_seed(
    seed: &[u8],
) -> Result<(Vec<u8>, Zeroizing<Vec<u8>>), SignatureError> {
    let dk = DecapsulationKey::<MlKem768>::from_seed(seed_array(seed, "ML-KEM-768")?);
    Ok((public_key_bytes(dk.encapsulation_key()), Zeroizing::new(seed.to_vec())))
}

#[cfg(not(feature = "ml-kem"))]
pub fn mlkem768_keypair_from_seed(
    _seed: &[u8],
) -> Result<(Vec<u8>, Zeroizing<Vec<u8>>), SignatureError> {
    Err(SignatureError::InvalidPrivateKey("ML-KEM-768 requires ml-kem or pqc feature".to_string()))
}

#[cfg(feature = "ml-kem")]
pub fn mlkem1024_keypair_from_seed(
    seed: &[u8],
) -> Result<(Vec<u8>, Zeroizing<Vec<u8>>), SignatureError> {
    let dk = DecapsulationKey::<MlKem1024>::from_seed(seed_array(seed, "ML-KEM-1024")?);
    Ok((public_key_bytes(dk.encapsulation_key()), Zeroizing::new(seed.to_vec())))
}

#[cfg(not(feature = "ml-kem"))]
pub fn mlkem1024_keypair_from_seed(
    _seed: &[u8],
) -> Result<(Vec<u8>, Zeroizing<Vec<u8>>), SignatureError> {
    Err(SignatureError::InvalidPrivateKey("ML-KEM-1024 requires ml-kem or pqc feature".to_string()))
}

#[cfg(feature = "ml-kem")]
pub fn derive_mlkem512_public_key(seed_bytes: &[u8]) -> Result<Vec<u8>, SignatureError> {
    let dk = DecapsulationKey::<MlKem512>::from_seed(seed_array(seed_bytes, "ML-KEM-512")?);
    Ok(public_key_bytes(dk.encapsulation_key()))
}

#[cfg(not(feature = "ml-kem"))]
pub fn derive_mlkem512_public_key(_seed_bytes: &[u8]) -> Result<Vec<u8>, SignatureError> {
    Err(SignatureError::InvalidPrivateKey("ML-KEM-512 requires ml-kem or pqc feature".to_string()))
}

#[cfg(feature = "ml-kem")]
pub fn derive_mlkem768_public_key(seed_bytes: &[u8]) -> Result<Vec<u8>, SignatureError> {
    let dk = DecapsulationKey::<MlKem768>::from_seed(seed_array(seed_bytes, "ML-KEM-768")?);
    Ok(public_key_bytes(dk.encapsulation_key()))
}

#[cfg(not(feature = "ml-kem"))]
pub fn derive_mlkem768_public_key(_seed_bytes: &[u8]) -> Result<Vec<u8>, SignatureError> {
    Err(SignatureError::InvalidPrivateKey("ML-KEM-768 requires ml-kem or pqc feature".to_string()))
}

#[cfg(feature = "ml-kem")]
pub fn derive_mlkem1024_public_key(seed_bytes: &[u8]) -> Result<Vec<u8>, SignatureError> {
    let dk = DecapsulationKey::<MlKem1024>::from_seed(seed_array(seed_bytes, "ML-KEM-1024")?);
    Ok(public_key_bytes(dk.encapsulation_key()))
}

#[cfg(not(feature = "ml-kem"))]
pub fn derive_mlkem1024_public_key(_seed_bytes: &[u8]) -> Result<Vec<u8>, SignatureError> {
    Err(SignatureError::InvalidPrivateKey("ML-KEM-1024 requires ml-kem or pqc feature".to_string()))
}

#[cfg(feature = "ml-kem")]
pub fn encapsulate_mlkem512(
    public_key_bytes: &[u8],
) -> Result<(Vec<u8>, Zeroizing<[u8; 32]>), SignatureError> {
    let ek = EncapsulationKey::<MlKem512>::new_from_slice(public_key_bytes).map_err(|_| {
        SignatureError::InvalidPublicKey("Invalid ML-KEM-512 public key".to_string())
    })?;
    encapsulate_with(&ek, "ML-KEM-512")
}

#[cfg(not(feature = "ml-kem"))]
pub fn encapsulate_mlkem512(
    _public_key_bytes: &[u8],
) -> Result<(Vec<u8>, Zeroizing<[u8; 32]>), SignatureError> {
    Err(SignatureError::InvalidPublicKey("ML-KEM-512 requires ml-kem or pqc feature".to_string()))
}

#[cfg(feature = "ml-kem")]
pub fn encapsulate_mlkem768(
    public_key_bytes: &[u8],
) -> Result<(Vec<u8>, Zeroizing<[u8; 32]>), SignatureError> {
    let ek = EncapsulationKey::<MlKem768>::new_from_slice(public_key_bytes).map_err(|_| {
        SignatureError::InvalidPublicKey("Invalid ML-KEM-768 public key".to_string())
    })?;
    encapsulate_with(&ek, "ML-KEM-768")
}

#[cfg(not(feature = "ml-kem"))]
pub fn encapsulate_mlkem768(
    _public_key_bytes: &[u8],
) -> Result<(Vec<u8>, Zeroizing<[u8; 32]>), SignatureError> {
    Err(SignatureError::InvalidPublicKey("ML-KEM-768 requires ml-kem or pqc feature".to_string()))
}

#[cfg(feature = "ml-kem")]
pub fn encapsulate_mlkem1024(
    public_key_bytes: &[u8],
) -> Result<(Vec<u8>, Zeroizing<[u8; 32]>), SignatureError> {
    let ek = EncapsulationKey::<MlKem1024>::new_from_slice(public_key_bytes).map_err(|_| {
        SignatureError::InvalidPublicKey("Invalid ML-KEM-1024 public key".to_string())
    })?;
    encapsulate_with(&ek, "ML-KEM-1024")
}

#[cfg(not(feature = "ml-kem"))]
pub fn encapsulate_mlkem1024(
    _public_key_bytes: &[u8],
) -> Result<(Vec<u8>, Zeroizing<[u8; 32]>), SignatureError> {
    Err(SignatureError::InvalidPublicKey("ML-KEM-1024 requires ml-kem or pqc feature".to_string()))
}

#[cfg(feature = "ml-kem")]
pub fn decapsulate_mlkem512(
    seed_bytes: &[u8],
    ciphertext: &[u8],
) -> Result<Zeroizing<[u8; 32]>, SignatureError> {
    let dk = DecapsulationKey::<MlKem512>::from_seed(seed_array(seed_bytes, "ML-KEM-512")?);
    decapsulate_with(&dk, ciphertext, "ML-KEM-512")
}

#[cfg(not(feature = "ml-kem"))]
pub fn decapsulate_mlkem512(
    _seed_bytes: &[u8],
    _ciphertext: &[u8],
) -> Result<Zeroizing<[u8; 32]>, SignatureError> {
    Err(SignatureError::InvalidPrivateKey("ML-KEM-512 requires ml-kem or pqc feature".to_string()))
}

#[cfg(feature = "ml-kem")]
pub fn decapsulate_mlkem768(
    seed_bytes: &[u8],
    ciphertext: &[u8],
) -> Result<Zeroizing<[u8; 32]>, SignatureError> {
    let dk = DecapsulationKey::<MlKem768>::from_seed(seed_array(seed_bytes, "ML-KEM-768")?);
    decapsulate_with(&dk, ciphertext, "ML-KEM-768")
}

#[cfg(not(feature = "ml-kem"))]
pub fn decapsulate_mlkem768(
    _seed_bytes: &[u8],
    _ciphertext: &[u8],
) -> Result<Zeroizing<[u8; 32]>, SignatureError> {
    Err(SignatureError::InvalidPrivateKey("ML-KEM-768 requires ml-kem or pqc feature".to_string()))
}

#[cfg(feature = "ml-kem")]
pub fn decapsulate_mlkem1024(
    seed_bytes: &[u8],
    ciphertext: &[u8],
) -> Result<Zeroizing<[u8; 32]>, SignatureError> {
    let dk = DecapsulationKey::<MlKem1024>::from_seed(seed_array(seed_bytes, "ML-KEM-1024")?);
    decapsulate_with(&dk, ciphertext, "ML-KEM-1024")
}

#[cfg(not(feature = "ml-kem"))]
pub fn decapsulate_mlkem1024(
    _seed_bytes: &[u8],
    _ciphertext: &[u8],
) -> Result<Zeroizing<[u8; 32]>, SignatureError> {
    Err(SignatureError::InvalidPrivateKey("ML-KEM-1024 requires ml-kem or pqc feature".to_string()))
}

#[cfg(feature = "ml-kem")]
fn seed_array(seed_bytes: &[u8], label: &str) -> Result<ml_kem::Seed, SignatureError> {
    if seed_bytes.len() != ML_KEM_SEED_BYTES {
        return Err(SignatureError::InvalidPrivateKey(format!("Invalid {label} seed length")));
    }
    seed_bytes
        .try_into()
        .map_err(|_| SignatureError::InvalidPrivateKey(format!("Invalid {label} seed length")))
}

#[cfg(feature = "ml-kem")]
fn encapsulate_with<E>(
    ek: &E,
    label: &str,
) -> Result<(Vec<u8>, Zeroizing<[u8; 32]>), SignatureError>
where
    E: Encapsulate,
{
    let (ct, shared) = ek.encapsulate();
    Ok((ct.as_slice().to_vec(), Zeroizing::new(secret_array(shared.as_slice(), label)?)))
}

#[cfg(feature = "ml-kem")]
fn decapsulate_with<D>(
    dk: &D,
    ciphertext: &[u8],
    label: &str,
) -> Result<Zeroizing<[u8; 32]>, SignatureError>
where
    D: Decapsulate,
{
    let shared = dk
        .decapsulate_slice(ciphertext)
        .map_err(|_| SignatureError::InvalidFormat(format!("Invalid {label} ciphertext length")))?;
    Ok(Zeroizing::new(secret_array(shared.as_slice(), label)?))
}

#[cfg(feature = "ml-kem")]
fn public_key_bytes<E>(ek: &E) -> Vec<u8>
where
    E: ml_kem::KeyExport,
{
    ek.to_bytes().as_slice().to_vec()
}

#[cfg(feature = "ml-kem")]
fn secret_array(bytes: &[u8], label: &str) -> Result<[u8; 32], SignatureError> {
    bytes
        .try_into()
        .map_err(|_| SignatureError::InvalidFormat(format!("Invalid {label} shared secret")))
}
