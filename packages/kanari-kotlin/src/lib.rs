// Copyright (c) KanariNetwork, Inc.
// SPDX-License-Identifier: Apache-2.0

use std::str::FromStr;

use zeroize::Zeroizing;

use kanari_crypto::SUPPORTED_CURVES;
use kanari_crypto::keys::{
    CurveType, KeyPair, generate_keypair, keypair_from_private_key, keypair_from_seed,
};
use kanari_crypto::signatures::{sign_message, verify_signature_with_curve};
use kanari_crypto::{hash_data_blake3, hd_wallet, keys};
use serde::{Deserialize, Serialize};

uniffi::setup_scaffolding!();

/// Error returned across the Kotlin FFI boundary.
///
/// Declared in the UDL as a flat `[Error] enum KanariError { "Message" }`, so
/// the Kotlin binding raises `KanariError.Message(message)` carrying the Rust
/// error text instead of the generic `Unexpected CALL_ERROR`.
#[derive(Debug, uniffi::Error)]
#[uniffi(flat_error)]
pub enum KanariError {
    Message { message: String },
}

impl KanariError {
    fn new(message: impl Into<String>) -> Self {
        Self::Message { message: message.into() }
    }
}

impl std::fmt::Display for KanariError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Message { message } => f.write_str(message),
        }
    }
}

impl std::error::Error for KanariError {}

impl From<String> for KanariError {
    fn from(message: String) -> Self {
        Self::new(message)
    }
}

/// Expose curve names safely for Kotlin/FFI
#[derive(Serialize, Deserialize, Debug, Clone, uniffi::Record)]
pub struct CurveInfo {
    pub name: String,
    pub is_post_quantum: bool,
    pub is_hybrid: bool,
    pub security_level: u8,
}

/// KeyPair data structure safe for FFI transfer. `Debug` is manual and
/// redacts the private key: a derived impl would print the secret if this
/// struct is ever logged with `{:?}` (mirrors `kanari_crypto::Wallet`).
#[derive(Serialize, Deserialize, Clone, uniffi::Record)]
pub struct KeyPairData {
    pub private_key: Vec<u8>, // secret key bytes; callers must zeroize after use
    pub public_key: String,   // hex
    pub address: String,      // 0x...
    pub tagged_address: String, // Curve:0x...
    pub raw_public_key: Vec<u8>, // raw bytes of public key (for PQC verification)
    pub curve_type: String,   // e.g., "K256", "Ed25519Dilithium3"
}

impl std::fmt::Debug for KeyPairData {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("KeyPairData")
            .field("private_key", &"**REDACTED**")
            .field("public_key", &self.public_key)
            .field("address", &self.address)
            .field("tagged_address", &self.tagged_address)
            .field("raw_public_key", &self.raw_public_key)
            .field("curve_type", &self.curve_type)
            .finish()
    }
}

/// Generate a keypair for the specified curve type
#[uniffi::export]
pub fn generate_keypair_api(curve_name: String) -> Result<KeyPairData, KanariError> {
    let curve = parse_curve_type(&curve_name)
        .ok_or_else(|| format!("Unsupported curve type: {}", curve_name))?;

    let kp = generate_keypair(curve).map_err(|e| format!("Key generation failed: {}", e))?;

    Ok(to_keypair_data(&kp, curve))
}

/// Derive a keypair from a mnemonic (BIP39).
///
/// All curves are supported. Derives through the same HD domain and default
/// Kanari path as the wallet/CLI path API, so a mnemonic restored through
/// either entry point yields the same address.
///
/// ## Migration note
///
/// This entry point now uses the HD path domain (`Kanari-HD-v2` at
/// `m/44'/637'/0'/0/0`) instead of the legacy `Kanari-Mnemonic-v2` seed
/// domain. Addresses created with the old domain do not reproduce from the
/// same mnemonic. To restore an old address, derive the BIP39 seed of the
/// mnemonic (empty passphrase) and call [`derive_keypair_from_seed_api`],
/// which keeps the legacy seed derivation.
#[uniffi::export]
pub fn derive_keypair_from_mnemonic(
    mnemonic: Vec<u8>,
    curve_name: String,
) -> Result<KeyPairData, KanariError> {
    // Take ownership into a zeroizing wrapper immediately.
    let mnemonic = Zeroizing::new(
        String::from_utf8(mnemonic).map_err(|_| "Invalid UTF-8 mnemonic".to_string())?,
    );
    let curve = parse_curve_type(&curve_name)
        .ok_or_else(|| format!("Unsupported curve type: {}", curve_name))?;

    let kp = hd_wallet::derive_keypair_from_path(&mnemonic, "", "m/44'/637'/0'/0/0", curve)
        .map_err(|e| format!("Mnemonic derivation failed: {}", e))?;

    Ok(to_keypair_data(&kp, curve))
}

