// Copyright (c) KanariNetwork, Inc.
// SPDX-License-Identifier: Apache-2.0

//! Entry-function execution with object context: argument binding,
//! session execution and changeset production.

use super::{
    AccountAddress, ChangeSet, Context, EntryFunctionObjectContext, ExecutionOptions, GasOperation,
    HashSet, IdentStr, KanariAddress, KanariMoveResolver, KanariUnwrapExt, LoadedMutableObject,
    ModuleId, MoveRuntime, MoveTypeLayout, MoveVM, MoveValue, ObjectInput, ObjectOwnerKind,
    ParamProbe, Result, RuntimeType, Session, SessionNativeOutputs, TypeTag, ensure,
};
use kanari_types::coin::CoinModule;
use kanari_types::genesis::GenesisModule;
use kanari_types::layout::MOVE_UID_BYTES;
use std::collections::BTreeSet;

fn return_can_materialize_object(
    resolved_key_type: bool,
    type_tag: Option<&TypeTag>,
    bytes: &[u8],
) -> bool {
    resolved_key_type && type_tag.is_some() && bytes.len() >= MOVE_UID_BYTES
}

/// Depth bound for walking a parameter's type tree when proving that it
/// cannot smuggle an object through a wrapper. Recursive generic types are
/// cut off here and treated as containing an object (fail closed).
const MAX_PARAM_SHAPE_DEPTH: usize = 64;

/// Whether `ty` is a `key` struct or contains one anywhere below a wrapper
/// (a vector, `Option`, a non-key struct field, ...). References are
/// transparent. Used to reject parameters whose bytes the entry binding code
/// does not rewrite but which carry an object value, since such bytes reach
/// transfer natives caller-supplied and could forge a UID.
fn type_contains_key_struct(
    ty: &RuntimeType,
    probe: &ParamProbe<'_, '_, '_>,
    depth: usize,
) -> bool {
    if depth > MAX_PARAM_SHAPE_DEPTH {
        return true;
    }
    match ty {
        RuntimeType::Reference(inner) | RuntimeType::MutableReference(inner) => {
            type_contains_key_struct(inner, probe, depth + 1)
        }
        RuntimeType::Vector(inner) => type_contains_key_struct(inner, probe, depth + 1),
        RuntimeType::TyParam(_) => probe.is_key_struct_param(ty),
        RuntimeType::Struct(_) | RuntimeType::StructInstantiation(_) => {
            if probe.is_key_struct_param(ty) {
                return true;
            }
            let (index, type_args): (_, &[RuntimeType]) = match ty {
                RuntimeType::Struct(index) => (*index, &[]),
                RuntimeType::StructInstantiation(instantiation) => {
                    (instantiation.0, instantiation.1.as_slice())
                }
                _ => unreachable!(),
            };
            let Some(struct_type) = probe.session.get_struct_type(index) else {
                // Unknown struct definition: fail closed.
                return true;
            };
            struct_type.fields.iter().any(|field| {
                field.subst(type_args).map_or(true, |field_type| {
                    type_contains_key_struct(&field_type, probe, depth + 1)
                })
            })
        }
        _ => false,
    }
}

/// Whether the entry binding code rewrites this parameter with authoritative
/// stored bytes: a direct object parameter (key struct by value, or a struct
/// reference) or the supported `vector<Coin<T>>` shape. `TxContext` is
/// supplied by the runtime.
fn is_bound_object_param(param_type: &RuntimeType, probe: &ParamProbe<'_, '_, '_>) -> bool {
    if probe.is_tx_context_param(param_type) {
        return true;
    }
    if MoveRuntime::coin_vector_element_type(param_type, probe).is_some() {
        return true;
    }
    MoveRuntime::object_param_mutability(param_type, |ty| probe.is_key_struct_param(ty)).is_some()
}

