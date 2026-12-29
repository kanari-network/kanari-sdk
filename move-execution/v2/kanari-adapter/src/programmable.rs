// Copyright (c) KanariNetwork, Inc.
// SPDX-License-Identifier: Apache-2.0

//! Programmable transaction block (PTB) execution: sequential command
//! interpretation over a working-clone StateManager, native commands, and
//! cross-command argument resolution.

use crate::gas::{gas_payment_object_balance, gas_unit_price_for_coin, tx_gas_coin_type};
use crate::move_runtime::MoveRuntime;
use crate::state::StateManager;
use crate::{ChangeSet, StateViewRef};
use anyhow::{Context, Result, ensure};
use kanari_types::address::Address as KanariAddress;
use kanari_types::transaction::{ObjectInput, PtbArg, Transaction};
use move_core_types::account_address::AccountAddress;
use std::sync::{Arc, RwLock};

/// A PTB argument after cross-command resolution: the BCS bytes to pass (or
/// the value to consume natively) plus, when the value names an object in
/// the working state, that object's canonical id.
/// Native PTB command gas: a base, a calibrated per-item cost (from live
/// `join_vec` measurements, ~250 units per coin), and a marginal per-byte cost
/// over the object data the command actually touches. Without the byte term,
/// moving or rewriting a multi-megabyte object cost the same as a 40-byte
/// coin.
const PTB_NATIVE_BASE_GAS: u64 = 500;
const PTB_NATIVE_PER_ITEM_GAS: u64 = 300;
const PTB_NATIVE_PER_BYTE_GAS: u64 = 1;

fn ptb_native_gas(items: usize, bytes: usize) -> u64 {
    PTB_NATIVE_BASE_GAS
        .saturating_add(PTB_NATIVE_PER_ITEM_GAS.saturating_mul(items as u64))
        .saturating_add(PTB_NATIVE_PER_BYTE_GAS.saturating_mul(bytes as u64))
}

struct ResolvedPtbValue {
    bytes: Vec<u8>,
    object_id: Option<String>,
    /// Whether a synthesized object input for this value should be
    /// declared mutable. `GasCoin` resolves immutable: declaring the gas
    /// coin mutable would trigger dispatch's reserve-gas overlay (the
    /// full budget is deducted before Move runs and must be written
    /// back), which breaks read-only uses like `coin::value`. Mutable
    /// parameters still bind mutably via the function's own signature.
    mutable_binding: bool,
}

/// Fresh object address for ids created by PTB-native commands.
///
/// Domain-separated from `tx_context::fresh_object_address`: the VM's
/// `ids_created` counter is not observable from the adapter (it advances for
/// nested, destroyed and wrapped ids too), so sharing its derivation domain
/// could hand out an address the VM already consumed in this transaction.
pub fn ptb_fresh_object_address(
    tx_hash: &[u8],
    counter: u64,
) -> Option<move_core_types::account_address::AccountAddress> {
    let mut seed = Vec::with_capacity(32 + tx_hash.len() + 8);
    seed.extend_from_slice(b"kanari::ptb-native::object-id::v1");
    seed.extend_from_slice(tx_hash);
    seed.extend_from_slice(&counter.to_le_bytes());
    let digest = kanari_types::hash::blake3(&seed);
    let id = kanari_types::object::object_id_from_address_bytes(&digest)?;
    move_core_types::account_address::AccountAddress::from_hex_literal(&id).ok()
}

fn ptb_canonical_id(bytes32: &[u8]) -> Option<String> {
    kanari_types::object::object_id_from_address_bytes(bytes32)
}

/// If `value` starts with the address of an object that exists in the
/// working state, return `(canonical_id, address_bytes)`. This is how
/// object-valued returns (whose BCS starts with the object's UID id) are
/// recognized without type information.
fn ptb_detect_object(
    value: &[u8],
    working_arc: &Arc<RwLock<StateManager>>,
) -> Option<(String, Vec<u8>)> {
    if value.len() < 32 {
        return None;
    }
    let candidate = ptb_canonical_id(&value[..32])?;
    let working = working_arc.read().unwrap_or_else(|poisoned| poisoned.into_inner());
    matches!(working.get_object(&candidate), Ok(Some(_))).then(|| (candidate, value[..32].to_vec()))
}

/// Element `index` of a BCS vector with fixed-size elements. The element
/// size is inferred from the encoded length (all PTB-produced vectors of
/// objects/scalars are fixed-size), which is the documented
/// `NestedResult` limitation.
fn ptb_unwrap_vector_element(vector_bcs: &[u8], index: usize) -> Result<Vec<u8>> {
    let (count, header_len) = kanari_types::bcs_codec::read_uleb128(vector_bcs, 0)
        .context("PTB NestedResult: invalid vector length")?;
    ensure!(count > 0, "PTB NestedResult: empty vector");
    ensure!(index < count, "PTB NestedResult index {index} out of bounds for length {count}");
    let body = &vector_bcs[header_len..];
    ensure!(
        body.len().is_multiple_of(count),
        "PTB NestedResult: vector elements are not fixed-size ({} bytes for {count} elements)",
        body.len()
    );
    let element_size = body.len() / count;
    let start = index * element_size;
    Ok(body[start..start + element_size].to_vec())
}

#[allow(clippy::too_many_arguments)]
/// Wrap a return value: when it starts with the address of an object in
/// the working state (object-valued returns), resolve to that address and
/// carry the object id for input synthesis; otherwise pass bytes through.
fn ptb_value_or_detected_object(
    value: Vec<u8>,
    working_arc: &Arc<RwLock<StateManager>>,
) -> ResolvedPtbValue {
    match ptb_detect_object(&value, working_arc) {
        Some((object_id, addr_bytes)) => ResolvedPtbValue {
            bytes: addr_bytes,
            object_id: Some(object_id),
            mutable_binding: true,
        },
        None => ResolvedPtbValue { bytes: value, object_id: None, mutable_binding: true },
    }
}

/// Resolve one element of a vector return value: prefer the runtime's
/// layout-exact element splitting (variable-size elements stay exact),
/// falling back to fixed-size inference over the raw BCS bytes.
fn ptb_nested_element(
    src: usize,
    result: usize,
    elem_index: usize,
    returns_per_command: &[Vec<Vec<u8>>],
    returns_elements_per_command: &[Vec<Vec<Vec<u8>>>],
) -> Result<Vec<u8>> {
    if let Some(element) = returns_elements_per_command
        .get(src)
        .and_then(|values| values.get(result))
        .and_then(|elements| elements.get(elem_index))
    {
        return Ok(element.clone());
    }
    let vector = returns_per_command
        .get(src)
        .and_then(|values| values.get(result))
        .with_context(|| format!("PTB NestedResult ref command {src} result {result} not found"))?;
    ptb_unwrap_vector_element(vector, elem_index)
}

fn resolve_ptb_value(
    arg: &PtbArg,
    current_index: usize,
    created_ids_per_command: &[Vec<String>],
    returns_per_command: &[Vec<Vec<u8>>],
    working_arc: &Arc<RwLock<StateManager>>,
    tx_inputs: &[ObjectInput],
    gas_coin_id: Option<&str>,
    returns_elements_per_command: &[Vec<Vec<Vec<u8>>>],
) -> Result<ResolvedPtbValue> {
    match arg {
        PtbArg::Pure(bytes) => {
            Ok(ResolvedPtbValue { bytes: bytes.clone(), object_id: None, mutable_binding: true })
        }
        PtbArg::CreatedObject { command: src, index: src_index } => {
            ensure!(
                (*src as usize) < current_index,
                "PTB CreatedObject ref must point to an earlier command"
            );
            let created_id = created_ids_per_command
                .get(*src as usize)
                .and_then(|ids| ids.get(*src_index as usize))
                .with_context(|| {
                    format!("PTB CreatedObject ref command {src} index {src_index} not found")
                })?
                .clone();
            let addr =
                move_core_types::account_address::AccountAddress::from_hex_literal(&created_id)
                    .with_context(|| {
                        format!("Created object id {created_id} is not a valid address")
                    })?;
            Ok(ResolvedPtbValue {
                bytes: addr.to_vec(),
                object_id: Some(created_id),
                mutable_binding: true,
            })
        }
        PtbArg::Result { command: src, index: src_index } => {
            ensure!(
                (*src as usize) < current_index,
                "PTB Result ref must point to an earlier command"
            );
            let value = returns_per_command
                .get(*src as usize)
                .and_then(|values| values.get(*src_index as usize))
                .with_context(|| {
                    format!("PTB Result ref command {src} index {src_index} not found")
                })?
                .clone();
            Ok(ptb_value_or_detected_object(value, working_arc))
        }
        PtbArg::NestedResult { command: src, result, index: elem_index } => {
            ensure!(
                (*src as usize) < current_index,
                "PTB NestedResult ref must point to an earlier command"
            );
            let element = ptb_nested_element(
                *src as usize,
                *result as usize,
                *elem_index as usize,
                returns_per_command,
                returns_elements_per_command,
            )?;
            Ok(ptb_value_or_detected_object(element, working_arc))
        }
        PtbArg::Input(index) => {
            let input = tx_inputs
                .get(*index as usize)
                .with_context(|| format!("PTB Input ref {index} out of range"))?;
            let object_id = kanari_types::object::canonical_object_id(&input.object_ref.object_id)
                .with_context(|| {
                    format!(
                        "PTB Input object id {} is not a valid address",
                        input.object_ref.object_id
                    )
                })?;
            let addr =
                move_core_types::account_address::AccountAddress::from_hex_literal(&object_id)
                    .with_context(|| {
                        format!("PTB Input object id {object_id} is not a valid address")
                    })?;
            Ok(ResolvedPtbValue {
                bytes: addr.to_vec(),
                object_id: Some(object_id),
                mutable_binding: input.mutable,
            })
        }
        PtbArg::GasCoin => {
            let object_id = gas_coin_id
                .context("PTB GasCoin arg but transaction has no gas payment coin")?
                .to_string();
            let addr =
                move_core_types::account_address::AccountAddress::from_hex_literal(&object_id)
                    .with_context(|| {
                        format!("PTB gas coin id {object_id} is not a valid address")
                    })?;
            Ok(ResolvedPtbValue {
                bytes: addr.to_vec(),
                object_id: Some(object_id),
                mutable_binding: false,
            })
        }
    }
}

