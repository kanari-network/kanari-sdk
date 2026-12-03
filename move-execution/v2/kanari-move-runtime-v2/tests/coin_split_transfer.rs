//! Regression: a partial coin split that sends the split part to a different
//! owner must leave the remainder on the original object and create a distinct
//! object for the recipient.
//!
//! Mirrors `kanari_system::pay::split_and_transfer`: the reported symptom is
//! that sending part of a coin "moves the whole coin" instead of separating the
//! two coin objects.

use anyhow::{Context, Result};
use kanari_move_runtime_v2::changeset::ChangeSet;
use kanari_move_runtime_v2::move_runtime::{EntryFunctionObjectContext, MoveRuntime};
use kanari_move_runtime_v2::storage::persistent_store::PersistentStore;
use kanari_types::transaction::{ObjectInput, ObjectOwnerKind, ObjectRef};
use move_core_types::account_address::AccountAddress;
use move_core_types::identifier::Identifier;
use move_core_types::language_storage::{ModuleId, StructTag, TypeTag};
use move_package::BuildConfig;
use std::fs;
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::sync::Arc;
use tempfile::tempdir;

#[path = "support/move_manifest.rs"]
mod move_manifest;

const TESTER_ADDR: &str = "0x4c";
const MODULE_NAME: &str = "coin_split_transfer";
const SYSTEM_PAY_ADDR: &str = "0x2";

const MINT_AMOUNT: u64 = 1_000;
const SEND_AMOUNT: u64 = 300;
const REMAINDER: u64 = MINT_AMOUNT - SEND_AMOUNT;

const MOVE_SOURCE: &str =
    include_str!("move_packages/coin_split_transfer/sources/coin_split_transfer.move");

#[test]
fn split_and_transfer_separates_objects() -> Result<()> {
    let package_dir = create_test_package()?;
    let (module_id, module_bytes) = compile_test_module(&package_dir)?;
    let sender = *module_id.address();
    assert_eq!(sender, AccountAddress::from_hex_literal(TESTER_ADDR)?);

    let recipient = AccountAddress::from_hex_literal("0xbeef")?;

    let store = Arc::new(PersistentStore::open_in_memory()?);
    let mut nonce = Nonce::default();
    let _state = kanari_move_runtime_v2::state::StateManager::new(store.clone());
    let runtime =
        MoveRuntime::new_with_kanari_natives_and_store_with_embedded_frameworks(store.clone())?;

    let _ = runtime
        .publish_module(module_bytes, sender, None, None)
        .context("publish coin_split_transfer module")?;

    // Bootstrap the production-shaped faucet, then faucet a single coin of
    // MINT_AMOUNT to the sender.
    let faucet_create =
        entry(&runtime, &module_id, "create_faucet", vec![], vec![], vec![], &mut nonce)?;
    let faucet = find_created(&faucet_create, |t| t.contains("::Faucet"))?;
    assert_eq!(faucet.owner, sender, "faucet must be owned by the sender");

    let mint = entry(
        &runtime,
        &module_id,
        "mint",
        vec![],
        vec![object_arg(&faucet.id)?, bcs::to_bytes(&MINT_AMOUNT)?],
        vec![owned_input(&faucet, true)],
        &mut nonce,
    )?;
    let minted = find_created(&mint, |t| t.contains("coin::Coin") && t.contains("MOCK"))?;
    assert_eq!(coin_balance(&minted.data), MINT_AMOUNT);
    assert_eq!(minted.owner, sender);
    let original_id = minted.id.clone();

    // Send part of the coin to a different owner.
    let send = entry(
        &runtime,
        &module_id,
        "split_and_transfer",
        vec![],
        vec![object_arg(&original_id)?, bcs::to_bytes(&SEND_AMOUNT)?, bcs::to_bytes(&recipient)?],
        vec![owned_input(&minted, true)],
        &mut nonce,
    )?;

    let coins: Vec<_> = send
        .created_objects
        .iter()
        .filter(|(_, c)| c.type_.contains("coin::Coin") && c.type_.contains("MOCK"))
        .map(|(id, c)| (id.clone(), c.owner, coin_balance(&c.data)))
        .collect();

    let remainder = coins
        .iter()
        .find(|(id, _, _)| *id == original_id)
        .with_context(|| format!("original coin {original_id} must still exist"))?;
    assert_eq!(
        remainder.2, REMAINDER,
        "the original coin must hold the remainder after a partial split"
    );
    assert_eq!(remainder.1, sender, "the remainder stays with the sender");

    let sent = coins
        .iter()
        .find(|(id, _, _)| *id != original_id)
        .context("a distinct coin object must be created for the recipient")?;
    assert_eq!(sent.2, SEND_AMOUNT, "the recipient coin must carry the split amount");
    assert_eq!(sent.1, recipient, "the split coin must be owned by the recipient");
    assert_ne!(sent.0, original_id, "the two coin objects must be distinct");

    let mut tx_hash = vec![0; 32];
    tx_hash[..8].copy_from_slice(&3u64.to_le_bytes());
    use blake2::{Blake2b, Digest, digest::consts::U32};
    let mut id_hasher = Blake2b::<U32>::new();
    id_hasher.update([0xf1]);
    id_hasher.update(&tx_hash);
    id_hasher.update(0u64.to_le_bytes());
    let expected_id = AccountAddress::from_bytes(&id_hasher.finalize())?;
    assert_eq!(
        sent.0,
        kanari_types::object::object_id_for_address(&expected_id),
        "fresh object id is derived from tx_hash and the transaction-local counter"
    );

    let updated_remainder = send
        .created_objects
        .iter()
        .find(|(id, _)| id == &original_id)
        .map(|(_, created)| created)
        .context("updated original coin must be in transaction effects")?;
    assert_eq!(updated_remainder.version, minted.version + 1);
    assert_ne!(updated_remainder.digest(&original_id), minted.digest);

    // A fresh runtime instance reads the persisted state: two distinct coins.
    let reader = MoveRuntime::new_with_kanari_natives_and_store_with_embedded_frameworks(store)?;
    let updated_remainder = find_created_by_id(&send, &original_id)?;
    let stored_remainder = view_coin_value(
        &reader,
        TESTER_ADDR,
        MODULE_NAME,
        &owned_input(&updated_remainder, false),
    )?;
    assert_eq!(stored_remainder, REMAINDER, "persisted original coin must hold the remainder");
    let sent_object = find_created_by_id(&send, &sent.0)?;
    let stored_sent =
        view_coin_value(&reader, TESTER_ADDR, MODULE_NAME, &owned_input(&sent_object, false))?;
    assert_eq!(stored_sent, SEND_AMOUNT, "persisted recipient coin must carry the split amount");

    Ok(())
}

