// Copyright (c) KanariNetwork, Inc.
// SPDX-License-Identifier: Apache-2.0

use super::*;
use std::collections::BTreeMap;
use std::sync::Arc;

fn overlay(entries: Vec<(&[u8], Option<&[u8]>)>) -> StateOverlay {
    Arc::new(
        entries
            .into_iter()
            .map(|(key, value)| (key.to_vec(), value.map(|bytes| bytes.to_vec())))
            .collect::<BTreeMap<_, _>>(),
    )
}

#[allow(clippy::type_complexity)]
fn delta(entries: Vec<(&[u8], Option<Option<&[u8]>>)>) -> VersionDelta {
    entries
        .into_iter()
        .map(|(key, value)| (key.to_vec(), value.map(|inner| inner.map(|bytes| bytes.to_vec()))))
        .collect()
}

fn k(s: &str) -> &[u8] {
    s.as_bytes()
}

#[test]
fn multi_version_reader_sees_latest_predecessor_only() {
    let mv = MultiVersionState::new(Some(overlay(vec![(b"a", Some(b"base"))])));
    mv.install(0, delta(vec![(b"a", Some(Some(b"v0")))]));
    mv.install(1, delta(vec![(b"a", Some(Some(b"v1"))), (b"b", Some(Some(b"only1")))]));
    mv.install(2, delta(vec![(b"a", Some(None))]));

    let reader0 = mv.view_at(0);
    assert_eq!(reader0.get(k("a")), Some(Some(b"base".to_vec())));
    assert_eq!(reader0.get(k("b")), None);

    let reader1 = mv.view_at(1);
    assert_eq!(reader1.get(k("a")), Some(Some(b"v0".to_vec())));
    assert_eq!(reader1.get(k("b")), None, "reader 1 must not see writer 1");

    let reader2 = mv.view_at(2);
    assert_eq!(reader2.get(k("a")), Some(Some(b"v1".to_vec())));
    assert_eq!(reader2.get(k("b")), Some(Some(b"only1".to_vec())));

    let reader3 = mv.view_at(3);
    assert_eq!(reader3.get(k("a")), Some(None), "writer 2 tombstoned a");

    assert_eq!(mv.latest_writer(2, k("a")), Some(1));
    assert_eq!(mv.latest_writer(2, k("b")), Some(1));
    assert_eq!(mv.latest_writer(1, k("b")), None);
    assert_eq!(mv.latest_writer(0, k("a")), None);
}

#[test]
fn multi_version_materialize_flattens_in_writer_order() {
    let mv =
        MultiVersionState::new(Some(overlay(vec![(b"a", Some(b"base")), (b"gone", Some(b"x"))])));
    mv.install(0, delta(vec![(b"a", Some(Some(b"v0"))), (b"gone", None)]));
    mv.install(1, delta(vec![(b"b", Some(Some(b"v1")))]));
    mv.install(2, delta(vec![(b"a", Some(Some(b"v2")))]));

    let at1 = mv.materialize_at(1);
    assert_eq!(at1.get(k("a")).cloned().flatten().as_deref(), Some(&b"v0"[..]));
    assert!(!at1.contains_key(k("gone")), "fall-through entry removes lower value");
    assert!(!at1.contains_key(k("b")));

    let at3 = mv.materialize_at(3);
    assert_eq!(at3.get(k("a")).cloned().flatten().as_deref(), Some(&b"v2"[..]));
    assert_eq!(at3.get(k("b")).cloned().flatten().as_deref(), Some(&b"v1"[..]));

    // Tombstone materializes as an explicit None entry.
    mv.install(3, delta(vec![(b"a", Some(None))]));
    let at4 = mv.materialize_at(4);
    assert_eq!(at4.get(k("a")), Some(&None));
}

#[test]
fn multi_version_truncate_drops_suffix_versions() {
    let mv = MultiVersionState::new(None);
    mv.install(0, delta(vec![(b"a", Some(Some(b"v0")))]));
    mv.install(1, delta(vec![(b"a", Some(Some(b"v1")))]));
    mv.truncate_from(1);
    assert_eq!(mv.view_at(2).get(k("a")), Some(Some(b"v0".to_vec())));
    assert_eq!(mv.latest_writer(2, k("a")), Some(0));
}

#[test]
fn generation_kept_for_identical_reinstall_and_bumped_for_changed_contents() {
    let mv = MultiVersionState::new(None);
    let first = delta(vec![(b"a", Some(Some(b"v0")))]);
    assert_eq!(mv.install(0, first.clone()), 0);
    // Identical committed replacement keeps the generation so readers of
    // the speculative version stay valid.
    assert_eq!(mv.install(0, first), 0);
    let changed = delta(vec![(b"a", Some(Some(b"vx")))]);
    assert_eq!(mv.install(0, changed), 1);
    assert_eq!(mv.latest_version(1, k("a")), Some((0, 1)));
}

