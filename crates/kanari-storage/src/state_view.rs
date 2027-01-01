// Copyright (c) KanariNetwork, Inc.
// SPDX-License-Identifier: Apache-2.0

//! State views consumed by the Move VM resolver and execution-time natives.
//!
//! A [`StateView`] is the read surface of canonical state for one execution:
//! `get` returns `Some(Some(bytes))` for a present key, `Some(None)` for a
//! tombstone (key deleted relative to the persistent store), and outer
//! `None` to fall through to the persistent store.
//!
//! Two implementations exist:
//! - [`OverlayStateView`]: a flat committed overlay map, the historical
//!   `StateOverlay` semantics.
//! - [`MultiVersionView`]: a reader-pinned view over a [`MultiVersionState`],
//!   where each transaction index installs one version (its key/value delta)
//!   and a reader at index `i` observes, per key, the latest version
//!   installed by a writer `< i`, falling back to the base overlay. This is
//!   the multi-version resolver surface used by Block-STM: writers publish
//!   speculative versions during parallel execution, and the validator
//!   later replaces each committed slot with the exact post-apply delta.
//!   Tracked views record the (writer, generation) version observed for
//!   every read key so the validator can apply classic Block-STM
//!   read-version validation.
//!
//! [`ChainedStateView`] layers a small execution-only top map (for example
//! the reserved-gas coin balance) over any base view.

use anyhow::{Context, Result};

use std::collections::BTreeMap;
use std::sync::{Arc, RwLock};

use rayon::prelude::*;

use crate::object_storage::StoredObject;
use crate::persistent_store::PersistentStore;

/// Flat canonical overlay: key -> value bytes, or `None` for a tombstone.
pub use crate::StateOverlay;

/// One key's delta entry inside a multi-version slot.
///
/// `Some(Some(bytes))` writes a value, `Some(None)` tombstones the key, and
/// outer `None` marks the key absent relative to the underlying store
/// (fall-through), which a flattened materialization must reproduce by
/// removing any lower-version entry for the key.
pub type VersionDelta = BTreeMap<Vec<u8>, Option<Option<Vec<u8>>>>;

/// Read surface of canonical state for one execution. See module docs for
/// the three-valued `get` semantics.
pub trait StateView: Send + Sync {
    fn get(&self, key: &[u8]) -> Option<Option<Vec<u8>>>;

    /// Flatten this view into a plain overlay map (tombstones preserved,
    /// fall-through keys absent). Used at boundaries that still consume a
    /// materialized map, such as the programmable-transaction working state.
    fn materialize(&self) -> BTreeMap<Vec<u8>, Option<Vec<u8>>>;
}

/// Shared, cloneable state view handle passed through execution contexts.
pub type StateViewRef = Arc<dyn StateView>;

/// Wrap an optional flat overlay as a state view (`None` stays `None` so
/// fall-through behavior is unchanged for executions without an overlay).
#[must_use]
pub fn overlay_view(overlay: Option<StateOverlay>) -> Option<StateViewRef> {
    overlay.map(|overlay| Arc::new(OverlayStateView::new(overlay)) as StateViewRef)
}

