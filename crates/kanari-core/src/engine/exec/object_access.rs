// Copyright (c) KanariNetwork, Inc.
// SPDX-License-Identifier: Apache-2.0

//! Object access validation and change-set annotation for the blockchain engine.
//! This module provides functionality for validating object access during transaction execution and annotating change-sets with object effects.
//! It ensures that transactions adhere to the expected ownership and versioning rules for objects in the blockchain state, preventing unauthorized modifications and maintaining consistency.
//! The module also handles the generation of object change records, which capture the effects of transactions on the state of objects, including creation, mutation, transfer, and deletion events.
//! All of these features are critical for maintaining the integrity and correctness of the blockchain engine's state during transaction processing.\
//! Provides helpers for validating object access, annotating change-sets with object effects, and collecting transaction effects for testing purposes.
//! It also includes functionality for resolving shared inputs at execution time and ensuring that transactions comply with the expected ownership and versioning rules for objects in the blockchain state.
use super::{
    AccountAddress, Arc, ChangeSet, CoinModule, Context, DagEngine, HashSet, KanariAddress,
    KanariUnwrapExt, ObjectChange, ObjectChangeKind, ObjectInput, ObjectOwnerKind, ObjectRaceError,
    ObjectRef, Result, StateManager, Transaction, ensure,
};
#[cfg(test)]
use kanari_types::transaction::{SignedTransaction, TransactionEffects};
#[cfg(test)]
use log::error;
#[cfg(test)]
use std::sync::RwLock;

