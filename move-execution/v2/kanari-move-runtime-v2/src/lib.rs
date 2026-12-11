// Copyright (c) KanariNetwork, Inc.
// SPDX-License-Identifier: Apache-2.0

//! Object-centric Move runtime for Kanari v2.
//!
//! Layering in this crate:
//! - [`changeset`] records object mutations and deterministic access keys.
//! - [`move_runtime`] executes Move and produces those object mutations.
//! - [`state`] owns canonical state, object indexes and state-root membership.
//!
//! Authority lives in objects (`Coin<T>`, `TreasuryCap<T>`, `CoinMetadata<T>`,
//! `NftCap`, `Collection`, `Package`, `Clock`). Derived indexes and runtime-local
//! bookkeeping are never a second source of truth.

pub mod scheduler;
pub use scheduler::TransactionScheduler;

pub mod changeset;
mod common;
mod dynamic_object;
mod genesis;
mod kanari_gas_meter;
pub mod move_runtime;
pub mod validation;

pub mod state;
pub use kanari_storage as storage;

pub use changeset::ChangeSet;

/// Immutable view of uncommitted canonical state used by speculative execution.
pub type StateOverlay = std::sync::Arc<std::collections::BTreeMap<Vec<u8>, Option<Vec<u8>>>>;
pub use storage::state_view::{
    ChainedStateView, MultiVersionState, OverlayStateView, ReadVersionLog, StateView, StateViewRef,
    VersionDelta, overlay_diff, overlay_view,
};

pub type StateViewView<'a> = Option<&'a StateViewRef>;
pub type StateOverlayView<'a> = StateViewView<'a>;

/// Grouped runtime exports. Prefer these paths for new code.
pub mod runtime {
    pub use crate::move_runtime::MoveRuntime;
}

#[cfg(test)]
#[path = "../tests/unit/support.rs"]
pub(crate) mod test_support;
