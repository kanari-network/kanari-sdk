// Copyright (c) KanariNetwork, Inc.
// SPDX-License-Identifier: Apache-2.0

//! Canonical zkLogin transaction authenticator.
//!
//! Ingestion (mempool/node) entry point: [`admit_zklogin_tx`]. It bundles
//! every check the raw pieces leave to the caller — bundle version, session
//! expiry (`max_epoch`), replay guard, mode verification (with a REQUIRED
//! ceremony-VK pin for proof mode), and sender match — so future wiring
//! cannot forget one. The lower-level verifiers below stay available for
//! offline tooling (CLI) and the Move natives, which enforce pinning and
//! expiry in their own layer (`kanari_system::zklogin`).
//!
//! Bundle: ephemeral Ed25519+ML-DSA-65 pubkey (1984B) + ephemeral sig (3375B, over the tx hash)
//! + max_epoch (u64) + one of:
//! - JWT mode: jwt, jwks, iss, aud, randomness[32], salt[32] (linkable).
//! - Proof mode: vk, inputs (64x32B BE), public randomness[32], proof,
//!   expected address.
//!
//! Verification is fail-closed and total: malformed input => `Err`,
//! well-formed-but-wrong => `Err(VerificationFailed)`. Success returns the
//! recovered `0x` address, which the caller MUST compare against the
//! transaction sender.

use crate::SignatureError;
use crate::signatures::zklogin::{
    EphemeralKeypair, JwksDocument, compute_nonce, derive_zklogin_address_v2, verify_jwt_with_jwks,
};

/// Hex serde for fixed byte arrays (serde only implements arrays to 32).
/// Lengths are enforced on decode: wrong size fails closed, never pads.
mod hex_fixed {
    use serde::{Deserialize, Deserializer, Serialize, Serializer};

    pub fn serialize<const N: usize, S: Serializer>(
        bytes: &[u8; N],
        s: S,
    ) -> Result<S::Ok, S::Error> {
        hex::encode(bytes).serialize(s)
    }

    pub fn deserialize<'de, const N: usize, D: Deserializer<'de>>(
        d: D,
    ) -> Result<[u8; N], D::Error> {
        let s = String::deserialize(d)?;
        let v = hex::decode(s.trim_start_matches("0x")).map_err(serde::de::Error::custom)?;
        v.try_into().map_err(|_| serde::de::Error::custom(format!("expected {N} bytes")))
    }

    pub fn serialize_optional<S: Serializer>(
        bytes: &Option<[u8; 32]>,
        s: S,
    ) -> Result<S::Ok, S::Error> {
        match bytes {
            Some(bytes) => s.serialize_some(&hex::encode(bytes)),
            None => s.serialize_none(),
        }
    }

    pub fn deserialize_optional<'de, D: Deserializer<'de>>(
        d: D,
    ) -> Result<Option<[u8; 32]>, D::Error> {
        let value = Option::<String>::deserialize(d)?;
        value
            .map(|s| {
                let bytes =
                    hex::decode(s.trim_start_matches("0x")).map_err(serde::de::Error::custom)?;
                bytes.try_into().map_err(|_| serde::de::Error::custom("expected 32 bytes"))
            })
            .transpose()
    }
}

/// Linkable authenticator: full JWT travels with the transaction.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct JwtAuth {
    /// Compact JWT.
    pub jwt: String,
    /// Provider JWKS (fetched by the submitter; the chain does not dial out).
    pub jwks: JwksDocument,
    /// Expected issuer (e.g. `https://accounts.google.com`).
    pub iss: String,
    /// Expected audience (the OAuth client ID).
    pub aud: String,
    /// Nonce randomness from the login session.
    #[serde(with = "hex_fixed")]
    pub randomness: [u8; 32],
    /// Address salt from the login session.
    #[serde(with = "hex_fixed")]
    pub salt: [u8; 32],
}

/// Proof authenticator: Groth16 proof plus the public nonce randomness needed
/// to bind its session witness to the ephemeral signature.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct ProofAuth {
    /// Serialized verifying key (caller pins its hash out-of-band).
    pub vk: Vec<u8>,
    /// 64 x 32-byte big-endian field elements (address ++ nonce).
    pub inputs: Vec<u8>,
    /// Public nonce randomness required to bind the proof to the session key and epoch.
    #[serde(
        default,
        serialize_with = "hex_fixed::serialize_optional",
        deserialize_with = "hex_fixed::deserialize_optional"
    )]
    pub randomness: Option<[u8; 32]>,
    /// Serialized Groth16 proof.
    pub proof: Vec<u8>,
    /// Address the inputs must encode (checked byte-for-byte).
    pub expected_address: String,
}

