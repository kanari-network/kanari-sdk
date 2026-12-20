// Copyright (c) KanariNetwork, Inc.
// SPDX-License-Identifier: Apache-2.0

pub mod ids;
pub mod keys;
pub mod move_vm_state;
pub mod movedb;
pub mod object_storage;
pub mod persistent_store;
pub mod resolver;
pub mod state_view;
pub mod sync;

#[cfg(verus_keep_ghost)]
pub mod verus_proofs;

pub type StateOverlay = std::sync::Arc<std::collections::BTreeMap<Vec<u8>, Option<Vec<u8>>>>;
