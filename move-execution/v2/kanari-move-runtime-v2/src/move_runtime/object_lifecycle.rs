// Copyright (c) KanariNetwork, Inc.
// SPDX-License-Identifier: Apache-2.0

use super::{
    AccountAddress, ChangeSet, Clock, ClockModule, Context, EpochStateModule, EpochStateRecord,
    GenesisModule, MoveRuntime, ObjectOwnerKind, Result, StateManager, StoredObject, UIDRecord,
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
            type_name: type_name.to_string(),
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

    /// Apply a genesis/bootstrap changeset to `state`.
    ///
    /// `supply.apply` stages the changeset's created/deleted objects into
    /// the state overlay (versioned entry + latest pointer); the overlay
    /// reaches the store only through the StateManager commit, so the
    /// changeset cannot be half-committed.
    pub(crate) fn commit_genesis_changeset(
        &self,
        state: &mut StateManager,
        cs: &ChangeSet,
        supply: SupplyValidation,
    ) -> Result<()> {
        supply.apply(state, cs)
    }

    /// Standalone (test/dev/tooling) persistence boundary for an executed
    /// host changeset.
    ///
    /// The consensus/engine path never calls this: it executes with
    /// `persist_runtime_state = false`, merges the returned changeset into
    /// its own [`StateManager`] overlay and commits at checkpoint
    /// boundaries. Direct runtime callers (examples, e2e harnesses,
    /// standalone tooling) that opt into persistence instead commit through
    /// a [`StateManager`] over the same store, so object and module writes
    /// pass the same overlay, pointer/blob guard, atomic batch and
    /// post-commit verification as the consensus path. There is no parallel
    /// direct-to-store object write path.
    pub(crate) fn commit_standalone_changeset(&self, cs: &ChangeSet) -> Result<()> {
        let store = self.state.store();
        // Reuse one StateManager per runtime. The mutex also serializes
        // standalone commits, matching the engine's single-writer commit
        // boundary. The handle is lightweight (no genesis/index/prune/supply
        // startup scan); every commit still runs the pointer/blob guard,
        // atomic batch and post-commit verification.
        let mut guard =
            self.standalone_state.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        if guard.is_none() {
            // Lightweight handle: no genesis/index/prune/supply startup work
            // (the standalone runtime never ran StateManager bootstrap). The
            // commit itself still enforces every pointer/blob invariant.
            *guard = Some(StateManager::new_commit_handle(
                store,
                kanari_types::address::GenesisAddresses::canonical(),
            ));
        }
        let state = guard.as_mut().expect("standalone state initialized above");
        // The standalone/dev boundary historically persisted objects and
        // module writes but not the host's durable witness-replay set: that
        // policy state is owned and committed by the consensus/checkpoint
        // layer (the production engine applies the full changeset, including
        // this key). Newly persisting it here would change dev/test semantics
        // (a module one-time witness could no longer seed multiple test
        // faucets across calls), so keep the standalone boundary scoped to
        // canonical state and leave cross-transaction claim policy to the
        // engine. Same-transaction duplicate claims are still rejected by the
        // claim extension's pending set.
        let mut persist_cs = cs.clone();
        persist_cs.move_writes.remove(kanari_system_natives::types::CLAIMED_WITNESSES_KEY);
        // The runtime already enforced coin/cap policy during execution; the
        // standalone boundary mirrors the engine's non-strict apply variant
        // rather than re-running the full supply scan.
        state.apply_changeset_without_supply_validation(&persist_cs)?;
        state.commit()?;
        drop(guard);
        // The runtime's object cache fronts the same store. Drop it so later
        // direct object reads reload the just-committed versions instead of
        // serving stale cached copies.
        self.object_storage.clear_cache().map_err(anyhow::Error::new)?;
        // Keep the module identity set and module read cache coherent for
        // real module writes. This must NOT rebuild the VM: the entry
        // execution path can still hold the VM read guard at the commit
        // point, and taking the VM write lock on the same thread deadlocks.
        // Publish callers reload the VM explicitly once their session guard
        // is released.
        let module_write = cs
            .move_writes
            .keys()
            .any(|key| key.starts_with(kanari_storage::keys::MODULE_KEY_PREFIX));
        if module_write {
            let module_ids = self.state.get_all_module_ids()?;
            *kanari_storage::sync::rw_write_or_recover(&self.published_modules) =
                module_ids.into_iter().collect();
            self.state.invalidate_module_read_cache();
        }
        Ok(())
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
    /// Bootstrap/fixture-only exact-version preload (StateManager-guarded commit).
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
    /// Bootstrap/fixture-only exact-version preload (StateManager-guarded commit).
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
        self.seed_stored_object(stored)
    }

    /// Exact-version fixture/bootstrap seed for one object.
    ///
    /// This is the ONLY supported way for test/tooling preload to place a
    /// pre-existing object at an arbitrary version: it deliberately bypasses
    /// changeset apply (which re-assigns versions and enforces transition
    /// invariants) but NOT the commit invariants. The versioned blob and its
    /// latest pointer are written in one atomic batch through the same
    /// [`StateManager::commit_with_raw_changes`] guard used by canonical
    /// commits (pointer/blob pre-check, post-write verification). Must never
    /// be called from consensus/transaction execution.
    pub(crate) fn seed_stored_object(&self, mut obj: StoredObject) -> Result<()> {
        let store = self.state.store();
        let mut guard =
            self.standalone_state.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        if guard.is_none() {
            *guard = Some(StateManager::new_commit_handle(
                store.clone(),
                kanari_types::address::GenesisAddresses::canonical(),
            ));
        }
        let state = guard.as_mut().expect("standalone state initialized above");
        obj.normalize_owner();
        let id = crate::common::ids::canonical_object_id(&obj.id)
            .ok_or_else(|| anyhow::anyhow!("invalid object id: {}", obj.id))?;
        obj.id = id.clone();
        if let Some(current) =
            state.store.load::<u64>(&crate::common::keys::object_latest_key(&id))?
            && obj.version < current
        {
            anyhow::bail!(
                "Refusing to seed older object version for {id}: current={current}, seed={}",
                obj.version
            );
        }
        let versioned_key = crate::common::keys::object_versioned_key(&id, obj.version);
        let updates = vec![
            (versioned_key, bcs::to_bytes(&obj)?),
            (crate::common::keys::object_latest_key(&id), bcs::to_bytes(&obj.version)?),
        ];
        state.commit_with_raw_changes(updates, Vec::new())?;
        drop(guard);

        // The object cache fronts the same store; drop it so the seeded object
        // is reloaded through the pointer path.
        self.object_storage.clear_cache().map_err(anyhow::Error::new)?;
        Ok(())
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
                type_name: clock_type,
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
                type_name: deny_type,
                data,
                version: INITIAL_OBJECT_VERSION,
            },
        ));
        self.commit_genesis_changeset(state, &changeset, SupplyValidation::Skip)?;
        Ok(deny_addr)
    }

    /// Seed the deny-list singleton for runtimes that do not run full genesis
    /// (e.g. the in-memory test/dev runtime). The fail-closed deny-list
    /// input/output policies require the singleton at `@0x403` to exist before
    /// any regulated-coin entry function executes; without it every such call
    /// is refused with the "singleton is missing" policy error.
    ///
    /// Mirrors the BCS that `ensure_deny_list` writes at genesis. The seed is
    /// committed through the same StateManager overlay + guarded commit path
    /// as every other object write (no direct store write).
    pub fn ensure_deny_list_singleton(&self) -> Result<()> {
        let (deny_addr, deny_id_hex, deny_type, data) = Self::deny_list_singleton()?;
        if self.object_storage.get_object(&deny_id_hex)?.is_some() {
            return Ok(());
        }

        let mut changeset = ChangeSet::new();
        changeset.created_objects.push((
            deny_id_hex,
            crate::changeset::CreatedObject {
                owner: AccountAddress::ZERO,
                owner_kind: ObjectOwnerKind::Shared { initial_shared_version: 1 },
                uid: Some(UIDRecord::new(deny_addr)),
                id: None,
                type_name: deny_type,
                data,
                version: INITIAL_OBJECT_VERSION,
            },
        ));
        self.commit_standalone_changeset(&changeset)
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
                type_name: existing.type_name,
                data,
                version,
            },
        ));
        Ok(changeset)
    }

    /// Deterministic address of the canonical system epoch-state object.
    pub fn system_epoch_object_id(&self) -> Result<AccountAddress> {
        crate::common::ids::derive_genesis_object_id(GenesisModule::EPOCH_STATE_TX_HASH_SEED)
    }

    /// Build the creation changeset for the canonical system epoch-state
    /// object at the supplied stored epoch. Callers apply it through the
    /// checkpoint snapshot (like the clock prologue) so a checkpoint that
    /// fails preparation leaves no orphan object in the store.
    pub fn build_system_epoch_creation_changeset(
        &self,
        epoch: u64,
        epoch_start_timestamp_ms: u64,
        epoch_duration_ms: u64,
    ) -> Result<ChangeSet> {
        let addr = self.system_epoch_object_id()?;
        let record = EpochStateRecord {
            id: UIDRecord::new(addr),
            epoch,
            epoch_start_timestamp_ms,
            epoch_duration_ms,
        };
        let epoch_type = {
            let module_id = EpochStateModule::get_module_id()?;
            format!(
                "{}::{}::{}",
                module_id.address().to_hex_literal(),
                module_id.name(),
                EpochStateModule::EPOCH_STATE_STRUCT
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
                uid: Some(record.id.clone()),
                id: None,
                type_name: epoch_type,
                data: bcs::to_bytes(&record).context("Failed to encode system epoch state")?,
                version: INITIAL_OBJECT_VERSION,
            },
        ));
        Ok(changeset)
    }

    /// Ensure the canonical system epoch-state object exists, creating it
    /// lazily at the supplied stored epoch and committing immediately.
    /// Direct/development callers only — checkpoint prologues must use
    /// [`Self::build_system_epoch_creation_changeset`] through the
    /// snapshot apply path so failed preparations cannot orphan it.
    pub fn ensure_system_epoch(
        &self,
        state: &mut StateManager,
        epoch: u64,
        epoch_start_timestamp_ms: u64,
        epoch_duration_ms: u64,
    ) -> Result<AccountAddress> {
        if let Some(id) = state.get_system_epoch_object_id()? {
            return Ok(id);
        }
        let changeset = self.build_system_epoch_creation_changeset(
            epoch,
            epoch_start_timestamp_ms,
            epoch_duration_ms,
        )?;
        self.commit_genesis_changeset(state, &changeset, SupplyValidation::Skip)?;
        self.system_epoch_object_id()
    }

    /// Build a consensus commit prologue changeset advancing the system
    /// epoch-state object to the supplied stored epoch values. Mirrors
    /// `consensus_commit_prologue` in `epoch_state.move`: the epoch must
    /// never move backwards.
    pub fn build_native_epoch_consensus_commit_prologue(
        &self,
        state: &StateManager,
        epoch_id: AccountAddress,
        epoch: u64,
        epoch_start_timestamp_ms: u64,
        epoch_duration_ms: u64,
    ) -> Result<ChangeSet> {
        let object_id = crate::common::ids::object_id_for_address(&epoch_id);
        let existing = state
            .get_object(&object_id)?
            .with_context(|| format!("System epoch-state object {object_id} not found"))?;
        let current: EpochStateRecord = bcs::from_bytes(&existing.data)
            .context("Failed to decode system epoch-state object for native prologue")?;
        ensure!(
            epoch >= current.epoch,
            "Epoch must not move backwards: new={} current={}",
            epoch,
            current.epoch
        );

        let record = EpochStateRecord {
            id: UIDRecord::new(epoch_id),
            epoch,
            epoch_start_timestamp_ms,
            epoch_duration_ms,
        };
        let data = bcs::to_bytes(&record).context("Failed to encode native epoch prologue")?;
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
                uid: Some(record.id),
                id: existing.id,
                type_name: existing.type_name,
                data,
                version,
            },
        ));
        Ok(changeset)
    }

    /// Sync the system epoch-state object to the supplied stored epoch
    /// inside the given (snapshot) state. Creation goes through the
    /// snapshot apply path — never an immediate store commit — so a
    /// checkpoint that fails preparation cannot orphan the object
    /// outside the committed state root.
    pub fn apply_native_epoch_prologue(
        &self,
        state: &mut StateManager,
        epoch: u64,
        epoch_start_timestamp_ms: u64,
        epoch_duration_ms: u64,
    ) -> Result<()> {
        let epoch_id = match state.get_system_epoch_object_id()? {
            Some(id) => id,
            None => {
                let creation = self.build_system_epoch_creation_changeset(
                    epoch,
                    epoch_start_timestamp_ms,
                    epoch_duration_ms,
                )?;
                state.apply_system_prologue_without_supply_validation(&creation)?;
                self.system_epoch_object_id()?
            }
        };
        let changeset = self.build_native_epoch_consensus_commit_prologue(
            state,
            epoch_id,
            epoch,
            epoch_start_timestamp_ms,
            epoch_duration_ms,
        )?;
        state.apply_system_prologue_without_supply_validation(&changeset)
    }
}
