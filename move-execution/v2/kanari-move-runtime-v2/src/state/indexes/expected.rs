// Copyright (c) KanariNetwork, Inc.
// SPDX-License-Identifier: Apache-2.0

//! Expected object-derived index contents recomputed from live objects.

use super::{
    BTreeMap, BTreeSet, Context, MODULE_INDEX_KEY, NFT_COLLECTION_INDEX_KEY, OBJECT_INDEX_KEY,
    OWNER_INDEX_KEY, ObjectOwnerKind, PACKAGE_INDEX_KEY, Result, StateManager,
    collection_members_key, ensure, object_owned_objects_key, owned_objects_key,
};
use crate::common::keys::{OWNED_BY_OBJECT_PREFIX, OWNED_OBJECTS_PREFIX};
use kanari_types::collection::CollectionModule;
use kanari_types::krc_721::Krc721Module;
use kanari_types::layout::MOVE_UID_BYTES;
use move_core_types::account_address::AccountAddress;
use rayon::prelude::*;

use super::collect::wanted_owner_addresses;

impl StateManager {
    /// Object-derived index contents computed from live objects only,
    /// restricted to `wanted` keys (`None` means every key). Membership
    /// derivations and fail-closed payload decoding still run for every
    /// live object; only set insertions for unwanted keys are skipped, so
    /// callers that need a handful of keys from a large state do not pay to
    /// materialize (and then discard) every other owner's set.
    pub(crate) fn expected_object_indexes_for_keys(
        &self,
        wanted: Option<&ahash::AHashSet<Vec<u8>>>,
    ) -> Result<BTreeMap<Vec<u8>, BTreeSet<String>>> {
        let refs = self.expected_object_ref_indexes_for_keys(wanted)?;
        Ok(refs.into_iter().map(|(key, members)| (key, members.into_keys().collect())).collect())
    }

