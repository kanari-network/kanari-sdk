// Copyright (c) KanariNetwork, Inc.
// SPDX-License-Identifier: Apache-2.0

//! zkLogin (Sui-style) — Phase 1+2: JWT claims, address derivation,
//! ephemeral keys, nonce binding.
//!
//! Sui zkLogin flow (what we are building toward):
//! 1. User logs in with Google (or any OIDC provider) and gets a JWT with
//!    claims `iss` (issuer), `aud` (audience = client ID), `sub` (subject).
//! 2. Client picks a random `salt` (user secret) and derives a zkLogin
//!    address = `hash("zkLogin" || iss || aud || sub || salt)` truncated to
//!    an AccountAddress.
//! 3. Client generates an ephemeral keypair + Groth16 ZK proof that links
//!    the JWT claims to the ephemeral public key, bounded by `max_epoch`.
//! 4. Chain verifies: ephemeral signature over the tx, then the ZK proof
//!    against the provider JWK + `authenticator_state`.
//!
//! This module implements steps 1–2 fully (JWT parsing, address derivation,
//! ephemeral Ed25519+ML-DSA-65 hybrid keys, Sui-style nonce binding).
//! Groth16 proof verification (steps 3–4, on-chain) is Phase 3 and needs a
//! BN254 + circuit dependency that does not exist in the workspace yet.

use base64::{Engine as _, engine::general_purpose};
use serde::Deserialize;

use crate::SignatureError;

/// The OIDC issuer we accept. Only Google is supported end to end (CLI
/// rejects other providers, the app mints Google JWTs) — no other issuer
/// constants exist on purpose, so nothing can target an unconfigured one.
pub const ISS_GOOGLE: &str = "https://accounts.google.com";

/// Minimal JWT payload claims needed for zkLogin.
#[derive(Debug, Clone, Deserialize)]
pub struct JwtClaims {
    /// Issuer, e.g. `https://accounts.google.com`.
    pub iss: String,
    /// Audience: OAuth client ID the JWT was minted for.
    #[serde(default)]
    pub aud: JwtAud,
    /// Subject: provider-stable user ID.
    pub sub: String,
    /// Expiry (unix seconds). Checked by `verify_claims_timing`.
    #[serde(default)]
    pub exp: Option<u64>,
    /// Issued-at (unix seconds). Checked by `verify_claims_timing` when
    /// present: must not be in the future beyond the clock-skew leeway.
    #[serde(default)]
    pub iat: Option<u64>,
    /// Not-before (unix seconds). Checked by `verify_claims_timing` when
    /// present: must not be in the future beyond the clock-skew leeway.
    #[serde(default)]
    pub nbf: Option<u64>,
    /// Nonce bound to the ephemeral key (checked in Phase 3).
    #[serde(default)]
    pub nonce: Option<String>,
}

/// `aud` is a string for Google but an array for some providers (Apple).
#[derive(Debug, Clone, Deserialize, Default)]
#[serde(untagged)]
pub enum JwtAud {
    Single(String),
    Multiple(Vec<String>),
    #[default]
    Missing,
}

impl JwtAud {
    #[must_use]
    pub fn as_vec(&self) -> Vec<String> {
        match self {
            JwtAud::Single(s) => vec![s.clone()],
            JwtAud::Multiple(v) => v.clone(),
            JwtAud::Missing => vec![],
        }
    }

    #[must_use]
    pub fn contains(&self, aud: &str) -> bool {
        match self {
            JwtAud::Single(s) => s == aud,
            JwtAud::Multiple(v) => v.iter().any(|a| a == aud),
            JwtAud::Missing => false,
        }
    }
}