/// One of the two authentication modes.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub enum ZkAuthKind {
    Jwt(JwtAuth),
    Proof(ProofAuth),
}

/// Hex serde for variable-length byte vectors with an exact expected
/// length (ephemeral hybrid key/signature). Wrong sizes fail closed
/// at decode, never pad or truncate.
mod hex_vec {
    use serde::{Deserialize, Deserializer, Serialize, Serializer};

    pub fn serialize<S: Serializer>(bytes: &[u8], s: S) -> Result<S::Ok, S::Error> {
        hex::encode(bytes).serialize(s)
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Vec<u8>, D::Error> {
        let s = String::deserialize(d)?;
        hex::decode(s.trim_start_matches("0x")).map_err(serde::de::Error::custom)
    }
}

/// Full transaction authenticator for a zkLogin sender.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct ZkLoginAuthenticator {
    /// Ephemeral Ed25519+ML-DSA-65 session public key (1984 bytes, hex).
    #[serde(with = "hex_vec")]
    pub ephemeral_pubkey: Vec<u8>,
    /// Hybrid signature over the transaction hash (hex).
    #[serde(with = "hex_vec")]
    pub ephemeral_sig: Vec<u8>,
    /// Validity bound from the login nonce.
    pub max_epoch: u64,
    /// Mode-specific payload.
    pub kind: ZkAuthKind,
}

/// Successfully authenticated sender.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VerifiedZkLogin {
    /// Recovered `0x`-hex address. Caller compares with tx sender.
    pub address: String,
    /// Validity bound from the login nonce.
    pub max_epoch: u64,
}

/// Chain-level admission policy for zkLogin senders (fail-closed).
///
/// The synchronous `verify_signature` dispatch carries no chain context, yet
/// session authentication has no key material to check against — so every
/// mode must be bound to chain trust roots configured here and installed
/// once at node startup with [`install_zklogin_admission_policy`] (see
/// [`zklogin_admission_policy_from_env`]). While no policy is installed,
/// [`verify_zklogin_tx_signature`] rejects every zkLogin bundle.
///
/// - Proof mode: `vk_pins` MUST hold the ceremony VK fingerprint(s)
///   ([`crate::signatures::groth16::vk_fingerprint`] of the ceremony
///   verifying key(s)); rotation is supported by listing several.
///   Empty rejects every proof bundle: an attacker can always run their
///   own Groth16 setup, so an unpinned verifier is an impersonation
///   oracle (CWE-347).
/// - JWT mode: `allowed_issuers`/`allowed_audiences` MUST be non-empty and
///   `pinned_jwks` MUST hold the chain-pinned provider JWKS snapshot. The
///   bundle-supplied JWKS is ignored entirely and the bundle `iss`/`aud`
///   must each match the allow-lists; otherwise a bundle submitting its own
///   JWKS could mint arbitrary claims (including a victim's `sub` + `salt`
///   replayed from an earlier on-chain bundle) and impersonate the victim
///   (CWE-345). Empty/missing values reject every JWT bundle.
/// - `current_epoch`: validator epoch clock for the `max_epoch` bound.
///   Advance it via [`set_zklogin_chain_epoch`] as the chain progresses.
///   Proof-mode sessions carry no JWT `exp`, so this is their ONLY
///   timeliness bound at admission (Move `verify_session` re-enforces it
///   against `tx_context::epoch` at execution).
/// - `replay_ttl_secs`: TTL of the process-global admission replay guard
///   ([`record_zklogin_admission`], consulted at mempool admission);
///   `0` disables it. Durable replay safety still comes from the mempool
///   pending-duplicate check, object/gas reference versions, and the
///   committed-transaction index.
#[derive(Debug, Clone)]
pub struct ZkLoginAdmissionPolicy {
    /// Ceremony VK fingerprints (rotation allow-list, like Sui's
    /// authenticator-state VK set). REQUIRED to admit proof-mode bundles:
    /// empty rejects every proof bundle. A bundle proof matching ANY
    /// listed fingerprint passes the pin check.
    pub vk_pins: Vec<[u8; 32]>,
    /// Chain-approved OIDC issuers. Empty rejects all JWT bundles.
    pub allowed_issuers: Vec<String>,
    /// Chain-approved OAuth client IDs. Empty rejects all JWT bundles.
    pub allowed_audiences: Vec<String>,
    /// Chain-pinned provider JWKS snapshot. `None` rejects all JWT bundles.
    pub pinned_jwks: Option<JwksDocument>,
    /// Validator epoch clock for the `max_epoch` bound.
    pub current_epoch: u64,
    /// TTL of the process-global admission replay guard (`0` = disabled).
    pub replay_ttl_secs: u64,
}

