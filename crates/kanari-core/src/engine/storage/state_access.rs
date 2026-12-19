// Copyright (c) KanariNetwork, Inc.
// SPDX-License-Identifier: Apache-2.0

//! State access helpers for the blockchain engine.
//! This module provides helper functions for acquiring read and write locks on the blockchain state, mempool state, and other shared resources. Lock poisoning is fail-closed: a poisoned lock means a thread panicked while holding it, so the guarded state may be inconsistent and must never be reused — acquisition panics via `invariant` instead of recovering the inner state. These helpers are used throughout the blockchain engine to manage concurrent access to shared data structures while maintaining consistency and safety.
use kanari_types::error::KanariUnwrapExt;

use super::{MempoolState, RwLockReadGuard, RwLockWriteGuard, StateManager};

impl super::BlockchainEngine {
    pub fn state_read(&self) -> RwLockReadGuard<'_, StateManager> {
        self.state.read().invariant("state lock poisoned while reading runtime state")
    }

    /// Acquires a read lock on the blockchain metadata/checkpoints.
    pub fn blockchain_read(&self) -> RwLockReadGuard<'_, crate::blockchain::Blockchain> {
        self.blockchain_read_with_context("reading chain state")
    }

    /// Acquires a read lock on the blockchain metadata/checkpoints with context for poison logs.
    pub fn blockchain_read_with_context(
        &self,
        context: &str,
    ) -> RwLockReadGuard<'_, crate::blockchain::Blockchain> {
        self.blockchain.read().invariant(format!("blockchain lock poisoned in {context}"))
    }

    /// Acquires a write lock on the blockchain metadata/checkpoints.
    pub fn blockchain_write(&self) -> RwLockWriteGuard<'_, crate::blockchain::Blockchain> {
        self.blockchain.write().invariant("blockchain lock poisoned while writing chain state")
    }

    /// Acquires a write lock on the blockchain state.
    pub fn state_write(&self) -> RwLockWriteGuard<'_, StateManager> {
        self.state.write().invariant("state lock poisoned while writing runtime state")
    }

    /// Acquires a read lock on the mempool state.
    pub(crate) fn mempool_read(&self) -> RwLockReadGuard<'_, MempoolState> {
        self.mempool.read().invariant("mempool lock poisoned while reading pending state")
    }

    /// Acquires a write lock on the mempool state.
    pub(crate) fn mempool_write(&self) -> RwLockWriteGuard<'_, MempoolState> {
        self.mempool.write().invariant("mempool lock poisoned while writing pending state")
    }
}
