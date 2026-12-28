// Copyright (c) KanariNetwork, Inc.
// SPDX-License-Identifier: Apache-2.0

//! Engine-facing adapter over the object-centric Move runtime.
//!
//! Layering:
//! - `kanari-move-runtime-v2` owns VM execution, canonical state and changesets.
//! - This crate owns the execution-adapter surface the engine drives:
//!   transaction wave scheduling ([`TransactionScheduler`]) plus re-exports of
//!   the runtime/storage view types the parallel executor composes
//!   (multi-version state, overlay views, deterministic access sets).
//! - `kanari-core` depends on this crate instead of the runtime directly,
//!   so executor policy can evolve without touching VM/state internals.

pub mod scheduler;
pub use scheduler::TransactionScheduler;

pub mod execution;
pub mod failed_changeset;
pub mod gas;
pub mod object_access;

pub use execution::execute_transaction_to_changeset;
pub use failed_changeset::{changeset_deletes_gas_coin, failed_changeset_for_error};
pub use gas::{
    apply_gas_settlement, execute_backend_native_burn, execute_backend_native_transfer,
    gas_coin_move_input_id, gas_payment_object_balance, gas_unit_price_for_coin, is_gas_coin_type,
    is_native_gas_coin_type, is_supported_gas_coin_type, overlay_with_reserved_gas,
    refund_reserved_gas, tx_gas_coin_type,
};
pub use object_access::{
    ObjectRaceError, annotate_changeset_object_effects, resolve_shared_inputs_at_execution,
    validate_transaction_object_access,
};

pub mod programmable;
pub use programmable::{execute_programmable_commands, ptb_fresh_object_address};

pub use kanari_move_runtime_v2::changeset;
pub use kanari_move_runtime_v2::move_runtime;
pub use kanari_move_runtime_v2::runtime;
pub use kanari_move_runtime_v2::state;
pub use kanari_move_runtime_v2::storage;
pub use kanari_move_runtime_v2::validation;
pub use kanari_move_runtime_v2::{
    ChainedStateView, ChangeSet, MultiVersionState, OverlayStateView, ReadVersionLog, StateOverlay,
    StateOverlayView, StateView, StateViewRef, StateViewView, VersionDelta, overlay_diff,
    overlay_view,
};
