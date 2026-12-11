// Copyright (c) KanariNetwork, Inc.
// SPDX-License-Identifier: Apache-2.0

use super::{
    AccountAddress, ChangeSet, Clock, ClockModule, Context, GenesisModule, KanariUnwrapExt,
    MoveRuntime, ObjectOwnerKind, Result, StateManager, StoredObject, UIDRecord,
    default_owner_kind_for_type, ensure,
};
use kanari_types::layout::{MOVE_U64_BYTES, MOVE_UID_BYTES};
use kanari_types::object::INITIAL_OBJECT_VERSION;

/// Whether a host-built changeset's coin/cap invariants are checked before it
/// is applied to state.
///
/// Changesets produced by Move code carry `Coin<T>`/`TreasuryCap<T>` objects
/// and must satisfy the invariants. Host-built changesets for a single
/// well-known object (system clock, deny-list singleton) touch no coin or cap,
/// so they use the skip path and still land as ordinary objects.
pub enum SupplyValidation {
    /// `StateManager::apply_changeset`: module publishes and framework
    /// `init` results.
    Enforce,
    /// `StateManager::apply_changeset_without_supply_validation`.
    Skip,
}

impl SupplyValidation {
    fn apply(self, state: &mut StateManager, cs: &ChangeSet) -> Result<()> {
        match self {
            Self::Enforce => state.apply_changeset(cs),
            Self::Skip => state.apply_changeset_without_supply_validation(cs),
        }
    }
}

impl MoveRuntime {
    /// Parse an object-id string into an address, `None` when it is not a
    /// valid hex-encoded Move address.
    fn address_from_object_id(object_id: &str) -> Option<AccountAddress> {
        AccountAddress::from_hex_literal(object_id).ok()
    }

    /// Convert an object-id string into a `UIDRecord` when possible.
    fn uid_from_object_id(object_id: &str) -> Option<kanari_types::object::UIDRecord> {
        Self::address_from_object_id(object_id).map(kanari_types::object::UIDRecord::new)
    }

    /// Convert an object-id string into an `IDRecord` when possible.
    fn id_from_object_id(object_id: &str) -> Option<kanari_types::object::IDRecord> {
        Self::address_from_object_id(object_id).map(kanari_types::object::IDRecord::new)
    }

    pub(super) fn build_created_object(
        owner: AccountAddress,
        owner_kind: kanari_types::transaction::ObjectOwnerKind,
        object_id: &str,
        type_name: &str,
        data: Vec<u8>,
        version: u64,
    ) -> crate::changeset::CreatedObject {
        crate::changeset::CreatedObject {
            owner,
            owner_kind,
            uid: Self::uid_from_object_id(object_id),
            id: Self::id_from_object_id(object_id),
            type_: type_name.to_string(),
            data,
            version,
        }
    }

    pub(super) fn upsert_created_object(
        &self,
        cs: &mut ChangeSet,
        owner: AccountAddress,
        owner_kind: kanari_types::transaction::ObjectOwnerKind,
        object_id: &str,
        type_name: &str,
        data: Vec<u8>,
        version: u64,
        _source: &str,
    ) {
        let updated_obj =
            Self::build_created_object(owner, owner_kind, object_id, type_name, data, version);
        cs.created_objects.retain(|(k, _)| k != object_id);
        cs.created_objects.push((object_id.to_string(), updated_obj));
    }

    /// Persist created objects from a changeset to the object store.
    pub fn persist_created_objects(&self, cs: &ChangeSet) -> Result<()> {
        for (id, created) in &cs.created_objects {
            let stored = StoredObject {
                id: id.clone(),
                owner: created.owner,
                owner_kind: created.owner_kind.clone(),
                type_name: created.type_.clone(),
                data: created.data.clone(),
                version: created.version,
            };
            self.object_storage.store_object(stored).map_err(anyhow::Error::new)?;
        }
        Ok(())
    }

    /// Persist deleted objects from a changeset to the object store.
    pub fn persist_deleted_objects(&self, cs: &ChangeSet) -> Result<()> {
        for obj_id in &cs.deleted_objects {
            self.object_storage.delete_object(obj_id).map_err(anyhow::Error::new)?;
        }
        Ok(())
    }

    /// Apply a genesis/bootstrap changeset to `state` and persist the objects
    /// it recorded.
    ///
    /// Every bootstrap path performs this trio; keeping it in one place means
    /// a changeset can never be half-committed — either it lands in state and
    /// the objects reach the store, or neither happens.
    pub(crate) fn commit_genesis_changeset(
        &self,
        state: &mut StateManager,
        cs: &ChangeSet,
        supply: SupplyValidation,
    ) -> Result<()> {
        supply.apply(state, cs)?;
        self.persist_created_objects(cs)?;
        self.persist_deleted_objects(cs)
    }