/// Derive a keypair deterministically from raw seed material.
///
/// `seed` must hold at least 64 bytes (e.g. a BIP39 seed). Every curve derives
/// a domain-separated sub-seed from the full seed, so the same seed always
/// reproduces the same keypair for a given curve while different curves get
/// independent key material.
#[uniffi::export]
pub fn derive_keypair_from_seed_api(
    seed: Vec<u8>,
    curve_name: String,
) -> Result<KeyPairData, KanariError> {
    let curve = parse_curve_type(&curve_name)
        .ok_or_else(|| format!("Unsupported curve type: {}", curve_name))?;

    // Same boundary rule as the mnemonic path: seal the seed at once.
    let seed = Zeroizing::new(seed);
    let kp =
        keypair_from_seed(&seed, curve).map_err(|e| format!("Seed derivation failed: {}", e))?;

    Ok(to_keypair_data(&kp, curve))
}

/// Import a keypair from a provided private key
#[uniffi::export]
pub fn import_keypair_from_private_key(
    private_key: Vec<u8>,
    curve_name: String,
) -> Result<KeyPairData, KanariError> {
    let curve = parse_curve_type(&curve_name)
        .ok_or_else(|| format!("Unsupported curve type: {}", curve_name))?;

    let private_key = Zeroizing::new(
        String::from_utf8(private_key).map_err(|_| "Invalid UTF-8 private key".to_string())?,
    );
    let kp = keypair_from_private_key(&private_key, curve)
        .map_err(|e| format!("Private key import failed: {}", e))?;

    Ok(to_keypair_data(&kp, curve))
}

/// Sign a message
#[uniffi::export]
pub fn sign_message_api(
    private_key: Vec<u8>,
    message: Vec<u8>,
    curve_name: String,
) -> Result<Vec<u8>, KanariError> {
    let curve = parse_curve_type(&curve_name)
        .ok_or_else(|| format!("Unsupported curve type: {}", curve_name))?;

    let private_key = Zeroizing::new(
        String::from_utf8(private_key).map_err(|_| "Invalid UTF-8 private key".to_string())?,
    );
    sign_message(&private_key, &message, curve)
        .map_err(|e| KanariError::new(format!("Signing failed: {}", e)))
}

/// Hash data using Blake3
#[uniffi::export]
pub fn blake3_hash_api(data: Vec<u8>) -> Vec<u8> {
    hash_data_blake3(&data)
}

/// Verify a signature
#[uniffi::export]
pub fn verify_signature_api(
    address: String,
    message: Vec<u8>,
    signature: Vec<u8>,
    curve_name: String,
) -> Result<bool, KanariError> {
    let curve = parse_curve_type(&curve_name)
        .ok_or_else(|| format!("Unsupported curve type: {}", curve_name))?;

    verify_signature_with_curve(&address, &message, &signature, curve)
        .map_err(|e| KanariError::new(format!("Verification failed: {}", e)))
}

/// Generate a random mnemonic
#[uniffi::export]
pub fn generate_mnemonic_api(word_count: u32) -> Result<Vec<u8>, KanariError> {
    if word_count != 12 && word_count != 24 {
        return Err(KanariError::new("Only 12 or 24-word mnemonics are supported"));
    }

    keys::generate_mnemonic(word_count as usize)
        .map(|m| m.into_bytes())
        .map_err(|e| KanariError::new(format!("Mnemonic generation failed: {}", e)))
}