#[test]
fn freeze_and_share_use_sui_object_owner_kinds() -> Result<()> {
    let package_dir = create_test_package()?;
    let (module_id, module_bytes) = compile_test_module(&package_dir)?;
    let sender = *module_id.address();
    let store = Arc::new(PersistentStore::open_in_memory()?);
    let mut nonce = Nonce::default();
    let runtime = MoveRuntime::new_with_kanari_natives_and_store_with_embedded_frameworks(store)?;

    let _ = runtime
        .publish_module(module_bytes, sender, None, None)
        .context("publish coin_split_transfer module")?;

    let treasury =
        entry(&runtime, &module_id, "create_treasury", vec![], vec![], vec![], &mut nonce)?;
    let metadata = treasury
        .created_objects
        .iter()
        .map(|(_, object)| object)
        .find(|object| object.type_.contains("CoinMetadata"))
        .context("frozen coin metadata object must be created")?;
    assert_eq!(metadata.owner_kind, ObjectOwnerKind::Immutable);

    let shared_changes =
        entry(&runtime, &module_id, "create_shared_fixture", vec![], vec![], vec![], &mut nonce)?;
    let shared = shared_changes
        .created_objects
        .iter()
        .map(|(_, object)| object)
        .find(|object| object.type_.contains("SharedFixture"))
        .context("shared fixture object must be created")?;
    assert!(matches!(
        &shared.owner_kind,
        ObjectOwnerKind::Shared { initial_shared_version } if *initial_shared_version == shared.version
    ));

    Ok(())
}

