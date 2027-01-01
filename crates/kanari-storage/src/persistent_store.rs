// Copyright (c) KanariNetwork, Inc.
// SPDX-License-Identifier: Apache-2.0

use anyhow::Result;
use serde::{Serialize, de::DeserializeOwned};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::PathBuf;
use std::sync::{
    Arc, Mutex, MutexGuard, OnceLock, RwLock, RwLockReadGuard, RwLockWriteGuard, Weak,
};

use rocksdb::{DB, IteratorMode, WriteBatch};

/// Custom error type for `PersistentStore` operations
#[derive(Debug)]
pub enum PersistentStoreError {
    RocksDB(rocksdb::Error),
    Serialization(bcs::Error),
    Internal(String),
    Io(std::io::Error),
}

impl std::fmt::Display for PersistentStoreError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::RocksDB(e) => write!(f, "RocksDB error: {e}"),
            Self::Serialization(e) => write!(f, "Serialization error: {e}"),
            Self::Internal(e) => write!(f, "Internal error: {e}"),
            Self::Io(e) => write!(f, "IO error: {e}"),
        }
    }
}

impl std::error::Error for PersistentStoreError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::RocksDB(e) => Some(e),
            Self::Serialization(e) => Some(e),
            Self::Io(e) => Some(e),
            _ => None,
        }
    }
}

impl From<rocksdb::Error> for PersistentStoreError {
    fn from(e: rocksdb::Error) -> Self {
        Self::RocksDB(e)
    }
}

impl From<bcs::Error> for PersistentStoreError {
    fn from(e: bcs::Error) -> Self {
        Self::Serialization(e)
    }
}

impl From<std::io::Error> for PersistentStoreError {
    fn from(e: std::io::Error) -> Self {
        Self::Io(e)
    }
}

/// Type alias for in-memory store to reduce complexity
type MemoryStore = Arc<RwLock<HashMap<Vec<u8>, Vec<u8>>>>;
type RawKeyValue = (Vec<u8>, Vec<u8>);
/// Weak locks keyed by the shared RocksDB handle address.
type DbLockRegistry = OnceLock<Mutex<HashMap<usize, Weak<Mutex<()>>>>>;

/// One genesis lock per shared `RocksDB` handle. `open_or_get_db` returns one
/// `Arc<DB>` for repeated opens of a path, so all wrappers around that DB share
/// this lock without serializing unrelated databases.
static DB_GENESIS_LOCKS: DbLockRegistry = OnceLock::new();

fn genesis_lock_for_db(db: &Arc<DB>) -> Arc<Mutex<()>> {
    db_scoped_lock(&DB_GENESIS_LOCKS, db)
}

/// Read-modify-write index maintenance must be serialized across every
/// `PersistentStore` wrapper opened over the same shared DB handle.
static DB_TRANSACTION_LOCKS: DbLockRegistry = OnceLock::new();

fn transaction_lock_for_db(db: &Arc<DB>) -> Arc<Mutex<()>> {
    db_scoped_lock(&DB_TRANSACTION_LOCKS, db)
}

fn db_scoped_lock(registry: &DbLockRegistry, db: &Arc<DB>) -> Arc<Mutex<()>> {
    let key = Arc::as_ptr(db) as usize;
    let registry = registry.get_or_init(|| Mutex::new(HashMap::new()));
    let mut registry = crate::sync::mutex_lock_or_recover(registry);
    registry.retain(|_, lock| lock.strong_count() > 0);
    if let Some(lock) = registry.get(&key).and_then(Weak::upgrade) {
        return lock;
    }

    let lock = Arc::new(Mutex::new(()));
    registry.insert(key, Arc::downgrade(&lock));
    lock
}

/// Lightweight persistent BCS-backed store for runtime state using `RocksDB`.
#[derive(Debug)]
#[must_use]
pub struct PersistentStore {
    db: Option<Arc<DB>>,
    // Active state column families. Their count is persisted in the DB so a
    // later process cannot route keys differently after a config change.
    state_cf_names: Vec<String>,
    // In-memory store for when RocksDB is not used (e.g. tests, Miri)
    memory_store: Option<MemoryStore>,
    transaction_lock: Arc<Mutex<()>>,
    // Serializes first-time genesis check, initialization, and commit for the
    // underlying database without blocking unrelated databases in this process.
    genesis_init_lock: Arc<Mutex<()>>,
}

