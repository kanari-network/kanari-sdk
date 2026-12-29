// Copyright (c) KanariNetwork, Inc.
// SPDX-License-Identifier: Apache-2.0

//! Consensus-critical asset transfer policy gates.
//!
//! These gates intentionally live outside the entry execution pipeline so
//! reviewers can audit all deny/pause enforcement in one place. Call sites
//! remain in entry.rs: before parameter binding and before persistence.

use super::{
    AccountAddress, Arc, ChangeSet, DeletedObjectsExt, DynamicFieldsExt, EventsExt, IdentStr,
    KanariMoveResolver, ModuleId, MoveRuntime, MoveVM, Mutex, NativeContextExtensions,
    PolicyObjectSnapshot, Result, RuntimeType, Session, TransferredObject, TransferredObjectsExt,
};
use anyhow::Context;
use kanari_types::{coin::CoinModule, krc_721::Krc721Module};
use std::collections::BTreeSet;

/// Gas budget for one framework deny-policy read inside a consensus gate.
/// The read is protocol-mandated overhead, so it is bounded here instead of
/// being debited from the transaction meter (whose 100k protocol maximum
/// cannot cover a populated deny list).
/// Gas limit for internal executions whose caller supplied none
/// (publish/init/view paths).
pub const DEFAULT_EXECUTION_GAS_LIMIT: u64 = 1_000_000;
/// Gas budget for one framework deny-policy read inside a consensus gate.
pub const DENY_POLICY_GAS_BUDGET: u64 = DEFAULT_EXECUTION_GAS_LIMIT;
/// Upper bounds accepted by transaction admission.
pub const MAX_GAS_LIMIT: u64 = 10_000_000_000;
pub const MAX_GAS_PRICE: u64 = 10_000_000_000;
/// Maximum serialized Move module size accepted by the runtime.
pub const MAX_MODULE_BYTES: usize = 1_000_000;