/// Same as above, but through the real production path:
/// `kanari_system::pay::split_and_transfer<T>` (generic, system address 0x2).
#[test]
fn system_pay_split_and_transfer_separates_objects() -> Result<()> {
    let package_dir = create_test_package()?;
    let (module_id, module_bytes) = compile_test_module(&package_dir)?;
    let sender = *module_id.address();
    let recipient = AccountAddress::from_hex_literal("0xbeef")?;

    let store = Arc::new(PersistentStore::open_in_memory()?);
    let mut nonce = Nonce::default();
    let _state = kanari_move_runtime_v2::state::StateManager::new(store.clone());
    let runtime =
        MoveRuntime::new_with_kanari_natives_and_store_with_embedded_frameworks(store.clone())?;

    let _ = runtime
        .publish_module(module_bytes, sender, None, None)
        .context("publish coin_split_transfer module")?;

    let faucet_create =
        entry(&runtime, &module_id, "create_faucet", vec![], vec![], vec![], &mut nonce)?;
    let faucet = find_created(&faucet_create, |t| t.contains("::Faucet"))?;

    let mint = entry(
        &runtime,
        &module_id,
        "mint",
        vec![],
        vec![object_arg(&faucet.id)?, bcs::to_bytes(&MINT_AMOUNT)?],
        vec![owned_input(&faucet, true)],
        &mut nonce,
    )?;
    let minted = find_created(&mint, |t| t.contains("coin::Coin") && t.contains("MOCK"))?;
    let original_id = minted.id.clone();

    let pay_module =
        ModuleId::new(AccountAddress::from_hex_literal(SYSTEM_PAY_ADDR)?, Identifier::new("pay")?);
    let send = entry_with_sender(
        &runtime,
        &pay_module,
        "split_and_transfer",
        vec![mock_type()?],
        vec![object_arg(&original_id)?, bcs::to_bytes(&SEND_AMOUNT)?, bcs::to_bytes(&recipient)?],
        vec![owned_input(&minted, true)],
        sender,
        &mut nonce,
    )?;

    assert_split_objects(&send, &original_id, sender, recipient)?;
    Ok(())
}

#[test]
fn joining_coins_persists_primary_and_deletes_other() -> Result<()> {
    let package_dir = create_test_package()?;
    let (module_id, module_bytes) = compile_test_module(&package_dir)?;
    let sender = *module_id.address();

    let store = Arc::new(PersistentStore::open_in_memory()?);
    let mut nonce = Nonce::default();
    let _state = kanari_move_runtime_v2::state::StateManager::new(store.clone());
    let runtime =
        MoveRuntime::new_with_kanari_natives_and_store_with_embedded_frameworks(store.clone())?;

    let _ = runtime
        .publish_module(module_bytes, sender, None, None)
        .context("publish coin_split_transfer module")?;

    let faucet_create =
        entry(&runtime, &module_id, "create_faucet", vec![], vec![], vec![], &mut nonce)?;
    let faucet = find_created(&faucet_create, |t| t.contains("::Faucet"))?;

    let mint_one = entry(
        &runtime,
        &module_id,
        "mint",
        vec![],
        vec![object_arg(&faucet.id)?, bcs::to_bytes(&MINT_AMOUNT)?],
        vec![owned_input(&faucet, true)],
        &mut nonce,
    )?;
    let primary = find_created(&mint_one, |t| t.contains("coin::Coin") && t.contains("MOCK"))?;

    let faucet = find_created_by_id(&mint_one, &faucet.id)?;
    let mint_two = entry(
        &runtime,
        &module_id,
        "mint",
        vec![],
        vec![object_arg(&faucet.id)?, bcs::to_bytes(&MINT_AMOUNT)?],
        vec![owned_input(&faucet, true)],
        &mut nonce,
    )?;
    let other = find_created(&mint_two, |t| t.contains("coin::Coin") && t.contains("MOCK"))?;

    let join = entry(
        &runtime,
        &module_id,
        "join",
        vec![],
        vec![],
        vec![owned_input(&primary, true), owned_input(&other, true)],
        &mut nonce,
    )?;
    assert!(join.deleted_objects.contains(&other.id), "the consumed coin must be deleted");
    assert!(
        join.created_objects.iter().any(|(id, _)| id == &primary.id),
        "the primary coin must be written back"
    );

    let reader = MoveRuntime::new_with_kanari_natives_and_store_with_embedded_frameworks(store)?;
    let primary = find_created_by_id(&join, &primary.id)?;
    let joined_balance =
        view_coin_value(&reader, TESTER_ADDR, MODULE_NAME, &owned_input(&primary, false))?;
    assert_eq!(joined_balance, MINT_AMOUNT * 2);

    Ok(())
}

