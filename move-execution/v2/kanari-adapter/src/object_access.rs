// Copyright (c) KanariNetwork, Inc.
// SPDX-License-Identifier: Apache-2.0

//! Transaction object-access validation and changeset annotation.

use crate::ChangeSet;
use crate::gas::{gas_coin_move_input_id, is_gas_coin_type, is_supported_gas_coin_type};
use crate::state::StateManager;
use anyhow::{Context, Result, ensure};
use kanari_types::address::Address as KanariAddress;
use kanari_types::coin::CoinModule;
use kanari_types::object::INITIAL_OBJECT_VERSION;
use kanari_types::transaction::{
    ObjectChange, ObjectChangeKind, ObjectInput, ObjectOwnerKind, ObjectRef, Transaction,
};
use move_core_types::account_address::AccountAddress;
use std::collections::HashSet;

/// A referenced object changed between submit and execute. This is a protocol
/// race, not a sender fault: the transaction is retried with fresh refs and
/// pays no gas. It is a typed error so classification never depends on scanning
/// error messages.
#[derive(Debug)]
pub struct ObjectRaceError {
    pub object_id: String,
    pub detail: String,
}

impl std::fmt::Display for ObjectRaceError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Object {} {}", self.object_id, self.detail)
    }
}

impl std::error::Error for ObjectRaceError {}

pub fn annotate_changeset_object_effects(
    state: &StateManager,
    changeset: &mut ChangeSet,
) -> Result<()> {
    let mut object_changes = Vec::new();

    for (object_id, created) in &mut changeset.created_objects {
        let existing = state.read_stored_object(object_id)?;
        // Normalize to the version apply stores, never an intermediate
        // working version carried by a PTB's working clone (a shared object
        // can be written several times in one block, but commits once):
        // an object new to state starts at INITIAL_OBJECT_VERSION, and an
        // existing one advances by exactly one version per transaction.
        // An identical system-clock replay is a no-op in apply and keeps
        // the existing version.
        let identical_clock_replay = existing.as_ref().is_some_and(|existing| {
            kanari_types::clock::ClockModule::is_clock_type(&existing.type_name)
                && existing.type_name == created.type_name
                && existing.data == created.data
                && existing.owner == created.owner
                && existing.owner_kind == created.owner_kind
        });
        created.version = match &existing {
            Some(existing) if identical_clock_replay => existing.version,
            Some(existing) => existing
                .version
                .checked_add(1)
                .with_context(|| format!("Object {object_id} version overflow"))?,
            None => INITIAL_OBJECT_VERSION,
        };
        let next_ref = created.object_ref(object_id);
        if let Some(existing) = existing {
            let previous_owner = existing.owner_kind.clone();
            let next_owner = created.owner_kind();
            let previous_ref =
                ObjectRef::new(existing.id.clone(), existing.version, existing.digest());
            let moved = existing.owner != created.owner;
            let change_type =
                if moved { ObjectChangeKind::Transferred } else { ObjectChangeKind::Mutated };
            // Amount = post-move balance = what the new owner holds.
            // Set only when the coin actually changed hands; a Mutated
            // remainder is not a transferred amount.
            let amount = if moved {
                CoinModule::coin_balance_from_object(&created.type_name, &created.data)
            } else {
                None
            };
            object_changes.push(ObjectChange {
                change_type,
                object_ref: next_ref,
                previous_object_ref: Some(previous_ref),
                type_name: Some(created.type_name.clone()),
                owner: Some(next_owner),
                previous_owner: Some(previous_owner),
                previous_version: Some(existing.version),
                amount,
            });
        } else {
            object_changes.push(ObjectChange {
                change_type: ObjectChangeKind::Created,
                object_ref: next_ref,
                previous_object_ref: None,
                type_name: Some(created.type_name.clone()),
                owner: Some(created.owner_kind()),
                previous_owner: None,
                previous_version: None,
                // New coin: its balance is what the recipient received.
                amount: CoinModule::coin_balance_from_object(&created.type_name, &created.data),
            });
        }
    }

    for object_id in &changeset.deleted_objects {
        let existing = state
            .read_stored_object(object_id)?
            .with_context(|| format!("Deleted object {object_id} was missing from state"))?;
        let previous_owner = Some(existing.owner_kind.clone());
        let previous_version = Some(existing.version);
        let previous_object_ref =
            ObjectRef::new(object_id.clone(), existing.version, existing.digest());
        object_changes.push(ObjectChange {
            change_type: ObjectChangeKind::Deleted,
            object_ref: previous_object_ref.clone(),
            previous_object_ref: Some(previous_object_ref),
            type_name: None,
            owner: None,
            previous_owner,
            previous_version,
            amount: None,
        });
    }

    changeset.set_explicit_object_changes(object_changes);
    Ok(())
}