/// Ownership gate for native commands consuming a pre-existing object via
/// a tx-level `Input` or `GasCoin` reference: mutable owned objects must
/// belong to the sender; shared objects are open; immutable and
/// object-owned children cannot be mutated by native commands.
fn ensure_native_mutation_authority(
    stored: &crate::changeset::CreatedObject,
    object_id: &str,
    sender_addr: move_core_types::account_address::AccountAddress,
) -> Result<()> {
    match &stored.owner_kind {
        kanari_types::transaction::ObjectOwnerKind::AddressOwner(_) => {
            ensure!(
                stored.owner == sender_addr,
                "PTB native command object {object_id} is owned by {:?}, not the sender",
                stored.owner
            );
            Ok(())
        }
        // Native commands consume or rewrite their object arguments. A shared
        // object may only ever be borrowed, and no sender is authorized to
        // split, merge or transfer it away: treating "shared" as universal
        // authority let anyone who declared a shared coin as mutable drain it.
        kanari_types::transaction::ObjectOwnerKind::Shared { .. } => {
            anyhow::bail!("PTB native command cannot mutate shared object {object_id}")
        }
        kanari_types::transaction::ObjectOwnerKind::Immutable => {
            anyhow::bail!("PTB native command cannot mutate immutable object {object_id}")
        }
        kanari_types::transaction::ObjectOwnerKind::ObjectOwner(parent) => {
            anyhow::bail!(
                "PTB native command cannot mutate object-owned object {object_id} (parent {parent})"
            )
        }
    }
}

/// Resolve an object argument for a native command. Native commands run
/// without the VM's object-binding ownership checks, so the executor must
/// enforce the same authority rules itself: a pre-existing object may only
/// be named by a *mutable* input declared on this command, and a
/// cross-command reference may only name objects created by an earlier
/// command in this block (or objects declared mutable on this command).
/// Without this, anyone who knows a victim's object id could split, merge,
/// or transfer it away with a bare `Pure` address argument.
fn resolve_ptb_object_id(
    arg: &PtbArg,
    current_index: usize,
    created_ids_per_command: &[Vec<String>],
    returns_per_command: &[Vec<Vec<u8>>],
    working_arc: &Arc<RwLock<StateManager>>,
    declared_inputs: &[ObjectInput],
    tx_inputs: &[ObjectInput],
    gas_coin_id: Option<&str>,
    sender_addr: move_core_types::account_address::AccountAddress,
    returns_elements_per_command: &[Vec<Vec<Vec<u8>>>],
) -> Result<String> {
    let mut declared_mutable_ids: std::collections::HashSet<String> =
        std::collections::HashSet::new();
    for input in declared_inputs.iter().filter(|input| input.mutable) {
        let canonical = kanari_types::object::canonical_object_id(&input.object_ref.object_id)
            .with_context(|| {
                format!(
                    "PTB declared input object id {} is not a valid address",
                    input.object_ref.object_id
                )
            })?;
        declared_mutable_ids.insert(canonical);
    }
    match arg {
        PtbArg::Pure(bytes) => {
            ensure!(bytes.len() == 32, "PTB native command object arg must be a 32-byte address");
            let object_id = ptb_canonical_id(bytes)
                .context("PTB native command object arg is not a valid address")?;
            ensure!(
                declared_mutable_ids.contains(&object_id),
                "PTB native command object {object_id} must be declared as a mutable object input"
            );
            Ok(object_id)
        }
        PtbArg::Input(_) | PtbArg::GasCoin => {
            // Resolution (index/gas-coin lookup, canonical id) is shared
            // with `resolve_ptb_value`; native commands additionally
            // require a mutable declaration (tx-level inputs only — the
            // gas coin resolves read-only for VM binding but the sender's
            // own payment coin is mutation-authorized below) and pass the
            // ownership/authority gate against current working state.
            let resolved = resolve_ptb_value(
                arg,
                current_index,
                created_ids_per_command,
                returns_per_command,
                working_arc,
                tx_inputs,
                gas_coin_id,
                returns_elements_per_command,
            )?;
            let object_id = resolved.object_id.with_context(|| {
                "PTB native command arg does not resolve to an object".to_string()
            })?;
            if matches!(arg, PtbArg::Input(_)) {
                ensure!(
                    resolved.mutable_binding,
                    "PTB native command tx-level input {} must be declared mutable",
                    object_id
                );
            }
            let stored = ptb_load_object(working_arc, &object_id)?;
            ensure_native_mutation_authority(&stored, &object_id, sender_addr)?;
            Ok(object_id)
        }
        PtbArg::CreatedObject { .. } => {
            let resolved = resolve_ptb_value(
                arg,
                current_index,
                created_ids_per_command,
                returns_per_command,
                working_arc,
                tx_inputs,
                gas_coin_id,
                returns_elements_per_command,
            )?;
            let object_id = resolved.object_id.with_context(|| {
                "PTB native command arg does not resolve to an object".to_string()
            })?;
            // Same authority gate as Input/GasCoin: a created object may have
            // been handed to a third party by the creating Move call.
            let stored = ptb_load_object(working_arc, &object_id)?;
            ensure_native_mutation_authority(&stored, &object_id, sender_addr)?;
            Ok(object_id)
        }
        PtbArg::Result { command: src, .. } | PtbArg::NestedResult { command: src, .. } => {
            // Resolution (earlier-command check, return/element lookup,
            // object detection) is shared with `resolve_ptb_value`; the
            // native gate adds created-in-source-command-or-declared-
            // mutable authorization on top of the resolved object id.
            let resolved = resolve_ptb_value(
                arg,
                current_index,
                created_ids_per_command,
                returns_per_command,
                working_arc,
                tx_inputs,
                gas_coin_id,
                returns_elements_per_command,
            )?;
            let object_id = resolved.object_id.with_context(|| {
                "PTB native command arg does not resolve to an object".to_string()
            })?;
            let created_in_src = created_ids_per_command
                .get(*src as usize)
                .is_some_and(|ids| ids.contains(&object_id));
            ensure!(
                created_in_src || declared_mutable_ids.contains(&object_id),
                "PTB native command object {object_id} was not created by an earlier command or declared mutable on this command"
            );
            // The source command may have transferred the created object to a
            // third party before returning its id: re-check live ownership
            // exactly like the CreatedObject arm instead of trusting the
            // earlier-command provenance alone.
            let stored = ptb_load_object(working_arc, &object_id)?;
            ensure_native_mutation_authority(&stored, &object_id, sender_addr)?;
            Ok(object_id)
        }
    }
}

fn resolve_ptb_u64(
    arg: &PtbArg,
    current_index: usize,
    created_ids_per_command: &[Vec<String>],
    returns_per_command: &[Vec<Vec<u8>>],
    working_arc: &Arc<RwLock<StateManager>>,
    tx_inputs: &[ObjectInput],
    gas_coin_id: Option<&str>,
    returns_elements_per_command: &[Vec<Vec<Vec<u8>>>],
) -> Result<u64> {
    let resolved = resolve_ptb_value(
        arg,
        current_index,
        created_ids_per_command,
        returns_per_command,
        working_arc,
        tx_inputs,
        gas_coin_id,
        returns_elements_per_command,
    )?;
    bcs::from_bytes::<u64>(&resolved.bytes).context("PTB amount arg is not a BCS u64")
}

fn resolve_ptb_address(
    arg: &PtbArg,
    current_index: usize,
    created_ids_per_command: &[Vec<String>],
    returns_per_command: &[Vec<Vec<u8>>],
    working_arc: &Arc<RwLock<StateManager>>,
    tx_inputs: &[ObjectInput],
    gas_coin_id: Option<&str>,
    returns_elements_per_command: &[Vec<Vec<Vec<u8>>>],
) -> Result<move_core_types::account_address::AccountAddress> {
    let resolved = resolve_ptb_value(
        arg,
        current_index,
        created_ids_per_command,
        returns_per_command,
        working_arc,
        tx_inputs,
        gas_coin_id,
        returns_elements_per_command,
    )?;
    ensure!(resolved.bytes.len() == 32, "PTB address arg must be 32 bytes");
    move_core_types::account_address::AccountAddress::from_bytes(&resolved.bytes)
        .context("PTB address arg is not a valid address")
}

