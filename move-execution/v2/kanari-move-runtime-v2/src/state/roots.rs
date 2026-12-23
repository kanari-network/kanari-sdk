// Copyright (c) KanariNetwork, Inc.
// SPDX-License-Identifier: Apache-2.0

use super::{
    Context, KanariUnwrapExt, MODULE_INDEX_KEY, OBJECT_INDEX_KEY, PACKAGE_INDEX_KEY,
    RUNTIME_STATE_SCHEMA_KEY, RUNTIME_STATE_SCHEMA_VERSION, Result, SmtDiagnostics, StateManager,
    smt,
};
use kanari_storage::keys::{MODULE_KEY_PREFIX, OBJECT_KEY_PREFIX, SYSTEM_KEY_PREFIX};
use std::collections::BTreeMap;

/// Keys that can survive canonical root retention: `object:`/`system:`
/// entries and every `module:` entry (retention later narrows these to the
/// Package-object keep-set). Filtering at collect time avoids cloning index
/// and `runtime:` bookkeeping values that retention would discard anyway;
/// the retained result is unchanged.
fn root_collect_key(key: &[u8]) -> bool {
    key.starts_with(OBJECT_KEY_PREFIX)
        || key.starts_with(SYSTEM_KEY_PREFIX)
        || key.starts_with(MODULE_KEY_PREFIX)
        || key == MODULE_INDEX_KEY
}

impl StateManager {
    /// Runtime state diagnostics (SMT DB is owned by `crates/smt`, not runtime-v2).
    pub fn smt_diagnostics(&self, audit: bool) -> Result<SmtDiagnostics> {
        let root = self.try_compute_state_root()?;
        let effective_root = hex::encode(&root);
        let runtime_schema_version =
            self.store.load::<u32>(RUNTIME_STATE_SCHEMA_KEY).unwrap_or(None);
        let overlay_entries = self.overlay.len();
        let overlay_updates = self.overlay.values().filter(|v| v.is_some()).count();
        let overlay_deletes = overlay_entries.saturating_sub(overlay_updates);
        let canonical_membership_changed = self.overlay.iter().any(|(key, value)| {
            (key == OBJECT_INDEX_KEY
                || key == MODULE_INDEX_KEY
                || key == PACKAGE_INDEX_KEY
                || key.starts_with(OBJECT_KEY_PREFIX)
                || key.starts_with(MODULE_KEY_PREFIX))
                && (value.is_some() || self.store_has_persisted_key(key))
        });
        Ok(SmtDiagnostics {
            enabled: false,
            persisted_root: None,
            effective_root,
            overlay_entries,
            overlay_updates,
            overlay_deletes,
            canonical_membership_changed,
            runtime_schema_version,
            expected_runtime_schema_version: RUNTIME_STATE_SCHEMA_VERSION,
            audit_requested: audit,
            audit_performed: false,
            persisted_leaf_count: None,
            consistent: None,
            consistency_error: None,
        })
    }

    /// Check if the store has a persisted value for the given key.
    fn store_has_persisted_key(&self, key: &[u8]) -> bool {
        self.store.load_raw(key).ok().flatten().is_some()
    }

    /// Compute SMT state root from the full canonical state view.
    pub fn try_compute_state_root(&self) -> Result<Vec<u8>> {
        let profile = crate::config::RuntimeConfig::get().state_root_profile;
        let profile_started_at = std::time::Instant::now();
        if self.overlay.is_empty() {
            let entries = self
                .store
                .logical_entries_filtered(root_collect_key)
                .context("Failed to read canonical state entries")?;
            let collected_at = std::time::Instant::now();
            let mut refs: Vec<(&[u8], &[u8])> =
                entries.iter().map(|(k, v)| (k.as_slice(), v.as_slice())).collect();
            Self::retain_canonical_state_root_entries_refs(&mut refs)?;
            let retained_at = std::time::Instant::now();
            let root = smt::compute_sparse_root_refs(&refs).to_vec();
            if profile {
                eprintln!(
                    "state root profile: entries={} collect={:.6}s retain={:.6}s sparse={:.6}s total={:.6}s",
                    refs.len(),
                    collected_at.duration_since(profile_started_at).as_secs_f64(),
                    retained_at.duration_since(collected_at).as_secs_f64(),
                    std::time::Instant::now().duration_since(retained_at).as_secs_f64(),
                    profile_started_at.elapsed().as_secs_f64(),
                );
            }
            return Ok(root);
        }

        // `logical_entries` is key-sorted and `overlay` is a BTreeMap, so merge
        // the two sorted streams directly instead of rebuilding a BTreeMap.
        // Entries are borrowed from the store snapshot and the overlay
        // (no per-entry value clones); retention and hashing read through
        // the same slices the owned merge used to materialize.
        let base_entries = self
            .store
            .logical_entries_filtered(root_collect_key)
            .context("Failed to read canonical state entries")?;
        let mut refs: Vec<(&[u8], &[u8])> =
            Vec::with_capacity(base_entries.len() + self.overlay.len());
        let mut base_iter = base_entries.iter().peekable();
        for (key, val_opt) in self.overlay.iter() {
            if !root_collect_key(key) {
                continue;
            }
            while let Some((base_key, _)) = base_iter.peek() {
                if base_key.as_slice() < key.as_slice() {
                    let (base_key, base_val) = base_iter.next().expect("peeked entry");
                    refs.push((base_key.as_slice(), base_val.as_slice()));
                } else {
                    break;
                }
            }
            match base_iter.peek() {
                Some((base_key, _)) if base_key.as_slice() == key.as_slice() => {
                    base_iter.next();
                    if let Some(val) = val_opt {
                        refs.push((key.as_slice(), val.as_slice()));
                    }
                }
                _ => {
                    if let Some(val) = val_opt {
                        refs.push((key.as_slice(), val.as_slice()));
                    }
                }
            }
        }
        refs.extend(base_iter.map(|(k, v)| (k.as_slice(), v.as_slice())));
        let merged_at = std::time::Instant::now();
        Self::retain_canonical_state_root_entries_refs(&mut refs)?;
        let retained_at = std::time::Instant::now();
        let root = smt::compute_sparse_root_refs(&refs).to_vec();
        if profile {
            eprintln!(
                "state root profile: entries={} collect_merge={:.6}s retain={:.6}s sparse={:.6}s total={:.6}s",
                refs.len(),
                merged_at.duration_since(profile_started_at).as_secs_f64(),
                retained_at.duration_since(merged_at).as_secs_f64(),
                std::time::Instant::now().duration_since(retained_at).as_secs_f64(),
                profile_started_at.elapsed().as_secs_f64(),
            );
        }
        Ok(root)
    }

