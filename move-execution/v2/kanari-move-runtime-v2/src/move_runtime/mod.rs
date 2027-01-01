// Copyright (c) KanariNetwork, Inc.
// SPDX-License-Identifier: Apache-2.0

//! Move execution front end.
//!
//! Responsibilities, kept deliberately narrow:
//! - execute entry functions and module publish/upgrade through the Move VM;
//! - resolve modules and objects from canonical state;
//! - translate VM write-sets into [`crate::changeset::ChangeSet`] object effects;
//! - enforce object input ownership and object id canonicalization.
//!
//! Monetary authority is not duplicated here. Gas, supply and fees are read
//! from `Coin<T>` / `TreasuryCap<T>` objects after the changeset is applied.
use crate::state::default_owner_kind_for_type;
use crate::storage::resolver::KanariMoveResolver;
use anyhow::{Context, Result, ensure};
use kanari_system_natives::dynamic_field::{DynamicFieldOp, DynamicFieldsExt};
use kanari_system_natives::event::CapturedEvent;
use kanari_system_natives::event::EventsExt;
use kanari_system_natives::object::{DeletedObject, DeletedObjectsExt};
use kanari_system_natives::transfer_natives::{TransferredObject, TransferredObjectsExt};
use kanari_system_natives::types::ClaimedWitnessesExt;
use kanari_types::clock::{Clock, ClockModule};
use kanari_types::epoch_state::{EpochStateModule, EpochStateRecord};
use kanari_types::hash::blake3;

use kanari_types::error::KanariUnwrapExt;
use kanari_types::event::Event;
use kanari_types::genesis::GenesisModule;
use move_binary_format::file_format::CompiledModule;
use move_core_types::account_address::AccountAddress;
use move_core_types::identifier::{IdentStr, Identifier};
use move_core_types::language_storage::{ModuleId, StructTag, TypeTag};
use move_core_types::runtime_value::{MoveStruct, MoveTypeLayout, MoveValue};
use move_vm_runtime::move_vm::MoveVM;
use move_vm_runtime::native_extensions::NativeContextExtensions;
use move_vm_runtime::native_functions::NativeFunctionTable;
use move_vm_runtime::session::Session;
mod gas_ops;
mod helpers;
pub mod load_system_modules;
mod object_ops;
mod parsers;
use kanari_types::address::Address as KanariAddress;
use kanari_types::gas::GasOperation;
use kanari_types::object::UIDRecord;
use kanari_types::transaction::{ObjectInput, ObjectOwnerKind, ObjectRef};
use kanari_types::tx_context::TxContextModule;
mod move_runtime_extensions;
use crate::changeset::ChangeSet;
use crate::state::StateManager;
use crate::storage::move_vm_state::MoveVMState;
use crate::storage::object_storage::{ObjectStorage, ObjectStore, StoredObject};
use crate::storage::persistent_store::PersistentStore;
use move_binary_format::compatibility::Compatibility;
use move_binary_format::normalized;
use move_vm_types::loaded_data::runtime_types::Type as RuntimeType;

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex, RwLock, RwLockReadGuard, RwLockWriteGuard};

type DenyPolicyCacheKey = (u8, String, Vec<u8>, [u8; 32]);
type DenyPolicyCache = HashMap<DenyPolicyCacheKey, bool>;

mod constructors;
mod entry;
mod init;
mod object_lifecycle;
pub(crate) mod protocol;
pub(crate) use object_lifecycle::SupplyValidation;
mod publish;
mod view;

