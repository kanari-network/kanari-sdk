// Copyright (c) KanariNetwork, Inc.
// SPDX-License-Identifier: Apache-2.0

use std::str::FromStr;

use zeroize::Zeroizing;

use kanari_crypto::SUPPORTED_CURVES;
use kanari_crypto::keys::{
    CurveType, KeyPair, generate_keypair, keypair_from_mnemonic, keypair_from_private_key,
    keypair_from_seed,
};
use kanari_crypto::signatures::{sign_message, verify_signature_with_curve};
use kanari_crypto::{hash_data_blake3, hd_wallet, keys};
use serde::{Deserialize, Serialize};

/// Expose curve names safely for Dart
#[derive(Serialize, Deserialize, Debug)]
pub struct CurveInfo {
    pub name: String,
    pub is_post_quantum: bool,
    pub is_hybrid: bool,
    pub security_level: u8,
}

/// KeyPair data structure safe for FFI transfer. `Debug` is manual and
/// redacts the private key: a derived impl would print the secret if this
/// struct is ever logged with `{:?}` (mirrors `kanari_crypto::Wallet`).
#[derive(Serialize, Deserialize)]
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
pub fn generate_keypair_api(curve_name: String) -> Result<KeyPairData, String> {
    let curve = parse_curve_type(&curve_name)
        .ok_or_else(|| format!("Unsupported curve type: {}", curve_name))?;

    let kp = generate_keypair(curve).map_err(|e| format!("Key generation failed: {}", e))?;

    Ok(to_keypair_data(&kp, curve))
}

/// Derive a keypair from a mnemonic (BIP39).
///
/// All curves are supported. Every curve derives a sub-seed under the unified
/// `Kanari-Mnemonic-v2` domain with a per-curve label, so one mnemonic never
/// reuses raw seed or legacy BIP32 material across curves. Changing a domain
/// invalidates old addresses.
pub fn derive_keypair_from_mnemonic(
    mnemonic: Vec<u8>,
    curve_name: String,
) -> Result<KeyPairData, String> {
    // Take ownership into a zeroizing wrapper immediately: the mnemonic
    // must not linger in this frame's plain allocation after return.
    let mnemonic = Zeroizing::new(
        String::from_utf8(mnemonic).map_err(|_| "Invalid UTF-8 mnemonic".to_string())?,
    );
    let curve = parse_curve_type(&curve_name)
        .ok_or_else(|| format!("Unsupported curve type: {}", curve_name))?;

    let kp = keypair_from_mnemonic(&mnemonic, curve)
        .map_err(|e| format!("Mnemonic derivation failed: {}", e))?;

    Ok(to_keypair_data(&kp, curve))
}

/// Derive a keypair deterministically from raw seed material.
///
/// `seed` must hold at least 64 bytes (e.g. a BIP39 seed). Every curve derives
/// a domain-separated sub-seed from the full seed, so the same seed always
/// reproduces the same keypair for a given curve while different curves get
/// independent key material.
pub fn derive_keypair_from_seed_api(
    seed: Vec<u8>,
    curve_name: String,
) -> Result<KeyPairData, String> {
    let curve = parse_curve_type(&curve_name)
        .ok_or_else(|| format!("Unsupported curve type: {}", curve_name))?;

    // Same boundary rule as the mnemonic path: seal the seed at once.
    let seed = Zeroizing::new(seed);
    let kp =
        keypair_from_seed(&seed, curve).map_err(|e| format!("Seed derivation failed: {}", e))?;

    Ok(to_keypair_data(&kp, curve))
}

