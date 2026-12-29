// Copyright (c) KanariNetwork, Inc.
// SPDX-License-Identifier: Apache-2.0

//! Live-object collection for derived-index recomputation.

use move_core_types::account_address::AccountAddress;
use rayon::prelude::*;

use kanari_storage::keys::OBJECT_KEY_PREFIX;

use super::{Context, Result, StateManager, StoredObject};

/// Decode one `object:` entry into `(canonical_id, value)` where a `None`
/// value is an overlay tombstone. Store entries pass `strict_utf8 = true`
/// (non-UTF-8 ids fail closed); overlay entries skip them, matching
/// `storage::state_view::live_objects`.
fn decode_live_object_entry(
    key: &[u8],
    value: Option<&[u8]>,
    strict_utf8: bool,
) -> Result<Option<(String, Option<StoredObject>)>> {
    let Some(raw_id) = key.strip_prefix(OBJECT_KEY_PREFIX) else {
        return Ok(None);
    };
    let raw_id = match (std::str::from_utf8(raw_id), strict_utf8) {
        (Ok(raw_id), _) => raw_id,
        (Err(error), true) => {
            return Err(error).context("Canonical object key contains a non-UTF-8 id");
        }
        (Err(_), false) => return Ok(None),
    };
    let Some(id) = kanari_types::object::canonical_object_id(raw_id) else {
        return Ok(None);
    };
    let object = match value {
        Some(bytes) => {
            Some(bcs::from_bytes(bytes).with_context(|| format!("Malformed object record {id}"))?)
        }
        None => None,
    };
    Ok(Some((id, object)))
}

/// Owner addresses named by `prefix || owner[32]` keys in `wanted`.
pub(super) fn wanted_owner_addresses(
    wanted: &ahash::AHashSet<Vec<u8>>,
    prefix: &[u8],
) -> ahash::AHashSet<AccountAddress> {
    wanted
        .iter()
        .filter_map(|key| key.strip_prefix(prefix))
        .filter_map(|bytes| <[u8; 32]>::try_from(bytes).ok())
        .filter_map(|bytes| AccountAddress::from_bytes(bytes).ok())
        .collect()
}

impl StateManager {
    /// Live objects from the persistent store, with overlay writes and
    /// deletions applied, as a vector sorted by canonical id.
    ///
    /// Semantics match `storage::state_view::live_objects` exactly (same
    /// skip/error rules, last write per canonical id wins), but decoding is
    /// parallel and the overlay merge is a linear two-pointer pass instead
    /// of cloning the whole overlay and re-inserting every object into a
    /// `BTreeMap` serially; both dominated index rebuilds on large states.
    pub(crate) fn collect_live_objects_vec(&self) -> Result<Vec<(String, StoredObject)>> {
        let store_entries =
            self.store.logical_entries_filtered(|key| key.starts_with(OBJECT_KEY_PREFIX))?;
        let decoded_store: Vec<Option<(String, Option<StoredObject>)>> = store_entries
            .par_iter()
            .map(|(key, value)| decode_live_object_entry(key, Some(value), true))
            .collect::<Result<Vec<_>>>()?;
        let store_objects = Self::sort_unique_by_object_id(
            decoded_store
                .into_iter()
                .flatten()
                .filter_map(|(id, object)| object.map(|object| (id, object)))
                .collect::<Vec<_>>(),
        );

        let overlay_refs: Vec<(&Vec<u8>, &Option<Vec<u8>>)> =
            self.overlay.iter().filter(|(key, _)| key.starts_with(OBJECT_KEY_PREFIX)).collect();
        let decoded_overlay: Vec<Option<(String, Option<StoredObject>)>> = overlay_refs
            .par_iter()
            .map(|(key, value)| decode_live_object_entry(key, value.as_deref(), false))
            .collect::<Result<Vec<_>>>()?;
        let overlay_objects = Self::sort_unique_by_object_id(
            decoded_overlay.into_iter().flatten().collect::<Vec<_>>(),
        );

        let mut merged = Vec::with_capacity(store_objects.len() + overlay_objects.len());
        let mut store_iter = store_objects.into_iter().peekable();
        let mut overlay_iter = overlay_objects.into_iter().peekable();
        loop {
            match (store_iter.peek(), overlay_iter.peek()) {
                (Some((store_id, _)), Some((overlay_id, _))) => {
                    if overlay_id.as_str() < store_id.as_str() {
                        let Some((id, object)) = overlay_iter.next() else { break };
                        if let Some(object) = object {
                            merged.push((id, object));
                        }
                    } else if store_id.as_str() < overlay_id.as_str() {
                        let Some(entry) = store_iter.next() else { break };
                        merged.push(entry);
                    } else {
                        store_iter.next();
                        let Some((id, object)) = overlay_iter.next() else { break };
                        if let Some(object) = object {
                            merged.push((id, object));
                        }
                    }
                }
                (Some(_), None) => {
                    merged.extend(store_iter);
                    break;
                }
                (None, Some(_)) => {
                    for (id, object) in overlay_iter {
                        if let Some(object) = object {
                            merged.push((id, object));
                        }
                    }
                    break;
                }
                (None, None) => break,
            }
        }
        Ok(merged)
    }

    /// Stable-sort by canonical id and keep the last entry per id, matching
    /// sequential `BTreeMap` insertion order for duplicate canonical ids.
    fn sort_unique_by_object_id<T: Send + Sync>(mut entries: Vec<(String, T)>) -> Vec<(String, T)> {
        entries.par_sort_by(|left, right| left.0.cmp(&right.0));
        entries.reverse();
        entries.dedup_by(|left, right| left.0 == right.0);
        entries.reverse();
        entries
    }
}