#[derive(Clone)]
pub struct MoveRuntime {
    pub(crate) vm: Arc<RwLock<MoveVM>>,
    pub(crate) all_natives: Arc<NativeFunctionTable>,
    pub(crate) resolver: KanariMoveResolver,
    pub(crate) state: MoveVMState,
    /// Lazily-created, reused commit handle for the standalone persistence
    /// boundary (`persist_runtime_state = true` outside the engine). The
    /// engine path never touches this: it owns its own `StateManager` and
    /// commits at checkpoint boundaries. Reusing one handle means the
    /// expensive startup maintenance (genesis evidence, index rebuild,
    /// retention GC, supply scan) runs at most once per runtime instead of
    /// on every transaction.
    pub(crate) standalone_state: Arc<Mutex<Option<StateManager>>>,
    pub(crate) published_modules: Arc<RwLock<HashSet<ModuleId>>>,
    pub(crate) object_storage: Arc<dyn ObjectStore>,
    // Cache parsed type tags to avoid repeated string parsing.
    pub(crate) type_tag_cache: Arc<RwLock<HashMap<String, TypeTag>>>,
    /// Batch-scoped memo for framework deny-list flag reads (paused/denied
    /// per coin type + subject). Entries are keyed by a digest of the
    /// deny-list singleton object bytes, and callers must clear the cache
    /// whenever the execution snapshot changes (batch/wave/incarnation
    /// boundaries): within one snapshot the underlying deny entries are
    /// immutable, so a hit is exact; across snapshots the cache is wiped
    /// rather than trusted. Bounded: cleared wholesale when full.
    pub(crate) deny_policy_cache: Arc<RwLock<DenyPolicyCache>>,
    /// Cache is only consulted while a caller has enabled it for one
    /// fixed-snapshot batch (see `clear_deny_policy_cache` docs in
    /// protocol.rs). Default off: speculative/wave paths whose views
    /// evolve during execution always read framework state fresh.
    pub(crate) deny_policy_cache_enabled: Arc<std::sync::atomic::AtomicBool>,
    // Serialize module publishes so compatibility checks and storage writes cannot race.
    pub(crate) module_publish_lock: Arc<Mutex<()>>,
    /// Chain timestamp (ms) this runtime was constructed at: the latest
    /// committed checkpoint's timestamp at startup, or the genesis
    /// default (0) for genesis/test runtimes. Executions carrying an
    /// explicit checkpoint timestamp derive their epoch from it (see
    /// `TxContextModule::epoch_at_timestamp_ms`); this value only stamps
    /// `TxContext`s synthesized without one (startup module loads).
    /// Immutable after construction — execution paths never mutate it.
    pub(crate) construction_timestamp_ms: u64,
    /// Stored chain epoch at construction (startup): stamped into
    /// `TxContext`s synthesized without an explicit execution epoch
    /// (startup module loads, genesis). Immutable after construction;
    /// per-transaction execution always carries its own epoch value
    /// from the chain's stored state at dispatch time.
    pub(crate) construction_epoch: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ModulePublishIntent {
    Publish,
    Upgrade,
    Bootstrap,
}

type LoadedMutableObject =
    (usize, String, AccountAddress, kanari_types::transaction::ObjectOwnerKind, String, u64);

/// Pre-state bytes captured while preloading an object for execution.
///
/// Policy gates reuse these snapshots instead of re-reading the same objects
/// from storage. The bytes come from the same state/overlay as the VM preload,
/// so deny/pause decisions stay unchanged.
#[derive(Clone, Debug)]
pub(crate) struct PolicyObjectSnapshot {
    pub type_name: String,
    pub data: Vec<u8>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ObjectParamBindingRequirement {
    param_index: usize,
    mutable: bool,
}

/// Everything a finished Move session left behind in its native extensions.
///
/// Draining these once, into a named struct, keeps every execution path
/// (publish `init`, entry call, ...) from re-deriving the same six-field tuple
/// inline and from silently drifting when a new extension is recorded.
struct SessionNativeOutputs {
    transferred: Vec<TransferredObject>,
    events: Vec<CapturedEvent>,
    deleted: Vec<DeletedObject>,
    dynamic_fields: Vec<DynamicFieldOp>,
    claimed_witnesses: std::collections::BTreeSet<String>,
}

impl SessionNativeOutputs {
    fn drain(exts: &mut NativeContextExtensions<'_>) -> Self {
        Self {
            transferred: exts.get_mut::<TransferredObjectsExt>().take_all(),
            events: exts.get_mut::<EventsExt>().take_all(),
            deleted: exts.get_mut::<DeletedObjectsExt>().take_all(),
            dynamic_fields: exts.get_mut::<DynamicFieldsExt>().take_all(),
            claimed_witnesses: exts.get_mut::<ClaimedWitnessesExt>().take_pending(),
        }
    }