impl MoveRuntime {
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
            .with_state_view(context.state_view)
            .with_ids_created(context.ids_created)
            .with_epoch(context.epoch),
        )
    }

    pub(in crate::move_runtime) fn execute_entry_function_internal(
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
            enforce_callable_surface,
            state_view,
            ids_created,
            epoch,
        } = options;

        // When no explicit tx hash is provided, object ids derived via
        // `tx_context::fresh_object_address` are unsafe to execute.
        let tx_hash = tx_hash.require("tx_hash is required (no default derivation)")?;
        // One meter spans policy gate reads and entry execution, so deny-list
        // work is charged to the transaction instead of running for free.
        let provided_gas_limit = super::super::protocol::gas_limit_or_default(gas_info);
        let mut metered_gas = crate::kanari_gas_meter::KanariGasMeter::new(provided_gas_limit);
        let vm_guard = self.read_vm();
        let (resolver, resolver_trace) =
            self.resolver.tracing_clone_with_overlay(state_view.clone());
        let mut session = self.create_session_with_resolver(
            &vm_guard,
            resolver,
            state_view.clone(),
            Some(resolver_trace.clone()),
        );
        let mut deterministic_reads =
            std::collections::BTreeSet::from([crate::common::keys::module_key(
                module_id.address(),
                module_id.name().as_str(),
            )
            .into_bytes()]);

        let input_policy_snapshots =
            self.preload_objects_for_execution(&object_inputs, state_view.as_ref())?;

        // One declared input per object: two entries for the same id would bind
        // it twice and hand Move two copies of one object.
        let mut explicit_object_ids: HashSet<String> = HashSet::new();
        for input in &object_inputs {
            let id = crate::common::ids::canonical_object_id(&input.object_ref.object_id)
                .unwrap_or_else(|| input.object_ref.object_id.clone());
            anyhow::ensure!(
                explicit_object_ids.insert(id),
                "Duplicate object input {}: an object may be declared only once per transaction",
                input.object_ref.object_id
            );
        }
        let mut used_explicit_object_bindings = HashSet::new();

        let mut ty_args_loaded = vec![];
        for tag in &type_args {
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
            .extend(arg_object_ids.iter().map(|id| crate::common::keys::object_latest_key(id)));
        let singleton_policy_snapshot = self.preload_well_known_singletons(state_view.as_ref())?;
        let tx_context_bytes =
            self.build_tx_context_bytes(sender, timestamp, Some(&tx_hash), ids_created, epoch)?;

        let mut loaded_mutable_objects: Vec<LoadedMutableObject> = Vec::new();
        // Object ids bound to entry parameters taken by value (not &/&mut):
        // the PTB executor uses this to enforce argument linearity.
        let mut consumed_objects: std::collections::BTreeSet<String> =
            std::collections::BTreeSet::new();
        // Filled inside the load_function block below (where the function
        // signature and probe are still in scope) and consumed after the
        // session finishes: per-return element splitting plus by-value
        // object candidates for materialization.
        let mut return_value_elements: Vec<Vec<Vec<u8>>> = Vec::new();
        let mut returned_object_candidates: Vec<(Vec<u8>, TypeTag)> = Vec::new();
        let mut return_type_tags: Vec<Option<TypeTag>> = Vec::new();
        let mut return_type_is_key: Vec<bool> = Vec::new();

        if let Ok(func) = session.load_function(module_id, ident, &ty_args_loaded) {
            // Callable surface for transactions: `public` functions and entry
            // functions. `public(package)` and private non-entry functions are
            // only reachable from framework/system code, which does not set
            // `enforce_callable_surface`.
            if enforce_callable_surface {
                // Resolve through the execution overlay, not just base storage:
                // a module published earlier in this same checkpoint is visible
                // to the VM but absent from the base resolver. Using the base
                // resolver here silently skipped the visibility check and let
                // transactions reach private functions of freshly published
                // modules. The VM itself rejects genuinely missing modules.
                if let Some(module_bytes) = self
                    .resolver
                    .state
                    .with_overlay(state_view.clone())
                    .try_get_module(module_id)
                    .map_err(|e| anyhow::anyhow!("Failed to load module {module_id}: {e:?}"))?
                {
                    let module = move_binary_format::CompiledModule::deserialize_with_defaults(
                        &module_bytes,
                    )
                    .map_err(|e| {
                        anyhow::anyhow!("Module {module_id} is not valid bytecode: {e:?}")
                    })?;
                    let function = module
                        .function_defs()
                        .iter()
                        .find(|definition| {
                            let handle = module.function_handle_at(definition.function);
                            module.identifier_at(handle.name).as_str() == function_name
                        })
                        .ok_or_else(|| {
                            anyhow::anyhow!("Function {module_id}::{function_name} not found")
                        })?;
                    let callable = matches!(
                        function.visibility,
                        move_binary_format::file_format::Visibility::Public
                    ) || function.is_entry;
                    anyhow::ensure!(
                        callable,
                        "Function {module_id}::{function_name} is not callable from a transaction"
                    );
                }
            }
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
                &final_args,
                &scalar_primitive_args,
                state_view.as_ref(),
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
                let object_mutability =
                    Self::object_param_mutability(param_type, |t| probe.is_key_struct_param(t));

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

                // Only `init` may receive a synthesized one-time witness.
                // Ordinary entry calls taking `M::M` must not be handed the
                // module's OTW: that would grant witness-gated authority.
                if function_name == GenesisModule::INIT_FUNCTION
                    && final_args[i].is_empty()
                    && let Some(TypeTag::Struct(struct_tag)) = probe.type_tag_for_param(param_type)
                    && struct_tag.address == *module_id.address()
                    && struct_tag.module.as_str() == module_id.name().as_str()
                    && struct_tag.name.as_str() == module_id.name().as_str().to_ascii_uppercase()
                    && let Ok(layout) = session.type_to_type_layout(param_type)
                    && let Some(otw_bytes) = Self::synthesize_otw_bytes_from_layout(&layout)
                {
                    final_args[i] = otw_bytes;
                }

                // Only direct object parameters and `vector<Coin<T>>` are
                // rewritten from declared inputs. Any other shape that nests an
                // object (`Option<Coin<T>>`, a non-key struct holding a key
                // struct, nested vectors, ...) would reach transfer natives as
                // caller-supplied bytes and could forge a UID. Fail closed.
                if !is_bound_object_param(param_type, &probe)
                    && type_contains_key_struct(param_type, &probe, 0)
                {
                    anyhow::bail!(
                        "Unsupported object parameter {i}: nested objects are only supported as direct object parameters or vector<Coin<T>>"
                    );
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
                        state_view.as_ref(),
                        &mut deterministic_reads,
                        &mut consumed_objects,
                    )?;
                    final_args[i] = bound;
                } else if let RuntimeType::Vector(inner) = param_type
                    && Self::object_param_mutability(inner, |t| probe.is_key_struct_param(t))
                        .is_some()
                {
                    // Any other vector of objects would be handed to the VM as
                    // caller-supplied bytes: a forged element could carry a
                    // victim's UID through a transfer native. Fail closed.
                    anyhow::bail!(
                        "Unsupported object vector parameter {i}: only vector<Coin<T>> object vectors are supported"
                    );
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

                // An object parameter that did not bind a declared input must
                // never be handed the caller's raw bytes: the VM would
                // deserialize them into an object with a forged UID/owner.
                // Object values produced by earlier commands are synthesized
                // as declared inputs by the PTB executor, so they bind above.
                if bound_object_mutability.is_some()
                    && explicit_binding_index.is_none()
                    && !probe.is_tx_context_param(param_type)
                {
                    anyhow::bail!(
                        "Object argument {i} for entry parameter {param_type:?} was not bound to a declared object input"
                    );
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
                        && !explicit_object_ids.contains(&object_id)
                    {
                        continue;
                    }

                    if let Some(stored_obj) =
                        self.get_object_for_execution(&object_id, state_view.as_ref())?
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

                        if let Some(s_addr) = sender {
                            let sys_addr = KanariAddress::kanari_system_account_address();
                            let std_addr = KanariAddress::std_account_address();
                            match &stored_obj.owner_kind {
                                ObjectOwnerKind::Shared { .. } => {
                                    // Shared objects are only ever borrowed:
                                    // binding one by value would consume it and
                                    // delete it from the shared object set.
                                    anyhow::ensure!(
                                        matches!(
                                            param_type,
                                            RuntimeType::Reference(_)
                                                | RuntimeType::MutableReference(_)
                                        ),
                                        "Shared object input {object_id} must be passed by reference, not by value"
                                    );
                                }
                                ObjectOwnerKind::Immutable => {
                                    // Immutable objects are read-only: binding one by
                                    // value hands the callee a consumable copy whose
                                    // delete/write-back is not rejected by the apply
                                    // layer's immutable guard. The declared-binding
                                    // check enforces this too, but it is skipped on
                                    // the adapter path (`bypass_entry_check`), so the
                                    // rule is repeated here unconditionally.
                                    anyhow::ensure!(
                                        matches!(param_type, RuntimeType::Reference(_)),
                                        "Immutable object input {object_id} must be passed by immutable reference"
                                    );
                                }
                                ObjectOwnerKind::AddressOwner(_) => {
                                    // Zero/system-owned objects stay readable
                                    // by anyone (framework singletons), but a
                                    // mutable borrow still requires the sender
                                    // to be the owner: otherwise anyone could
                                    // spend coins transferred to 0x0 or held
                                    // by a system address.
                                    let system_owned_readonly = (stored_obj.owner
                                        == AccountAddress::ZERO
                                        || stored_obj.owner == sys_addr
                                        || stored_obj.owner == std_addr)
                                        && object_mutability != Some(true);
                                    if stored_obj.owner != s_addr && !system_owned_readonly {
                                        anyhow::bail!(
                                            "Object input {object_id} is owned by {}, not transaction sender {s_addr}",
                                            stored_obj.owner
                                        );
                                    }
                                }
                                ObjectOwnerKind::ObjectOwner(parent_id) => {
                                    let canonical_parent =
                                        crate::common::ids::canonical_object_id(parent_id)
                                            .unwrap_or_else(|| parent_id.clone());
                                    anyhow::bail!(
                                        "Object input {object_id} is object-owned by {canonical_parent}; child objects are not top-level inputs in the closed-ownership model"
                                    );
                                }
                            }
                        }

                        final_args[i] = stored_obj.data.clone();

                        let by_value = !matches!(
                            param_type,
                            RuntimeType::Reference(_) | RuntimeType::MutableReference(_)
                        );
                        if by_value && object_mutability.is_some() {
                            consumed_objects.insert(stored_obj.id.clone());
                        }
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
                            .map_or_else(|| format!("{param_type:?}"), |tag| tag.to_string());
                        anyhow::bail!(
                            "Failed to deserialize Move entry argument {index} for {module_id}::{function_name}: expected {expected_type}, received {} bytes",
                            arg.len()
                        );
                    }
                }
            }
            // Capture per-return type tags and resolved key abilities
            // (unwrapping vectors to their element type) while the function
            // signature and probe are still in scope. Only a resolved Move
            // `key` type may later be materialized as an object; byte prefixes
            // and compound layouts are never used as an object heuristic.
            for return_type in &func.return_ {
                let tag_ty = match return_type {
                    RuntimeType::Vector(inner) => Some(inner.as_ref()),
                    ty => Some(ty),
                };
                return_type_tags.push(tag_ty.and_then(|ty| probe.type_tag_for_param(ty)));
                return_type_is_key.push(tag_ty.is_some_and(|ty| probe.is_key_struct_param(ty)));
            }
        }

        // Extensions are already added by create_session_with_storage_ext() - no need to add again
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
        cs.consumed_objects = consumed_objects.into_iter().collect();

        match execution_result {
            Ok(return_values) => {
                // Pure return values (as opposed to mutable-reference
                // writebacks below) are surfaced to callers that compose
                // calls, e.g. programmable transactions threading a `u64`
                // across commands.
                let pure_return_values: Vec<Vec<u8>> =
                    return_values.return_values.iter().map(|(bytes, _)| bytes.clone()).collect();
                // Split vector returns into per-element BCS bytes (layout-
                // aware, so variable-size elements stay exact) and collect
                // by-value object returns for materialization below: the VM
                // does not put returned objects into storage effects, so the
                // adapter owns them (Sui-style) and must re-create them.
                // Return-type metadata was captured before execution (above).
                for (idx, (bytes, layout)) in return_values.return_values.iter().enumerate() {
                    let parsed = MoveValue::simple_deserialize(bytes, layout);
                    match (layout, &parsed) {
                        (MoveTypeLayout::Vector(_inner_layout), Ok(MoveValue::Vector(values))) => {
                            let elements: Vec<Vec<u8>> = values
                                .iter()
                                .filter_map(|value| value.simple_serialize())
                                .collect();
                            if let Some(Some(tag)) = return_type_tags.get(idx) {
                                for element in &elements {
                                    if !return_can_materialize_object(
                                        return_type_is_key.get(idx).copied().unwrap_or(false),
                                        Some(tag),
                                        element,
                                    ) {
                                        continue;
                                    }
                                    returned_object_candidates.push((element.clone(), tag.clone()));
                                }
                            }
                            return_value_elements.push(elements);
                        }
                        (MoveTypeLayout::Struct(_), _) => {
                            return_value_elements.push(Vec::new());
                            if let Some(Some(tag)) = return_type_tags.get(idx)
                                && return_can_materialize_object(
                                    return_type_is_key.get(idx).copied().unwrap_or(false),
                                    Some(tag),
                                    bytes,
                                )
                            {
                                returned_object_candidates.push((bytes.clone(), tag.clone()));
                            }
                        }
                        _ => return_value_elements.push(Vec::new()),
                    }
                }
                // Extract data from native extensions before finishing the session
                let SessionNativeOutputs {
                    transferred,
                    events: native_events,
                    deleted: native_deleted,
                    dynamic_fields: native_dynamic_fields,
                    claimed_witnesses,
                } = SessionNativeOutputs::drain(session.get_native_extensions());

                let (res, _) = session.finish();
                let (move_changeset, events) = res.require("exec error")?;

                // Global-storage effects are rejected by the parser; object
                // deletion flows through `object::delete` instead.
                self.parse_move_changeset(&move_changeset, &mut cs)?;
                self.parse_move_events(&events, &mut cs);

                // Materialize by-value object returns owned by the sender.
                // Objects already recorded as created (transfers/writes) or
                // pre-existing in storage are skipped — only genuinely new
                // returned objects are re-created here.
                cs.return_value_elements = return_value_elements;
                if let Some(s_addr) = sender {
                    for (obj_bytes, type_tag) in &returned_object_candidates {
                        if obj_bytes.len() < MOVE_UID_BYTES {
                            continue;
                        }
                        let Ok(addr) = AccountAddress::from_bytes(&obj_bytes[..MOVE_UID_BYTES])
                        else {
                            continue;
                        };
                        let object_id = crate::common::ids::object_id_for_address(&addr);
                        let Some(canonical_id) =
                            crate::common::ids::canonical_object_id(&object_id)
                        else {
                            continue;
                        };
                        if cs.created_objects.iter().any(|(id, _)| {
                            crate::common::ids::canonical_object_id(id).as_deref()
                                == Some(canonical_id.as_str())
                        }) {
                            continue;
                        }
                        // A by-value object parameter can be returned with new
                        // contents. That is a write-back, not a no-op: upsert
                        // the returned bytes at the next version instead of
                        // discarding them (which lost the consumed counterpart
                        // and broke supply accounting).
                        let existing =
                            self.get_object_for_execution(&object_id, state_view.as_ref())?;
                        let version = existing
                            .as_ref()
                            .map_or(kanari_types::object::INITIAL_OBJECT_VERSION, |object| {
                                object.version.saturating_add(1)
                            });
                        cs.created_objects.push((
                            canonical_id,
                            crate::changeset::CreatedObject {
                                owner: s_addr,
                                owner_kind: ObjectOwnerKind::address_owner(&s_addr),
                                uid: Some(kanari_types::object::UIDRecord::new(addr)),
                                id: None,
                                type_name: type_tag.to_string(),
                                data: obj_bytes.clone(),
                                version,
                            },
                        ));
                    }
                }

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
                            data,
                            version + 1,
                            "writeback",
                        );
                        processed_ids.insert(id.clone());
                    }
                }

                // Policy is enforced regardless of `bypass_entry_check`: the
                // bypass exists for the entry-signature/visibility rule, not
                // to disable the deny-list or regulated-coin gates.
                self.enforce_coin_output_policy(
                    &vm_guard,
                    &cs,
                    &transferred,
                    state_view.clone(),
                    &resolver_trace,
                )?;
                self.enforce_krc721_output_policy(
                    &vm_guard,
                    &cs,
                    &transferred,
                    state_view.clone(),
                    &resolver_trace,
                )?;

                self.add_transferred_objects_to_changeset(
                    &mut cs,
                    transferred,
                    state_view.as_ref(),
                )?;

                SessionNativeOutputs::apply_simple_effects(
                    &mut cs,
                    native_events,
                    native_deleted,
                    native_dynamic_fields,
                    state_view.as_ref(),
                );

                self.record_session_metadata_writes(
                    &mut cs,
                    claimed_witnesses,
                    state_view.as_ref(),
                )?;

                // Objects consumed by value that were not re-created, returned
                // or transferred no longer exist at the top level: they were
                // wrapped into another object or dropped. Mark them deleted so
                // state and the supply inventory stop counting them.
                // A returned object is still owned by the caller: its BCS
                // starts with the UID, so collect returned ids first. Scalar
                // object returns are only in `returned_object_candidates`
                // (`cs.return_values` is filled by the adapter afterwards).
                let returned_ids: std::collections::BTreeSet<String> = cs
                    .return_values
                    .iter()
                    .chain(cs.return_value_elements.iter().flatten())
                    .chain(returned_object_candidates.iter().map(|(bytes, _)| bytes))
                    .filter_map(|value| {
                        let addr = AccountAddress::from_bytes(value.get(..MOVE_UID_BYTES)?).ok()?;
                        let id = crate::common::ids::object_id_for_address(&addr);
                        crate::common::ids::canonical_object_id(&id)
                    })
                    .collect();
                let consumed_ids = cs.consumed_objects.clone();
                for consumed_id in &consumed_ids {
                    let canonical = crate::common::ids::canonical_object_id(consumed_id);
                    let still_present = cs.created_objects.iter().any(|(created_id, _)| {
                        crate::common::ids::canonical_object_id(created_id) == canonical
                    });
                    let already_deleted = cs.deleted_objects.iter().any(|deleted_id| {
                        crate::common::ids::canonical_object_id(deleted_id) == canonical
                    });
                    let returned = canonical.as_ref().is_some_and(|id| returned_ids.contains(id));
                    if !still_present && !already_deleted && !returned {
                        // Consumed objects were loaded as declared inputs (or
                        // are readable from the execution view), so record the
                        // deletion with its full pre-consumption ref when known.
                        let declared_ref = object_inputs
                            .iter()
                            .map(|input| &input.object_ref)
                            .find(|object_ref| {
                                crate::common::ids::canonical_object_id(&object_ref.object_id)
                                    == canonical
                            })
                            .cloned();
                        match declared_ref.or_else(|| {
                            SessionNativeOutputs::resolve_deleted_ref(
                                &cs,
                                consumed_id,
                                None,
                                state_view.as_ref(),
                            )
                        }) {
                            Some(object_ref) => cs.add_deleted_object_ref(object_ref),
                            None => cs.deleted_objects.push(consumed_id.clone()),
                        }
                    }
                }

                if let Some((gas_limit, gas_price)) = gas_info {
                    let complexity = 1;
                    let gas_op = GasOperation::ExecuteFunction { complexity };
                    let (written, deleted) =
                        self.calculate_storage_impact(&move_changeset, &cs, state_view.as_ref())?;
                    self.apply_gas_info(&mut cs, gas_limit, gas_price, gas_op, written, deleted)?;
                }
                cs.set_gas_used(cs.gas_used.max(vm_gas_used));

                if persist_runtime_state {
                    self.commit_standalone_changeset(&cs)?;
                }

                let reads = match resolver_trace.lock() {
                    Ok(mut reads) => std::mem::take(&mut *reads),
                    Err(poisoned) => std::mem::take(&mut *poisoned.into_inner()),
                };
                cs.record_resolver_reads(reads);
                cs.record_resolver_reads(deterministic_reads);
                // Capture the exact owner/parent index key each deletion
                // mutates (from the pre-delete object), so the access
                // manifest can skip the coarse global deletion fences when
                // every deletion is covered. Unresolvable deletions simply
                // stay uncovered and keep the fences (fail-closed).
                for deleted_id in cs.deleted_objects.clone() {
                    // Pre-delete owner from committed/speculative state, or
                    // from an object created earlier in this same changeset.
                    let resolved =
                        match self.get_object_for_execution(&deleted_id, state_view.as_ref()) {
                            Ok(Some(stored)) => Some((stored.owner, stored.owner_kind)),
                            _ => cs
                                .created_objects
                                .iter()
                                .find(|(created_id, _)| {
                                    crate::common::ids::canonical_object_id(created_id)
                                        == crate::common::ids::canonical_object_id(&deleted_id)
                                })
                                .map(|(_, created)| (created.owner, created.owner_kind.clone())),
                        };
                    if let Some((owner, owner_kind)) = resolved {
                        let key = match &owner_kind {
                            ObjectOwnerKind::ObjectOwner(parent) => {
                                crate::common::ids::canonical_object_id(parent)
                                    .and_then(|parent| {
                                        AccountAddress::from_hex_literal(&parent).ok()
                                    })
                                    .map(|addr| {
                                        crate::common::keys::object_owned_objects_key(&addr)
                                    })
                            }
                            ObjectOwnerKind::Shared { .. } => None,
                            ObjectOwnerKind::AddressOwner(_) | ObjectOwnerKind::Immutable => {
                                Some(crate::common::keys::owner_access_key(&owner.to_hex_literal()))
                            }
                        };
                        cs.record_deleted_object_index_key(&deleted_id, key);
                    }
                }
                // Every dynamic-field read in this transaction (including the
                // consensus policy gates) used the shared trace above, so the
                // access manifest can drop the blanket dynamic-field fence.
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
                }
                Err(anyhow::anyhow!("exec error: {e:?}"))
            }
        }
    }

    /// Create a session with the native extensions required by the runtime.
    pub(in crate::move_runtime) fn create_session_with_storage_ext<'r>(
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

    /// Bind a BCS `vector<Coin<T>>` argument to declared object inputs.
    ///
    /// Each element is `[32-byte UID][u64 LE balance]`. The UID must resolve to
    /// a declared input that no other parameter has already consumed; the
    /// stored object must be owned by the sender and have exactly the coin type
    /// expected by the entry signature. Authoritative stored bytes replace the
    /// raw element (the ULEB128 length prefix is left untouched), and an
    /// `object:<id>` read is recorded for every bound element.
    pub(in crate::move_runtime) fn bind_coin_vector_arg(
        &self,
        expected_coin_type: &TypeTag,
        raw_arg: &[u8],
        object_inputs: &[ObjectInput],
        used_inputs: &mut HashSet<usize>,
        sender: Option<AccountAddress>,
        state_view: Option<&crate::StateViewRef>,
        deterministic_reads: &mut BTreeSet<Vec<u8>>,
        consumed_objects: &mut BTreeSet<String>,
    ) -> Result<Vec<u8>> {
        const COIN_BCS_LEN: usize = MOVE_UID_BYTES + std::mem::size_of::<u64>();

        // BCS vector length prefix (ULEB128) decoded by the shared codec; the
        // prefix bytes are preserved verbatim when the argument is rewritten.
        let (element_count, prefix_len) = kanari_types::bcs_codec::read_uleb128(raw_arg, 0)
            .context("Malformed BCS vector length")?;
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
                .get_object_for_execution(&canonical_id, state_view)?
                .with_context(|| format!("Declared coin input {object_id} was not found"))?;
            if let Some(s_addr) = sender {
                match &stored.owner_kind {
                    // Vector elements are passed by value. Shared and
                    // immutable objects may only be passed by reference, so
                    // reject them here instead of relying on apply-layer
                    // supply checks to catch the hand-off later.
                    ObjectOwnerKind::Shared { .. } | ObjectOwnerKind::Immutable => {
                        anyhow::bail!(
                            "Coin input {object_id} is shared/immutable and cannot be passed by value in a vector argument"
                        );
                    }
                    ObjectOwnerKind::AddressOwner(_) => {
                        ensure!(
                            stored.owner == s_addr,
                            "Object input {object_id} is owned by {}, not transaction sender {s_addr}",
                            stored.owner
                        );
                    }
                    ObjectOwnerKind::ObjectOwner(parent_id) => {
                        let canonical_parent = crate::common::ids::canonical_object_id(parent_id)
                            .unwrap_or_else(|| parent_id.clone());
                        anyhow::bail!(
                            "Object input {object_id} is object-owned by {canonical_parent}; child objects are not top-level inputs in the closed-ownership model"
                        );
                    }
                }
            }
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
            // Host-created coins (e.g. fee coins) may carry a zeroed UID
            // prefix in stored data — the same shape the apply-side
            // supply validation accepts for fee coins. Accept it by
            // rebuilding the element from the declared UID plus the
            // authoritative stored balance instead of trusting either
            // prefix blindly.
            let stored_uid_is_zero = stored.data[..MOVE_UID_BYTES].iter().all(|byte| *byte == 0);
            ensure!(
                stored.data[..MOVE_UID_BYTES] == element[..MOVE_UID_BYTES] || stored_uid_is_zero,
                "Declared coin input {object_id} UID does not match its stored data"
            );

            used_inputs.insert(binding_index);
            deterministic_reads.insert(crate::common::keys::object_latest_key(&canonical_id));
            deterministic_reads
                .insert(crate::common::keys::object_versioned_key(&canonical_id, stored.version));
            // vector<Coin<T>> is passed by value: an owned coin element is
            // consumed exactly like a by-value scalar argument, so a later
            // use or a stash must not leave it as a live top-level object.
            // Shared/immutable elements stay read-only.
            if matches!(stored.owner_kind, ObjectOwnerKind::AddressOwner(_)) {
                consumed_objects.insert(canonical_id.clone());
            }
            if stored_uid_is_zero && stored.data[..MOVE_UID_BYTES] != element[..MOVE_UID_BYTES] {
                bound.extend_from_slice(&element[..MOVE_UID_BYTES]);
                bound.extend_from_slice(&stored.data[MOVE_UID_BYTES..]);
            } else {
                bound.extend_from_slice(&stored.data);
            }
        }

        Ok(bound)
    }
}

