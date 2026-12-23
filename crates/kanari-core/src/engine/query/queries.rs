// Copyright (c) KanariNetwork, Inc.
// SPDX-License-Identifier: Apache-2.0

//! Consensus types for kanari-core.
//! DAG block primitives are imported directly from `mysticeti`.
//! This module only defines kanari-specific types such as [`Checkpoint`].
//!
use kanari_rpc_api::ObjectInfo;
use kanari_rpc_api::{
    BlockData, BlockchainStats, CanonicalStateDiffResponse, CanonicalStateEntry,
    CanonicalStateSnapshotResponse, CompareCanonicalStateSnapshotRequest, FullBlockData, OwnerInfo,
    RpcObjectOwnerKindFilter, SmtStatusResponse,
};
use kanari_types::address::Address as KanariAddress;
use kanari_types::transaction::{ObjectOwnerKind, ObjectRef};
use log::info;
use std::sync::RwLockReadGuard;

use super::{
    AccountAddress, Context, CreatedObject, DEFAULT_DAG_VERTICES_PER_CHECKPOINT_SYNC,
    DEFAULT_MAX_SNAPSHOT_ENTRIES, GAS_COIN, KanariUnwrapExt, MAX_DAG_VERTICES_PER_CHECKPOINT_SYNC,
    MAX_REMOTE_SNAPSHOT_ENTRIES, MIN_DAG_VERTICES_PER_CHECKPOINT_SYNC, Result, StateManager,
    decode_hex_exact,
};
use crate::{BlockchainEngine, Checkpoint, CheckpointSyncData};

impl BlockchainEngine {
    fn dag_vertices_per_checkpoint_sync() -> usize {
        // Checkpoint sync is sequential, so the receiver normally already has
        // the previous round. Crash/restart catch-up can be further behind and
        // needs enough signed Mysticeti evidence to rebuild the local DAG.
        kanari_types::env::env_usize_clamped(
            "KANARI_DAG_VERTICES_PER_CHECKPOINT_SYNC",
            DEFAULT_DAG_VERTICES_PER_CHECKPOINT_SYNC,
            MIN_DAG_VERTICES_PER_CHECKPOINT_SYNC,
            MAX_DAG_VERTICES_PER_CHECKPOINT_SYNC,
        )
    }

    /// Returns the current SMT (Sparse Merkle Tree) status with optional diagnostics.
    ///
    /// An audit recomputes the canonical state root from live state and
    /// compares it against the latest checkpoint's committed root (`consistent`
    /// / `consistency_error`). Without a persisted SMT in the runtime this is
    /// the meaningful root check the endpoint exists for.
    pub fn smt_status(&self, audit: bool) -> Result<SmtStatusResponse> {
        let diagnostics = self.state_read().smt_diagnostics(audit)?;
        let stats = self.try_get_stats()?;
        let (audit_performed, consistent, consistency_error) = if audit {
            let normalize = |hash: &str| hash.trim().trim_start_matches("0x").to_ascii_lowercase();
            let matches = normalize(&diagnostics.effective_root) == normalize(&stats.state_root);
            (
                true,
                Some(matches),
                (!matches).then(|| {
                    format!(
                        "computed state root {} does not match latest checkpoint root {}",
                        diagnostics.effective_root, stats.state_root
                    )
                }),
            )
        } else {
            (false, None, None)
        };
        Ok(SmtStatusResponse {
            height: stats.height,
            checkpoint_state_root: stats.state_root,
            enabled: diagnostics.enabled,
            persisted_root: diagnostics.persisted_root,
            effective_root: diagnostics.effective_root,
            overlay_entries: diagnostics.overlay_entries,
            overlay_updates: diagnostics.overlay_updates,
            overlay_deletes: diagnostics.overlay_deletes,
            canonical_membership_changed: diagnostics.canonical_membership_changed,
            runtime_schema_version: diagnostics.runtime_schema_version,
            expected_runtime_schema_version: diagnostics.expected_runtime_schema_version,
            audit_requested: diagnostics.audit_requested,
            audit_performed,
            persisted_leaf_count: diagnostics.persisted_leaf_count,
            consistent,
            consistency_error,
        })
    }

