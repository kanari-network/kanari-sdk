// Copyright (c) KanariNetwork, Inc.
// SPDX-License-Identifier: Apache-2.0

use super::{
    AccountAddress, ChangeSet, Compatibility, CompiledModule, Context, GasOperation, GenesisModule,
    HashMap, HashSet, IdentStr, KanariMoveResolver, KanariUnwrapExt, ModuleId, ModulePublishIntent,
    MoveRuntime, ObjectOwnerKind, Result, RuntimeType, Session, SessionNativeOutputs, StateManager,
    blake3, normalized,
};
use crate::changeset::CreatedObject;
use crate::kanari_gas_meter::KanariGasMeter;
use kanari_types::object::{IDRecord, NEW_OBJECT_VERSION_PLACEHOLDER};
use kanari_types::package::{Package, PackageModule};
use move_bytecode_verifier::verify_module_with_config_metered;
use move_vm_config::verifier::VerifierConfig;
use std::collections::BTreeSet;

impl MoveRuntime {
    /// Upgrade an existing Move module with compatibility checks.
    pub fn upgrade_module(
        &self,
        module_bytes: Vec<u8>,
        sender: AccountAddress,
        gas_info: Option<(u64, u64)>,
        timestamp: Option<u64>,
    ) -> Result<ChangeSet> {
        self.upgrade_module_with_context_and_persistence(
            module_bytes,
            sender,
            gas_info,
            timestamp,
            None,
            true,
            self.construction_epoch,
            None,
        )
    }

    /// Publish a new Move module with verification and safety checks.
    pub fn publish_module(
        &self,
        module_bytes: Vec<u8>,
        sender: AccountAddress,
        gas_info: Option<(u64, u64)>,
        timestamp: Option<u64>,
    ) -> Result<ChangeSet> {
        self.publish_module_with_context_and_persistence(
            module_bytes,
            sender,
            gas_info,
            timestamp,
            None,
            true,
            self.construction_epoch,
        )
    }

    /// Bootstrap a module allowing overwrite of an existing module during genesis.
    pub fn bootstrap_module_with_context_and_persistence(
        &self,
        module_bytes: Vec<u8>,
        sender: AccountAddress,
        gas_info: Option<(u64, u64)>,
        timestamp: Option<u64>,
        tx_hash: Option<Vec<u8>>,
        persist_runtime_state: bool,
        epoch: u64,
    ) -> Result<ChangeSet> {
        self.publish_module_with_intent_and_persistence(
            module_bytes,
            sender,
            gas_info,
            timestamp,
            tx_hash,
            persist_runtime_state,
            ModulePublishIntent::Bootstrap,
            epoch,
            None,
        )
    }

    /// Upgrade an existing Move module with explicit context and persistence control.
    #[allow(clippy::too_many_arguments)]
    pub fn upgrade_module_with_context_and_persistence(
        &self,
        module_bytes: Vec<u8>,
        sender: AccountAddress,
        gas_info: Option<(u64, u64)>,
        timestamp: Option<u64>,
        tx_hash: Option<Vec<u8>>,
        persist_runtime_state: bool,
        epoch: u64,
        state_view: Option<crate::StateViewRef>,
    ) -> Result<ChangeSet> {
        self.publish_module_with_intent_and_persistence(
            module_bytes,
            sender,
            gas_info,
            timestamp,
            tx_hash,
            persist_runtime_state,
            ModulePublishIntent::Upgrade,
            epoch,
            state_view,
        )
    }

    /// Publish a new Move module with explicit context and persistence control.
    pub fn publish_module_with_context_and_persistence(
        &self,
        module_bytes: Vec<u8>,
        sender: AccountAddress,
        gas_info: Option<(u64, u64)>,
        timestamp: Option<u64>,
        tx_hash: Option<Vec<u8>>,
        persist_runtime_state: bool,
        epoch: u64,
    ) -> Result<ChangeSet> {
        self.publish_module_with_intent_and_persistence(
            module_bytes,
            sender,
            gas_info,
            timestamp,
            tx_hash,
            persist_runtime_state,
            ModulePublishIntent::Publish,
            epoch,
            None,
        )
    }

