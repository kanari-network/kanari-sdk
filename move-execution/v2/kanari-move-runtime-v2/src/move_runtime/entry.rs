// Copyright (c) KanariNetwork, Inc.
// SPDX-License-Identifier: Apache-2.0

use super::{
    AccountAddress, ChangeSet, Context, EntryFunctionObjectContext, ExecutionOptions, GasOperation,
    HashSet, IdentStr, KanariAddress, KanariMoveResolver, KanariUnwrapExt, LoadedMutableObject,
    ModuleId, MoveRuntime, MoveTypeLayout, MoveVM, MoveValue, ObjectInput, ObjectOwnerKind,
    ParamProbe, Result, RuntimeType, Session, SessionNativeOutputs, TxContextModule, TypeTag,
    blake3, ensure,
};
mod execute;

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
            ExecutionOptions::new(sender, gas_info, timestamp, tx_hash)
                .with_epoch(self.construction_epoch),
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
            .with_state_view(context.state_view)
            .with_ids_created(context.ids_created)
            .with_epoch(context.epoch)
            // The VM still executes with bypass_visibility (to support
            // system calls and non-entry signatures), but the callable
            // surface stays restricted: private and public(package)
            // functions are not reachable from a transaction.
            .enforce_callable_surface()
            .bypass_entry_check(),
        )
    }
}