    /// Resolve the full ref for a deleted object from every source already
    /// in scope at effect time, in authority order: an explicit native
    /// version, refs captured during loading, declared transaction refs
    /// recorded on the changeset, the execution state view (the same
    /// canonical record apply will load), and finally a same-transaction
    /// creation. Returns `None` only when no source knows the object, in
    /// which case callers keep the bare-ID deletion (and its coarse fences).
    fn resolve_deleted_ref(
        cs: &ChangeSet,
        object_id: &str,
        native_version: Option<u64>,
        state_view: Option<&crate::StateViewRef>,
    ) -> Option<ObjectRef> {
        let canonical_id = ChangeSet::canonicalize_object_id(object_id);
        let from_declared = |object_ref: &ObjectRef| {
            ChangeSet::canonicalize_object_id(&object_ref.object_id) == canonical_id
        };
        let known: Option<ObjectRef> = cs
            .deleted_object_ref(&canonical_id)
            .cloned()
            .or_else(|| {
                cs.input_objects
                    .iter()
                    .map(|input| &input.object_ref)
                    .chain(cs.shared_inputs.iter())
                    .chain(cs.immutable_inputs.iter())
                    .chain(cs.gas_object_refs.iter())
                    .chain(
                        cs.gas_payment
                            .as_ref()
                            .map(|payment| payment.payment_objects.iter())
                            .into_iter()
                            .flatten(),
                    )
                    .find(|object_ref| from_declared(object_ref))
                    .cloned()
            })
            .or_else(|| {
                state_view.and_then(|view| {
                    // Versioned pointer+entry only.
                    let version =
                        match view.get(&crate::common::keys::object_latest_key(&canonical_id)) {
                            Some(Some(bytes)) => bcs::from_bytes::<u64>(&bytes).ok(),
                            Some(None) => return None,
                            None => None,
                        };
                    let version = version?;
                    let bytes = match view
                        .get(&crate::common::keys::object_versioned_key(&canonical_id, version))
                    {
                        Some(Some(bytes)) => bytes,
                        _ => return None,
                    };
                    bcs::from_bytes::<StoredObject>(&bytes).ok().map(|stored| {
                        ObjectRef::new(canonical_id.clone(), stored.version, stored.digest())
                    })
                })
            })
            .or_else(|| {
                cs.created_objects
                    .iter()
                    .find(|(created_id, _)| {
                        ChangeSet::canonicalize_object_id(created_id) == canonical_id
                    })
                    .map(|(created_id, created)| created.object_ref(created_id))
            });

        match (native_version, known) {
            (Some(version), Some(mut object_ref)) => {
                object_ref.object_id = canonical_id;
                object_ref.version = version;
                Some(object_ref)
            }
            (Some(version), None) => Some(ObjectRef::new(canonical_id, version, String::new())),
            (None, known) => known,
        }
    }

