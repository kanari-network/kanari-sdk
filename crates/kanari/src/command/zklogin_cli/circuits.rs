// Copyright (c) KanariNetwork, Inc.
// SPDX-License-Identifier: Apache-2.0

//! `kanari zklogin setup-circuit` / `kanari zklogin prove`.
//!
//! Ceremony setup (see `kanari_crypto::signatures::zklogin_circuit`):
//! - `setup-circuit` runs one contributor's Groth16 setup. The toxic waste
//!   lets whoever ran it forge proofs, so a single unrecorded run's VK must
//!   NEVER be treated as canonical. Production uses the ceremony VK pinned
//!   on-chain (sequential contributor runs + transcript chain below).
//! - Ceremony: run `setup-circuit` sequentially per contributor (each run
//!   emits a transcript JSON chained via `--prev-transcript`). This is a
//!   sequential re-setup ceremony (trust = the LAST contributor destroyed
//!   their randomness), NOT a multi-party Phase-2 MPC (arkworks exposes
//!   no contribution-update API). Record transcripts, publish them, have
//!   each contributor attest to destroying toxic waste, then pin the
//!   final VK fingerprint on-chain via
//!   `kanari_system::authenticator_state::add_vk_pin` (DAO admin).
//! - `prove` needs the matching proving key (PK) file from setup.

use anyhow::{Context, Result};
use ark_std::rand::SeedableRng as _;
use clap::Parser;
use kanari_crypto::signatures::groth16::{
    proof_to_bytes, proving_key_from_bytes, proving_key_to_bytes, verify_groth16_proof,
    vk_fingerprint, vk_from_bytes, vk_to_bytes,
};
use kanari_crypto::signatures::zklogin::{
    compute_nonce, derive_zklogin_address_v2, ephemeral_pubkey_hash,
};
use kanari_crypto::signatures::zklogin_circuit::{
    prove_binding, public_inputs_to_be_bytes, setup_binding_circuit,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use super::session;

/// Groth16 proof package: everything a verifier (contract or human) needs,
/// self-describing so a wrong-VK proof fails loudly at pin check time.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProofPackage {
    pub version: u32,
    pub circuit: String,
    pub iss: String,
    pub aud: String,
    pub address: String,
    pub nonce_hex: String,
    pub max_epoch: u64,
    pub vk_hash_hex: String,
    pub vk_hex: String,
    pub inputs_hex: String,
    pub proof_hex: String,
}

#[derive(Parser, Debug)]
pub struct SetupCircuit {
    /// OIDC issuer, baked in as a circuit constant (domain separation).
    #[arg(long, default_value = "https://accounts.google.com")]
    pub iss: String,
    /// OAuth client ID, baked in as a circuit constant.
    #[arg(long)]
    pub aud: String,
    /// Where to write the proving key (tens of MB).
    #[arg(long)]
    pub out_pk: String,
    /// Where to write the verifying key.
    #[arg(long)]
    pub out_vk: String,
    /// Contributor label recorded in the ceremony transcript.
    #[arg(long, default_value = "local-dev")]
    pub contributor: String,
    /// Previous contributor's transcript file (hash-chained into this one).
    #[arg(long)]
    pub prev_transcript: Option<String>,
    /// Where to write the ceremony transcript (default: `<out_vk>.transcript.json`).
    #[arg(long)]
    pub out_transcript: Option<String>,
}

/// Write bytes to a new file without overwriting an existing path.
fn write_new_file(path: &str, bytes: &[u8]) -> Result<()> {
    use std::io::Write as _;
    let path_ref = std::path::Path::new(path);
    let mut file =
        std::fs::OpenOptions::new().write(true).create_new(true).open(path_ref).with_context(
            || format!("cannot create {path} (refusing to overwrite existing file)"),
        )?;
    file.write_all(bytes).with_context(|| format!("cannot write {path}"))?;
    file.sync_all().with_context(|| format!("cannot sync {path}"))?;
    Ok(())
}