#[test]
fn mint_and_burn_persist_treasury_supply_without_save_object() -> Result<()> {
    let package_dir = create_test_package()?;
    let (module_id, module_bytes) = compile_test_module(&package_dir)?;
    let sender = *module_id.address();

    let store = Arc::new(PersistentStore::open_in_memory()?);
    let mut nonce = Nonce::default();
    let _state = kanari_move_runtime_v2::state::StateManager::new(store.clone());
    let runtime =
        MoveRuntime::new_with_kanari_natives_and_store_with_embedded_frameworks(store.clone())?;

    let _ = runtime
        .publish_module(module_bytes, sender, None, None)
        .context("publish coin_split_transfer module")?;

    let create =
        entry(&runtime, &module_id, "create_treasury", vec![], vec![], vec![], &mut nonce)?;
    let cap = find_created(&create, |t| t.contains("coin::TreasuryCap") && t.contains("MOCK"))?;

    let mint = entry(
        &runtime,
        &module_id,
        "treasury_mint",
        vec![],
        vec![object_arg(&cap.id)?, bcs::to_bytes(&MINT_AMOUNT)?],
        vec![owned_input(&cap, true)],
        &mut nonce,
    )?;
    let minted = find_created(&mint, |t| t.contains("coin::Coin") && t.contains("MOCK"))?;
    let cap = find_created_by_id(&mint, &cap.id)?;
    assert_eq!(
        view_treasury_supply(&runtime, &cap)?,
        MINT_AMOUNT,
        "mint must update and persist the supplied treasury cap"
    );

    let burn = entry(
        &runtime,
        &module_id,
        "treasury_burn",
        vec![],
        vec![],
        vec![owned_input(&cap, true), owned_input(&minted, true)],
        &mut nonce,
    )?;
    assert!(burn.deleted_objects.contains(&minted.id), "the burned coin must be deleted");

    let reader = MoveRuntime::new_with_kanari_natives_and_store_with_embedded_frameworks(store)?;
    assert_eq!(
        view_treasury_supply(&reader, &find_created_by_id(&burn, &cap.id)?)?,
        0,
        "burn must update and persist the supplied treasury cap"
    );

    Ok(())
}

#[test]
fn join_vec_and_pay_persists_remainder_without_save_object() -> Result<()> {
    let package_dir = create_test_package()?;
    let (module_id, module_bytes) = compile_test_module(&package_dir)?;
    let sender = *module_id.address();
    let recipient = AccountAddress::from_hex_literal("0xbeef")?;

    let store = Arc::new(PersistentStore::open_in_memory()?);
    let mut nonce = Nonce::default();
    let _state = kanari_move_runtime_v2::state::StateManager::new(store.clone());
    let runtime =
        MoveRuntime::new_with_kanari_natives_and_store_with_embedded_frameworks(store.clone())?;

    let _ = runtime
        .publish_module(module_bytes, sender, None, None)
        .context("publish coin_split_transfer module")?;

    let faucet_create =
        entry(&runtime, &module_id, "create_faucet", vec![], vec![], vec![], &mut nonce)?;
    let mut faucet = find_created(&faucet_create, |t| t.contains("::Faucet"))?;
    let mut coins = Vec::new();
    for amount in [700u64, 500u64] {
        let mint = entry(
            &runtime,
            &module_id,
            "mint",
            vec![],
            vec![object_arg(&faucet.id)?, bcs::to_bytes(&amount)?],
            vec![owned_input(&faucet, true)],
            &mut nonce,
        )?;
        faucet = find_created_by_id(&mint, &faucet.id)?;
        coins.push(find_created(&mint, |t| t.contains("coin::Coin") && t.contains("MOCK"))?);
    }

    let mut raw_vector = vec![coins.len() as u8];
    for coin in &coins {
        raw_vector.extend_from_slice(&AccountAddress::from_hex_literal(&coin.id)?.to_vec());
        raw_vector.extend_from_slice(&coin_balance(&coin.data).to_le_bytes());
    }
    let pay_module =
        ModuleId::new(AccountAddress::from_hex_literal(SYSTEM_PAY_ADDR)?, Identifier::new("pay")?);
    let payment = entry_with_sender(
        &runtime,
        &pay_module,
        "join_vec_and_pay",
        vec![mock_type()?],
        vec![raw_vector, bcs::to_bytes(&SEND_AMOUNT)?, bcs::to_bytes(&recipient)?],
        coins.iter().map(|coin| owned_input(coin, true)).collect(),
        sender,
        &mut nonce,
    )?;
    let updated_coins: Vec<_> = payment
        .created_objects
        .iter()
        .filter(|(_, c)| c.type_.contains("coin::Coin") && c.type_.contains("MOCK"))
        .collect();
    let paid = updated_coins
        .iter()
        .find(|(_, c)| c.owner == recipient)
        .context("payment coin must be transferred to the recipient")?;
    let remainder = updated_coins
        .iter()
        .find(|(_, c)| c.owner == sender)
        .context("joined remainder must stay with the sender")?;
    assert_eq!(coin_balance(&paid.1.data), SEND_AMOUNT);
    assert_eq!(
        coin_balance(&remainder.1.data),
        700 + 500 - SEND_AMOUNT,
        "the primary coin must preserve its joined remainder"
    );

    let reader = MoveRuntime::new_with_kanari_natives_and_store_with_embedded_frameworks(store)?;
    let paid_object = find_created_by_id(&payment, &paid.0)?;
    let remainder_object = find_created_by_id(&payment, &remainder.0)?;
    assert_eq!(
        view_coin_value(&reader, TESTER_ADDR, MODULE_NAME, &owned_input(&paid_object, false))?,
        SEND_AMOUNT
    );
    assert_eq!(
        view_coin_value(&reader, TESTER_ADDR, MODULE_NAME, &owned_input(&remainder_object, false))?,
        700 + 500 - SEND_AMOUNT
    );

    Ok(())
}