impl PersistentStore {
    /// Serialize read-modify-write transactions that maintain secondary indexes.
    pub fn transaction_guard(&self) -> MutexGuard<'_, ()> {
        crate::sync::mutex_lock_or_recover(&self.transaction_lock)
    }

    /// Serialize first-time genesis initialization for this store's database.
    pub fn genesis_init_guard(&self) -> MutexGuard<'_, ()> {
        crate::sync::mutex_lock_or_recover(&self.genesis_init_lock)
    }

    /// Open default store path (same behavior as previous implementation).
    pub fn open_default() -> Result<Self> {
        let db_path = std::env::var("KANARI_STATE_DB").ok().map(PathBuf::from);
        Self::open_with_path(db_path)
    }

    /// Open store using an explicit path (None -> default).
    pub fn open_with_path(path_opt: Option<PathBuf>) -> Result<Self> {
        let (db, shard_count) = crate::movedb::open_or_get_db_with_layout(path_opt)?;
        let state_cf_names = (0..shard_count).map(crate::movedb::state_cf_name).collect();
        let genesis_init_lock = genesis_lock_for_db(&db);
        let transaction_lock = transaction_lock_for_db(&db);
        Ok(Self {
            db: Some(db),
            state_cf_names,
            memory_store: None,
            transaction_lock,
            genesis_init_lock,
        })
    }

    /// Whether this is the in-memory backend (no filesystem/RocksDB).
    pub fn is_in_memory(&self) -> bool {
        self.db.is_none()
    }

    /// Open an in-memory-only store that performs no filesystem operations.
    /// Useful for tests and Miri where disk APIs may be unavailable.
    pub fn open_in_memory() -> Result<Self> {
        Ok(Self {
            db: None,
            state_cf_names: Vec::new(),
            memory_store: Some(Arc::new(RwLock::new(HashMap::new()))),
            transaction_lock: Arc::new(Mutex::new(())),
            genesis_init_lock: Arc::new(Mutex::new(())),
        })
    }

    fn cf_index_for_key(&self, key: &[u8]) -> usize {
        let shard_count = self.state_cf_names.len().max(1);
        // SMT nodes/index metadata and the persisted CF-layout marker must stay
        // in default so `get_db()` consumers (SMT diagnostics/maintenance)
        // still see them. `meta:` is not part of the logical-state view, so it
        // is intentionally not included in `is_internal_key` below.
        if Self::is_internal_key(key) || key.starts_with(b"meta:") {
            return shard_count;
        }
        crate::movedb::shard_index_for_key(key, shard_count)
    }

    fn cf_handle_for_index<'a>(
        &self,
        db: &'a DB,
        index: usize,
    ) -> std::result::Result<std::sync::Arc<rocksdb::BoundColumnFamily<'a>>, PersistentStoreError>
    {
        let name = if index == self.state_cf_names.len().max(1) {
            "default"
        } else {
            self.state_cf_names.get(index).map_or("state_0", String::as_str)
        };
        db.cf_handle(name).ok_or_else(|| {
            PersistentStoreError::Internal(format!("Missing RocksDB column family {name}"))
        })
    }

    fn cf_for_key<'a>(
        &self,
        db: &'a DB,
        key: &[u8],
    ) -> std::result::Result<std::sync::Arc<rocksdb::BoundColumnFamily<'a>>, PersistentStoreError>
    {
        self.cf_handle_for_index(db, self.cf_index_for_key(key))
    }

    fn scan_cf_names(&self) -> Vec<&str> {
        let mut names = Vec::with_capacity(self.state_cf_names.len() + 1);
        names.push("default");
        names.extend(self.state_cf_names.iter().map(String::as_str));
        names
    }

    fn read_memory_store(store: &MemoryStore) -> RwLockReadGuard<'_, HashMap<Vec<u8>, Vec<u8>>> {
        crate::sync::rw_read_or_recover(store)
    }

    fn write_memory_store(store: &MemoryStore) -> RwLockWriteGuard<'_, HashMap<Vec<u8>, Vec<u8>>> {
        crate::sync::rw_write_or_recover(store)
    }

    fn read_raw(&self, key: &[u8]) -> std::result::Result<Option<Vec<u8>>, PersistentStoreError> {
        if let Some(db) = &self.db {
            let cf = self.cf_for_key(db.as_ref(), key)?;
            return Ok(db.get_cf(&cf, key)?);
        }

        if let Some(store) = &self.memory_store {
            return Ok(Self::read_memory_store(store).get(key).cloned());
        }

        Ok(None)
    }

    fn write_raw(
        &self,
        key: &[u8],
        value: Vec<u8>,
    ) -> std::result::Result<(), PersistentStoreError> {
        if let Some(db) = &self.db {
            let cf = self.cf_for_key(db.as_ref(), key)?;
            db.put_cf(&cf, key, value)?;
        } else if let Some(store) = &self.memory_store {
            Self::write_memory_store(store).insert(key.to_vec(), value);
        }
        Ok(())
    }

    /// Save a serializable value under `key`.
    pub fn save<T: Serialize + ?Sized>(
        &self,
        key: &[u8],
        value: &T,
    ) -> std::result::Result<(), PersistentStoreError> {
        let bytes = bcs::to_bytes(value)?;
        self.write_raw(key, bytes)
    }

    /// Whether a raw value exists under `key`, without deserializing it.
    pub fn contains(&self, key: &[u8]) -> std::result::Result<bool, PersistentStoreError> {
        Ok(self.read_raw(key)?.is_some())
    }

    /// Load raw bytes from `key`.
    pub fn load_raw(
        &self,
        key: &[u8],
    ) -> std::result::Result<Option<Vec<u8>>, PersistentStoreError> {
        self.read_raw(key)
    }

    /// Load a deserializable value from `key`.
    pub fn load<T: DeserializeOwned>(
        &self,
        key: &[u8],
    ) -> std::result::Result<Option<T>, PersistentStoreError> {
        match self.read_raw(key)? {
            Some(bytes) => Ok(Some(bcs::from_bytes(&bytes)?)),
            None => Ok(None),
        }
    }

    /// Batch form of [`Self::load`]. Results keep the exact input order, and
    /// each slot carries its own backend/deserialization error so callers can
    /// attribute a failure to the same key they passed in. The `RocksDB` backend
    /// uses one `multi_get` for the whole batch instead of one `get` per key;
    /// the single-key behavior (including fail-closed errors) is unchanged.
    pub fn load_many<T: DeserializeOwned>(
        &self,
        keys: &[Vec<u8>],
    ) -> Vec<std::result::Result<Option<T>, PersistentStoreError>> {
        if keys.is_empty() {
            return Vec::new();
        }
        if let Some(db) = &self.db {
            // Resolve a CF handle once per shard instead of once per key while
            // keeping the exact input order expected by callers.
            let mut handles: Vec<Option<std::sync::Arc<rocksdb::BoundColumnFamily<'_>>>> =
                vec![None; self.state_cf_names.len().max(1) + 1];
            let mut cf_keys: Vec<(std::sync::Arc<rocksdb::BoundColumnFamily<'_>>, &[u8])> =
                Vec::with_capacity(keys.len());
            let mut routing_error = None;
            for key in keys {
                let index = self.cf_index_for_key(key);
                let cf = match &handles[index] {
                    Some(cf) => cf.clone(),
                    None => match self.cf_handle_for_index(db.as_ref(), index) {
                        Ok(cf) => {
                            handles[index] = Some(cf.clone());
                            cf
                        }
                        Err(error) => {
                            if routing_error.is_none() {
                                routing_error = Some(error.to_string());
                            }
                            continue;
                        }
                    },
                };
                cf_keys.push((cf, key.as_slice()));
            }
            if let Some(message) = routing_error {
                return (0..keys.len())
                    .map(|_| Err(PersistentStoreError::Internal(message.clone())))
                    .collect();
            }
            return db
                .multi_get_cf(cf_keys.iter().map(|(cf, k)| (cf, *k)))
                .into_iter()
                .map(|result| match result? {
                    Some(bytes) => Ok(Some(bcs::from_bytes::<T>(&bytes)?)),
                    None => Ok(None),
                })
                .collect();
        }
        if let Some(store) = &self.memory_store {
            let guard = Self::read_memory_store(store);
            return keys
                .iter()
                .map(|key| match guard.get(key) {
                    Some(bytes) => Ok(Some(bcs::from_bytes::<T>(bytes)?)),
                    None => Ok(None),
                })
                .collect();
        }
        (0..keys.len()).map(|_| Ok(None)).collect()
    }

    /// Delete a key from the store.
    pub fn delete(&self, key: &[u8]) -> std::result::Result<(), PersistentStoreError> {
        if let Some(db) = &self.db {
            let cf = self.cf_for_key(db.as_ref(), key)?;
            db.delete_cf(&cf, key)?;
        } else if let Some(store) = &self.memory_store {
            Self::write_memory_store(store).remove(key);
        }
        Ok(())
    }

    /// Return a stable snapshot of logical state entries, excluding SMT
    /// internals and the persisted CF-layout marker. Merging through a
    /// `BTreeMap` keeps the byte-sorted order used by canonical root recompute.
    pub fn logical_entries(&self) -> std::result::Result<Vec<RawKeyValue>, PersistentStoreError> {
        self.logical_entries_filtered(|_| true)
    }

    /// Like [`Self::logical_entries`], but only keys accepted by `keep` are
    /// materialized: dropped keys are skipped before their values are cloned
    /// out of the backend. The output remains byte-sorted with the same
    /// routed-copy-wins merge semantics; callers that retain/filter further
    /// (canonical state-root collection) use this to avoid cloning index and
    /// bookkeeping values that will be discarded anyway.
    pub fn logical_entries_filtered(
        &self,
        keep: impl Fn(&[u8]) -> bool,
    ) -> std::result::Result<Vec<RawKeyValue>, PersistentStoreError> {
        let mut entries = Vec::new();

        if let Some(db) = &self.db {
            // Default CF first: a stale key still present there must lose to
            // the routed copy in a state CF.
            let mut merged: BTreeMap<Vec<u8>, Vec<u8>> = BTreeMap::new();
            for cf_name in self.scan_cf_names() {
                let Some(cf) = db.cf_handle(cf_name) else {
                    continue;
                };
                for item in db.iterator_cf(&cf, IteratorMode::Start) {
                    let (key, value) = item?;
                    if Self::is_internal_key(&key) || !keep(&key) {
                        continue;
                    }
                    merged.insert(key.to_vec(), value.to_vec());
                }
            }
            entries.extend(merged);
        } else if let Some(store) = &self.memory_store {
            let guard = Self::read_memory_store(store);
            entries.reserve(guard.len());
            entries.extend(
                guard
                    .iter()
                    .filter(|(key, _)| !Self::is_internal_key(key) && keep(key))
                    .map(|(key, value)| (key.clone(), value.clone())),
            );
        }

        // Keys are unique (HashMap / merged BTreeMap), so unstable sort is exact.
        entries.sort_unstable_by(|a, b| a.0.cmp(&b.0));
        Ok(entries)
    }

    /// Bounded page of logical entries at or after `after` (exclusive) with
    /// `prefix`, in byte order. Unlike [`Self::logical_entries_filtered`] this
    /// never materializes the whole state: each column family is read at most
    /// `limit` matching entries from the start cursor, then the bounded
    /// per-CF results are merged.
    pub fn logical_entries_page_filtered(
        &self,
        prefix: &[u8],
        after: Option<&[u8]>,
        limit: usize,
        keep: impl Fn(&[u8]) -> bool,
    ) -> std::result::Result<Vec<RawKeyValue>, PersistentStoreError> {
        if limit == 0 {
            return Ok(Vec::new());
        }
        let mut start = match after {
            Some(key) => {
                let mut next = key.to_vec();
                next.push(0);
                next
            }
            None => prefix.to_vec(),
        };
        if start.as_slice() < prefix {
            start = prefix.to_vec();
        }

        // Later column families win on a duplicate key, matching the merge
        // order of `logical_entries_filtered` (routed copy beats stale default).
        let mut merged: std::collections::BTreeMap<Vec<u8>, Vec<u8>> =
            std::collections::BTreeMap::new();
        if let Some(db) = &self.db {
            for cf_name in self.scan_cf_names() {
                let Some(cf) = db.cf_handle(cf_name) else {
                    continue;
                };
                let mut taken = 0usize;
                for item in
                    db.iterator_cf(&cf, IteratorMode::From(&start, rocksdb::Direction::Forward))
                {
                    let (key, value) = item?;
                    if !key.starts_with(prefix) {
                        break;
                    }
                    if Self::is_internal_key(&key) || !keep(&key) {
                        continue;
                    }
                    merged.insert(key.to_vec(), value.to_vec());
                    taken += 1;
                    if taken >= limit {
                        break;
                    }
                }
            }
        } else if let Some(store) = &self.memory_store {
            // The in-memory backend is a `HashMap` (test/Miri only), so keep a
            // bounded ordered window instead of materializing every match.
            let guard = Self::read_memory_store(store);
            for (key, value) in guard.iter() {
                if !key.starts_with(prefix) || key.as_slice() < start.as_slice() {
                    continue;
                }
                if Self::is_internal_key(key) || !keep(key) {
                    continue;
                }
                merged.insert(key.clone(), value.clone());
                if merged.len() > limit {
                    merged.pop_last();
                }
            }
        }

        Ok(merged.into_iter().take(limit).collect())
    }

    /// List sorted, deduplicated logical keys with `prefix` without cloning
    /// their values. Keys are routed across column families by hash, so
    /// every CF is probed with a forward iterator starting at `prefix` and
    /// stopped at the first non-matching key. Used to enumerate canonical
    /// objects independently of the derived `object_index`.
    pub fn list_keys_with_prefix(
        &self,
        prefix: &[u8],
    ) -> std::result::Result<Vec<Vec<u8>>, PersistentStoreError> {
        let mut keys: BTreeSet<Vec<u8>> = BTreeSet::new();
        if let Some(db) = &self.db {
            for cf_name in self.scan_cf_names() {
                let Some(cf) = db.cf_handle(cf_name) else {
                    continue;
                };
                let iter =
                    db.iterator_cf(&cf, IteratorMode::From(prefix, rocksdb::Direction::Forward));
                for item in iter {
                    let (key, _) = item?;
                    if !key.starts_with(prefix) {
                        break;
                    }
                    if !Self::is_internal_key(&key) {
                        keys.insert(key.to_vec());
                    }
                }
            }
        } else if let Some(store) = &self.memory_store {
            let guard = Self::read_memory_store(store);
            keys.extend(
                guard
                    .keys()
                    .filter(|key| key.starts_with(prefix) && !Self::is_internal_key(key))
                    .cloned(),
            );
        }
        Ok(keys.into_iter().collect())
    }

    /// Like [`Self::list_keys_with_prefix`] but includes internal keys.
    /// Maintenance namespaces (e.g. `meta:`) are stored in the same CFs and
    /// must remain enumerable by the code that owns them.
    pub fn list_raw_keys_with_prefix(
        &self,
        prefix: &[u8],
    ) -> std::result::Result<Vec<Vec<u8>>, PersistentStoreError> {
        let mut keys: BTreeSet<Vec<u8>> = BTreeSet::new();
        if let Some(db) = &self.db {
            for cf_name in self.scan_cf_names() {
                let Some(cf) = db.cf_handle(cf_name) else {
                    continue;
                };
                let iter =
                    db.iterator_cf(&cf, IteratorMode::From(prefix, rocksdb::Direction::Forward));
                for item in iter {
                    let (key, _) = item?;
                    if !key.starts_with(prefix) {
                        break;
                    }
                    keys.insert(key.to_vec());
                }
            }
        } else if let Some(store) = &self.memory_store {
            let guard = Self::read_memory_store(store);
            keys.extend(guard.keys().filter(|key| key.starts_with(prefix)).cloned());
        }
        Ok(keys.into_iter().collect())
    }

    /// Check whether any key exists with the given byte prefix, without
    /// materializing all matching entries. Every CF is probed because keys are
    /// routed by hash rather than by prefix.
    pub fn has_prefix(&self, prefix: &[u8]) -> std::result::Result<bool, PersistentStoreError> {
        if let Some(db) = &self.db {
            for cf_name in self.scan_cf_names() {
                let Some(cf) = db.cf_handle(cf_name) else {
                    continue;
                };
                let mut iter =
                    db.iterator_cf(&cf, IteratorMode::From(prefix, rocksdb::Direction::Forward));
                match iter.next() {
                    Some(Ok((key, _))) if key.starts_with(prefix) => return Ok(true),
                    // Sorted iterator: a non-matching first key means no later
                    // key in this CF can match either.
                    Some(Ok(_)) | None => {}
                    // Never report an I/O error as "prefix absent": callers
                    // may initialize state based on absence.
                    Some(Err(error)) => return Err(error.into()),
                }
            }
            Ok(false)
        } else if let Some(store) = &self.memory_store {
            let guard = Self::read_memory_store(store);
            Ok(guard.keys().any(|k| k.starts_with(prefix)))
        } else {
            Ok(false)
        }
    }

    /// Returns `true` if any logical (non-internal) entry exists, without
    /// dumping the entire store. Stops at the first qualifying key.
    pub fn has_any_logical_entry(&self) -> std::result::Result<bool, PersistentStoreError> {
        if let Some(db) = &self.db {
            for cf_name in self.scan_cf_names() {
                let Some(cf) = db.cf_handle(cf_name) else {
                    continue;
                };
                for item in db.iterator_cf(&cf, IteratorMode::Start) {
                    let (key, _) = item?;
                    if !Self::is_internal_key(&key) {
                        return Ok(true);
                    }
                }
            }
            Ok(false)
        } else if let Some(store) = &self.memory_store {
            let guard = Self::read_memory_store(store);
            Ok(guard.keys().any(|k| !Self::is_internal_key(k)))
        } else {
            Ok(false)
        }
    }

    /// Apply owned raw state changes, moving values into the in-memory backend
    /// instead of cloning the whole checkpoint overlay.
    pub fn apply_raw_changes_owned(
        &self,
        updates: Vec<(Vec<u8>, Vec<u8>)>,
        deletes: Vec<Vec<u8>>,
    ) -> std::result::Result<(), PersistentStoreError> {
        if self.db.is_some() {
            return self.apply_raw_changes(&updates, &deletes);
        }
        if let Some(store) = &self.memory_store {
            let mut guard = Self::write_memory_store(store);
            for (key, value) in updates {
                guard.insert(key, value);
            }
            for key in deletes {
                guard.remove(&key);
            }
        }
        Ok(())
    }

    /// Like [`Self::apply_raw_changes_owned`], but fsyncs the RocksDB WAL
    /// before returning. Checkpoint commits must survive power loss: an
    /// acknowledged commit that lives only in the page cache is lost.
    pub fn apply_raw_changes_owned_synced(
        &self,
        updates: Vec<(Vec<u8>, Vec<u8>)>,
        deletes: Vec<Vec<u8>>,
    ) -> std::result::Result<(), PersistentStoreError> {
        if let Some(db) = &self.db {
            let mut batch = WriteBatch::default();
            self.stage_raw_changes_in_batch(&mut batch, &updates, &deletes)?;
            let mut options = rocksdb::WriteOptions::default();
            options.set_sync(true);
            db.write_opt(batch, &options)?;
            return Ok(());
        }
        self.apply_raw_changes_owned(updates, deletes)
    }

    /// Apply raw state key updates/deletes atomically where the backend supports it.
    pub fn apply_raw_changes(
        &self,
        updates: &[(Vec<u8>, Vec<u8>)],
        deletes: &[Vec<u8>],
    ) -> std::result::Result<(), PersistentStoreError> {
        if let Some(db) = &self.db {
            let mut batch = WriteBatch::default();
            self.stage_raw_changes_in_batch(&mut batch, updates, deletes)?;
            db.write(batch)?;
        } else if let Some(store) = &self.memory_store {
            let mut guard = Self::write_memory_store(store);
            for (key, value) in updates {
                guard.insert(key.clone(), value.clone());
            }
            for key in deletes {
                guard.remove(key);
            }
        }
        Ok(())
    }

    /// Stage routed key updates/deletes into a caller-owned batch. This lets
    /// `commit.rs` keep state keys and SMT nodes in the same atomic `RocksDB`
    /// write while each state key goes to its own column family.
    pub fn stage_raw_changes_in_batch(
        &self,
        batch: &mut WriteBatch,
        updates: &[(Vec<u8>, Vec<u8>)],
        deletes: &[Vec<u8>],
    ) -> std::result::Result<(), PersistentStoreError> {
        let Some(db) = &self.db else {
            return Ok(());
        };
        // Resolve each CF handle once instead of once per key. Input order is
        // preserved, so repeated keys keep the same last-write-wins result and
        // the batch contains byte-identical entries.
        let mut handles: Vec<Option<std::sync::Arc<rocksdb::BoundColumnFamily<'_>>>> =
            vec![None; self.state_cf_names.len().max(1) + 1];
        for (key, value) in updates {
            let index = self.cf_index_for_key(key);
            let cf = if let Some(cf) = &handles[index] {
                cf.clone()
            } else {
                let cf = self.cf_handle_for_index(db.as_ref(), index)?;
                handles[index] = Some(cf.clone());
                cf
            };
            batch.put_cf(&cf, key, value);
        }
        for key in deletes {
            let index = self.cf_index_for_key(key);
            let cf = if let Some(cf) = &handles[index] {
                cf.clone()
            } else {
                let cf = self.cf_handle_for_index(db.as_ref(), index)?;
                handles[index] = Some(cf.clone());
                cf
            };
            batch.delete_cf(&cf, key);
        }
        Ok(())
    }

    /// Expose underlying `RocksDB` instance for other components (e.g. SMT)
    pub fn get_db(&self) -> Option<Arc<DB>> {
        self.db.clone()
    }

    /// Flush pending `RocksDB` writes before a node snapshot or clean shutdown.
    pub fn flush(&self) -> std::result::Result<(), PersistentStoreError> {
        if let Some(db) = &self.db {
            for cf_name in self.scan_cf_names() {
                if let Some(cf) = db.cf_handle(cf_name) {
                    db.flush_cf(&cf)?;
                }
            }
        }
        Ok(())
    }

    /// Request a full-range compaction. This only reclaims obsolete `RocksDB`
    /// versions; it never prunes canonical blockchain keys.
    pub fn compact(&self) {
        if let Some(db) = &self.db {
            for cf_name in self.scan_cf_names() {
                if let Some(cf) = db.cf_handle(cf_name) {
                    db.compact_range_cf::<&[u8], &[u8]>(&cf, None, None);
                }
            }
        }
    }

    /// Read a `RocksDB` string property for benchmark/operational diagnostics.
    /// The default CF report is kept as the representative string snapshot;
    /// per-CF counters are exposed through `rocksdb_int_property`.
    pub fn rocksdb_property(
        &self,
        name: &str,
    ) -> std::result::Result<Option<String>, PersistentStoreError> {
        let Some(db) = &self.db else {
            return Ok(None);
        };
        Ok(db.property_value(name)?)
    }

    /// Read a `RocksDB` integer property for benchmark/operational diagnostics.
    /// Counters are summed across the active CFs so sharding does not hide
    /// memtable/compaction pressure in non-default column families.
    pub fn rocksdb_int_property(
        &self,
        name: &str,
    ) -> std::result::Result<Option<u64>, PersistentStoreError> {
        let Some(db) = &self.db else {
            return Ok(None);
        };
        let mut total: Option<u64> = None;
        for cf_name in self.scan_cf_names() {
            let Some(cf) = db.cf_handle(cf_name) else {
                continue;
            };
            if let Some(value) = db.property_int_value_cf(&cf, name)? {
                let slot = total.get_or_insert(0);
                *slot = (*slot).saturating_add(value);
            }
        }
        Ok(total)
    }

    fn is_internal_key(key: &[u8]) -> bool {
        // `meta:` holds maintenance/protocol markers, never canonical state.
        Self::is_internal_smt_key(key)
            || key.starts_with(b"meta:")
            || key == crate::movedb::STATE_CF_SHARD_COUNT_KEY
    }

    fn is_internal_smt_key(key: &[u8]) -> bool {
        key.starts_with(b"n:") || key.starts_with(b"d:")
    }

    #[allow(clippy::type_complexity)]
    fn collect_versioned_object_index(
        entries: &[(Vec<u8>, Vec<u8>)],
    ) -> anyhow::Result<(
        std::collections::BTreeMap<String, u64>,
        std::collections::BTreeMap<String, Vec<u64>>,
    )> {
        use std::collections::BTreeMap;
        let mut latest: BTreeMap<String, u64> = BTreeMap::new();
        let mut versions: BTreeMap<String, Vec<u64>> = BTreeMap::new();
        for (key, value) in entries {
            if let Some(id) = crate::keys::parse_object_latest_key(key) {
                latest.insert(id, bcs::from_bytes::<u64>(value)?);
            } else if let Some((id, version)) = crate::keys::parse_object_versioned_key(key) {
                versions.entry(id).or_default().push(version);
            }
        }
        Ok((latest, versions))
    }

    /// Retention selection for one object: keep the latest-pointer version
    /// plus the newest `keep_history` older versions. An object with no
    /// pointer is deleted: its newest version(s) are kept for audit. The
    /// pointed-to version is never selected for deletion.
    ///
    /// If the latest pointer names a version not present in the scanned set,
    /// pruning is skipped for that object (fail-safe): deleting anything
    /// could worsen an already-inconsistent state.
    fn retention_deletes(
        canonical_id: &str,
        latest: Option<u64>,
        versions: &mut Vec<u64>,
        keep_history: usize,
    ) -> Vec<Vec<u8>> {
        versions.sort_unstable();
        versions.dedup();
        let keep: std::collections::BTreeSet<u64> = match latest {
            Some(latest_version) => {
                // Fail-safe: pointer targets a version not present in the
                // scanned entries. Do not delete anything for this object.
                if versions.binary_search(&latest_version).is_err() {
                    return Vec::new();
                }
                let mut keep: std::collections::BTreeSet<u64> = versions
                    .iter()
                    .rev()
                    .filter(|v| **v != latest_version)
                    .take(keep_history)
                    .copied()
                    .collect();
                keep.insert(latest_version);
                keep
            }
            // Deleted object: keep its newest `keep_history.max(1)` versions
            // so the final deleted state stays auditable/readable.
            None => versions.iter().rev().take(keep_history.max(1)).copied().collect(),
        };
        versions
            .iter()
            .filter(|v| !keep.contains(v))
            .map(|v| crate::keys::object_versioned_key(canonical_id, *v))
            .collect()
    }

    /// Prune old versioned object entries, keeping latest pointer version and
    /// `keep_history` older versions. Never deletes latest. Objects without
    /// a latest pointer (deleted) keep their newest version(s) for audit.
    pub fn prune_object_versions(
        &self,
        object_id: &str,
        keep_history: usize,
    ) -> anyhow::Result<usize> {
        let started = std::time::Instant::now();
        let Some(canonical_id) = kanari_types::object::canonical_object_id(object_id) else {
            return Ok(0);
        };
        let entries = self.logical_entries_filtered(crate::keys::is_object_key_family)?;
        let (latest_map, versions_map) = Self::collect_versioned_object_index(&entries)?;
        let latest = latest_map.get(&canonical_id).copied();
        let mut versions: Vec<u64> = versions_map.get(&canonical_id).cloned().unwrap_or_default();
        let deletes = Self::retention_deletes(&canonical_id, latest, &mut versions, keep_history);
        let count = deletes.len();
        if !deletes.is_empty() {
            self.apply_raw_changes(&[], &deletes)?;
        }
        if count > 0 {
            metrics::counter(
                "kanari_storage_pruned_object_versions_total",
                "Versioned object blobs deleted by storage retention pruning",
            )
            .inc_by(count as u64);
        }
        metrics::observe_duration(
            &metrics::histogram(
                "kanari_storage_prune_object_versions_seconds",
                "Storage prune_object_versions latency in seconds",
                metrics::latency_buckets(),
            ),
            started,
        );
        Ok(count)
    }

    /// Single-scan GC over every versioned object: prune each object's
    /// history to latest + `keep_history`, including history left behind by
    /// deleted objects (no latest pointer). Returns entries deleted.
    pub fn prune_all_object_versions(&self, keep_history: usize) -> anyhow::Result<usize> {
        let started = std::time::Instant::now();
        let entries = self.logical_entries_filtered(crate::keys::is_object_key_family)?;
        let (latest, versions) = Self::collect_versioned_object_index(&entries)?;
        let mut deletes: Vec<Vec<u8>> = Vec::new();
        for (id, mut object_versions) in versions {
            deletes.extend(Self::retention_deletes(
                &id,
                latest.get(&id).copied(),
                &mut object_versions,
                keep_history,
            ));
        }
        let count = deletes.len();
        for chunk in deletes.chunks(1024) {
            self.apply_raw_changes(&[], chunk)?;
        }
        if count > 0 {
            metrics::counter(
                "kanari_storage_pruned_object_versions_total",
                "Versioned object blobs deleted by storage retention pruning",
            )
            .inc_by(count as u64);
        }
        metrics::observe_duration(
            &metrics::histogram(
                "kanari_storage_prune_all_object_versions_seconds",
                "Storage prune_all_object_versions (GC scan) latency in seconds",
                metrics::latency_buckets(),
            ),
            started,
        );
        Ok(count)
    }
}

#[cfg(test)]
#[path = "persistent_store_tests.rs"]
mod tests;