    /// Apply an execution's Move write set to persistent storage and persist
    /// the objects it recorded, in one step so the two cannot drift apart.
    pub(crate) fn apply_and_persist_move_changeset(
        &self,
        move_cs: move_core_types::effects::ChangeSet,
        cs: &ChangeSet,
    ) -> Result<()> {
        self.apply_move_changeset(move_cs)?;
        self.persist_created_objects(cs)?;
        self.persist_deleted_objects(cs)
    }

    /// Preload an object snapshot into the object cache before execution.
    ///
    /// The owner kind is inferred from the type (Clock → Shared,
    /// CoinMetadata → Immutable, otherwise address-owned). Callers that
    /// hold the authoritative `CreatedObject` should prefer
    /// [`Self::preload_object_snapshot_with_kind`]: inference silently
    /// downgrades shared objects (owner = zero address) to
    /// address-owned-by-zero, which entry binding then rejects for
    /// mutable borrows.
    pub fn preload_object_snapshot(
        &self,
        object_id: &str,
        owner: AccountAddress,
        type_name: &str,
        data: Vec<u8>,
        version: u64,
    ) -> Result<()> {
        self.preload_object_snapshot_with_kind(
            object_id,
            owner,
            default_owner_kind_for_type(type_name, owner),
            type_name,
            data,
            version,
        )
    }

    /// Preload an object snapshot preserving its authoritative owner kind
    /// (e.g. `Shared` for objects created via `transfer::share_object`,
    /// whose stored owner field is the zero address).
    pub fn preload_object_snapshot_with_kind(
        &self,
        object_id: &str,
        owner: AccountAddress,
        owner_kind: kanari_types::transaction::ObjectOwnerKind,
        type_name: &str,
        data: Vec<u8>,
        version: u64,
    ) -> Result<()> {
        let stored = StoredObject {
            id: object_id.to_string(),
            owner,
            owner_kind,
            type_name: type_name.to_string(),
            data,
            version,
        };
        self.object_storage.store_object(stored).require("Object storage operation failed")
    }

    /// Ensure the canonical system clock object exists.
    pub fn ensure_system_clock(&self, state: &mut StateManager) -> Result<AccountAddress> {
        if let Some(id) = state.get_system_clock_object_id()? {
            return Ok(id);
        }

        let addr = crate::common::ids::derive_genesis_object_id(GenesisModule::CLOCK_TX_HASH_SEED)?;
        let clock =
            Clock { id: UIDRecord::new(addr), timestamp_ms: GenesisModule::GENESIS_TIMESTAMP_MS };
        let clock_type = {
            let module_id = ClockModule::get_module_id()?;
            format!(
                "{}::{}::{}",
                module_id.address().to_hex_literal(),
                module_id.name(),
                ClockModule::CLOCK_STRUCT
            )
        };
        let mut changeset = ChangeSet::new();
        changeset.created_objects.push((
            crate::common::ids::object_id_for_address(&addr),
            crate::changeset::CreatedObject {
                owner: AccountAddress::ZERO,
                owner_kind: kanari_types::transaction::ObjectOwnerKind::Shared {
                    initial_shared_version: 1,
                },
                uid: Some(clock.id.clone()),
                id: None,
                type_: clock_type,
                data: bcs::to_bytes(&clock).context("Failed to encode system clock")?,
                version: INITIAL_OBJECT_VERSION,
            },
        ));
        self.commit_genesis_changeset(state, &changeset, SupplyValidation::Skip)?;
        Ok(addr)
    }

    /// Canonical identity and BCS payload of the genesis deny-list singleton.
    fn deny_list_singleton() -> Result<(AccountAddress, String, String, Vec<u8>)> {
        let deny_addr = kanari_types::deny_list::DenyListModule::deny_list_object_id()
            .context("invalid deny-list well-known object id")?;
        let deny_id_hex = crate::common::ids::object_id_for_address(&deny_addr);

        // Deterministic address for the embedded `Bag` sub-object, domain
        // separated from the clock so the two never collide.
        let bag_addr = crate::common::ids::derive_genesis_object_id(
            GenesisModule::DENY_LIST_BAG_TX_HASH_SEED,
        )?;

        // `DenyList { id: UID, lists: Bag { id: UID, size: u64 } }`.
        let mut data = Vec::with_capacity(2 * MOVE_UID_BYTES + MOVE_U64_BYTES);
        data.extend_from_slice(deny_addr.as_ref());
        data.extend_from_slice(bag_addr.as_ref());
        data.extend_from_slice(&GenesisModule::INITIAL_ORDINAL.to_le_bytes());

        let deny_type = kanari_types::deny_list::DenyListModule::type_path();
        Ok((deny_addr, deny_id_hex, deny_type, data))
    }

