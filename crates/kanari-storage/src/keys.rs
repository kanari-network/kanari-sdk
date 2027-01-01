// Copyright (c) KanariNetwork, Inc.
// SPDX-License-Identifier: Apache-2.0

//! Cryptographic key utilities.

use kanari_types::transaction::ObjectOwnerKind;
use move_core_types::account_address::AccountAddress;

/// Prefix of every persisted canonical object record key.
pub const OBJECT_KEY_PREFIX: &[u8] = b"object:";

/// Prefix of every persisted Move module record key (`module:<address>:<name>`).
const MODULE_KEY_PREFIX_STR: &str = "module:";
/// Byte form of [`MODULE_KEY_PREFIX_STR`] for prefix matching on raw keys.
pub const MODULE_KEY_PREFIX: &[u8] = MODULE_KEY_PREFIX_STR.as_bytes();

/// Prefix of every persisted system record key.
pub const SYSTEM_KEY_PREFIX: &[u8] = b"system:";

#[must_use]
pub fn object_key(id: &str) -> Vec<u8> {
    let mut key = OBJECT_KEY_PREFIX.to_vec();
    key.extend_from_slice(id.as_bytes());
    key
}

/// Prefix of the additive immutable version-history records
/// (`objectv:<id>:<version_be>`). These entries are written alongside the
/// canonical `object:<id>` record in the same commit batch; the canonical
/// record remains the sole state-root authority, so history entries use a
/// distinct prefix that root collection and live-object scans never mistake
/// for a current object.
pub const OBJECT_VERSIONED_KEY_PREFIX: &[u8] = b"objectv:";

/// Prefix of the latest-version pointer (`object_latest:<id>`, BCS `u64`).
/// Deleted together with the canonical record on delete; history entries are
/// retained.
pub const OBJECT_LATEST_KEY_PREFIX: &[u8] = b"object_latest:";

#[must_use]
pub fn object_versioned_key(id: &str, version: u64) -> Vec<u8> {
    let mut key = OBJECT_VERSIONED_KEY_PREFIX.to_vec();
    key.extend_from_slice(id.as_bytes());
    key.push(b':');
    key.extend_from_slice(&version.to_be_bytes());
    key
}

#[must_use]
pub fn object_latest_key(id: &str) -> Vec<u8> {
    let mut key = OBJECT_LATEST_KEY_PREFIX.to_vec();
    key.extend_from_slice(id.as_bytes());
    key
}

#[must_use]
pub fn module_key(address: &AccountAddress, module_name: &str) -> String {
    format!("{}{}:{}", MODULE_KEY_PREFIX_STR, address.to_hex_literal(), module_name)
}

/// Key-family prefixes for owner index lists.
///
/// Object-derived indexes are memory-only (objects are the single authority);
/// persisted copies from older builds are ignored by readers.
pub const OWNED_OBJECTS_PREFIX: &[u8] = b"owned_objects:";
pub const OWNED_BY_OBJECT_PREFIX: &[u8] = b"owned_by_object:";

/// Index of objects whose owner is an address account.
///
/// Object-owned children deliberately use a different key space so an address
/// query can never observe a child object that merely happens to have the same
/// 32-byte parent id.
#[must_use]
pub fn owned_objects_key(owner: &AccountAddress) -> Vec<u8> {
    let mut key = OWNED_OBJECTS_PREFIX.to_vec();
    key.extend_from_slice(owner.as_ref());
    key
}

/// Index of objects owned by another object (`Owner::Object`).
#[must_use]
pub fn object_owned_objects_key(parent: &AccountAddress) -> Vec<u8> {
    let mut key = OWNED_BY_OBJECT_PREFIX.to_vec();
    key.extend_from_slice(parent.as_ref());
    key
}

/// The derived index key for an owned object, or `None` for shared objects
/// which are not owned by anyone.
///
/// Must match the runtime (`kanari-move-runtime-v2::common::keys`): immutable
/// objects are indexed under their owner's owned-objects list too.
#[must_use]
pub fn owned_index_key(owner: &AccountAddress, owner_kind: &ObjectOwnerKind) -> Option<Vec<u8>> {
    match owner_kind {
        ObjectOwnerKind::AddressOwner(_) | ObjectOwnerKind::Immutable => {
            Some(owned_objects_key(owner))
        }
        ObjectOwnerKind::ObjectOwner(_) => Some(object_owned_objects_key(owner)),
        ObjectOwnerKind::Shared { .. } => None,
    }
}

/// Parse `object_latest:<id>` -> canonical object id.
#[must_use]
pub fn parse_object_latest_key(key: &[u8]) -> Option<String> {
    let raw = key.strip_prefix(OBJECT_LATEST_KEY_PREFIX)?;
    let raw = std::str::from_utf8(raw).ok()?;
    kanari_types::object::canonical_object_id(raw)
}

/// Parse `objectv:<id>:<version_be>` -> (canonical object id, version).
#[must_use]
pub fn parse_object_versioned_key(key: &[u8]) -> Option<(String, u64)> {
    let rest = key.strip_prefix(OBJECT_VERSIONED_KEY_PREFIX)?;
    // Fixed suffix layout: ':' + 8-byte BE version are always the last 9
    // bytes. Searching backwards for ':' would mis-split whenever a version
    // byte equals b':' (e.g. version 58 == 0x3A), hiding that blob.
    if rest.len() < 9 {
        return None;
    }
    let (raw_id, ver_bytes) = rest.split_at(rest.len() - 8);
    if !raw_id.ends_with(b":") {
        return None;
    }
    let raw_id = std::str::from_utf8(&raw_id[..raw_id.len() - 1]).ok()?;
    let id = kanari_types::object::canonical_object_id(raw_id)?;
    let ver_arr = <[u8; 8]>::try_from(ver_bytes).ok()?;
    Some((id, u64::from_be_bytes(ver_arr)))
}

#[must_use]
pub fn is_object_key_family(key: &[u8]) -> bool {
    key.starts_with(OBJECT_VERSIONED_KEY_PREFIX) || key.starts_with(OBJECT_LATEST_KEY_PREFIX)
}

#[cfg(test)]
#[path = "keys_tests.rs"]
mod tests;