    /// Record events, deletions and dynamic-field ops into the changeset.
    ///
    /// Deletions are enriched with the full object ref observed before
    /// deletion whenever a source in scope knows it (see
    /// [`Self::resolve_deleted_ref`]); unresolved deletions keep the bare-ID
    /// form and its conservative access fences.
    fn apply_simple_effects(
        cs: &mut ChangeSet,
        events: Vec<CapturedEvent>,
        deleted: Vec<DeletedObject>,
        dynamic_fields: Vec<DynamicFieldOp>,
        state_view: Option<&crate::StateViewRef>,
    ) {
        for ev in events {
            cs.add_event(Event {
                key: ev.key,
                sequence_number: ev.sequence_number,
                type_tag: ev.type_tag,
                event_data: ev.event_data,
            });
        }
        // Resolve every deletion before mutating `cs`, so resolution reads
        // the pre-deletion changeset/view state.
        let resolved_deleted: Vec<Option<ObjectRef>> = deleted
            .iter()
            .map(|deleted| {
                Self::resolve_deleted_ref(cs, &deleted.object_id, deleted.version, state_view)
            })
            .collect();
        for (deleted, resolved) in deleted.into_iter().zip(resolved_deleted) {
            match resolved {
                Some(object_ref) => cs.add_deleted_object_ref(object_ref),
                None => cs.add_deleted_object(deleted.object_id),
            }
        }
        for op in dynamic_fields {
            match op {
                DynamicFieldOp::Add {
                    object_id,
                    name_bytes,
                    name_type,
                    value_type,
                    value_bytes,
                } => {
                    if crate::dynamic_object::is_dynamic_object_field_name_type(&name_type)
                        && let Ok((child_id, child)) =
                            crate::dynamic_object::child_object_for_dof_add(
                                &object_id,
                                &name_type,
                                &name_bytes,
                                &value_type,
                                &value_bytes,
                            )
                    {
                        cs.created_objects.retain(|(id, _)| id != &child_id);
                        cs.created_objects.push((child_id.clone(), child));
                        cs.deleted_objects.retain(|d| d != &child_id);
                        cs.deleted_object_refs
                            .retain(|object_ref| object_ref.object_id != child_id);
                    }
                    let field_object_version = crate::common::ids::canonical_object_id(&object_id)
                        .and_then(|parent| {
                            let field_id =
                                kanari_system_natives::dynamic_field::dynamic_field_object_id(
                                    &parent,
                                    &name_type,
                                    &name_bytes,
                                );
                            cs.created_objects
                                .iter()
                                .find(|(id, _)| {
                                    crate::common::ids::canonical_object_id(id).as_deref()
                                        == Some(field_id.as_str())
                                })
                                .map(|(_, obj)| obj.initial_version())
                                .or_else(|| {
                                    cs.previous_object_refs.get(&field_id).map(|r| r.version)
                                })
                                .or_else(|| {
                                    state_view.as_ref().and_then(|view| {
                                        match view
                                            .get(&crate::common::keys::object_latest_key(&field_id))
                                        {
                                            Some(Some(bytes)) => {
                                                bcs::from_bytes::<u64>(&bytes).ok()
                                            }
                                            _ => None,
                                        }
                                    })
                                })
                        });
                    cs.added_dynamic_fields.push(crate::changeset::DynamicFieldWrite {
                        parent_id: object_id,
                        name_bytes,
                        name_type,
                        value_type,
                        value_bytes,
                        field_object_version,
                    });
                }
                DynamicFieldOp::Remove {
                    object_id,
                    name_bytes,
                    name_type,
                    value_bytes,
                    value_type,
                } => {
                    // For dynamic object fields, proactively mark the child object
                    // deleted in this changeset so speculative MV views don't keep
                    // an orphaned child owned by a removed field.
                    if crate::dynamic_object::is_dynamic_object_field_name_type(&name_type)
                        && let Some(value_bytes_ref) = value_bytes.as_ref()
                        && let Some(child_id) =
                            crate::dynamic_object::child_object_id_from_value_bytes(value_bytes_ref)
                    {
                        // If the returned child was transferred (or otherwise
                        // rewritten) in this same transaction it must survive,
                        // not be reported as deleted.
                        let transferred = cs.created_objects.iter().any(|(id, _)| {
                            crate::common::ids::canonical_object_id(id)
                                .map(|canonical| canonical == child_id)
                                .unwrap_or(false)
                        });
                        if !transferred {
                            match Self::resolve_deleted_ref(cs, &child_id, None, state_view) {
                                Some(object_ref) => cs.add_deleted_object_ref(object_ref),
                                None => cs.add_deleted_object(child_id),
                            }
                        }
                    }
                    let field_object_version = crate::common::ids::canonical_object_id(&object_id)
                        .and_then(|parent| {
                            let field_id =
                                kanari_system_natives::dynamic_field::dynamic_field_object_id(
                                    &parent,
                                    &name_type,
                                    &name_bytes,
                                );
                            Self::resolve_deleted_ref(cs, &field_id, None, state_view)
                                .map(|object_ref| object_ref.version)
                        });
                    cs.removed_dynamic_fields.push(crate::changeset::DynamicFieldRemoval {
                        parent_id: object_id,
                        name_bytes,
                        name_type,
                        value_type,
                        value_bytes,
                        field_object_version,
                    });
                }
            }
        }
    }
}

/// Reads type tags and abilities for a loaded function's parameters.
///
/// Entry-function execution and view calls both need the same three questions
/// per parameter ("what is its type tag?", "is it a `key` struct?", "does it bind
/// a declared object input?"). Bundling them behind one value keeps those
/// answers defined once instead of re-derived as closures at every call site.
struct ParamProbe<'s, 'r, 'l> {
    session: &'s Session<'r, 'l, KanariMoveResolver>,
    type_args: &'s [RuntimeType],
}

impl<'s, 'r, 'l> ParamProbe<'s, 'r, 'l> {
    const fn new(
        session: &'s Session<'r, 'l, KanariMoveResolver>,
        type_args: &'s [RuntimeType],
    ) -> Self {
        Self { session, type_args }
    }

