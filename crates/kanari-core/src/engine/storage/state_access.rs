// Copyright (c) KanariNetwork, Inc.
// SPDX-License-Identifier: Apache-2.0

//! State access helpers for the blockchain engine.
//! This module provides helper functions for acquiring read and write locks on the blockchain state, mempool state, and other shared resources. It ensures that locks are acquired safely and handles lock poisoning by logging errors and recovering the inner state. These helpers are used throughout the blockchain engine to manage concurrent access to shared data structures while maintaining consistency and safety.
use super::{MempoolState, RwLockReadGuard, RwLockWriteGuard, StateManager, error};

impl super::BlockchainEngine {
    pub fn state_read(&self) -> RwLockReadGuard<'_, StateManager> {
        self.state.read().unwrap_or_else(|poisoned| {
            error!("State lock poisoned while reading runtime state; recovering...");
            poisoned.into_inner()
        })
    }

    /// Acquires a read lock on the blockchain metadata/checkpoints.
    pub fn blockchain_read(&self) -> RwLockReadGuard<'_, crate::blockchain::Blockchain> {
        self.blockchain_read_with_context("reading chain state")
    }

    /// Acquires a read lock on the blockchain metadata/checkpoints with context for poison recovery logs.
    pub fn blockchain_read_with_context(
        &self,
        context: &str,
    ) -> RwLockReadGuard<'_, crate::blockchain::Blockchain> {
        self.blockchain.read().unwrap_or_else(|poisoned| {
            error!("Blockchain lock poisoned in {context}; recovering...");
            poisoned.into_inner()
        })
    }

    /// Acquires a write lock on the blockchain metadata/checkpoints.
    pub fn blockchain_write(&self) -> RwLockWriteGuard<'_, crate::blockchain::Blockchain> {
        self.blockchain.write().unwrap_or_else(|poisoned| {
            error!("Blockchain lock poisoned while writing chain state; recovering...");
            poisoned.into_inner()
        })
    }

    /// Acquires a write lock on the blockchain state.
    pub fn state_write(&self) -> RwLockWriteGuard<'_, StateManager> {
        self.state.write().unwrap_or_else(|poisoned| {
            error!("State lock poisoned while writing runtime state; recovering...");
            poisoned.into_inner()
        })
    }

    /// Acquires a read lock on the mempool state.
    pub(crate) fn mempool_read(&self) -> RwLockReadGuard<'_, MempoolState> {
        self.mempool.read().unwrap_or_else(|poisoned| {
            error!("Mempool lock poisoned while reading pending state; recovering...");
            poisoned.into_inner()
        })
    }

    /// Acquires a write lock on the mempool state.
    pub(crate) fn mempool_write(&self) -> RwLockWriteGuard<'_, MempoolState> {
        self.mempool.write().unwrap_or_else(|poisoned| {
            error!("Mempool lock poisoned while writing pending state; recovering...");
            poisoned.into_inner()
        })
    }
}
