// Copyright (c) KanariNetwork, Inc.
// SPDX-License-Identifier: Apache-2.0

//! State snapshot persistence and import/export helpers for the blockchain engine.
//! This module provides functionality for exporting the current state of the blockchain engine to a snapshot file and importing a snapshot file into the engine's state.\\  
//! It includes functions for validating the snapshot format, checking the integrity of the snapshot data, and ensuring that the imported state matches the expected checkpoint and state roots.
//! These helpers are used to facilitate the creation and restoration of state snapshots, allowing for efficient backup and recovery of the blockchain engine's state.
use super::{
    AUTO_NATIVE_TRANSFER_OUTPUT_PARTS, AccountAddress, Arc, CHECKPOINT_METADATA_JSON_KEY_PREFIX,
    CHECKPOINT_METADATA_KEY_PREFIX, CHECKPOINT_TRANSACTIONS_KEY_PREFIX, ChangeSet, CoinModule,
    Context, CreatedObject, FromStr, GAS_COIN, GENESIS_MANIFEST_FORMAT_VERSION, GenesisManifest,
    KanariAddress, MAX_TRANSACTION_OBJECTS, NATIVE_TRANSFER_OUTPUT_ID_DOMAIN, ObjectChange,
    ObjectChangeKind, ObjectOwnerKind, PersistentStore, Result, STATE_SCHEMA_VERSION,
    STATE_SNAPSHOT_FORMAT_VERSION, SnapshotEntry, StateManager, StateSnapshot, StoredObject,
    StructTag, Transaction, compatible_protocol_version, effective_gas_price, ensure, env, error,
    object_id_for_address, read_json_file, write_json_pretty_atomically,
};

impl super::BlockchainEngine {
    pub fn export_state_snapshot(
        &self,
        path: &std::path::Path,
        network: impl Into<String>,
    ) -> Result<StateSnapshot> {
        let network = network.into();
        let genesis = self.genesis_manifest(network.clone())?;
        let checkpoint = self.blockchain_read().latest_checkpoint().clone();
        let state = self.state_read();
        ensure!(
            state.overlay.is_empty(),
            "Cannot export snapshot while state has uncommitted changes"
        );
        state.store.flush().context("Failed to flush state before snapshot")?;
        let current_state_root = state.try_compute_state_root()?;
        // Checkpoint zero is no exception: it carries the canonical
        // object-derived root. Both snapshot roots are recorded and validated
        // independently, so a mismatch can never be papered over.
        ensure!(
            checkpoint.state_root == current_state_root,
            "Cannot export snapshot: checkpoint state root does not match committed state (height={}, checkpoint={}, computed={})",
            checkpoint.sequence,
            hex::encode(&checkpoint.state_root),
            hex::encode(&current_state_root)
        );
        let entries = state
            .store
            .logical_entries()
            .context("Failed to read state entries for snapshot")?
            .into_iter()
            .map(|(key, value)| SnapshotEntry { key: hex::encode(key), value: hex::encode(value) })
            .collect::<Vec<_>>();
        let snapshot = StateSnapshot {
            format_version: STATE_SNAPSHOT_FORMAT_VERSION,
            network,
            genesis,
            checkpoint_height: checkpoint.sequence,
            checkpoint_hash: hex::encode(checkpoint.hash()?),
            checkpoint_state_root: hex::encode(&checkpoint.state_root),
            state_root: hex::encode(current_state_root),
            entries_hash: Self::snapshot_entries_hash(&entries)?,
            entries,
        };
        write_json_pretty_atomically(path, &snapshot)
            .with_context(|| format!("Failed to write state snapshot {}", path.display()))?;
        Ok(snapshot)
    }

    pub fn read_state_snapshot(path: &std::path::Path) -> Result<StateSnapshot> {
        read_json_file(path).with_context(|| format!("Invalid state snapshot {}", path.display()))
    }

    pub fn import_state_snapshot(
        snapshot_path: &std::path::Path,
        target_dir: &std::path::Path,
        network: &str,
        expected_checkpoint_hash: &str,
    ) -> Result<StateSnapshot> {
        Self::import_state_snapshot_inner(
            snapshot_path,
            target_dir,
            network,
            Some(expected_checkpoint_hash),
        )
    }