/// Enumerate live canonical objects from versioned storage (`objectv:` +
/// `object_latest:` pointer) with the optional view's delta applied.
///
/// This is the single live-object enumeration shared by derived-index
/// rebuild, VM module listing, and child enumeration. Objects are the
/// authority; no persisted index list is consulted. Malformed records or a
/// dangling pointer fail closed. Legacy `object:` records are not used.
pub fn live_objects(
    store: &PersistentStore,
    view: Option<&StateViewRef>,
) -> Result<BTreeMap<String, StoredObject>> {
    // Merge store + view raw entries for the versioned object key families,
    // then select the latest version per object through its pointer.
    // Historical versioned entries without a pointer are not live.
    let object_key_family = crate::keys::is_object_key_family;
    let mut merged: BTreeMap<Vec<u8>, Option<Vec<u8>>> = store
        .logical_entries_filtered(object_key_family)?
        .into_iter()
        .map(|(key, value)| (key, Some(value)))
        .collect();
    if let Some(view) = view {
        for (key, value) in view.materialize() {
            if object_key_family(&key) {
                merged.insert(key, value);
            }
        }
    }

    // Decoding is independent per entry and sits on rebuild/module-listing
    // paths at large states, so decode in parallel (error semantics
    // unchanged: malformed records fail closed, unparseable keys skip).
    enum Decoded {
        Pointer(String, u64),
        PointerDeleted(String),
        Versioned(String, u64, StoredObject),
    }

    let decoded: Vec<Option<Decoded>> = merged
        .par_iter()
        .map(|(key, val_opt)| -> Result<Option<Decoded>> {
            if let Some(id) = crate::keys::parse_object_latest_key(key) {
                let Some(bytes) = val_opt else {
                    return Ok(Some(Decoded::PointerDeleted(id)));
                };
                let version: u64 = bcs::from_bytes(bytes)
                    .with_context(|| format!("Malformed latest pointer for {id}"))?;
                Ok(Some(Decoded::Pointer(id, version)))
            } else if let Some((id, version)) = crate::keys::parse_object_versioned_key(key) {
                let Some(bytes) = val_opt else { return Ok(None) };
                let object: StoredObject = bcs::from_bytes(bytes)
                    .with_context(|| format!("Malformed object record {id}@{version}"))?;
                Ok(Some(Decoded::Versioned(id, version, object)))
            } else {
                Ok(None)
            }
        })
        .collect::<Result<Vec<_>>>()?;

    let mut pointers: BTreeMap<String, u64> = BTreeMap::new();
    let mut versioned: BTreeMap<String, BTreeMap<u64, StoredObject>> = BTreeMap::new();
    for entry in decoded.into_iter().flatten() {
        match entry {
            Decoded::Pointer(id, version) => {
                pointers.insert(id, version);
            }
            Decoded::PointerDeleted(id) => {
                pointers.remove(&id);
            }
            Decoded::Versioned(id, version, object) => {
                versioned.entry(id).or_default().insert(version, object);
            }
        }
    }

    let mut objects: BTreeMap<String, StoredObject> = BTreeMap::new();
    for (id, version) in &pointers {
        let object =
            versioned.get(id).and_then(|by_version| by_version.get(version)).ok_or_else(|| {
                anyhow::anyhow!("Latest-version pointer for {id} names missing version {version}")
            })?;
        objects.insert(id.clone(), object.clone());
    }
    Ok(objects)
}

/// Flat overlay view: the pre-multi-version execution read surface.
#[derive(Clone)]
pub struct OverlayStateView {
    overlay: StateOverlay,
}

impl OverlayStateView {
    #[must_use]
    pub fn new(overlay: StateOverlay) -> Self {
        Self { overlay }
    }

    #[must_use]
    pub fn overlay(&self) -> &StateOverlay {
        &self.overlay
    }
}

impl StateView for OverlayStateView {
    fn get(&self, key: &[u8]) -> Option<Option<Vec<u8>>> {
        self.overlay.get(key).cloned()
    }

    fn materialize(&self) -> BTreeMap<Vec<u8>, Option<Vec<u8>>> {
        (*self.overlay).clone()
    }
}

/// Layer a small execution-only top map over a base view. The top map wins;
/// keys absent from the top defer to the base. With no base, only the top
/// map is consulted (outer `None` fall-through for everything else).
pub struct ChainedStateView {
    base: Option<StateViewRef>,
    top: Arc<BTreeMap<Vec<u8>, Option<Vec<u8>>>>,
}

impl ChainedStateView {
    #[must_use]
    pub fn new(base: Option<StateViewRef>, top: BTreeMap<Vec<u8>, Option<Vec<u8>>>) -> Self {
        Self { base, top: Arc::new(top) }
    }
}

impl StateView for ChainedStateView {
    fn get(&self, key: &[u8]) -> Option<Option<Vec<u8>>> {
        if let Some(value) = self.top.get(key) {
            return Some(value.clone());
        }
        self.base.as_ref().and_then(|base| base.get(key))
    }

    fn materialize(&self) -> BTreeMap<Vec<u8>, Option<Vec<u8>>> {
        let mut materialized =
            self.base.as_ref().map_or_else(BTreeMap::new, |base| base.materialize());
        materialized.extend(self.top.iter().map(|(key, value)| (key.clone(), value.clone())));
        materialized
    }
}