/// Materialize coin objects that a Move call returned by value.
///
/// The VM session does not put returned objects into storage effects (the
/// adapter owns them, Sui-style), so a `coin::divide_into_n` call would
/// debit the source coin and drop the split coins. When a return value is
/// a single `Coin` BCS (40 bytes) or a vector of them whose ids are fresh
/// derivations of this transaction and absent from both the changeset and
/// the working state, re-create the objects owned by the sender.
///
/// Conservation cap: the total balance materialized may not exceed what
/// this changeset net-debited from pre-existing coins of the same type
/// (last write per object). Move abilities already prevent forging a
/// `Coin` with an arbitrary balance, so this is defense in depth against
/// return bytes that merely resemble a Coin BCS.
fn ptb_materialize_returned_coins(
    cs: &mut ChangeSet,
    tx_hash: &[u8],
    ids_created_before: u64,
    sender: move_core_types::account_address::AccountAddress,
    working_arc: &Arc<RwLock<StateManager>>,
) -> Result<()> {
    let mut coin_types: std::collections::BTreeSet<String> = cs
        .created_objects
        .iter()
        .map(|(_, created)| created.type_name.clone())
        .filter(|object_type| kanari_types::coin::CoinModule::is_coin_object_type(object_type))
        .collect();
    if coin_types.len() > 1 {
        anyhow::bail!(
            "Programmable command returned coins of multiple types ({:?}); refusing to guess their type",
            coin_types
        );
    }
    let Some(coin_type) = coin_types.pop_first() else {
        return Ok(());
    };
    let mut existing_ids: std::collections::HashSet<String> = cs
        .created_objects
        .iter()
        .filter_map(|(id, _)| kanari_types::object::canonical_object_id(id))
        .collect();

    // Net balance debited from pre-existing coins of this type by this
    // changeset (last write per object wins), as the materialization budget.
    let mut remaining_budget: i128 = {
        let mut last_by_id: std::collections::BTreeMap<String, &crate::changeset::CreatedObject> =
            std::collections::BTreeMap::new();
        for (id, created) in &cs.created_objects {
            if created.type_name == coin_type
                && let Some(canonical) = kanari_types::object::canonical_object_id(id)
            {
                last_by_id.insert(canonical, created);
            }
        }
        let mut net_debit: i128 = 0;
        let working = working_arc.read().unwrap_or_else(|poisoned| poisoned.into_inner());
        for (canonical_id, created) in &last_by_id {
            if let Ok(Some(existing)) = working.get_object(canonical_id) {
                let old = kanari_types::coin::CoinModule::read_balance(&existing.data).unwrap_or(0)
                    as i128;
                let new = kanari_types::coin::CoinModule::read_balance(&created.data).unwrap_or(0)
                    as i128;
                net_debit += old - new;
            }
        }
        // Coins consumed by value are deleted, not rewritten: their balance
        // funds returned coins too (`into_balance` + `from_balance`, merge
        // sources). Skipping them made legitimate returns unmaterializable.
        for deleted_id in &cs.deleted_objects {
            let Some(canonical) = kanari_types::object::canonical_object_id(deleted_id) else {
                continue;
            };
            if last_by_id.contains_key(&canonical) {
                continue;
            }
            if let Ok(Some(existing)) = working.get_object(&canonical)
                && existing.type_name == coin_type
            {
                net_debit += kanari_types::coin::CoinModule::read_balance(&existing.data)
                    .unwrap_or(0) as i128;
            }
        }
        net_debit.max(0)
    };

    let mut candidates: Vec<Vec<u8>> = Vec::new();
    for value in &cs.return_values.clone() {
        if value.len() == 40 {
            candidates.push(value.clone());
            continue;
        }
        if let Some((count, header_len)) = kanari_types::bcs_codec::read_uleb128(value, 0)
            && count > 0
            && value.len() > header_len
            && (value.len() - header_len) % count == 0
            && (value.len() - header_len) / count == 40
        {
            let (chunks, _) = value[header_len..].as_chunks::<40>();
            for chunk in chunks {
                candidates.push(chunk.to_vec());
            }
        }
    }

    // Cheapest checks first: the conservation budget rejects inflated
    // candidates before any hashing, and fresh-id derivation (4096
    // Blake2b hashes per candidate) is capped so a return value stuffed
    // with look-alike elements cannot burn validator CPU. Legitimate
    // returns come from bounded splits (far below either cap).
    let mut fresh_checks: usize = 0;
    for candidate in candidates {
        let Ok(addr) =
            move_core_types::account_address::AccountAddress::from_bytes(&candidate[..32])
        else {
            continue;
        };
        // `to_hex_literal` strips leading zeros; canonical ids are
        // zero-padded to 64 hex digits. Normalize before comparing
        // against changeset ids or a derived id whose first nibble is
        // zero (0x02ab… vs 0x2ab…) would look unmaterialized.
        let object_id = kanari_types::object::object_id_for_address(&addr);
        if existing_ids.contains(&object_id) {
            continue;
        }
        let Ok(balance_bytes) = <[u8; 8]>::try_from(&candidate[32..40]) else {
            continue;
        };
        let balance = i128::from(u64::from_le_bytes(balance_bytes));
        if balance > remaining_budget {
            continue;
        }
        let in_working = {
            let working = working_arc.read().unwrap_or_else(|poisoned| poisoned.into_inner());
            matches!(working.get_object(&object_id), Ok(Some(_)))
        };
        if in_working {
            continue;
        }
        if fresh_checks >= 512 {
            continue;
        }
        fresh_checks += 1;
        // Only materialize ids actually derived from this transaction.
        let is_fresh = (0..4096u64).any(|offset| {
            kanari_types::tx_context::TxContextModule::derive_object_address(
                tx_hash,
                ids_created_before.saturating_add(offset),
            ) == Some(addr)
        });
        if !is_fresh {
            continue;
        }
        remaining_budget -= balance;
        existing_ids.insert(object_id.clone());
        cs.created_objects.push((
            object_id,
            crate::changeset::CreatedObject {
                owner: sender,
                owner_kind: kanari_types::transaction::ObjectOwnerKind::AddressOwner(
                    sender.to_hex_literal(),
                ),
                uid: Some(kanari_types::object::UIDRecord::new(addr)),
                id: None,
                type_name: coin_type.clone(),
                data: candidate,
                version: kanari_types::object::INITIAL_OBJECT_VERSION,
            },
        ));
    }
    Ok(())
}

/// Validate the declared inputs of a native command against the working
/// state. Native commands never enter the VM dispatch path, so the
/// ownership/digest checks in `validate_transaction_object_access` (which
/// the PTB intercept bypasses for the outer transaction) must be repeated
/// here: without this, a signed block could declare another sender's coin
/// as a mutable input (the declared owner field is attacker-controlled)
/// and split/merge/transfer it away. Mirrors the admission rules: shared
/// refs pin the initial version with the current digest, mutable owned
/// objects must belong to the sender, immutable objects cannot be
/// mutable, and object-owned children are not top-level inputs.
fn validate_native_declared_inputs(
    working_arc: &Arc<RwLock<StateManager>>,
    inputs: &[ObjectInput],
    sender_addr: move_core_types::account_address::AccountAddress,
) -> Result<()> {
    for input in inputs {
        let stored = ptb_load_object(working_arc, &input.object_ref.object_id)?;
        let stored_digest = stored.digest(&input.object_ref.object_id);
        match &stored.owner_kind {
            kanari_types::transaction::ObjectOwnerKind::Shared { initial_shared_version } => {
                ensure!(
                    input.object_ref.version == *initial_shared_version,
                    "Shared object input {} must use its initial shared version {}",
                    input.object_ref.object_id,
                    initial_shared_version
                );
                ensure!(
                    input.object_ref.digest == stored_digest,
                    "Shared object input {} digest mismatch",
                    input.object_ref.object_id
                );
            }
            kanari_types::transaction::ObjectOwnerKind::ObjectOwner(parent) => {
                anyhow::bail!(
                    "Object {} is owned by object {parent} and cannot be a top-level PTB native input",
                    input.object_ref.object_id
                );
            }
            kanari_types::transaction::ObjectOwnerKind::Immutable => {
                ensure!(
                    !input.mutable,
                    "Immutable object input {} cannot be declared mutable",
                    input.object_ref.object_id
                );
                ensure!(
                    input.object_ref.version == stored.version
                        && input.object_ref.digest == stored_digest,
                    "Immutable object input {} version/digest mismatch",
                    input.object_ref.object_id
                );
            }
            kanari_types::transaction::ObjectOwnerKind::AddressOwner(_) => {
                ensure!(
                    input.object_ref.version == stored.version
                        && input.object_ref.digest == stored_digest,
                    "Object input {} version/digest mismatch",
                    input.object_ref.object_id
                );
                if input.mutable {
                    ensure!(
                        stored.owner == sender_addr,
                        "Mutable object input {} is owned by {:?}, not the sender",
                        input.object_ref.object_id,
                        stored.owner
                    );
                }
            }
        }
        if let Some(kanari_types::transaction::ObjectOwnerKind::AddressOwner(expected)) =
            &input.owner
        {
            let expected_addr = KanariAddress::parse_to_account_address(expected)?;
            ensure!(
                stored.owner == expected_addr,
                "Owned object {} is not owned by declared owner {}",
                input.object_ref.object_id,
                expected
            );
        }
        if matches!(input.owner, Some(kanari_types::transaction::ObjectOwnerKind::Immutable))
            && input.mutable
        {
            anyhow::bail!(
                "Immutable object input {} cannot be declared mutable",
                input.object_ref.object_id
            );
        }
    }
    Ok(())
}