    /// Import a snapshot whose transport authenticity was already established
    /// by an authenticated container (for example validator backup AEAD) or a
    /// local trusted workflow. Public snapshot import must use
    /// `import_state_snapshot` and pin the checkpoint hash out of band.
    pub fn import_trusted_state_snapshot(
        snapshot_path: &std::path::Path,
        target_dir: &std::path::Path,
        network: &str,
    ) -> Result<StateSnapshot> {
        Self::import_state_snapshot_inner(snapshot_path, target_dir, network, None)
    }

    pub(super) fn import_state_snapshot_inner(
        snapshot_path: &std::path::Path,
        target_dir: &std::path::Path,
        network: &str,
        expected_checkpoint_hash: Option<&str>,
    ) -> Result<StateSnapshot> {
        let snapshot = Self::read_state_snapshot(snapshot_path)?;
        ensure!(
            snapshot.format_version == STATE_SNAPSHOT_FORMAT_VERSION,
            "Unsupported state snapshot format: {}",
            snapshot.format_version
        );
        ensure!(
            snapshot.network == network,
            "Snapshot network mismatch: snapshot={}, local={}",
            snapshot.network,
            network
        );
        if let Some(expected) = expected_checkpoint_hash {
            let normalize = |hash: &str| hash.trim().trim_start_matches("0x").to_ascii_lowercase();
            ensure!(
                normalize(&snapshot.checkpoint_hash) == normalize(expected),
                "Snapshot checkpoint hash does not match the externally trusted hash"
            );
        }
        let verifier = Self::new_in_memory()?;
        verifier.validate_genesis_manifest(&snapshot.genesis, network)?;
        ensure!(
            snapshot.entries_hash == Self::snapshot_entries_hash(&snapshot.entries)?,
            "State snapshot entries hash mismatch"
        );
        let checkpoint_state_root = hex::decode(&snapshot.checkpoint_state_root)
            .with_context(|| "Invalid checkpoint state root in snapshot")?;
        let state_root =
            hex::decode(&snapshot.state_root).with_context(|| "Invalid state root in snapshot")?;
        // Every committed checkpoint, including genesis, must pin the same
        // canonical root in both fields. Each field is additionally checked
        // below against the imported checkpoint and imported state.
        ensure!(checkpoint_state_root == state_root, "Snapshot root metadata is inconsistent");

        let mut updates = Vec::with_capacity(snapshot.entries.len());
        for entry in &snapshot.entries {
            let key = hex::decode(&entry.key)
                .with_context(|| format!("Invalid snapshot key {}", entry.key))?;
            let value = hex::decode(&entry.value)
                .with_context(|| format!("Invalid snapshot value for key {}", entry.key))?;
            updates.push((key, value));
        }
        let store = PersistentStore::open_with_path(Some(target_dir.to_path_buf()))?;
        ensure!(
            store.logical_entries()?.is_empty(),
            "Refusing to import snapshot into a non-empty data directory"
        );
        store.apply_raw_changes(&updates, &[])?;
        drop(store);

        let verify_import = || -> Result<()> {
            let imported =
                Self::new_dir(target_dir.to_str().context("Invalid target data directory")?)?;
            let chain = imported.blockchain.read().unwrap_or_else(|poisoned| {
                error!("Blockchain lock poisoned while importing chain state; recovering...");
                poisoned.into_inner()
            });
            let checkpoint = chain.latest_checkpoint();
            ensure!(
                checkpoint.sequence == snapshot.checkpoint_height,
                "Imported snapshot height mismatch"
            );
            ensure!(
                hex::encode(checkpoint.hash()?) == snapshot.checkpoint_hash,
                "Imported snapshot checkpoint hash mismatch"
            );
            ensure!(
                checkpoint.state_root == checkpoint_state_root,
                "Imported snapshot checkpoint state root mismatch"
            );
            let imported_state_root = hex::encode(imported.state_read().try_compute_state_root()?);
            ensure!(
                imported_state_root == snapshot.state_root,
                "Imported snapshot state root mismatch: snapshot={}, imported={}",
                snapshot.state_root,
                imported_state_root
            );
            Ok(())
        };
        if let Err(error) = verify_import() {
            // Roll the target back to its verified-empty precondition so a
            // failed import can be retried without manually wiping the
            // directory. The directory was proven empty before any writes
            // above, so everything present was written by this attempt.
            if let Ok(store) = PersistentStore::open_with_path(Some(target_dir.to_path_buf()))
                && let Ok(entries) = store.logical_entries()
            {
                for (key, _) in entries {
                    let _ = store.delete(&key);
                }
                let _ = store.flush();
            }
            return Err(error);
        }
        Ok(snapshot)
    }