impl SetupCircuit {
    pub fn execute(&self) -> Result<()> {
        anyhow::ensure!(!self.aud.is_empty(), "pass --aud <oauth-client-id>");
        eprintln!(
            "WARNING: ceremony contributor setup. The toxic waste in this run can forge proofs; \
             destroy the setup randomness after recording the transcript, and pin only the \
             FINAL contributor's VK fingerprint as canonical."
        );
        let mut rng = ark_std::rand::rngs::StdRng::from_entropy();
        let (pk, vk) = setup_binding_circuit(self.iss.as_bytes(), self.aud.as_bytes(), &mut rng)
            .map_err(|e| anyhow::anyhow!("setup failed: {e:?}"))?;
        let pk_bytes = proving_key_to_bytes(&pk).map_err(|e| anyhow::anyhow!("{e:?}"))?;
        write_new_file(&self.out_pk, &pk_bytes)?;
        let vk_bytes = vk_to_bytes(&vk).map_err(|e| anyhow::anyhow!("{e:?}"))?;
        write_new_file(&self.out_vk, &vk_bytes)?;
        eprintln!(
            "wrote PK ({} bytes) and VK ({} bytes); VK sha256 = {}",
            pk_bytes.len(),
            vk_bytes.len(),
            hex::encode(vk_fingerprint(&vk).map_err(|e| anyhow::anyhow!("{e:?}"))?)
        );
        // Self-test: prove+verify with fixed public test witnesses so a
        // broken setup fails here instead of at ceremony audit time.
        // These witnesses are test values only (not secrets).
        let self_test_proof_hex = {
            let salt = [9u8; 32];
            let randomness = [7u8; 32];
            let eph_raw = [42u8; 32];
            let addr_hex = derive_zklogin_address_v2(&self.iss, &self.aud, "1234", &salt)
                .map_err(|e| anyhow::anyhow!("self-test address derivation: {e:?}"))?;
            let address: [u8; 32] = hex::decode(&addr_hex[2..])
                .map_err(|e| anyhow::anyhow!("self-test address hex: {e}"))?
                .try_into()
                .map_err(|_| anyhow::anyhow!("self-test address length"))?;
            let nonce_hex = compute_nonce(&eph_raw, 1000, &randomness);
            let nonce: [u8; 32] = hex::decode(&nonce_hex)
                .map_err(|e| anyhow::anyhow!("self-test nonce hex: {e}"))?
                .try_into()
                .map_err(|_| anyhow::anyhow!("self-test nonce length"))?;
            let proof = prove_binding(
                &pk,
                self.iss.as_bytes(),
                self.aud.as_bytes(),
                salt,
                b"1234",
                randomness,
                ephemeral_pubkey_hash(&eph_raw),
                1000,
                address,
                nonce,
                &mut rng,
            )
            .map_err(|e| anyhow::anyhow!("self-test prove failed: {e:?}"))?;
            let inputs = public_inputs_to_be_bytes(&address, &nonce);
            let proof_bytes = proof_to_bytes(&proof)
                .map_err(|e| anyhow::anyhow!("self-test proof bytes: {e:?}"))?;
            let ok = verify_groth16_proof(&vk_bytes, &inputs, &proof_bytes)
                .map_err(|e| anyhow::anyhow!("self-test verify error: {e:?}"))?;
            anyhow::ensure!(ok, "self-test proof did not verify against the new VK");
            eprintln!("self-test proof verified against the new VK");
            hex::encode(Sha256::digest(&proof_bytes))
        };
        // Ceremony transcript: hash-chained record of this contribution.
        // Sequential-contributor ceremony (see module docs): publish the
        // transcript chain and have each contributor attest they destroyed
        // the setup randomness before the final VK is pinned anywhere.
        let prev_hash = match &self.prev_transcript {
            Some(path) => {
                let bytes = std::fs::read(path)
                    .with_context(|| format!("cannot read prev transcript {path}"))?;
                Some(hex::encode(Sha256::digest(&bytes)))
            }
            None => None,
        };
        let now_secs = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let transcript = serde_json::json!({
            "contributor": self.contributor,
            "created_at_unix": now_secs,
            "iss": self.iss,
            "aud": self.aud,
            "vk_fingerprint_hex": hex::encode(vk_fingerprint(&vk).map_err(|e| anyhow::anyhow!("{e:?}"))?),
            "pk_sha256_hex": hex::encode(Sha256::digest(&pk_bytes)),
            "vk_sha256_hex": hex::encode(Sha256::digest(&vk_bytes)),
            "prev_transcript_sha256_hex": prev_hash,
            "self_test": "pass",
            "self_test_proof_sha256_hex": self_test_proof_hex,
            "note": "sequential re-setup ceremony; contributor must destroy setup randomness",
        });
        let transcript_path = self
            .out_transcript
            .clone()
            .unwrap_or_else(|| format!("{}.transcript.json", self.out_vk));
        write_new_file(
            &transcript_path,
            serde_json::to_string_pretty(&transcript)
                .context("cannot serialize transcript")?
                .as_bytes(),
        )?;
        eprintln!("wrote ceremony transcript: {transcript_path}");
        Ok(())
    }
}