/// Derive a keypair from a mnemonic at a specific derivation path.
/// Paths are BIP44-shaped labels bound with `Kanari-HD-v2`; no BIP32 scalar
/// derivation is used for any curve.
#[uniffi::export]
pub fn derive_keypair_from_path_api(
    mnemonic: Vec<u8>,
    derivation_path: String,
    curve_name: String,
) -> Result<KeyPairData, KanariError> {
    let curve = parse_curve_type(&curve_name)
        .ok_or_else(|| format!("Unsupported curve type: {}", curve_name))?;

    let mnemonic = Zeroizing::new(
        String::from_utf8(mnemonic).map_err(|_| "Invalid UTF-8 mnemonic".to_string())?,
    );
    let kp = hd_wallet::derive_keypair_from_path(&mnemonic, "", &derivation_path, curve)
        .map_err(|e| format!("Path derivation failed: {}", e))?;

    Ok(to_keypair_data(&kp, curve))
}

/// Derive multiple addresses from a mnemonic using a path template
#[uniffi::export]
pub fn derive_multiple_addresses_api(
    mnemonic: Vec<u8>,
    path_template: String,
    curve_name: String,
    count: u32,
) -> Result<Vec<KeyPairData>, KanariError> {
    let curve = parse_curve_type(&curve_name)
        .ok_or_else(|| format!("Unsupported curve type: {}", curve_name))?;

    let mnemonic = Zeroizing::new(
        String::from_utf8(mnemonic).map_err(|_| "Invalid UTF-8 mnemonic".to_string())?,
    );
    let keypairs =
        hd_wallet::derive_multiple_addresses(&mnemonic, "", &path_template, curve, count as usize)
            .map_err(|e| format!("HD derivation failed: {}", e))?;

    Ok(keypairs.into_iter().map(|kp| to_keypair_data(&kp, curve)).collect())
}

/// ---- zkLogin (Google OIDC bound to an ephemeral key) ----
///
/// Thin FFI over `kanari_crypto::signatures::zklogin`: nonce binding, JWT
/// verification against a provider JWKS, and v2 address derivation. The
/// OAuth browser dance stays in Kotlin; Rust owns the crypto vectors so
/// both sides can never drift.
/// Verified JWT claims returned to Kotlin.
#[derive(Serialize, Deserialize, Debug, Clone, uniffi::Record)]
pub struct ZkLoginClaimsData {
    pub iss: String,
    pub aud: String,
    pub sub: String,
    pub exp: Option<u64>,
    pub nonce: Option<String>,
}

/// Fresh login material: ephemeral pubkey + randomness + nonce.
///
/// NOTE: no salt here — the address-salt is random per-account secret
/// material from the wallet salt store (`zklogin_generate_salt`, loaded
/// or created after the JWT is known and persisted by the caller).
#[derive(Serialize, Deserialize, Clone, uniffi::Record)]
pub struct ZkLoginNonceData {
    pub ephemeral_pubkey: Vec<u8>,
    pub ephemeral_secret: Vec<u8>,
    pub randomness: Vec<u8>,
    pub max_epoch: u64,
    pub nonce: String,
}

// Manual Debug: `ephemeral_secret` is signing key material; a derived impl
// would print it if this struct is ever logged.
impl std::fmt::Debug for ZkLoginNonceData {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ZkLoginNonceData")
            .field("ephemeral_pubkey", &self.ephemeral_pubkey)
            .field("ephemeral_secret", &"**REDACTED**")
            .field("randomness", &self.randomness)
            .field("max_epoch", &self.max_epoch)
            .field("nonce", &self.nonce)
            .finish()
    }
}

/// Generate ephemeral keypair + randomness and bind them into a nonce.
#[uniffi::export]
pub fn zklogin_prepare_nonce(max_epoch: u64) -> Result<ZkLoginNonceData, KanariError> {
    use kanari_crypto::signatures::zklogin::{
        EphemeralKeypair, compute_nonce, generate_randomness,
    };
    let ephemeral =
        EphemeralKeypair::generate().map_err(|e| format!("ephemeral key failed: {e:?}"))?;
    let randomness = generate_randomness().map_err(|e| format!("randomness failed: {e:?}"))?;
    let pubkey = ephemeral.public_bytes();
    let secret = ephemeral.secret_bytes();
    let nonce = compute_nonce(&pubkey, max_epoch, &randomness);
    Ok(ZkLoginNonceData {
        ephemeral_pubkey: pubkey.to_vec(),
        ephemeral_secret: secret.to_vec(),
        randomness: randomness.to_vec(),
        max_epoch,
        nonce,
    })
}