    /// Returns up to `limit` (capped at `DEFAULT_MAX_SNAPSHOT_ENTRIES`) canonical state
    /// snapshot entries, optionally filtered by `prefix`.
    pub fn canonical_state_snapshot_entries(
        &self,
        limit: Option<usize>,
        prefix: Option<&str>,
    ) -> Result<Vec<CanonicalStateEntry>> {
        let effective_limit =
            limit.unwrap_or(DEFAULT_MAX_SNAPSHOT_ENTRIES).min(DEFAULT_MAX_SNAPSHOT_ENTRIES);

        if effective_limit == 0 {
            return Ok(Vec::new());
        }

        let state = self.state_read();
        let entries = state
            .try_canonical_state_entries_limit(effective_limit, prefix.map(str::as_bytes))?
            .into_iter()
            .map(|(key, value)| CanonicalStateEntry {
                key: String::from_utf8_lossy(&key).into_owned(),
                value: hex::encode(value),
            })
            .collect();
        Ok(entries)
    }

    /// Returns a canonical state snapshot response including metadata and entries.
    pub fn canonical_state_snapshot_response(
        &self,
        limit: Option<usize>,
        prefix: Option<&str>,
    ) -> Result<CanonicalStateSnapshotResponse> {
        let entries = self.canonical_state_snapshot_entries(limit, prefix)?;
        Ok(CanonicalStateSnapshotResponse {
            height: self.try_get_stats()?.height,
            state_root: self.latest_checkpoint_state_root_hex(),
            entry_count: entries.len(),
            entries,
        })
    }

    /// Compares the local canonical state against a remote snapshot and reports differences.
    ///
    /// NOTE: This function loads the full local canonical state snapshot into memory
    /// and compares it against the remote entries. For state at 100B+ entry scale,
    /// prefer pagination/streaming diff protocols over loading entire snapshots,
    /// as loading all entries simultaneously can cause OOM on very large states.
    ///
    /// No entry-count limit is enforced here; operators who want a hard cap should
    /// validate `req.entries.len()` before calling this function, or implement a
    /// streaming diff protocol that compares entries in bounded chunks.
    pub fn compare_canonical_state_snapshot(
        &self,
        req: &CompareCanonicalStateSnapshotRequest,
    ) -> Result<CanonicalStateDiffResponse> {
        use std::collections::BTreeMap;

        // Validate remote input size FIRST to prevent memory amplification
        // from a malicious remote peer sending millions of entries.
        anyhow::ensure!(
            req.entries.len() <= MAX_REMOTE_SNAPSHOT_ENTRIES,
            "Remote snapshot has {} entries, exceeds limit {}",
            req.entries.len(),
            MAX_REMOTE_SNAPSHOT_ENTRIES
        );

        // Compare against the FULL local snapshot. The entry cap on the RPC
        // response is a payload-size guard, not a statement about local state:
        // applying it here reported a false "missing on left" divergence for
        // every remote entry past the cap once local state grew larger. The
        // state layer materializes the snapshot either way, so this adds no
        // memory.
        let local_map = self
            .state_read()
            .try_canonical_state_snapshot()?
            .into_iter()
            .map(|(key, value)| (String::from_utf8_lossy(&key).into_owned(), hex::encode(value)))
            .collect::<BTreeMap<_, _>>();
        let remote_map = req
            .entries
            .iter()
            .map(|entry| (entry.key.clone(), entry.value.clone()))
            .collect::<BTreeMap<_, _>>();

        let first_divergence = Self::first_map_divergence(
            &local_map,
            &remote_map,
            |key: &String| key.clone(),
            |value: &String| value.clone(),
        );

        Ok(CanonicalStateDiffResponse {
            height: self.try_get_stats()?.height,
            state_root: self.latest_checkpoint_state_root_hex(),
            local_entry_count: local_map.len(),
            remote_entry_count: remote_map.len(),
            first_divergence,
        })
    }

    /// Attempts to dump the canonical state snapshot as key-value pairs.
    pub fn try_canonical_state_snapshot_dump(
        &self,
        limit: Option<usize>,
    ) -> Result<Vec<(String, String)>> {
        Ok(self
            .canonical_state_snapshot_entries(limit, None)?
            .into_iter()
            .map(|entry| (entry.key, entry.value))
            .collect())
    }

