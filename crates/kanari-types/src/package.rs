// Copyright (c) KanariNetwork, Inc.
// SPDX-License-Identifier: Apache-2.0

//! Canonical `Package` object bindings shared by the Move runtime, state layer,
//! and RPC queries. Published modules are represented by immutable objects,
//! never by per-address metadata rows.

use crate::address::Address;
use crate::object::UIDRecord;
use move_core_types::account_address::AccountAddress;
use move_core_types::language_storage::StructTag;
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use std::str::FromStr;

/// BCS payload of the immutable system `Package` object.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Package {
    pub id: UIDRecord,
    pub publisher: AccountAddress,
    pub modules: BTreeSet<String>,
}

impl Package {
    pub fn new(
        object_id: AccountAddress,
        publisher: AccountAddress,
        modules: BTreeSet<String>,
    ) -> Self {
        Self { id: UIDRecord::new(object_id), publisher, modules }
    }

    pub fn modules(&self) -> &BTreeSet<String> {
        &self.modules
    }
}

/// Module/struct/layout constants for the system `Package` object.
pub struct PackageModule;

impl PackageModule {
    pub const MODULE: &'static str = "package";
    pub const PACKAGE_STRUCT: &'static str = "Package";

    /// Domain separator for per-module init pseudo transaction hashes on publish.
    pub const INIT_TX_HASH_DOMAIN: &'static [u8] = b"kanari-package-init-v1";

    /// Domain separator for canonical immutable `Package` object ids.
    pub const OBJECT_ID_DOMAIN: &'static [u8] = b"Kanari-Package-Object-v1\0";

    pub fn type_tag() -> String {
        format!("{}::{}::{}", Address::KANARI_SYSTEM_ADDRESS, Self::MODULE, Self::PACKAGE_STRUCT)
    }

    pub fn is_package_type(type_name: &str) -> bool {
        let Ok(tag) = StructTag::from_str(type_name) else {
            return false;
        };
        tag.address == Address::kanari_system_account_address()
            && tag.module_id().name().as_str() == Self::MODULE
            && tag.name.as_str() == Self::PACKAGE_STRUCT
    }
}
