// Copyright (c) KanariNetwork, Inc.
// SPDX-License-Identifier: Apache-2.0

//! Lock helpers for process-local locks.
//!
//! Poison is treated as an invariant violation (fail-closed): a poisoned lock
//! means a thread panicked while holding it and the guarded state may be
//! inconsistent, so callers must not continue on recovered data.

use std::sync::{Mutex, MutexGuard, RwLock, RwLockReadGuard, RwLockWriteGuard};

fn poison_msg(kind: &str) -> String {
    format!("invariant violated: {kind} lock poisoned")
}

/// Read-lock a `RwLock`, failing closed on poison.
pub fn rw_read_or_recover<T>(lock: &RwLock<T>) -> RwLockReadGuard<'_, T> {
    lock.read().unwrap_or_else(|e| panic!("{}: {e}", poison_msg("rw")))
}

/// Read-lock a `RwLock`, failing closed on poison.
pub fn rw_read_or_recover_with<T, F>(lock: &RwLock<T>, _on_poison: F) -> RwLockReadGuard<'_, T>
where
    F: FnOnce(),
{
    rw_read_or_recover(lock)
}

/// Write-lock a `RwLock`, failing closed on poison.
pub fn rw_write_or_recover<T>(lock: &RwLock<T>) -> RwLockWriteGuard<'_, T> {
    lock.write().unwrap_or_else(|e| panic!("{}: {e}", poison_msg("rw")))
}

/// Write-lock a `RwLock`, failing closed on poison.
pub fn rw_write_or_recover_with<T, F>(lock: &RwLock<T>, _on_poison: F) -> RwLockWriteGuard<'_, T>
where
    F: FnOnce(),
{
    rw_write_or_recover(lock)
}

/// Lock a `Mutex`, failing closed on poison.
pub fn mutex_lock_or_recover<T>(lock: &Mutex<T>) -> MutexGuard<'_, T> {
    lock.lock().unwrap_or_else(|e| panic!("{}: {e}", poison_msg("mutex")))
}