    /// Returns the genesis manifest describing the network identity and protocol.
    pub fn genesis_manifest(&self, network: impl Into<String>) -> Result<GenesisManifest> {
        let genesis = self.get_block(0).context("Genesis checkpoint is missing")?;
        Ok(GenesisManifest {
            format_version: GENESIS_MANIFEST_FORMAT_VERSION,
            network: network.into(),
            protocol_version: env!("CARGO_PKG_VERSION").to_string(),
            state_schema_version: STATE_SCHEMA_VERSION.to_string(),
            genesis_checkpoint_hash: genesis.hash,
            genesis_state_root: genesis.state_root,
            genesis_timestamp_ms: genesis.timestamp,
        })
    }

    /// Adopt the manifest-pinned genesis timestamp on a fresh chain
    /// (see `Blockchain::pin_genesis_timestamp`). Returns whether applied.
    pub fn pin_genesis_timestamp(&self, timestamp_ms: u64) -> bool {
        self.blockchain_write().pin_genesis_timestamp(timestamp_ms)
    }

    /// Validates a genesis manifest against the local chain's genesis checkpoint.
    pub fn validate_genesis_manifest(
        &self,
        manifest: &GenesisManifest,
        network: &str,
    ) -> Result<()> {
        ensure!(
            manifest.format_version == GENESIS_MANIFEST_FORMAT_VERSION,
            "Unsupported genesis manifest format: {}",
            manifest.format_version
        );
        ensure!(
            manifest.network == network,
            "Genesis network mismatch: manifest={}, local={}",
            manifest.network,
            network
        );
        ensure!(
            compatible_protocol_version(&manifest.protocol_version, env!("CARGO_PKG_VERSION")),
            "Genesis protocol version incompatible: manifest={}, local={}",
            manifest.protocol_version,
            env!("CARGO_PKG_VERSION")
        );
        ensure!(
            manifest.state_schema_version == STATE_SCHEMA_VERSION,
            "Genesis state schema mismatch: manifest={}, local={}",
            manifest.state_schema_version,
            STATE_SCHEMA_VERSION
        );
        let local = self.genesis_manifest(network)?;
        ensure!(
            manifest.genesis_checkpoint_hash == local.genesis_checkpoint_hash,
            "Genesis checkpoint hash mismatch: manifest={}, local={}",
            manifest.genesis_checkpoint_hash,
            local.genesis_checkpoint_hash
        );
        ensure!(
            manifest.genesis_state_root == local.genesis_state_root,
            "Genesis state root mismatch: manifest={}, local={}",
            manifest.genesis_state_root,
            local.genesis_state_root
        );
        // A pinned genesis timestamp describes when this network's
        // genesis was created. On an existing chain (height > 0) it must
        // match the recorded genesis anchor. On a fresh chain (height 0)
        // the local genesis still carries the placeholder timestamp and
        // the pinned value is adopted right after validation
        // (`pin_genesis_timestamp`), so it is not compared here.
        if manifest.genesis_timestamp_ms != 0
            && self.get_stats().height > 0
            && local.genesis_timestamp_ms != 0
        {
            ensure!(
                manifest.genesis_timestamp_ms == local.genesis_timestamp_ms,
                "Genesis timestamp mismatch: manifest={}, local={}",
                manifest.genesis_timestamp_ms,
                local.genesis_timestamp_ms
            );
        }
        Ok(())
    }

    /// Writes the genesis manifest to a JSON file.
    pub fn write_genesis_manifest(
        &self,
        path: &std::path::Path,
        network: impl Into<String>,
    ) -> Result<()> {
        let manifest = self.genesis_manifest(network)?;
        write_json_pretty_atomically(path, &manifest)
            .with_context(|| format!("Failed to write genesis manifest {}", path.display()))?;
        Ok(())
    }

    /// Reads and parses a genesis manifest from a JSON file.
    pub fn read_genesis_manifest(path: &std::path::Path) -> Result<GenesisManifest> {
        read_json_file(path).with_context(|| format!("Invalid genesis manifest {}", path.display()))
    }

    pub(super) fn is_native_gas_coin_type(object_type: &str) -> bool {
        CoinModule::is_coin_type_for(object_type, GAS_COIN)
    }

