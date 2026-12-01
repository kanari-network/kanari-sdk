// Copyright (c) KanariNetwork, Inc.
// SPDX-License-Identifier: Apache-2.0

//! Published packages are real immutable objects. Module names exposed by the
//! owner RPC are derived from these objects instead of per-address metadata.

use super::*;
use kanari_types::package::{Package, PackageModule};

impl StateManager {
    /// Module names published by `owner`, derived from canonical `Package`
    /// objects. Sorted for deterministic RPC output.
    pub fn owner_modules(&self, owner: AccountAddress) -> Result<Vec<String>> {
        let mut modules = BTreeSet::new();
        for (_, object) in
            self.query_objects(None, Some(&ObjectOwnerKind::Immutable), None, None, None)?
        {
            if !PackageModule::is_package_type(&object.type_) {
                continue;
            }
            let package = bcs::from_bytes::<Package>(&object.data)
                .context("Malformed immutable Package object")?;
            if package.publisher == owner {
                modules.extend(package.modules);
            }
        }
        Ok(modules.into_iter().collect())
    }

    pub(crate) fn package_index_ids(&self) -> Result<Vec<String>> {
        self.load_index_list(PACKAGE_INDEX_KEY)
    }
}