    /// Publish variant that resolves intent checks and `init`-session
    /// effects against an execution overlay (the wave's MV view), matching
    /// the package path's `_and_view` contract.
    #[allow(clippy::too_many_arguments)]
    pub fn publish_module_with_context_and_persistence_and_view(
        &self,
        module_bytes: Vec<u8>,
        sender: AccountAddress,
        gas_info: Option<(u64, u64)>,
        timestamp: Option<u64>,
        tx_hash: Option<Vec<u8>>,
        persist_runtime_state: bool,
        epoch: u64,
        state_view: Option<crate::StateViewRef>,
    ) -> Result<ChangeSet> {
        self.publish_module_with_intent_and_persistence(
            module_bytes,
            sender,
            gas_info,
            timestamp,
            tx_hash,
            persist_runtime_state,
            ModulePublishIntent::Publish,
            epoch,
            state_view,
        )
    }

    fn publish_module_with_intent_and_persistence(
        &self,
        module_bytes: Vec<u8>,
        sender: AccountAddress,
        gas_info: Option<(u64, u64)>,
        timestamp: Option<u64>,
        tx_hash: Option<Vec<u8>>,
        persist_runtime_state: bool,
        intent: ModulePublishIntent,
        epoch: u64,
        state_view: Option<crate::StateViewRef>,
    ) -> Result<ChangeSet> {
        // The caller provides these context fields for API compatibility. The
        // bytecode publish path has no TxContext and must not fabricate them;
        // they are forwarded to a module `init` when one runs at publish.
        let publish_guard = kanari_storage::sync::mutex_lock_or_recover(&self.module_publish_lock);
        let compiled = CompiledModule::deserialize_with_defaults(&module_bytes)?;
        let module_id = compiled.self_id();
        // Verification is CPU work that a publisher fully controls, so it is
        // metered against the same gas limit as execution instead of running
        // unmetered before the meter exists.
        let provided_gas_limit = super::protocol::gas_limit_or_default(gas_info);
        let mut metered_gas = KanariGasMeter::new(provided_gas_limit);
        self.verify_module_publish_safety(
            sender,
            &module_id,
            &compiled,
            &module_bytes,
            intent,
            &HashSet::new(),
            &mut metered_gas,
            state_view.as_ref(),
        )?;

        let mut cs = ChangeSet::new();
        let (move_changeset, events, vm_gas_used) = {
            // Separate Lock into a variable first to prevent it from being dropped immediately
            let vm_guard = self.read_vm();
            let mut session = self.create_session_with_storage_ext(&vm_guard);

            session
                .publish_module(module_bytes.clone(), sender, &mut metered_gas)
                .require("Move VM operation failed")?;

            // Fresh publishes run the module's `init` in this same session
            // (upgrades never do). In-session execution sees the module
            // because this session published it, in every mode.
            if intent == ModulePublishIntent::Publish && Self::module_declares_init(&compiled) {
                self.execute_init_in_publish_session(
                    &mut session,
                    &module_id,
                    sender,
                    timestamp,
                    tx_hash,
                    &mut metered_gas,
                    &mut cs,
                    epoch,
                    state_view.as_ref(),
                )?;
            }

            let result = session.finish().0.require("Failed to finish publish session")?;
            (result.0, result.1, metered_gas.gas_used())
        };

        let cs = self.finish_publish_session(
            cs,
            move_changeset,
            &events,
            vm_gas_used,
            sender,
            [module_id].iter(),
            module_bytes.len(),
            gas_info,
            persist_runtime_state,
        )?;
        drop(publish_guard);
        Ok(cs)
    }

    /// Publish a multi-module package with explicit context and persistence control.
    pub fn publish_package_with_context_and_persistence(
        &self,
        modules: Vec<(String, Vec<u8>)>,
        sender: AccountAddress,
        gas_info: Option<(u64, u64)>,
        timestamp: Option<u64>,
        tx_hash: Option<Vec<u8>>,
        persist_runtime_state: bool,
        epoch: u64,
    ) -> Result<ChangeSet> {
        self.publish_package_with_intent_and_persistence(
            modules,
            sender,
            gas_info,
            timestamp,
            tx_hash,
            persist_runtime_state,
            ModulePublishIntent::Publish,
            epoch,
            None,
        )
    }