/// Per-key read versions observed by one incarnation through a tracked
/// [`MultiVersionView`]: key -> `(writer index, generation)`, or outer
/// `None` value when the key resolved to the base overlay / persistent
/// store (no predecessor version). The Block-STM validator re-checks
/// these against the store before an incarnation may commit.
/// One observed version: `(writer index, generation)`, or `None` when the
/// key resolved to the base overlay / persistent store.
pub type ObservedVersion = Option<(u64, u64)>;

pub type ReadVersionLog = Arc<RwLock<BTreeMap<Vec<u8>, ObservedVersion>>>;

/// Result of a versioned multi-version read: the value plus the version
/// that produced it.
type VersionedRead = (Option<Option<Vec<u8>>>, ObservedVersion);

/// Flattened multi-version read: the materialized map plus the winning
/// version of every materialized key.
pub type MaterializedVersions =
    (BTreeMap<Vec<u8>, Option<Vec<u8>>>, Vec<(Vec<u8>, ObservedVersion)>);

/// One writer slot: the installed delta plus its incarnation generation.
/// The generation bumps whenever a *different* delta is installed under
/// the same writer index (speculative publish superseded by a newer
/// incarnation, or replaced by the exact committed delta), so readers
/// that observed the previous contents are detected as stale.
#[derive(Debug, Default)]
struct VersionEntry {
    generation: u64,
    delta: VersionDelta,
}

/// Multi-version store: a base overlay plus one delta slot per writer
/// transaction index. Slots are first installed speculatively by a
/// writer's incarnation (its raw changeset delta) so successors in the
/// same parallel wave can read predecessor writes; the Block-STM
/// validator then replaces each slot with the exact post-apply delta
/// (gas debits, derived indexes, and versions included) when the
/// incarnation commits. Speculative contents therefore never reach
/// committed state directly — they only feed parallel reads whose
/// validity the read-version + apply-time checks decide.
#[derive(Debug, Default)]
struct MultiVersionData {
    base: BTreeMap<Vec<u8>, Option<Vec<u8>>>,
    versions: BTreeMap<u64, VersionEntry>,
    /// Monotonic source of generations. Unique across the store's lifetime,
    /// so a slot removed and re-installed can never reuse a generation that a
    /// stale read log still references.
    next_generation: u64,
}

/// Cloneable handle to a multi-version store shared by one execution wave.
#[derive(Clone)]
pub struct MultiVersionState {
    inner: Arc<RwLock<MultiVersionData>>,
}

impl std::fmt::Debug for MultiVersionState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MultiVersionState").finish_non_exhaustive()
    }
}

impl MultiVersionState {
    /// Create a store whose base layer is `base` (empty when `None`).
    #[must_use]
    pub fn new(base: Option<StateOverlay>) -> Self {
        Self {
            inner: Arc::new(RwLock::new(MultiVersionData {
                base: base.map_or_else(BTreeMap::new, |overlay| (*overlay).clone()),
                versions: BTreeMap::new(),
                next_generation: 0,
            })),
        }
    }

    /// Install (or replace) the version delta written by `tx_index`.
    ///
    /// Returns the slot's generation after installation. Re-installing a
    /// delta identical to the current contents keeps the generation (the
    /// committed replacement of a speculative publish with byte-identical
    /// contents must not invalidate readers of that version); installing
    /// different contents bumps it so earlier readers are detected stale
    /// by [`Self::read_versions_valid`].
    pub fn install(&self, tx_index: u64, delta: VersionDelta) -> u64 {
        self.install_with_change(tx_index, delta).0
    }

    /// Install (or replace) a version delta and report whether the visible
    /// version changed. A changed version means later incarnations that read
    /// this tx's written keys may need revalidation/re-execution.
    pub fn install_with_change(&self, tx_index: u64, delta: VersionDelta) -> (u64, bool) {
        let mut data = self.inner.write().unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(entry) = data.versions.get(&tx_index)
            && entry.delta == delta
        {
            return (entry.generation, false);
        }
        let generation = data.next_generation;
        data.next_generation = data.next_generation.wrapping_add(1);
        data.versions.insert(tx_index, VersionEntry { generation, delta });
        (generation, true)
    }