#[derive(Parser, Debug)]
pub struct Prove {
    /// Address of the logged-in session to prove for (default: latest).
    #[arg(long)]
    pub address: Option<String>,
    /// Proving key from `setup-circuit` (must match the pinned VK).
    #[arg(long)]
    pub pk: String,
    /// Where to write the proof package JSON.
    #[arg(long)]
    pub out: String,
}

impl Prove {
    pub fn execute(&self) -> Result<()> {
        let session = match &self.address {
            Some(addr) => session::load_session(addr)?,
            None => session::latest_session()?
                .context("no zkLogin session found (run `kanari zklogin login` first)")?,
        };
        prove_for_session(&session, &self.pk, &self.out)
    }
}

/// Generate a proof package for `session` from proving-key file `pk_path`.
/// Shared by `kanari zklogin prove` and `kanari zklogin login --proof`.
pub(crate) fn prove_for_session(
    session: &session::ZkLoginSession,
    pk_path: &str,
    out: &str,
) -> Result<()> {
    // Decode session secrets (all fixed widths, fail-closed).
    let salt: [u8; 32] = hex::decode(&session.salt_hex)
        .context("session salt corrupt")?
        .try_into()
        .map_err(|_| anyhow::anyhow!("session salt is not 32 bytes"))?;
    let randomness: [u8; 32] = hex::decode(&session.randomness_hex)
        .context("session randomness corrupt")?
        .try_into()
        .map_err(|_| anyhow::anyhow!("session randomness is not 32 bytes"))?;
    let eph_pub_bytes =
        hex::decode(&session.ephemeral_pubkey_hex).context("session pubkey corrupt")?;
    anyhow::ensure!(
        eph_pub_bytes.len() == 1984,
        "session pubkey is not 1984 bytes (stale Ed25519/FN-DSA session?)"
    );
    let sub = session.sub.as_bytes();
    // Re-derive and cross-check: a stale/edited session must fail here,
    // not produce a proof for the wrong statement.
    let addr_hex = derive_zklogin_address_v2(&session.iss, &session.aud, &session.sub, &salt)
        .map_err(|e| anyhow::anyhow!("address re-derivation failed: {e:?}"))?;
    anyhow::ensure!(
        addr_hex.eq_ignore_ascii_case(&session.address),
        "session address does not re-derive (stale or edited session?)"
    );
    let address: [u8; 32] = hex::decode(&addr_hex[2..])
        .context("derived address not hex")?
        .try_into()
        .map_err(|_| anyhow::anyhow!("derived address is not 32 bytes"))?;
    let nonce_hex = compute_nonce(&eph_pub_bytes, session.max_epoch, &randomness);
    let nonce: [u8; 32] = hex::decode(&nonce_hex)
        .context("nonce not hex")?
        .try_into()
        .map_err(|_| anyhow::anyhow!("nonce is not 32 bytes"))?;

    let pk_bytes =
        std::fs::read(pk_path).with_context(|| format!("cannot read proving key {pk_path}"))?;
    let pk = proving_key_from_bytes(&pk_bytes)
        .map_err(|e| anyhow::anyhow!("proving key is corrupt (wrong file?): {e:?}"))?;
    // Fresh randomness per proof (deterministic RNG would reuse k).
    let mut rng = ark_std::rand::rngs::StdRng::from_entropy();
    let proof = prove_binding(
        &pk,
        session.iss.as_bytes(),
        session.aud.as_bytes(),
        salt,
        sub,
        randomness,
        ephemeral_pubkey_hash(&eph_pub_bytes),
        session.max_epoch,
        address,
        nonce,
        &mut rng,
    )
    .map_err(|e| anyhow::anyhow!("proving failed (witnesses do not satisfy?): {e:?}"))?;

    // Derive the VK fingerprint from the PK? No — the VK travels with
    // the proof package separately; here we recompute inputs and let
    // the verifier supply/check the VK. Package carries vk_hash only
    // once the operator provides the VK file; instead we store the
    // inputs + proof and let `verify` take vk explicitly.
    let package = ProofPackage {
        version: 1,
        circuit: "kanari-binding-v1".to_string(),
        iss: session.iss.clone(),
        aud: session.aud.clone(),
        address: addr_hex,
        nonce_hex,
        max_epoch: session.max_epoch,
        vk_hash_hex: String::new(),
        vk_hex: String::new(),
        inputs_hex: hex::encode(public_inputs_to_be_bytes(&address, &nonce)),
        proof_hex: hex::encode(proof_to_bytes(&proof).map_err(|e| anyhow::anyhow!("{e:?}"))?),
    };
    // Fill VK fields from a sidecar `<pk>.vk` file when present (the
    // setup command writes `<out-vk>`; operators keep them adjacent).
    let mut package = package;
    let vk_sidecar = format!("{}.vk", pk_path.trim_end_matches(".pk"));
    if let Ok(vk_bytes) = std::fs::read(&vk_sidecar)
        && let Ok(vk) = kanari_crypto::signatures::groth16::vk_from_bytes(&vk_bytes)
        && let Ok(fp) = vk_fingerprint(&vk)
    {
        package.vk_hash_hex = hex::encode(fp);
        package.vk_hex = hex::encode(vk_bytes);
    }
    write_new_file(out, serde_json::to_string_pretty(&package)?.as_bytes())?;
    eprintln!("proof package written to {out}");
    if package.vk_hash_hex.is_empty() {
        eprintln!(
            "NOTE: no VK sidecar found next to the PK; add the VK bytes + hash before \
                 submitting to a pinning verifier."
        );
    }
    Ok(())
}