    /// Resolve generic parameters in a loaded function signature using the
    /// concrete type arguments passed to the function.
    fn concrete_type_for_param(&self, param_type: &RuntimeType) -> Option<RuntimeType> {
        param_type.subst(self.type_args).ok()
    }

    /// Type tag for a parameter, unwrapping a reference layer when the reference
    /// itself carries no tag.
    fn type_tag_for_param(&self, param_type: &RuntimeType) -> Option<TypeTag> {
        let concrete_type = self.concrete_type_for_param(param_type)?;
        self.session.get_type_tag(&concrete_type).ok().or_else(|| match &concrete_type {
            RuntimeType::Reference(inner) | RuntimeType::MutableReference(inner) => {
                self.session.get_type_tag(inner).ok()
            }
            _ => None,
        })
    }

    /// True when the parameter type carries the `key` ability.
    fn is_key_struct_param(&self, param_type: &RuntimeType) -> bool {
        let Some(concrete_type) = self.concrete_type_for_param(param_type) else {
            return false;
        };
        match self.session.get_type_abilities(&concrete_type) {
            Ok(abilities) => abilities.has_key(),
            // Fail closed: if abilities cannot be resolved, treat the value as
            // a key object so it must bind to a declared input instead of
            // reaching Move as caller-supplied BCS.
            Err(_) => true,
        }
    }

    /// Declared-object binding requirements for a function signature, in
    /// parameter order. `TxContext` is supplied by the runtime, never bound.
    fn binding_requirements(
        &self,
        parameters: &[RuntimeType],
    ) -> Vec<ObjectParamBindingRequirement> {
        parameters
            .iter()
            .enumerate()
            .filter_map(|(param_index, param_type)| {
                let mutable = MoveRuntime::object_param_mutability(param_type, |t| {
                    self.is_key_struct_param(t)
                })?;
                if self.is_tx_context_param(param_type) {
                    return None;
                }
                Some(ObjectParamBindingRequirement { param_index, mutable })
            })
            .collect()
    }