    /// Describes the first diverging entry between two maps, if any.
    /// Key/value rendering is injected so byte maps and string maps share
    /// one comparison loop with identical conflict decisions.
    fn first_map_divergence<K: Ord, V: PartialEq>(
        left: &std::collections::BTreeMap<K, V>,
        right: &std::collections::BTreeMap<K, V>,
        fmt_key: impl Fn(&K) -> String,
        fmt_val: impl Fn(&V) -> String,
    ) -> Option<String> {
        use std::collections::BTreeSet;
        let mut all_keys: BTreeSet<&K> = BTreeSet::new();
        all_keys.extend(left.keys());
        all_keys.extend(right.keys());

        for key in all_keys {
            match (left.get(key), right.get(key)) {
                (Some(left_value), Some(right_value)) if left_value == right_value => {}
                (Some(left_value), Some(right_value)) => {
                    return Some(format!(
                        "key={} left={} right={}",
                        fmt_key(key),
                        fmt_val(left_value),
                        fmt_val(right_value)
                    ));
                }
                (Some(left_value), None) => {
                    return Some(format!(
                        "key={} missing_on_right left={}",
                        fmt_key(key),
                        fmt_val(left_value)
                    ));
                }
                (None, Some(right_value)) => {
                    return Some(format!(
                        "key={} missing_on_left right={}",
                        fmt_key(key),
                        fmt_val(right_value)
                    ));
                }
                (None, None) => {}
            }
        }
        None
    }

    /// Attempts to find the first diverging key between two engines' canonical states.
    pub fn try_first_canonical_state_divergence(&self, other: &Self) -> Result<Option<String>> {
        let left = self.state_read().try_canonical_state_snapshot()?;
        let right = other.state_read().try_canonical_state_snapshot()?;

        Ok(Self::first_map_divergence(
            &left,
            &right,
            |key| String::from_utf8_lossy(key).into_owned(),
            |value| hex::encode(value),
        ))
    }

    /// Returns the hex-encoded hash of the latest checkpoint.
    pub fn latest_checkpoint_hash_hex(&self) -> String {
        let chain = self.blockchain_read_for_query("latest_checkpoint_hash_hex");
        chain.latest_checkpoint().hash().map_or_default(hex::encode)
    }

    /// Returns the hex-encoded state root of the latest checkpoint.
    #[must_use]
    pub fn latest_checkpoint_state_root_hex(&self) -> String {
        let chain = self.blockchain_read_for_query("latest_checkpoint_state_root_hex");
        hex::encode(&chain.latest_checkpoint().state_root)
    }

    /// Returns canonical blockchain stats. A failure to compute them is
    /// fail-closed: no partial or substituted stats are ever produced.
    #[must_use]
    pub fn get_stats(&self) -> BlockchainStats {
        self.try_get_stats().invariant("failed to compute blockchain stats")
    }

    /// Attempts to return full blockchain statistics, propagating any errors.
    pub fn try_get_stats(&self) -> Result<BlockchainStats> {
        // Snapshot the state and release its lock before the O(state) scans
        // below: holding the live read guard would stall checkpoint writes for
        // the whole owner/supply walk (the clone shares the canonical store and
        // sees a consistent overlay snapshot).
        let state = {
            let live = self.state_read();
            live.clone()
        };
        let pending_transactions = self.pending_transaction_len();

        // Stored epoch state, advanced at checkpoint commit — the same
        // value execution stamps into `tx_context::epoch` and admission
        // uses for zkLogin expiry.
        let (
            height,
            epoch,
            epoch_start_timestamp_ms,
            epoch_duration_ms,
            total_blocks,
            total_transactions,
            state_root,
        ) = {
            let chain = self.blockchain_read();
            (
                chain.height(),
                chain.epoch(),
                chain.epoch_start_timestamp_ms(),
                chain.epoch_duration_ms(),
                chain.dag_checkpoints.len(),
                chain.get_transaction_count(),
                hex::encode(&chain.latest_checkpoint().state_root),
            )
        };
        Ok(BlockchainStats {
            height,
            epoch,
            epoch_start_timestamp_ms,
            epoch_duration_ms,
            committee_authorities: self.effective_committee(epoch).0,
            total_blocks,
            total_transactions,
            pending_transactions,
            total_owners: state.try_owner_count()?,
            total_supply: state.issued_supply_for_token(GAS_COIN)?,
            state_root,
        })
    }