#[cfg(test)]
mod coin_vector_binding_owner_regression_tests {
    use super::*;
    use crate::storage::object_storage::StoredObject;
    use crate::test_support::{coin_data, coin_object_input, store_coin};
    use std::collections::{BTreeSet, HashSet};

    #[test]
    fn return_materialization_rejects_compound_address_value() {
        let tag: TypeTag = "0x2::coin::Coin<0x2::kanari::KANARI>".parse().unwrap();
        let bytes = vec![0u8; MOVE_UID_BYTES + 8];
        assert!(!return_can_materialize_object(false, Some(&tag), &bytes));
    }

    #[test]
    fn return_materialization_rejects_scalar_address_even_with_object_bytes() {
        let tag: TypeTag = "0x2::coin::Coin<0x2::kanari::KANARI>".parse().unwrap();
        let bytes = vec![0u8; MOVE_UID_BYTES + 8];
        assert!(!return_can_materialize_object(false, Some(&tag), &bytes));
    }

    #[test]
    fn return_materialization_rejects_missing_type_tag() {
        let bytes = vec![0u8; MOVE_UID_BYTES + 8];
        assert!(!return_can_materialize_object(true, None, &bytes));
    }

    #[test]
    fn return_materialization_accepts_resolved_key_object() {
        let tag: TypeTag = "0x2::coin::Coin<0x2::kanari::KANARI>".parse().unwrap();
        let bytes = vec![0u8; MOVE_UID_BYTES + 8];
        assert!(return_can_materialize_object(true, Some(&tag), &bytes));
    }