fn assert_split_objects(
    cs: &ChangeSet,
    original_id: &str,
    sender: AccountAddress,
    recipient: AccountAddress,
) -> Result<()> {
    let coins: Vec<_> = cs
        .created_objects
        .iter()
        .filter(|(_, c)| c.type_.contains("coin::Coin") && c.type_.contains("MOCK"))
        .map(|(id, c)| (id.clone(), c.owner, coin_balance(&c.data)))
        .collect();

    let remainder = coins
        .iter()
        .find(|(id, _, _)| id == original_id)
        .with_context(|| format!("original coin {original_id} must still exist"))?;
    assert_eq!(
        remainder.2, REMAINDER,
        "the original coin must hold the remainder after a partial split"
    );
    assert_eq!(remainder.1, sender, "the remainder stays with the sender");

    let sent = coins
        .iter()
        .find(|(id, _, _)| id != original_id)
        .context("a distinct coin object must be created for the recipient")?;
    assert_eq!(sent.2, SEND_AMOUNT, "the recipient coin must carry the split amount");
    assert_eq!(sent.1, recipient, "the split coin must be owned by the recipient");
    assert_ne!(sent.0, original_id, "the two coin objects must be distinct");
    Ok(())
}

fn mock_type() -> Result<TypeTag> {
    Ok(TypeTag::Struct(Box::new(StructTag::from_str("0x4c::coin_split_transfer::MOCK")?)))
}

fn view_coin_value(
    runtime: &MoveRuntime,
    package_addr: &str,
    module: &str,
    object_input: &ObjectInput,
) -> Result<u64> {
    let value = runtime.execute_view_function(
        package_addr,
        module,
        "value_of",
        &[],
        &[],
        std::slice::from_ref(object_input),
    )?;
    value.as_u64().context("value_of must return a number")
}

fn view_treasury_supply(runtime: &MoveRuntime, treasury: &Created) -> Result<u64> {
    let module_id = ModuleId::new(
        AccountAddress::from_hex_literal(TESTER_ADDR)?,
        Identifier::new(MODULE_NAME)?,
    );
    let value = runtime.execute_view_function(
        TESTER_ADDR,
        module_id.name().as_str(),
        "treasury_supply",
        &[],
        &[],
        &[owned_input(treasury, false)],
    )?;
    value.as_u64().context("treasury_supply must return a number")
}

#[derive(Default)]
struct Nonce(u64);

impl Nonce {
    fn next_bytes(&mut self) -> Vec<u8> {
        self.0 += 1;
        let mut digest = vec![0; 32];
        digest[..8].copy_from_slice(&self.0.to_le_bytes());
        digest
    }
}