    fn is_tx_context_param(&self, param_type: &RuntimeType) -> bool {
        matches!(
            self.type_tag_for_param(param_type),
            Some(TypeTag::Struct(struct_tag)) if MoveRuntime::is_tx_context_struct(&struct_tag)
        )
    }
}

#[derive(Clone)]
pub struct EntryFunctionObjectContext {
    pub object_inputs: Vec<ObjectInput>,
    pub sender: Option<AccountAddress>,
    pub gas_info: Option<(u64, u64)>,
    pub timestamp: Option<u64>,
    pub tx_hash: Option<Vec<u8>>,
    pub persist_runtime_state: bool,
    pub state_view: Option<crate::StateViewRef>,
    /// Starting `ids_created` counter for `tx_context::fresh_object_address`.
    /// Programmable transactions thread the cumulative count across commands
    /// so derived object ids stay unique within the transaction.
    pub ids_created: u64,
    /// Stored chain epoch for every `TxContext` synthesized during this
    /// execution (the value dispatch read from chain state). Pure
    /// per-call value: the runtime holds no mutable epoch state.
    pub epoch: u64,
}

#[derive(Clone)]
struct ExecutionOptions {
    sender: Option<AccountAddress>,
    gas_info: Option<(u64, u64)>,
    timestamp: Option<u64>,
    tx_hash: Option<Vec<u8>>,
    object_inputs: Vec<ObjectInput>,
    persist_runtime_state: bool,
    bypass_entry_check: bool,
    enforce_callable_surface: bool,
    state_view: Option<crate::StateViewRef>,
    ids_created: u64,
    epoch: u64,
}

impl ExecutionOptions {
    const fn new(
        sender: Option<AccountAddress>,
        gas_info: Option<(u64, u64)>,
        timestamp: Option<u64>,
        tx_hash: Option<Vec<u8>>,
    ) -> Self {
        Self {
            sender,
            gas_info,
            timestamp,
            tx_hash,
            object_inputs: Vec::new(),
            persist_runtime_state: true,
            bypass_entry_check: false,
            enforce_callable_surface: false,
            state_view: None,
            ids_created: 0,
            epoch: TxContextModule::DEFAULT_EPOCH,
        }
    }

    fn with_object_inputs(mut self, object_inputs: Vec<ObjectInput>) -> Self {
        self.object_inputs = object_inputs;
        self
    }

    const fn with_persistence(mut self, persist_runtime_state: bool) -> Self {
        self.persist_runtime_state = persist_runtime_state;
        self
    }

    fn with_state_view(mut self, state_view: Option<crate::StateViewRef>) -> Self {
        self.state_view = state_view;
        self
    }

    fn with_ids_created(mut self, ids_created: u64) -> Self {
        self.ids_created = ids_created;
        self
    }

    const fn with_epoch(mut self, epoch: u64) -> Self {
        self.epoch = epoch;
        self
    }

    const fn bypass_entry_check(mut self) -> Self {
        self.bypass_entry_check = true;
        self
    }

    const fn enforce_callable_surface(mut self) -> Self {
        self.enforce_callable_surface = true;
        self
    }
}

impl MoveRuntime {
    fn is_tx_context_struct(struct_tag: &StructTag) -> bool {
        let sys_addr = KanariAddress::kanari_system_account_address();
        struct_tag.address == sys_addr
            && struct_tag.module.as_str() == TxContextModule::TX_CONTEXT_MODULE
            && struct_tag.name.as_str() == TxContextModule::TX_CONTEXT_STRUCT
    }

    fn object_param_mutability<F>(param_type: &RuntimeType, is_key_struct: F) -> Option<bool>
    where
        F: Fn(&RuntimeType) -> bool,
    {
        match param_type {
            // Generic object types such as Coin<T> can lose their key-ability
            // information while resolving a published package's dependency
            // graph. Concrete object types can lose it as well. Entry
            // references to structs (except TxContext) are object inputs.
            RuntimeType::Reference(inner)
                if is_key_struct(inner)
                    || matches!(
                        &**inner,
                        RuntimeType::Struct(_) | RuntimeType::StructInstantiation(_)
                    ) =>
            {
                Some(false)
            }
            RuntimeType::MutableReference(inner)
                if is_key_struct(inner)
                    || matches!(
                        &**inner,
                        RuntimeType::Struct(_) | RuntimeType::StructInstantiation(_)
                    ) =>
            {
                Some(true)
            }
            RuntimeType::Struct(_) | RuntimeType::StructInstantiation(_)
                if is_key_struct(param_type) =>
            {
                Some(true)
            }
            // A generic `T: key` parameter can represent an owned object by
            // value (for example `transfer<T>(obj: T, ...)`). Its runtime
            // type remains a type parameter, so preserve the key constraint
            // when identifying declared object inputs.
            RuntimeType::TyParam(_) if is_key_struct(param_type) => Some(true),
            _ => None,
        }
    }