impl ZkLoginAdmissionPolicy {
    /// AdmitOptions carrying exactly this policy's trust roots, for use
    /// with [`admit_zklogin_tx`] and [`verify_zklogin_authenticator_admitted`].
    pub fn admit_options(&self) -> AdmitOptions {
        AdmitOptions {
            vk_pins: self.vk_pins.clone(),
            allowed_issuers: self.allowed_issuers.clone(),
            allowed_audiences: self.allowed_audiences.clone(),
            pinned_jwks: self.pinned_jwks.clone(),
        }
    }
}

/// Process-global admission policy (see [`ZkLoginAdmissionPolicy`]).
static ADMISSION_POLICY: std::sync::RwLock<Option<ZkLoginAdmissionPolicy>> =
    std::sync::RwLock::new(None);

/// Process-global admission replay guard, recreated on every
/// [`install_zklogin_admission_policy`] with that policy's TTL.
static ADMISSION_REPLAY: std::sync::OnceLock<std::sync::Mutex<ReplayCache>> =
    std::sync::OnceLock::new();

fn admission_replay() -> &'static std::sync::Mutex<ReplayCache> {
    ADMISSION_REPLAY.get_or_init(|| std::sync::Mutex::new(ReplayCache::new(0)))
}

fn read_policy() -> Option<ZkLoginAdmissionPolicy> {
    ADMISSION_POLICY.read().unwrap_or_else(|poisoned| poisoned.into_inner()).clone()
}

/// Install (or replace) the process-global zkLogin admission policy.
///
/// Nodes call this once at startup from chain config (see
/// [`zklogin_admission_policy_from_env`]). Re-installing resets the
/// process-global replay guard with the new TTL.
pub fn install_zklogin_admission_policy(policy: ZkLoginAdmissionPolicy) {
    if let Ok(mut guard) = ADMISSION_POLICY.write() {
        *guard = Some(policy.clone());
    }
    if let Ok(mut replay) = admission_replay().lock() {
        *replay = ReplayCache::new(policy.replay_ttl_secs);
    }
}

/// Remove the process-global admission policy (tests / reconfiguration).
/// While unset, [`verify_zklogin_tx_signature`] rejects every bundle.
pub fn clear_zklogin_admission_policy() {
    if let Ok(mut guard) = ADMISSION_POLICY.write() {
        *guard = None;
    }
    if let Ok(mut replay) = admission_replay().lock() {
        *replay = ReplayCache::new(0);
    }
}

/// Snapshot of the currently installed admission policy, if any.
pub fn zklogin_admission_policy() -> Option<ZkLoginAdmissionPolicy> {
    read_policy()
}

/// Advance the validator epoch clock used for the `max_epoch` bound.
/// Nodes should call this as the chain progresses; while unset, dispatch
/// enforces against epoch `0` (any session is live).
pub fn set_zklogin_chain_epoch(epoch: u64) {
    if let Ok(mut guard) = ADMISSION_POLICY.write()
        && let Some(policy) = guard.as_mut()
    {
        policy.current_epoch = epoch;
    }
}

/// Build an admission policy from process environment (node startup).
///
/// - Ceremony VK pins come from the on-chain `AuthenticatorState`
///   object (`kanari_system::authenticator_state`), installed by the node
///   at startup — they are NOT read from env.
/// - `KANARI_ZKLOGIN_ALLOWED_ISSUERS` / `KANARI_ZKLOGIN_ALLOWED_AUDIENCES`:
///   comma-separated allow-lists.
/// - `KANARI_ZKLOGIN_JWKS_JSON` or `KANARI_ZKLOGIN_JWKS_PATH`: chain-pinned
///   provider JWKS snapshot (setting both is an error).
/// - `KANARI_ZKLOGIN_REPLAY_TTL_SECS`: replay-guard TTL (default 3600).
/// - `KANARI_ZKLOGIN_CHAIN_EPOCH`: starting validator epoch (default 0).
///
/// Returns `Ok(None)` when none of the variables are set (caller should
/// keep admission disabled and log that zkLogin stays rejected). Returns
/// `Err` on any malformed value so startup fails closed instead of running
/// with a half-configured trust root.
pub fn zklogin_admission_policy_from_env() -> Result<Option<ZkLoginAdmissionPolicy>, String> {
    zklogin_admission_policy_from_map(|name| std::env::var(name).ok().map(|v| v.trim().to_string()))
}