    pub(super) fn is_supported_gas_coin_type(coin_type: &str) -> bool {
        // The protocol table is the single Rust mirror of the whitelist seeded
        // into `0x2::gas_market::PriceTable` at genesis. Keep the guard here, but
        // do not duplicate its coin literals in the engine.
        kanari_types::gas_market::GasPriceTable::protocol().is_supported(coin_type)
    }

    /// Declared settlement coin for a transaction (native KANARI when the
    /// wallet did not select another whitelisted coin).
    pub(super) fn tx_gas_coin_type(tx: &Transaction) -> String {
        tx.gas_payment().map_or_else(|| GAS_COIN.to_string(), |payment| payment.gas_coin_type())
    }

    /// Whether `object_type` is a `Coin<T>` for the expected settlement coin.
    pub(super) fn is_gas_coin_type(object_type: &str, expected_coin: &str) -> bool {
        CoinModule::is_coin_type_for(object_type, expected_coin)
    }

    /// Sum of the designated gas payment object balances for `gas_coin`.
    pub(super) fn gas_payment_object_balance(
        state: &StateManager,
        tx: &Transaction,
        gas_coin: &str,
    ) -> u64 {
        tx.gas_payment().map_or(0, |payment| {
            payment
                .payment_objects
                .iter()
                .filter_map(|payment_ref| {
                    state
                        .read_stored_object(&payment_ref.object_id)
                        .ok()
                        .flatten()
                        .filter(|object| Self::is_gas_coin_type(&object.type_name, gas_coin))
                        .and_then(|object| CoinModule::read_balance(&object.data))
                })
                .fold(0u64, u64::saturating_add)
        })
    }

    /// Per-unit gas cost in settlement-token base units.
    ///
    /// Native KANARI keeps the active priced model (`v3.1` discount). USD is
    /// quoted off-chain through `kanari_types::gas_market` (USD
    /// numeraire) and the wallet writes the agreed token-per-unit price into
    /// `gas_price`, so the backend multiplies directly to stay deterministic
    /// without an on-chain price read in the hot path.
    pub(super) fn gas_unit_price_for_coin(gas_price: u64, gas_coin: &str) -> u64 {
        if gas_coin == GAS_COIN { effective_gas_price(gas_price) } else { gas_price }
    }

    pub(super) fn execute_backend_native_burn(
        state: &StateManager,
        tx: &Transaction,
        sender_addr: AccountAddress,
        amount: u64,
        gas_cost: u64,
        changeset: &mut ChangeSet,
    ) -> Result<Vec<ObjectChange>> {
        ensure!(amount > 0, "Native burn amount must be non-zero");
        let gas_coin = Self::tx_gas_coin_type(tx);
        let gas_payment = tx.gas_payment().context("Native burn requires prepared gas payment")?;
        let gas_object_ref = gas_payment
            .payment_objects
            .first()
            .context("Native burn requires one prepared gas payment object")?;
        let gas_object = state.get_object(&gas_object_ref.object_id)?.with_context(|| {
            format!("Native burn gas object {} was not found in state", gas_object_ref.object_id)
        })?;
        Self::execute_backend_native_burn_with_object(
            tx,
            sender_addr,
            amount,
            gas_cost,
            &gas_coin,
            &gas_object_ref.object_id,
            &gas_object,
            changeset,
        )
    }