pub fn validate_transaction_object_access(
    state: &StateManager,
    tx: &Transaction,
    sender_addr: AccountAddress,
) -> Result<()> {
    let strict_metadata = tx.requires_strict_object_metadata();
    let mutable_input_ids = tx
        .object_inputs()
        .into_iter()
        .filter(|input| input.mutable)
        .filter_map(|input| kanari_types::object::canonical_object_id(&input.object_ref.object_id))
        .collect::<HashSet<_>>();

    for input in tx.object_inputs() {
        let shared_initial_version =
            input.owner.as_ref().and_then(ObjectOwnerKind::initial_shared_version);
        if strict_metadata {
            if let Some(initial_shared_version) = shared_initial_version {
                ensure!(
                    input.object_ref.version == initial_shared_version,
                    "Shared object input {} must use its initial shared version {}",
                    input.object_ref.object_id,
                    initial_shared_version
                );
            }
            ensure!(
                input.owner.is_some(),
                "ExecuteFunction object input {} must declare owner semantics",
                input.object_ref.object_id
            );
        }
        if matches!(input.owner, Some(ObjectOwnerKind::Immutable)) && input.mutable {
            anyhow::bail!(
                "Immutable object input {} cannot be declared mutable",
                input.object_ref.object_id
            );
        }

        let stored = state.get_object(&input.object_ref.object_id)?.ok_or_else(|| {
            anyhow::anyhow!("Referenced object {} does not exist", input.object_ref.object_id)
        })?;

        if let Some(initial_shared_version) = shared_initial_version {
            let stored_initial_version =
                stored.owner_kind.initial_shared_version().ok_or_else(|| {
                    anyhow::anyhow!(
                        "Object {} is not canonically shared",
                        input.object_ref.object_id
                    )
                })?;
            ensure!(
                stored_initial_version == initial_shared_version,
                "Shared object {} initial version mismatch: expected {}, found {}",
                input.object_ref.object_id,
                initial_shared_version,
                stored_initial_version
            );
            // The version field of a shared ref is the *initial* shared
            // version, but the digest commits to the *current* object state
            // (see `MoveRuntime::load_object_by_ref_checked`). Enforce it at
            // every version, not only before the object is first mutated.
            if stored.digest(&input.object_ref.object_id) != input.object_ref.digest {
                return Err(ObjectRaceError {
                    object_id: input.object_ref.object_id.clone(),
                    detail: "digest mismatch".to_string(),
                }
                .into());
            }
        } else {
            if stored.version != input.object_ref.version {
                return Err(ObjectRaceError {
                    object_id: input.object_ref.object_id.clone(),
                    detail: format!(
                        "version mismatch: expected {}, found {}",
                        input.object_ref.version, stored.version
                    ),
                }
                .into());
            }

            if stored.digest(&input.object_ref.object_id) != input.object_ref.digest {
                return Err(ObjectRaceError {
                    object_id: input.object_ref.object_id.clone(),
                    detail: "digest mismatch".to_string(),
                }
                .into());
            }
        }

        // Closed ownership: an object-owned child is never a top-level
        // transaction input. The only legitimate access path is through
        // its parent object, whose mutation authorizes the child. Allowing
        // a child input (even next to its parent) would make ownership
        // depend on an unverified co-declaration instead of the object
        // graph itself.
        if let ObjectOwnerKind::ObjectOwner(parent) = &stored.owner_kind {
            anyhow::bail!(
                "Object {} is owned by object {parent} and cannot be a top-level transaction input; access it through its parent",
                input.object_ref.object_id
            );
        }

        if let Some(owner) = input.owner {
            match owner {
                ObjectOwnerKind::AddressOwner(expected_owner) => {
                    let actual_owner =
                        stored.owner_kind.address_account_parsed()?.ok_or_else(|| {
                            anyhow::anyhow!(
                                "Object {} is not canonically address-owned",
                                input.object_ref.object_id
                            )
                        })?;
                    // Address-owned mutable objects are sender-only. A
                    // protocol that needs cross-party mutation must use a
                    // shared object (or an explicit capability flow), as
                    // in the Sui object model.
                    if input.mutable && actual_owner != sender_addr {
                        anyhow::bail!(
                            "Mutable object input {} is owned by {:?}, not the sender",
                            input.object_ref.object_id,
                            actual_owner.to_hex()
                        );
                    }
                    let expected = KanariAddress::parse_to_account_address(&expected_owner)?;
                    if actual_owner != expected {
                        anyhow::bail!(
                            "Owned object {} is not owned by declared owner {}",
                            input.object_ref.object_id,
                            expected_owner
                        );
                    }
                }
                ObjectOwnerKind::ObjectOwner(expected_object) => {
                    ensure!(
                        matches!(
                            &stored.owner_kind,
                            ObjectOwnerKind::ObjectOwner(actual) if actual == &expected_object
                        ),
                        "Object {} is not canonically owned by object {}",
                        input.object_ref.object_id,
                        expected_object
                    );
                }
                ObjectOwnerKind::Shared { initial_shared_version } => {
                    ensure!(
                        stored.owner_kind.initial_shared_version() == Some(initial_shared_version),
                        "Object {} does not have the declared initial shared version {}",
                        input.object_ref.object_id,
                        initial_shared_version
                    );
                }
                ObjectOwnerKind::Immutable => {
                    ensure!(
                        matches!(stored.owner_kind, ObjectOwnerKind::Immutable),
                        "Object {} is not canonically immutable",
                        input.object_ref.object_id
                    );
                }
            }
        }
    }

    if let Some(gas_payment) = tx.gas_payment() {
        let expected_owner = gas_payment.owner_account_parsed()?;
        if expected_owner != sender_addr {
            anyhow::bail!("Gas payment owner must match sender");
        }
        // Declared settlement coin (`None` = native KANARI). Every payment
        // object must be a `Coin<T>` of exactly
        // that type; `gas_coin_type()` already returns the canonical form.
        let gas_coin = gas_payment.gas_coin_type();
        ensure!(is_supported_gas_coin_type(&gas_coin), "Unsupported gas coin type: {gas_coin}");
        if strict_metadata {
            ensure!(
                gas_payment.payment_objects.len() == 1,
                "ExecuteFunction gas payment must declare exactly one payment object"
            );
            ensure!(
                gas_payment.budget == tx.gas_limit(),
                "Gas payment budget must match transaction gas limit"
            );
            ensure!(
                gas_payment.price == tx.gas_price(),
                "Gas payment price must match transaction gas price"
            );
        }

        for payment in gas_payment.payment_objects {
            let stored = state.get_object(&payment.object_id)?.ok_or_else(|| {
                anyhow::anyhow!("Gas payment object {} does not exist", payment.object_id)
            })?;
            ensure!(
                is_gas_coin_type(&stored.type_name, &gas_coin),
                "Gas payment object {} must be Coin<{}>, found {}",
                payment.object_id,
                gas_coin,
                stored.type_name
            );
            if stored.owner != expected_owner {
                anyhow::bail!("Gas payment object {} is not owned by sender", payment.object_id);
            }
            if stored.version != payment.version {
                return Err(ObjectRaceError {
                    object_id: payment.object_id.clone(),
                    detail: format!(
                        "gas payment version mismatch: expected {}, found {}",
                        payment.version, stored.version
                    ),
                }
                .into());
            }
            if stored.digest(&payment.object_id) != payment.digest {
                return Err(ObjectRaceError {
                    object_id: payment.object_id,
                    detail: "gas payment digest mismatch".to_string(),
                }
                .into());
            }
            let payment_canonical_id =
                kanari_types::object::canonical_object_id(&payment.object_id)
                    .ok_or_else(|| anyhow::anyhow!("Invalid gas payment object id"))?;
            // A supported `Coin<T>` may double as gas and a mutable Move
            // input: the engine reserves the max charge before execution
            // and refunds the unused portion afterward, like Sui's gas coin.
            let is_gas_coin_input = gas_coin_move_input_id(tx, &gas_coin, state)?.as_deref()
                == Some(payment_canonical_id.as_str());
            ensure!(
                !mutable_input_ids.contains(&payment_canonical_id) || is_gas_coin_input,
                "Gas payment object {} cannot overlap with a mutable object input",
                payment.object_id
            );
        }
    }

    if strict_metadata {
        ensure!(
            tx.gas_payment().is_some(),
            "ExecuteFunction transaction must declare an explicit gas payment object"
        );
    }

    Ok(())
}