/// Build an admission policy from a key-value source (the `_env` wrapper
/// above passes process env; tests pass a map — no env mutation needed).
pub fn zklogin_admission_policy_from_map(
    get: impl Fn(&str) -> Option<String>,
) -> Result<Option<ZkLoginAdmissionPolicy>, String> {
    let iss_raw = get("KANARI_ZKLOGIN_ALLOWED_ISSUERS");
    let aud_raw = get("KANARI_ZKLOGIN_ALLOWED_AUDIENCES");
    let jwks_json = get("KANARI_ZKLOGIN_JWKS_JSON");
    let jwks_path = get("KANARI_ZKLOGIN_JWKS_PATH");
    let ttl_raw = get("KANARI_ZKLOGIN_REPLAY_TTL_SECS");
    let epoch_raw = get("KANARI_ZKLOGIN_CHAIN_EPOCH");

    if iss_raw.is_none()
        && aud_raw.is_none()
        && jwks_json.is_none()
        && jwks_path.is_none()
        && ttl_raw.is_none()
        && epoch_raw.is_none()
    {
        return Ok(None);
    }

    // VK pins are authoritative from the on-chain authenticator state
    // (installed by the node at startup), never from env.
    let vk_pins: Vec<[u8; 32]> = Vec::new();

    let split_list = |s: String| {
        s.split(',')
            .map(|part| part.trim().to_string())
            .filter(|part| !part.is_empty())
            .collect::<Vec<_>>()
    };
    let allowed_issuers = iss_raw.map(split_list).unwrap_or_default();
    let allowed_audiences = aud_raw.map(split_list).unwrap_or_default();

    if jwks_json.is_some() && jwks_path.is_some() {
        return Err(
            "set only one of KANARI_ZKLOGIN_JWKS_JSON / KANARI_ZKLOGIN_JWKS_PATH".to_string()
        );
    }
    let pinned_jwks = jwks_json
        .map(|json| {
            serde_json::from_str::<JwksDocument>(&json)
                .map_err(|e| format!("KANARI_ZKLOGIN_JWKS_JSON is not a JWKS document: {e}"))
        })
        .transpose()?
        .or(jwks_path
            .map(|path| {
                let bytes = std::fs::read(&path)
                    .map_err(|e| format!("cannot read KANARI_ZKLOGIN_JWKS_PATH {path}: {e}"))?;
                serde_json::from_slice::<JwksDocument>(&bytes).map_err(|e| {
                    format!("KANARI_ZKLOGIN_JWKS_PATH {path} is not a JWKS document: {e}")
                })
            })
            .transpose()?);

    let replay_ttl_secs = ttl_raw
        .map(|s| {
            s.parse::<u64>().map_err(|_| "KANARI_ZKLOGIN_REPLAY_TTL_SECS must be a u64".to_string())
        })
        .transpose()?
        .unwrap_or(3600);
    let current_epoch = epoch_raw
        .map(|s| {
            s.parse::<u64>().map_err(|_| "KANARI_ZKLOGIN_CHAIN_EPOCH must be a u64".to_string())
        })
        .transpose()?
        .unwrap_or(0);

    Ok(Some(ZkLoginAdmissionPolicy {
        vk_pins,
        allowed_issuers,
        allowed_audiences,
        pinned_jwks,
        current_epoch,
        replay_ttl_secs,
    }))
}

/// Verify a transaction authenticator against a transaction hash.
///
/// Order matters (cheap checks first, fail-closed throughout):
/// 1. Ephemeral hybrid signature over `tx_hash`.
///
/// 2a. JWT mode: signature/kid/iss/aud/exp, nonce binding, address derivation.
/// 2b. Proof mode: Groth16 verify, address extraction + expected match.
///
/// What this does NOT do (caller's job): compare `address` with the tx
/// sender, enforce `max_epoch` against chain time, or replay protection.
///
/// SECURITY: this raw verifier is NOT admission-safe — proof mode trusts
/// the bundle-supplied VK and JWT mode trusts the bundle-supplied JWKS
/// and `iss`/`aud`. It exists for offline tooling and tests. Ingestion
/// (mempool/node) MUST use [`admit_zklogin_tx`] or the `verify_signature`
/// dispatch ([`verify_zklogin_tx_signature`]), which bind both modes to
/// chain trust roots.
pub fn verify_zklogin_authenticator(
    tx_hash: &[u8],
    auth: &ZkLoginAuthenticator,
    now_secs: u64,
) -> Result<VerifiedZkLogin, SignatureError> {
    EphemeralKeypair::verify(&auth.ephemeral_pubkey, tx_hash, &auth.ephemeral_sig)?;
    match &auth.kind {
        ZkAuthKind::Jwt(jwt) => {
            // Nonce must bind THIS session key (not just any valid login).
            let expected = compute_nonce(&auth.ephemeral_pubkey, auth.max_epoch, &jwt.randomness);
            let claims = verify_jwt_with_jwks(
                &jwt.jwt,
                &jwt.jwks,
                &jwt.iss,
                &jwt.aud,
                Some(expected.as_str()),
                now_secs,
            )?;
            let address = derive_zklogin_address_v2(&claims.iss, &jwt.aud, &claims.sub, &jwt.salt)?;
            Ok(VerifiedZkLogin { address, max_epoch: auth.max_epoch })
        }
        ZkAuthKind::Proof(proof) => verify_proof_kind(
            &auth.ephemeral_pubkey,
            &auth.ephemeral_sig,
            tx_hash,
            auth.max_epoch,
            proof,
            None,
        ),
    }
}