    #[test]
    fn return_materialization_rejects_truncated_uid_bytes() {
        let tag: TypeTag = "0x2::coin::Coin<0x2::kanari::KANARI>".parse().unwrap();
        let bytes = vec![0u8; MOVE_UID_BYTES - 1];
        assert!(!return_can_materialize_object(true, Some(&tag), &bytes));
    }

    #[test]
    fn coin_vector_binding_rejects_shared_and_immutable_owner_kinds() -> Result<()> {
        let runtime = MoveRuntime::new_with_kanari_natives_in_memory()?;
        let sender = kanari_types::address::Address::dev_account_address();
        let shared_id = "0xc5fd69ee1ac3b3e43b0348b5c59202059404f529a23d4c054d56841193fdb45a";
        let immutable_id = "0xd5fd69ee1ac3b3e43b0348b5c59202059404f529a23d4c054d56841193fdb45a";

        runtime.seed_stored_object(StoredObject {
            id: shared_id.to_string(),
            owner: AccountAddress::ZERO,
            owner_kind: ObjectOwnerKind::Shared { initial_shared_version: 1 },
            type_name: format!("0x2::coin::Coin<{}>", kanari_types::gas_coin::GAS_COIN),
            data: coin_data(shared_id, 11)?,
            version: 1,
        })?;
        runtime.seed_stored_object(StoredObject {
            id: immutable_id.to_string(),
            owner: AccountAddress::ZERO,
            owner_kind: ObjectOwnerKind::Immutable,
            type_name: format!("0x2::coin::Coin<{}>", kanari_types::gas_coin::GAS_COIN),
            data: coin_data(immutable_id, 22)?,
            version: 1,
        })?;

        let object_inputs =
            vec![coin_object_input(shared_id, sender), coin_object_input(immutable_id, sender)];
        let mut raw_arg = vec![2u8];
        raw_arg.extend(coin_data(shared_id, 1)?);
        raw_arg.extend(coin_data(immutable_id, 2)?);
        let expected_type: TypeTag =
            format!("0x2::coin::Coin<{}>", kanari_types::gas_coin::GAS_COIN).parse()?;
        let mut used_inputs = HashSet::new();
        let mut deterministic_reads = BTreeSet::new();
        let mut consumed_objects = BTreeSet::new();

        // Vector elements are handed to Move by value; shared and immutable
        // objects may only be passed by reference.
        let error = runtime
            .bind_coin_vector_arg(
                &expected_type,
                &raw_arg,
                &object_inputs,
                &mut used_inputs,
                Some(sender),
                None,
                &mut deterministic_reads,
                &mut consumed_objects,
            )
            .expect_err("shared/immutable coins must not be passed by value");
        assert!(format!("{error:#}").contains("shared/immutable"), "unexpected error: {error:#}");
        Ok(())
    }