pub fn resolve_shared_inputs_at_execution(
    state: &StateManager,
    tx: &Transaction,
) -> Result<Vec<ObjectInput>> {
    let mut object_inputs = tx.object_inputs();
    for input in &mut object_inputs {
        if !input.owner.as_ref().is_some_and(ObjectOwnerKind::is_shared) {
            continue;
        }
        let stored = state.get_object(&input.object_ref.object_id)?.with_context(|| {
            format!("Shared object {} does not exist", input.object_ref.object_id)
        })?;
        input.object_ref.version = stored.version;
        input.object_ref.digest = stored.digest(&input.object_ref.object_id);
    }
    Ok(object_inputs)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::changeset::CreatedObject;
    use kanari_types::object::INITIAL_OBJECT_VERSION;

    fn test_created(owner: AccountAddress, version: u64) -> CreatedObject {
        CreatedObject {
            owner,
            owner_kind: ObjectOwnerKind::address_owner(&owner),
            uid: None,
            id: None,
            type_name: "0x2::test::Thing".to_string(),
            data: vec![1, 2, 3],
            version,
        }
    }

    #[test]
    fn effects_report_versions_apply_stores_not_working_versions() -> Result<()> {
        let mut state = StateManager::new_in_memory();
        let owner = AccountAddress::from_hex_literal("0x10")?;
        let existing_id = format!("0x{:0>64x}", 0x11);
        let new_id = format!("0x{:0>64x}", 0x22);

        let mut seed = ChangeSet::new();
        // New objects always start at INITIAL_OBJECT_VERSION; advance to 5
        // through real applies so the test exercises stored, not producer,
        // versions.
        seed.created_objects
            .push((existing_id.clone(), test_created(owner, INITIAL_OBJECT_VERSION)));
        state.apply_changeset_without_supply_validation(&seed)?;
        for _ in 0..4 {
            let mut bump = ChangeSet::new();
            bump.created_objects
                .push((existing_id.clone(), test_created(owner, INITIAL_OBJECT_VERSION)));
            state.apply_changeset_without_supply_validation(&bump)?;
        }
        assert_eq!(state.get_object(&existing_id)?.unwrap().version, 5);

        let mut changeset = ChangeSet::new();
        // A VM write carries the placeholder version, and a PTB-sequenced
        // new object can carry an intermediate working version.
        changeset.created_objects.push((existing_id.clone(), test_created(owner, 0)));
        changeset.created_objects.push((new_id.clone(), test_created(owner, 4)));

        annotate_changeset_object_effects(&state, &mut changeset)?;

        let changes = changeset.object_changes();
        let existing_change = changes
            .iter()
            .find(|change| change.object_ref.object_id == existing_id)
            .expect("existing object change");
        assert!(matches!(existing_change.change_type, ObjectChangeKind::Mutated));
        assert_eq!(existing_change.object_ref.version, 6);
        assert_eq!(existing_change.previous_object_ref.as_ref().unwrap().version, 5);

        let new_change = changes
            .iter()
            .find(|change| change.object_ref.object_id == new_id)
            .expect("new object change");
        assert!(matches!(new_change.change_type, ObjectChangeKind::Created));
        assert_eq!(new_change.object_ref.version, INITIAL_OBJECT_VERSION);

        // Annotation normalized the changeset itself, so apply stores the
        // same versions the effects report.
        state.apply_changeset_without_supply_validation(&changeset)?;
        assert_eq!(state.get_object(&existing_id)?.unwrap().version, 6);
        assert_eq!(state.get_object(&new_id)?.unwrap().version, INITIAL_OBJECT_VERSION);
        Ok(())
    }
}