    /// Create an empty read-version log for use with
    /// [`Self::view_at_tracked`].
    #[must_use]
    pub fn new_read_log() -> ReadVersionLog {
        Arc::new(RwLock::new(BTreeMap::new()))
    }

    /// Classic Block-STM read validation: every key recorded in `log`
    /// must still resolve (for reader `reader`) to exactly the
    /// (writer, generation) version the incarnation observed when it
    /// read the key.
    pub fn read_versions_valid(&self, reader: u64, log: &ReadVersionLog) -> bool {
        let observed = log.read().unwrap_or_else(|poisoned| poisoned.into_inner()).clone();
        observed.iter().all(|(key, version)| self.latest_version(reader, key) == *version)
    }

    /// Drop every version at or after `tx_index` (suffix invalidation when
    /// an incarnation is superseded before re-execution republishes it).
    pub fn truncate_from(&self, tx_index: u64) {
        let mut data = self.inner.write().unwrap_or_else(|poisoned| poisoned.into_inner());
        data.versions.retain(|index, _| *index < tx_index);
    }

    /// Remove one version slot. Used when a re-executed incarnation fails and
    /// its stale speculative delta must not remain visible to successors.
    pub fn remove(&self, tx_index: u64) {
        let mut data = self.inner.write().unwrap_or_else(|poisoned| poisoned.into_inner());
        data.versions.remove(&tx_index);
    }

    /// Reader-pinned view: observes per key the latest version with writer
    /// index `< reader`, falling back to the base overlay.
    #[must_use]
    pub fn view_at(&self, reader: u64) -> StateViewRef {
        Arc::new(MultiVersionView { state: self.clone(), reader, read_log: None })
    }

    /// Reader-pinned view that records the (writer, generation) version
    /// observed for every key read into `log`, for Block-STM validation
    /// via [`Self::read_versions_valid`].
    #[must_use]
    pub fn view_at_tracked(&self, reader: u64, log: ReadVersionLog) -> StateViewRef {
        Arc::new(MultiVersionView { state: self.clone(), reader, read_log: Some(log) })
    }

    /// Latest writer index `< reader` that wrote `key`, if any.
    #[must_use]
    pub fn latest_writer(&self, reader: u64, key: &[u8]) -> Option<u64> {
        self.latest_version(reader, key).map(|(writer, _)| writer)
    }

    /// Latest `(writer index, generation)` pair `< reader` that wrote
    /// `key`, if any version slot contains the key.
    #[must_use]
    pub fn latest_version(&self, reader: u64, key: &[u8]) -> Option<(u64, u64)> {
        let data = self.inner.read().unwrap_or_else(|poisoned| poisoned.into_inner());
        data.versions.range(..reader).rev().find_map(|(index, entry)| {
            entry.delta.contains_key(key).then_some((*index, entry.generation))
        })
    }

    /// Flatten base + versions `0..reader` (in writer order) into one map.
    #[must_use]
    pub fn materialize_at(&self, reader: u64) -> BTreeMap<Vec<u8>, Option<Vec<u8>>> {
        self.materialize_at_versioned(reader).0
    }

    /// Flatten base + versions `0..reader` and report, for every
    /// materialized key, the (writer, generation) version that produced
    /// its winning entry (`None` for base-only keys) — computed under a
    /// single read lock so the reported versions always describe the
    /// exact bytes returned, even while parallel incarnations publish
    /// new versions concurrently. Tracked materialization depends on
    /// this atomicity: recording versions in a separate pass could pair
    /// old bytes with a newer writer's version and defeat Block-STM
    /// read validation.
    #[must_use]
    pub fn materialize_at_versioned(&self, reader: u64) -> MaterializedVersions {
        let data = self.inner.read().unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut materialized = data.base.clone();
        let mut winners: BTreeMap<Vec<u8>, ObservedVersion> = BTreeMap::new();
        for (index, entry) in data.versions.range(..reader) {
            for key in entry.delta.keys() {
                winners.insert(key.clone(), Some((*index, entry.generation)));
            }
            apply_delta(&mut materialized, &entry.delta);
        }
        // Record the winning version for every key present in the final
        // materialized overlay, plus every key that a version explicitly
        // touched but removed via fall-through. The latter must be logged
        // too: execution observed "fall through to store" at that version.
        let mut observed: BTreeMap<Vec<u8>, ObservedVersion> = BTreeMap::new();
        for key in materialized.keys() {
            observed.insert(key.clone(), winners.get(key).copied().unwrap_or(None));
        }
        for (key, version) in &winners {
            observed.entry(key.clone()).or_insert(*version);
        }

        (materialized, observed.into_iter().collect())
    }

