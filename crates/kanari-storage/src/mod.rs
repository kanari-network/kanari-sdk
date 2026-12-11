// Copyright (c) KanariNetwork, Inc.
// SPDX-License-Identifier: Apache-2.0

//! Persistence for canonical objects and their derived indexes.
//!
//! Object bytes are the authoritative records. Indexes and caches accelerate
//! lookup only; startup and the state root never trust them as supply or
//! ownership authority.

pub mod move_vm_state;
pub mod object_storage;
pub mod persistent_store;
pub mod resolver;
pub mod state_view;