/// Verify an id_token against a provider JWKS (RS256 + iss/aud/exp + nonce).
#[uniffi::export]
pub fn zklogin_verify_jwt(
    jwt: Vec<u8>,
    jwks_json: String,
    expected_iss: String,
    expected_aud: String,
    expected_nonce: Option<String>,
    now_secs: u64,
) -> Result<ZkLoginClaimsData, KanariError> {
    use kanari_crypto::signatures::zklogin::verify_jwt_with_jwks;
    let jwks: kanari_crypto::signatures::zklogin::JwksDocument =
        serde_json::from_str(&jwks_json).map_err(|e| format!("bad JWKS JSON: {e}"))?;
    let jwt = Zeroizing::new(String::from_utf8(jwt).map_err(|_| "Invalid UTF-8 JWT".to_string())?);
    let claims = verify_jwt_with_jwks(
        &jwt,
        &jwks,
        &expected_iss,
        &expected_aud,
        expected_nonce.as_deref(),
        now_secs,
    )
    .map_err(|e| format!("JWT verification failed: {e:?}"))?;
    let aud = claims.aud.as_vec().first().cloned().unwrap_or_default();
    Ok(ZkLoginClaimsData {
        iss: claims.iss,
        aud,
        sub: claims.sub,
        exp: claims.exp,
        nonce: claims.nonce,
    })
}

/// Derive the canonical v2 zkLogin address (matches chain + Android).
#[uniffi::export]
pub fn zklogin_derive_address(
    iss: String,
    aud: String,
    sub: String,
    salt: Vec<u8>,
) -> Result<String, KanariError> {
    let salt = Zeroizing::new(salt);
    use kanari_crypto::signatures::zklogin::derive_zklogin_address_v2;
    derive_zklogin_address_v2(&iss, &aud, &sub, &salt)
        .map_err(|e| KanariError::new(format!("address derivation failed: {e:?}")))
}

/// Build the opaque `ZkLogin:` transaction signature bundle (v2 JSON).
/// Returns the exact bytes `encode_zklogin_tx_signature` produces so Kotlin
/// just does `sign(hash)` + this call — no manual JSON.
#[uniffi::export]
pub fn zklogin_build_bundle(
    jwt: Vec<u8>,
    jwks_json: String,
    iss: String,
    aud: String,
    salt: Vec<u8>,
    randomness: Vec<u8>,
    ephemeral_pubkey: Vec<u8>,
    ephemeral_sig: Vec<u8>,
    max_epoch: u64,
) -> Result<Vec<u8>, KanariError> {
    let salt = Zeroizing::new(salt);
    use kanari_crypto::signatures::zk_authenticator::{
        JwtAuth, ZkAuthKind, ZkLoginAuthenticator, encode_zklogin_tx_signature,
    };
    use kanari_crypto::signatures::zklogin::JwksDocument;
    let jwt = Zeroizing::new(String::from_utf8(jwt).map_err(|_| "Invalid UTF-8 JWT".to_string())?);
    let jwks: JwksDocument =
        serde_json::from_str(&jwks_json).map_err(|e| format!("bad JWKS JSON: {e}"))?;
    let salt_arr: [u8; 32] =
        salt.as_slice().try_into().map_err(|_| "salt must be 32 bytes".to_string())?;
    let rand_arr: [u8; 32] =
        randomness.try_into().map_err(|_| "randomness must be 32 bytes".to_string())?;
    let auth = ZkLoginAuthenticator {
        ephemeral_pubkey,
        ephemeral_sig,
        max_epoch,
        kind: ZkAuthKind::Jwt(JwtAuth {
            jwt: jwt.to_string(),
            jwks,
            iss,
            aud,
            randomness: rand_arr,
            salt: salt_arr,
        }),
    };
    encode_zklogin_tx_signature(&auth)
        .map_err(|e| KanariError::new(format!("bundle encode failed: {e:?}")))
}