/// Decode (NOT verify) the payload of a compact JWT (`header.payload.sig`).
/// Signature verification happens against the provider JWK in Phase 2/3;
/// this is only for extracting claims client-side.
pub fn decode_jwt_claims(jwt: &str) -> Result<JwtClaims, SignatureError> {
    let mut parts = jwt.splitn(3, '.');
    let (_header, payload, _sig) = (parts.next(), parts.next(), parts.next());
    let payload = payload.ok_or_else(|| {
        SignatureError::InvalidFormat("JWT must have 3 dot-separated parts".to_string())
    })?;
    let bytes = general_purpose::URL_SAFE_NO_PAD
        .decode(payload)
        .map_err(|_| SignatureError::InvalidFormat("JWT payload is not base64url".to_string()))?;
    serde_json::from_slice::<JwtClaims>(&bytes)
        .map_err(|e| SignatureError::InvalidFormat(format!("JWT payload is not valid claims: {e}")))
}

/// Fixed-width caps for the v2 address scheme. Every real-world value fits
/// with margin (Google iss 27B, client-ID aud ~72B, numeric sub ~21B,
/// UUID sub 36B); larger inputs are rejected, never silently truncated.
pub const MAX_ISS_BYTES: usize = 64;
pub const MAX_AUD_BYTES: usize = 96;
pub const MAX_SUB_BYTES: usize = 64;

/// Circuit-friendly zkLogin address derivation (v2):
/// `address = SHA256("zkLogin-v2" || iss[64] || aud[96] || sub[64] || salt[32])`
/// with zero padding. Fixed widths make the preimage exactly 263 bytes, so
/// the same layout is directly constrainable in R1CS
/// (see `zklogin_circuit`). Unambiguous by construction — no length
/// prefixes needed.
///
/// This is a DIFFERENT scheme from v1 (different addresses for the same
/// inputs). v1 never reached production (test sessions only); v2 is the
/// canonical scheme going forward.
pub fn derive_zklogin_address_v2(
    iss: &str,
    aud: &str,
    sub: &str,
    salt: &[u8],
) -> Result<String, SignatureError> {
    use sha2::{Digest, Sha256};

    let (iss_b, aud_b, sub_b) = (iss.as_bytes(), aud.as_bytes(), sub.as_bytes());
    if iss_b.is_empty() || aud_b.is_empty() || sub_b.is_empty() {
        return Err(SignatureError::InvalidFormat(
            "zkLogin iss/aud/sub must all be non-empty".to_string(),
        ));
    }
    if iss_b.len() > MAX_ISS_BYTES || aud_b.len() > MAX_AUD_BYTES || sub_b.len() > MAX_SUB_BYTES {
        return Err(SignatureError::InvalidFormat(format!(
            "zkLogin field too long (iss<={MAX_ISS_BYTES}, aud<={MAX_AUD_BYTES}, sub<={MAX_SUB_BYTES})"
        )));
    }
    if salt.len() != 32 {
        return Err(SignatureError::InvalidFormat(
            "zkLogin salt must be exactly 32 bytes".to_string(),
        ));
    }
    let mut preimage = Vec::with_capacity(10 + MAX_ISS_BYTES + MAX_AUD_BYTES + MAX_SUB_BYTES + 32);
    preimage.extend_from_slice(b"zkLogin-v2");
    preimage.extend_from_slice(&pad_zero(iss_b, MAX_ISS_BYTES));
    preimage.extend_from_slice(&pad_zero(aud_b, MAX_AUD_BYTES));
    preimage.extend_from_slice(&pad_zero(sub_b, MAX_SUB_BYTES));
    preimage.extend_from_slice(salt);
    debug_assert_eq!(preimage.len(), 10 + MAX_ISS_BYTES + MAX_AUD_BYTES + MAX_SUB_BYTES + 32);
    Ok(format!("0x{}", hex::encode(Sha256::digest(&preimage))))
}

fn pad_zero(data: &[u8], width: usize) -> Vec<u8> {
    let mut out = vec![0u8; width];
    out[..data.len()].copy_from_slice(data);
    out
}

