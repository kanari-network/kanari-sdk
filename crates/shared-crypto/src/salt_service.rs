// Copyright (c) KanariNetwork, Inc.
// SPDX-License-Identifier: Apache-2.0

//! Salt service (Sui/Enoki-style derived salts): after Google login
//! the service derives the per-account salt as
//! `HMAC-SHA256(master_key, domain || len||iss || len||aud || len||sub)`
//! so the same identity yields the same address on any device with no
//! per-user database at all.
//!
//! Trust model (read before enabling): the master key is everything —
//! whoever holds it can derive every served account's salt and, with
//! its claims, forge proof-mode bundles. The service also sees each
//! user's JWT at request time. This trades the local-only salt store's
//! "lose the device, lose the address" for a custodial trust
//! assumption concentrated in the master key: protect it like Sui's
//! salt-server seed (KMS/HSM, single hardened host, never log it).
//! Deployments that must not trust an operator should keep salts
//! device-local only.
//!
//! Replay resistance: a request is accepted only when BOTH hold:
//! 1. the JWT verifies against the chain-pinned JWKS with an
//!    allow-listed `iss`/`aud`, and its `nonce` claim equals
//!    `compute_nonce(ephemeral_pubkey, max_epoch, randomness)`; and
//! 2. `ephemeral_sig` is a valid signature by that ephemeral key over
//!    [`salt_service_signing_message`] (domain-separated SHA-256 of the
//!    JWT). A stolen JWT alone is useless: the thief has neither the
//!    session ephemeral secret nor the session randomness.

use sha2::{Digest, Sha256};

use kanari_crypto::SignatureError;
use kanari_crypto::signatures::zklogin::{
    EphemeralKeypair, JwksDocument, compute_nonce, verify_jwt_with_jwks,
};

/// Domain separator for the ephemeral-signature message.
pub const SALT_SERVICE_SIGNING_DOMAIN: &[u8] = b"kanari-salt-service-v1";
/// Domain separator for the identity lookup key.
pub const SALT_IDENTITY_DOMAIN: &[u8] = b"kanari-salt-identity-v1";
/// Domain separator for derived salts (HMAC message prefix).
pub const SALT_DERIVE_DOMAIN: &[u8] = b"kanari-salt-derive-v1";

/// Message the wallet's ephemeral key signs to prove possession when
/// fetching a salt: `SHA256(domain || 0x00 || jwt)`.
#[must_use]
pub fn salt_service_signing_message(jwt: &str) -> [u8; 32] {
    let mut hasher = Sha256::new();
    hasher.update(SALT_SERVICE_SIGNING_DOMAIN);
    hasher.update([0u8]);
    hasher.update(jwt.as_bytes());
    hasher.finalize().into()
}

/// Opaque lookup key for one `(iss, aud, sub)` identity:
/// `SHA256(domain || len64le(iss)||iss || len64le(aud)||aud || len64le(sub)||sub)`.
/// Length-prefixed so field boundaries can never be smuggled across.
#[must_use]
pub fn salt_identity_key(iss: &str, aud: &str, sub: &str) -> [u8; 32] {
    let mut hasher = Sha256::new();
    hasher.update(SALT_IDENTITY_DOMAIN);
    for field in [iss, aud, sub] {
        hasher.update((field.len() as u64).to_le_bytes());
        hasher.update(field.as_bytes());
    }
    hasher.finalize().into()
}

/// One authenticated salt request. All byte fields are raw (callers
/// decode hex at their transport boundary).
#[derive(Clone)]
pub struct SaltServiceRequest {
    /// Compact JWS from the OAuth login.
    pub jwt: String,
    /// Hybrid ephemeral public key (1984 bytes) bound in the JWT nonce.
    pub ephemeral_pubkey: Vec<u8>,
    /// Session randomness (32 bytes) used in the nonce preimage.
    pub randomness: [u8; 32],
    /// Session epoch bound used in the nonce preimage.
    pub max_epoch: u64,
    /// Ephemeral signature over [`salt_service_signing_message`].
    pub ephemeral_sig: Vec<u8>,
}