    pub(super) fn execute_backend_native_burn_with_object(
        _tx: &Transaction,
        sender_addr: AccountAddress,
        amount: u64,
        gas_cost: u64,
        gas_coin: &str,
        object_id: &str,
        gas_object: &CreatedObject,
        changeset: &mut ChangeSet,
    ) -> Result<Vec<ObjectChange>> {
        ensure!(
            Self::is_gas_coin_type(&gas_object.type_, gas_coin),
            "Native burn gas object {} must be Coin<{}>, found {}",
            object_id,
            gas_coin,
            gas_object.type_
        );
        ensure!(
            gas_object.owner == sender_addr,
            "Native burn gas object {} is not owned by sender {}",
            object_id,
            sender_addr.to_hex_literal()
        );

        let object_balance = CoinModule::read_balance(&gas_object.data).with_context(|| {
            format!("Native burn gas object {object_id} has invalid coin bytes")
        })?;
        // Native KANARI path: one object covers burn amount + gas. Multi-coin
        // path: the burn amount stays KANARI-denominated while gas settles in
        // the selected coin, so the gas object only needs gas_cost.
        let total_required = if gas_coin == GAS_COIN {
            amount.checked_add(gas_cost).context("Native burn amount + gas overflowed u64")?
        } else {
            gas_cost
        };
        ensure!(
            object_balance >= total_required,
            "Native burn requires one Coin<{gas_coin}> object with at least {total_required} base units for burn + gas; selected object {object_id} only has {object_balance}"
        );

        // The native burn amount is explicit, protocol-level evidence: it was
        // checked against this canonical coin object's balance above. Record it
        // so `StateManager` can lower the cap without deriving a burn from an
        // incomplete coin inventory.

        // Multi-coin path with a non-zero remainder: leave the gas object
        // untouched here. `StateManager::apply_changeset` debits exactly
        // `gas_cost` from it via the gas-refs loop (emitting the remainder
        // here too would debit twice, because that loop reads overlay state).
        let previous_ref = gas_object.object_ref(object_id);
        let previous_owner = gas_object.owner_kind();
        let mut object_changes = Vec::new();
        if object_balance == total_required {
            changeset.deleted_objects.push(object_id.to_string());
            object_changes.push(ObjectChange {
                change_type: ObjectChangeKind::Deleted,
                object_ref: previous_ref.clone(),
                previous_object_ref: Some(previous_ref),
                type_: None,
                owner: None,
                previous_owner: Some(previous_owner),
                previous_version: Some(gas_object.version),
                amount: None,
            });
        } else if gas_coin == GAS_COIN {
            let burned_coin_balance = object_balance
                .checked_sub(amount)
                .context("Native burn coin balance underflow after precheck")?;
            let created = CreatedObject {
                owner: gas_object.owner,
                owner_kind: gas_object.owner_kind.clone(),
                uid: gas_object.uid.clone(),
                id: gas_object.id.clone(),
                type_: gas_object.type_.clone(),
                data: Self::native_coin_data_with_balance(
                    object_id,
                    &gas_object.data,
                    burned_coin_balance,
                    &gas_object.type_,
                )?,
                version: gas_object.version.saturating_add(1),
            };
            let next_ref = created.object_ref(object_id);
            object_changes.push(ObjectChange {
                change_type: ObjectChangeKind::Mutated,
                object_ref: next_ref,
                previous_object_ref: Some(previous_ref),
                type_: Some(created.type_.clone()),
                owner: Some(created.owner_kind()),
                previous_owner: Some(previous_owner),
                previous_version: Some(gas_object.version),
                amount: None,
            });
            changeset.created_objects.push((object_id.to_string(), created));
        }

        if gas_coin == GAS_COIN {
            changeset.record_native_burn(amount);
        }

        Ok(object_changes)
    }

    pub(super) fn native_coin_data_with_balance(
        object_id: &str,
        existing_data: &[u8],
        amount: u64,
        object_type: &str,
    ) -> Result<Vec<u8>> {
        let struct_tag = StructTag::from_str(object_type)
            .with_context(|| format!("Invalid coin object type for {object_id}"))?;
        let mut data = existing_data.to_vec();
        ensure!(
            CoinModule::write_balance_to_object(&mut data, &struct_tag, amount),
            "Failed to write balance to native coin object {object_id}"
        );
        Ok(data)
    }

    /// Identify a supported `Coin<T>` that is both a mutable Move input and
    /// the declared gas payment object. Sui-style transactions use this object
    /// as the special gas coin; the engine reserves the maximum gas charge
    /// before Move runs and refunds it after the actual charge is known.
    pub(super) fn gas_coin_move_input_id(
        tx: &Transaction,
        gas_coin: &str,
        state: &StateManager,
    ) -> Result<Option<String>> {
        if !kanari_types::gas_market::GasPriceTable::protocol().is_supported(gas_coin) {
            return Ok(None);
        }
        let Some(payment) = tx.gas_payment() else {
            return Ok(None);
        };
        let [payment_ref] = payment.payment_objects.as_slice() else {
            return Ok(None);
        };
        let Some(canonical_id) = kanari_types::object::canonical_object_id(&payment_ref.object_id)
        else {
            return Ok(None);
        };
        let overlaps = tx.object_inputs().iter().any(|input| {
            input.mutable
                && kanari_types::object::canonical_object_id(&input.object_ref.object_id).as_deref()
                    == Some(canonical_id.as_str())
        });
        if !overlaps {
            return Ok(None);
        }
        let Some(stored) = state.get_object(&payment_ref.object_id)? else {
            return Ok(None);
        };
        ensure!(
            Self::is_gas_coin_type(&stored.type_, gas_coin),
            "Gas coin input {} has unexpected type {}",
            payment_ref.object_id,
            stored.type_
        );
        Ok(Some(canonical_id))
    }

