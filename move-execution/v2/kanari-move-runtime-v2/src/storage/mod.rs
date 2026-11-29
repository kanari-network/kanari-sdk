// Copyright (c) KanariNetwork, Inc.
// SPDX-License-Identifier: Apache-2.0

//! Persistence for canonical objects and their derived indexes.
//!
//! Object bytes are the authoritative records. Indexes and caches accelerate
//! lookup only; startup and the state root never trust them as supply or
//! ownership authority.

pub(crate) mod move_vm_state;
pub(crate) mod object_storage;
pub mod persistent_store;
pub(crate) mod resolver;
