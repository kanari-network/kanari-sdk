// Copyright (c) KanariNetwork, Inc.
// SPDX-License-Identifier: Apache-2.0

use super::*;
use kanari_types::coin::CoinModule;
use kanari_types::layout::MOVE_UID_BYTES;
use std::collections::{BTreeMap, BTreeSet};

impl MoveRuntime {
    /// Execute a Move entry function with the given arguments and context.
    pub fn execute_entry_function(
        &self,
        module_id: &ModuleId,
        function_name: &str,
        type_args: Vec<TypeTag>,
        args: Vec<Vec<u8>>,
        sender: Option<AccountAddress>,
        gas_info: Option<(u64, u64)>,
        timestamp: Option<u64>,
    ) -> Result<ChangeSet> {
        // Convenience wrapper: derive a tx hash when the caller does not supply
        // one (dev/test path). Production callers should use
        // `execute_entry_function_with_object_context_*` with an explicit hash.
        static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let counter = COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let mut input = Vec::new();
        input.extend_from_slice(TxContextModule::TX_HASH_DOMAIN);
        if let Some(s) = sender {
            input.extend_from_slice(s.as_ref());
        }
        input.extend_from_slice(
            &timestamp.unwrap_or(TxContextModule::DEFAULT_EPOCH_TIMESTAMP_MS).to_le_bytes(),
        );
        input.extend_from_slice(&counter.to_le_bytes());
        let tx_hash = Some(blake3(&input).to_vec());
        self.execute_entry_function_internal(
            module_id,
            function_name,
            type_args,
            args,
            ExecutionOptions::new(sender, gas_info, timestamp, tx_hash),
        )
        .map(|(changeset, _)| changeset)
    }

    /// Execute a Move entry function with full object context and persistence control.
    pub fn execute_entry_function_with_object_context_and_persistence(
        &self,
        module_id: &ModuleId,
        function_name: &str,
        type_args: Vec<TypeTag>,
        args: Vec<Vec<u8>>,
        context: EntryFunctionObjectContext,
    ) -> Result<ChangeSet> {
        self.execute_entry_function_with_object_context_returns(
            module_id,
            function_name,
            type_args,
            args,
            context,
        )
        .map(|(changeset, _)| changeset)
    }

    /// Execute any public Move function (entry or not) with full object context.
    pub fn execute_function_with_object_context_and_persistence(
        &self,
        module_id: &ModuleId,
        function_name: &str,
        type_args: Vec<TypeTag>,
        args: Vec<Vec<u8>>,
        context: EntryFunctionObjectContext,
    ) -> Result<ChangeSet> {
        self.execute_function_with_object_context_returns(
            module_id,
            function_name,
            type_args,
            args,
            context,
        )
        .map(|(changeset, _)| changeset)
    }

    pub fn execute_function_with_object_context_returns(
        &self,
        module_id: &ModuleId,
        function_name: &str,
        type_args: Vec<TypeTag>,
        args: Vec<Vec<u8>>,
        context: EntryFunctionObjectContext,
    ) -> Result<(ChangeSet, Vec<Vec<u8>>)> {
        self.execute_entry_function_internal(
            module_id,
            function_name,
            type_args,
            args,
            ExecutionOptions::new(
                context.sender,
                context.gas_info,
                context.timestamp,
                context.tx_hash,
            )
            .with_object_inputs(context.object_inputs)
            .with_persistence(context.persist_runtime_state)
            .with_state_overlay(context.state_overlay)
            .bypass_entry_check(),
        )
    }

    /// Same as
    /// [`execute_entry_function_with_object_context_and_persistence`](Self::execute_entry_function_with_object_context_and_persistence),
    /// but additionally returns the entry function's pure return values
    /// (BCS bytes per value) for callers that compose calls, such as the
    /// programmable transaction interpreter threading a `u64` across commands.
    pub fn execute_entry_function_with_object_context_returns(
        &self,
        module_id: &ModuleId,
        function_name: &str,
        type_args: Vec<TypeTag>,
        args: Vec<Vec<u8>>,
        context: EntryFunctionObjectContext,
    ) -> Result<(ChangeSet, Vec<Vec<u8>>)> {
        self.execute_entry_function_internal(
            module_id,
            function_name,
            type_args,
            args,
            ExecutionOptions::new(
                context.sender,
                context.gas_info,
                context.timestamp,
                context.tx_hash,
            )
            .with_object_inputs(context.object_inputs)
            .with_persistence(context.persist_runtime_state)
            .with_state_overlay(context.state_overlay),
        )
    }