#[derive(Parser, Debug)]
pub struct VerifyProof {
    /// Proof package from `prove`.
    #[arg(long)]
    pub package: String,
    /// REQUIRED ceremony VK hash (64 hex chars): the package VK must
    /// fingerprint to this. Unpinned verification is refused — a proof
    /// against any other VK (including unrecorded local setups) is
    /// meaningless here.
    #[arg(long)]
    pub pin: String,
}

impl VerifyProof {
    pub fn execute(&self) -> Result<()> {
        use kanari_crypto::signatures::groth16::verify_pinned_proof;

        let json = std::fs::read_to_string(&self.package)
            .with_context(|| format!("cannot read {}", self.package))?;
        let package: ProofPackage =
            serde_json::from_str(&json).context("proof package is corrupt")?;
        anyhow::ensure!(package.version == 1, "unsupported package version");
        let pin: [u8; 32] = hex::decode(self.pin.trim().trim_start_matches("0x"))
            .context("pin is not valid hex")?
            .try_into()
            .map_err(|_| anyhow::anyhow!("pin must be exactly 32 bytes (64 hex chars)"))?;
        let vk = hex::decode(&package.vk_hex).context("package vk not hex")?;
        let inputs = hex::decode(&package.inputs_hex).context("package inputs not hex")?;
        let proof = hex::decode(&package.proof_hex).context("package proof not hex")?;
        // Pinned verification only: pin mismatch or malformed VK fails
        // closed inside the helper (no pairing work on untrusted keys).
        let valid = verify_pinned_proof(&pin, &vk, &inputs, &proof)
            .map_err(|e| anyhow::anyhow!("proof rejected: {e:?}"))?;
        eprintln!("circuit: {}", package.circuit);
        eprintln!("address: {}", package.address);
        eprintln!("valid:   {valid}");
        anyhow::ensure!(valid, "proof does not verify");
        Ok(())
    }
}