    /// Compute SMT state root from the full canonical state view.
    #[must_use]
    pub fn compute_state_root(&self) -> Vec<u8> {
        self.try_compute_state_root().invariant("state root must be computable")
    }

    /// Bounded, ordered page of canonical state-root entries.
    ///
    /// Reads at most a bounded number of entries per storage column family and
    /// stops as soon as `limit` retained entries are found. With a non-empty
    /// execution overlay it falls back to the full snapshot (the overlay is
    /// execution-local and absent on RPC read paths).
    pub fn try_canonical_state_entries_limit(
        &self,
        limit: usize,
        prefix: Option<&[u8]>,
    ) -> Result<Vec<(Vec<u8>, Vec<u8>)>> {
        if limit == 0 {
            return Ok(Vec::new());
        }
        if !self.overlay.is_empty() {
            return Ok(self
                .try_canonical_state_snapshot()?
                .into_iter()
                .filter(|(key, _)| prefix.is_none_or(|p| key.starts_with(p)))
                .take(limit)
                .collect());
        }

        let module_keep = self.canonical_module_keep_keys_from_packages()?;
        let prefix = prefix.unwrap_or(b"");
        let page_size = limit.saturating_mul(2).max(64);
        let mut out = Vec::with_capacity(limit);
        let mut after: Option<Vec<u8>> = None;
        loop {
            let page = self.store.logical_entries_page_filtered(
                prefix,
                after.as_deref(),
                page_size,
                root_collect_key,
            )?;
            if page.is_empty() {
                break;
            }
            for (key, value) in page {
                after = Some(key.clone());
                if !Self::is_canonical_state_root_key(&key) && !module_keep.contains(&key) {
                    continue;
                }
                out.push((key, value));
                if out.len() == limit {
                    return Ok(out);
                }
            }
        }
        Ok(out)
    }

    /// Module keys covered by canonical `Package` objects. Derived from the
    /// package index instead of a full state scan, so paging stays bounded.
    fn canonical_module_keep_keys_from_packages(&self) -> Result<ahash::AHashSet<Vec<u8>>> {
        use kanari_types::package::{Package, PackageModule};
        let mut keep = ahash::AHashSet::new();
        for (id, object) in self.get_objects_by_type(&PackageModule::type_tag())? {
            let package = bcs::from_bytes::<Package>(&object.data)
                .with_context(|| format!("Malformed Package object {id}"))?;
            for name in &package.modules {
                keep.insert(crate::common::keys::module_key(&package.publisher, name).into_bytes());
            }
        }
        Ok(keep)
    }

    /// Return a stable snapshot of canonical state-root entries.
    pub fn try_canonical_state_snapshot(&self) -> Result<BTreeMap<Vec<u8>, Vec<u8>>> {
        let mut entries: BTreeMap<Vec<u8>, Vec<u8>> = self
            .store
            .logical_entries_filtered(root_collect_key)
            .context("Failed to read canonical state entries")?
            .into_iter()
            .collect();

        if !self.overlay.is_empty() {
            for (key, val_opt) in self.overlay.iter() {
                if !root_collect_key(key) {
                    continue;
                }
                if let Some(val) = val_opt {
                    entries.insert(key.clone(), val.clone());
                } else {
                    entries.remove(key.as_slice());
                }
            }
        }
        Self::retain_canonical_state_root_entries(&mut entries)?;
        Ok(entries)
    }

    /// Return a stable snapshot of canonical state-root entries.
    #[must_use]
    pub fn canonical_state_snapshot(&self) -> BTreeMap<Vec<u8>, Vec<u8>> {
        self.try_canonical_state_snapshot().invariant("state snapshot must be readable")
    }

    /// Return the number of owners in the canonical state.
    pub fn try_owner_count(&self) -> Result<usize> {
        let owners = self.load_owner_index_ids()?;
        Ok(owners.len())
    }

    // Return the number of owners in the canonical state.
    #[must_use]
    pub fn owner_count(&self) -> usize {
        self.try_owner_count().invariant("owner count index must be readable")
    }
}