/// Admission-grade verification: like [`verify_zklogin_authenticator`] but
/// bound to chain trust roots from `opts` (used by [`admit_zklogin_tx`]
/// and the `verify_signature` dispatch).
///
/// - Proof mode: `opts.vk_pins` must contain the bundle VK's fingerprint;
///   empty rejects before any pairing work, so unrecorded local setups
///   can never pass. Any listed pin may match (rotation).
/// - JWT mode: `opts.pinned_jwks` is REQUIRED (the bundle JWKS is ignored
///   entirely) and the bundle `iss`/`aud` must each appear in the
///   corresponding allow-list; empty/missing values reject. This closes
///   the bundle-JWKS impersonation: without a chain-pinned key set, a
///   bundle could mint arbitrary claims (victim `sub` + replayed `salt`)
///   under its own key and derive the victim address.
///
/// Ephemeral-signature, nonce-binding, `exp`/`sub` and address-derivation
/// checks are unchanged from the raw verifier. `max_epoch`, replay and
/// sender-match stay the caller's job (see [`admit_zklogin_tx`]).
pub fn verify_zklogin_authenticator_admitted(
    tx_hash: &[u8],
    auth: &ZkLoginAuthenticator,
    now_secs: u64,
    opts: &AdmitOptions,
) -> Result<VerifiedZkLogin, SignatureError> {
    EphemeralKeypair::verify(&auth.ephemeral_pubkey, tx_hash, &auth.ephemeral_sig)?;
    match &auth.kind {
        ZkAuthKind::Jwt(jwt) => {
            if !opts.allowed_issuers.iter().any(|iss| iss == &jwt.iss) {
                return Err(SignatureError::VerificationFailed);
            }
            if !opts.allowed_audiences.iter().any(|aud| aud == &jwt.aud) {
                return Err(SignatureError::VerificationFailed);
            }
            let pinned = opts.pinned_jwks.as_ref().ok_or(SignatureError::VerificationFailed)?;
            // Nonce must bind THIS session key (not just any valid login).
            let expected = compute_nonce(&auth.ephemeral_pubkey, auth.max_epoch, &jwt.randomness);
            let claims = verify_jwt_with_jwks(
                &jwt.jwt,
                pinned,
                &jwt.iss,
                &jwt.aud,
                Some(expected.as_str()),
                now_secs,
            )?;
            let address = derive_zklogin_address_v2(&claims.iss, &jwt.aud, &claims.sub, &jwt.salt)?;
            Ok(VerifiedZkLogin { address, max_epoch: auth.max_epoch })
        }
        ZkAuthKind::Proof(proof) => verify_proof_kind(
            &auth.ephemeral_pubkey,
            &auth.ephemeral_sig,
            tx_hash,
            auth.max_epoch,
            proof,
            Some(&opts.vk_pins),
        ),
    }
}