impl super::BlockchainEngine {
    pub(super) fn annotate_changeset_object_effects(
        state: &StateManager,
        changeset: &mut ChangeSet,
    ) -> Result<()> {
        let mut object_changes = Vec::new();

        for (object_id, created) in &changeset.created_objects {
            let next_ref = created.object_ref(object_id);
            if let Some(existing) = state.read_stored_object(object_id)? {
                let previous_owner = existing.owner_kind.clone();
                let next_owner = created.owner_kind();
                let previous_ref =
                    ObjectRef::new(object_id.clone(), existing.version, existing.digest());
                let moved = existing.owner != created.owner;
                let change_type =
                    if moved { ObjectChangeKind::Transferred } else { ObjectChangeKind::Mutated };
                // Amount = post-move balance = what the new owner holds.
                // Set only when the coin actually changed hands; a Mutated
                // remainder is not a transferred amount.
                let amount = if moved {
                    CoinModule::coin_balance_from_object(&created.type_, &created.data)
                } else {
                    None
                };
                object_changes.push(ObjectChange {
                    change_type,
                    object_ref: next_ref,
                    previous_object_ref: Some(previous_ref),
                    type_: Some(created.type_.clone()),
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
                    type_: Some(created.type_.clone()),
                    owner: Some(created.owner_kind()),
                    previous_owner: None,
                    previous_version: None,
                    // New coin: its balance is what the recipient received.
                    amount: CoinModule::coin_balance_from_object(&created.type_, &created.data),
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
                type_: None,
                owner: None,
                previous_owner,
                previous_version,
                amount: None,
            });
        }

        changeset.set_explicit_object_changes(object_changes);
        Ok(())
    }

    pub(super) fn validate_transaction_object_access(
        state: &StateManager,
        tx: &Transaction,
        sender_addr: AccountAddress,
    ) -> Result<()> {
        let strict_metadata = tx.requires_strict_object_metadata();
        let mutable_input_ids = tx
            .object_inputs()
            .into_iter()
            .filter(|input| input.mutable)
            .filter_map(|input| {
                kanari_types::object::canonical_object_id(&input.object_ref.object_id)
            })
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
                            stored.owner_kind.initial_shared_version()
                                == Some(initial_shared_version),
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
            ensure!(
                Self::is_supported_gas_coin_type(&gas_coin),
                "Unsupported gas coin type: {gas_coin}"
            );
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
                    Self::is_gas_coin_type(&stored.type_, &gas_coin),
                    "Gas payment object {} must be Coin<{}>, found {}",
                    payment.object_id,
                    gas_coin,
                    stored.type_
                );
                if stored.owner != expected_owner {
                    anyhow::bail!(
                        "Gas payment object {} is not owned by sender",
                        payment.object_id
                    );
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
                let is_gas_coin_input = Self::gas_coin_move_input_id(tx, &gas_coin, state)?
                    .as_deref()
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

    pub(super) fn resolve_shared_inputs_at_execution(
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

    /// Executes transactions and collects their effects for testing.
    #[cfg(test)]
    pub(crate) fn collect_transaction_effects_strict(
        &self,
        transactions: &[SignedTransaction],
        timestamp: Option<u64>,
        allow_stale_object_versions: bool,
    ) -> Result<Vec<TransactionEffects>> {
        if transactions.is_empty() {
            return Ok(Vec::new());
        }

        let state_snapshot = self.state_read().clone();
        state_snapshot
            .validate_no_lost_tokens()
            .context("Supply invariant check failed before effect collection")?;
        let state_arc = Arc::new(RwLock::new(state_snapshot));

        if let Some(ts) = timestamp {
            self.apply_system_prologue_to_state(&state_arc, ts, false)?;
        }

        let mut effects = Vec::with_capacity(transactions.len());
        for signed_tx in transactions {
            let changeset = match self.execute_transaction_with_runtime_internal(
                &signed_tx.transaction,
                signed_tx.transaction_hash(),
                &self.runtime_pool[0],
                &state_arc,
                false,
                timestamp,
                false,
            ) {
                Ok(changeset) => changeset,
                Err(error)
                    if allow_stale_object_versions
                        && error.to_string().contains("Object version mismatch") =>
                {
                    effects.push(TransactionEffects {
                        status: "failed".to_string(),
                        gas_used: 0,
                        gas_payment: signed_tx.transaction.gas_payment(),
                        input_objects: signed_tx
                            .transaction
                            .object_inputs()
                            .into_iter()
                            .map(|input| input.object_ref)
                            .collect(),
                        shared_inputs: Vec::new(),
                        immutable_inputs: Vec::new(),
                        gas_object_refs: signed_tx
                            .transaction
                            .gas_payment()
                            .map(|payment| payment.payment_objects)
                            .unwrap_or_default(),
                        object_changes: Vec::new(),
                        created: Vec::new(),
                        mutated: Vec::new(),
                        deleted: Vec::new(),
                        transferred: Vec::new(),
                        causal_edges: Vec::new(),
                        error_message: Some(error.to_string()),
                        events: Vec::new(),
                    });
                    continue;
                }
                Err(error) => return Err(error),
            };
            effects.push(changeset.effects(signed_tx.transaction.gas_payment()));

            let mut state_write = state_arc.write().unwrap_or_else(|poisoned| {
                error!("State lock poisoned while applying owned fast-path batch; recovering...");
                poisoned.into_inner()
            });
            state_write.apply_changeset(&changeset)?;
        }

        Ok(effects)
    }

    pub(super) fn dag_engine_instance(&self) -> Result<DagEngine> {
        let mut dag_engine_guard = match self.dag_engine.write() {
            Ok(guard) => guard,
            Err(poisoned) => {
                log::error!("DAG engine lock poisoned while initializing, recovering...");
                poisoned.into_inner()
            }
        };
        if dag_engine_guard.is_none() {
            let signing_key = self.consensus_signing_key.clone().ok_or_else(|| {
                anyhow::anyhow!(
                    "DAG consensus requires an explicit signing key. Call set_consensus_signing_key() before producing or syncing DAG vertices."
                )
            })?;
            let epoch = self.blockchain_read().epoch();
            let (authorities, public_keys) = self.effective_committee(epoch);
            let wal_epoch_tagged = self.epoch_committees_active();
            if wal_epoch_tagged && !authorities.iter().any(|a| a == &self.authority_id) {
                anyhow::bail!(
                    "Local authority {} is not in the epoch-{epoch} committee; checkpoint-sync only",
                    self.authority_id
                );
            }
            let engine = DagEngine::new_secure(
                Arc::new(self.clone_for_dag()),
                self.authority_id.clone(),
                authorities,
                signing_key,
                public_keys,
                epoch,
                wal_epoch_tagged,
            )?;
            *dag_engine_guard = Some(engine);
        }

        dag_engine_guard.as_ref().cloned().require("Failed to initialize DAG engine")
    }
}