/// Re-sync declared input refs (version/digest) to the working state.
/// A block may name the same object in several commands; after an earlier
/// command mutates it, the upfront ref is stale. Shared refs keep their
/// pinned initial version and only refresh the digest. Ownership and
/// mutability rules are still enforced afterwards by the dispatch/native
/// validators — this only tracks legitimate in-block evolution.
fn refresh_declared_inputs(working_arc: &Arc<RwLock<StateManager>>, inputs: &mut [ObjectInput]) {
    for input in inputs.iter_mut() {
        let Ok(stored) = ptb_load_object(working_arc, &input.object_ref.object_id) else {
            continue;
        };
        if !matches!(&stored.owner_kind, kanari_types::transaction::ObjectOwnerKind::Shared { .. })
        {
            input.object_ref.version = stored.version;
        }
        input.object_ref.digest = stored.digest(&input.object_ref.object_id);
    }
}

/// Strip per-command gas settlement from a synthetic execution's
/// changeset: execution required an explicit gas payment object, but
/// debiting it (and minting a DAO fee coin from the shared tx hash) per
/// command would double-count or collide. The merged changeset is
/// settled once by the caller with the outer transaction's gas payment.
fn ptb_strip_synthetic_gas(cs: &mut ChangeSet) {
    let fee_coin_ids: std::collections::HashSet<String> = cs
        .gas_fee_coins
        .iter()
        .filter_map(|id| kanari_types::object::canonical_object_id(id))
        .collect();
    cs.created_objects.retain(|(id, _)| {
        kanari_types::object::canonical_object_id(id)
            .is_none_or(|canonical| !fee_coin_ids.contains(&canonical))
    });
    cs.gas_payment = None;
    cs.gas_object_refs.clear();
    cs.gas_fee_coins.clear();
    // Per-command annotations describe intermediate versions and the fee coin
    // that was just stripped. The caller re-annotates the final merged
    // changeset against committed state.
    cs.explicit_object_changes.clear();
}

/// Ids newly created by a synthetic execution: ids absent from the
/// working state before it ran. Mutated pre-existing objects also appear
/// in created_objects but consumed no fresh-id counter and must not
/// shift CreatedObject indices.
fn ptb_new_object_ids(cs: &ChangeSet, working_arc: &Arc<RwLock<StateManager>>) -> Vec<String> {
    let working = working_arc.read().unwrap_or_else(|poisoned| poisoned.into_inner());
    cs.created_objects
        .iter()
        .filter_map(|(id, _)| {
            let canonical = kanari_types::object::canonical_object_id(id)?;
            match working.get_object(&canonical) {
                Ok(None) => Some(canonical),
                _ => None,
            }
        })
        .collect()
}

fn ptb_snapshot_overlay(working_arc: &Arc<RwLock<StateManager>>) -> Option<crate::StateOverlay> {
    let working = working_arc.read().unwrap_or_else(|poisoned| poisoned.into_inner());
    (!working.overlay.is_empty()).then(|| working.overlay.clone())
}

/// Fail closed on return values that look like objects created by this
/// call but were not materialized (only `Coin` returns are). The runtime
/// does not put by-value object returns into storage effects, so without
/// this check such an object would silently vanish from the block's
/// effects while the transaction reports success. Bare 32-byte address
/// returns are exempt (indistinguishable from plain address values), as
/// are elements whose id already exists in the changeset or working
/// state (pass-through objects the runtime did record).
fn ptb_reject_unmaterialized_object_returns(
    cs: &ChangeSet,
    tx_hash: &[u8],
    ids_created_before: u64,
    working_arc: &Arc<RwLock<StateManager>>,
) -> Result<()> {
    let existing_ids: std::collections::HashSet<String> = cs
        .created_objects
        .iter()
        .map(|(id, _)| {
            kanari_types::object::canonical_object_id(id)
                .with_context(|| format!("PTB created object id {id} is not a valid address"))
        })
        .collect::<anyhow::Result<_>>()?;

    let mut fresh_checks: usize = 0;
    for value in &cs.return_values {
        // Candidate elements: a single >32-byte value, a 40-byte coin-shaped
        // value, or fixed-size elements (>= 40 bytes) of a vector return.
        let mut candidates: Vec<&[u8]> = Vec::new();
        if value.len() == 40 {
            candidates.push(value.as_slice());
        } else if let Some((count, header_len)) = kanari_types::bcs_codec::read_uleb128(value, 0)
            && count > 0
            && value.len() > header_len
            && (value.len() - header_len) % count == 0
            && (value.len() - header_len) / count > 32
        {
            let element_size = (value.len() - header_len) / count;
            candidates.extend(value[header_len..].chunks_exact(element_size));
        } else if value.len() > 32 {
            candidates.push(value.as_slice());
        }
        for element in candidates {
            if element.len() < 32 {
                continue;
            }
            let Ok(addr) =
                move_core_types::account_address::AccountAddress::from_bytes(&element[..32])
            else {
                continue;
            };
            // Normalize to the canonical zero-padded spelling (see
            // `ptb_materialize_returned_coins`): an unpadded
            // `to_hex_literal` would never match the padded ids in the
            // changeset when the derived id's first nibble is zero.
            let object_id = kanari_types::object::object_id_for_address(&addr);
            if existing_ids.contains(&object_id) {
                continue;
            }
            let in_working = {
                let working = working_arc.read().unwrap_or_else(|poisoned| poisoned.into_inner());
                matches!(working.get_object(&object_id), Ok(Some(_)))
            };
            if in_working {
                continue;
            }
            if fresh_checks >= 512 {
                anyhow::bail!(
                    "Programmable command returned too many object candidates to verify safely"
                );
            }
            fresh_checks += 1;
            let is_fresh = (0..4096u64).any(|offset| {
                kanari_types::tx_context::TxContextModule::derive_object_address(
                    tx_hash,
                    ids_created_before.saturating_add(offset),
                ) == Some(addr)
            });
            if is_fresh {
                anyhow::bail!(
                    "Programmable command returned an object by value ({object_id}) that cannot be materialized (only Coin returns are materialized)"
                );
            }
        }
    }
    Ok(())
}

/// Validate declared Publish/Upgrade dependencies: each address must
/// already have published objects in the working state (the bytecode
/// itself links dependencies by address; this makes the declared list
/// fail fast and explicitly when a dependency is missing).
fn ptb_validate_publish_dependencies(
    working_arc: &Arc<RwLock<StateManager>>,
    dependencies: &[String],
) -> Result<()> {
    for dependency in dependencies {
        let dep_addr = KanariAddress::parse_to_account_address(dependency).with_context(|| {
            format!("PTB Publish dependency {dependency} is not a valid address")
        })?;
        let existing = {
            let working = working_arc.read().unwrap_or_else(|poisoned| poisoned.into_inner());
            working.query_objects(Some(dep_addr), None, None, None, None)
        };
        let existing = existing
            .with_context(|| format!("PTB Publish dependency {dependency} lookup failed"))?;
        ensure!(
            !existing.is_empty(),
            "PTB Publish dependency {dependency} has no published package in state"
        );
    }
    Ok(())
}

/// Outcome of one synthetic PTB command execution: merged-ready
/// changeset, newly created object ids, return values, and per-return
/// element splits for exact `NestedResult` resolution.
type PtbSyntheticOutcome = (ChangeSet, Vec<String>, Vec<Vec<u8>>, Vec<Vec<Vec<u8>>>);

fn ptb_record_previous_ref(
    cs: &mut ChangeSet,
    object_id: &str,
    stored: &crate::changeset::CreatedObject,
) {
    cs.previous_object_refs.entry(object_id.to_string()).or_insert_with(|| {
        kanari_types::transaction::ObjectRef::new(
            object_id.to_string(),
            stored.version,
            stored.digest(object_id),
        )
    });
}

/// Run the consensus deny/pause input gates for native PTB commands, which
/// never go through the Move entry path.
fn enforce_native_input_policy(
    runtime: &MoveRuntime,
    working_arc: &Arc<RwLock<StateManager>>,
    sender: AccountAddress,
    inputs: &[kanari_types::transaction::ObjectInput],
) -> Result<()> {
    let mut objects = Vec::with_capacity(inputs.len());
    {
        let working = working_arc.read().unwrap_or_else(|poisoned| poisoned.into_inner());
        for input in inputs {
            if let Some(stored) = working.get_object(&input.object_ref.object_id)? {
                objects.push((stored.type_name, stored.data));
            }
        }
    }
    runtime.enforce_input_policy_for_objects(
        sender,
        &objects,
        crate::overlay_view(ptb_snapshot_overlay(working_arc)),
    )
}

fn ptb_load_object(
    working_arc: &Arc<RwLock<StateManager>>,
    object_id: &str,
) -> Result<crate::changeset::CreatedObject> {
    let working = working_arc.read().unwrap_or_else(|poisoned| poisoned.into_inner());
    working
        .get_object(object_id)
        .with_context(|| format!("Object {object_id} not found in working state"))?
        .with_context(|| format!("Object {object_id} not found in working state"))
}

