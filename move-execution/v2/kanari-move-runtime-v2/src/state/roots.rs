// Copyright (c) KanariNetwork, Inc.
// SPDX-License-Identifier: Apache-2.0

use super::{
    Context, KanariUnwrapExt, MODULE_INDEX_KEY, OBJECT_INDEX_KEY, PACKAGE_INDEX_KEY,
    RUNTIME_STATE_SCHEMA_KEY, RUNTIME_STATE_SCHEMA_VERSION, Result, SmtDiagnostics, StateManager,
    smt,
};
use crate::common::keys::object_key;
use kanari_storage::keys::{
    MODULE_KEY_PREFIX, OBJECT_KEY_PREFIX, OBJECT_LATEST_KEY_PREFIX, OBJECT_VERSIONED_KEY_PREFIX,
    SYSTEM_KEY_PREFIX,
};
use std::collections::BTreeMap;

/// Keys that can survive canonical root retention: `object:`/`system:`
/// entries and every `module:` entry (retention later narrows these to the
/// Package-object keep-set). Filtering at collect time avoids cloning index
/// and `runtime:` bookkeeping values that retention would discard anyway;
/// the retained result is unchanged.
fn root_collect_key(key: &[u8]) -> bool {
    key.starts_with(OBJECT_KEY_PREFIX)
        || key.starts_with(OBJECT_VERSIONED_KEY_PREFIX)
        || key.starts_with(OBJECT_LATEST_KEY_PREFIX)
        || key.starts_with(SYSTEM_KEY_PREFIX)
        || key.starts_with(MODULE_KEY_PREFIX)
        || key == MODULE_INDEX_KEY
}

/// Select the latest committed version of every live object from merged
/// canonical entries (store + overlay).
///
/// Live objects are named by latest-version pointers; the selected entry is
/// emitted under the normalized `object:<id>` SMT key so the root commits
/// the same logical state (and bytes) as the legacy layout. Historical
/// versioned entries without a pointer are excluded. Legacy `object:<id>`
/// records are ignored (legacy fallback removed; DB must be rebuilt/migrated).
/// A dangling pointer is corruption and fails closed.
#[allow(clippy::too_many_lines)]
fn select_latest_canonical_refs<'a>(
    entries: &[(&'a [u8], &'a [u8])],
    normalized_keys: &'a mut Vec<Vec<u8>>,
) -> Result<Vec<(&'a [u8], &'a [u8])>> {
    let mut pointers: BTreeMap<String, u64> = BTreeMap::new();
    let mut versioned: BTreeMap<String, BTreeMap<u64, &'a [u8]>> = BTreeMap::new();
    let mut selected: Vec<(&'a [u8], &'a [u8])> = Vec::new();
    // Malformed-key passthroughs must survive selection so canonical
    // retention fails closed on them instead of silently dropping them.
    let mut passthrough: Vec<(&'a [u8], &'a [u8])> = Vec::new();

    for (key, value) in entries.iter().copied() {
        if let Some(id) = kanari_storage::keys::parse_object_latest_key(key) {
            let version: u64 = bcs::from_bytes(value)
                .with_context(|| format!("Malformed latest pointer for {id}"))?;
            pointers.insert(id, version);
        } else if let Some((id, version)) = kanari_storage::keys::parse_object_versioned_key(key) {
            versioned.entry(id).or_default().insert(version, value);
        } else if key.starts_with(OBJECT_KEY_PREFIX) {
            // Legacy object records are ignored (no fallback).
            continue;
        } else {
            passthrough.push((key, value));
        }
    }

    // Two-pass over the normalized-key storage: push every key first, then
    // borrow them immutably while building the selected refs.
    let key_base = normalized_keys.len();
    let mut pointer_order: Vec<&String> = Vec::with_capacity(pointers.len());
    for (id, version) in &pointers {
        let Some(by_version) = versioned.get(id) else {
            anyhow::bail!(
                "Latest-version pointer for {id} names missing version {version} (no versioned entries for object)"
            );
        };
        if !by_version.contains_key(version) {
            let mut avail: Vec<u64> = by_version.keys().copied().collect();
            avail.sort_unstable();
            anyhow::bail!(
                "Latest-version pointer for {id} names missing version {version} (available versions: {avail:?})"
            );
        }
        pointer_order.push(id);
    }
    for id in &pointer_order {
        normalized_keys.push(object_key(id));
    }
    for (offset, (id, version)) in pointer_order.iter().zip(pointers.values()).enumerate() {
        let bytes = versioned
            .get(*id)
            .and_then(|by_version| by_version.get(version))
            .expect("validated above");
        let key_ref: &'a [u8] = &normalized_keys[key_base + offset];
        selected.push((key_ref, bytes));
    }
    selected.extend(passthrough);
    Ok(selected)
}

fn select_latest_canonical_entries(
    entries: Vec<(Vec<u8>, Vec<u8>)>,
) -> Result<BTreeMap<Vec<u8>, Vec<u8>>> {
    let refs: Vec<(&[u8], &[u8])> =
        entries.iter().map(|(key, value)| (key.as_slice(), value.as_slice())).collect();
    let mut normalized_keys: Vec<Vec<u8>> = Vec::new();
    let selected = select_latest_canonical_refs(&refs, &mut normalized_keys)?;
    Ok(selected.into_iter().map(|(key, value)| (key.to_vec(), value.to_vec())).collect())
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
            let entry_refs: Vec<(&[u8], &[u8])> =
                entries.iter().map(|(k, v)| (k.as_slice(), v.as_slice())).collect();
            let mut normalized_keys: Vec<Vec<u8>> = Vec::new();
            let mut refs = select_latest_canonical_refs(&entry_refs, &mut normalized_keys)?;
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
                    let Some((base_key, base_val)) = base_iter.next() else { break };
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
        let mut normalized_keys: Vec<Vec<u8>> = Vec::new();
        let mut refs = select_latest_canonical_refs(&refs, &mut normalized_keys)?;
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

    /// Ordered page of canonical state-root entries. Latest-version
    /// selection requires the full snapshot, so this filters and truncates it.
    pub fn try_canonical_state_entries_limit(
        &self,
        limit: usize,
        prefix: Option<&[u8]>,
    ) -> Result<Vec<(Vec<u8>, Vec<u8>)>> {
        if limit == 0 {
            return Ok(Vec::new());
        }
        Ok(self
            .try_canonical_state_snapshot()?
            .into_iter()
            .filter(|(key, _)| prefix.is_none_or(|p| key.starts_with(p)))
            .take(limit)
            .collect())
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
        let entries_vec: Vec<(Vec<u8>, Vec<u8>)> = entries.into_iter().collect();
        let mut entries = select_latest_canonical_entries(entries_vec)?;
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