/// Proof-mode verification shared by the bare verifier above (unpinned —
/// offline tooling only; NEVER admission) and the admitted verifier above
/// plus [`admit_zklogin_tx`] (pinned — REQUIRED).
fn verify_proof_kind(
    ephemeral_pubkey: &[u8],
    ephemeral_sig: &[u8],
    tx_hash: &[u8],
    max_epoch: u64,
    proof: &ProofAuth,
    vk_pins: Option<&[[u8; 32]]>,
) -> Result<VerifiedZkLogin, SignatureError> {
    EphemeralKeypair::verify(ephemeral_pubkey, tx_hash, ephemeral_sig)?;
    let randomness = proof.randomness.as_ref().ok_or(SignatureError::VerificationFailed)?;
    let nonce = public_input_byte_array(&proof.inputs, 32, "nonce")?;
    if hex::encode(nonce) != compute_nonce(ephemeral_pubkey, max_epoch, randomness) {
        return Err(SignatureError::VerificationFailed);
    }
    let valid = match vk_pins {
        Some(pins) => {
            // Rotation allow-list: any listed pin may match. An empty
            // list matches nothing (fail-closed before pairing work for
            // the matching pin; mismatched pins return Ok(false) from
            // the fingerprint check without any pairing).
            let mut matched = false;
            for pin in pins {
                // Pin mismatch surfaces as VerificationFailed (before any
                // pairing); malformed VK/proof errors propagate identically
                // for every pin, so returning them immediately is correct.
                match crate::signatures::groth16::verify_pinned_proof(
                    pin,
                    &proof.vk,
                    &proof.inputs,
                    &proof.proof,
                ) {
                    Ok(true) => {
                        matched = true;
                        break;
                    }
                    Ok(false) => continue,
                    Err(SignatureError::VerificationFailed) => continue,
                    Err(e) => return Err(e),
                }
            }
            matched
        }
        None => crate::signatures::groth16::verify_groth16_proof(
            &proof.vk,
            &proof.inputs,
            &proof.proof,
        )?,
    };
    if !valid {
        return Err(SignatureError::VerificationFailed);
    }
    let address = address_from_inputs(&proof.inputs)?;
    if !addresses_equal(&address, &proof.expected_address) {
        return Err(SignatureError::VerificationFailed);
    }
    Ok(VerifiedZkLogin { address, max_epoch })
}

/// Decode the address (first 32 inputs) from 64x32B public-input bytes.
/// Each input must be a bare byte (top 31 bytes zero) — otherwise the
/// encoding is not ours and we refuse to interpret it.
fn public_input_byte_array(
    inputs: &[u8],
    start: usize,
    name: &'static str,
) -> Result<[u8; 32], SignatureError> {
    if inputs.len() != 64 * 32 || start > 32 {
        return Err(SignatureError::InvalidFormat(format!(
            "proof inputs must be 64x32 bytes and {name} offset must be valid, got {}",
            inputs.len()
        )));
    }
    let mut bytes = [0u8; 32];
    let chunks = inputs.as_chunks::<32>().0;
    for (i, chunk) in chunks[start..start + 32].iter().enumerate() {
        if chunk[..31].iter().any(|&b| b != 0) {
            return Err(SignatureError::InvalidFormat(format!("proof {name} input is not a byte")));
        }
        bytes[i] = chunk[31];
    }
    Ok(bytes)
}

fn address_from_inputs(inputs: &[u8]) -> Result<String, SignatureError> {
    let address = public_input_byte_array(inputs, 0, "address")?;
    Ok(format!("0x{}", hex::encode(address)))
}

fn addresses_equal(a: &str, b: &str) -> bool {
    a.trim_start_matches("0x").eq_ignore_ascii_case(b.trim_start_matches("0x"))
}

/// Wire encoding of a transaction signature for `ZkLogin:` senders.
///
/// JSON object with a version tag so future bundle formats fail closed on
/// old verifiers instead of mis-parsing:
/// `{"v":2,"auth":{...ZkLoginAuthenticator...}}`.
/// v2 carries the hybrid Ed25519+ML-DSA-65 ephemeral key (1984B pubkey,
/// 3375B signature, hex-encoded) instead of v1's Ed25519 pair; v1 bundles
/// are rejected. Sizes stay well under the 64KiB signature cap enforced
/// by `validate_signature_bytes`.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct ZkLoginTxSignature {
    /// Bundle format version. Only `2` is accepted (post-quantum ephemeral).
    pub v: u32,
    /// The authenticator itself.
    pub auth: ZkLoginAuthenticator,
}

pub fn encode_zklogin_tx_signature(auth: &ZkLoginAuthenticator) -> Result<Vec<u8>, SignatureError> {
    serde_json::to_vec(&ZkLoginTxSignature { v: 2, auth: auth.clone() })
        .map_err(|e| SignatureError::InvalidFormat(format!("cannot encode zkLogin bundle: {e}")))
}