/// Execute one synthetic transaction (a MoveCall or a publish/upgrade)
/// against the working clone and normalize its changeset for merging:
/// strip per-command gas settlement, fail fast on error, materialize
/// returned coins, and compute newly created ids + return values.
#[allow(clippy::too_many_arguments)]
fn execute_ptb_synthetic(
    epoch: u64,
    dao: AccountAddress,
    outer_tx: &Transaction,
    synthetic: &Transaction,
    tx_hash: &[u8],
    runtime: &MoveRuntime,
    working_arc: &Arc<RwLock<StateManager>>,
    timestamp: Option<u64>,
    persist_runtime_state: bool,
    ids_created: u64,
    index: usize,
) -> Result<PtbSyntheticOutcome> {
    let snapshot_overlay = ptb_snapshot_overlay(working_arc);
    let mut cs = crate::execution::execute_transaction_to_changeset(
        runtime,
        synthetic,
        tx_hash,
        working_arc,
        epoch,
        dao,
        timestamp,
        persist_runtime_state,
        crate::overlay_view(snapshot_overlay),
        ids_created,
    )
    .map_err(|e| anyhow::anyhow!("Programmable command {index} failed: {e:#}"))?;
    ptb_strip_synthetic_gas(&mut cs);
    if !cs.success {
        return Err(anyhow::anyhow!(
            cs.error_message
                .clone()
                .unwrap_or_else(|| format!("Programmable command {index} failed"))
        ));
    }
    // Returned-by-value coins are not in storage effects; materialize
    // them owned by the sender (Sui-style).
    ptb_materialize_returned_coins(
        &mut cs,
        tx_hash,
        ids_created,
        KanariAddress::parse_to_account_address(outer_tx.sender_address())?,
        working_arc,
    )?;
    ptb_reject_unmaterialized_object_returns(&cs, tx_hash, ids_created, working_arc)?;
    let new_object_ids = ptb_new_object_ids(&cs, working_arc);
    let command_returns = cs.return_values.clone();
    cs.return_values.clear();
    let command_return_elements = cs.return_value_elements.clone();
    cs.return_value_elements.clear();
    Ok((cs, new_object_ids, command_returns, command_return_elements))
}