    pub(super) fn execute_entry_function_internal(
        &self,
        module_id: &ModuleId,
        function_name: &str,
        type_args: Vec<TypeTag>,
        args: Vec<Vec<u8>>,
        options: ExecutionOptions,
    ) -> Result<(ChangeSet, Vec<Vec<u8>>)> {
        let ExecutionOptions {
            sender,
            gas_info,
            timestamp,
            tx_hash,
            object_inputs,
            persist_runtime_state,
            bypass_entry_check,
            state_overlay,
        } = options;

        // When no explicit tx hash is provided, derive a unique one per execution
        // so object ids derived via `tx_context::fresh_object_address` do not
        // collide across transactions sharing the same sender/timestamp.
        if tx_hash.is_none() {
            anyhow::bail!("tx_hash is required (no default derivation)");
        }

        let tx_hash = tx_hash.unwrap();
        let vm_guard = self.read_vm();
        let (resolver, resolver_trace) =
            self.resolver.tracing_clone_with_overlay(state_overlay.clone());
        let mut session = self.create_session_with_resolver(
            &vm_guard,
            resolver,
            state_overlay.clone(),
            Some(resolver_trace.clone()),
        );
        let mut deterministic_reads =
            std::collections::BTreeSet::from([crate::common::keys::module_key(
                module_id.address(),
                module_id.name().as_str(),
            )
            .into_bytes()]);

        // Preload object arguments so native object borrows can resolve them from extensions.
        let input_policy_snapshots = self.preload_objects_for_execution(
            &mut session,
            &object_inputs,
            sender,
            state_overlay.as_deref(),
        )?;

        let explicit_object_ids: HashSet<String> = object_inputs
            .iter()
            .map(|input| {
                crate::common::ids::canonical_object_id_invariant(&input.object_ref.object_id)
            })
            .collect();
        let mut used_explicit_object_bindings = HashSet::new();

        let mut ty_args_loaded = vec![];
        for tag in type_args.iter() {
            ty_args_loaded.push(session.load_type(tag).require("Object storage operation failed")?);
        }

        let ident = IdentStr::new(function_name).require("Invalid function name")?;

        let mut final_args = Self::preprocess_entry_args(args);
        // Derive canonical object ids for resolver traces once. Preloading
        // still works from the raw args so it can zero-pad display forms that
        // dropped leading zero bytes.
        let arg_object_ids = final_args
            .iter()
            .filter(|arg| arg.len() == AccountAddress::LENGTH)
            .filter_map(|arg| kanari_types::object::object_id_from_address_bytes(arg))
            .collect::<Vec<_>>();
        deterministic_reads
            .extend(arg_object_ids.iter().map(|id| format!("object:{id}").into_bytes()));
        // Well-known singletons (deny list) resolve without being declared.
        let singleton_policy_snapshot =
            self.preload_well_known_singletons(&mut session, state_overlay.as_deref())?;
        let tx_context_bytes = self.build_tx_context_bytes(sender, timestamp, Some(&tx_hash))?;

        let mut loaded_mutable_objects: Vec<LoadedMutableObject> = Vec::new();

        if let Ok(func) = session.load_function(module_id, ident, &ty_args_loaded) {
            // Skip storage lookups for scalar parameters whose BCS bytes can
            // never be object ids. The remaining arguments keep the prior
            // zero-padding behavior for stripped display forms.
            let scalar_primitive_args = {
                let probe = ParamProbe::new(&session, &ty_args_loaded);
                func.parameters
                    .iter()
                    .map(|param_type| {
                        matches!(
                            probe.type_tag_for_param(param_type),
                            Some(
                                TypeTag::Bool
                                    | TypeTag::U8
                                    | TypeTag::U16
                                    | TypeTag::U32
                                    | TypeTag::U64
                                    | TypeTag::U128
                                    | TypeTag::U256
                            )
                        )
                    })
                    .collect::<Vec<_>>()
            };
            let arg_policy_snapshots = self.preload_object_ids_from_args(
                &mut session,
                &final_args,
                &scalar_primitive_args,
                sender,
                state_overlay.as_deref(),
            )?;

            // Protocol-level regulated-coin input policy: denied senders and
            // paused coin types cannot use Coin objects as transaction inputs,
            // no matter which entry function is called. Evaluated here (from
            // the raw inputs, before binding) so entry code cannot bypass it.
            // Placed before `probe` borrows the session.
            self.enforce_coin_input_policy(
                &mut session,
                sender,
                &input_policy_snapshots,
                &arg_policy_snapshots,
                singleton_policy_snapshot.as_ref(),
                bypass_entry_check,
            )?;
            // KRC-721 has `store` for composability, so a package can call
            // `transfer::public_transfer` directly.  Enforce its
            // collection deny/pause policy here, before any entry code binds
            // the NFT, just as regulated coins are enforced above.
            self.enforce_krc721_input_policy(
                &mut session,
                sender,
                &input_policy_snapshots,
                &arg_policy_snapshots,
                singleton_policy_snapshot.as_ref(),
                bypass_entry_check,
            )?;

            let probe = ParamProbe::new(&session, &ty_args_loaded);
            let binding_requirements = probe.binding_requirements(&func.parameters);

            // System functions (bypass_entry_check) bind object references via the
            // plain 32-byte id argument path below rather than via declared
            // object_inputs, so the declared-binding count check does not apply.
            if !bypass_entry_check {
                Self::validate_object_input_bindings(&object_inputs, &binding_requirements, true)?;
            }

            for (i, param_type) in func.parameters.iter().enumerate() {
                let object_mutability = MoveRuntime::object_param_mutability(param_type, |t| {
                    probe.is_key_struct_param(t)
                });

                if i >= final_args.len() {
                    let needs_declared_object_input = !bypass_entry_check
                        && object_mutability.is_some()
                        && !probe.is_tx_context_param(param_type);
                    if needs_declared_object_input {
                        final_args.resize_with(i + 1, Vec::new);
                    } else {
                        break;
                    }
                }

                let mut bound_from_explicit_input = false;

                if final_args[i].is_empty()
                    && let Some(TypeTag::Struct(struct_tag)) = probe.type_tag_for_param(param_type)
                    && struct_tag.address == *module_id.address()
                    && struct_tag.module.as_str() == module_id.name().as_str()
                    && struct_tag.name.as_str() == module_id.name().as_str().to_ascii_uppercase()
                    && let Ok(layout) = session.type_to_type_layout(param_type)
                    && let Some(otw_bytes) = Self::synthesize_otw_bytes_from_layout(&layout)
                {
                    final_args[i] = otw_bytes;
                }

                // `vector<Coin<T>>` arguments carry BCS-encoded by-value
                // objects. Bind every UID against a declared object input and
                // replace caller-supplied bytes with authoritative stored data
                // before Move can see them.
                if let Some(coin_element_type) = Self::coin_vector_element_type(param_type, &probe)
                {
                    let bound = self.bind_coin_vector_arg(
                        &coin_element_type,
                        &final_args[i],
                        &object_inputs,
                        &mut used_explicit_object_bindings,
                        sender,
                        state_overlay.as_deref(),
                        &mut deterministic_reads,
                    )?;
                    final_args[i] = bound;
                }

                let explicit_binding_index =
                    if matches!(probe.type_tag_for_param(param_type), Some(TypeTag::Struct(_)))
                        || object_mutability.is_some()
                    {
                        let argument_address = AccountAddress::from_bytes(&final_args[i]).ok();
                        let matching_input = argument_address.and_then(|address| {
                            object_inputs.iter().enumerate().find_map(|(index, input)| {
                                if used_explicit_object_bindings.contains(&index) {
                                    return None;
                                }
                                AccountAddress::from_hex_literal(&input.object_ref.object_id)
                                    .ok()
                                    .filter(|input_address| *input_address == address)
                                    .map(|_| index)
                            })
                        });
                        matching_input.or_else(|| {
                            object_mutability.and_then(|_| {
                                object_inputs.iter().enumerate().find_map(|(index, _)| {
                                    (!used_explicit_object_bindings.contains(&index))
                                        .then_some(index)
                                })
                            })
                        })
                    } else {
                        None
                    };
                let bound_object_mutability = object_mutability
                    .or_else(|| explicit_binding_index.map(|index| object_inputs[index].mutable));

                if let Some(binding_index) = explicit_binding_index {
                    used_explicit_object_bindings.insert(binding_index);
                    let explicit_input = &object_inputs[binding_index];
                    let explicit_addr =
                        AccountAddress::from_hex_literal(&explicit_input.object_ref.object_id)
                            .with_context(|| {
                                format!(
                                    "Invalid explicit object input {} for parameter {}",
                                    explicit_input.object_ref.object_id, i
                                )
                            })?;
                    final_args[i] = explicit_addr.to_vec();
                    bound_from_explicit_input = true;
                }

                let is_potential_id = final_args[i].len() == 32;

                if is_potential_id
                    && bound_object_mutability.is_some()
                    && !probe.is_tx_context_param(param_type)
                {
                    let Ok(object_addr) = AccountAddress::from_bytes(final_args[i].as_slice())
                    else {
                        continue;
                    };
                    let object_id = crate::common::ids::object_id_for_address(&object_addr);
                    if !bound_from_explicit_input
                        && !explicit_object_ids.is_empty()
                        && !explicit_object_ids.contains(
                            &crate::common::ids::canonical_object_id_invariant(&object_id),
                        )
                    {
                        continue;
                    }

                    if let Some(stored_obj) =
                        self.get_object_for_execution(&object_id, state_overlay.as_deref())?
                    {
                        if let Some(expected_type) = probe.type_tag_for_param(param_type) {
                            let actual_type =
                                stored_obj.type_name.parse::<TypeTag>().map_err(|_| {
                                    anyhow::anyhow!(
                                        "Stored object {object_id} has invalid type tag {}",
                                        stored_obj.type_name
                                    )
                                })?;
                            anyhow::ensure!(
                                actual_type == expected_type,
                                "Object input {object_id} has type {actual_type}, expected {expected_type} for entry parameter {i}"
                            );
                        }

                        // Raw address args (not declared in object_inputs) may
                        // only touch sender-owned / system / zero-address
                        // objects. Objects declared explicitly in object_inputs
                        // opted into dependency tracking, so cross-owner reads
                        // (e.g. a co-owner approving a multisig proposal) are
                        // allowed here — Move-level authorization (is_owner,
                        // capability checks) still applies inside the called
                        // function.
                        let declared_explicitly = bound_from_explicit_input
                            || explicit_object_ids.contains(
                                &crate::common::ids::canonical_object_id_invariant(&object_id),
                            );
                        if !declared_explicitly && let Some(s_addr) = sender {
                            let sys_addr = KanariAddress::kanari_system_account_address();
                            let std_addr = KanariAddress::std_account_address();
                            if stored_obj.owner != s_addr
                                && stored_obj.owner != AccountAddress::ZERO
                                && stored_obj.owner != sys_addr
                                && stored_obj.owner != std_addr
                            {
                                return Err(anyhow::anyhow!("Ownership verification failed"));
                            }
                        }

                        final_args[i] = stored_obj.data.clone();

                        if object_mutability == Some(true) {
                            loaded_mutable_objects.push((
                                i,
                                stored_obj.id.clone(),
                                stored_obj.owner,
                                stored_obj.owner_kind.clone(),
                                stored_obj.type_name.clone(),
                                stored_obj.version,
                            ));
                        }
                    } else {
                        anyhow::bail!(
                            "Object input {object_id} for entry parameter {i} of {module_id}::{function_name} was not found"
                        );
                    }
                }
            }
            if func.parameters.len() == final_args.len() + 1
                && let Some(last_param_type) = func.parameters.last()
                && let Some(TypeTag::Struct(struct_tag)) = probe.type_tag_for_param(last_param_type)
                && Self::is_tx_context_struct(&struct_tag)
            {
                final_args.push(tx_context_bytes);
            }

            if final_args.len() == func.parameters.len() {
                for (index, (param_type, arg)) in
                    func.parameters.iter().zip(&final_args).enumerate()
                {
                    let value_type = match param_type {
                        RuntimeType::Reference(inner) | RuntimeType::MutableReference(inner) => {
                            inner
                        }
                        _ => param_type,
                    };
                    let Some(concrete_type) = probe.concrete_type_for_param(value_type) else {
                        continue;
                    };
                    let Ok(layout) = session.type_to_type_layout(&concrete_type) else {
                        continue;
                    };
                    if move_vm_types::values::Value::simple_deserialize(arg, &layout).is_none() {
                        let expected_type = probe
                            .type_tag_for_param(param_type)
                            .map(|tag| tag.to_string())
                            .unwrap_or_else(|| format!("{param_type:?}"));
                        anyhow::bail!(
                            "Failed to deserialize Move entry argument {index} for {module_id}::{function_name}: expected {expected_type}, received {} bytes",
                            arg.len()
                        );
                    }
                }
            }
        }

        // Extensions are already added by create_session_with_storage_ext() - no need to add again
        let provided_gas_limit = gas_info.map(|(limit, _)| limit).unwrap_or(1_000_000);
        let mut metered_gas = crate::kanari_gas_meter::KanariGasMeter::new(provided_gas_limit);
        let execution_result = if bypass_entry_check {
            session.execute_function_bypass_visibility(
                module_id,
                ident,
                ty_args_loaded,
                final_args,
                &mut metered_gas,
            )
        } else {
            session.execute_entry_function(
                module_id,
                ident,
                ty_args_loaded,
                final_args,
                &mut metered_gas,
            )
        };
        let vm_gas_used = metered_gas.gas_used();

        let mut cs = ChangeSet::new();

        match execution_result {
            Ok(return_values) => {
                // Pure return values (as opposed to mutable-reference
                // writebacks below) are surfaced to callers that compose
                // calls, e.g. programmable transactions threading a `u64`
                // across commands.
                let pure_return_values: Vec<Vec<u8>> =
                    return_values.return_values.iter().map(|(bytes, _)| bytes.clone()).collect();
                // Extract data from native extensions before finishing the session
                let SessionNativeOutputs {
                    transferred,
                    events: native_events,
                    saved,
                    deleted: native_deleted,
                    dynamic_fields: native_dynamic_fields,
                    borrowed,
                    claimed_witnesses,
                    child_links,
                } = SessionNativeOutputs::drain(session.get_native_extensions());

                let (res, _) = session.finish();
                let (move_changeset, events) = res.require("exec error")?;

                for (addr, account_changes) in move_changeset.accounts() {
                    for op in account_changes.resources().values() {
                        if let move_core_types::effects::Op::Delete = op {
                            cs.add_deleted_object(addr.to_hex_literal());
                        }
                    }
                }

                self.parse_move_changeset(&move_changeset, &mut cs);
                self.parse_move_events(&events, &mut cs);

                let mut processed_ids = HashSet::new();

                for (idx, data, _) in return_values.mutable_reference_outputs {
                    if let Some((_, id, owner, owner_kind, type_name, version)) =
                        loaded_mutable_objects.iter().find(|(i, _, _, _, _, _)| *i == idx as usize)
                    {
                        self.upsert_created_object(
                            &mut cs,
                            *owner,
                            owner_kind.clone(),
                            id,
                            type_name,
                            data.clone(),
                            version + 1,
                            "writeback",
                        );
                        processed_ids.insert(id.clone());
                    }
                }

                self.upsert_saved_and_borrowed_objects(
                    &mut cs,
                    &loaded_mutable_objects,
                    saved,
                    borrowed,
                    "saved",
                    "borrowed_mut",
                    &mut processed_ids,
                )?;

                if !bypass_entry_check {
                    self.enforce_coin_output_policy(
                        &vm_guard,
                        &cs,
                        &transferred,
                        state_overlay.clone(),
                        &resolver_trace,
                    )?;
                    self.enforce_krc721_output_policy(
                        &vm_guard,
                        &cs,
                        &transferred,
                        state_overlay.clone(),
                        &resolver_trace,
                    )?;
                }

                self.add_transferred_objects_to_changeset(
                    &mut cs,
                    transferred,
                    persist_runtime_state,
                    state_overlay.as_ref(),
                )?;

                SessionNativeOutputs::apply_simple_effects(
                    &mut cs,
                    native_events,
                    native_deleted,
                    native_dynamic_fields,
                );

                self.record_session_metadata_writes(
                    &mut cs,
                    claimed_witnesses,
                    child_links,
                    state_overlay.as_deref(),
                )?;

                if let Some((gas_limit, gas_price)) = gas_info {
                    let complexity = 1;
                    let gas_op = GasOperation::ExecuteFunction { complexity };
                    let (written, deleted) = self.calculate_storage_impact(
                        &move_changeset,
                        &cs,
                        state_overlay.as_ref(),
                    )?;
                    self.apply_gas_info(&mut cs, gas_limit, gas_price, gas_op, written, deleted)?;
                }
                cs.set_gas_used(cs.gas_used.max(vm_gas_used));

                if persist_runtime_state {
                    self.apply_and_persist_move_changeset(move_changeset, &cs)?;
                }

                let reads = match resolver_trace.lock() {
                    Ok(reads) => reads.clone(),
                    Err(poisoned) => poisoned.into_inner().clone(),
                };
                cs.record_resolver_reads(reads);
                cs.record_resolver_reads(deterministic_reads);
                // Every dynamic-field read in this transaction (including the
                // consensus policy gates) used the shared trace above, so the
                // access manifest can drop the blanket `df:*` fence.
                cs.dynamic_field_reads_traced = true;
                Ok((cs, pure_return_values))
            }
            Err(e) => {
                if let Some((gas_limit, gas_price)) = gas_info {
                    let penalty_complexity = 5;
                    let _ = self.apply_gas_info(
                        &mut cs,
                        gas_limit,
                        gas_price,
                        GasOperation::ExecuteFunction { complexity: penalty_complexity },
                        0,
                        0,
                    );
                    if persist_runtime_state {
                        self.persist_created_objects(&cs)?;
                    }
                }
                Err(anyhow::anyhow!("exec error: {:?}", e))
            }
        }
    }

