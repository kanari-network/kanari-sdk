// Copyright (c) KanariNetwork, Inc.
// SPDX-License-Identifier: Apache-2.0

//! Supply reads and writes backed only by canonical `TreasuryCap<T>` objects.

use super::{CoinModule, GAS_COIN, KanariUnwrapExt, Result, StateManager, StoredObject, ensure};
use crate::common::keys::OBJECT_INDEX_KEY;
use kanari_storage::keys::OBJECT_LATEST_KEY_PREFIX;
use kanari_types::layout::{MOVE_U64_BYTES, MOVE_UID_BYTES};

impl StateManager {
    /// Canonical object ids from the derived index UNION a direct store scan.
    ///
    /// A desynced index (missing entries) must not hide canonical objects from
    /// supply accounting: hidden caps/coins would escape issued/visible/locked
    /// totals and duplicate-cap detection while remaining spendable by id.
    /// Overlay tombstones exclude committed objects deleted in this view.
    pub(super) fn canonical_object_ids_for_supply(
        &self,
    ) -> Result<std::collections::BTreeSet<String>> {
        let mut ids: std::collections::BTreeSet<String> =
            self.load_index_list(OBJECT_INDEX_KEY)?.into_iter().collect();
        // Live objects are named by their latest-version pointers: store
        // pointers plus pending overlay pointers, minus overlay tombstones.
        // (Historical versioned entries without a pointer are not live.)
        for key in self.store.list_keys_with_prefix(OBJECT_LATEST_KEY_PREFIX)? {
            if matches!(self.overlay.get(&key), Some(None)) {
                continue;
            }
            if let Some(id) = key.strip_prefix(OBJECT_LATEST_KEY_PREFIX)
                && let Ok(id) = std::str::from_utf8(id)
            {
                ids.insert(id.to_string());
            }
        }
        for (key, val_opt) in self.overlay.iter() {
            if val_opt.is_some()
                && let Some(id) = key.strip_prefix(OBJECT_LATEST_KEY_PREFIX)
                && let Ok(id) = std::str::from_utf8(id)
            {
                ids.insert(id.to_string());
            }
        }
        Ok(ids)
    }

    /// Load one canonical object named by a supply enumeration id.
    pub(super) fn load_supply_object(&self, id: &str) -> Result<Option<StoredObject>> {
        let canonical = crate::common::ids::canonical_object_id(id)
            .ok_or_else(|| anyhow::anyhow!("Object index references invalid object {id}"))?;
        self.read_stored_object(&canonical)
    }

    /// Update the native `TreasuryCap<KANARI>` object itself.
    ///
    /// There is deliberately no scalar supply record: the object bytes are the
    /// only authority for issued supply. Every writer therefore has to find the
    /// canonical object, mutate its `u64`, and bump its version through the
    /// normal object overlay.
    pub(crate) fn save_native_total_supply(&mut self, total_supply: u64) -> Result<()> {
        let cap_type = CoinModule::treasury_cap_type(GAS_COIN);
        let mut caps = Vec::new();
        for id in self.canonical_object_ids_for_supply()? {
            let Some(object) = self.load_supply_object(&id)? else {
                continue;
            };
            if object.type_name == cap_type {
                caps.push((id, object));
            }
        }
        ensure!(
            caps.len() == 1,
            "Expected exactly one native TreasuryCap object, found {}",
            caps.len()
        );
        let (object_id, cap_object) =
            caps.into_iter().next().require("Native TreasuryCap missing")?;
        cap_object
            .data
            .get(MOVE_UID_BYTES..MOVE_UID_BYTES + MOVE_U64_BYTES)
            .require("Malformed native TreasuryCap object data")?;
        CoinModule::read_treasury_cap_supply(&cap_object.data)
            .require("Native TreasuryCap object has no readable supply")?;
        let mut data = cap_object.data.clone();
        data[MOVE_UID_BYTES..MOVE_UID_BYTES + MOVE_U64_BYTES]
            .copy_from_slice(&total_supply.to_le_bytes());
        let stored = StoredObject {
            id: object_id.clone(),
            owner: cap_object.owner,
            owner_kind: cap_object.owner_kind,
            type_name: cap_object.type_name,
            data,
            version: cap_object.version.saturating_add(1),
        };
        self.save_object_record(&stored)
    }

    /// Issued supply for a token is the `u64` stored in its canonical
    /// `TreasuryCap<T>` object. A missing cap means zero issued supply; an
    /// ambiguous duplicate cap is a protocol error and must fail closed.
    pub fn issued_supply_for_token(&self, token_type: &str) -> Result<u64> {
        let wanted = CoinModule::normalize_token_type(token_type);
        let mut found = None::<u64>;

        for id in self.canonical_object_ids_for_supply()? {
            let Some(object) = self.load_supply_object(&id)? else {
                continue;
            };
            let Some((cap_token, cap_supply)) =
                Self::treasury_cap_token_supply(&object.type_name, &object.data)
            else {
                continue;
            };
            if CoinModule::normalize_token_type(&cap_token) != wanted {
                continue;
            }
            ensure!(found.is_none(), "Duplicate TreasuryCap objects for token {wanted}: {id}");
            found = Some(cap_supply);
        }

        Ok(found.unwrap_or(0))
    }

    /// Wallet-visible supply for one token. The index is recomputed from
    /// canonical objects and excludes coins embedded in holder objects, so it
    /// is an independent observation used by supply validation, never a source
    /// of issued supply.
    pub(crate) fn indexed_wallet_supply(&self, token_type: &str) -> Result<u64> {
        let token_type = CoinModule::normalize_token_type(token_type);
        Ok(self.compute_wallet_supply_index()?.get(&token_type).copied().unwrap_or(0))
    }
}