impl std::fmt::Debug for SaltServiceRequest {
    /// Redacts the bearer JWT: the request may end up in an error or debug log,
    /// and a logged JWT replays verbatim (the salt service keeps no replay
    /// cache) until it expires.
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("SaltServiceRequest")
            .field("jwt", &"<redacted>")
            .field("ephemeral_pubkey_len", &self.ephemeral_pubkey.len())
            .field("randomness", &"<redacted>")
            .field("max_epoch", &self.max_epoch)
            .field("ephemeral_sig_len", &self.ephemeral_sig.len())
            .finish()
    }
}

/// Derive an account salt from the master key and JWT identity:
/// `HMAC-SHA256(master_key, "kanari-salt-derive-v1" || BE64(len)||iss
/// || BE64(len)||aud || BE64(len)||sub)`. Stateless by design — no
/// per-user storage, and unforgeable without the master key even
/// though every input except the key is public.
#[must_use]
pub fn derive_salt(master_key: &[u8; 32], iss: &str, aud: &str, sub: &str) -> [u8; 32] {
    fn hmac_sha256(key: &[u8; 32], msg: &[u8]) -> [u8; 32] {
        let mut ipad = [0x36u8; 64];
        let mut opad = [0x5cu8; 64];
        for i in 0..32 {
            ipad[i] ^= key[i];
            opad[i] ^= key[i];
        }
        let mut inner = Sha256::new();
        inner.update(ipad);
        inner.update(msg);
        let mut inner_hash = inner.finalize();
        let mut outer = Sha256::new();
        outer.update(opad);
        outer.update(inner_hash);
        let result = outer.finalize().into();
        // The pads are the key XOR public constants: key-equivalent material
        // must not be left on the stack.
        zeroize::Zeroize::zeroize(&mut ipad);
        zeroize::Zeroize::zeroize(&mut opad);
        zeroize::Zeroize::zeroize(&mut inner_hash);
        result
    }
    let mut msg =
        Vec::with_capacity(SALT_DERIVE_DOMAIN.len() + 24 + iss.len() + aud.len() + sub.len());
    msg.extend_from_slice(SALT_DERIVE_DOMAIN);
    for part in [iss.as_bytes(), aud.as_bytes(), sub.as_bytes()] {
        msg.extend_from_slice(&(part.len() as u64).to_be_bytes());
        msg.extend_from_slice(part);
    }
    hmac_sha256(master_key, &msg)
}

/// Operator-side salt deriver. Holds only the master key; salts are
/// derived on demand and never stored.
pub struct SaltService {
    master_key: zeroize::Zeroizing<[u8; 32]>,
}

impl SaltService {
    /// Build from the operator master key (32 random bytes, injected
    /// from KMS/HSM/env at node startup — never persisted by us).
    #[must_use]
    pub fn new(master_key: [u8; 32]) -> Self {
        Self { master_key: zeroize::Zeroizing::new(master_key) }
    }