    #[test]
    fn option_wrapped_coin_argument_is_rejected_before_execution() -> Result<()> {
        // `Option<Coin<T>>` is a non-key wrapper around a key object. The
        // binding code does not rewrite it, so without the fail-closed check
        // the caller-supplied Coin bytes (forged UID included) would reach
        // `option::destroy_some` and could be transferred as a real object.
        let runtime = MoveRuntime::new_with_kanari_natives_in_memory()?;
        let sender = kanari_types::address::Address::dev_account_address();
        let option_module_id = ModuleId::new(
            AccountAddress::from_hex_literal("0x1")?,
            move_core_types::identifier::Identifier::new("option")?,
        );
        let coin_type: TypeTag =
            format!("0x2::coin::Coin<{}>", kanari_types::gas_coin::GAS_COIN).parse()?;
        let forged_id = "0xf5fd69ee1ac3b3e43b0348b5c59202059404f529a23d4c054d56841193fdb45a";
        // BCS for `Option<Coin<T>>::Some`: vector length 1 + the coin bytes.
        let mut arg = vec![1u8];
        arg.extend(coin_data(forged_id, 999)?);

        let err = runtime
            .execute_function_with_object_context_returns(
                &option_module_id,
                "destroy_some",
                vec![coin_type],
                vec![arg],
                EntryFunctionObjectContext {
                    epoch: 0,
                    object_inputs: vec![],
                    sender: Some(sender),
                    gas_info: None,
                    timestamp: None,
                    tx_hash: Some(vec![7; 32]),
                    persist_runtime_state: false,
                    state_view: None,
                    ids_created: 0,
                },
            )
            .expect_err("Option<Coin<T>> must be rejected");
        assert!(
            format!("{err:?}").contains("Unsupported object parameter"),
            "expected nested-object rejection, got {err:?}"
        );
        Ok(())
    }