#[derive(Parser, Debug)]
pub struct VerifyTranscript {
    /// Ceremony transcript JSON from `setup-circuit`.
    #[arg(long)]
    pub transcript: String,
    /// Verifying-key file the transcript claims (fingerprint rechecked).
    #[arg(long)]
    pub vk: String,
    /// Proving-key file (sha256 rechecked when given).
    #[arg(long)]
    pub pk: Option<String>,
    /// Previous contributor's transcript file: its sha256 must equal
    /// the `prev_transcript_sha256_hex` recorded in this transcript.
    #[arg(long)]
    pub prev_transcript: Option<String>,
}

impl VerifyTranscript {
    pub fn execute(&self) -> Result<()> {
        let json = std::fs::read_to_string(&self.transcript)
            .with_context(|| format!("cannot read {}", self.transcript))?;
        let t: serde_json::Value =
            serde_json::from_str(&json).context("transcript is corrupt JSON")?;
        let get_str = |key: &str| -> Result<String> {
            t.get(key)
                .and_then(|v| v.as_str())
                .map(str::to_string)
                .with_context(|| format!("transcript missing string field {key}"))
        };
        anyhow::ensure!(get_str("self_test")? == "pass", "transcript self_test is not pass");
        // VK fingerprint recheck.
        let vk_bytes =
            std::fs::read(&self.vk).with_context(|| format!("cannot read {}", self.vk))?;
        let vk = vk_from_bytes(&vk_bytes).map_err(|e| anyhow::anyhow!("bad VK file: {e:?}"))?;
        let fp = hex::encode(vk_fingerprint(&vk).map_err(|e| anyhow::anyhow!("{e:?}"))?);
        anyhow::ensure!(
            fp == get_str("vk_fingerprint_hex")?,
            "VK fingerprint mismatch with transcript"
        );
        anyhow::ensure!(
            hex::encode(Sha256::digest(&vk_bytes)) == get_str("vk_sha256_hex")?,
            "VK file hash mismatch with transcript"
        );
        // Optional PK hash recheck.
        if let Some(pk_path) = &self.pk {
            let pk_bytes =
                std::fs::read(pk_path).with_context(|| format!("cannot read {pk_path}"))?;
            anyhow::ensure!(
                hex::encode(Sha256::digest(&pk_bytes)) == get_str("pk_sha256_hex")?,
                "PK file hash mismatch with transcript"
            );
        }
        // Optional chain-link recheck.
        if let Some(prev_path) = &self.prev_transcript {
            let prev_bytes = std::fs::read(prev_path)
                .with_context(|| format!("cannot read prev transcript {prev_path}"))?;
            anyhow::ensure!(
                hex::encode(Sha256::digest(&prev_bytes)) == get_str("prev_transcript_sha256_hex")?,
                "prev transcript hash mismatch (broken chain link)"
            );
        }
        eprintln!("transcript OK: contributor={} vk_fingerprint={}", get_str("contributor")?, fp);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn proof_package_json_roundtrip() {
        let p = ProofPackage {
            version: 1,
            circuit: "kanari-binding-v1".to_string(),
            iss: "https://accounts.google.com".to_string(),
            aud: "cid".to_string(),
            address: "0xabc".to_string(),
            nonce_hex: "00".repeat(32),
            max_epoch: 1000,
            vk_hash_hex: "11".repeat(32),
            vk_hex: "22".repeat(64),
            inputs_hex: "33".repeat(2048),
            proof_hex: "44".repeat(128),
        };
        let json = serde_json::to_string(&p).unwrap();
        let back: ProofPackage = serde_json::from_str(&json).unwrap();
        assert_eq!(back.circuit, "kanari-binding-v1");
        assert_eq!(back.max_epoch, 1000);
    }
}