    /// Versioned-ref form of [`Self::expected_object_indexes_for_keys`]:
    /// each member carries the version of the object it derives from
    /// (object id → that object's version; `module:...` → its Package
    /// object's version; owner address → max version among its objects).
    pub(crate) fn expected_object_ref_indexes_for_keys(
        &self,
        wanted: Option<&ahash::AHashSet<Vec<u8>>>,
    ) -> Result<BTreeMap<Vec<u8>, BTreeMap<String, u64>>> {
        let wanted_key = |key: &[u8]| wanted.is_none_or(|set| set.contains(key));
        let mut indexes: BTreeMap<Vec<u8>, BTreeMap<String, u64>> = BTreeMap::new();
        for global_key in [
            OBJECT_INDEX_KEY,
            OWNER_INDEX_KEY,
            PACKAGE_INDEX_KEY,
            NFT_COLLECTION_INDEX_KEY,
            MODULE_INDEX_KEY,
        ] {
            if wanted_key(global_key) {
                indexes.insert(global_key.to_vec(), BTreeMap::new());
            }
        }

        // Per-object membership derivations are independent, so compute
        // them in parallel and merge serially into the index sets. Error
        // semantics are unchanged (malformed Package/Nft payloads fail
        // closed). `module_index` derives from Package objects (publisher
        // + module names), exactly like the state-root keep-set: stray
        // `module:` writes without a Package object never enter either
        // derived view.
        // Owner membership is tested against the owner address directly so
        // the per-object scan does not allocate (and hash) the owned-objects
        // key for objects whose owner was not requested.
        let wanted_owners = wanted.map(|set| wanted_owner_addresses(set, OWNED_OBJECTS_PREFIX));
        let wanted_object_owners =
            wanted.map(|set| wanted_owner_addresses(set, OWNED_BY_OBJECT_PREFIX));
        let objects = self
            .collect_live_objects_vec()
            .context("Failed to read state entries while rebuilding object indexes")?;
        let contributions: Vec<Vec<(Vec<u8>, String, u64)>> = objects
            .par_iter()
            .map(|(id, object)| -> Result<Vec<(Vec<u8>, String, u64)>> {
                let mut out = Vec::with_capacity(4);
                if wanted_key(OBJECT_INDEX_KEY) {
                    out.push((OBJECT_INDEX_KEY.to_vec(), id.clone(), object.version));
                }
                match object.owner_kind {
                    ObjectOwnerKind::AddressOwner(_) | ObjectOwnerKind::Immutable => {
                        if wanted_owners
                            .as_ref()
                            .is_none_or(|owners| owners.contains(&object.owner))
                        {
                            out.push((
                                owned_objects_key(&object.owner),
                                id.clone(),
                                object.version,
                            ));
                        }
                    }
                    ObjectOwnerKind::ObjectOwner(_) => {
                        if wanted_object_owners
                            .as_ref()
                            .is_none_or(|owners| owners.contains(&object.owner))
                        {
                            out.push((
                                object_owned_objects_key(&object.owner),
                                id.clone(),
                                object.version,
                            ));
                        }
                    }
                    ObjectOwnerKind::Shared { .. } => {}
                }
                if matches!(object.owner_kind, ObjectOwnerKind::AddressOwner(_))
                    && wanted_key(OWNER_INDEX_KEY)
                {
                    // Members are owner *addresses*, not object ids, so the
                    // ref version is 0 by definition (matches the incremental
                    // flush path). Per-object owner lists carry real versions.
                    out.push((OWNER_INDEX_KEY.to_vec(), object.owner.to_hex_literal(), 0));
                }
                if kanari_types::package::PackageModule::is_package_type(&object.type_name) {
                    if wanted_key(PACKAGE_INDEX_KEY) {
                        out.push((PACKAGE_INDEX_KEY.to_vec(), id.clone(), object.version));
                    }
                    let package = bcs::from_bytes::<kanari_types::package::Package>(&object.data)
                        .with_context(|| format!("Malformed Package object {id}"))?;
                    if wanted_key(MODULE_INDEX_KEY) {
                        for name in &package.modules {
                            out.push((
                                MODULE_INDEX_KEY.to_vec(),
                                crate::common::keys::module_key(&package.publisher, name),
                                object.version,
                            ));
                        }
                    }
                }
                if CollectionModule::is_collection_type(&object.type_name)
                    && wanted_key(NFT_COLLECTION_INDEX_KEY)
                {
                    out.push((NFT_COLLECTION_INDEX_KEY.to_vec(), id.clone(), object.version));
                }
                if Krc721Module::is_nft_object_type(&object.type_name) {
                    // `Nft` BCS layout: UID (32 bytes) followed by the embedded
                    // `collection` address — the same value `MintLog` carried,
                    // so membership derives from the object itself. Standalone
                    // mints use the zero address and were never event-indexed.
                    // A truncated payload is corruption, not absence: fail
                    // closed like every other canonical decode on this path.
                    ensure!(
                        object.data.len() >= MOVE_UID_BYTES + AccountAddress::LENGTH,
                        "Malformed KRC-721 Nft object {id}: truncated payload"
                    );
                    let coll_bytes: [u8; AccountAddress::LENGTH] = object.data
                        [MOVE_UID_BYTES..MOVE_UID_BYTES + AccountAddress::LENGTH]
                        .try_into()
                        .expect("length checked");
                    if coll_bytes.iter().any(|b| *b != 0) {
                        let coll_addr =
                            move_core_types::account_address::AccountAddress::from_bytes(
                                coll_bytes,
                            )
                            .with_context(|| {
                                format!(
                                    "Malformed KRC-721 Nft object {id}: invalid collection address"
                                )
                            })?;
                        let coll_key = collection_members_key(
                            &crate::common::ids::object_id_for_address(&coll_addr),
                        );
                        if wanted_key(&coll_key) {
                            out.push((coll_key, id.clone(), object.version));
                        }
                    }
                }
                Ok(out)
            })
            .collect::<Result<Vec<_>>>()?;
        for contribution in contributions {
            for (key, member, version) in contribution {
                let members = indexes.entry(key).or_default();
                let entry = members.entry(member).or_insert(version);
                if version > *entry {
                    *entry = version;
                }
            }
        }
        Ok(indexes)
    }
}