impl MoveRuntime {
    // Create a new Move session with the given resolver and a set of extensions
    pub(crate) fn create_session_with_resolver<'r>(
        &'r self,
        vm_guard: &'r std::sync::RwLockReadGuard<'r, MoveVM>,
        resolver: KanariMoveResolver,
        state_view: Option<crate::StateViewRef>,
        dynamic_field_read_trace: Option<Arc<Mutex<BTreeSet<Vec<u8>>>>>,
    ) -> Session<'r, 'r, KanariMoveResolver> {
        // Register the core extensions used by object, event, and dynamic-field natives.
        let mut extensions = NativeContextExtensions::default();
        extensions.add(DynamicFieldsExt::default());
        extensions.add(
            self.dynamic_field_storage_ext(state_view.clone(), dynamic_field_read_trace.clone()),
        );
        extensions.add(EventsExt::default());
        extensions.add(DeletedObjectsExt::default());
        extensions.add(TransferredObjectsExt::default());

        // Type-convention and dynamic-object-field metadata registries.
        extensions
            .add(self.claim_witness_ext(state_view.clone(), dynamic_field_read_trace.clone()));
        extensions.add(self.child_index_ext(state_view, dynamic_field_read_trace));

        vm_guard.new_session_with_extensions(resolver, extensions)
    }

    /// Tracing session for deny-list output-policy reads: resolver and
    /// native extensions share the caller's read trace and state view so
    /// every dynamic-field read lands in the same changeset manifest.
    fn deny_policy_session<'r>(
        &'r self,
        vm_guard: &'r std::sync::RwLockReadGuard<'r, MoveVM>,
        state_view: Option<crate::StateViewRef>,
        read_trace: &Arc<Mutex<BTreeSet<Vec<u8>>>>,
    ) -> Session<'r, 'r, KanariMoveResolver> {
        let resolver = self
            .resolver
            .tracing_clone_with_overlay_and_trace(state_view.clone(), read_trace.clone());
        self.create_session_with_resolver(vm_guard, resolver, state_view, Some(read_trace.clone()))
    }

    /// Memoized deny-list flag reads. The framework reads (`paused` /
    /// `contains`) execute Move code against the snapshot; within one
    /// execution snapshot those results are immutable, so repeating the
    /// same (kind, coin type, subject) read is exact memoization, not a
    /// policy shortcut. Callers clear the cache at every snapshot boundary
    /// (batch/wave/incarnation start); the singleton digest in the key is a
    /// second line of defense if a caller forgets.
    pub fn clear_deny_policy_cache(&self) {
        let mut cache =
            self.deny_policy_cache.write().unwrap_or_else(|poisoned| poisoned.into_inner());
        cache.clear();
    }

    /// Enable/disable consulting the deny-policy memo. Only enable for a
    /// batch whose execution snapshot cannot change mid-batch; the caller
    /// must clear at batch start and disable when the batch ends.
    pub fn set_deny_policy_cache_enabled(&self, enabled: bool) {
        self.deny_policy_cache_enabled.store(enabled, std::sync::atomic::Ordering::Relaxed);
    }

    fn deny_policy_cache_active(&self) -> bool {
        self.deny_policy_cache_enabled.load(std::sync::atomic::Ordering::Relaxed)
    }

    fn deny_policy_cached(
        &self,
        kind: u8,
        coin_type: &str,
        subject: &[u8],
        singleton_digest: [u8; 32],
    ) -> Option<bool> {
        if !self.deny_policy_cache_active() {
            return None;
        }
        let cache = self.deny_policy_cache.read().unwrap_or_else(|poisoned| poisoned.into_inner());
        cache.get(&(kind, coin_type.to_string(), subject.to_vec(), singleton_digest)).copied()
    }

    fn deny_policy_store(
        &self,
        kind: u8,
        coin_type: &str,
        subject: &[u8],
        singleton_digest: [u8; 32],
        value: bool,
    ) {
        if !self.deny_policy_cache_active() {
            return;
        }
        const DENY_POLICY_CACHE_MAX: usize = 65_536;
        let mut cache =
            self.deny_policy_cache.write().unwrap_or_else(|poisoned| poisoned.into_inner());
        if cache.len() >= DENY_POLICY_CACHE_MAX {
            cache.clear();
        }
        cache.insert((kind, coin_type.to_string(), subject.to_vec(), singleton_digest), value);
    }

    /// Enforce the regulated-coin and KRC-721 input policies for objects that
    /// did not go through the VM entry path (PTB native commands).
    pub fn enforce_input_policy_for_objects(
        &self,
        sender: AccountAddress,
        objects: &[(String, Vec<u8>)],
        state_view: Option<crate::StateViewRef>,
    ) -> Result<()> {
        let vm_guard = self.read_vm();
        let trace = Arc::new(Mutex::new(BTreeSet::new()));
        let mut session = self.deny_policy_session(&vm_guard, state_view.clone(), &trace);
        let snapshots: Vec<PolicyObjectSnapshot> = objects
            .iter()
            .map(|(type_name, data)| PolicyObjectSnapshot {
                type_name: type_name.clone(),
                data: data.clone(),
            })
            .collect();
        let singleton = self
            .get_object_for_execution(&Self::deny_list_singleton_full_id()?, state_view.as_ref())?
            .map(|object| PolicyObjectSnapshot { type_name: object.type_name, data: object.data });
        self.enforce_coin_input_policy(
            &mut session,
            Some(sender),
            &snapshots,
            &[],
            singleton.as_ref(),
        )?;
        self.enforce_krc721_input_policy(
            &mut session,
            Some(sender),
            &snapshots,
            &[],
            singleton.as_ref(),
        )
    }

    /// Enforce the regulated-coin output policy on a finished PTB changeset.
    pub fn enforce_output_policy_for_changeset(
        &self,
        cs: &ChangeSet,
        state_view: Option<crate::StateViewRef>,
    ) -> Result<()> {
        let vm_guard = self.read_vm();
        let trace = Arc::new(Mutex::new(BTreeSet::new()));
        self.enforce_coin_output_policy(&vm_guard, cs, &[], state_view.clone(), &trace)?;
        self.enforce_krc721_output_policy(&vm_guard, cs, &[], state_view, &trace)
    }

    /// Output-policy candidate: a coin-type object landing at a non-zero
    /// address owner.
    pub(crate) fn coin_recipient_candidate(
        object_type: &str,
        owner: AccountAddress,
    ) -> Option<(String, AccountAddress)> {
        if owner == AccountAddress::ZERO {
            return None;
        }
        let inner = CoinModule::inner_type(object_type)?;
        Some((inner, owner))
    }

    /// Collect every `Coin<T>`/`Balance<T>` token type embedded anywhere in a
    /// canonical object payload. The annotated layout carries struct type
    /// names, so this is a type-accurate walk (not a byte-pattern guess) and
    /// catches coins inside holder structs and dynamic-field values.
    fn collect_embedded_token_types(
        session: &move_vm_runtime::session::Session<crate::storage::resolver::KanariMoveResolver>,
        snapshot: &PolicyObjectSnapshot,
        out: &mut Vec<String>,
    ) -> Result<()> {
        use move_core_types::annotated_value::MoveValue as AnnotatedValue;
        use move_core_types::language_storage::StructTag;
        use std::str::FromStr;

        let tag = StructTag::from_str(&snapshot.type_name)
            .with_context(|| format!("Malformed object type {}", snapshot.type_name))?;
        let type_tag = move_core_types::language_storage::TypeTag::Struct(Box::new(tag));
        let ty = session.load_type(&type_tag).with_context(|| {
            format!("Cannot load type {} for deny-list traversal", snapshot.type_name)
        })?;
        let layout = session.type_to_fully_annotated_layout(&ty).map_err(|error| {
            anyhow::anyhow!("Cannot build layout for {}: {error:?}", snapshot.type_name)
        })?;
        let value = AnnotatedValue::simple_deserialize(&snapshot.data, &layout)
            .with_context(|| format!("Malformed object data for {}", snapshot.type_name))?;

        fn walk(value: &AnnotatedValue, out: &mut Vec<String>) {
            match value {
                AnnotatedValue::Struct(s) => {
                    if s.type_.type_params.len() == 1
                        && s.type_.address
                            == kanari_types::address::Address::kanari_system_account_address()
                        && ((s.type_.module.as_str() == "coin" && s.type_.name.as_str() == "Coin")
                            || (s.type_.module.as_str() == "balance"
                                && s.type_.name.as_str() == "Balance"))
                    {
                        out.push(s.type_.type_params[0].to_string());
                    }
                    for (_, field) in &s.fields {
                        walk(field, out);
                    }
                }
                AnnotatedValue::Vector(elements) => {
                    for element in elements {
                        walk(element, out);
                    }
                }
                _ => {}
            }
        }
        walk(&value, out);
        Ok(())
    }

    /// Execute a framework deny-list predicate read and decode its `bool`
    /// result. Shared by the coin and KRC-721 policy gates: both are
    /// framework functions returning a single `bool`, differing only in
    /// module, type arguments, and log label.
    ///
    /// A read that cannot be performed (unloadable or failing function) is
    /// logged and yields `Ok(None)`; the caller decides how to fail closed.
    /// Real state errors surface from the main execution path itself.
    fn read_framework_bool_flag(
        session: &mut move_vm_runtime::session::Session<
            crate::storage::resolver::KanariMoveResolver,
        >,
        module_id: &ModuleId,
        function_name: &str,
        ty_args: Vec<RuntimeType>,
        args: Vec<Vec<u8>>,
        gas: &mut crate::kanari_gas_meter::KanariGasMeter,
        label: &str,
    ) -> Result<Option<bool>> {
        let ident = IdentStr::new(function_name)?;
        match session.execute_function_bypass_visibility(module_id, ident, ty_args, args, gas) {
            Ok(values) => Ok(Some(
                values
                    .return_values
                    .first()
                    .is_some_and(|(bytes, _)| !bytes.is_empty() && bytes[0] != 0),
            )),
            Err(error) => {
                log::warn!(
                    "[RUNTIME] deny policy read {function_name} failed for {label}: {error:?}"
                );
                Ok(None)
            }
        }
    }

    /// Read a generic coin `deny_list_*` predicate (coin type argument).
    fn read_deny_list_flag(
        session: &mut move_vm_runtime::session::Session<
            crate::storage::resolver::KanariMoveResolver,
        >,
        coin_module: &ModuleId,
        function_name: &str,
        coin_type: RuntimeType,
        args: Vec<Vec<u8>>,
        gas: &mut crate::kanari_gas_meter::KanariGasMeter,
        coin_type_name: &str,
    ) -> Result<Option<bool>> {
        Self::read_framework_bool_flag(
            session,
            coin_module,
            function_name,
            vec![coin_type],
            args,
            gas,
            coin_type_name,
        )
    }

    /// Read a non-generic KRC-721 deny-list predicate.
    fn read_krc721_deny_flag(
        session: &mut move_vm_runtime::session::Session<
            crate::storage::resolver::KanariMoveResolver,
        >,
        function_name: &str,
        args: Vec<Vec<u8>>,
        gas: &mut crate::kanari_gas_meter::KanariGasMeter,
        collection: AccountAddress,
    ) -> Result<Option<bool>> {
        Self::read_framework_bool_flag(
            session,
            &Krc721Module::module_id(),
            function_name,
            vec![],
            args,
            gas,
            &format!("KRC-721 collection {}", collection.to_hex_literal()),
        )
    }

    /// Return the collection carried by a canonical KRC-721 object, or a
    /// fail-closed error when an object claiming that type has invalid BCS.
    fn krc721_collection_candidate(
        object_type: &str,
        data: &[u8],
    ) -> Result<Option<AccountAddress>> {
        if !Krc721Module::is_nft_object_type(object_type) {
            return Ok(None);
        }
        Krc721Module::collection_from_nft_bcs(data).map(Some).ok_or_else(|| {
            anyhow::anyhow!(
                "KRC-721 policy: malformed canonical NFT data; refusing to bypass collection deny policy"
            )
        })
    }

    /// Consensus gate for KRC-721 inputs.
    ///
    /// KRC-721 NFTs intentionally retain `store`, allowing wallet and
    /// marketplace composition.  That also means Move's public-transfer
    /// native is callable without the KRC wrapper.  This gate examines every
    /// declared and raw object reference before the entry is bound and rejects
    /// a denied sender or a paused collection irrespective of the called Move
    /// function.  Missing/corrupt policy state rejects the transaction.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn enforce_krc721_input_policy(
        &self,
        session: &mut move_vm_runtime::session::Session<
            crate::storage::resolver::KanariMoveResolver,
        >,
        sender: Option<AccountAddress>,
        input_snapshots: &[PolicyObjectSnapshot],
        arg_snapshots: &[PolicyObjectSnapshot],
        singleton_snapshot: Option<&PolicyObjectSnapshot>,
    ) -> Result<()> {
        let mut policy_gas = crate::kanari_gas_meter::KanariGasMeter::new(DENY_POLICY_GAS_BUDGET);
        let Some(sender) = sender else {
            return Ok(());
        };

        let mut collections = Vec::new();
        for snapshot in input_snapshots.iter().chain(arg_snapshots.iter()) {
            if let Some(collection) =
                Self::krc721_collection_candidate(&snapshot.type_name, &snapshot.data)?
            {
                collections.push(collection);
            }
        }
        collections.sort();
        collections.dedup();
        if collections.is_empty() {
            return Ok(());
        }

        let Some(singleton) = singleton_snapshot else {
            anyhow::bail!(
                "KRC-721 policy: shared deny-list singleton {} is missing; refusing NFT movement",
                Self::deny_list_singleton_full_id()?,
            );
        };
        let sender_bytes = bcs::to_bytes(&sender)?;
        for collection in collections {
            let collection_bytes = bcs::to_bytes(&collection)?;
            let paused = Self::read_krc721_deny_flag(
                session,
                Krc721Module::function_names().is_paused,
                vec![singleton.data.clone(), collection_bytes.clone()],
                &mut policy_gas,
                collection,
            )?.ok_or_else(|| anyhow::anyhow!(
                "KRC-721 policy: pause state for collection {} could not be read; refusing transaction (fail-closed)",
                collection.to_hex_literal(),
            ))?;
            if paused {
                anyhow::bail!(
                    "transaction sender {} is blocked: KRC-721 collection {} is globally paused (deny-list policy)",
                    sender.to_hex_literal(),
                    collection.to_hex_literal(),
                );
            }
            let denied = Self::read_krc721_deny_flag(
                session,
                Krc721Module::function_names().is_denied,
                vec![singleton.data.clone(), collection_bytes, sender_bytes.clone()],
                &mut policy_gas,
                collection,
            )?.ok_or_else(|| anyhow::anyhow!(
                "KRC-721 policy: sender deny state for collection {} could not be read; refusing transaction (fail-closed)",
                collection.to_hex_literal(),
            ))?;
            if denied {
                anyhow::bail!(
                    "transaction sender {} is denied for KRC-721 collection {} (deny-list policy)",
                    sender.to_hex_literal(),
                    collection.to_hex_literal(),
                );
            }
        }
        Ok(())
    }

    /// Protocol-level regulated-coin input policy.
    ///
    /// A denied sender — or a globally paused coin type — may not use
    /// `Coin<T>` objects as transaction inputs, regardless of which entry
    /// function is called. Unchecked transfer paths (`coin::split` +
    /// `public_transfer`, plain `pay::split_and_transfer`) skip the
    /// Move-level checks by design, so this host-side gate is what makes
    /// deny lists enforceable at consensus rather than advisory.
    ///
    /// Evaluated by executing the framework's own `deny_list_contains` /
    /// `deny_list_paused` reads in this session, so deny-key rendering
    /// always matches the framework (no duplicated key logic). Skipped for
    /// system/init executions and when no sender is set. Unresolvable
    /// inputs fail **closed** with an error: deny state that cannot be
    /// verified must not let a transaction through. The main execution
    /// surfaces real state errors itself.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn enforce_coin_input_policy(
        &self,
        session: &mut move_vm_runtime::session::Session<
            crate::storage::resolver::KanariMoveResolver,
        >,
        sender: Option<AccountAddress>,
        input_snapshots: &[PolicyObjectSnapshot],
        arg_snapshots: &[PolicyObjectSnapshot],
        singleton_snapshot: Option<&PolicyObjectSnapshot>,
    ) -> Result<()> {
        let mut policy_gas = crate::kanari_gas_meter::KanariGasMeter::new(DENY_POLICY_GAS_BUDGET);
        use std::str::FromStr;

        let Some(sender) = sender else {
            return Ok(());
        };

        // Candidate Coin inputs: declared object inputs plus raw 32-byte
        // args resolving to stored Coin objects (undeclared reads bind
        // through the same path, so they must be policed too).
        let mut coin_types: Vec<String> = Vec::new();
        for snapshot in input_snapshots.iter().chain(arg_snapshots.iter()) {
            if CoinModule::is_coin_object_type(&snapshot.type_name) {
                // A direct canonical Coin<T> already carries the authoritative
                // token type in its object type. Avoid a full annotated Move
                // layout deserialize on this hot path; malformed bytes are
                // still rejected by the object/runtime decoder and transfer
                // backend before the state can be committed.
                let Some(inner) = CoinModule::inner_type(&snapshot.type_name) else {
                    anyhow::bail!(
                        "deny-list policy: malformed direct coin type {}; refusing execution",
                        snapshot.type_name
                    );
                };
                coin_types.push(inner);
            } else {
                Self::collect_embedded_token_types(session, snapshot, &mut coin_types)?;
            }
        }
        coin_types.sort();
        coin_types.dedup();
        if coin_types.is_empty() {
            return Ok(());
        }

        let Some(singleton) = singleton_snapshot else {
            // Fail closed: deny state must be verifiable for any coin
            // movement. A missing singleton after genesis is corruption.
            anyhow::bail!(
                "deny-list policy: shared deny-list singleton {} is missing; \
                 refusing to execute a transaction that moves regulated coins",
                Self::deny_list_singleton_full_id()?,
            );
        };
        let coin_module = ModuleId::new(
            kanari_types::address::Address::kanari_system_account_address(),
            move_core_types::identifier::Identifier::new(CoinModule::COIN_MODULE)?,
        );
        let coin_fns = CoinModule::function_names();
        let sender_bytes = bcs::to_bytes(&sender)?;
        let singleton_digest = kanari_types::hash::blake3(&singleton.data);

        for inner in &coin_types {
            let tag = match move_core_types::language_storage::TypeTag::from_str(inner) {
                Ok(tag) => tag,
                Err(error) => {
                    anyhow::bail!(
                        "deny-list policy: unparsable coin type {inner} on transaction \
                         input ({error}); refusing to verify deny state",
                    );
                }
            };
            let ty = match session.load_type(&tag) {
                Ok(ty) => ty,
                Err(error) => {
                    anyhow::bail!(
                        "deny-list policy: coin type {inner} on transaction input \
                         cannot be loaded ({error:?}); refusing to verify deny state",
                    );
                }
            };

            // Each read fails closed: a read that cannot run rejects the
            // transaction instead of waving it through.
            let paused = match self.deny_policy_cached(0, inner, &[], singleton_digest) {
                Some(cached) => Some(cached),
                None => {
                    let read = Self::read_deny_list_flag(
                        session,
                        &coin_module,
                        coin_fns.deny_list_paused,
                        ty.clone(),
                        vec![singleton.data.clone()],
                        &mut policy_gas,
                        inner,
                    )?;
                    if let Some(value) = read {
                        self.deny_policy_store(0, inner, &[], singleton_digest, value);
                    }
                    read
                }
            };
            let Some(paused) = paused else {
                anyhow::bail!(
                    "deny-list policy: the paused state for coin type {inner} \
                     could not be read; refusing the transaction (fail-closed)",
                );
            };
            if paused {
                anyhow::bail!(
                    "transaction sender {} is blocked: regulated coin type {} is globally paused (deny-list policy)",
                    sender.to_hex_literal(),
                    inner,
                );
            }

            let denied = match self.deny_policy_cached(1, inner, &sender_bytes, singleton_digest) {
                Some(cached) => Some(cached),
                None => {
                    let read = Self::read_deny_list_flag(
                        session,
                        &coin_module,
                        coin_fns.deny_list_contains,
                        ty,
                        vec![singleton.data.clone(), sender_bytes.clone()],
                        &mut policy_gas,
                        inner,
                    )?;
                    if let Some(value) = read {
                        self.deny_policy_store(1, inner, &sender_bytes, singleton_digest, value);
                    }
                    read
                }
            };
            let Some(denied) = denied else {
                anyhow::bail!(
                    "deny-list policy: the denied state for coin type {inner} \
                     could not be read; refusing the transaction (fail-closed)",
                );
            };
            if denied {
                anyhow::bail!(
                    "transaction sender {} is denied for regulated coin {} (deny-list policy)",
                    sender.to_hex_literal(),
                    inner,
                );
            }
        }
        Ok(())
    }

    /// Protocol-level regulated-coin output policy.
    ///
    /// Companion to `enforce_coin_input_policy`: a denied recipient — or a
    /// globally paused coin type — may not end up owning a `Coin<T>` object,
    /// regardless of which entry path delivered it (plain `coin::transfer`,
    /// `pay::split_and_transfer`, split + transfer, ...). The checked Move
    /// paths reject at the call site; this host-side gate closes the
    /// unchecked ones.
    ///
    /// Runs before the first store write in the success path, scanning the
    /// already-assembled changeset (writebacks, saved/borrowed objects) plus
    /// the drained `transferred` list, whose members are persisted directly
    /// by `add_transferred_objects_to_changeset` after this check. Every
    /// candidate whose type parses as `Coin<T>` and whose final owner is an
    /// address is checked by executing the framework's own
    /// `deny_list_contains` / `deny_list_paused` reads in a fresh session,
    /// so deny-key rendering always matches the framework. Unresolvable
    /// reads fail closed with an error, mirroring the input policy.
    pub(crate) fn enforce_coin_output_policy(
        &self,
        vm_guard: &std::sync::RwLockReadGuard<'_, MoveVM>,
        cs: &ChangeSet,
        transferred: &[TransferredObject],
        state_view: Option<crate::StateViewRef>,
        read_trace: &Arc<Mutex<BTreeSet<Vec<u8>>>>,
    ) -> Result<()> {
        let mut policy_gas = crate::kanari_gas_meter::KanariGasMeter::new(DENY_POLICY_GAS_BUDGET);
        use std::str::FromStr;

        let mut targets: Vec<(String, AccountAddress)> = cs
            .created_objects
            .iter()
            .filter_map(|(_, created)| {
                Self::coin_recipient_candidate(&created.type_name, created.owner)
            })
            .collect();
        for obj in
            transferred.iter().filter(|obj| obj.should_persist && !obj.is_frozen && !obj.is_shared)
        {
            if let Some(pair) = Self::coin_recipient_candidate(&obj.object_type, obj.recipient) {
                targets.push(pair);
            }
        }
        targets.sort();
        targets.dedup();
        if targets.is_empty() {
            return Ok(());
        }

        let Some(singleton) = self
            .get_object_for_execution(&Self::deny_list_singleton_full_id()?, state_view.as_ref())?
        else {
            anyhow::bail!(
                "deny-list output policy: shared deny-list singleton {} is missing; \
                 refusing the transaction that moves regulated coins",
                Self::deny_list_singleton_full_id()?,
            );
        };
        let singleton_digest = kanari_types::hash::blake3(&singleton.data);
        let mut session = self.deny_policy_session(vm_guard, state_view, read_trace);
        let coin_module = ModuleId::new(
            kanari_types::address::Address::kanari_system_account_address(),
            move_core_types::identifier::Identifier::new(CoinModule::COIN_MODULE)?,
        );
        let coin_fns = CoinModule::function_names();

        for (inner, recipient) in targets {
            let tag = match move_core_types::language_storage::TypeTag::from_str(&inner) {
                Ok(tag) => tag,
                Err(error) => {
                    anyhow::bail!(
                        "deny-list output policy: unparsable coin type {inner} \
                         created for {} ({error}); refusing the transaction",
                        recipient.to_hex_literal(),
                    );
                }
            };
            let ty = match session.load_type(&tag) {
                Ok(ty) => ty,
                Err(error) => {
                    anyhow::bail!(
                        "deny-list output policy: coin type {inner} created for {} \
                         cannot be loaded ({error:?}); refusing the transaction",
                        recipient.to_hex_literal(),
                    );
                }
            };

            let recipient_bytes = bcs::to_bytes(&recipient)?;
            let paused = match self.deny_policy_cached(0, &inner, &[], singleton_digest) {
                Some(cached) => Some(cached),
                None => {
                    let read = Self::read_deny_list_flag(
                        &mut session,
                        &coin_module,
                        coin_fns.deny_list_paused,
                        ty.clone(),
                        vec![singleton.data.clone()],
                        &mut policy_gas,
                        &inner,
                    )?;
                    if let Some(value) = read {
                        self.deny_policy_store(0, &inner, &[], singleton_digest, value);
                    }
                    read
                }
            };
            let Some(paused) = paused else {
                anyhow::bail!(
                    "deny-list output policy: the paused state for coin type {inner} \
                     could not be read; refusing the transaction (fail-closed)",
                );
            };
            if paused {
                anyhow::bail!(
                    "recipient {} cannot receive coin type {}: it is globally paused (deny-list policy)",
                    recipient.to_hex_literal(),
                    inner,
                );
            }

            let denied =
                match self.deny_policy_cached(1, &inner, &recipient_bytes, singleton_digest) {
                    Some(cached) => Some(cached),
                    None => {
                        let read = Self::read_deny_list_flag(
                            &mut session,
                            &coin_module,
                            coin_fns.deny_list_contains,
                            ty,
                            vec![singleton.data.clone(), recipient_bytes.clone()],
                            &mut policy_gas,
                            &inner,
                        )?;
                        if let Some(value) = read {
                            self.deny_policy_store(
                                1,
                                &inner,
                                &recipient_bytes,
                                singleton_digest,
                                value,
                            );
                        }
                        read
                    }
                };
            let Some(denied) = denied else {
                anyhow::bail!(
                    "deny-list output policy: the denied state for coin type {inner} \
                     could not be read; refusing the transaction (fail-closed)",
                );
            };
            if denied {
                anyhow::bail!(
                    "recipient {} is denied for regulated coin {} (deny-list policy)",
                    recipient.to_hex_literal(),
                    inner,
                );
            }
        }
        Ok(())
    }

    /// Consensus gate for KRC-721 outputs.
    ///
    /// Checks every final address owner produced by a KRC-721 transfer,
    /// including a direct `transfer::public_transfer` call.  It runs before
    /// `add_transferred_objects_to_changeset`, so a denied recipient or a
    /// collection paused during execution cannot receive the NFT and no
    /// partial state is persisted.
    pub(crate) fn enforce_krc721_output_policy(
        &self,
        vm_guard: &std::sync::RwLockReadGuard<'_, MoveVM>,
        cs: &ChangeSet,
        transferred: &[TransferredObject],
        state_view: Option<crate::StateViewRef>,
        read_trace: &Arc<Mutex<BTreeSet<Vec<u8>>>>,
    ) -> Result<()> {
        let mut policy_gas = crate::kanari_gas_meter::KanariGasMeter::new(DENY_POLICY_GAS_BUDGET);
        // Transfer-native records plus final created NFT objects. The PTB
        // native path has no `transferred` list, so scanning the changeset is
        // what makes the recipient gate apply there.
        let mut targets: Vec<(AccountAddress, AccountAddress)> = Vec::new();
        for (_, created) in &cs.created_objects {
            if created.owner == AccountAddress::ZERO {
                continue;
            }
            if let Some(collection) =
                Self::krc721_collection_candidate(&created.type_name, &created.data)?
            {
                targets.push((collection, created.owner));
            }
        }
        for object in transferred
            .iter()
            .filter(|object| object.should_persist && !object.is_frozen && !object.is_shared)
        {
            if object.recipient == AccountAddress::ZERO {
                continue;
            }
            if let Some(collection) =
                Self::krc721_collection_candidate(&object.object_type, &object.data)?
            {
                targets.push((collection, object.recipient));
            }
        }
        targets.sort();
        targets.dedup();
        if targets.is_empty() {
            return Ok(());
        }

        let Some(singleton) = self
            .get_object_for_execution(&Self::deny_list_singleton_full_id()?, state_view.as_ref())?
        else {
            anyhow::bail!(
                "KRC-721 output policy: shared deny-list singleton {} is missing; refusing NFT delivery",
                Self::deny_list_singleton_full_id()?,
            );
        };
        let mut session = self.deny_policy_session(vm_guard, state_view, read_trace);
        for (collection, recipient) in targets {
            let collection_bytes = bcs::to_bytes(&collection)?;
            let paused = Self::read_krc721_deny_flag(
                &mut session,
                Krc721Module::function_names().is_paused,
                vec![singleton.data.clone(), collection_bytes.clone()],
                &mut policy_gas,
                collection,
            )?.ok_or_else(|| anyhow::anyhow!(
                "KRC-721 output policy: pause state for collection {} could not be read; refusing transaction (fail-closed)",
                collection.to_hex_literal(),
            ))?;
            if paused {
                anyhow::bail!(
                    "recipient {} cannot receive from KRC-721 collection {}: it is globally paused (deny-list policy)",
                    recipient.to_hex_literal(),
                    collection.to_hex_literal(),
                );
            }
            let denied = Self::read_krc721_deny_flag(
                &mut session,
                Krc721Module::function_names().is_denied,
                vec![singleton.data.clone(), collection_bytes, bcs::to_bytes(&recipient)?],
                &mut policy_gas,
                collection,
            )?.ok_or_else(|| anyhow::anyhow!(
                "KRC-721 output policy: recipient deny state for collection {} could not be read; refusing transaction (fail-closed)",
                collection.to_hex_literal(),
            ))?;
            if denied {
                anyhow::bail!(
                    "recipient {} is denied for KRC-721 collection {} (deny-list policy)",
                    recipient.to_hex_literal(),
                    collection.to_hex_literal(),
                );
            }
        }
        Ok(())
    }
}
