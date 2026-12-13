// Copyright (c) KanariNetwork, Inc.
// SPDX-License-Identifier: Apache-2.0

//! Stored epoch state shared with Move (`kanari_system::epoch_state`): the
//! on-chain system object mirroring the chain's stored epoch. The engine
//! advances it at checkpoint commit on scheduled boundaries; contracts
//! read it directly like the system clock.

use crate::address::Address;
use crate::object::UIDRecord;
use std::collections::{BTreeMap, BTreeSet};

use anyhow::{Context, Result};
use move_core_types::{
    account_address::AccountAddress, identifier::Identifier, language_storage::ModuleId,
};
use serde::{Deserialize, Serialize};

/// Structure that mirrors `struct EpochState has key` in Move.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct EpochStateRecord {
    pub id: UIDRecord,
    pub epoch: u64,
    pub epoch_start_timestamp_ms: u64,
    pub epoch_duration_ms: u64,
}

impl EpochStateRecord {
    pub fn epoch(&self) -> u64 {
        self.epoch
    }

    pub fn epoch_start_timestamp_ms(&self) -> u64 {
        self.epoch_start_timestamp_ms
    }

    pub fn epoch_duration_ms(&self) -> u64 {
        self.epoch_duration_ms
    }
}

/// Epoch-state module constants and utilities.
pub struct EpochStateModule;

impl EpochStateModule {
    pub const EPOCH_STATE_MODULE: &'static str = "epoch_state";
    pub const EPOCH_STATE_STRUCT: &'static str = "EpochState";

    /// Abort code from `epoch_state.move`.
    pub const E_NOT_SYSTEM_ADDRESS: u64 = 0;
    /// Epoch must never move backwards.
    pub const E_EPOCH_NOT_MONOTONIC: u64 = 1;

    pub fn get_module_id() -> Result<ModuleId> {
        let address = AccountAddress::from_hex_literal(Address::KANARI_SYSTEM_ADDRESS)
            .context("Invalid system address")?;
        let module_name =
            Identifier::new(Self::EPOCH_STATE_MODULE).context("Invalid epoch_state module name")?;
        Ok(ModuleId::new(address, module_name))
    }

    /// Canonical object type path `0x2::epoch_state::EpochState`.
    pub fn type_path() -> String {
        format!(
            "{}::{}::{}",
            Address::KANARI_SYSTEM_ADDRESS,
            Self::EPOCH_STATE_MODULE,
            Self::EPOCH_STATE_STRUCT
        )
    }

    /// Whether a type name is the canonical `EpochState` object type,
    /// matching module and struct regardless of publishing address
    /// through the address-strict system prefix.
    pub fn is_epoch_state_type(type_name: &str) -> bool {
        type_name.strip_prefix(Address::KANARI_SYSTEM_ADDRESS).is_some_and(|rest| {
            rest == format!("::{}::{}", Self::EPOCH_STATE_MODULE, Self::EPOCH_STATE_STRUCT)
        })
    }
}

/// Consensus committee roster in effect from `epoch` until the next
/// roster's epoch. Carries identities and public keys only — never
/// signing secrets, which stay with each authority.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EpochCommittee {
    pub epoch: u64,
    pub authorities: Vec<String>,
    pub public_keys: BTreeMap<String, Vec<u8>>,
}

impl EpochCommittee {
    /// Validate roster shape: non-empty unique authorities with a
    /// well-formed 32-byte public key each, and no extra keys.
    pub fn validate(&self) -> Result<()> {
        anyhow::ensure!(!self.authorities.is_empty(), "epoch committee must not be empty");
        let unique: BTreeSet<_> = self.authorities.iter().collect();
        anyhow::ensure!(
            unique.len() == self.authorities.len(),
            "epoch committee contains duplicate authorities"
        );
        anyhow::ensure!(
            self.public_keys.len() == self.authorities.len(),
            "epoch committee public keys must cover exactly its authorities"
        );
        for authority in &self.authorities {
            let key = self
                .public_keys
                .get(authority)
                .ok_or_else(|| anyhow::anyhow!("missing public key for authority {authority}"))?;
            // Length only here: curve-point validation happens at the
            // use site (`DagEngine::new_secure`), which must fail closed
            // on a malformed key before signing anything.
            anyhow::ensure!(key.len() == 32, "public key for {authority} must be 32 bytes");
        }
        Ok(())
    }
}

/// Effective roster for `epoch`: the last roster whose `epoch` is at or
/// before the target, or `None` before the first scheduled roster.
#[must_use]
pub fn committee_for_epoch(schedule: &[EpochCommittee], epoch: u64) -> Option<&EpochCommittee> {
    schedule.iter().filter(|c| c.epoch <= epoch).max_by_key(|c| c.epoch)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn epoch_state_type_matching_is_address_strict() {
        assert!(EpochStateModule::is_epoch_state_type("0x2::epoch_state::EpochState"));
        assert!(!EpochStateModule::is_epoch_state_type("0x999::epoch_state::EpochState"));
        assert!(!EpochStateModule::is_epoch_state_type("0x2::clock::Clock"));
    }

    #[test]
    fn committee_resolution_and_validation() {
        let key = |seed: u8| vec![seed; 32];
        let roster = |epoch: u64, names: &[&str]| EpochCommittee {
            epoch,
            authorities: names.iter().map(|n| n.to_string()).collect(),
            public_keys: names
                .iter()
                .enumerate()
                .map(|(i, n)| (n.to_string(), key(epoch as u8 * 10 + i as u8 + 1)))
                .collect(),
        };
        let schedule = vec![roster(0, &["0x1"]), roster(3, &["0x1", "0x2"])];
        for c in &schedule {
            c.validate().expect("roster validates");
        }
        assert_eq!(committee_for_epoch(&schedule, 0).map(|c| c.epoch), Some(0));
        assert_eq!(committee_for_epoch(&schedule, 2).map(|c| c.epoch), Some(0));
        assert_eq!(committee_for_epoch(&schedule, 3).map(|c| c.epoch), Some(3));
        assert_eq!(committee_for_epoch(&schedule, 99).map(|c| c.epoch), Some(3));
        assert!(committee_for_epoch(&schedule[1..], 1).is_none());

        let missing_key = EpochCommittee {
            epoch: 0,
            authorities: vec!["0x1".to_string(), "0x2".to_string()],
            public_keys: BTreeMap::from([("0x1".to_string(), key(1))]),
        };
        assert!(missing_key.validate().is_err());
        let duplicate = EpochCommittee {
            epoch: 0,
            authorities: vec!["0x1".to_string(), "0x1".to_string()],
            public_keys: BTreeMap::from([("0x1".to_string(), key(1))]),
        };
        assert!(duplicate.validate().is_err());
    }

    #[test]
    fn epoch_state_record_bcs_roundtrip() {
        let record = EpochStateRecord {
            id: UIDRecord::new(AccountAddress::ZERO),
            epoch: 7,
            epoch_start_timestamp_ms: 1_700_000_000_000,
            epoch_duration_ms: 86_400_000,
        };
        let bytes = bcs::to_bytes(&record).expect("encode epoch state");
        let decoded: EpochStateRecord = bcs::from_bytes(&bytes).expect("decode epoch state");
        assert_eq!(decoded, record);
    }
}