    /// Lifetime committed transaction count. O(1): the chain keeps a
    /// persisted counter, so callers that only need the count do not have to
    /// walk history (or pay for the owner/supply scans in [`Self::try_get_stats`]).
    #[must_use]
    pub fn transaction_count(&self) -> usize {
        self.blockchain_read().get_transaction_count()
    }

    fn build_owner_info(
        &self,
        state: &StateManager,
        owner_input: &str,
        address: AccountAddress,
        modules: Vec<String>,
        owned_objects: Vec<ObjectInfo>,
    ) -> Result<OwnerInfo> {
        let balances = state
            .resolve_owner_token_balances(address)
            .with_context(|| format!("Failed to resolve token balances for owner {owner_input}"))?;
        let owned_object_count = owned_objects.len();

        Ok(OwnerInfo {
            owner: format!("{address:#x}"),
            modules,
            balances,
            owned_object_count: Some(owned_object_count),
            owned_objects: Some(owned_objects),
        })
    }

    /// Returns owner info for an address, logging and returning None on failure.
    #[must_use]
    pub fn get_owner_info(&self, owner: &str) -> Option<OwnerInfo> {
        match self.try_get_owner_info(owner) {
            Ok(info) => info,
            Err(error) => {
                log::error!("Failed to query owner info for {owner}: {error:#}");
                None
            }
        }
    }

    /// Attempts to return detailed owner info, propagating any errors.
    ///
    /// Ownership is object-based: an address becomes an owner by holding an
    /// object, and published modules come from its immutable `Package`
    /// objects. There is no per-address metadata row to bootstrap.
    pub fn try_get_owner_info(&self, owner: &str) -> Result<Option<OwnerInfo>> {
        let state = self.state_read();
        // Lenient parse: the zero address is a legitimate queryable
        // owner (every shared system object lives under it), even
        // though write paths reject it as a sender/recipient.
        let address = KanariAddress::parse_to_account_address_lenient(owner)?;
        let modules = state.owner_modules(address)?;
        let owned_objects = self.resolve_account_objects(&state, &address)?;
        if owned_objects.is_empty() && address != AccountAddress::ZERO {
            return Ok(None);
        }
        self.build_owner_info(&state, owner, address, modules, owned_objects).map(Some)
    }

    /// Returns all objects of a given type.
    pub fn get_objects_by_type(&self, object_type: &str) -> Result<Vec<ObjectInfo>> {
        self.query_objects(None, None, Some(object_type), None, None)
    }

    /// Converts a `CreatedObject` into an `ObjectInfo` for RPC responses.
    pub(crate) fn object_info_from_created_object(id: String, obj: CreatedObject) -> ObjectInfo {
        let digest = obj.digest(&id);
        ObjectInfo {
            id,
            owner: format!("{:#x}", obj.owner),
            owner_kind: obj.owner_kind,
            type_: obj.type_name,
            data: obj.data,
            version: obj.version,
            digest: Some(digest),
        }
    }

    /// Queries objects by owner, type, and version range.
    pub fn query_objects(
        &self,
        owner: Option<&str>,
        owner_kind: Option<RpcObjectOwnerKindFilter>,
        object_type: Option<&str>,
        min_version: Option<u64>,
        max_version: Option<u64>,
    ) -> Result<Vec<ObjectInfo>> {
        self.query_objects_paged(
            owner,
            owner_kind,
            object_type,
            min_version,
            max_version,
            None,
            None,
        )
        .map(|(objects, _)| objects)
    }