    /// Verify the request end-to-end, then return the identity's
    /// derived salt.
    pub fn resolve_salt(
        &self,
        req: &SaltServiceRequest,
        pinned_jwks: &JwksDocument,
        allowed_issuers: &[String],
        allowed_audiences: &[String],
        now_unix_secs: u64,
        current_epoch: u64,
    ) -> Result<[u8; 32], SignatureError> {
        if allowed_issuers.is_empty() || allowed_audiences.is_empty() {
            return Err(SignatureError::VerificationFailed);
        }
        // The ephemeral key is bound to `max_epoch`: an expired session must
        // not be replayable just because the JWT has not expired yet.
        if req.max_epoch < current_epoch {
            return Err(SignatureError::VerificationFailed);
        }
        // (0) Possession of the ephemeral secret bound in the nonce, before the
        // expensive issuer×audience RS256 loop: this check is cheap and does
        // not depend on the claims.
        let msg = salt_service_signing_message(&req.jwt);
        // laza's ephemeral helper uses non-strict Ed25519 verification. Reject
        // weak/small-order keys here so a forged possession signature cannot
        // ride on a degenerate public key.
        // The zkLogin ephemeral key is hybrid Ed25519 + ML-DSA-65: only the
        // first 32 bytes are the Ed25519 public key. laza verifies both halves
        // and the full length; here we add the strict/weak-key check it lacks.
        let ed25519_bytes: [u8; 32] = req
            .ephemeral_pubkey
            .get(..32)
            .and_then(|bytes| bytes.try_into().ok())
            .ok_or(SignatureError::VerificationFailed)?;
        let verifying_key = ed25519_dalek::VerifyingKey::from_bytes(&ed25519_bytes)
            .map_err(|_| SignatureError::VerificationFailed)?;
        if verifying_key.is_weak() {
            return Err(SignatureError::VerificationFailed);
        }
        EphemeralKeypair::verify(&req.ephemeral_pubkey, &msg, &req.ephemeral_sig)?;

        // (1) JWT against chain-pinned keys, nonce bound to this session.
        let expected_nonce = compute_nonce(&req.ephemeral_pubkey, req.max_epoch, &req.randomness);
        let mut verified = None;
        'outer: for iss in allowed_issuers {
            for aud in allowed_audiences {
                if let Ok(claims) = verify_jwt_with_jwks(
                    &req.jwt,
                    pinned_jwks,
                    iss,
                    aud,
                    Some(&expected_nonce),
                    now_unix_secs,
                ) {
                    // Keep the (issuer, audience) pair that was actually
                    // verified: the token's `aud` may be an array and its
                    // first element is not necessarily the allow-listed one.
                    verified = Some((claims, aud.clone()));
                    break 'outer;
                }
            }
        }
        let (claims, aud) = verified.ok_or(SignatureError::VerificationFailed)?;

        // (2) Derive deterministically from the master key (stateless), from
        // the audience that was verified - never a client-chosen array order.
        Ok(derive_salt(&self.master_key, &claims.iss, &aud, &claims.sub))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ISS: &str = "https://accounts.google.com";
    const AUD: &str = "kanari-test-client";
    const SUB: &str = "1234";
    const MAX_EPOCH: u64 = 1000;

    fn fixture_jwks() -> JwksDocument {
        crate::test_fixtures::jwks_fixture("salt-test-1")
    }

    fn fixture_request() -> (SaltServiceRequest, EphemeralKeypair) {
        let kp = EphemeralKeypair::from_seed(&[42u8; 64]).unwrap();
        let randomness = [7u8; 32];
        let nonce = compute_nonce(&kp.public_bytes(), MAX_EPOCH, &randomness);
        let (_, _, der) = crate::test_fixtures::test_rsa_key();
        let mut header = jsonwebtoken::Header::new(jsonwebtoken::Algorithm::RS256);
        header.kid = Some("salt-test-1".to_string());
        let jwt = jsonwebtoken::encode(
            &header,
            &serde_json::json!({
                "iss": ISS, "aud": AUD, "sub": SUB, "exp": 2_000_000_000u64, "nonce": nonce,
            }),
            &jsonwebtoken::EncodingKey::from_rsa_der(&der),
        )
        .unwrap();
        let msg = salt_service_signing_message(&jwt);
        let sig = kp.sign(&msg).unwrap();
        (
            SaltServiceRequest {
                jwt,
                ephemeral_pubkey: kp.public_bytes(),
                randomness,
                max_epoch: MAX_EPOCH,
                ephemeral_sig: sig,
            },
            kp,
        )
    }

    fn fixture_service() -> SaltService {
        SaltService::new([3u8; 32])
    }