    /// Create a session with the native extensions required by the runtime.
    pub(super) fn create_session_with_storage_ext<'r>(
        &'r self,
        vm_guard: &'r std::sync::RwLockReadGuard<'r, MoveVM>,
    ) -> Session<'r, 'r, KanariMoveResolver> {
        self.create_session_with_resolver(vm_guard, self.resolver.clone(), None, None)
    }

    /// Recognize `vector<0x2::coin::Coin<T>>` and return the concrete coin type
    /// (`0x2::coin::Coin<T>`) used for authoritative type verification.
    fn coin_vector_element_type(
        param_type: &RuntimeType,
        probe: &ParamProbe<'_, '_, '_>,
    ) -> Option<TypeTag> {
        let RuntimeType::Vector(element_type) = param_type else {
            return None;
        };
        let tag = probe.type_tag_for_param(element_type)?;
        match &tag {
            TypeTag::Struct(struct_tag)
                if struct_tag.address == KanariAddress::kanari_system_account_address()
                    && struct_tag.module.as_str() == CoinModule::COIN_MODULE
                    && struct_tag.name.as_str() == CoinModule::COIN_STRUCT =>
            {
                Some(tag)
            }
            _ => None,
        }
    }

    /// Decode a BCS vector length (ULEB128) and return the prefix length plus
    /// the decoded element count. The prefix is preserved verbatim when the
    /// argument is rewritten.
    fn decode_bcs_vector_length(raw_arg: &[u8]) -> Result<(usize, usize)> {
        let mut offset = 0usize;
        let mut length = 0usize;
        let mut shift = 0u32;
        loop {
            let byte = *raw_arg.get(offset).context("Truncated BCS vector length")?;
            offset += 1;
            let shifted = usize::from(byte & 0x7f)
                .checked_shl(shift)
                .context("Malformed BCS vector length")?;
            length = length.checked_add(shifted).context("Malformed BCS vector length")?;
            if byte & 0x80 == 0 {
                break;
            }
            shift = shift.checked_add(7).context("Malformed BCS vector length")?;
        }
        Ok((offset, length))
    }

    /// Bind a BCS `vector<Coin<T>>` argument to declared object inputs.
    ///
    /// Each element is `[32-byte UID][u64 LE balance]`. The UID must resolve to
    /// a declared input that no other parameter has already consumed; the
    /// stored object must be owned by the sender and have exactly the coin type
    /// expected by the entry signature. Authoritative stored bytes replace the
    /// raw element (the ULEB128 length prefix is left untouched), and an
    /// `object:<id>` read is recorded for every bound element.
    pub(super) fn bind_coin_vector_arg(
        &self,
        expected_coin_type: &TypeTag,
        raw_arg: &[u8],
        object_inputs: &[ObjectInput],
        used_inputs: &mut HashSet<usize>,
        sender: Option<AccountAddress>,
        state_overlay: Option<&BTreeMap<Vec<u8>, Option<Vec<u8>>>>,
        deterministic_reads: &mut BTreeSet<Vec<u8>>,
    ) -> Result<Vec<u8>> {
        const COIN_BCS_LEN: usize = MOVE_UID_BYTES + std::mem::size_of::<u64>();

        let (prefix_len, element_count) = Self::decode_bcs_vector_length(raw_arg)?;
        let body = raw_arg.get(prefix_len..).context("Truncated BCS vector body")?;
        let expected_body_len = element_count
            .checked_mul(COIN_BCS_LEN)
            .context("Malformed BCS vector<Coin<T>> length")?;
        ensure!(
            body.len() == expected_body_len,
            "Malformed BCS vector<Coin<T>> entry argument: expected {expected_body_len} element bytes, got {}",
            body.len()
        );

        let mut bound = Vec::with_capacity(raw_arg.len());
        bound.extend_from_slice(&raw_arg[..prefix_len]);

        for element in body.chunks(COIN_BCS_LEN) {
            let address = AccountAddress::from_bytes(&element[..MOVE_UID_BYTES])
                .map_err(|error| anyhow::anyhow!("Invalid coin UID in vector argument: {error}"))?;
            let object_id = crate::common::ids::object_id_for_address(&address);
            let canonical_id = crate::common::ids::canonical_object_id(&object_id)
                .context("Invalid coin object id in vector argument")?;

            let binding_index = object_inputs
                .iter()
                .enumerate()
                .find_map(|(index, input)| {
                    if used_inputs.contains(&index) {
                        return None;
                    }
                    crate::common::ids::canonical_object_id(&input.object_ref.object_id)
                        .filter(|declared| *declared == canonical_id)
                        .map(|_| index)
                })
                .ok_or_else(|| {
                    anyhow::anyhow!(
                        "Coin input {object_id} in vector argument is not a declared object input"
                    )
                })?;

            let stored = self
                .get_object_for_execution(&canonical_id, state_overlay)?
                .with_context(|| format!("Declared coin input {object_id} was not found"))?;
            ensure!(
                Some(stored.owner) == sender,
                "Object input {object_id} owner does not match transaction sender"
            );
            let actual_type = stored.type_name.parse::<TypeTag>().map_err(|_| {
                anyhow::anyhow!(
                    "Stored object {object_id} has invalid type tag {}",
                    stored.type_name
                )
            })?;
            ensure!(
                actual_type == *expected_coin_type,
                "Object input {object_id} has type {actual_type}, expected {expected_coin_type}"
            );
            ensure!(
                stored.data.len() == COIN_BCS_LEN,
                "Declared coin input {object_id} has invalid BCS data length {}",
                stored.data.len()
            );
            ensure!(
                stored.data[..MOVE_UID_BYTES] == element[..MOVE_UID_BYTES],
                "Declared coin input {object_id} UID does not match its stored data"
            );

            used_inputs.insert(binding_index);
            deterministic_reads.insert(format!("object:{canonical_id}").into_bytes());
            bound.extend_from_slice(&stored.data);
        }

        Ok(bound)
    }
}