struct Created {
    id: String,
    owner: AccountAddress,
    data: Vec<u8>,
    version: u64,
    digest: String,
}

#[allow(clippy::too_many_arguments)]
fn entry(
    runtime: &MoveRuntime,
    module_id: &ModuleId,
    function: &str,
    type_args: Vec<TypeTag>,
    args: Vec<Vec<u8>>,
    object_inputs: Vec<ObjectInput>,
    nonce: &mut Nonce,
) -> Result<ChangeSet> {
    entry_with_sender(
        runtime,
        module_id,
        function,
        type_args,
        args,
        object_inputs,
        *module_id.address(),
        nonce,
    )
}

#[allow(clippy::too_many_arguments)]
fn entry_with_sender(
    runtime: &MoveRuntime,
    module_id: &ModuleId,
    function: &str,
    type_args: Vec<TypeTag>,
    args: Vec<Vec<u8>>,
    object_inputs: Vec<ObjectInput>,
    sender: AccountAddress,
    nonce: &mut Nonce,
) -> Result<ChangeSet> {
    runtime
        .execute_entry_function_with_object_context_and_persistence(
            module_id,
            function,
            type_args,
            args,
            EntryFunctionObjectContext {
                object_inputs,
                sender: Some(sender),
                gas_info: None,
                timestamp: None,
                tx_hash: Some(nonce.next_bytes()),
                persist_runtime_state: true,
                state_overlay: None,
            },
        )
        .with_context(|| format!("entry {function}"))
}

fn find_created(cs: &ChangeSet, pred: impl Fn(&str) -> bool) -> Result<Created> {
    cs.created_objects
        .iter()
        .find(|(_, created)| pred(&created.type_))
        .map(|(id, created)| Created {
            id: id.clone(),
            owner: created.owner,
            data: created.data.clone(),
            version: created.version,
            digest: created.digest(id),
        })
        .context("expected created object not found")
}

fn coin_balance(data: &[u8]) -> u64 {
    assert!(data.len() >= 40, "coin data too short: {}", data.len());
    u64::from_le_bytes(data[32..40].try_into().expect("u64 coin balance in range"))
}

fn object_arg(object_id: &str) -> Result<Vec<u8>> {
    let clean = object_id.strip_prefix("0x").unwrap_or(object_id);
    hex::decode(clean).context("decode object id argument")
}

fn find_created_by_id(cs: &ChangeSet, id: &str) -> Result<Created> {
    cs.created_objects
        .iter()
        .find(|(created_id, _)| created_id == id)
        .map(|(created_id, created)| Created {
            id: created_id.clone(),
            owner: created.owner,
            data: created.data.clone(),
            version: created.version,
            digest: created.digest(created_id),
        })
        .with_context(|| format!("expected object {id} in transaction effects"))
}

fn owned_input(object: &Created, mutable: bool) -> ObjectInput {
    ObjectInput {
        object_ref: ObjectRef::new(object.id.clone(), object.version, object.digest.clone()),
        owner: Some(ObjectOwnerKind::address_owner(&object.owner)),
        mutable,
    }
}

fn create_test_package() -> Result<PathBuf> {
    let dir = tempdir()?;
    let package_dir = dir.keep();
    fs::create_dir_all(package_dir.join("sources"))?;

    let dependency_path = move_manifest::kanari_system_package_path()?;
    let manifest = format!(
        "[package]\nname = \"CoinSplitTransfer\"\n\n[dependencies]\nKanariSystem = {{ local = \"{}\" }}\n\n[addresses]\ntester = \"{}\"\n",
        dependency_path, TESTER_ADDR,
    );
    fs::write(package_dir.join("Move.toml"), manifest)?;
    fs::write(package_dir.join("sources").join("coin_split_transfer.move"), MOVE_SOURCE)?;

    Ok(package_dir)
}

fn compile_test_module(package_dir: &Path) -> Result<(ModuleId, Vec<u8>)> {
    let package = BuildConfig::default().compile_package(package_dir, &mut Vec::new())?;
    let unit =
        package.root_modules().next().context("compiled package should contain a root module")?;
    let module = &unit.unit;
    let module_id = ModuleId::new(
        AccountAddress::new(module.address.into_bytes()),
        Identifier::new(module.name.to_string())?,
    );
    Ok((module_id, module.serialize(None)))
}