    fn object_digest(stored: &StoredObject) -> String {
        stored.digest()
    }

    fn load_object_by_ref_checked(&self, object_ref: &ObjectRef) -> Result<StoredObject> {
        // Layered read (object cache -> persistent store -> canonical state),
        // not the object cache alone: a view call must see the same object the
        // execution path would, including anything already in the store.
        let stored_obj = self
            .get_object_for_execution(&object_ref.object_id, None)?
            .with_context(|| format!("Object input {} was not found", object_ref.object_id))?;

        if let ObjectOwnerKind::Shared { initial_shared_version } = &stored_obj.owner_kind {
            ensure!(
                object_ref.version == *initial_shared_version,
                "Object input {} version mismatch: expected {}, found {}",
                object_ref.object_id,
                *initial_shared_version,
                object_ref.version
            );
            // Server-side shared refs carry initial_shared_version but the digest of current object state.
            let actual_digest = Self::object_digest(&stored_obj);
            ensure!(
                actual_digest == object_ref.digest,
                "Object input {} digest mismatch: expected {}, found {}",
                object_ref.object_id,
                object_ref.digest,
                actual_digest
            );
            return Ok(stored_obj);
        }

        ensure!(
            stored_obj.version == object_ref.version,
            "Object input {} version mismatch: expected {}, found {}",
            object_ref.object_id,
            object_ref.version,
            stored_obj.version
        );
        let actual_digest = Self::object_digest(&stored_obj);
        ensure!(
            actual_digest == object_ref.digest,
            "Object input {} digest mismatch: expected {}, found {}",
            object_ref.object_id,
            object_ref.digest,
            actual_digest
        );
        Ok(stored_obj)
    }

    #[cfg(test)]
    fn validate_declared_object_input_bindings(
        object_inputs: &[ObjectInput],
        requirements: &[ObjectParamBindingRequirement],
    ) -> Result<()> {
        Self::validate_object_input_bindings(object_inputs, requirements, false)
    }

    fn validate_object_input_bindings(
        object_inputs: &[ObjectInput],
        requirements: &[ObjectParamBindingRequirement],
        allow_extra_dependency_inputs: bool,
    ) -> Result<()> {
        if object_inputs.len() < requirements.len()
            || (!allow_extra_dependency_inputs && object_inputs.len() != requirements.len())
        {
            anyhow::bail!(
                "Declared object_inputs count mismatch: function expects {} object params, got {}",
                requirements.len(),
                object_inputs.len()
            );
        }

        for (input, requirement) in object_inputs.iter().zip(requirements.iter()) {
            ensure!(
                !requirement.mutable || input.mutable,
                "Object input {} mutability does not match function parameter {}",
                input.object_ref.object_id,
                requirement.param_index
            );
            ensure!(
                input.owner.is_some(),
                "Object input {} must declare owner semantics for function parameter {}",
                input.object_ref.object_id,
                requirement.param_index
            );
            if requirement.mutable {
                ensure!(
                    !matches!(input.owner, Some(ObjectOwnerKind::Immutable)),
                    "Immutable object input {} cannot bind to mutable function parameter {}",
                    input.object_ref.object_id,
                    requirement.param_index
                );
            }
        }

        Ok(())
    }
}

#[cfg(test)]
#[path = "../../tests/unit/binding_tests.rs"]
mod binding_tests;

#[cfg(test)]
#[path = "../../tests/unit/vector_coin_binding_tests.rs"]
mod vector_coin_binding_tests;

#[cfg(test)]
#[path = "../../tests/unit/move_runtime_tests.rs"]
pub(crate) mod move_runtime_tests;