    /// Build an execution-only overlay where the gas coin starts with the
    /// maximum gas charge already withheld. The overlay is never committed;
    /// the engine refunds the reservation in the changeset after execution.
    pub(super) fn overlay_with_reserved_gas(
        base: Option<kanari_move_runtime_v2::StateViewRef>,
        state: &StateManager,
        gas_coin: &str,
        canonical_gas_id: &str,
        reserve: u64,
    ) -> Result<kanari_move_runtime_v2::StateViewRef> {
        let stored = state
            .get_object(canonical_gas_id)?
            .ok_or_else(|| anyhow::anyhow!("Gas coin input {canonical_gas_id} does not exist"))?;
        let struct_tag = StructTag::from_str(&stored.type_)
            .with_context(|| format!("Invalid gas coin type {}", stored.type_))?;
        let balance = CoinModule::read_balance(&stored.data)
            .context("Gas coin input has invalid balance bytes")?;
        ensure!(
            balance >= reserve,
            "Insufficient gas coin balance for reservation: balance={balance}, reserve={reserve}"
        );
        let reserved_balance = balance - reserve;
        let mut reserved_data = stored.data.clone();
        ensure!(
            CoinModule::write_balance_to_object(&mut reserved_data, &struct_tag, reserved_balance),
            "Failed to reserve gas on coin {canonical_gas_id}"
        );

        let mut top = std::collections::BTreeMap::new();
        let object = StoredObject {
            id: canonical_gas_id.to_string(),
            owner: stored.owner,
            owner_kind: stored.owner_kind,
            type_name: stored.type_.clone(),
            data: reserved_data.clone(),
            version: stored.version,
        };
        top.insert(
            format!("object:{canonical_gas_id}").into_bytes(),
            Some(bcs::to_bytes(&object)?),
        );
        // The Move resolver prefers `resource:` over the object record. Keep
        // both views on the same reserved balance for the duration of the VM.
        let address = AccountAddress::from_hex_literal(canonical_gas_id)?;
        let coin_type = StructTag::from_str(&CoinModule::coin_type(gas_coin))?;
        let resource_key = format!("resource:{}:{}", address.to_hex_literal(), coin_type);
        top.insert(resource_key.into_bytes(), Some(bcs::to_bytes(&reserved_data)?));
        // Chain only the two reserved-gas entries over the base view instead
        // of cloning the whole base overlay map for every such transaction.
        Ok(Arc::new(kanari_move_runtime_v2::ChainedStateView::new(base, top)))
    }

    /// Return the previously reserved budget to the post-Move gas coin object.
    /// The normal state apply then debits the actual charge once.
    pub(super) fn refund_reserved_gas(
        changeset: &mut ChangeSet,
        gas_coin: &str,
        canonical_gas_id: &str,
        reserve: u64,
    ) -> Result<bool> {
        let Some((_, created)) = changeset.created_objects.iter_mut().find(|(object_id, _)| {
            kanari_types::object::canonical_object_id(object_id).as_deref()
                == Some(canonical_gas_id)
        }) else {
            return Ok(false);
        };
        ensure!(
            Self::is_gas_coin_type(&created.type_, gas_coin),
            "Reserved gas coin {} was rewritten as {}",
            canonical_gas_id,
            created.type_
        );
        let struct_tag = StructTag::from_str(&created.type_)
            .with_context(|| format!("Invalid rewritten gas coin type {}", created.type_))?;
        let balance = CoinModule::read_balance(&created.data)
            .context("Rewritten gas coin has invalid balance bytes")?;
        let refunded = balance.checked_add(reserve).context("Gas coin refund overflow")?;
        ensure!(
            CoinModule::write_balance_to_object(&mut created.data, &struct_tag, refunded),
            "Failed to refund reserved gas on {canonical_gas_id}"
        );
        Ok(true)
    }

    pub(super) fn deterministic_native_transfer_output_id(
        tx: &Transaction,
        output_index: u32,
    ) -> String {
        let mut seed = NATIVE_TRANSFER_OUTPUT_ID_DOMAIN.to_vec();
        seed.extend_from_slice(&tx.hash());
        seed.extend_from_slice(&output_index.to_le_bytes());
        object_id_for_address(&AccountAddress::new(kanari_types::hash::blake3(&seed)))
    }