/// Build the opaque `ZkLogin:` PROOF-mode bundle (same wire envelope,
/// `kind: {"Proof": {...}}` instead of JWT).
#[uniffi::export]
#[allow(clippy::too_many_arguments)]
pub fn zklogin_build_proof_bundle(
    vk: Vec<u8>,
    inputs: Vec<u8>,
    randomness: Vec<u8>,
    proof: Vec<u8>,
    expected_address: String,
    ephemeral_pubkey: Vec<u8>,
    ephemeral_sig: Vec<u8>,
    max_epoch: u64,
) -> Result<Vec<u8>, KanariError> {
    use kanari_crypto::signatures::zk_authenticator::{
        ProofAuth, ZkAuthKind, ZkLoginAuthenticator, encode_zklogin_tx_signature,
    };
    let rand_arr: [u8; 32] =
        randomness.try_into().map_err(|_| "randomness must be 32 bytes".to_string())?;
    let auth = ZkLoginAuthenticator {
        ephemeral_pubkey,
        ephemeral_sig,
        max_epoch,
        kind: ZkAuthKind::Proof(ProofAuth {
            vk,
            inputs,
            randomness: Some(rand_arr),
            proof,
            expected_address,
        }),
    };
    encode_zklogin_tx_signature(&auth)
        .map_err(|e| KanariError::new(format!("bundle encode failed: {e:?}")))
}

/// Sign bytes with an ephemeral secret (raw hybrid secret from prepare).
#[uniffi::export]
pub fn zklogin_sign_ephemeral(secret: Vec<u8>, message: Vec<u8>) -> Result<Vec<u8>, KanariError> {
    use kanari_crypto::signatures::zklogin::EphemeralKeypair;
    let kp = EphemeralKeypair::from_secret(&secret).map_err(|e| format!("bad secret: {e:?}"))?;
    kp.sign(&message).map_err(|e| KanariError::new(format!("ephemeral sign failed: {e:?}")))
}

/// Verify an ephemeral hybrid signature.
#[uniffi::export]
pub fn zklogin_verify_ephemeral(
    pubkey: Vec<u8>,
    message: Vec<u8>,
    signature: Vec<u8>,
) -> Result<bool, KanariError> {
    use kanari_crypto::signatures::zklogin::EphemeralKeypair;
    match EphemeralKeypair::verify(&pubkey, &message, &signature) {
        Ok(()) => Ok(true),
        Err(kanari_crypto::signatures::SignatureError::VerificationFailed) => Ok(false),
        Err(e) => Err(KanariError::new(format!("malformed ephemeral input: {e:?}"))),
    }
}

/// Prove session binding (salt/sub + nonce) with a caller-supplied
/// Groth16 proving key. Returns the serialized proof bytes.
#[uniffi::export]
#[allow(clippy::too_many_arguments)]
pub fn zklogin_prove(
    pk_bytes: Vec<u8>,
    iss: String,
    aud: String,
    salt: Vec<u8>,
    sub: String,
    randomness: Vec<u8>,
    ephemeral_pubkey: Vec<u8>,
    max_epoch: u64,
    address: Vec<u8>,
    nonce: Vec<u8>,
) -> Result<Vec<u8>, KanariError> {
    let salt = Zeroizing::new(salt);
    kanari_crypto::signatures::zklogin_circuit::prove_zklogin_binding(
        &pk_bytes,
        iss.as_bytes(),
        aud.as_bytes(),
        &salt,
        sub.as_bytes(),
        &randomness,
        &ephemeral_pubkey,
        max_epoch,
        &address,
        &nonce,
    )
    .map_err(|e| KanariError::new(format!("prove failed: {e:?}")))
}

/// Fresh random 32-byte address salt. Persist it in the wallet salt
/// store (it is a wallet secret — losing it loses the address).
#[uniffi::export]
pub fn zklogin_generate_salt() -> Result<Vec<u8>, KanariError> {
    kanari_crypto::signatures::zklogin::generate_salt()
        .map(|s| s.to_vec())
        .map_err(|e| KanariError::new(format!("salt generation failed: {e:?}")))
}

/// List all supported curves
#[uniffi::export]
pub fn list_supported_curves() -> Vec<CurveInfo> {
    SUPPORTED_CURVES
        .iter()
        .map(|&c| CurveInfo {
            name: c.to_string(),
            is_post_quantum: c.is_post_quantum(),
            is_hybrid: c.is_hybrid(),
            security_level: c.security_level(),
        })
        .collect()
}

// --- Helper Internals ---
fn to_keypair_data(kp: &KeyPair, curve: CurveType) -> KeyPairData {
    let public_key = kp.public_key.clone();
    let raw_public_key =
        hex::decode(kp.pqc_public_key.clone().unwrap_or_else(|| public_key.clone()))
            .unwrap_or_default();

    KeyPairData {
        private_key: kp.private_key.as_str().as_bytes().to_vec(),
        public_key,
        address: kp.address.clone(),
        tagged_address: kp.tagged_address(),
        raw_public_key,
        curve_type: curve.to_string(),
    }
}