    fn read_at_versioned(&self, reader: u64, key: &[u8]) -> VersionedRead {
        let data = self.inner.read().unwrap_or_else(|poisoned| poisoned.into_inner());
        for (index, entry) in data.versions.range(..reader).rev() {
            if let Some(value) = entry.delta.get(key) {
                return (value.clone(), Some((*index, entry.generation)));
            }
        }
        (data.base.get(key).cloned(), None)
    }
}

fn apply_delta(materialized: &mut BTreeMap<Vec<u8>, Option<Vec<u8>>>, delta: &VersionDelta) {
    for (key, entry) in delta {
        match entry {
            Some(value) => {
                materialized.insert(key.clone(), value.clone());
            }
            // Absent-relative-to-store: the flattened map must not carry a
            // lower-version value for this key.
            None => {
                materialized.remove(key);
            }
        }
    }
}

/// Reader-pinned multi-version view. See [`MultiVersionState::view_at`].
#[derive(Clone)]
pub struct MultiVersionView {
    state: MultiVersionState,
    reader: u64,
    read_log: Option<ReadVersionLog>,
}

impl std::fmt::Debug for MultiVersionView {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MultiVersionView").field("reader", &self.reader).finish_non_exhaustive()
    }
}

impl MultiVersionView {
    #[must_use]
    pub const fn reader(&self) -> u64 {
        self.reader
    }
}

impl StateView for MultiVersionView {
    fn get(&self, key: &[u8]) -> Option<Option<Vec<u8>>> {
        let (value, version) = self.state.read_at_versioned(self.reader, key);
        if let Some(log) = &self.read_log {
            let mut guard = log.write().unwrap_or_else(|poisoned| poisoned.into_inner());
            // Keep the FIRST observation per key: if a later read of the same
            // key sees a different version, the incarnation validated against
            // both values and must be invalidated, not overwritten with the
            // newer one.
            guard.entry(key.to_vec()).or_insert(version);
        }
        value
    }

    fn materialize(&self) -> BTreeMap<Vec<u8>, Option<Vec<u8>>> {
        // Values and their winning versions come from one locked pass
        // (see `materialize_at_versioned`): recording versions in a
        // second pass could race a concurrent publish and pair stale
        // bytes with a newer version, silently defeating validation.
        let (materialized, observed) = self.state.materialize_at_versioned(self.reader);
        if let Some(log) = &self.read_log {
            // A materialized read observes the winning version of every key
            // present in the materialized overlay and every key removed by a
            // fall-through delta; record them so validation covers
            // materialize-based consumers (e.g. PTB working state) too. Keep
            // earlier per-key observations from `get` for the same reason as
            // above.
            let mut guard = log.write().unwrap_or_else(|poisoned| poisoned.into_inner());
            for (key, version) in observed {
                guard.entry(key).or_insert(version);
            }
        }
        materialized
    }
}

/// Compute the delta that turns overlay `before` into overlay `after`.
/// Keys present only in `before` become fall-through (`None`) entries.
#[must_use]
pub fn overlay_diff(
    before: &BTreeMap<Vec<u8>, Option<Vec<u8>>>,
    after: &BTreeMap<Vec<u8>, Option<Vec<u8>>>,
) -> VersionDelta {
    let mut delta = VersionDelta::new();
    for (key, value) in after {
        if before.get(key) != Some(value) {
            delta.insert(key.clone(), Some(value.clone()));
        }
    }
    for key in before.keys() {
        if !after.contains_key(key) {
            delta.insert(key.clone(), None);
        }
    }
    delta
}

#[cfg(test)]
#[path = "../tests/unit/state_view_tests.rs"]
mod tests;