#[test]
fn tracked_view_records_read_versions_and_validation_detects_staleness() {
    let mv = MultiVersionState::new(Some(overlay(vec![(b"a", Some(b"base"))])));
    mv.install(0, delta(vec![(b"a", Some(Some(b"v0")))]));
    let log = MultiVersionState::new_read_log();
    let view = mv.view_at_tracked(1, log.clone());
    assert_eq!(view.get(k("a")), Some(Some(b"v0".to_vec())));
    assert_eq!(view.get(k("missing")), None);
    assert!(mv.read_versions_valid(1, &log));

    // Replacing writer 0's contents with different bytes bumps its
    // generation; the recorded read is now stale.
    mv.install(0, delta(vec![(b"a", Some(Some(b"v0-exact")))]));
    assert!(!mv.read_versions_valid(1, &log));

    // A fresh tracked read against the new contents validates again.
    let log2 = MultiVersionState::new_read_log();
    let view2 = mv.view_at_tracked(1, log2.clone());
    assert_eq!(view2.get(k("a")), Some(Some(b"v0-exact".to_vec())));
    assert!(mv.read_versions_valid(1, &log2));

    // Truncating the writer also invalidates the recorded read.
    mv.truncate_from(0);
    assert!(!mv.read_versions_valid(1, &log2));
}

#[test]
fn tracked_materialize_records_winning_versions() {
    let mv = MultiVersionState::new(Some(overlay(vec![(b"a", Some(b"base"))])));
    mv.install(0, delta(vec![(b"a", Some(Some(b"v0"))), (b"b", Some(Some(b"only0")))]));
    let log = MultiVersionState::new_read_log();
    let view = mv.view_at_tracked(1, log.clone());
    let materialized = view.materialize();
    assert_eq!(materialized.get(k("a")).cloned().flatten().as_deref(), Some(&b"v0"[..]));
    assert!(mv.read_versions_valid(1, &log));
    mv.install(0, delta(vec![(b"a", Some(Some(b"changed")))]));
    assert!(!mv.read_versions_valid(1, &log));
}

#[test]
fn materialize_at_versioned_reports_winning_versions() {
    let mv =
        MultiVersionState::new(Some(overlay(vec![(b"a", Some(b"base")), (b"b", Some(b"base"))])));
    mv.install(0, delta(vec![(b"a", Some(Some(b"v0")))]));
    mv.install(1, delta(vec![(b"a", Some(Some(b"v1"))), (b"c", Some(None))]));
    let (materialized, versions) = mv.materialize_at_versioned(2);
    assert_eq!(materialized.get(k("a")).cloned().flatten().as_deref(), Some(&b"v1"[..]));
    assert_eq!(materialized.get(k("b")).cloned().flatten().as_deref(), Some(&b"base"[..]));
    assert_eq!(materialized.get(k("c")), Some(&None));
    let by_key: BTreeMap<_, _> = versions.iter().map(|(k, v)| (k.clone(), *v)).collect();
    // Generations are unique per install, not per slot: capture them from the
    // install calls instead of assuming a slot-local counter.
    let gen0 = mv.install(0, delta(vec![(b"a", Some(Some(b"v0")))]));
    let gen1 = mv.install(1, delta(vec![(b"a", Some(Some(b"v1"))), (b"c", Some(None))]));
    assert_ne!(gen0, gen1, "generations must be unique across slots");
    assert_eq!(by_key.get(k("a")), Some(&Some((1, gen1))));
    assert_eq!(by_key.get(k("b")), Some(&None), "base-only key has no writer version");
    assert_eq!(by_key.get(k("c")), Some(&Some((1, gen1))));
    // Versions reported must agree with latest_version per key.
    for (key, version) in &versions {
        assert_eq!(mv.latest_version(2, key), *version);
    }
}

#[test]
fn overlay_diff_captures_value_tombstone_and_removal() {
    let to_map = |overlay: StateOverlay| {
        overlay.iter().map(|(key, value)| (key.clone(), value.clone())).collect::<BTreeMap<_, _>>()
    };
    let before = to_map(overlay(vec![
        (b"keep", Some(b"same")),
        (b"change", Some(b"old")),
        (b"del", Some(b"x")),
        (b"gone", Some(b"y")),
    ]));
    let after = to_map(overlay(vec![
        (b"keep", Some(b"same")),
        (b"change", Some(b"new")),
        (b"del", None),
        (b"new", Some(b"z")),
    ]));

    let diff = overlay_diff(&before, &after);
    assert!(!diff.contains_key(k("keep")));
    assert_eq!(diff.get(k("change")), Some(&Some(Some(b"new".to_vec()))));
    assert_eq!(diff.get(k("del")), Some(&Some(None)));
    assert_eq!(diff.get(k("new")), Some(&Some(Some(b"z".to_vec()))));
    assert_eq!(diff.get(k("gone")), Some(&None));
}

