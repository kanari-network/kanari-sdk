// Copyright (c) KanariNetwork, Inc.
// SPDX-License-Identifier: Apache-2.0

//! Verus proofs for pure key-layout invariants used by object storage.
//!
//! These prove properties of OUR byte-prefix logic only. RocksDB, the
//! filesystem and Win32 handle semantics are external assumptions, not
//! proven here (see `docs/STORAGE_VERIFICATION_SCOPE.md`).

use vstd::prelude::*;

verus! {

/// Spec mirror of `crate::keys::OBJECT_KEY_PREFIX` (pinned by the const
/// assertion after the macro).
pub open spec fn spec_object_key_prefix() -> Seq<u8> {
    b"object:"@
}

/// Spec mirror of `crate::keys::OWNED_OBJECTS_PREFIX`.
pub open spec fn spec_owned_objects_prefix() -> Seq<u8> {
    b"owned_objects:"@
}

/// Spec mirror of `crate::keys::OWNED_BY_OBJECT_PREFIX`.
pub open spec fn spec_owned_by_object_prefix() -> Seq<u8> {
    b"owned_by_object:"@
}

/// Spec mirror of slice `starts_with`.
pub open spec fn spec_starts_with(s: Seq<u8>, prefix: Seq<u8>) -> bool {
    s.len() >= prefix.len() && s.subrange(0, prefix.len() as int) == prefix
}

/// Spec mirror of `crate::keys::object_key`.
pub open spec fn spec_object_key(id: Seq<u8>) -> Seq<u8> {
    spec_object_key_prefix() + id
}

pub proof fn lemma_object_key_starts_with_prefix(id: Seq<u8>)
    ensures spec_starts_with(spec_object_key(id), spec_object_key_prefix()),
{
    let s = spec_object_key(id);
    let p = spec_object_key_prefix();
    assert(s.len() >= p.len());
    assert(s.subrange(0, p.len() as int) == p);
}

pub proof fn lemma_object_key_strip_roundtrip(id: Seq<u8>)
    ensures
        spec_object_key(id).subrange(
            spec_object_key_prefix().len() as int,
            spec_object_key(id).len() as int,
        ) == id,
{}

/// Object keys never collide with the owner-index families either.
pub proof fn lemma_object_prefix_is_not_owner_index_prefix()
    ensures
        !spec_starts_with(spec_object_key_prefix(), spec_owned_objects_prefix()),
        !spec_starts_with(spec_object_key_prefix(), spec_owned_by_object_prefix()),
{}

}

const fn eq_bytes(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut i = 0;
    while i < a.len() {
        if a[i] != b[i] {
            return false;
        }
        i += 1;
    }
    true
}

const _: () = {
    assert!(eq_bytes(crate::keys::OBJECT_KEY_PREFIX, b"object:"));
    assert!(eq_bytes(crate::keys::OWNED_OBJECTS_PREFIX, b"owned_objects:"));
    assert!(eq_bytes(crate::keys::OWNED_BY_OBJECT_PREFIX, b"owned_by_object:"));
};
