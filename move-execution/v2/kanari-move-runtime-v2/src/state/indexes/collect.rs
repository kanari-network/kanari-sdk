// Copyright (c) KanariNetwork, Inc.
// SPDX-License-Identifier: Apache-2.0

//! Live-object collection for derived-index recomputation.

use move_core_types::account_address::AccountAddress;

use std::sync::Arc;

use super::{Result, StateManager, StoredObject};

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
    /// Single selection implementation: delegates to
    /// `storage::state_view::live_objects` over an overlay view of the
    /// pending writes (versioned layout only; legacy records are not
    /// consulted — DB is rebuilt to versioned layout).
    pub(crate) fn collect_live_objects_vec(&self) -> Result<Vec<(String, StoredObject)>> {
        let view: crate::StateViewRef =
            Arc::new(crate::storage::state_view::OverlayStateView::new(self.overlay.clone()));
        let objects = crate::storage::state_view::live_objects(&self.store, Some(&view))?;
        Ok(objects.into_iter().collect())
    }
}