    /// Ensure the shared deny-list singleton exists at `deny_list_object_id()`
    /// (`@0x403`), creating it natively at genesis if absent.
    ///
    /// `kanari_system::deny_list::create` derives its object id from
    /// `object::new(ctx)`, so it can never land on the documented well-known
    /// address. Instead we build the exact `DenyList { id, lists }` BCS
    /// (`DenyList` = `UID` ++ `Bag`, `Bag` = `UID` ++ `u64`) with the outer id
    /// pinned to `0x403`. The embedded `Bag` starts empty; `deny_list::v1_add`
    /// creates the per-type list lazily on first use.
    pub fn ensure_deny_list(&self, state: &mut StateManager) -> Result<AccountAddress> {
        let (deny_addr, deny_id_hex, deny_type, data) = Self::deny_list_singleton()?;
        if state.get_object(&deny_id_hex)?.is_some() {
            return Ok(deny_addr);
        }

        let mut changeset = ChangeSet::new();
        changeset.created_objects.push((
            deny_id_hex,
            crate::changeset::CreatedObject {
                owner: AccountAddress::ZERO,
                owner_kind: ObjectOwnerKind::Shared { initial_shared_version: 1 },
                uid: Some(UIDRecord::new(deny_addr)),
                id: None,
                type_: deny_type,
                data,
                version: INITIAL_OBJECT_VERSION,
            },
        ));
        self.commit_genesis_changeset(state, &changeset, SupplyValidation::Skip)?;
        Ok(deny_addr)
    }

    /// Seed the deny-list singleton into the object store for runtimes that
    /// do not run full genesis (e.g. the in-memory test/dev runtime). The
    /// fail-closed deny-list input/output policies require the singleton at
    /// `@0x403` to exist before any regulated-coin entry function executes;
    /// without it every such call is refused with the "singleton is missing"
    /// policy error.
    ///
    /// Mirrors the BCS that `ensure_deny_list` writes at genesis, but writes
    /// directly through the object store since there is no `StateManager`
    /// transaction overlay to commit through.
    pub fn ensure_deny_list_singleton(&self) -> Result<()> {
        let (_, deny_id_hex, deny_type, data) = Self::deny_list_singleton()?;
        if self.object_storage.get_object(&deny_id_hex)?.is_some() {
            return Ok(());
        }

        let stored = StoredObject {
            id: deny_id_hex,
            owner: AccountAddress::ZERO,
            owner_kind: ObjectOwnerKind::Shared { initial_shared_version: 1 },
            type_name: deny_type,
            data,
            version: INITIAL_OBJECT_VERSION,
        };
        self.object_storage.store_object(stored).map_err(anyhow::Error::new)?;
        Ok(())
    }

    /// Build a consensus commit prologue changeset for the native clock object.
    pub fn build_native_clock_consensus_commit_prologue(
        &self,
        state: &StateManager,
        clock_id: AccountAddress,
        timestamp_ms: u64,
    ) -> Result<ChangeSet> {
        let object_id = crate::common::ids::object_id_for_address(&clock_id);
        let existing = state
            .get_object(&object_id)?
            .with_context(|| format!("System clock object {object_id} not found"))?;
        let current_clock: Clock = bcs::from_bytes(&existing.data)
            .context("Failed to decode system clock object for native prologue")?;
        ensure!(
            timestamp_ms >= current_clock.timestamp_ms,
            "Clock timestamp is not monotonic: new={} current={}",
            timestamp_ms,
            current_clock.timestamp_ms
        );

        let clock = Clock { id: UIDRecord::new(clock_id), timestamp_ms };
        let data = bcs::to_bytes(&clock).context("Failed to encode native clock prologue")?;
        let version = if data == existing.data {
            existing.version
        } else {
            existing.version.saturating_add(1)
        };

        let mut changeset = ChangeSet::new();
        changeset.created_objects.push((
            object_id,
            crate::changeset::CreatedObject {
                owner: existing.owner,
                owner_kind: existing.owner_kind,
                uid: Some(clock.id),
                id: existing.id,
                type_: existing.type_,
                data,
                version,
            },
        ));
        Ok(changeset)
    }
}