#[test]
fn chained_view_top_wins_and_materializes_over_base() {
    let base =
        overlay_view(Some(overlay(vec![(b"a", Some(b"base")), (b"b", Some(b"base"))]))).unwrap();
    let chained =
        ChainedStateView::new(Some(base), BTreeMap::from([(b"a".to_vec(), Some(b"top".to_vec()))]));
    assert_eq!(chained.get(k("a")), Some(Some(b"top".to_vec())));
    assert_eq!(chained.get(k("b")), Some(Some(b"base".to_vec())));
    assert_eq!(chained.get(k("missing")), None);
    let materialized = chained.materialize();
    assert_eq!(materialized.get(k("a")).cloned().flatten().as_deref(), Some(&b"top"[..]));
}

#[test]
fn tracked_materialize_records_fallthrough_version() {
    // Base provides gone; version 0 removes it via fall-through.
    let mv = MultiVersionState::new(Some(overlay(vec![
        (b"gone", Some(b"base")),
        (b"keep", Some(b"k")),
    ])));
    mv.install(0, delta(vec![(b"gone", None)]));

    let log = MultiVersionState::new_read_log();
    let view = mv.view_at_tracked(1, log.clone());
    let materialized = view.materialize();

    assert!(
        !materialized.contains_key(k("gone")),
        "fall-through must remove key from materialized overlay"
    );
    assert_eq!(materialized.get(k("keep")).cloned().flatten().as_deref(), Some(&b"k"[..]));

    // The fall-through key was observed and must be recorded for validation.
    let observed = log.read().unwrap();
    assert_eq!(observed.get(k("gone")), Some(&Some((0, 0))));
    drop(observed);
    assert!(mv.read_versions_valid(1, &log));

    // Replacing version 0 with different contents bumps generation; the
    // materialized read of gone is now stale and must invalidate.
    mv.install(0, delta(vec![(b"gone", Some(Some(b"resurrected")))]));
    assert!(!mv.read_versions_valid(1, &log));

    // A fresh materialize after the replacement sees the new value and is valid.
    let log2 = MultiVersionState::new_read_log();
    let view2 = mv.view_at_tracked(1, log2.clone());
    let materialized2 = view2.materialize();
    assert_eq!(
        materialized2.get(k("gone")).cloned().flatten().as_deref(),
        Some(&b"resurrected"[..])
    );
    assert!(mv.read_versions_valid(1, &log2));
}

#[test]
fn reread_after_value_change_invalidates_incarnation() {
    // An incarnation that reads a key twice and sees two different values
    // made decisions on both: keeping only the last observation would let it
    // commit.
    let mv = MultiVersionState::new(None);
    mv.install(0, delta(vec![(b"k", Some(Some(b"1")))]));
    let log = MultiVersionState::new_read_log();
    let view = mv.view_at_tracked(1, log.clone());
    assert_eq!(view.get(k("k")), Some(Some(b"1".to_vec())));

    mv.install(0, delta(vec![(b"k", Some(Some(b"2")))]));
    assert_eq!(view.get(k("k")), Some(Some(b"2".to_vec())));
    assert!(!mv.read_versions_valid(1, &log), "the first observation must still be validated");
}

#[test]
fn reinstalled_version_after_truncate_invalidates_stale_reads() {
    // A discarded speculative slot is re-executed and re-installed at the
    // same writer index. Its generation must not be reused or stale read
    // logs would validate against the new contents.
    let mv = MultiVersionState::new(None);
    mv.install(0, delta(vec![(b"k", Some(Some(b"old")))]));
    let log = MultiVersionState::new_read_log();
    let view = mv.view_at_tracked(1, log.clone());
    assert_eq!(view.get(k("k")), Some(Some(b"old".to_vec())));
    assert!(mv.read_versions_valid(1, &log));

    mv.truncate_from(0);
    mv.install(0, delta(vec![(b"k", Some(Some(b"new")))]));
    assert!(
        !mv.read_versions_valid(1, &log),
        "a reused slot must invalidate reads made before truncation"
    );
}

#[test]
fn read_versions_valid_rejects_tombstoned_key() {
    // A reader that observed a live value must be invalidated when the key is
    // deleted at the same writer index (a tombstone is a version change).
    let mv = MultiVersionState::new(None);
    mv.install(0, delta(vec![(b"k", Some(Some(b"v")))]));
    let log = MultiVersionState::new_read_log();
    let view = mv.view_at_tracked(1, log.clone());
    assert_eq!(view.get(k("k")), Some(Some(b"v".to_vec())));
    assert!(mv.read_versions_valid(1, &log));

    mv.install(0, delta(vec![(b"k", Some(None))]));
    assert_eq!(mv.view_at(1).get(k("k")), Some(None), "key is tombstoned");
    assert!(!mv.read_versions_valid(1, &log));
}