fn parse_curve_type(name: &str) -> Option<CurveType> {
    CurveType::from_str(name).ok()
}

#[cfg(test)]
mod zklogin_ffi_tests {
    use super::*;

    /// Cross-language vectors shared with the Android suite and Move tests.
    /// If any of these change, every consumer must update in lockstep.
    const NONCE_FIXTURE_PUBKEY: &str = "c9c14976c337dc491ead1d87c2f4fd471e753f861dbe66a4f239800685d46d2872f605e12adafb432be0a9a302096fcfa428426d353f62e03b9e0179bb3e9d3d666fa5237f4f45a13170c295f45c3a9673bc5b5bd9ff1108791ed5247c1c8549d5bd7e0f06f54e55ff4efd403b3f27662f4b2b639e962b7d100dc50eb12173403639f97fb7945c9f57ba294dc9ac6fb70709fe17b68a09a67413fb6e1d3419af84adbe637752791a60049b85c8078e6c30959f1227476460c35109cc78b6f1c811a52882669104dbecdc739fd950fcde5dba897425e9d2f6a10e4aa0db4eb4bb3a9b2c6085dc007e8f20ccb0901ec61296cd43ecd484b566a69d0837e5182b4113fde2335753b5c4c28390f51246064e7a919b56c44db5976fde4a5be383521936c43d1debd8d7f12c60524aec273d3908a7bb10b5755267fd6513526f20a66bbaee86954733ee14a58c23548f1d6a75e371463c205978d2ccbccdd88cbef5157b71a5de401c6b55e8e6b6acc0353b8e2bd8fe757351e1b67d5b85f80b7e945c90660e779041fc8f411574ba4bfb8b41a2acabcd624c97fbfb78392903179ef1893228ace0f9cd15f2e1b86c7350a038b2b5bcb7d1bee5d64d04b6abaa1f70f732f2ce1a924118837026d8773161537893964b68e08198db22858541b52b64df16f8a303416555b18623d7c47358b2999c1b473f1adf7122bd6d39aa30d43450b45033ef03a99718ffea27f5c9cd880695c921c125be09240973497da9c5eac064b0d85b0fb5edca24c911b7ced29d235b62b745564a8bce2624b3e35a469c2192fcade8c3b073e8985c4374d1b65ccbafbda550b3c172fa5f3d7c855520e635d61de757c4f9aa3075e304f0a75e95630190afa3095ffe64b0fb061a86f983d32ef92e4394b7ed240cf367f40f2f2b44b964b579efadd7640761ff911dac0f3064d18cb547e99d5972bf47860b5fdecd24542bceda928f0fa982d25034fe0908d1faba2fdd2586dfd63b4bc2596dd883de1a7c54bdee932b81a61659505528f25b4c8806db18cee6870eb2579646743e2ee30da27cc1ffaf7e11275b1fede845c1529f556dc68a37e2358cf1cd148ad8f36f928ef938e9d32f8c36601ec1dbb15e45dcfd7c8d81bd2787edb62a2b6cdb20c056ed9ca1f6478dc76a68872d554b943217d90e0dc8678b92959f26cade03a0fa50d741b82847e715fc87ce28557e949c718f18d2c0e97ec9e52a09369823ac724cf46e285a2afdc959a21aa6f02cd43d5fd13af9d31ed3e1ee107939b715b06b336e2221ec49b4d8f03614dcde70417c77d59cd05124584f228c8823cfb985a9507b18bb2d4a9e107ee810cbe838be5c4a892c011786198fd9f69339cb4aba2197bb6db2c29ee1859491e35336d55711cbae7e18a2c42d6b2a3a329c6132890aff8e74b913269646759d29bf6221a3d742bffe72aa02326c445c6b3f2b67ac715d45ac9506247e3ff885853bf0b74881c86351a4ed21509144e53c640d3a1226000ad235477cdc5e107c054a5a56de549877a622f1dbb432a272601318902b81182b118bcb3bb45b292bbcb66d07354873fa993a9ff3baea272611fc05eb20c90828b8f539e163a65f8086671d86ae08950f33b9615d24af77185a34b5916e6c92365ad958c74045b1892c6724324c79800d62ecb62df5de5e47d741419b0389dbaf844841bf71c5885a223c3ed373fd0e865aa331db8e790f1b1ce98486b9c6f9aaba1eecc942aad5890c62c5c9387a1e6b066c4b87bd343c68b7705c205e42f137f98a970a56c60f8145281a7a491c0fbf49856fb4c5ac255fe3ab20a0648414a132fd9a16b1c801671114ae3ffdfd9566fa44b17528bc61aa481afa5987984cb5f95df3a9d6eec6fda134b9cbdfe152003b80f56cefeecb66cef05c9faa1a4e9095ba8c04914e45d6ed5a8b9da886aa79f957ffaa3e1de8bef050e69b6075349d79048bda343cae1e379f9618e6a2b9cc41d00f0bf85cb7663cc6eb6113251d18c6330e5c1af49cbd118e8da8ee63f2e9255b0ab1b657b290574a34e5e864aa7313ed83bc4d4d9c1505318dc3b340fb8970c080d2f4aa1a6890ce7c2b6f5173d13668174d9ebccd099c11023d6b87841619f48b3afb1eea869f46354ee558bdaa5459e03522bff6a493193bd9ff49e78774a5686c2dbdff38fd59f9d2bb3244e35e669d1af30f3345acfa704689715e867257c43f8476df4687a084305a38b765ae23cb704bef35e11da7f6d4aa51e3df07577a5febb919178b7173c5ed70dd024f95380daa7f51d4a50e22850a073922866f8fbe350cbc9db6e192141626f244dbee20b0b34119893d384f1df77df3c113c3caffed6fc2e851147f264532b555aa8ee811c5d9de62177d366d9bfe42f0b3d8e0ba33ec15c6d68d301c88b92c5773c555f7f71f467bff61ccd9356e305297ccda85e625974992634ae87204d460ad6f373cb5dca41a66eca531f745e982da35e527de0383c9aee98755701c2c5e20a8a5ea042d0bdc33ce6de1aa83a048907ee92b04736e0087d0ebc9879b4dc51ba40984644ec19cf97a119afd64d7b656cd7a909332fffe2fa78b13a153d15d06c49bafcbd6cd0e7b5ea77a95bd915124f16e4bab486c5ed07920eb54b192110114869a1328065f45de97df5cc5ee915cca0a7eb347948d8b907ccc915db1134631dee63cb07ec29ba2b8a3653f5bec122372b7c43b9b1a979f49b56748b429f06e4cd6d9f40b9d89779a9ef1f97f8ca3c8fd0fc05a31df9d4cfa21a23a29aba6349c78d451a1ef6ac296d3";
    const NONCE_FIXTURE_RAND: &str =
        "0707070707070707070707070707070707070707070707070707070707070707";
    const NONCE_FIXTURE_EXPECTED: &str =
        "00ff1f4f7783920d268e095b16a30e16cd8ff33b865cbf5bac7e30d9f0eedc1e";
    const ADDR_FIXTURE_EXPECTED: &str =
        "0x3bc27fa23ddd2177cb1914572052272ce060182745a576019095c05a70971181";
    #[test]
    fn ffi_vectors_match_chain() {
        use kanari_crypto::signatures::zklogin::compute_nonce;
        let pubkey = hex::decode(NONCE_FIXTURE_PUBKEY).unwrap();
        let rand = hex::decode(NONCE_FIXTURE_RAND).unwrap();
        assert_eq!(compute_nonce(&pubkey, 1000, &rand), NONCE_FIXTURE_EXPECTED);
        let salt = hex::decode("0909090909090909090909090909090909090909090909090909090909090909")
            .unwrap();
        let addr = zklogin_derive_address(
            "https://accounts.google.com".into(),
            "kanari-test-client".into(),
            "1234".into(),
            salt,
        )
        .unwrap();
        assert_eq!(addr, ADDR_FIXTURE_EXPECTED);
    }

