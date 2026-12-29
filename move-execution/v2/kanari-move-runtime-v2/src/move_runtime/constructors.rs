// Copyright (c) KanariNetwork, Inc.
// SPDX-License-Identifier: Apache-2.0

use super::{
    Arc, CompiledModule, Context, HashMap, HashSet, Identifier, KanariAddress, KanariMoveResolver,
    KanariUnwrapExt, ModuleId, MoveRuntime, MoveVM, MoveVMState, Mutex, NativeFunctionTable,
    ObjectStorage, ObjectStore, PersistentStore, Result, RwLock, RwLockReadGuard, RwLockWriteGuard,
    TxContextModule,
};
use crate::common::keys::MODULE_INDEX_KEY;

impl MoveRuntime {
    pub(super) fn read_vm(&self) -> RwLockReadGuard<'_, MoveVM> {
        kanari_storage::sync::rw_read_or_recover(&self.vm)
    }

    pub(super) fn write_vm(&self) -> RwLockWriteGuard<'_, MoveVM> {
        kanari_storage::sync::rw_write_or_recover(&self.vm)
    }

    /// Create a new runtime with custom native functions and default storage.
    /// Genesis/test path: construction timestamp is the genesis default.
    pub(crate) fn new_with_natives(natives: Vec<NativeFunctionTable>) -> Result<Self> {
        let state =
            if cfg!(miri) { MoveVMState::new_in_memory()? } else { MoveVMState::open_default()? };
        Self::new_internal(
            natives,
            state,
            None,
            TxContextModule::DEFAULT_EPOCH_TIMESTAMP_MS,
            TxContextModule::DEFAULT_EPOCH,
        )
    }

    /// Create a new runtime with custom native functions using in-memory storage.
    /// Genesis/test path: construction timestamp is the genesis default.
    pub fn new_with_natives_in_memory(natives: Vec<NativeFunctionTable>) -> Result<Self> {
        let state = MoveVMState::new_in_memory()?;
        Self::new_internal(
            natives,
            state,
            None,
            TxContextModule::DEFAULT_EPOCH_TIMESTAMP_MS,
            TxContextModule::DEFAULT_EPOCH,
        )
    }

    /// Create a new runtime with custom native functions and a shared persistent store,
    /// stamped at `construction_timestamp_ms` (latest committed checkpoint
    /// timestamp at startup) for timestamp-less startup synthesizes.
    pub(crate) fn new_with_natives_and_store(
        natives: Vec<NativeFunctionTable>,
        store: Arc<PersistentStore>,
        construction_timestamp_ms: u64,
        construction_epoch: u64,
    ) -> Result<Self> {
        let state = MoveVMState::new(store.clone());
        Self::new_internal(
            natives,
            state,
            Some(store),
            construction_timestamp_ms,
            construction_epoch,
        )
    }

    fn new_internal(
        natives: Vec<NativeFunctionTable>,
        state: MoveVMState,
        shared_store: Option<Arc<PersistentStore>>,
        construction_timestamp_ms: u64,
        construction_epoch: u64,
    ) -> Result<Self> {
        let all_natives: NativeFunctionTable =
            natives.into_iter().flat_map(|table| table.into_iter()).collect();

        let vm = MoveVM::new(all_natives.clone()).require("VM init error")?;

        let object_storage: Arc<dyn ObjectStore> = match shared_store {
            Some(store) if !cfg!(miri) => match ObjectStorage::boxed_with_store(store) {
                Ok(store) => Arc::from(store),
                Err(e) => {
                    log::warn!("[RUNTIME] shared object store load failed: {e}");
                    Arc::from(ObjectStorage::boxed_inmemory())
                }
            },
            _ if cfg!(miri) => Arc::from(ObjectStorage::boxed_inmemory()),
            _ => match ObjectStorage::boxed_with_store(state.store()) {
                Ok(store) => Arc::from(store),
                Err(e) => {
                    log::warn!("[RUNTIME] shared object store load failed: {e}");
                    Arc::from(ObjectStorage::boxed_inmemory())
                }
            },
        };
        let resolver = KanariMoveResolver::without_trace(state.clone(), object_storage.clone());

        let published_modules: HashSet<ModuleId> = state
            .get_all_module_ids()
            .context("Failed to load persistent Move module index")?
            .into_iter()
            .collect();

        Ok(Self {
            vm: Arc::new(RwLock::new(vm)),
            all_natives: Arc::new(all_natives),
            resolver,
            state,
            published_modules: Arc::new(RwLock::new(published_modules)),
            object_storage,
            type_tag_cache: Arc::new(RwLock::new(HashMap::new())),
            deny_policy_cache: Arc::new(RwLock::new(HashMap::new())),
            deny_policy_cache_enabled: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            module_publish_lock: Arc::new(Mutex::new(())),
            construction_timestamp_ms,
            construction_epoch,
        })
    }

    /// Create a new runtime with Kanari system natives and default storage.
    pub fn new_with_kanari_natives() -> Result<Self> {
        // Production pricing even on the default constructor: a runtime built
        // here is a normal runtime, and zero-gas natives would make heavy crypto
        // free compute. Tests that need gas-agnostic assertions set explicit
        // gas limits, not zero prices.
        let natives = Self::get_kanari_natives_list(true);
        let runtime = Self::new_with_natives(natives)?;
        if !cfg!(miri) {
            runtime.load_system_modules()?;
        }
        Ok(runtime)
    }

    /// Create a new runtime with Kanari system natives using in-memory storage.
    pub fn new_with_kanari_natives_in_memory() -> Result<Self> {
        // Production pricing even on the default constructor: a runtime built
        // here is a normal runtime, and zero-gas natives would make heavy crypto
        // free compute. Tests that need gas-agnostic assertions set explicit
        // gas limits, not zero prices.
        let natives = Self::get_kanari_natives_list(true);
        let runtime = Self::new_with_natives_in_memory(natives)?;
        runtime.load_embedded_system_modules()?;
        runtime.ensure_deny_list_singleton()?;
        Ok(runtime)
    }

    /// Create a new runtime with Kanari system natives and a shared persistent store.
    /// Genesis/test path: construction timestamp is the genesis default.
    pub fn new_with_kanari_natives_and_store(store: Arc<PersistentStore>) -> Result<Self> {
        Self::new_with_kanari_natives_and_store_framework_source(
            store,
            false,
            TxContextModule::DEFAULT_EPOCH_TIMESTAMP_MS,
            TxContextModule::DEFAULT_EPOCH,
        )
    }

    /// Like [`Self::new_with_kanari_natives_and_store`], but stamped at
    /// `construction_timestamp_ms` (latest committed checkpoint) and
    /// stored epoch `construction_epoch`, so startup module loads
    /// synthesize `TxContext`s at the chain's current epoch instead of
    /// genesis.
    pub fn new_with_kanari_natives_and_store_at_epoch(
        store: Arc<PersistentStore>,
        construction_timestamp_ms: u64,
        construction_epoch: u64,
    ) -> Result<Self> {
        Self::new_with_kanari_natives_and_store_framework_source(
            store,
            false,
            construction_timestamp_ms,
            construction_epoch,
        )
    }

    /// Create a runtime sharing `store` while loading the embedded frameworks.
    /// Used by in-memory engines so their framework dependency set is stable
    /// and independent of whatever build artifacts happen to be on disk.
    /// Genesis/test path: construction timestamp is the genesis default.
    pub fn new_with_kanari_natives_and_store_with_embedded_frameworks(
        store: Arc<PersistentStore>,
    ) -> Result<Self> {
        Self::new_with_kanari_natives_and_store_framework_source(
            store,
            true,
            TxContextModule::DEFAULT_EPOCH_TIMESTAMP_MS,
            TxContextModule::DEFAULT_EPOCH,
        )
    }

    /// Like [`Self::new_with_kanari_natives_and_store_with_embedded_frameworks`],
    /// but stamped at `construction_timestamp_ms` and stored epoch
    /// `construction_epoch` (see
    /// [`Self::new_with_kanari_natives_and_store_at_epoch`]).
    pub fn new_with_kanari_natives_and_store_with_embedded_frameworks_at_epoch(
        store: Arc<PersistentStore>,
        construction_timestamp_ms: u64,
        construction_epoch: u64,
    ) -> Result<Self> {
        Self::new_with_kanari_natives_and_store_framework_source(
            store,
            true,
            construction_timestamp_ms,
            construction_epoch,
        )
    }

    fn new_with_kanari_natives_and_store_framework_source(
        store: Arc<PersistentStore>,
        use_embedded: bool,
        construction_timestamp_ms: u64,
        construction_epoch: u64,
    ) -> Result<Self> {
        let natives = Self::get_kanari_natives_list(true);
        let runtime = Self::new_with_natives_and_store(
            natives,
            store,
            construction_timestamp_ms,
            construction_epoch,
        )?;
        if use_embedded {
            runtime.load_embedded_system_modules()?;
        } else {
            runtime.load_system_modules()?;
        }
        runtime.ensure_deny_list_singleton()?;
        Ok(runtime)
    }

    /// Production gas schedule for the vendored Move stdlib natives,
    /// mirroring the magnitudes in `kanari_system_natives::production()`
    /// (trivial ops ~100 units, hashing/serialization bases ~2,000 with
    /// per-byte rates). Legacy minimum-size fields stay 0 so charging is
    /// purely base + per-byte over actual input/output sizes. Test/dev
    /// constructors (`production == false`) keep `zeros()` so genesis
    /// execution and gas assertions stay stable.
    fn stdlib_gas_parameters(production: bool) -> move_stdlib_natives::GasParameters {
        if !production {
            return move_stdlib_natives::GasParameters::zeros();
        }
        // Start from `zeros()` and overwrite the priced subgroups so
        // feature unification (e.g. `testing` enabled by another workspace
        // member) can never break this literal: optional subgroups such as
        // `unit_test` keep their zero values by construction.
        let mut params = move_stdlib_natives::GasParameters::zeros();
        params.bcs = move_stdlib_natives::bcs::GasParameters {
            to_bytes: move_stdlib_natives::bcs::ToBytesGasParameters {
                per_byte_serialized: 20.into(),
                legacy_min_output_size: 0.into(),
                failure: 2_000.into(),
            },
        };
        params.hash = move_stdlib_natives::hash::GasParameters {
            sha2_256: move_stdlib_natives::hash::Sha2_256GasParameters {
                base: 2_000.into(),
                per_byte: 50.into(),
                legacy_min_input_len: 0.into(),
            },
            sha3_256: move_stdlib_natives::hash::Sha3_256GasParameters {
                base: 2_000.into(),
                per_byte: 50.into(),
                legacy_min_input_len: 0.into(),
            },
            keccak256: move_stdlib_natives::hash::KeccakLikeGasParameters {
                base: 2_000.into(),
                per_byte: 50.into(),
                legacy_min_input_len: 0.into(),
            },
            blake2b256: move_stdlib_natives::hash::KeccakLikeGasParameters {
                base: 2_000.into(),
                per_byte: 50.into(),
                legacy_min_input_len: 0.into(),
            },
            blake3_256: move_stdlib_natives::hash::KeccakLikeGasParameters {
                base: 2_000.into(),
                per_byte: 50.into(),
                legacy_min_input_len: 0.into(),
            },
            ripemd160: move_stdlib_natives::hash::Ripemd160GasParameters {
                base: 2_000.into(),
                per_byte: 50.into(),
                legacy_min_input_len: 0.into(),
            },
        };
        params.type_name = move_stdlib_natives::type_name::GasParameters {
            get: move_stdlib_natives::type_name::GetGasParameters {
                base: 2_000.into(),
                per_byte: 20.into(),
            },
        };
        params.signer = move_stdlib_natives::signer::GasParameters {
            borrow_address: move_stdlib_natives::signer::BorrowAddressGasParameters {
                base: 100.into(),
            },
            address_to_bytes: move_stdlib_natives::signer::AddressToBytesGasParameters {
                base: 100.into(),
            },
            address_to_u64: move_stdlib_natives::signer::AddressToU64GasParameters {
                base: 100.into(),
            },
        };
        params.string = move_stdlib_natives::string::GasParameters {
            check_utf8: move_stdlib_natives::string::CheckUtf8GasParameters {
                base: 500.into(),
                per_byte: 10.into(),
            },
            is_char_boundary: move_stdlib_natives::string::IsCharBoundaryGasParameters {
                base: 100.into(),
            },
            sub_string: move_stdlib_natives::string::SubStringGasParameters {
                base: 500.into(),
                per_byte: 10.into(),
            },
            index_of: move_stdlib_natives::string::IndexOfGasParameters {
                base: 500.into(),
                per_byte_pattern: 20.into(),
                per_byte_searched: 5.into(),
            },
        };
        params.vector = move_stdlib_natives::vector::GasParameters {
            empty: move_stdlib_natives::vector::EmptyGasParameters { base: 100.into() },
            length: move_stdlib_natives::vector::LengthGasParameters { base: 100.into() },
            push_back: move_stdlib_natives::vector::PushBackGasParameters {
                base: 100.into(),
                legacy_per_abstract_memory_unit: 0.into(),
            },
            borrow: move_stdlib_natives::vector::BorrowGasParameters { base: 100.into() },
            pop_back: move_stdlib_natives::vector::PopBackGasParameters { base: 100.into() },
            destroy_empty: move_stdlib_natives::vector::DestroyEmptyGasParameters {
                base: 100.into(),
            },
            swap: move_stdlib_natives::vector::SwapGasParameters { base: 100.into() },
        };
        params
    }
    fn get_kanari_natives_list(production: bool) -> Vec<NativeFunctionTable> {
        let sys_addr = KanariAddress::kanari_system_account_address();
        // Node execution must price natives with the production schedule
        // (heavy crypto natives are otherwise free compute and a trivial
        // validator-CPU DoS). Test/dev constructors pass `false` and keep
        // `zeros()` so assertions stay gas-agnostic.
        let system_params = if production {
            kanari_system_natives::GasParameters::production()
        } else {
            kanari_system_natives::GasParameters::zeros()
        };
        vec![
            move_stdlib_natives::all_natives(
                KanariAddress::std_account_address(),
                Self::stdlib_gas_parameters(production),
            ),
            kanari_system_natives::all_natives(sys_addr, system_params),
        ]
    }

    /// Spawn a worker runtime that shares the same state and native table.
    pub fn spawn_worker(&self) -> Result<Self> {
        let vm = MoveVM::new(self.all_natives.as_ref().clone()).require("Worker VM init error")?;

        Ok(Self {
            vm: Arc::new(RwLock::new(vm)),
            all_natives: self.all_natives.clone(),
            resolver: self.resolver.clone(),
            state: self.state.clone(),
            published_modules: self.published_modules.clone(),
            object_storage: self.object_storage.clone(),
            type_tag_cache: self.type_tag_cache.clone(),
            deny_policy_cache: self.deny_policy_cache.clone(),
            deny_policy_cache_enabled: self.deny_policy_cache_enabled.clone(),
            module_publish_lock: self.module_publish_lock.clone(),
            construction_timestamp_ms: self.construction_timestamp_ms,
            construction_epoch: self.construction_epoch,
        })
    }

    /// Spawn an isolated worker with its own VM, resolver, and object cache.
    pub fn spawn_isolated_worker(&self) -> Result<Self> {
        let vm = MoveVM::new(self.all_natives.as_ref().clone())
            .require("Isolated worker VM init error")?;

        let object_storage: Arc<dyn ObjectStore> =
            match ObjectStorage::boxed_with_store(self.state.store()) {
                Ok(store) => Arc::from(store),
                Err(e) => {
                    log::warn!("[RUNTIME] isolated object store load failed: {e}");
                    Arc::from(ObjectStorage::boxed_inmemory())
                }
            };

        let resolver =
            KanariMoveResolver::without_trace(self.state.clone(), object_storage.clone());

        let runtime = Self {
            vm: Arc::new(RwLock::new(vm)),
            all_natives: self.all_natives.clone(),
            resolver,
            state: self.state.clone(),
            // Identity metadata, not an execution cache: share the base
            // runtime's set so publishes committed through the pool are
            // visible here without a stale snapshot. VM/object caches and
            // the publish lock below stay isolated.
            published_modules: self.published_modules.clone(),
            object_storage,
            type_tag_cache: Arc::new(RwLock::new(HashMap::new())),
            deny_policy_cache: Arc::new(RwLock::new(HashMap::new())),
            deny_policy_cache_enabled: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            // Share the base runtime's publish lock: an isolated worker still
            // publishes into the same store, so a fresh lock would void the
            // invariant that module publishes are serialized.
            module_publish_lock: self.module_publish_lock.clone(),
            construction_timestamp_ms: self.construction_timestamp_ms,
            construction_epoch: self.construction_epoch,
        };

        runtime.preload_system_modules_into_vm()?;
        Ok(runtime)
    }

    /// Rebuild the VM instance so cached module state is refreshed.
    pub fn reload_vm_cache(&self) -> Result<()> {
        let new_vm =
            MoveVM::new(self.all_natives.as_ref().clone()).require("Failed to reload MoveVM")?;

        // Replace the VM instance to clear internal caches.
        *self.write_vm() = new_vm;

        // Preload published modules so follow-up executions can resolve dependencies immediately.
        self.preload_system_modules_into_vm()?;

        log::debug!("[RUNTIME] MoveVM cache cleared and reloaded");
        Ok(())
    }

    /// Refresh module identity and VM caches after canonical state has committed.
    pub fn refresh_committed_modules(&self) -> Result<()> {
        let module_ids = self.state.get_all_module_ids()?;
        *kanari_storage::sync::rw_write_or_recover(&self.published_modules) =
            module_ids.into_iter().collect();
        // Committed module blobs arrive via the chain-state apply path,
        // bypassing `save_module`'s invalidation; drop cached entries so
        // the reloaded VM cannot serve stale (or negatively cached) bytes.
        self.state.invalidate_module_read_cache();
        self.reload_vm_cache()
    }

    /// Clear the in-memory object cache.
    pub fn clear_object_cache(&self) -> Result<()> {
        self.object_storage.clear_cache().require("Failed to clear runtime object cache")
    }

    /// Preload system modules into the VM cache to ensure dependencies are available
    fn preload_system_modules_into_vm(&self) -> Result<()> {
        let vm_guard = self.read_vm();
        let session = self.create_session_with_storage_ext(&vm_guard);

        // Read the published module set from the runtime index.
        let module_ids: Vec<ModuleId> =
            kanari_storage::sync::rw_read_or_recover(&self.published_modules)
                .iter()
                .cloned()
                .collect();

        // Deserialize published modules so the fresh VM repopulates its caches.
        for module_id in module_ids {
            if let Some(module_bytes) = self.state.try_get_module(&module_id)?
                && CompiledModule::deserialize_with_defaults(&module_bytes).is_ok()
            {
                log::debug!("[RUNTIME] Preloaded module into cache: {module_id}");
            }
        }

        drop(session);
        drop(vm_guard);

        Ok(())
    }

    /// Apply a Move changeset to persistent storage and update the
    /// in-memory published-module set. Module membership itself derives
    /// from Package objects (see `MoveVMState::get_all_module_ids`); no
    /// persisted module index list is maintained here anymore.
    pub(crate) fn apply_move_changeset(
        &self,
        move_cs: move_core_types::effects::ChangeSet,
    ) -> Result<()> {
        let store = self.state.store();
        let transaction_guard = store.transaction_guard();
        let mut updates = Vec::<(Vec<u8>, Vec<u8>)>::new();
        let mut deletes = Vec::<Vec<u8>>::new();
        let mut published_module_updates = Vec::new();
        let mut published_module_deletes = Vec::new();
        let mut cache_invalidate_keys: Vec<Vec<u8>> = Vec::new();

        for (addr, account_changes) in move_cs.accounts() {
            // Object-only state: address-account global storage has no place in
            // the ledger, so refuse to persist a resource write here as well as
            // in the effects parser. This is the last line of defence before
            // bytes reach the persistent store.
            if let Some((struct_tag, _)) = account_changes.resources().iter().next() {
                anyhow::bail!(
                    "Move global storage is not supported: refusing to persist {struct_tag}"
                );
            }
            for (module_name, op) in account_changes.modules() {
                let module_id = ModuleId::new(*addr, Identifier::new(module_name.as_str())?);
                let key =
                    crate::common::keys::module_key(module_id.address(), module_id.name().as_str());
                match op {
                    move_core_types::effects::Op::New(bytes)
                    | move_core_types::effects::Op::Modify(bytes) => {
                        updates.push((key.as_bytes().to_vec(), bcs::to_bytes(bytes)?));
                        cache_invalidate_keys.push(key.as_bytes().to_vec());
                        published_module_updates.push(module_id);
                    }
                    move_core_types::effects::Op::Delete => {
                        deletes.push(key.as_bytes().to_vec());
                        cache_invalidate_keys.push(key.as_bytes().to_vec());
                        published_module_deletes.push(module_id);
                    }
                }
            }
        }

        store.apply_raw_changes(&updates, &deletes)?;
        cache_invalidate_keys.push(MODULE_INDEX_KEY.to_vec());
        self.state.invalidate_read_cache_keys(cache_invalidate_keys);

        let mut modules = kanari_storage::sync::rw_write_or_recover(&self.published_modules);
        modules.extend(published_module_updates);
        for module_id in published_module_deletes {
            modules.remove(&module_id);
        }
        drop(transaction_guard);

        Ok(())
    }

    pub(super) fn load_system_modules(&self) -> Result<()> {
        self.load_system_modules_with_source(false)
    }

    pub(super) fn load_embedded_system_modules(&self) -> Result<()> {
        self.load_system_modules_with_source(true)
    }

    pub(super) fn load_system_modules_with_source(&self, use_embedded: bool) -> Result<()> {
        self.load_move_stdlib(use_embedded)?;
        self.load_kanari_system(use_embedded)?;
        self.load_kanari_governance(use_embedded)?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use move_core_types::account_address::AccountAddress;

    #[test]
    fn timestamp_less_syntheses_stamp_the_construction_epoch() -> Result<()> {
        // A runtime constructed at a later checkpoint timestamp (engine
        // startup after a restart) stamps that epoch when no explicit
        // checkpoint timestamp is supplied, instead of genesis 0.
        let day = TxContextModule::EPOCH_DURATION_MS;
        let runtime =
            MoveRuntime::new_internal(vec![], MoveVMState::new_in_memory()?, None, 41 * day, 41)?;

        let bytes = runtime.build_tx_context_bytes(
            None,
            None,
            Some(&[7u8; 32]),
            0,
            runtime.construction_epoch,
        )?;
        let (_sender, _hash, epoch, epoch_timestamp_ms, _ids): (
            AccountAddress,
            Vec<u8>,
            u64,
            u64,
            u64,
        ) = bcs::from_bytes(&bytes)?;
        assert_eq!(epoch_timestamp_ms, 41 * day);
        assert_eq!(epoch, 41);

        // Workers inherit the same construction stamp.
        let worker = runtime.spawn_worker()?;
        assert_eq!(worker.construction_timestamp_ms, 41 * day);
        assert_eq!(worker.construction_epoch, 41);

        Ok(())
    }
}
