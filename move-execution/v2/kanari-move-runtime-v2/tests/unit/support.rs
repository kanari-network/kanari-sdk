// Copyright (c) KanariNetwork, Inc.
// SPDX-License-Identifier: Apache-2.0

//! Shared helpers for kanari-move-runtime-v2 unit tests (standardized
//! test support). Every runtime test module must build its coin/object
//! fixtures and metered-runtime factories through this module instead of
//! keeping local copies.

use crate::changeset::CreatedObject;
use crate::move_runtime::MoveRuntime;
use crate::state::StateManager;
use crate::storage::object_storage::StoredObject;
use anyhow::Result;
use kanari_types::address::Address as KanariAddress;
use kanari_types::coin::CoinModule;
use kanari_types::gas_coin::GAS_COIN;
use kanari_types::transaction::{ObjectInput, ObjectOwnerKind, ObjectRef};
use move_core_types::account_address::AccountAddress;
use std::path::{Path, PathBuf};

/// BCS payload of a `Coin<T>`: 32-byte object id followed by u64 balance.
pub(crate) fn coin_data(object_id: &str, balance: u64) -> Result<Vec<u8>> {
    let mut data = AccountAddress::from_hex_literal(object_id)?.to_vec();
    data.extend_from_slice(&balance.to_le_bytes());
    Ok(data)
}

/// Balance decoded from coin data; short data decodes as zero.
pub(crate) fn coin_balance(data: &[u8]) -> u64 {
    if data.len() < 40 {
        return 0;
    }
    let mut bytes = [0u8; 8];
    bytes.copy_from_slice(&data[32..40]);
    u64::from_le_bytes(bytes)
}

/// Payload of a `Coin<T>` object: a 32-byte UID followed by a u64 amount.
pub(crate) fn coin_object_data(uid: [u8; 32], amount: u64) -> Vec<u8> {
    let mut data = Vec::with_capacity(32 + 8);
    data.extend_from_slice(&uid);
    data.extend_from_slice(&amount.to_le_bytes());
    data
}

/// Same as [`coin_object_data`] but stamping only the first UID byte, which
/// some tests rely on to keep otherwise-identical ids distinct.
pub(crate) fn coin_object_data_with_leading_byte(byte: u8, amount: u64) -> Vec<u8> {
    let mut uid = [0u8; 32];
    uid[0] = byte;
    coin_object_data(uid, amount)
}

pub(crate) fn coin_object_input(object_id: &str, owner: AccountAddress) -> ObjectInput {
    ObjectInput {
        object_ref: ObjectRef::new(object_id.to_string(), 1, "0xdigest".to_string()),
        owner: Some(ObjectOwnerKind::address_owner(&owner)),
        mutable: true,
    }
}

pub(crate) fn store_coin(
    runtime: &MoveRuntime,
    object_id: &str,
    balance: u64,
    owner: AccountAddress,
) -> Result<()> {
    runtime.object_storage.store_object(StoredObject {
        id: object_id.to_string(),
        owner,
        owner_kind: ObjectOwnerKind::address_owner(&owner),
        type_name: format!("0x2::coin::Coin<{GAS_COIN}>"),
        data: coin_data(object_id, balance)?,
        version: 1,
    })?;
    Ok(())
}

pub(crate) fn test_addr(byte: u8) -> AccountAddress {
    AccountAddress::from_hex_literal(&format!("0x{byte:0>64x}")).unwrap()
}

pub(crate) fn test_object_id(byte: u8) -> String {
    format!("0x{byte:0>64x}")
}

pub(crate) fn stored_coin(
    object_id: &str,
    owner: AccountAddress,
    balance: u64,
    version: u64,
) -> StoredObject {
    StoredObject {
        id: object_id.to_string(),
        owner,
        owner_kind: ObjectOwnerKind::AddressOwner(owner.to_hex_literal()),
        type_name: CoinModule::coin_type(GAS_COIN),
        data: coin_data(object_id, balance).unwrap(),
        version,
    }
}

pub(crate) fn created_coin(
    object_id: &str,
    owner: AccountAddress,
    balance: u64,
    version: u64,
) -> CreatedObject {
    CreatedObject {
        owner,
        owner_kind: ObjectOwnerKind::AddressOwner(owner.to_hex_literal()),
        uid: None,
        id: None,
        type_name: CoinModule::coin_type(GAS_COIN),
        data: coin_data(object_id, balance).unwrap(),
        version,
    }
}

pub(crate) fn set_native_supply_for_test(
    state: &mut StateManager,
    total_supply: u64,
) -> Result<()> {
    state.save_native_total_supply(total_supply)
}

pub(crate) fn assert_out_of_gas(err: anyhow::Error) {
    let message = format!("{err:?}");
    assert!(message.contains("OUT_OF_GAS"), "expected out-of-gas error, got: {message}");
}

/// Resolve a committed Move package fixture. Tests compile the fixture in
/// place; they no longer copy source into a temp dir or synthesize `Move.toml`.
pub(crate) fn test_move_package_dir(package_name: &str) -> Result<PathBuf> {
    Ok(Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/move_packages").join(package_name))
}

pub(crate) fn new_runtime_with_metered_sha2_native() -> Result<MoveRuntime> {
    let mut std_gas = move_stdlib_natives::GasParameters::zeros();
    std_gas.hash.sha2_256.base = 10.into();
    std_gas.hash.sha2_256.per_byte = 1.into();
    std_gas.hash.sha2_256.legacy_min_input_len = 0.into();

    let natives = vec![
        move_stdlib_natives::all_natives(KanariAddress::std_account_address(), std_gas),
        kanari_system_natives::all_natives(
            KanariAddress::kanari_system_account_address(),
            kanari_system_natives::GasParameters::zeros(),
        ),
    ];

    MoveRuntime::new_with_natives_in_memory(natives)
}

pub(crate) fn new_runtime_with_metered_event_native() -> Result<MoveRuntime> {
    let mut system_gas = kanari_system_natives::GasParameters::zeros();
    system_gas.event.base = 8.into();
    system_gas.event.per_byte = 1.into();

    let natives = vec![
        move_stdlib_natives::all_natives(
            KanariAddress::std_account_address(),
            move_stdlib_natives::GasParameters::zeros(),
        ),
        kanari_system_natives::all_natives(
            KanariAddress::kanari_system_account_address(),
            system_gas,
        ),
    ];

    MoveRuntime::new_with_natives_in_memory(natives)
}

pub(crate) fn new_runtime_with_metered_transfer_native() -> Result<MoveRuntime> {
    let mut system_gas = kanari_system_natives::GasParameters::zeros();
    system_gas.transfer.transfer_with_uid.base = 8.into();
    system_gas.transfer.transfer_with_uid.per_byte = 1.into();

    let natives = vec![
        move_stdlib_natives::all_natives(
            KanariAddress::std_account_address(),
            move_stdlib_natives::GasParameters::zeros(),
        ),
        kanari_system_natives::all_natives(
            KanariAddress::kanari_system_account_address(),
            system_gas,
        ),
    ];

    MoveRuntime::new_with_natives_in_memory(natives)
}