    #[test]
    fn ffi_generate_salt_is_random() {
        let a = zklogin_generate_salt().unwrap();
        let b = zklogin_generate_salt().unwrap();
        assert_eq!(a.len(), 32);
        assert_ne!(a, b);
        // A generated salt feeds address derivation end to end via FFI.
        let addr = zklogin_derive_address(
            "https://accounts.google.com".into(),
            "kanari-test-client".into(),
            "1234".into(),
            a,
        )
        .unwrap();
        assert!(addr.starts_with("0x") && addr.len() == 66);
    }

    #[test]
    fn ffi_prepare_sign_verify_roundtrip() {
        let prep = zklogin_prepare_nonce(1000).unwrap();
        assert_eq!(prep.ephemeral_pubkey.len(), 1984);
        assert_eq!(prep.ephemeral_secret.len(), 64);
        assert_eq!(prep.randomness.len(), 32);
        // Nonce re-derives from its own parts.
        use kanari_crypto::signatures::zklogin::compute_nonce;
        assert_eq!(compute_nonce(&prep.ephemeral_pubkey, 1000, &prep.randomness), prep.nonce);
        let msg = b"kanari kotlin ffi";
        let sig = zklogin_sign_ephemeral(prep.ephemeral_secret.clone(), msg.to_vec()).unwrap();
        assert_eq!(sig.len(), 3375);
        assert!(zklogin_verify_ephemeral(prep.ephemeral_pubkey, msg.to_vec(), sig).unwrap());
        // Tampered message fails (false, not error).
        let sig2 = zklogin_sign_ephemeral(prep.ephemeral_secret, msg.to_vec()).unwrap();
        assert!(
            !zklogin_verify_ephemeral(
                zklogin_prepare_nonce(1000).unwrap().ephemeral_pubkey,
                msg.to_vec(),
                sig2
            )
            .unwrap_or(true)
        );
    }