    /// Package publish variant that validates intents against an execution
    /// overlay as well as the canonical store. PTB publishes use this so a
    /// module published earlier in the same block is visible to intent and
    /// dependency checks instead of being read from stale base state.
    #[allow(clippy::too_many_arguments)]
    pub fn publish_package_with_context_and_persistence_and_view(
        &self,
        modules: Vec<(String, Vec<u8>)>,
        sender: AccountAddress,
        gas_info: Option<(u64, u64)>,
        timestamp: Option<u64>,
        tx_hash: Option<Vec<u8>>,
        persist_runtime_state: bool,
        epoch: u64,
        state_view: Option<crate::StateViewRef>,
    ) -> Result<ChangeSet> {
        self.publish_package_with_intent_and_persistence(
            modules,
            sender,
            gas_info,
            timestamp,
            tx_hash,
            persist_runtime_state,
            ModulePublishIntent::Publish,
            epoch,
            state_view,
        )
    }

    /// Upgrade a multi-module package with compatibility checks.
    pub fn upgrade_package_with_context_and_persistence(
        &self,
        modules: Vec<(String, Vec<u8>)>,
        sender: AccountAddress,
        gas_info: Option<(u64, u64)>,
        timestamp: Option<u64>,
        tx_hash: Option<Vec<u8>>,
        persist_runtime_state: bool,
        epoch: u64,
    ) -> Result<ChangeSet> {
        self.publish_package_with_intent_and_persistence(
            modules,
            sender,
            gas_info,
            timestamp,
            tx_hash,
            persist_runtime_state,
            ModulePublishIntent::Upgrade,
            epoch,
            None,
        )
    }