/// Verify a `ZkLogin:` sender's transaction signature.
///
/// This is the function every node admission path reaches through
/// `verify_signature_with_curve(..., CurveType::ZkLogin)` (mempool,
/// consensus vertex checks, block verification): `message` is the
/// transaction hash, `signature` the JSON bundle above.
///
/// Fail-closed admission through the process-global
/// [`ZkLoginAdmissionPolicy`]: while no policy is installed, EVERY bundle
/// is rejected. With a policy, this enforces bundle v1, `max_epoch`
/// against the policy epoch, mode verification bound to chain trust
/// roots (pinned ceremony VK for proof mode; allow-listed `iss`/`aud`
/// plus the chain-pinned JWKS for JWT mode), and finally the
/// recovered-address match. Returns `Ok(true)` only on full success; a
/// well-formed bundle for a different sender returns `Ok(false)` (like
/// other curves), malformed input returns `Err`.
///
/// The replay guard deliberately does NOT run here: this function is
/// re-executed for every stage that sees a fresh deserialized copy of a
/// transaction (simulation → mempool inside one RPC request, gossip
/// ingress, vertex validation, commit), and a guard inside verification
/// would reject those legitimate re-verifications and stall the node on
/// the first zkLogin transaction. Resubmission is bounded at the
/// admission boundary instead — see [`record_zklogin_admission`], which
/// mempool admission calls once per fully verified hash.
///
/// Nodes install the policy once at startup (see
/// [`zklogin_admission_policy_from_env`]) and advance its epoch with
/// [`set_zklogin_chain_epoch`]. Offline tooling that has no chain context
/// must use [`verify_zklogin_authenticator`] or [`admit_zklogin_tx`] with
/// explicit options instead — never this dispatch for proof bundles.
pub fn verify_zklogin_tx_signature(
    address_hex: &str,
    message: &[u8],
    signature: &[u8],
) -> Result<bool, SignatureError> {
    let policy = read_policy().ok_or(SignatureError::VerificationFailed)?;
    let bundle: ZkLoginTxSignature = serde_json::from_slice(signature).map_err(|_| {
        SignatureError::InvalidFormat("zkLogin bundle is not valid JSON".to_string())
    })?;
    if bundle.v != 2 {
        return Err(SignatureError::InvalidFormat(format!(
            "unsupported zkLogin bundle version {}",
            bundle.v
        )));
    }
    // Wall-clock here matches the CLI/JWT world (Google `exp`); `max_epoch`
    // is enforced against the policy (validator) epoch below.
    let now_secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .map_err(|_| SignatureError::VerificationFailed)?;
    check_max_epoch(bundle.auth.max_epoch, policy.current_epoch)?;
    let verified = verify_zklogin_authenticator_admitted(
        message,
        &bundle.auth,
        now_secs,
        &policy.admit_options(),
    )?;
    Ok(addresses_equal(&verified.address, address_hex))
}

/// Record a fully verified zkLogin transaction at the ADMISSION boundary
/// (mempool ingress) — the single choke point of the process-global
/// replay guard.
///
/// WHY HERE AND NOT INSIDE [`verify_zklogin_tx_signature`]: signature
/// verification legitimately runs several times per transaction on fresh
/// deserialized copies — simulation → mempool in one RPC request, gossip
/// ingress from other validators, vertex validation, and commit. A guard
/// inside verification rejects those later legitimate verifications and
/// stalls the node. Every ingress path funnels through mempool
/// admission, which calls this once per fully verified hash, so
/// resubmission of an already-admitted transaction stays bounded.
///
/// Returns `false` when the hash was already admitted within the policy
/// TTL, or when no policy is installed (fail closed). `replay_ttl_secs
/// == 0` (tests only) disables the guard — every hash counts as fresh.
pub fn record_zklogin_admission(tx_hash: &[u8]) -> bool {
    let Some(policy) = read_policy() else {
        return false;
    };
    if policy.replay_ttl_secs == 0 {
        return true;
    }
    let Ok(now_secs) =
        std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs())
    else {
        // Clock before the epoch: fail closed, same as verification.
        return false;
    };
    admission_replay()
        .lock()
        .map(|mut replay| replay.check_and_insert(tx_hash, now_secs))
        .unwrap_or(false)
}

/// Fail unless the session is still valid at `current_epoch` (chain time).
///
/// JWT mode additionally enforces JWT `exp` during verification; proof mode
/// has NO `exp`, so this is its ONLY timeliness bound — never skip it.
/// `max_epoch` comes from the login nonce binding; `current_epoch` is
/// `tx_context::epoch` (Move) or the validator's epoch clock (mempool).
pub fn check_max_epoch(max_epoch: u64, current_epoch: u64) -> Result<(), SignatureError> {
    if max_epoch < current_epoch {
        return Err(SignatureError::Expired);
    }
    Ok(())
}

/// Replay-guard cache for admitted zkLogin bundles.
///
/// Keyed by `SHA256(tx_hash)` with per-entry expiry; [`ReplayCache::check_and_insert`]
/// reports whether a transaction is fresh. Best-effort in-memory layer for
/// the admission path: it bounds rapid resubmission, but a restart wipes
/// it — the execution layer MUST additionally reject re-execution (object/gas
/// reference versions or duplicate transaction hash), and JWT/proof
/// lifetimes bound the residual window.
pub struct ReplayCache {
    /// Digest -> expiry (unix secs). Swept lazily on insert.
    seen: std::collections::HashMap<[u8; 32], u64>,
    ttl_secs: u64,
}