    pub(super) fn native_transfer_output_parts(amount: u64) -> Vec<u64> {
        let part_count = AUTO_NATIVE_TRANSFER_OUTPUT_PARTS.min(MAX_TRANSACTION_OBJECTS);
        let base = amount / part_count as u64;
        let mut parts = Vec::with_capacity(part_count);
        for index in 0..part_count {
            let part = if index + 1 == part_count {
                // Last part absorbs the division remainder so no Mist is lost.
                amount - base * (part_count as u64 - 1)
            } else {
                base
            };
            if part > 0 {
                parts.push(part);
            }
        }
        parts
    }

    pub(super) fn push_new_native_transfer_output(
        changeset: &mut ChangeSet,
        tx: &Transaction,
        output_index: u32,
        template_data: &[u8],
        coin_type: &str,
        recipient_addr: AccountAddress,
        balance: u64,
    ) -> Result<()> {
        let output_id = Self::deterministic_native_transfer_output_id(tx, output_index);
        let mut data =
            Self::native_coin_data_with_balance(&output_id, template_data, balance, coin_type)?;
        if let Ok(output_addr) = AccountAddress::from_hex_literal(&output_id) {
            data[..32].copy_from_slice(output_addr.as_ref());
        }
        changeset.created_objects.push((
            output_id,
            CreatedObject {
                owner: recipient_addr,
                owner_kind: ObjectOwnerKind::AddressOwner(object_id_for_address(&recipient_addr)),
                uid: None,
                id: None,
                type_: coin_type.to_string(),
                data,
                version: 1,
            },
        ));
        Ok(())
    }

