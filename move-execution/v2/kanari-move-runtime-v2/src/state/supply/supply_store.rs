// Copyright (c) KanariNetwork, Inc.
// SPDX-License-Identifier: Apache-2.0

//! Supply reads and writes backed only by canonical `TreasuryCap<T>` objects.

use super::{
    CoinModule, GAS_COIN, KanariUnwrapExt, Result, StateManager, StoredObject, ensure, object_key,
};
use kanari_types::layout::{MOVE_U64_BYTES, MOVE_UID_BYTES};

impl StateManager {
    /// Update the native `TreasuryCap<KANARI>` object itself.
    ///
    /// There is deliberately no scalar supply record: the object bytes are the
    /// only authority for issued supply. Every writer therefore has to find the
    /// canonical object, mutate its `u64`, and bump its version through the
    /// normal object overlay.
    pub(crate) fn save_native_total_supply(&mut self, total_supply: u64) -> Result<()> {
        let cap_type = CoinModule::treasury_cap_type(GAS_COIN);
        let caps = self.query_objects(None, None, Some(&cap_type), None, None)?;
        ensure!(
            caps.len() == 1,
            "Expected exactly one native TreasuryCap object, found {}",
            caps.len()
        );
        let (object_id, created) = caps.into_iter().next().require("Native TreasuryCap missing")?;
        created
            .data
            .get(MOVE_UID_BYTES..MOVE_UID_BYTES + MOVE_U64_BYTES)
            .require("Malformed native TreasuryCap object data")?;
        CoinModule::read_treasury_cap_supply(&created.data)
            .require("Native TreasuryCap object has no readable supply")?;
        let mut data = created.data.clone();
        data[MOVE_UID_BYTES..MOVE_UID_BYTES + MOVE_U64_BYTES]
            .copy_from_slice(&total_supply.to_le_bytes());
        let stored = StoredObject {
            id: object_id.clone(),
            owner: created.owner,
            owner_kind: created.owner_kind,
            type_name: created.type_,
            data,
            version: created.version.saturating_add(1),
        };
        self.save_internal(&object_key(&object_id), &stored)
    }

    /// Issued supply for a token is the `u64` stored in its canonical
    /// `TreasuryCap<T>` object. A missing cap means zero issued supply; an
    /// ambiguous duplicate cap is a protocol error and must fail closed.
    pub fn issued_supply_for_token(&self, token_type: &str) -> Result<u64> {
        let wanted = CoinModule::normalize_token_type(token_type);
        let mut found = None::<u64>;

        for (object_id, object) in self.query_objects(None, None, None, None, None)? {
            let Some((cap_token, cap_supply)) =
                Self::treasury_cap_token_supply(&object.type_, &object.data)
            else {
                continue;
            };
            if CoinModule::normalize_token_type(&cap_token) != wanted {
                continue;
            }
            ensure!(
                found.is_none(),
                "Duplicate TreasuryCap objects for token {wanted}: {object_id}"
            );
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