    /// Upgrade variant with an execution overlay for intent checks.
    #[allow(clippy::too_many_arguments)]
    pub fn upgrade_package_with_context_and_persistence_and_view(
        &self,
        modules: Vec<(String, Vec<u8>)>,
        sender: AccountAddress,
        gas_info: Option<(u64, u64)>,
        timestamp: Option<u64>,
        tx_hash: Option<Vec<u8>>,
        persist_runtime_state: bool,
        epoch: u64,
        state_view: Option<crate::StateViewRef>,
    ) -> Result<ChangeSet> {
        self.publish_package_with_intent_and_persistence(
            modules,
            sender,
            gas_info,
            timestamp,
            tx_hash,
            persist_runtime_state,
            ModulePublishIntent::Upgrade,
            epoch,
            state_view,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn publish_package_with_intent_and_persistence(
        &self,
        modules: Vec<(String, Vec<u8>)>,
        sender: AccountAddress,
        gas_info: Option<(u64, u64)>,
        timestamp: Option<u64>,
        tx_hash: Option<Vec<u8>>,
        persist_runtime_state: bool,
        intent: ModulePublishIntent,
        epoch: u64,
        state_view: Option<crate::StateViewRef>,
    ) -> Result<ChangeSet> {
        // Package publishing shares the same context rule as single modules.
        let publish_guard = kanari_storage::sync::mutex_lock_or_recover(&self.module_publish_lock);

        // Deserialize the whole package before verifying any of it: a module
        // may depend on a sibling that is published by this same transaction,
        // so the set of package modules has to be known first.
        let mut package_modules: Vec<(ModuleId, CompiledModule, Vec<u8>)> =
            Vec::with_capacity(modules.len());
        let mut package_module_ids: HashSet<ModuleId> = HashSet::with_capacity(modules.len());
        let mut total_module_size = 0usize;
        for (module_name, module_bytes) in &modules {
            let (module_id, compiled) = Self::checked_compiled_module(module_name, module_bytes)?;
            if !package_module_ids.insert(module_id.clone()) {
                anyhow::bail!(
                    "Module publish rejected: package contains module {module_id} more than once"
                );
            }
            total_module_size = total_module_size.saturating_add(module_bytes.len());
            package_modules.push((module_id, compiled, module_bytes.clone()));
        }

        // One meter spans package verification and the publish session, so
        // verification cost is charged against the transaction's gas limit.
        let provided_gas_limit = super::protocol::gas_limit_or_default(gas_info);
        let mut metered_gas = KanariGasMeter::new(provided_gas_limit);
        for (module_id, compiled, module_bytes) in &package_modules {
            self.verify_module_publish_safety(
                sender,
                module_id,
                compiled,
                module_bytes,
                intent,
                &package_module_ids,
                &mut metered_gas,
                state_view.as_ref(),
            )?;
        }

        // Publish in dependency order. The VM links a module against the
        // modules already published in the same session, so a module that
        // depends on a sibling has to be published after it. The compiler
        // guarantees no order, so it is derived from the dependencies here.
        let package_modules = Self::order_package_modules_by_dependency(package_modules)?;

        let mut cs = ChangeSet::new();
        let (move_changeset, events, vm_gas_used) = {
            let vm_guard = self.read_vm();
            let mut session = self.create_session_with_storage_ext(&vm_guard);

            // One bundle publish: the package is all-or-nothing, and the VM
            // links sibling modules against each other as it goes.
            session
                .publish_module_bundle(
                    package_modules
                        .iter()
                        .map(|(_, _, module_bytes)| module_bytes.clone())
                        .collect(),
                    sender,
                    &mut metered_gas,
                )
                .require("Move VM package publish failed")?;

            // Fresh publishes run each declaring module's `init` in this
            // same session (upgrades never do).
            if intent == ModulePublishIntent::Publish {
                for (module_id, compiled, _) in &package_modules {
                    if !Self::module_declares_init(compiled) {
                        continue;
                    }
                    let init_tx_hash = Self::package_init_tx_hash(tx_hash.as_deref(), module_id);
                    self.execute_init_in_publish_session(
                        &mut session,
                        module_id,
                        sender,
                        timestamp,
                        Some(init_tx_hash),
                        &mut metered_gas,
                        &mut cs,
                        epoch,
                        state_view.as_ref(),
                    )?;
                }
            }

            let result = session.finish().0.require("Failed to finish publish package session")?;
            (result.0, result.1, metered_gas.gas_used())
        };

        let cs = self.finish_publish_session(
            cs,
            move_changeset,
            &events,
            vm_gas_used,
            sender,
            package_modules.iter().map(|(module_id, _, _)| module_id),
            total_module_size,
            gas_info,
            persist_runtime_state,
        )?;
        drop(publish_guard);
        Ok(cs)
    }

    /// Emit the canonical immutable `Package` object for a publish/upgrade.
    ///
    /// No `TxContext` is available on this path, so the object id is derived
    /// deterministically from the publisher and the sorted module names. An
    /// upgrade of the same package therefore mutates (versions) the same
    /// object instead of creating a second one.
    fn record_package_object(
        cs: &mut ChangeSet,
        publisher: AccountAddress,
        module_ids: &[&ModuleId],
    ) -> Result<()> {
        if module_ids.is_empty() {
            return Ok(());
        }
        let mut modules = BTreeSet::new();
        for module_id in module_ids {
            modules.insert(module_id.name().to_string());
        }

        let mut seed = PackageModule::OBJECT_ID_DOMAIN.to_vec();
        seed.extend_from_slice(publisher.as_ref());
        for name in &modules {
            seed.extend_from_slice(name.as_bytes());
            seed.push(0);
        }
        let object_id = crate::common::ids::canonical_object_id(
            &AccountAddress::new(blake3(&seed)).to_hex_literal(),
        )
        .context("Derived package object id is invalid")?;
        let object_address = AccountAddress::from_hex_literal(&object_id)
            .context("Derived package object address is invalid")?;
        let data = bcs::to_bytes(&Package::new(object_address, publisher, modules))?;
        let created = CreatedObject {
            owner: publisher,
            owner_kind: ObjectOwnerKind::Immutable,
            uid: None,
            id: Some(IDRecord::new(object_address)),
            type_name: PackageModule::type_tag(),
            data,
            version: NEW_OBJECT_VERSION_PLACEHOLDER,
        };
        cs.created_objects.retain(|(existing_id, _)| existing_id != &object_id);
        cs.created_objects.push((object_id, created));
        Ok(())
    }

    /// Shared tail of the single-module and package publish paths: record the
    /// published modules as an immutable object, parse VM effects, charge
    /// publish gas, and optionally persist the runtime state.
    #[allow(clippy::too_many_arguments)]
    fn finish_publish_session<'a>(
        &self,
        mut cs: ChangeSet,
        move_changeset: move_core_types::effects::ChangeSet,
        events: &[move_core_types::effects::Event],
        vm_gas_used: u64,
        sender: AccountAddress,
        module_ids: impl IntoIterator<Item = &'a ModuleId>,
        module_size: usize,
        gas_info: Option<(u64, u64)>,
        persist_runtime_state: bool,
    ) -> Result<ChangeSet> {
        let module_ids = module_ids.into_iter().collect::<Vec<_>>();
        Self::record_package_object(&mut cs, sender, &module_ids)?;
        self.parse_move_changeset(&move_changeset, &mut cs)?;
        self.parse_move_events(events, &mut cs);

        if let Some((gas_limit, gas_price)) = gas_info {
            let gas_op = GasOperation::PublishModule { module_size };
            let (written, deleted) = self.calculate_storage_impact(&move_changeset, &cs, None)?;
            self.apply_gas_info(&mut cs, gas_limit, gas_price, gas_op, written, deleted)?;
        }
        cs.set_gas_used(cs.gas_used.max(vm_gas_used));

        if persist_runtime_state {
            // Publish commits through a short-lived StateManager handle over
            // the same store, then reloads the VM cache: `publish_module`'s
            // contract is that the module is callable immediately after publish.
            let mut state = StateManager::new_commit_handle(
                self.state.store(),
                kanari_types::address::GenesisAddresses::canonical(),
            );
            state.apply_changeset_without_supply_validation(&cs)?;
            state.commit()?;
            // Keep runtime caches coherent after commit: drop stale object
            // cache entries, refresh module identity/read caches from the
            // committed store, then rebuild the VM.
            self.clear_object_cache()?;
            self.refresh_committed_modules()?;
        }

        Ok(cs)
    }

    /// Whether a compiled module declares an `init` function.
    fn module_declares_init(compiled: &CompiledModule) -> bool {
        compiled.function_defs().iter().any(|func_def| {
            let handle = compiled.function_handle_at(func_def.function);
            compiled.identifier_at(handle.name).as_str() == GenesisModule::INIT_FUNCTION
        })
    }

    fn package_init_tx_hash(base_tx_hash: Option<&[u8]>, module_id: &ModuleId) -> Vec<u8> {
        let mut input = PackageModule::INIT_TX_HASH_DOMAIN.to_vec();
        if let Some(base_tx_hash) = base_tx_hash {
            input.extend_from_slice(base_tx_hash);
        }
        input.extend_from_slice(module_id.address().as_ref());
        input.extend_from_slice(module_id.name().as_bytes());
        blake3(&input).to_vec()
    }

    /// Execute a freshly published module's `init` inside an already-open
    /// publish session and merge its effects into the publish changeset.
    ///
    /// Running in-session (instead of a follow-up session) is what makes
    /// this work in every mode: the module is visible because this very
    /// session published it, so dry-run previews include init effects and
    /// persisted commits behave identically. Gas comes from the caller's
    /// shared meter, so init compute is paid for, never free. Any init
    /// failure aborts the whole publish (atomic).
    ///
    /// Call only for the [`Publish`](ModulePublishIntent::Publish) intent:
    /// upgrades and bootstraps must never re-run `init`, which is what makes
    /// one-time initialization (treasury creation, registry seeding)
    /// trustworthy. `publisher` becomes `tx_context::sender` inside `init`.
    #[allow(clippy::too_many_arguments)]
    fn execute_init_in_publish_session(
        &self,
        session: &mut Session<'_, '_, KanariMoveResolver>,
        module_id: &ModuleId,
        publisher: AccountAddress,
        timestamp: Option<u64>,
        tx_hash: Option<Vec<u8>>,
        metered_gas: &mut crate::kanari_gas_meter::KanariGasMeter,
        cs: &mut ChangeSet,
        epoch: u64,
        state_view: Option<&crate::StateViewRef>,
    ) -> Result<()> {
        use move_core_types::language_storage::TypeTag;

        let ident =
            IdentStr::new(GenesisModule::INIT_FUNCTION).require("Invalid init function name")?;
        let func =
            session.load_function(module_id, ident, &[]).require("Failed to load init function")?;

        // Build args: one empty slot per non-context parameter (the entry
        // machinery synthesizes one-time-witness bytes into empty slots),
        // then `TxContext` itself. Anything else is rejected rather than
        // mis-executed. References are unwrapped first: `TxContext` always
        // arrives as `&mut`, mirroring the entry-function binding rules.
        let mut final_args = Vec::new();
        for param_type in &func.parameters {
            let base_type = match param_type {
                RuntimeType::Reference(inner) | RuntimeType::MutableReference(inner) => {
                    inner.as_ref()
                }
                base => base,
            };
            let tag = session.get_type_tag(base_type).ok();
            let is_tx_context =
                matches!(tag, Some(TypeTag::Struct(ref st)) if Self::is_tx_context_struct(st));
            if is_tx_context {
                continue;
            }
            match tag {
                Some(TypeTag::Struct(struct_tag)) => {
                    // Only this module's own one-time witness may be handed to
                    // init: otherwise a module could request (and receive) a
                    // foreign OTW such as KANARI's and gain authority over it.
                    anyhow::ensure!(
                        struct_tag.address == *module_id.address()
                            && struct_tag.module.as_str() == module_id.name().as_str()
                            && struct_tag.name.as_str()
                                == module_id.name().as_str().to_ascii_uppercase(),
                        "Unsupported init parameter: only this module's one-time witness and TxContext are allowed"
                    );
                    let layout = session
                        .type_to_type_layout(base_type)
                        .require("Failed to resolve init parameter layout")?;
                    match Self::synthesize_otw_bytes_from_layout(&layout) {
                        Some(otw) => final_args.push(otw),
                        None => anyhow::bail!(
                            "Unsupported init parameter: only one-time-witness and TxContext parameters are allowed"
                        ),
                    }
                }
                _ => anyhow::bail!(
                    "Unsupported init parameter: only one-time-witness and TxContext parameters are allowed"
                ),
            }
        }
        let tx_context_bytes = self.build_tx_context_bytes(
            Some(publisher),
            timestamp,
            tx_hash.as_deref(),
            kanari_types::tx_context::TxContextModule::DEFAULT_IDS_CREATED,
            epoch,
        )?;
        final_args.push(tx_context_bytes);

        session
            .execute_function_bypass_visibility(module_id, ident, vec![], final_args, metered_gas)
            .require("Module init execution failed")?;

        let SessionNativeOutputs {
            transferred,
            events,
            deleted,
            dynamic_fields,
            claimed_witnesses,
        } = SessionNativeOutputs::drain(session.get_native_extensions());

        self.record_session_metadata_writes(cs, claimed_witnesses, state_view)?;

        self.add_transferred_objects_to_changeset(cs, transferred, state_view)?;
        SessionNativeOutputs::apply_simple_effects(cs, events, deleted, dynamic_fields, state_view);

        Ok(())
    }

    fn verify_module_publish_safety(
        &self,
        sender: AccountAddress,
        module_id: &ModuleId,
        compiled: &CompiledModule,
        module_bytes: &[u8],
        intent: ModulePublishIntent,
        package_modules: &HashSet<ModuleId>,
        gas: &mut KanariGasMeter,
        state_view: Option<&crate::StateViewRef>,
    ) -> Result<()> {
        if module_id.address() != &sender {
            anyhow::bail!(
                "Module publish rejected: sender {sender} cannot publish module {module_id}. \
                 Module address must match the transaction sender."
            );
        }

        let old_bytes = self.verify_module_publish_intent(module_id, intent, state_view)?;
        verify_module_with_config_metered(&VerifierConfig::default(), compiled, gas)
            .require("Module bytecode verification failed")?;
        self.verify_module(compiled, package_modules, state_view)?;
        if let Some(old_bytes) = old_bytes {
            self.verify_module_upgrade_compatibility(
                module_id,
                compiled,
                module_bytes,
                &old_bytes,
            )?;
        }
        Ok(())
    }

    /// Order package modules so that a module always comes after the siblings
    /// it depends on.
    ///
    /// The Move VM links a published module against the modules already
    /// published in the same session, so a module that depends on a sibling
    /// has to be published after it. The compiler guarantees no module order,
    /// so the order is derived from the module dependencies here — otherwise a
    /// package whose modules depend on each other only publishes by accident
    /// of how the sources happened to be named.
    ///
    /// Fails on a dependency cycle, which the compiler cannot produce but a
    /// hand-crafted transaction could.
    fn order_package_modules_by_dependency(
        modules: Vec<(ModuleId, CompiledModule, Vec<u8>)>,
    ) -> Result<Vec<(ModuleId, CompiledModule, Vec<u8>)>> {
        let module_count = modules.len();
        let package_ids: HashSet<ModuleId> =
            modules.iter().map(|(module_id, _, _)| module_id.clone()).collect();

        // Edge direction: dependency -> dependent, so a module is published
        // once every sibling it depends on has been published.
        let mut dependents: HashMap<ModuleId, Vec<usize>> = HashMap::new();
        let mut pending_dependencies = vec![0usize; module_count];
        for (index, (_, compiled, _)) in modules.iter().enumerate() {
            for dependency in compiled.immediate_dependencies() {
                if !package_ids.contains(&dependency) {
                    continue;
                }
                pending_dependencies[index] += 1;
                dependents.entry(dependency).or_default().push(index);
            }
        }

        let mut ready: Vec<usize> =
            (0..module_count).filter(|index| pending_dependencies[*index] == 0).collect();
        let mut order: Vec<usize> = Vec::with_capacity(module_count);
        while let Some(index) = ready.pop() {
            let (module_id, _, _) = &modules[index];
            order.push(index);
            if let Some(dependents_of_module) = dependents.get(module_id) {
                for dependent in dependents_of_module {
                    pending_dependencies[*dependent] -= 1;
                    if pending_dependencies[*dependent] == 0 {
                        ready.push(*dependent);
                    }
                }
            }
        }

        if order.len() != module_count {
            anyhow::bail!("Module publish rejected: package modules have a cyclic dependency");
        }

        let mut slots: Vec<Option<(ModuleId, CompiledModule, Vec<u8>)>> =
            modules.into_iter().map(Some).collect();
        let mut ordered = Vec::with_capacity(module_count);
        for index in order {
            let module = slots[index]
                .take()
                .ok_or_else(|| anyhow::anyhow!("each package module is ordered exactly once"))?;
            ordered.push(module);
        }
        Ok(ordered)
    }

    fn verify_module_publish_intent(
        &self,
        module_id: &ModuleId,
        intent: ModulePublishIntent,
        state_view: Option<&crate::StateViewRef>,
    ) -> Result<Option<Vec<u8>>> {
        let old_bytes = self.module_bytes_for_execution(module_id, state_view)?;
        match (intent, old_bytes) {
            (ModulePublishIntent::Bootstrap, old_bytes) => Ok(old_bytes),
            (ModulePublishIntent::Publish, Some(_)) => {
                anyhow::bail!(
                    "Module publish rejected: module {module_id} already exists. Use upgrade for compatibility-checked replacement."
                );
            }
            (ModulePublishIntent::Publish, None) => Ok(None),
            (ModulePublishIntent::Upgrade, None) => {
                anyhow::bail!(
                    "Module upgrade rejected: module {module_id} does not exist. Publish the package before upgrading it."
                );
            }
            (ModulePublishIntent::Upgrade, Some(old_bytes)) => Ok(Some(old_bytes)),
        }
    }

    fn checked_compiled_module(
        module_name: &str,
        module_bytes: &[u8],
    ) -> Result<(ModuleId, CompiledModule)> {
        let compiled = CompiledModule::deserialize_with_defaults(module_bytes)?;
        let module_id = compiled.self_id();
        if module_id.name().as_str() != module_name {
            anyhow::bail!(
                "Module publish rejected: declared module name {} does not match bytecode self id {}",
                module_name,
                module_id.name()
            );
        }
        Ok((module_id, compiled))
    }

    fn verify_module_upgrade_compatibility(
        &self,
        module_id: &ModuleId,
        compiled: &CompiledModule,
        module_bytes: &[u8],
        old_bytes: &[u8],
    ) -> Result<()> {
        if old_bytes == module_bytes {
            return Ok(());
        }

        let old_compiled = CompiledModule::deserialize_with_defaults(old_bytes)?;
        let old_norm = normalized::Module::new(&old_compiled);
        let new_norm = normalized::Module::new(compiled);

        Compatibility::full_check()
            .check(&old_norm, &new_norm)
            .map_err(|e| {
                anyhow::anyhow!(
                    "Incompatible module upgrade for {module_id} rejected: {e:?}. \
                     Existing resources/objects must remain layout-compatible; publish a compatible module or run an explicit migration path first."
                )
            })
    }
}