    /// [`Self::query_objects`] with page size and cursor. Returns the page and
    /// the cursor for the next page (`None` when exhausted).
    #[allow(clippy::too_many_arguments)]
    pub fn query_objects_paged(
        &self,
        owner: Option<&str>,
        owner_kind: Option<RpcObjectOwnerKindFilter>,
        object_type: Option<&str>,
        min_version: Option<u64>,
        max_version: Option<u64>,
        limit: Option<usize>,
        cursor: Option<&str>,
    ) -> Result<(Vec<ObjectInfo>, Option<String>)> {
        let state = self.state_read();
        // Lenient: the zero address owns every shared system object and
        // must stay queryable through this read path.
        let owner_addr = owner.map(KanariAddress::parse_to_account_address_lenient).transpose()?;
        let owner_kind_filter = owner_kind.as_ref().map(|kind| match kind {
            RpcObjectOwnerKindFilter::Address => ObjectOwnerKind::AddressOwner(String::new()),
            RpcObjectOwnerKindFilter::Shared => {
                ObjectOwnerKind::Shared { initial_shared_version: 1 }
            }
            RpcObjectOwnerKindFilter::Immutable => ObjectOwnerKind::Immutable,
        });
        let page = state.query_objects_paged(
            owner_addr,
            owner_kind_filter.as_ref(),
            object_type,
            min_version,
            max_version,
            limit,
            cursor,
        )?;
        let next_cursor = match (limit, page.last()) {
            (Some(limit), Some((id, _))) if page.len() >= limit => Some(id.clone()),
            _ => None,
        };
        Ok((
            page.into_iter()
                .map(|(id, obj)| Self::object_info_from_created_object(id, obj))
                .collect(),
            next_cursor,
        ))
    }

    /// Returns an object matching the given object reference, or None if not found.
    pub fn get_object_by_ref(&self, object_ref: &ObjectRef) -> Result<Option<ObjectInfo>> {
        let state = self.state_read();
        let Some(obj) = state.get_object(&object_ref.object_id)? else {
            return Ok(None);
        };
        if obj.version != object_ref.version {
            return Ok(None);
        }
        if obj.digest(&object_ref.object_id) != object_ref.digest {
            return Ok(None);
        }
        let Some(canonical_id) = kanari_types::object::canonical_object_id(&object_ref.object_id)
        else {
            // A non-canonicalizable id never names an object.
            return Ok(None);
        };
        Ok(Some(Self::object_info_from_created_object(canonical_id, obj)))
    }

    /// Returns the bytecode of a module at the given address, or None if not found.
    ///
    /// Panics if the store read fails; callers that can report an error (the
    /// RPC layer) must use [`Self::try_get_module_bytecode`].
    #[must_use]
    pub fn get_module_bytecode(&self, address: &str, module_name: &str) -> Option<Vec<u8>> {
        self.try_get_module_bytecode(address, module_name)
            .invariant(format!("failed to load module bytecode for {address}::{module_name}"))
    }

    /// Fallible form of [`Self::get_module_bytecode`]: a store read error is
    /// returned to the caller instead of panicking a request thread.
    pub fn try_get_module_bytecode(
        &self,
        address: &str,
        module_name: &str,
    ) -> Result<Option<Vec<u8>>> {
        use move_core_types::identifier::Identifier;

        let addr = match KanariAddress::parse_to_account_address(address) {
            Ok(a) => a,
            Err(_) => return Ok(None),
        };

        // Validate the module name parses as an identifier (same gate the
        // runtime cache path applied) before building the storage key.
        if Identifier::new(module_name).is_err() {
            return Ok(None);
        }

        // Single authoritative source: canonical engine state. Runtime
        // module caches are execution-local accelerators and must not be
        // consulted here — they miss modules published before this
        // process started or through other runtime instances.
        let key = kanari_adapter::storage::keys::module_key(&addr, module_name);
        self.state_read()
            .load_internal::<Vec<u8>>(key.as_bytes())
            .with_context(|| format!("failed to load module bytecode for {address}::{module_name}"))
    }

    /// Lists all deployed modules as (address, `module_name`) pairs.
    #[must_use]
    pub fn list_all_modules(&self) -> Vec<(String, String)> {
        let runtime = &self.runtime_pool[0];
        runtime
            .list_modules()
            .into_iter()
            .map(|module_id| (format!("0x{}", module_id.address()), module_id.name().to_string()))
            .collect()
    }

    fn checkpoint_hash_hex(checkpoint: &Checkpoint) -> String {
        checkpoint.hash().map_or_default(hex::encode)
    }

