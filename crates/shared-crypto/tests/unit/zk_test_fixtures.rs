// Copyright (c) KanariNetwork, Inc.
// SPDX-License-Identifier: Apache-2.0

//! Shared zkLogin test fixtures: one deterministic RSA-2048 test key and
//! JWT minting helpers for every `#[cfg(test)]` module under
//! `signatures::zk`, instead of a copy per file. Test-only code: the
//! "private" key here is a published constant-seed fixture and must
//! never be used outside tests.

use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};

use kanari_crypto::signatures::zklogin::{JwksDocument, RsaJwk};

/// Deterministic xorshift RNG for reproducible test-key generation
/// (same key every run, no OS entropy, no fixture files).
struct Xor(u64);

impl rsa::rand_core::TryRng for Xor {
    type Error = rsa::rand_core::Infallible;

    fn try_next_u32(&mut self) -> Result<u32, Self::Error> {
        Ok(self.try_next_u64()? as u32)
    }

    fn try_next_u64(&mut self) -> Result<u64, Self::Error> {
        let mut x = self.0 | 1;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        Ok(x)
    }

    fn try_fill_bytes(&mut self, dest: &mut [u8]) -> Result<(), Self::Error> {
        let mut i = 0;
        while i < dest.len() {
            let b = self.try_next_u64()?.to_le_bytes();
            let n = core::cmp::min(8, dest.len() - i);
            dest[i..i + n].copy_from_slice(&b[..n]);
            i += n;
        }
        Ok(())
    }
}

impl rsa::rand_core::TryCryptoRng for Xor {}

/// Generate a fresh RSA-2048 test key from an explicit xorshift seed
/// (deterministic per seed; use a *different* seed for attacker keys).
pub(crate) fn test_rsa_key_with_seed(seed: u64) -> (String, String, Vec<u8>) {
    use rsa::{PrivateKey, pkcs1::EncodeRsaPrivateKey, traits::PublicKeyParts};

    let mut rng = Xor(seed);
    let sk = PrivateKey::new(&mut rng, 2048).unwrap();
    let pk = sk.to_public_key();
    let n = URL_SAFE_NO_PAD.encode(pk.n().to_be_bytes());
    let e = URL_SAFE_NO_PAD.encode(pk.e().to_be_bytes());
    let der = sk.to_pkcs1_der().unwrap().as_bytes().to_vec();
    (n, e, der)
}

/// The shared throwaway RSA-2048 test key as `(n_b64url, e_b64url, pkcs1_der)`.
/// Cached: ~1s keygen runs once per test process.
pub(crate) fn test_rsa_key() -> (String, String, Vec<u8>) {
    static KEY: std::sync::OnceLock<(String, String, Vec<u8>)> = std::sync::OnceLock::new();
    KEY.get_or_init(|| test_rsa_key_with_seed(0xBEEF)).clone()
}

/// JWKS document containing only the shared test key under `kid`.
pub(crate) fn jwks_fixture(kid: &str) -> JwksDocument {
    let (n, e, _) = test_rsa_key();
    JwksDocument {
        keys: vec![RsaJwk {
            kid: Some(kid.to_string()),
            kty: "RSA".to_string(),
            alg: Some("RS256".to_string()),
            n,
            e,
        }],
    }
}

/// Sign a JWT for `kid` from a JSON payload string. The payload is
/// parsed leniently: tests mint structurally-odd claims (empty sub)
/// that must still reach the verifier to prove it rejects them.
#[allow(dead_code)]
pub(crate) fn sign_test_jwt(der: &[u8], kid: &str, payload_json: &str) -> String {
    use jsonwebtoken::{Algorithm, EncodingKey, Header, encode};

    let mut header = Header::new(Algorithm::RS256);
    header.kid = Some(kid.to_string());
    let key = EncodingKey::from_rsa_der(der);
    let claims: serde_json::Value =
        serde_json::from_str(payload_json).unwrap_or(serde_json::Value::Object(Default::default()));
    encode(&header, &claims, &key).unwrap()
}

/// Mint a JWT whose payload bytes are used verbatim (no serde
/// roundtrip): for claims `encode` would normalize away (empty-string
/// `sub` must survive signing so the verifier can reject it).
#[allow(dead_code)]
pub(crate) fn sign_raw_payload_jwt(der: &[u8], kid: &str, payload_json: &str) -> String {
    use jsonwebtoken::{Algorithm, Header};
    use rsa::{
        pkcs1::DecodeRsaPrivateKey,
        pkcs1v15::SigningKey,
        sha2::Sha256,
        signature::{SignatureEncoding, Signer},
    };

    let header = {
        let mut h = Header::new(Algorithm::RS256);
        h.kid = Some(kid.to_string());
        h
    };
    let header_b64 = URL_SAFE_NO_PAD.encode(serde_json::to_vec(&header).unwrap());
    let payload_b64 = URL_SAFE_NO_PAD.encode(payload_json.as_bytes());
    let signing_input = format!("{header_b64}.{payload_b64}");
    let sk = rsa::PrivateKey::from_pkcs1_der(der).unwrap();
    let scheme = SigningKey::<Sha256>::new(sk);
    let sig = scheme.sign(signing_input.as_bytes());
    format!("{signing_input}.{}", URL_SAFE_NO_PAD.encode(sig.to_bytes()))
}