    #[test]
    fn coin_vector_binding_allows_senderless_context() -> Result<()> {
        let runtime = MoveRuntime::new_with_kanari_natives_in_memory()?;
        let owner = kanari_types::address::Address::dev_account_address();
        let coin_id = "0xe5fd69ee1ac3b3e43b0348b5c59202059404f529a23d4c054d56841193fdb45a";
        store_coin(&runtime, coin_id, 77, owner)?;

        let object_inputs = vec![coin_object_input(coin_id, owner)];
        let mut raw_arg = vec![1u8];
        raw_arg.extend(coin_data(coin_id, 1)?);
        let expected_type: TypeTag =
            format!("0x2::coin::Coin<{}>", kanari_types::gas_coin::GAS_COIN).parse()?;
        let mut used_inputs = HashSet::new();
        let mut deterministic_reads = BTreeSet::new();
        let mut consumed_objects = BTreeSet::new();

        let bound = runtime.bind_coin_vector_arg(
            &expected_type,
            &raw_arg,
            &object_inputs,
            &mut used_inputs,
            None,
            None,
            &mut deterministic_reads,
            &mut consumed_objects,
        )?;

        let mut expected = vec![1u8];
        expected.extend(coin_data(coin_id, 77)?);
        assert_eq!(bound, expected);
        assert_eq!(used_inputs, HashSet::from([0usize]));
        Ok(())
    }
}