/// Execute a programmable transaction block: run each command
/// sequentially against a working clone of the state, applying each
/// command's changeset to the clone so later commands observe earlier
/// effects. Nothing reaches the real state until the caller applies the
/// single merged changeset, so a failing command aborts the whole block
/// atomically (the working clone is dropped). Gas is settled once from
/// the outer transaction's payment, never per command.
///
/// Commands cover Sui-style Move calls plus native `TransferObjects`,
/// `SplitCoins`, `MergeCoins`, and `MakeMoveVec`. Cross-command
/// dependencies work through `PtbArg::CreatedObject`, `PtbArg::Result`,
/// and `PtbArg::NestedResult` (object inputs synthesized from the
/// working state). Gas is metered cumulatively: each command runs
/// against the remaining transaction gas limit.
#[allow(clippy::too_many_arguments)]
pub fn execute_programmable_commands(
    runtime: &MoveRuntime,
    tx: &Transaction,
    tx_hash: &[u8],
    state_arc: &Arc<RwLock<StateManager>>,
    epoch: u64,
    dao: AccountAddress,
    timestamp: Option<u64>,
    _persist_runtime_state: bool,
    state_view: Option<StateViewRef>,
    commands: &[kanari_types::transaction::PtbCommand],
) -> Result<ChangeSet> {
    ensure!(!commands.is_empty(), "Programmable transaction must contain at least one command");
    ensure!(
        commands.len() <= kanari_types::transaction::MAX_PTB_COMMANDS,
        "Programmable transaction exceeds {} commands",
        kanari_types::transaction::MAX_PTB_COMMANDS
    );

    let working_state = {
        let mut working = state_arc.read().unwrap_or_else(|poisoned| poisoned.into_inner()).clone();
        if let Some(view) = state_view {
            // PTB commands execute against a working StateManager clone,
            // which still consumes a flat overlay map; flatten the view
            // (multi-version views materialize base + predecessor
            // versions below the reader index) only at this boundary.
            working.overlay = Arc::new(crate::StateView::materialize(view.as_ref()));
        }
        working
    };
    let working_arc = Arc::new(RwLock::new(working_state));

    let sender_addr = KanariAddress::parse_to_account_address(tx.sender_address())?;

    // A fee coin is minted at settlement and debited from the gas objects:
    // without a gas payment there is nothing to debit and the checkpoint
    // would abort at apply.
    ensure!(
        tx.gas_payment().is_some_and(|payment| !payment.payment_objects.is_empty()),
        "Programmable transaction requires a non-empty gas payment"
    );

    // Pin the caller-supplied object refs once against the block-start state.
    // The per-command refresh below exists for legitimate in-block reuse;
    // without this initial check it would overwrite a stale version/digest
    // before any validator could reject it, making the pinning vacuous.
    let declared_inputs: Vec<ObjectInput> = tx.object_inputs();
    validate_native_declared_inputs(&working_arc, &declared_inputs, sender_addr)?;

    // Gas payment objects must belong to the sender and be mutable coins:
    // a PTB made only of native commands never runs the synthetic
    // transaction that would otherwise check this, and the fee debit would
    // take funds from a foreign object.
    if let Some(payment) = tx.gas_payment() {
        let working = working_arc.read().unwrap_or_else(|poisoned| poisoned.into_inner());
        for payment_ref in &payment.payment_objects {
            let stored =
                working.get_object(&payment_ref.object_id).ok().flatten().with_context(|| {
                    format!("Gas payment object {} does not exist", payment_ref.object_id)
                })?;
            ensure!(
                stored.owner == sender_addr,
                "Gas payment object {} is owned by {:?}, not the sender",
                payment_ref.object_id,
                stored.owner
            );
            ensure!(
                !matches!(
                    stored.owner_kind,
                    kanari_types::transaction::ObjectOwnerKind::Shared { .. }
                        | kanari_types::transaction::ObjectOwnerKind::Immutable
                ),
                "Gas payment object {} must be an owned coin",
                payment_ref.object_id
            );
        }
    }

    // The gas coin can be split/transferred natively, so it must pass the same
    // sender-deny / coin-pause gate as declared inputs.
    if let Some(payment) = tx.gas_payment() {
        let mut objects = Vec::with_capacity(payment.payment_objects.len());
        {
            let working = working_arc.read().unwrap_or_else(|poisoned| poisoned.into_inner());
            for payment_ref in &payment.payment_objects {
                if let Some(stored) = working.get_object(&payment_ref.object_id)? {
                    objects.push((stored.type_name, stored.data));
                }
            }
        }
        runtime.enforce_input_policy_for_objects(
            sender_addr,
            &objects,
            crate::overlay_view(ptb_snapshot_overlay(&working_arc)),
        )?;
    }

    // Mirror the single-call path's gas solvency check: commands may spend the
    // gas coin (SplitCoins(GasCoin), ...), and an underfunded payment would
    // otherwise produce a successful changeset whose fee cannot be debited,
    // failing the whole checkpoint deterministically at apply time.
    let gas_coin_type = tx_gas_coin_type(tx);
    let unit_price = gas_unit_price_for_coin(tx.gas_price(), &gas_coin_type);
    let max_gas_cost =
        tx.gas_limit().checked_mul(unit_price).context("Transaction maximum gas cost overflow")?;
    if max_gas_cost > 0 {
        let working = working_arc.read().unwrap_or_else(|poisoned| poisoned.into_inner());
        // Only the designated payment objects can be debited at settlement;
        // accepting owner-wide funds here would execute the block for free
        // once the fee is capped to the gas coin's actual balance.
        let payment_object_balance = gas_payment_object_balance(&working, tx, &gas_coin_type);
        ensure!(
            payment_object_balance >= max_gas_cost,
            "Insufficient gas payment balance: need {max_gas_cost}, designated objects have {payment_object_balance}"
        );
    }

    // Tx-level input union for `PtbArg::Input` resolution: every
    // command's declared inputs flattened in declaration order.
    let tx_input_union: Vec<ObjectInput> =
        commands.iter().flat_map(|command| command.object_inputs().iter().cloned()).collect();
    // `Input(i)` resolves against this union, not the consuming command's own
    // list. Policy-check the union once so an object declared on command A
    // cannot be smuggled into command B's native operation unchecked.
    {
        let mut union_objects = Vec::with_capacity(tx_input_union.len());
        {
            let working = working_arc.read().unwrap_or_else(|poisoned| poisoned.into_inner());
            for input in &tx_input_union {
                if let Some(stored) = working.get_object(&input.object_ref.object_id)? {
                    union_objects.push((stored.type_name, stored.data));
                }
            }
        }
        runtime.enforce_input_policy_for_objects(
            sender_addr,
            &union_objects,
            crate::overlay_view(ptb_snapshot_overlay(&working_arc)),
        )?;
    }
    let gas_coin_id: Option<String> = match tx.gas_payment() {
        Some(payment) => match payment.payment_objects.first() {
            Some(object_ref) => Some(
                kanari_types::object::canonical_object_id(&object_ref.object_id).with_context(
                    || {
                        format!(
                            "PTB gas payment object id {} is not a valid address",
                            object_ref.object_id
                        )
                    },
                )?,
            ),
            None => None,
        },
        None => None,
    };

    let mut merged = ChangeSet::new();
    // Disjoint id range per command. The VM's internal counter advances for
    // wrapped/nested/destroyed UIDs too, which the adapter cannot observe, so
    // sharing one running counter lets a later command re-derive an id. A
    // 2^32-wide range per command is far beyond what gas can allocate.
    const PTB_IDS_PER_COMMAND: u64 = 1 << 32;
    // Objects consumed by value (transfer / merge source / move-vec element)
    // cannot be referenced again in this block: Sui arguments are linear.
    // MoveCall uses are not recorded here because a call may legitimately take
    // the same object by mutable reference in several commands.
    let mut consumed_objects: std::collections::BTreeSet<String> =
        std::collections::BTreeSet::new();
    let mut remaining_gas_limit: u64 = tx.gas_limit();
    let mut created_ids_per_command: Vec<Vec<String>> = Vec::with_capacity(commands.len());
    let mut returns_per_command: Vec<Vec<Vec<u8>>> = Vec::with_capacity(commands.len());
    let mut returns_elements_per_command: Vec<Vec<Vec<Vec<u8>>>> =
        Vec::with_capacity(commands.len());
    for (index, command) in commands.iter().enumerate() {
        let command_ids_base = (index as u64).saturating_mul(PTB_IDS_PER_COMMAND);
        ensure!(
            remaining_gas_limit > 0,
            "Programmable transaction out of gas before command {index}"
        );
        // Refresh the gas payment ref against the working state: applying
        // the previous command debited the gas coin there, so the outer
        // transaction's original version/digest would now be stale. The
        // working-clone debits are throwaway — the caller applies the
        // merged changeset (single gas debit) on the real state.
        let refreshed_gas_payment = tx.gas_payment().map(|mut payment| {
            // `GasPayment::budget` is in gas units (validation compares it to
            // the transaction gas limit), not in cost: multiplying by the gas
            // price made every PTB with a price != 1 fail validation.
            payment.budget = remaining_gas_limit;
            if let Some(first) = payment.payment_objects.first_mut() {
                let working = working_arc.read().unwrap_or_else(|poisoned| poisoned.into_inner());
                if let Ok(Some(stored)) = working.get_object(&first.object_id) {
                    first.version = stored.version;
                    first.digest = stored.digest(&first.object_id);
                }
            }
            payment
        });
        let (mut command_cs, new_object_ids, command_returns, command_return_elements) =
            match command {
                kanari_types::transaction::PtbCommand::MoveCall(call) => {
                    let command = call;
                    // Resolve arguments: Pure bytes pass through; CreatedObject,
                    // Result, and NestedResult object values resolve to the object's
                    // address and synthesize its object input from the working state
                    // (such objects cannot be declared upfront because their ids
                    // derive from this transaction's hash or from earlier returns).
                    let mut resolved_args: Vec<Vec<u8>> = Vec::with_capacity(command.args.len());
                    let mut synthetic_inputs = command.object_inputs.clone();
                    refresh_declared_inputs(&working_arc, &mut synthetic_inputs);
                    for arg in &command.args {
                        let resolved = resolve_ptb_value(
                            arg,
                            index,
                            &created_ids_per_command,
                            &returns_per_command,
                            &working_arc,
                            &tx_input_union,
                            gas_coin_id.as_deref(),
                            &returns_elements_per_command,
                        )?;
                        if let Some(created_id) = &resolved.object_id {
                            ensure!(
                                !consumed_objects.contains(created_id),
                                "PTB object {created_id} was already consumed by an earlier command"
                            );
                            let already_declared = synthetic_inputs.iter().any(|input| {
                                kanari_types::object::canonical_object_id(
                                    &input.object_ref.object_id,
                                )
                                .as_deref()
                                    == Some(created_id.as_str())
                            });
                            if !already_declared {
                                let stored = ptb_load_object(&working_arc, created_id)?;
                                // Defense in depth on top of dispatch-time
                                // object-access validation: only synthesize a
                                // mutable binding for objects this transaction
                                // created itself, sender-owned objects, or
                                // shared objects. A pre-existing object owned
                                // by someone else is left unbound so the VM
                                // binding/writeback path rejects it instead of
                                // mutating it under a synthesized input.
                                let created_in_block = created_ids_per_command
                                    .iter()
                                    .flatten()
                                    .any(|id| id == created_id);
                                let sender_owned = stored.owner == sender_addr;
                                let shared = matches!(
                                    &stored.owner_kind,
                                    kanari_types::transaction::ObjectOwnerKind::Shared { .. }
                                );
                                if created_in_block || sender_owned || shared {
                                    synthetic_inputs.push(ObjectInput {
                                        object_ref: kanari_types::transaction::ObjectRef::new(
                                            created_id.clone(),
                                            // Shared inputs pin their initial shared
                                            // version (the digest commits to current state).
                                            match &stored.owner_kind {
                                                kanari_types::transaction::ObjectOwnerKind::Shared {
                                                    initial_shared_version,
                                                } => *initial_shared_version,
                                                _ => stored.version,
                                            },
                                            stored.digest(created_id),
                                        ),
                                        owner: Some(stored.owner_kind.clone()),
                                        mutable: resolved.mutable_binding
                                            && !matches!(
                                            &stored.owner_kind,
                                            kanari_types::transaction::ObjectOwnerKind::Immutable
                                        ),
                                    });
                                }
                            }
                        }
                        resolved_args.push(resolved.bytes);
                    }
                    let synthetic = Transaction::ExecuteFunction {
                        sender: tx.sender().to_string(),
                        module: format!("{}::{}", command.package, command.module),
                        function: command.function.clone(),
                        type_args: command.type_args.clone(),
                        args: resolved_args,
                        object_inputs: synthetic_inputs,
                        // Execution requires an explicit gas payment object; the
                        // working-clone applies may debit it per command, but the
                        // caller applies the merged changeset (with the outer gas
                        // payment) exactly once on the real state.
                        gas_payment: refreshed_gas_payment,
                        gas_limit: remaining_gas_limit,
                        gas_price: tx.gas_price(),
                    };
                    execute_ptb_synthetic(
                        epoch,
                        dao,
                        tx,
                        &synthetic,
                        tx_hash,
                        runtime,
                        &working_arc,
                        timestamp,
                        // Never persist mid-PTB: this command's effects are
                        // applied to the working clone below and the merged
                        // changeset is applied once by the caller, so a later
                        // command failure must be able to discard them.
                        false,
                        command_ids_base,
                        index,
                    )?
                }
                kanari_types::transaction::PtbCommand::TransferObjects {
                    objects,
                    address,
                    object_inputs,
                } => {
                    let mut declared_inputs = object_inputs.clone();
                    refresh_declared_inputs(&working_arc, &mut declared_inputs);
                    validate_native_declared_inputs(&working_arc, &declared_inputs, sender_addr)?;
                    enforce_native_input_policy(
                        runtime,
                        &working_arc,
                        sender_addr,
                        &declared_inputs,
                    )?;
                    let destination = resolve_ptb_address(
                        address,
                        index,
                        &created_ids_per_command,
                        &returns_per_command,
                        &working_arc,
                        &tx_input_union,
                        gas_coin_id.as_deref(),
                        &returns_elements_per_command,
                    )?;
                    let mut cs = ChangeSet::new();
                    cs.input_objects = declared_inputs.clone();
                    let mut transferred_bytes = 0usize;
                    for object_arg in objects {
                        let object_id = resolve_ptb_object_id(
                            object_arg,
                            index,
                            &created_ids_per_command,
                            &returns_per_command,
                            &working_arc,
                            &declared_inputs,
                            &tx_input_union,
                            gas_coin_id.as_deref(),
                            sender_addr,
                            &returns_elements_per_command,
                        )?;
                        ensure!(
                            !consumed_objects.contains(&object_id),
                            "PTB object {object_id} was already consumed by an earlier command"
                        );
                        consumed_objects.insert(object_id.clone());
                        let stored = ptb_load_object(&working_arc, &object_id)?;
                        ensure!(
                            matches!(
                                stored.owner_kind,
                                kanari_types::transaction::ObjectOwnerKind::AddressOwner(_)
                            ),
                            "PTB TransferObjects only supports owned objects"
                        );
                        transferred_bytes = transferred_bytes.saturating_add(stored.data.len());
                        ptb_record_previous_ref(&mut cs, &object_id, &stored);
                        cs.created_objects.push((
                            object_id,
                            crate::changeset::CreatedObject {
                                owner: destination,
                                owner_kind:
                                    kanari_types::transaction::ObjectOwnerKind::AddressOwner(
                                        destination.to_hex_literal(),
                                    ),
                                uid: stored.uid.clone(),
                                id: stored.id.clone(),
                                type_name: stored.type_name.clone(),
                                data: stored.data.clone(),
                                version: stored.version.saturating_add(1),
                            },
                        ));
                    }
                    cs.gas_used = ptb_native_gas(objects.len(), transferred_bytes);
                    (cs, Vec::new(), Vec::new(), Vec::new())
                }
                kanari_types::transaction::PtbCommand::SplitCoins {
                    coin,
                    amounts,
                    object_inputs,
                } => {
                    let mut declared_inputs = object_inputs.clone();
                    refresh_declared_inputs(&working_arc, &mut declared_inputs);
                    validate_native_declared_inputs(&working_arc, &declared_inputs, sender_addr)?;
                    enforce_native_input_policy(
                        runtime,
                        &working_arc,
                        sender_addr,
                        &declared_inputs,
                    )?;
                    ensure!(!amounts.is_empty(), "PTB SplitCoins requires at least one amount");
                    let coin_id = resolve_ptb_object_id(
                        coin,
                        index,
                        &created_ids_per_command,
                        &returns_per_command,
                        &working_arc,
                        &declared_inputs,
                        &tx_input_union,
                        gas_coin_id.as_deref(),
                        sender_addr,
                        &returns_elements_per_command,
                    )?;
                    ensure!(
                        !consumed_objects.contains(&coin_id),
                        "PTB object {coin_id} was already consumed by an earlier command"
                    );
                    let stored = ptb_load_object(&working_arc, &coin_id)?;
                    ensure!(
                        !matches!(
                            stored.owner_kind,
                            kanari_types::transaction::ObjectOwnerKind::Shared { .. }
                        ),
                        "PTB SplitCoins cannot consume shared coin object {coin_id}"
                    );
                    ensure!(
                        kanari_types::coin::CoinModule::is_coin_object_type(&stored.type_name),
                        "PTB SplitCoins target is not a Coin object"
                    );
                    ensure!(
                        stored.data.len() >= 40,
                        "PTB SplitCoins coin object has unexpected layout"
                    );
                    let balance = kanari_types::coin::CoinModule::read_balance(&stored.data)
                        .context("PTB SplitCoins cannot read coin balance")?;
                    let mut amount_values = Vec::with_capacity(amounts.len());
                    for amount_arg in amounts {
                        amount_values.push(resolve_ptb_u64(
                            amount_arg,
                            index,
                            &created_ids_per_command,
                            &returns_per_command,
                            &working_arc,
                            &tx_input_union,
                            gas_coin_id.as_deref(),
                            &returns_elements_per_command,
                        )?);
                    }
                    let total = amount_values
                        .iter()
                        .try_fold(0u64, |acc, value| acc.checked_add(*value))
                        .context("PTB SplitCoins amount overflow")?;
                    ensure!(total <= balance, "PTB SplitCoins amounts exceed coin balance");
                    let mut cs = ChangeSet::new();
                    cs.input_objects = declared_inputs.clone();
                    ptb_record_previous_ref(&mut cs, &coin_id, &stored);
                    let mut source_data = stored.data.clone();
                    source_data[32..40].copy_from_slice(&(balance - total).to_le_bytes());
                    cs.created_objects.push((
                        coin_id.clone(),
                        crate::changeset::CreatedObject {
                            owner: stored.owner,
                            owner_kind: stored.owner_kind.clone(),
                            uid: stored.uid.clone(),
                            id: stored.id.clone(),
                            type_name: stored.type_name.clone(),
                            data: source_data,
                            version: stored.version.saturating_add(1),
                        },
                    ));
                    let mut new_ids = Vec::with_capacity(amount_values.len());
                    let mut elements: Vec<Vec<u8>> = Vec::with_capacity(amount_values.len());
                    let mut next_id_counter = command_ids_base;
                    for amount in &amount_values {
                        let addr = ptb_fresh_object_address(tx_hash, next_id_counter)
                            .context("PTB SplitCoins cannot derive fresh object id")?;
                        next_id_counter = next_id_counter.saturating_add(1);
                        // Canonical padded spelling: `to_hex_literal`
                        // strips leading zero nibbles, which would miss
                        // the created-id gate on the next command for
                        // ids whose first hex digit is zero.
                        let new_id = kanari_types::object::object_id_for_address(&addr);
                        let mut data = stored.data.clone();
                        data[..32].copy_from_slice(addr.as_ref());
                        data[32..40].copy_from_slice(&amount.to_le_bytes());
                        elements.push(data.clone());
                        new_ids.push(new_id.clone());
                        cs.created_objects.push((
                            new_id,
                            crate::changeset::CreatedObject {
                                owner: stored.owner,
                                owner_kind: stored.owner_kind.clone(),
                                uid: Some(kanari_types::object::UIDRecord::new(addr)),
                                id: None,
                                type_name: stored.type_name.clone(),
                                data,
                                version: kanari_types::object::INITIAL_OBJECT_VERSION,
                            },
                        ));
                    }
                    let mut vector_bcs = Vec::new();
                    kanari_types::bcs_codec::write_uleb128(&mut vector_bcs, elements.len() as u64);
                    for element in &elements {
                        vector_bcs.extend_from_slice(element);
                    }
                    // The source coin is rewritten and one new coin is written
                    // per amount, so the bytes handled scale with both.
                    cs.gas_used = ptb_native_gas(
                        amounts.len(),
                        stored.data.len().saturating_mul(amounts.len() + 1),
                    );
                    (cs, new_ids, vec![vector_bcs], vec![elements])
                }
                kanari_types::transaction::PtbCommand::MergeCoins {
                    destination,
                    sources,
                    object_inputs,
                } => {
                    let mut declared_inputs = object_inputs.clone();
                    refresh_declared_inputs(&working_arc, &mut declared_inputs);
                    validate_native_declared_inputs(&working_arc, &declared_inputs, sender_addr)?;
                    enforce_native_input_policy(
                        runtime,
                        &working_arc,
                        sender_addr,
                        &declared_inputs,
                    )?;
                    ensure!(
                        !sources.is_empty(),
                        "PTB MergeCoins requires at least one source coin"
                    );
                    let destination_id = resolve_ptb_object_id(
                        destination,
                        index,
                        &created_ids_per_command,
                        &returns_per_command,
                        &working_arc,
                        &declared_inputs,
                        &tx_input_union,
                        gas_coin_id.as_deref(),
                        sender_addr,
                        &returns_elements_per_command,
                    )?;
                    ensure!(
                        !consumed_objects.contains(&destination_id),
                        "PTB object {destination_id} was already consumed by an earlier command"
                    );
                    let stored = ptb_load_object(&working_arc, &destination_id)?;
                    ensure!(
                        !matches!(
                            stored.owner_kind,
                            kanari_types::transaction::ObjectOwnerKind::Shared { .. }
                        ),
                        "PTB MergeCoins cannot consume shared coin object {destination_id}"
                    );
                    ensure!(
                        kanari_types::coin::CoinModule::is_coin_object_type(&stored.type_name),
                        "PTB MergeCoins destination is not a Coin object"
                    );
                    ensure!(
                        stored.data.len() >= 40,
                        "PTB MergeCoins coin object has unexpected layout"
                    );
                    let destination_token =
                        kanari_types::coin::CoinModule::token_type_of_coin_object(
                            &stored.type_name,
                        )
                        .context("PTB MergeCoins destination is not a Coin object")?;
                    let destination_token =
                        kanari_types::coin::CoinModule::normalize_token_type(&destination_token);
                    let mut balance = kanari_types::coin::CoinModule::read_balance(&stored.data)
                        .context("PTB MergeCoins cannot read destination balance")?;
                    let mut cs = ChangeSet::new();
                    cs.input_objects = declared_inputs.clone();
                    ptb_record_previous_ref(&mut cs, &destination_id, &stored);
                    let mut seen_source_ids: std::collections::HashSet<String> =
                        std::collections::HashSet::new();
                    let mut merged_bytes = stored.data.len();
                    for source_arg in sources {
                        let source_id = resolve_ptb_object_id(
                            source_arg,
                            index,
                            &created_ids_per_command,
                            &returns_per_command,
                            &working_arc,
                            &declared_inputs,
                            &tx_input_union,
                            gas_coin_id.as_deref(),
                            sender_addr,
                            &returns_elements_per_command,
                        )?;
                        ensure!(
                            source_id != destination_id,
                            "PTB MergeCoins source equals destination"
                        );
                        ensure!(
                            !consumed_objects.contains(&source_id),
                            "PTB object {source_id} was already consumed by an earlier command"
                        );
                        ensure!(
                            seen_source_ids.insert(source_id.clone()),
                            "PTB MergeCoins duplicate source coin {source_id}"
                        );
                        consumed_objects.insert(source_id.clone());
                        let source = ptb_load_object(&working_arc, &source_id)?;
                        ensure!(
                            !matches!(
                                source.owner_kind,
                                kanari_types::transaction::ObjectOwnerKind::Shared { .. }
                            ),
                            "PTB MergeCoins cannot consume shared coin object {source_id}"
                        );
                        ensure!(
                            kanari_types::coin::CoinModule::is_coin_object_type(&source.type_name),
                            "PTB MergeCoins source is not a Coin object"
                        );
                        let source_token =
                            kanari_types::coin::CoinModule::token_type_of_coin_object(
                                &source.type_name,
                            )
                            .context("PTB MergeCoins source is not a Coin object")?;
                        ensure!(
                            kanari_types::coin::CoinModule::normalize_token_type(&source_token)
                                == destination_token,
                            "PTB MergeCoins source token type mismatch"
                        );
                        let source_balance =
                            kanari_types::coin::CoinModule::read_balance(&source.data)
                                .context("PTB MergeCoins cannot read source balance")?;
                        balance = balance
                            .checked_add(source_balance)
                            .context("PTB MergeCoins balance overflow")?;
                        merged_bytes = merged_bytes.saturating_add(source.data.len());
                        ptb_record_previous_ref(&mut cs, &source_id, &source);
                        cs.deleted_objects.push(source_id);
                    }
                    let mut destination_data = stored.data.clone();
                    destination_data[32..40].copy_from_slice(&balance.to_le_bytes());
                    cs.created_objects.push((
                        destination_id,
                        crate::changeset::CreatedObject {
                            owner: stored.owner,
                            owner_kind: stored.owner_kind.clone(),
                            uid: stored.uid.clone(),
                            id: stored.id.clone(),
                            type_name: stored.type_name.clone(),
                            data: destination_data,
                            version: stored.version.saturating_add(1),
                        },
                    ));
                    cs.gas_used = ptb_native_gas(sources.len(), merged_bytes);
                    (cs, Vec::new(), Vec::new(), Vec::new())
                }
                kanari_types::transaction::PtbCommand::MakeMoveVec { elements, object_inputs } => {
                    let mut resolved_elements = Vec::with_capacity(elements.len());
                    for element_arg in elements {
                        let resolved = resolve_ptb_value(
                            element_arg,
                            index,
                            &created_ids_per_command,
                            &returns_per_command,
                            &working_arc,
                            &tx_input_union,
                            gas_coin_id.as_deref(),
                            &returns_elements_per_command,
                        )?;
                        if let Some(object_id) = &resolved.object_id {
                            ensure!(
                                !consumed_objects.contains(object_id),
                                "PTB object {object_id} was already consumed by an earlier command"
                            );
                            // Elements are moved into the vector by value.
                            consumed_objects.insert(object_id.clone());
                        }
                        resolved_elements.push(resolved.bytes);
                    }
                    let mut vector_bcs = Vec::new();
                    kanari_types::bcs_codec::write_uleb128(
                        &mut vector_bcs,
                        resolved_elements.len() as u64,
                    );
                    for element in &resolved_elements {
                        vector_bcs.extend_from_slice(element);
                    }
                    let mut cs = ChangeSet::new();
                    cs.input_objects = object_inputs.clone();
                    cs.gas_used = 100u64
                        .saturating_add(50u64.saturating_mul(elements.len() as u64))
                        .saturating_add(vector_bcs.len() as u64);
                    (cs, Vec::new(), vec![vector_bcs], vec![resolved_elements])
                }
                kanari_types::transaction::PtbCommand::Publish {
                    modules, dependencies, ..
                } => {
                    ptb_validate_publish_dependencies(&working_arc, dependencies)?;
                    let synthetic = Transaction::PublishPackage {
                        sender: tx.sender().to_string(),
                        modules: modules.clone(),
                        gas_payment: refreshed_gas_payment,
                        gas_limit: remaining_gas_limit,
                        gas_price: tx.gas_price(),
                    };
                    execute_ptb_synthetic(
                        epoch,
                        dao,
                        tx,
                        &synthetic,
                        tx_hash,
                        runtime,
                        &working_arc,
                        timestamp,
                        // Module writes go to the working overlay; later
                        // commands resolve them from there. Persisting here
                        // would break PTB atomicity.
                        false,
                        command_ids_base,
                        index,
                    )?
                }
                kanari_types::transaction::PtbCommand::Upgrade {
                    modules, dependencies, ..
                } => {
                    ptb_validate_publish_dependencies(&working_arc, dependencies)?;
                    let synthetic = Transaction::UpgradePackage {
                        sender: tx.sender().to_string(),
                        modules: modules.clone(),
                        gas_payment: refreshed_gas_payment,
                        gas_limit: remaining_gas_limit,
                        gas_price: tx.gas_price(),
                    };
                    execute_ptb_synthetic(
                        epoch,
                        dao,
                        tx,
                        &synthetic,
                        tx_hash,
                        runtime,
                        &working_arc,
                        timestamp,
                        // See the Publish arm: no mid-PTB persistence.
                        false,
                        command_ids_base,
                        index,
                    )?
                }
            };
        ensure!(
            command_cs.gas_used <= remaining_gas_limit,
            "Programmable transaction out of gas at command {index}"
        );
        // Objects consumed by value in this command become unusable for the
        // rest of the block (Sui argument linearity).
        for id in &command_cs.consumed_objects {
            consumed_objects.insert(
                kanari_types::object::canonical_object_id(id).unwrap_or_else(|| id.clone()),
            );
        }
        remaining_gas_limit = remaining_gas_limit.saturating_sub(command_cs.gas_used);
        // Every arm must record canonical spellings so the created-id
        // gate compares like with like regardless of how an arm
        // formatted the id.
        let new_object_ids = new_object_ids
            .into_iter()
            .map(|id| {
                kanari_types::object::canonical_object_id(&id)
                    .with_context(|| format!("PTB created object id {id} is not a valid address"))
            })
            .collect::<anyhow::Result<Vec<_>>>()?;
        created_ids_per_command.push(new_object_ids);
        returns_per_command.push(command_returns);
        returns_elements_per_command.push(command_return_elements);
        {
            // Working apply sees pure object effects only (gas_used = 0);
            // the merged changeset keeps the summed gas_used and is
            // settled once on the real state by the caller.
            let mut working_cs = command_cs.clone();
            working_cs.gas_used = 0;
            working_cs.return_values.clear();
            working_cs.return_value_elements.clear();
            let mut working = working_arc.write().unwrap_or_else(|poisoned| poisoned.into_inner());
            // Speculative working state: the final merged changeset is
            // supply-validated once against real state. Running the full
            // object-derived supply scan here would be O(state) per command
            // (up to 256 commands) for a result that is discarded.
            working.apply_changeset_without_supply_validation(&working_cs).map_err(|e| {
                anyhow::anyhow!("Programmable command {index} changeset failed to apply: {e:#}")
            })?;
        }
        command_cs.return_values.clear();
        command_cs.return_value_elements.clear();
        merged.merge(command_cs);
    }

    // A dynamic field added by an earlier command whose parent is deleted
    // later in the block cannot be applied (apply deletes first, then rejects
    // the orphan add). The working apply already cascaded it, so drop it here.
    let deleted_canonical: std::collections::BTreeSet<String> = merged
        .deleted_objects
        .iter()
        .filter_map(|id| kanari_types::object::canonical_object_id(id))
        .collect();
    let mut orphaned_field = false;
    merged.added_dynamic_fields.retain(|field| {
        let keep = kanari_types::object::canonical_object_id(&field.parent_id)
            .is_none_or(|parent| !deleted_canonical.contains(&parent));
        orphaned_field |= !keep;
        keep
    });
    // Silently dropping the field left its child/value effects in the merged
    // changeset, which then failed at final apply and halted the checkpoint.
    anyhow::ensure!(
        !orphaned_field,
        "Programmable transaction added a dynamic field to an object it later deleted"
    );

    // Compact cross-command object churn before the caller applies the
    // merged changeset once: keep only the last write per object and
    // drop writes for objects deleted by a later command (apply phases
    // process deletions before creations, so a created-then-deleted
    // object would otherwise resurrect and break supply accounting).
    // Ids created inside this PTB and later deleted are a net no-op: they
    // never existed at block start, so keeping the deletion would make
    // effect re-annotation fail against committed state.
    let created_in_block: std::collections::HashSet<String> =
        created_ids_per_command.iter().flatten().cloned().collect();
    let mut kept_deletions = Vec::with_capacity(merged.deleted_objects.len());
    for id in &merged.deleted_objects {
        let canonical = kanari_types::object::canonical_object_id(id)
            .with_context(|| format!("PTB deleted object id {id} is not a valid address"))?;
        if !created_in_block.contains(&canonical) {
            kept_deletions.push(id.clone());
        }
    }
    merged.deleted_objects = kept_deletions;
    let mut deleted_ids: std::collections::HashSet<String> = std::collections::HashSet::new();
    for id in &merged.deleted_objects {
        let canonical = kanari_types::object::canonical_object_id(id)
            .with_context(|| format!("PTB deleted object id {id} is not a valid address"))?;
        deleted_ids.insert(canonical);
    }
    merged.deleted_objects.sort();
    merged.deleted_objects.dedup();
    let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut compacted: Vec<(String, crate::changeset::CreatedObject)> =
        Vec::with_capacity(merged.created_objects.len());
    for entry in merged.created_objects.into_iter().rev() {
        let canonical = kanari_types::object::canonical_object_id(&entry.0)
            .with_context(|| format!("PTB created object id {} is not a valid address", entry.0))?;
        if deleted_ids.contains(&canonical) || !seen.insert(canonical) {
            continue;
        }
        compacted.push(entry);
    }
    compacted.reverse();
    merged.created_objects = compacted;
    merged.return_values.clear();

    merged.gas_payment = tx.gas_payment();
    merged.gas_object_refs =
        tx.gas_payment().map(|payment| payment.payment_objects.clone()).unwrap_or_default();

    // Commands may have spent the gas coin (SplitCoins(GasCoin), ...). The
    // apply-side fee debit needs the coin's final balance to cover the fee;
    // reject here instead of producing a changeset that fails at apply.
    // `gas_fee_total()` is empty in the PTB path (synthetic fees are stripped
    // before merging), so bound by what the outer settlement will actually
    // charge: the PTB base operation plus the gas consumed by the commands.
    let base_units = kanari_types::gas::GasOperation::ExecuteFunction {
        complexity: u32::try_from(commands.len()).unwrap_or(u32::MAX),
    }
    .gas_units();
    let required_fee = base_units.saturating_add(merged.gas_used).saturating_mul(unit_price);
    if required_fee > 0
        && let Some(payment) = tx.gas_payment()
        && let Some(first) = payment.payment_objects.first()
    {
        let canonical_gas = kanari_types::object::canonical_object_id(&first.object_id)
            .with_context(|| {
                format!("PTB gas payment object id {} is not a valid address", first.object_id)
            })?;
        let working = working_arc.read().unwrap_or_else(|poisoned| poisoned.into_inner());
        let final_balance = merged
            .created_objects
            .iter()
            .rev()
            .find(|(id, _)| {
                kanari_types::object::canonical_object_id(id).as_deref()
                    == Some(canonical_gas.as_str())
            })
            .map(|(_, created)| {
                kanari_types::coin::CoinModule::read_balance(&created.data).unwrap_or(0)
            })
            .or_else(|| {
                working.get_object(&canonical_gas).ok().flatten().map(|stored| {
                    kanari_types::coin::CoinModule::read_balance(&stored.data).unwrap_or(0)
                })
            })
            .unwrap_or(0);
        ensure!(
            final_balance >= required_fee,
            "PTB commands left the gas coin {canonical_gas} with balance {final_balance}, \
             below the required fee {required_fee}"
        );
    }
    // Native commands bypass the VM entry output gate; enforce it once on the
    // final merged effects before anything is applied.
    runtime.enforce_output_policy_for_changeset(
        &merged,
        crate::overlay_view(ptb_snapshot_overlay(&working_arc)),
    )?;
    Ok(merged)
}
