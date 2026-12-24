// Copyright (c) KanariNetwork, Inc.
// SPDX-License-Identifier: Apache-2.0

use anyhow::{Context, Result};
use once_cell::sync::Lazy;
use rocksdb::{DB, Options};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, Weak};

static OPEN_DATABASES: Lazy<Mutex<HashMap<PathBuf, Weak<DB>>>> =
    Lazy::new(|| Mutex::new(HashMap::new()));

fn default_smt_db_path() -> PathBuf {
    if let Ok(s) = std::env::var("KANARI_SMT_DB_PATH") {
        let trimmed = s.trim();
        if !trimmed.is_empty() {
            return PathBuf::from(trimmed);
        }
    }
    // Keep the SMT DB separate but NOT in the shared temp directory: that
    // path is world-writable and shared by every process/user on the host.
    if let Ok(state_db) = std::env::var("KANARI_STATE_DB") {
        let state_db = state_db.trim();
        if !state_db.is_empty() {
            let path = PathBuf::from(state_db);
            let file_name = path.file_name().and_then(|s| s.to_str()).unwrap_or("kanari-db");
            return path.with_file_name(format!("{file_name}-smt"));
        }
    }
    let home = std::env::var("HOME")
        .or_else(|_| std::env::var("USERPROFILE"))
        .unwrap_or_else(|_| ".".to_string());
    PathBuf::from(home).join(".kanari").join("db").join("kanari-db-smt")
}

fn resolve_smt_db_path(path_opt: Option<PathBuf>) -> PathBuf {
    match path_opt {
        Some(path) => {
            // If caller passes the Move/state DB path, derive a sibling SMT DB path.
            let file_name = path.file_name().and_then(|s| s.to_str()).unwrap_or("kanari-db");
            if file_name.ends_with("-smt") {
                path
            } else {
                path.with_file_name(format!("{file_name}-smt"))
            }
        }
        None => default_smt_db_path(),
    }
}

/// Open or reuse the SMT-only RocksDB instance.
/// This is intentionally separate from the Move/state DB.
pub fn open_or_get_db(path_opt: Option<PathBuf>) -> Result<Arc<DB>> {
    let path = resolve_smt_db_path(path_opt);

    let mut registry = OPEN_DATABASES.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    if let Some(existing) = registry.get(&path).and_then(Weak::upgrade) {
        return Ok(existing);
    }

    std::fs::create_dir_all(path.parent().unwrap_or_else(|| std::path::Path::new(".")))
        .context("Failed to create SMT RocksDB parent directory")?;

    let mut opts = Options::default();
    opts.create_if_missing(true);
    opts.set_max_open_files(256);
    opts.set_keep_log_file_num(5);
    opts.set_max_total_wal_size(64 * 1024 * 1024);
    opts.set_write_buffer_size(64 * 1024 * 1024);

    let db = DB::open(&opts, &path)
        .with_context(|| format!("Failed to open SMT RocksDB at {}", path.display()))?;
    let db = Arc::new(db);
    registry.insert(path, Arc::downgrade(&db));
    Ok(db)
}