impl ReplayCache {
    /// `ttl_secs` should cover the maximum bundle lifetime (the JWT `exp`
    /// window for JWT mode; for proof mode size it to the deployment's
    /// epoch length x allowed `max_epoch` span). Zero disables caching
    /// (every admission is "fresh") — tests only.
    pub fn new(ttl_secs: u64) -> Self {
        Self { seen: std::collections::HashMap::new(), ttl_secs }
    }

    /// True when fresh (records it); false when the same transaction was
    /// already admitted inside the TTL window. Expired entries are swept
    /// on each call so memory stays proportional to the live window.
    pub fn check_and_insert(&mut self, tx_hash: &[u8], now_secs: u64) -> bool {
        use sha2::{Digest, Sha256};
        self.seen.retain(|_, exp| *exp > now_secs);
        let digest: [u8; 32] = Sha256::digest(tx_hash).into();
        if self.seen.contains_key(&digest) {
            return false;
        }
        self.seen.insert(digest, now_secs.saturating_add(self.ttl_secs));
        true
    }

    /// Live entries (metrics/tests).
    pub fn len(&self) -> usize {
        self.seen.len()
    }

    /// True when no entries are cached.
    pub fn is_empty(&self) -> bool {
        self.seen.is_empty()
    }
}

/// Options for [`admit_zklogin_tx`].
pub struct AdmitOptions {
    /// Pinned ceremony VK hashes (rotation allow-list). REQUIRED when a
    /// Proof-mode bundle arrives; empty + Proof bundle => rejection, so
    /// unrecorded local setups can never pass admission. Unused for JWT.
    pub vk_pins: Vec<[u8; 32]>,
    /// Chain-approved OIDC issuers. A JWT bundle whose `iss` is not listed
    /// is rejected. Empty rejects all JWT bundles.
    pub allowed_issuers: Vec<String>,
    /// Chain-approved OAuth client IDs. A JWT bundle whose `aud` is not
    /// listed is rejected. Empty rejects all JWT bundles.
    pub allowed_audiences: Vec<String>,
    /// Chain-pinned provider JWKS snapshot. REQUIRED for JWT mode; the
    /// bundle-supplied JWKS is ignored entirely. `None` + JWT bundle =>
    /// rejection, so bundles minting claims under their own key can never
    /// pass admission.
    pub pinned_jwks: Option<JwksDocument>,
}

/// Fail-closed admission for a `ZkLogin:` sender — THE function ingestion
/// (mempool/node) must call instead of the raw pieces. Order (cheap,
/// state-light checks first):
/// 1. Bundle parses as v1 (else `InvalidFormat`).
/// 2. `max_epoch >= current_epoch` (else `Expired`) — the ONLY timeliness
///    bound proof mode has.
/// 3. Replay: same `tx_hash` admitted inside the cache TTL
///    => `VerificationFailed`.
/// 4. Mode verify: JWT (pinned JWKS sig/kid, allow-listed iss/aud, exp,
///    nonce, address) or Proof (pinned VK REQUIRED + proof + expected
///    address).
/// 5. Recovered address == `expected_sender` (0x-tolerant,
///    case-insensitive).
///
/// What this does NOT do (engine's job): persist the replay log across
/// restarts (see [`ReplayCache`]), or compare `address` with anything
/// beyond the passed sender.
pub fn admit_zklogin_tx(
    expected_sender: &str,
    tx_hash: &[u8],
    bundle_bytes: &[u8],
    opts: &AdmitOptions,
    cache: &mut ReplayCache,
    now_secs: u64,
    current_epoch: u64,
) -> Result<VerifiedZkLogin, SignatureError> {
    let bundle: ZkLoginTxSignature = serde_json::from_slice(bundle_bytes).map_err(|_| {
        SignatureError::InvalidFormat("zkLogin bundle is not valid JSON".to_string())
    })?;
    if bundle.v != 2 {
        return Err(SignatureError::InvalidFormat(format!(
            "unsupported zkLogin bundle version {}",
            bundle.v
        )));
    }
    check_max_epoch(bundle.auth.max_epoch, current_epoch)?;
    let verified = verify_zklogin_authenticator_admitted(tx_hash, &bundle.auth, now_secs, opts)?;
    if !addresses_equal(&verified.address, expected_sender) {
        return Err(SignatureError::VerificationFailed);
    }
    if !cache.check_and_insert(tx_hash, now_secs) {
        return Err(SignatureError::VerificationFailed);
    }
    Ok(verified)
}

#[cfg(test)]
#[path = "../../../tests/unit/zk_authenticator_tests.rs"]
mod tests;