/// Check `exp`/`iat`/`nbf` against `now_unix_secs` with a clock-skew leeway.
/// `None` exp fails closed (Sui requires exp in the proof circuit). When
/// `iat`/`nbf` are present they must not lie beyond the leeway in the future.
/// Expiry has its own error so callers (and chains) never confuse it with
/// a bad signature.
pub fn verify_claims_timing(claims: &JwtClaims, now_unix_secs: u64) -> Result<(), SignatureError> {
    const LEEWAY_SECS: u64 = 60;
    let exp = claims
        .exp
        .ok_or_else(|| SignatureError::InvalidFormat("JWT has no exp claim".to_string()))?;
    if now_unix_secs > exp.saturating_add(LEEWAY_SECS) {
        return Err(SignatureError::Expired);
    }
    // A token that claims to have been issued too far in the future is a
    // clock-integrity violation (or a misconfigured clock): treat as expired.
    if let Some(iat) = claims.iat
        && iat > now_unix_secs.saturating_add(LEEWAY_SECS)
    {
        return Err(SignatureError::Expired);
    }
    // A `nbf` after now means the IDP has not yet activated the token.
    // Fail closed instead of honoring it early.
    if let Some(nbf) = claims.nbf
        && now_unix_secs.saturating_add(LEEWAY_SECS) < nbf
    {
        return Err(SignatureError::Expired);
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Phase 2: ephemeral keys + nonce binding (Sui `zklogin` protocol)
// ---------------------------------------------------------------------------

/// Ephemeral public key size: Ed25519 pubkey (32B) || ML-DSA-65 pubkey (1,952B).
pub const EPHEMERAL_PUBKEY_BYTES: usize = 32 + 1_952;
/// Ephemeral secret size: Ed25519 seed (32B) || ML-DSA-65 seed (32B).
pub const EPHEMERAL_SECRET_BYTES: usize = 64;
/// Ephemeral signature size: `[u16 BE classical len][Ed25519 sig 64B][ML-DSA-65 sig 3,309B]`
/// (the wallet hybrid signature format from `signatures::hybrid`).
pub const EPHEMERAL_SIG_BYTES: usize = 2 + 64 + 3_309;

/// Ephemeral Ed25519+ML-DSA-65 hybrid keypair bound to one login session
/// (the production-default hybrid curve, both halves must verify).
/// Derivation reuses the wallet hybrid derivation byte-for-byte via
/// [`crate::keys::keypair_from_seed`]; the secret is zeroized on drop and
/// only the 1,984-byte public key leaves the client (its SHA-256 goes
/// into the OIDC nonce and later the ZK proof).
pub struct EphemeralKeypair {
    secret: zeroize::Zeroizing<Vec<u8>>,
    public: Vec<u8>,
}

fn split_ephemeral_secret(secret: &[u8]) -> Result<(&[u8], &[u8]), SignatureError> {
    if secret.len() != EPHEMERAL_SECRET_BYTES {
        return Err(SignatureError::InvalidPrivateKey(format!(
            "ephemeral secret must be {EPHEMERAL_SECRET_BYTES} bytes"
        )));
    }
    Ok((&secret[..32], &secret[32..]))
}

fn ephemeral_from_wallet_keypair(
    kp: crate::keys::KeyPair,
) -> Result<EphemeralKeypair, SignatureError> {
    use crate::keys::extract_raw_key;
    let raw = extract_raw_key(&kp.private_key);
    let mut parts = raw.split(':');
    let ed_seed_hex = parts.next().unwrap_or_default();
    // The PQC half is itself a formatted PQC private key
    // (`kanamldsa<seed_hex>:<pub_hex>`), so strip its prefix too.
    let mldsa_seed_hex_raw = parts.next().unwrap_or_default();
    let mldsa_seed_hex = extract_raw_key(mldsa_seed_hex_raw);
    let ed_pub_hex = kp.public_key.split(':').next().unwrap_or_default();
    let mldsa_pub_hex = kp.get_pqc_public_key().unwrap_or_default();
    let decode = |s: &str| {
        hex::decode(s).map_err(|_| SignatureError::InvalidPrivateKey("bad hybrid component".into()))
    };
    let mut secret = decode(ed_seed_hex)?;
    secret.extend_from_slice(&decode(mldsa_seed_hex)?);
    let mut public = decode(ed_pub_hex)?;
    public.extend_from_slice(&decode(&mldsa_pub_hex)?);
    if secret.len() != EPHEMERAL_SECRET_BYTES || public.len() != EPHEMERAL_PUBKEY_BYTES {
        return Err(SignatureError::InvalidPrivateKey("hybrid component length mismatch".into()));
    }
    Ok(EphemeralKeypair { secret: zeroize::Zeroizing::new(secret), public })
}

impl EphemeralKeypair {
    /// Generate a fresh ephemeral keypair from OS randomness.
    pub fn generate() -> Result<Self, SignatureError> {
        use rand::{TryRng, rngs::SysRng};
        let mut seed = [0u8; 64];
        SysRng
            .try_fill_bytes(&mut seed)
            .map_err(|_| SignatureError::InvalidPrivateKey("OS randomness failed".to_string()))?;
        Self::from_seed(&seed)
    }

    /// Deterministic construction from seed material (at least 64 bytes;
    /// tests / KDF flows). Derivation is exactly the wallet
    /// Ed25519Dilithium3 derivation, so a seed restores the same pair
    /// everywhere.
    pub fn from_seed(seed: &[u8]) -> Result<Self, SignatureError> {
        if seed.len() < 64 {
            return Err(SignatureError::InvalidPrivateKey(
                "ephemeral seed must be at least 64 bytes".to_string(),
            ));
        }
        let owned = seed.to_vec();
        on_large_stack(move || {
            let kp =
                crate::keys::keypair_from_seed(&owned, crate::keys::CurveType::Ed25519Dilithium3)
                    .map_err(|e| SignatureError::InvalidPrivateKey(e.to_string()))?;
            ephemeral_from_wallet_keypair(kp)
        })
    }

    /// Signing-only construction from raw ephemeral secret bytes
    /// (Ed25519 seed || ML-DSA-65 seed, 64 bytes), for FFI helpers that
    /// only sign. The public key is unknown in this form (`public_bytes`
    /// is empty); use [`Self::from_secret_and_public`] when the pair
    /// must match.
    pub fn from_secret(secret: &[u8]) -> Result<Self, SignatureError> {
        split_ephemeral_secret(secret)?;
        Ok(Self { secret: zeroize::Zeroizing::new(secret.to_vec()), public: Vec::new() })
    }

    /// Restore a session pair (secret + public key), verifying both
    /// halves derive exactly the stored public key.
    pub fn from_secret_and_public(secret: &[u8], public: &[u8]) -> Result<Self, SignatureError> {
        let (ed_seed, mldsa_seed) = split_ephemeral_secret(secret)?;
        if public.len() != EPHEMERAL_PUBKEY_BYTES {
            return Err(SignatureError::InvalidPublicKey(format!(
                "ephemeral public key must be {EPHEMERAL_PUBKEY_BYTES} bytes"
            )));
        }
        let ed_seed = ed_seed.to_vec();
        let mldsa_seed = mldsa_seed.to_vec();
        let public_owned = public.to_vec();
        on_large_stack(move || {
            use crate::signatures::ml_dsa_provider::derive_mldsa65_public_key;
            let signing =
                ed25519_dalek::SigningKey::from_bytes(ed_seed.as_slice().try_into().map_err(
                    |_| SignatureError::InvalidPrivateKey("bad Ed25519 seed".to_string()),
                )?);
            if signing.verifying_key().to_bytes().as_slice() != &public_owned[..32] {
                return Err(SignatureError::InvalidPrivateKey(
                    "ephemeral secret/public mismatch (Ed25519)".to_string(),
                ));
            }
            if derive_mldsa65_public_key(&mldsa_seed)? != public_owned[32..] {
                return Err(SignatureError::InvalidPrivateKey(
                    "ephemeral secret/public mismatch (ML-DSA-65)".to_string(),
                ));
            }
            Ok(())
        })?;
        Ok(Self { secret: zeroize::Zeroizing::new(secret.to_vec()), public: public.to_vec() })
    }

    /// Ephemeral public key (1,984 bytes: Ed25519 || ML-DSA-65; empty for
    /// signing-only instances built with [`Self::from_secret`]).
    #[must_use]
    pub fn public_bytes(&self) -> Vec<u8> {
        self.public.clone()
    }

    /// Export the raw ephemeral secret (Ed25519 seed || ML-DSA-65 seed)
    /// for session persistence (CLI login sessions, transaction signing).
    ///
    /// Handle with care: anyone holding these bytes can sign as the
    /// ephemeral key until `max_epoch`. The CLI stores them with
    /// owner-only file permissions and warns on every save.
    #[must_use]
    pub fn secret_bytes(&self) -> Vec<u8> {
        self.secret.to_vec()
    }

    /// Sign a transaction payload with the ephemeral secret, producing
    /// the wallet hybrid signature format (both halves sign).
    pub fn sign(&self, msg: &[u8]) -> Result<Vec<u8>, SignatureError> {
        use crate::signatures::hybrid::sign_message_hybrid_ed25519;
        let (ed_seed, mldsa_seed) = split_ephemeral_secret(&self.secret)?;
        let formatted = zeroize::Zeroizing::new(format!(
            "{}:{}",
            hex::encode(ed_seed),
            hex::encode(mldsa_seed)
        ));
        let msg = msg.to_vec();
        on_large_stack(move || sign_message_hybrid_ed25519(&formatted, &msg))
    }

    /// Verify an ephemeral hybrid signature (both halves must verify;
    /// used by tests / offline checks, the chain path re-verifies in
    /// the native).
    pub fn verify(public: &[u8], msg: &[u8], sig: &[u8]) -> Result<(), SignatureError> {
        use crate::signatures::ml_dsa_provider::verify_mldsa65;
        use ed25519_dalek::Verifier as _;
        if public.len() != EPHEMERAL_PUBKEY_BYTES {
            return Err(SignatureError::InvalidPublicKey(format!(
                "ephemeral public key must be {EPHEMERAL_PUBKEY_BYTES} bytes"
            )));
        }
        if sig.len() != EPHEMERAL_SIG_BYTES {
            return Err(SignatureError::InvalidFormat(format!(
                "ephemeral signature must be {EPHEMERAL_SIG_BYTES} bytes"
            )));
        }
        // The hybrid length prefix must say exactly 64 (Ed25519 half);
        // anything else is a different encoding than the natives accept.
        if u16::from_be_bytes([sig[0], sig[1]]) != 64 {
            return Err(SignatureError::VerificationFailed);
        }
        let public = public.to_vec();
        let msg = msg.to_vec();
        let sig = sig.to_vec();
        on_large_stack(move || {
            let ed_pk: &[u8; 32] = public[..32].try_into().map_err(|_| {
                SignatureError::InvalidPublicKey("bad ephemeral public key".to_string())
            })?;
            let verifying = ed25519_dalek::VerifyingKey::from_bytes(ed_pk).map_err(|_| {
                SignatureError::InvalidPublicKey("bad ephemeral public key".to_string())
            })?;
            let ed_sig: &[u8; 64] = sig[2..66].try_into().map_err(|_| {
                SignatureError::InvalidFormat("bad ephemeral signature".to_string())
            })?;
            let ed_ok =
                verifying.verify(&msg, &ed25519_dalek::Signature::from_bytes(ed_sig)).is_ok();
            let pq_ok = verify_mldsa65(&public[32..], &msg, &sig[66..])?;
            if ed_ok && pq_ok { Ok(()) } else { Err(SignatureError::VerificationFailed) }
        })
    }
}

/// Run ephemeral sign/verify/derive work on a thread with a large stack.
///
/// The PQC signing/verification internals use deep call chains with
/// large stack frames; on stacks with small defaults (the 1 MiB Windows
/// main-thread stack hit by the CLI) they overflow the stack and abort
/// the process instead of returning an error. Ephemeral signing happens
/// once per login/transaction submission, so the scoped-thread cost is
/// irrelevant next to the signing itself.
fn on_large_stack<T, F>(work: F) -> Result<T, SignatureError>
where
    T: Send + 'static,
    F: FnOnce() -> Result<T, SignatureError> + Send + 'static,
{
    let handle = std::thread::Builder::new()
        .name("zklogin-ephemeral".to_string())
        .stack_size(64 * 1024 * 1024)
        .spawn(work)
        .map_err(|_| SignatureError::InvalidPrivateKey("worker thread spawn failed".to_string()))?;
    handle.join().map_err(|_| SignatureError::VerificationFailed)?
}

/// Nonce binding (v2, post-quantum ephemeral keys):
/// `nonce = SHA256("zkLogin-nonce-v2" || SHA256(ephemeral_pubkey) || max_epoch_le64 || randomness)`.
///
/// The ephemeral public key enters only through its SHA-256 digest, so
/// bundle/circuit preimages stay 32-byte fixed-width no matter which
/// signature scheme the ephemeral key uses (Ed25519Dilithium3 today). Verifiers
/// recompute identically from the bundle's public key.
pub fn compute_nonce(ephemeral_pubkey: &[u8], max_epoch: u64, randomness: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    let mut h = Sha256::new();
    h.update(b"zkLogin-nonce-v2");
    h.update(Sha256::digest(ephemeral_pubkey));
    h.update(max_epoch.to_le_bytes());
    h.update(randomness);
    hex::encode(h.finalize())
}

/// SHA-256 of an ephemeral public key: the fixed-width value bound into
/// the nonce and witnessed by the session-binding circuit.
#[must_use]
pub fn ephemeral_pubkey_hash(ephemeral_pubkey: &[u8]) -> [u8; 32] {
    use sha2::{Digest, Sha256};
    Sha256::digest(ephemeral_pubkey).into()
}

/// Fresh random 32-byte address salt (the authoritative salt source).
///
/// The salt is a wallet secret: whoever holds it (with the JWT claims)
/// controls the address, and nobody can derive it from public data.
/// Login flows generate one per account on first login, persist it in
/// the device's salt store, and reuse it afterwards — losing the store
/// loses the address (like losing a private key), so it must be backed
/// up like key material.
pub fn generate_salt() -> Result<[u8; 32], SignatureError> {
    random_32_bytes()
}

/// Random 32-byte `randomness` for nonce binding (single-use per login).
pub fn generate_randomness() -> Result<[u8; 32], SignatureError> {
    random_32_bytes()
}

fn random_32_bytes() -> Result<[u8; 32], SignatureError> {
    use rand::{TryRng, rngs::SysRng};
    let mut out = [0u8; 32];
    SysRng
        .try_fill_bytes(&mut out)
        .map_err(|_| SignatureError::InvalidPrivateKey("OS randomness failed".to_string()))?;
    Ok(out)
}

// ---------------------------------------------------------------------------
// Phase 3a: JWK RS256 verification (no Groth16 yet)
// ---------------------------------------------------------------------------

/// A single RSA JWK (`kty == "RSA"`) from a provider JWKS document.
/// Field names match RFC 7517 (`n`, `e` base64url, `kid`, `alg`).
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct RsaJwk {
    /// Key ID — must match the JWT header `kid`.
    #[serde(default)]
    pub kid: Option<String>,
    /// Key type, must be `"RSA"`.
    pub kty: String,
    /// Algorithm, expected `"RS256"`.
    #[serde(default)]
    pub alg: Option<String>,
    /// Modulus, base64url (no pad).
    pub n: String,
    /// Exponent, base64url (no pad).
    pub e: String,
}

/// Provider JWKS document (`{"keys": [...]}`).
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct JwksDocument {
    #[serde(default)]
    pub keys: Vec<RsaJwk>,
}

impl RsaJwk {
    fn decoding_key(&self) -> Result<jsonwebtoken::DecodingKey, SignatureError> {
        if self.kty != "RSA" {
            return Err(SignatureError::InvalidPublicKey(format!(
                "unsupported JWK kty {}",
                self.kty
            )));
        }
        jsonwebtoken::DecodingKey::from_rsa_components(&self.n, &self.e)
            .map_err(|e| SignatureError::InvalidPublicKey(format!("bad RSA JWK components: {e}")))
    }
}

/// Verify a JWT's RS256 signature against a JWKS document and return the
/// verified claims.
///
/// Checks, in order (fail-closed):
/// 1. `kid` in the header selects the JWK (missing/unknown `kid` => error).
/// 2. RS256 signature verifies with that JWK.
/// 3. `iss` equals `expected_iss`, `aud` contains `expected_aud`.
/// 4. `exp` is fresh per `verify_claims_timing` (`now_unix_secs`).
/// 5. When `expected_nonce` is `Some`, the `nonce` claim must equal it
///    exactly (missing or different => error). Pass `None` only when the
///    caller enforces the binding separately (e.g. on-chain `check_nonce`).
///
/// `validate_exp = false` in the inner validator because expiry is checked
/// with our own leeway logic (same instant, single clock read by the caller).
pub fn verify_jwt_with_jwks(
    jwt: &str,
    jwks: &JwksDocument,
    expected_iss: &str,
    expected_aud: &str,
    expected_nonce: Option<&str>,
    now_unix_secs: u64,
) -> Result<JwtClaims, SignatureError> {
    use jsonwebtoken::Algorithm;

    // Fail closed on empty trust parameters: an empty expectation would
    // only match tokens that are themselves empty/malformed, so there is
    // no legitimate caller. Admission always passes chain allow-listed
    // values here (see `zk_authenticator::ZkLoginAdmissionPolicy`).
    if expected_iss.trim().is_empty() || expected_aud.trim().is_empty() {
        return Err(SignatureError::InvalidFormat(
            "expected iss/aud must be non-empty".to_string(),
        ));
    }
    let header = jsonwebtoken::decode_header(jwt)
        .map_err(|e| SignatureError::InvalidFormat(format!("bad JWT header: {e}")))?;
    if header.alg != Algorithm::RS256 {
        return Err(SignatureError::InvalidFormat(format!(
            "unsupported JWT alg {:?} (need RS256)",
            header.alg
        )));
    }
    let kid = header
        .kid
        .ok_or_else(|| SignatureError::InvalidFormat("JWT header has no kid".to_string()))?;
    let jwk = jwks
        .keys
        .iter()
        .find(|k| k.kid.as_deref() == Some(kid.as_str()))
        .ok_or_else(|| SignatureError::InvalidPublicKey(format!("unknown JWK kid {kid}")))?;
    let mut validation = jsonwebtoken::Validation::new(Algorithm::RS256);
    validation.validate_exp = false; // own leeway check below
    validation.set_issuer(&[expected_iss]);
    validation.set_audience(&[expected_aud]);
    let data = jsonwebtoken::decode::<JwtClaims>(jwt, &jwk.decoding_key()?, &validation)
        .map_err(|_| SignatureError::VerificationFailed)?;
    // `sub` must be present and non-empty: it is half of the address
    // preimage, and an empty subject would alias every login of that issuer.
    if data.claims.sub.trim().is_empty() {
        return Err(SignatureError::InvalidFormat("JWT sub is empty".to_string()));
    }
    verify_claims_timing(&data.claims, now_unix_secs)?;
    if let Some(expected) = expected_nonce {
        match &data.claims.nonce {
            Some(n) if n == expected => {}
            _ => return Err(SignatureError::VerificationFailed),
        }
    }
    Ok(data.claims)
}

#[cfg(test)]
#[path = "../../../tests/unit/zklogin_tests.rs"]
mod tests;