    pub(super) fn execute_backend_native_transfer(
        state: &StateManager,
        tx: &Transaction,
        sender_addr: AccountAddress,
        coin_object_id: &str,
        recipient: &str,
        amount: u64,
        gas_cost: u64,
        changeset: &mut ChangeSet,
    ) -> Result<()> {
        ensure!(amount > 0, "Native transfer amount must be non-zero");
        // The transferred coin stays KANARI (`kanari::transfer` semantics) while
        // gas may settle in any selected coin.
        let gas_coin = Self::tx_gas_coin_type(tx);
        let gas_payment =
            tx.gas_payment().context("Native transfer requires prepared gas payment")?;
        let gas_object_ref = gas_payment
            .payment_objects
            .first()
            .context("Native transfer requires one prepared gas payment object")?;
        let transfer_object = state.get_object(coin_object_id)?.with_context(|| {
            format!("Native transfer coin object {coin_object_id} was not found")
        })?;
        ensure!(
            Self::is_native_gas_coin_type(&transfer_object.type_),
            "Native transfer object {} must be Coin<{}>, found {}",
            coin_object_id,
            GAS_COIN,
            transfer_object.type_
        );
        ensure!(
            transfer_object.owner == sender_addr,
            "Native transfer object {} is not owned by sender {}",
            coin_object_id,
            sender_addr.to_hex_literal()
        );

        let gas_object = state.get_object(&gas_object_ref.object_id)?.with_context(|| {
            format!("Native transfer gas object {} was not found", gas_object_ref.object_id)
        })?;
        ensure!(
            Self::is_gas_coin_type(&gas_object.type_, &gas_coin),
            "Native transfer gas object {} must be Coin<{}>, found {}",
            gas_object_ref.object_id,
            gas_coin,
            gas_object.type_
        );
        ensure!(
            gas_object.owner == sender_addr,
            "Native transfer gas object {} is not owned by sender {}",
            gas_object_ref.object_id,
            sender_addr.to_hex_literal()
        );

        let transfer_balance =
            CoinModule::read_balance(&transfer_object.data).with_context(|| {
                format!("Native transfer object {coin_object_id} has invalid coin bytes")
            })?;
        let gas_balance = CoinModule::read_balance(&gas_object.data).with_context(|| {
            format!(
                "Native transfer gas object {} has invalid coin bytes",
                gas_object_ref.object_id
            )
        })?;
        ensure!(
            transfer_balance >= amount,
            "Native transfer requires Coin<{GAS_COIN}> object {coin_object_id} with at least {amount} Mist; only has {transfer_balance} Mist"
        );
        ensure!(
            gas_balance >= gas_cost,
            "Native transfer gas object {} needs at least {} base units of Coin<{}>; only has {}",
            gas_object_ref.object_id,
            gas_cost,
            gas_coin,
            gas_balance
        );
        let gas_object_id = kanari_types::object::canonical_object_id(&gas_object_ref.object_id)
            .context("Native transfer gas object id is invalid")?;
        let transfer_object_id = kanari_types::object::canonical_object_id(coin_object_id)
            .context("Native transfer object id is invalid")?;
        if gas_object_id == transfer_object_id {
            let total_cost = amount
                .checked_add(gas_cost)
                .context("Native transfer amount + gas cost overflowed u64")?;
            ensure!(
                transfer_balance >= total_cost,
                "Native transfer coin {coin_object_id} must cover transfer amount {amount} plus gas {gas_cost}"
            );
        }

        let recipient_addr = KanariAddress::parse_to_account_address(recipient)?;

        // Create one recipient coin, like `0x2::pay::split_and_transfer`.
        // DeFi calls can reuse that coin as both a mutable input and the gas
        // coin, so recipient-side fan-out is unnecessary.
        let parts = Self::native_transfer_output_parts(amount);
        ensure!(
            !parts.is_empty() && parts.len() <= MAX_TRANSACTION_OBJECTS,
            "Native transfer outputs must stay within {MAX_TRANSACTION_OBJECTS} objects"
        );
        let coin_type = transfer_object.type_.clone();
        let template_data = transfer_object.data.clone();
        changeset.transfer(sender_addr, recipient_addr, amount);

        if transfer_balance == amount {
            // Reuse the original object id for the output so no coin is
            // destroyed; the change branch below uses a deterministic fresh id.
            let first_part = parts[0];
            let data = Self::native_coin_data_with_balance(
                coin_object_id,
                &template_data,
                first_part,
                &coin_type,
            )?;
            changeset.created_objects.push((
                coin_object_id.to_string(),
                CreatedObject {
                    owner: recipient_addr,
                    owner_kind: ObjectOwnerKind::AddressOwner(object_id_for_address(
                        &recipient_addr,
                    )),
                    uid: transfer_object.uid,
                    id: transfer_object.id,
                    type_: coin_type.clone(),
                    data,
                    version: transfer_object.version.saturating_add(1),
                },
            ));
            for (index, part) in parts.iter().enumerate().skip(1) {
                Self::push_new_native_transfer_output(
                    changeset,
                    tx,
                    (index - 1) as u32,
                    &template_data,
                    &coin_type,
                    recipient_addr,
                    *part,
                )?;
            }
        } else {
            // Sender keeps the original coin with the untransferred change;
            // the transferred amount becomes one fresh recipient coin object.
            let remaining = transfer_balance
                .checked_sub(amount)
                .context("Native transfer coin balance underflow after precheck")?;
            changeset.created_objects.push((
                coin_object_id.to_string(),
                CreatedObject {
                    owner: transfer_object.owner,
                    owner_kind: transfer_object.owner_kind,
                    uid: transfer_object.uid,
                    id: transfer_object.id,
                    type_: coin_type.clone(),
                    data: Self::native_coin_data_with_balance(
                        coin_object_id,
                        &template_data,
                        remaining,
                        &coin_type,
                    )?,
                    version: transfer_object.version.saturating_add(1),
                },
            ));
            for (index, part) in parts.iter().enumerate() {
                Self::push_new_native_transfer_output(
                    changeset,
                    tx,
                    index as u32,
                    &template_data,
                    &coin_type,
                    recipient_addr,
                    *part,
                )?;
            }
        }

        Ok(())
    }

    pub(super) fn prefixed_sequence_key(prefix: &str, sequence: u64) -> Vec<u8> {
        format!("{prefix}/{sequence:020}").into_bytes()
    }

    pub(super) fn checkpoint_transactions_key(sequence: u64) -> Vec<u8> {
        Self::prefixed_sequence_key(CHECKPOINT_TRANSACTIONS_KEY_PREFIX, sequence)
    }

    pub(super) fn checkpoint_metadata_key(sequence: u64) -> Vec<u8> {
        Self::prefixed_sequence_key(CHECKPOINT_METADATA_KEY_PREFIX, sequence)
    }

    pub(super) fn checkpoint_metadata_json_key(sequence: u64) -> Vec<u8> {
        Self::prefixed_sequence_key(CHECKPOINT_METADATA_JSON_KEY_PREFIX, sequence)
    }
}