    #[test]
    fn ffi_rejects_bad_inputs() {
        assert!(zklogin_derive_address("".into(), "a".into(), "b".into(), vec![0u8; 32]).is_err());
        assert!(zklogin_derive_address("i".into(), "a".into(), "b".into(), vec![0u8; 16]).is_err());
        assert!(zklogin_sign_ephemeral(vec![0u8; 16], b"m".to_vec()).is_err());
        assert!(
            zklogin_verify_jwt("bad".into(), "{}".into(), "i".into(), "a".into(), None, 0).is_err()
        );
    }
}

#[cfg(test)]
mod keypair_data_debug_tests {
    use super::*;

    #[test]
    fn keypair_data_debug_never_prints_private_key() {
        let data = KeyPairData {
            private_key: b"SECRET-KEY-MATERIAL-DO-NOT-LOG".to_vec(),
            public_key: "pub-hex".to_string(),
            address: "0xabc".to_string(),
            tagged_address: "K256:0xabc".to_string(),
            raw_public_key: vec![1, 2, 3],
            curve_type: "K256".to_string(),
        };
        let rendered = format!("{data:?}");
        assert!(
            !rendered.contains("SECRET-KEY-MATERIAL-DO-NOT-LOG"),
            "Debug leaked secret: {rendered}"
        );
        assert!(rendered.contains("**REDACTED**"), "Debug must redact: {rendered}");
        assert!(rendered.contains("pub-hex"), "non-secret fields still print: {rendered}");
    }
}

#[cfg(test)]
mod zklogin_nonce_debug_tests {
    use super::*;

    #[test]
    fn zklogin_nonce_debug_never_prints_ephemeral_secret() {
        let data = ZkLoginNonceData {
            ephemeral_pubkey: vec![1, 2, 3],
            ephemeral_secret: vec![0xEE; 32],
            randomness: vec![9; 16],
            max_epoch: 42,
            nonce: "nonce-xyz".to_string(),
        };
        let rendered = format!("{data:?}");
        assert!(!rendered.contains("238"), "Debug leaked secret bytes: {rendered}");
        assert!(rendered.contains("**REDACTED**"), "Debug must redact: {rendered}");
        assert!(rendered.contains("nonce-xyz"), "non-secret fields still print: {rendered}");
    }
}

#[cfg(test)]
mod kanari_error_tests {
    use super::*;

    #[test]
    fn error_display_preserves_the_rust_message() {
        let error: KanariError = "Signing failed: boom".to_string().into();
        assert_eq!(error.to_string(), "Signing failed: boom");
        assert!(
            matches!(error, KanariError::Message { .. }),
            "the flat UDL error has exactly one wire variant"
        );
    }
}