    fn blockchain_read_for_query(
        &self,
        context: &str,
    ) -> RwLockReadGuard<'_, crate::blockchain::Blockchain> {
        self.blockchain_read_with_context(context)
    }

    fn get_checkpoint_cloned(&self, context: &str, sequence: u64) -> Option<Checkpoint> {
        let chain = self.blockchain_read_for_query(context);
        chain.get_checkpoint(sequence).cloned()
    }

    fn checkpoint_events(checkpoint: &Checkpoint) -> Vec<kanari_types::event::Event> {
        checkpoint
            .transaction_effects
            .iter()
            .flat_map(|effects| effects.events.iter().cloned())
            .collect()
    }

    fn block_data_from_checkpoint(checkpoint: &Checkpoint) -> BlockData {
        let (transaction_effects, object_changes, object_graph_edges) =
            Self::checkpoint_detail_collections(checkpoint);
        BlockData {
            height: checkpoint.sequence,
            timestamp: checkpoint.timestamp,
            hash: Self::checkpoint_hash_hex(checkpoint),
            prev_hash: hex::encode(&checkpoint.prev_checkpoint_hash),
            state_root: hex::encode(&checkpoint.state_root),
            tx_count: checkpoint.transactions.len(),
            events: Self::checkpoint_events(checkpoint),
            transaction_effects,
            object_changes,
            object_graph_edges,
        }
    }

    fn full_block_data_from_checkpoint(checkpoint: &Checkpoint) -> FullBlockData {
        let (transaction_effects, object_changes, object_graph_edges) =
            Self::checkpoint_detail_collections(checkpoint);
        FullBlockData {
            height: checkpoint.sequence,
            timestamp: checkpoint.timestamp,
            hash: Self::checkpoint_hash_hex(checkpoint),
            prev_hash: hex::encode(&checkpoint.prev_checkpoint_hash),
            state_root: hex::encode(&checkpoint.state_root),
            tx_count: checkpoint.transactions.len(),
            events: Self::checkpoint_events(checkpoint),
            transactions: checkpoint.transactions.iter().cloned().collect(),
            transaction_effects,
            object_changes,
            object_graph_edges,
            vertices: checkpoint.vertices.iter().map(hex::encode).collect(),
        }
    }

    fn checkpoint_detail_collections(
        checkpoint: &Checkpoint,
    ) -> (
        Vec<kanari_types::transaction::TransactionEffects>,
        Vec<kanari_types::transaction::ObjectChange>,
        Vec<kanari_types::transaction::ObjectGraphEdge>,
    ) {
        (
            checkpoint.transaction_effects.iter().cloned().collect(),
            if checkpoint.object_changes.is_empty() {
                checkpoint
                    .transaction_effects
                    .iter()
                    .flat_map(|effects| effects.object_changes.iter().cloned())
                    .collect()
            } else {
                checkpoint.object_changes.iter().cloned().collect()
            },
            if checkpoint.object_graph_edges.is_empty() {
                checkpoint
                    .transaction_effects
                    .iter()
                    .flat_map(|effects| effects.causal_edges.iter().cloned())
                    .collect()
            } else {
                checkpoint.object_graph_edges.iter().cloned().collect()
            },
        )
    }

    /// Returns block data for a given height, or None if the block does not exist.
    pub fn get_block(&self, height: u64) -> Option<BlockData> {
        self.get_checkpoint_cloned("get_block", height)
            .as_ref()
            .map(Self::block_data_from_checkpoint)
    }

    /// Returns full block data including transactions for a given height.
    pub fn get_full_block(&self, height: u64) -> Option<FullBlockData> {
        self.get_checkpoint_cloned("get_full_block", height)
            .as_ref()
            .map(Self::full_block_data_from_checkpoint)
    }

    /// Returns checkpoint sync data including DAG vertices for a given sequence.
    pub fn get_checkpoint_sync(&self, sequence: u64) -> Result<Option<CheckpointSyncData>> {
        let Some(checkpoint) = self.get_checkpoint_cloned("get_checkpoint_sync", sequence) else {
            return Ok(None);
        };
        let dag_vertices = self.dag_vertices_for_checkpoint_sync(
            &checkpoint.vertices,
            Self::dag_vertices_per_checkpoint_sync(),
        )?;
        Ok(Some(CheckpointSyncData { checkpoint, dag_vertices }))
    }

    /// Returns the hash of a checkpoint at the given sequence, or None if not found.
    pub fn checkpoint_hash(&self, sequence: u64) -> Result<Option<Vec<u8>>> {
        let chain = self.blockchain_read_for_query("checkpoint_hash");
        chain.get_checkpoint(sequence).map(Checkpoint::hash).transpose()
    }

    fn decode_block_hash_field(label: &str, value: &str) -> Result<Vec<u8>> {
        let decoded = decode_hex_exact(label, value, 32)?;
        Ok(decoded)
    }

    /// Attempts to reconstruct a Block from `FullBlockData`, propagating any errors.
    pub fn try_block_from_full_data(
        full_block: &FullBlockData,
    ) -> Result<kanari_types::block::Block> {
        use kanari_types::block::{Block, BlockHeader};
        use smt::compute_merkle_root as compute_transaction_merkle_root;

        let tx_hashes: Vec<Vec<u8>> = full_block
            .transactions
            .iter()
            .map(kanari_types::transaction::SignedTransaction::hash)
            .collect();
        let merkle_root = compute_transaction_merkle_root(&tx_hashes);

        let header = BlockHeader::new(
            full_block.height,
            Self::decode_block_hash_field("block prev_hash", &full_block.prev_hash)?,
            Self::decode_block_hash_field("block state_root", &full_block.state_root)?,
            merkle_root,
            full_block.tx_count,
            full_block.timestamp,
        );

        Ok(Block {
            header,
            transactions: full_block.transactions.clone(),
            events: full_block.events.clone(),
        })
    }

    /// Syncs a checkpoint from provided data, verifying consistency with local state.
    pub fn sync_checkpoint_from_data(&self, checkpoint_data: &CheckpointSyncData) -> Result<()> {
        let stats = self.try_get_stats()?;
        let checkpoint = &checkpoint_data.checkpoint;
        info!(
            "[SYNC] Attempting to sync checkpoint #{} (our height: {})",
            checkpoint.sequence, stats.height
        );

        if checkpoint.sequence <= stats.height {
            let Some(local) = self.get_checkpoint_sync(checkpoint.sequence)? else {
                // Already committed but evicted from the retained window:
                // there is nothing to compare and nothing to apply, so a peer
                // rebroadcasting it is a no-op, not an error.
                log::debug!(
                    "[SYNC] Checkpoint #{} already committed (evicted from window); ignoring",
                    checkpoint.sequence
                );
                return Ok(());
            };
            anyhow::ensure!(
                local.checkpoint.hash()? == checkpoint.hash()?,
                "Conflicting checkpoint #{}",
                checkpoint.sequence
            );
            return Ok(());
        }

        anyhow::bail!(
            "Checkpoint #{} has not been committed by the local Mysticeti DAG; apply its signed DAG evidence first",
            checkpoint.sequence
        )
    }

    /// Executes a read-only view function and returns its result as JSON.
    pub fn execute_view_function(
        &self,
        package_addr: &str,
        module_name: &str,
        function_name: &str,
        type_args: &[String],
        args: &[Vec<u8>],
        object_inputs: &[kanari_types::transaction::ObjectInput],
        sender: Option<&str>,
    ) -> Result<serde_json::Value> {
        // A view call must not become an unauthenticated object reader.
        // Shared/immutable objects are public; an address-owned object is
        // readable only by its owner.
        let sender = sender.map(KanariAddress::parse_to_account_address).transpose()?;
        {
            let state = self.state_read();
            for input in object_inputs {
                let Some(stored) = state.get_object(&input.object_ref.object_id)? else {
                    anyhow::bail!(
                        "View object input {} does not exist",
                        input.object_ref.object_id
                    );
                };
                if let ObjectOwnerKind::AddressOwner(owner) = stored.owner_kind {
                    let owner = KanariAddress::parse_to_account_address(&owner)?;
                    anyhow::ensure!(
                        sender == Some(owner),
                        "View object input {} is owned by {}, not the sender",
                        input.object_ref.object_id,
                        owner.to_hex_literal()
                    );
                }
            }
        }
        let runtime = &self.runtime_pool[0];
        runtime.execute_view_function(
            package_addr,
            module_name,
            function_name,
            type_args,
            args,
            object_inputs,
        )
    }
}

#[cfg(test)]
#[path = "../../../tests/unit/queries_tests.rs"]
mod tests;