/// Import a keypair from a provided private key
pub fn import_keypair_from_private_key(
    private_key: Vec<u8>,
    curve_name: String,
) -> Result<KeyPairData, String> {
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
pub fn sign_message_api(
    private_key: Vec<u8>,
    message: Vec<u8>,
    curve_name: String,
) -> Result<Vec<u8>, String> {
    let curve = parse_curve_type(&curve_name)
        .ok_or_else(|| format!("Unsupported curve type: {}", curve_name))?;

    let private_key = Zeroizing::new(
        String::from_utf8(private_key).map_err(|_| "Invalid UTF-8 private key".to_string())?,
    );
    sign_message(&private_key, &message, curve).map_err(|e| format!("Signing failed: {}", e))
}

/// Hash data using Blake3
pub fn blake3_hash_api(data: Vec<u8>) -> Vec<u8> {
    hash_data_blake3(&data)
}

/// Verify a signature
pub fn verify_signature_api(
    address: String,
    message: Vec<u8>,
    signature: Vec<u8>,
    curve_name: String,
) -> Result<bool, String> {
    let curve = parse_curve_type(&curve_name)
        .ok_or_else(|| format!("Unsupported curve type: {}", curve_name))?;

    verify_signature_with_curve(&address, &message, &signature, curve)
        .map_err(|e| format!("Verification failed: {}", e))
}

/// Generate a random mnemonic
pub fn generate_mnemonic_api(word_count: usize) -> Result<Vec<u8>, String> {
    if word_count != 12 && word_count != 24 {
        return Err("Only 12 or 24-word mnemonics are supported".to_string());
    }

    keys::generate_mnemonic(word_count)
        .map(|m| m.into_bytes())
        .map_err(|e| format!("Mnemonic generation failed: {}", e))
}

/// Derive a keypair from a mnemonic at a specific derivation path.
/// Paths are BIP44-shaped labels bound with `Kanari-HD-v2`; no BIP32 scalar
/// derivation is used for any curve.
pub fn derive_keypair_from_path_api(
    mnemonic: Vec<u8>,
    derivation_path: String,
    curve_name: String,
) -> Result<KeyPairData, String> {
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
pub fn derive_multiple_addresses_api(
    mnemonic: Vec<u8>,
    path_template: String,
    curve_name: String,
    count: usize,
) -> Result<Vec<KeyPairData>, String> {
    let curve = parse_curve_type(&curve_name)
        .ok_or_else(|| format!("Unsupported curve type: {}", curve_name))?;
    let mnemonic = Zeroizing::new(
        String::from_utf8(mnemonic).map_err(|_| "Invalid UTF-8 mnemonic".to_string())?,
    );
    let keypairs =
        hd_wallet::derive_multiple_addresses(&mnemonic, "", &path_template, curve, count)
            .map_err(|e| format!("HD derivation failed: {}", e))?;

    Ok(keypairs.into_iter().map(|kp| to_keypair_data(&kp, curve)).collect())
}

/// zkLogin nonce material: ephemeral pubkey + randomness + nonce.
///
/// NOTE: no salt here — the address-salt is random per-account secret
/// material from the wallet salt store (`zklogin_generate_salt`, loaded
/// or created after the JWT is known and persisted by the caller).
#[derive(Serialize, Deserialize, Clone)]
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

/// Verified JWT claims needed for zkLogin.
#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct ZkLoginClaimsData {
    pub iss: String,
    pub aud: String,
    pub sub: String,
    pub exp: Option<u64>,
    pub nonce: Option<String>,
}

/// Generate ephemeral keypair + randomness and bind them into a nonce.
pub fn zklogin_prepare_nonce(max_epoch: u64) -> Result<ZkLoginNonceData, String> {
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
pub fn zklogin_verify_jwt(
    jwt: Vec<u8>,
    jwks_json: String,
    expected_iss: String,
    expected_aud: String,
    expected_nonce: Option<String>,
    now_secs: u64,
) -> Result<ZkLoginClaimsData, String> {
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
pub fn zklogin_derive_address(
    iss: String,
    aud: String,
    sub: String,
    salt: Vec<u8>,
) -> Result<String, String> {
    let salt = Zeroizing::new(salt);
    use kanari_crypto::signatures::zklogin::derive_zklogin_address_v2;
    derive_zklogin_address_v2(&iss, &aud, &sub, &salt)
        .map_err(|e| format!("address derivation failed: {e:?}"))
}

/// Build the opaque `ZkLogin:` transaction signature bundle (v2 JSON).
/// Returns the exact bytes `encode_zklogin_tx_signature` produces.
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
) -> Result<Vec<u8>, String> {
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
    encode_zklogin_tx_signature(&auth).map_err(|e| format!("bundle encode failed: {e:?}"))
}

/// Build the opaque `ZkLogin:` PROOF-mode bundle (same wire envelope,
/// `kind: {"Proof": {...}}` instead of JWT).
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
) -> Result<Vec<u8>, String> {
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
    encode_zklogin_tx_signature(&auth).map_err(|e| format!("bundle encode failed: {e:?}"))
}

/// Sign bytes with an ephemeral secret (raw hybrid secret from prepare).
pub fn zklogin_sign_ephemeral(secret: Vec<u8>, message: Vec<u8>) -> Result<Vec<u8>, String> {
    use kanari_crypto::signatures::zklogin::EphemeralKeypair;
    let kp = EphemeralKeypair::from_secret(&secret).map_err(|e| format!("bad secret: {e:?}"))?;
    kp.sign(&message).map_err(|e| format!("ephemeral sign failed: {e:?}"))
}

/// Verify an ephemeral hybrid signature.
pub fn zklogin_verify_ephemeral(
    pubkey: Vec<u8>,
    message: Vec<u8>,
    signature: Vec<u8>,
) -> Result<bool, String> {
    use kanari_crypto::signatures::zklogin::EphemeralKeypair;
    match EphemeralKeypair::verify(&pubkey, &message, &signature) {
        Ok(()) => Ok(true),
        Err(kanari_crypto::signatures::SignatureError::VerificationFailed) => Ok(false),
        Err(e) => Err(format!("malformed ephemeral input: {e:?}")),
    }
}

/// Prove session binding (salt/sub + nonce) with a caller-supplied
/// Groth16 proving key. Returns the serialized proof bytes.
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
) -> Result<Vec<u8>, String> {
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
    .map_err(|e| format!("prove failed: {e:?}"))
}

/// Fresh random 32-byte address salt. Persist it in the wallet salt
/// store (it is a wallet secret — losing it loses the address).
pub fn zklogin_generate_salt() -> Result<Vec<u8>, String> {
    kanari_crypto::signatures::zklogin::generate_salt()
        .map(|s| s.to_vec())
        .map_err(|e| format!("salt generation failed: {e:?}"))
}

/// List all supported curves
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