    #[test]
    fn resolve_derives_stable_salt_across_instances() {
        let jwks = fixture_jwks();
        let (req, _) = fixture_request();
        let issuers = vec![ISS.to_string()];
        let audiences = vec![AUD.to_string()];
        let svc = fixture_service();

        let salt1 = svc.resolve_salt(&req, &jwks, &issuers, &audiences, 1_000_000, 0).unwrap();
        let salt2 = svc.resolve_salt(&req, &jwks, &issuers, &audiences, 1_000_000, 0).unwrap();
        assert_eq!(salt1, salt2);
        // Stateless derivation: a fresh service with the same master key
        // derives the identical salt (any-device recovery).
        let svc2 = fixture_service();
        assert_eq!(
            salt1,
            svc2.resolve_salt(&req, &jwks, &issuers, &audiences, 1_000_000, 0).unwrap()
        );
        // And it equals the documented HMAC derivation exactly.
        assert_eq!(salt1, derive_salt(&[3u8; 32], ISS, AUD, SUB));
    }

    #[test]
    fn wrong_master_key_derives_a_different_salt() {
        let jwks = fixture_jwks();
        let (req, _) = fixture_request();
        let issuers = vec![ISS.to_string()];
        let audiences = vec![AUD.to_string()];
        let svc = fixture_service();
        let salt = svc.resolve_salt(&req, &jwks, &issuers, &audiences, 1_000_000, 0).unwrap();
        let wrong = SaltService::new([4u8; 32]);
        let other = wrong.resolve_salt(&req, &jwks, &issuers, &audiences, 1_000_000, 0).unwrap();
        assert_ne!(salt, other, "salt must be unforgeable without the master key");
    }

    #[test]
    fn tamper_axes_all_fail_closed() {
        let jwks = fixture_jwks();
        let (req, kp) = fixture_request();
        let issuers = vec![ISS.to_string()];
        let audiences = vec![AUD.to_string()];
        let svc = fixture_service();

        // Wrong ephemeral signature (signed a different message).
        let mut bad_sig = req.clone();
        bad_sig.ephemeral_sig = kp.sign(b"not the salt message").unwrap();
        assert!(svc.resolve_salt(&bad_sig, &jwks, &issuers, &audiences, 1_000_000, 0).is_err());

        // Wrong randomness => nonce claim mismatch.
        let mut bad_rand = req.clone();
        bad_rand.randomness = [8u8; 32];
        assert!(svc.resolve_salt(&bad_rand, &jwks, &issuers, &audiences, 1_000_000, 0).is_err());

        // Wrong epoch => nonce mismatch.
        let mut bad_epoch = req.clone();
        bad_epoch.max_epoch = MAX_EPOCH + 1;
        assert!(svc.resolve_salt(&bad_epoch, &jwks, &issuers, &audiences, 1_000_000, 0).is_err());

        // Tampered JWT payload byte => RS256 verification fails.
        let mut bad_jwt = req.clone();
        let mut jwt_chars: Vec<char> = bad_jwt.jwt.chars().collect();
        let pos = jwt_chars.len() / 2;
        jwt_chars[pos] = if jwt_chars[pos] == 'A' { 'B' } else { 'A' };
        bad_jwt.jwt = jwt_chars.into_iter().collect();
        assert!(svc.resolve_salt(&bad_jwt, &jwks, &issuers, &audiences, 1_000_000, 0).is_err());

        // Non-allow-listed audience.
        let other_aud = vec!["someone-elses-client".to_string()];
        assert!(svc.resolve_salt(&req, &jwks, &issuers, &other_aud, 1_000_000, 0).is_err());

        // The honest request still resolves after every failing axis.
        assert!(svc.resolve_salt(&req, &jwks, &issuers, &audiences, 1_000_000, 0).is_ok());
    }

    #[test]
    fn identity_key_is_domain_separated_and_field_bound() {
        let a = salt_identity_key(ISS, AUD, SUB);
        assert_ne!(a, salt_identity_key(ISS, AUD, "12345"));
        assert_ne!(a, salt_identity_key(ISS, "kanari-test-clientx", SUB));
        // Boundary smuggling: ("ab","c") vs ("a","bc") must differ.
        assert_ne!(salt_identity_key("ab", "c", SUB), salt_identity_key("a", "bc", SUB));
    }
}
