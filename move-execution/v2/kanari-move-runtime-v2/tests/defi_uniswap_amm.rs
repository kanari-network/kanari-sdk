//! Uniswap-style constant-product AMM exercised end to end.
//!
//! Proves the v2 runtime supports DeFi workloads: LP share accounting,
//! exact-in swaps with slippage protection, full draining of coin inputs
//! through `&mut` bindings, by-value receipt consumption, event emission,
//! view queries, and abort safety — all observed from freshly constructed
//! runtime instances sharing one store.

use anyhow::{Context, Result};
use kanari_move_runtime_v2::changeset::ChangeSet;
use kanari_move_runtime_v2::move_runtime::MoveRuntime;
use kanari_move_runtime_v2::state::StateManager;
use kanari_move_runtime_v2::storage::persistent_store::PersistentStore;
use kanari_types::transaction::ObjectInput;
use move_core_types::account_address::AccountAddress;
use move_core_types::language_storage::{ModuleId, StructTag, TypeTag};
use serde_json::Value as JsonValue;
use serde_json::json;
use std::str::FromStr;
use std::sync::Arc;

#[path = "support/common.rs"]
mod common;
use common::object_arg;
use common::{
    Created, coin_balance, compile_test_package, create_test_package, find_created,
    find_created_by_id, object_input, owned_input,
};

const TESTER_ADDR: &str = "0x4c";
const MODULE_NAME: &str = "uniswap_amm";

const MOVE_SOURCE: &str = include_str!("move_packages/uniswap_like_amm/sources/uniswap_amm.move");

const USD_TYPE: &str = "0x4c::uniswap_amm::UNISWAP_AMM";
const KAN_TYPE: &str = "0x4c::kan_mock::KAN_MOCK";

/// Input-side fee kept by the pool (9970 bps = 0.30%), mirrored from Move.
const FEE_BPS: u128 = 9970;

const USD_INITIAL: u64 = 10_000_000;
const KAN_INITIAL: u64 = 20_000_000;
const SWAP_IN: u64 = 100_000;

#[test]
fn uniswap_like_amm_full_cycle() -> Result<()> {
    let package_dir = create_test_package("UniswapLikeAmm", MODULE_NAME, MOVE_SOURCE, TESTER_ADDR)?;
    // The package declares the AMM plus the KANARI-side mock witness module:
    // every module must be published before its types can be referenced.
    let modules = compile_test_package(&package_dir)?;
    let module_id = modules
        .iter()
        .find(|(id, _)| id.name().as_str() == MODULE_NAME)
        .map(|(id, _)| id.clone())
        .context("compiled package must contain the amm module")?;
    let sender = *module_id.address();
    assert_eq!(sender, AccountAddress::from_hex_literal(TESTER_ADDR)?);

    let store = Arc::new(PersistentStore::open_in_memory()?);
    let mut nonce = Nonce::default();
    let mut state = kanari_move_runtime_v2::state::StateManager::new(store.clone());
    let writer =
        MoveRuntime::new_with_kanari_natives_and_store_with_embedded_frameworks(store.clone())?;

    for (_, module_bytes) in modules {
        let _ = writer
            .publish_module(module_bytes, sender, None, None)
            .context("publish uniswap-like amm package")?;
    }

    // Faucet both sides of the pool.
    let usd_coin = mint(&mut state, &writer, &module_id, USD_TYPE, USD_INITIAL, &mut nonce)?;
    let kan_coin = mint(&mut state, &writer, &module_id, KAN_TYPE, KAN_INITIAL, &mut nonce)?;

    // Empty pool.
    let create = entry(
        &mut state,
        &writer,
        &module_id,
        "create_pool",
        type_tags(&[USD_TYPE, KAN_TYPE])?,
        vec![],
        vec![],
        &mut nonce,
    )?;
    let pool = find_created(&create, |t| t.contains("::uniswap_amm::Pool"))?;
    let pool_id = pool.id.clone();

    // Seed liquidity: both faucet coins are drained to zero via writeback,
    // and an LP receipt appears.
    let add = entry(
        &mut state,
        &writer,
        &module_id,
        "add_liquidity",
        type_tags(&[USD_TYPE, KAN_TYPE])?,
        vec![object_arg(&pool_id)?, object_arg(&usd_coin.id)?, object_arg(&kan_coin.id)?],
        vec![owned_input(&pool, true), owned_input(&usd_coin, true), owned_input(&kan_coin, true)],
        &mut nonce,
    )?;
    let usd_drained =
        find_created(&add, |t| t.contains("coin::Coin") && t.contains("UNISWAP_AMM"))?;
    assert_eq!(coin_balance(&usd_drained.data), 0, "add_liquidity must drain the USD coin");
    let kan_drained = find_created(&add, |t| t.contains("coin::Coin") && t.contains("KAN_MOCK"))?;
    assert_eq!(coin_balance(&kan_drained.data), 0, "add_liquidity must drain the KAN coin");
    let receipt = find_created(&add, |t| t.contains("::uniswap_amm::Receipt"))?;
    assert_eq!(receipt.owner, sender, "LP receipt must be owned by the sender");
    let pool = find_created_by_id(&add, &pool_id)?;
    let initial_shares = initial_lp_shares();
    let add_data = find_event_data(&add, "::AddLiquidityEvent")?;
    assert_eq!(add_data.len(), 40, "AddLiquidityEvent is address + u64");
    assert_eq!(event_address(add_data), sender.to_vec());
    assert_eq!(
        event_u64(add_data, 32),
        initial_shares,
        "first deposit must mint sqrt(x * y) shares"
    );

    // A fresh runtime instance reads the persisted pool.
    let reader =
        MoveRuntime::new_with_kanari_natives_and_store_with_embedded_frameworks(store.clone())?;
    let reserves = reserves_view(&reader, &pool)?;
    assert_eq!(reserves, json!([USD_INITIAL, KAN_INITIAL]));
    let lp = lp_view(&reader, &pool)?;
    assert_eq!(lp, JsonValue::from(initial_shares));

    let expected_out = expected_swap_out(SWAP_IN, USD_INITIAL, KAN_INITIAL);
    let quoted = quote_view(&reader, &pool, SWAP_IN)?;
    assert_eq!(quoted, expected_out, "quote view must match the Rust-side formula");

    // Exact-in swap at the quoted rate.
    let swap_in_coin = mint(&mut state, &writer, &module_id, USD_TYPE, SWAP_IN, &mut nonce)?;
    let swap = entry(
        &mut state,
        &writer,
        &module_id,
        "swap_exact_x_for_y",
        type_tags(&[USD_TYPE, KAN_TYPE])?,
        vec![object_arg(&pool_id)?, object_arg(&swap_in_coin.id)?, bcs::to_bytes(&expected_out)?],
        vec![owned_input(&pool, true), owned_input(&swap_in_coin, true)],
        &mut nonce,
    )?;
    let swap_drained =
        find_created(&swap, |t| t.contains("coin::Coin") && t.contains("UNISWAP_AMM"))?;
    assert_eq!(coin_balance(&swap_drained.data), 0, "swap must drain the input coin");
    let out_coin = find_created(&swap, |t| t.contains("coin::Coin") && t.contains("KAN_MOCK"))?;
    assert_eq!(
        coin_balance(&out_coin.data),
        expected_out,
        "output coin must carry the quoted amount"
    );
    assert_eq!(out_coin.owner, sender, "output coin pays the sender");
    let swap_data = find_event_data(&swap, "::SwapEvent")?;
    assert_eq!(swap_data.len(), 48, "SwapEvent is address + 2 u64");
    assert_eq!(event_address(swap_data), sender.to_vec());
    assert_eq!(event_u64(swap_data, 32), SWAP_IN);
    assert_eq!(event_u64(swap_data, 40), expected_out, "SwapEvent must report the executed output");
    let pool = find_created_by_id(&swap, &pool_id)?;

    let usd_after = USD_INITIAL + SWAP_IN;
    let kan_after = KAN_INITIAL - expected_out;
    let k_before = USD_INITIAL as u128 * KAN_INITIAL as u128;
    let k_after = usd_after as u128 * kan_after as u128;
    assert!(k_after >= k_before, "collected fees must not shrink the x * k invariant");

    let reader2 =
        MoveRuntime::new_with_kanari_natives_and_store_with_embedded_frameworks(store.clone())?;
    assert_eq!(
        reserves_view(&reader2, &pool)?,
        json!([usd_after, kan_after]),
        "a fresh instance must observe the post-swap reserves"
    );

    // Slippage floor above the new quote aborts and leaves state untouched.
    let fail_coin = mint(&mut state, &writer, &module_id, USD_TYPE, SWAP_IN, &mut nonce)?;
    let too_much = expected_out + 1;
    let err = entry(
        &mut state,
        &writer,
        &module_id,
        "swap_exact_x_for_y",
        type_tags(&[USD_TYPE, KAN_TYPE])?,
        vec![object_arg(&pool_id)?, object_arg(&fail_coin.id)?, bcs::to_bytes(&too_much)?],
        vec![owned_input(&pool, true), owned_input(&fail_coin, true)],
        &mut nonce,
    )
    .expect_err("swap below min_out must abort");
    let err_debug = format!("{err:?}");
    assert!(
        err_debug.contains("exec error"),
        "slippage failure must surface as a VM abort, got: {err_debug}"
    );
    assert_eq!(
        reserves_view(&reader2, &pool)?,
        json!([usd_after, kan_after]),
        "an aborted swap must not mutate the pool"
    );

    // Withdraw everything: the receipt is consumed and both reserves return.
    let remove = entry(
        &mut state,
        &writer,
        &module_id,
        "remove_liquidity",
        type_tags(&[USD_TYPE, KAN_TYPE])?,
        vec![object_arg(&receipt.id)?, object_arg(&pool_id)?],
        vec![owned_input(&receipt, true), owned_input(&pool, true)],
        &mut nonce,
    )?;
    assert!(
        remove.deleted_objects.contains(&receipt.id),
        "remove_liquidity must consume the receipt"
    );
    let usd_back =
        find_created(&remove, |t| t.contains("coin::Coin") && t.contains("UNISWAP_AMM"))?;
    let kan_back = find_created(&remove, |t| t.contains("coin::Coin") && t.contains("KAN_MOCK"))?;
    let pool = find_created_by_id(&remove, &pool_id)?;
    assert_ne!(usd_back.id, kan_back.id, "distinct output coins");
    assert_eq!(
        coin_balance(&usd_back.data),
        usd_after,
        "the only LP withdraws the full USD reserve"
    );
    assert_eq!(
        coin_balance(&kan_back.data),
        kan_after,
        "the only LP withdraws the full KAN reserve"
    );
    let remove_data = find_event_data(&remove, "::RemoveLiquidityEvent")?;
    assert_eq!(remove_data.len(), 56, "RemoveLiquidityEvent is addr + 3 u64");
    assert_eq!(event_u64(remove_data, 32), initial_shares);
    assert_eq!(event_u64(remove_data, 40), usd_after);
    assert_eq!(event_u64(remove_data, 48), kan_after);

    // Final fresh instance observes the drained pool.
    let final_reader =
        MoveRuntime::new_with_kanari_natives_and_store_with_embedded_frameworks(store)?;
    assert_eq!(reserves_view(&final_reader, &pool)?, json!([0, 0]));
    assert_eq!(lp_view(&final_reader, &pool)?, JsonValue::from(0u64));

    Ok(())
}

// ---------------------------------------------------------------------------
// Runtime call helpers
// ---------------------------------------------------------------------------

/// Monotonic transaction nonce: object ids derive from `hash(tx_hash || n)`,
/// so every transaction that creates objects needs its own `tx_hash`.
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

/// Execute an entry function, self-persisting on success (`persist_runtime_state`).
fn entry(
    state: &mut StateManager,
    runtime: &MoveRuntime,
    module_id: &ModuleId,
    function: &str,
    type_args: Vec<TypeTag>,
    args: Vec<Vec<u8>>,
    object_inputs: Vec<ObjectInput>,
    nonce: &mut Nonce,
) -> Result<ChangeSet> {
    common::execute_entry_and_commit(
        state,
        runtime,
        module_id,
        function,
        type_args,
        args,
        object_inputs,
        *module_id.address(),
        None,
        nonce.next_bytes(),
    )
}

thread_local! {
    /// Faucet object id created per token type. A one-time witness can be
    /// claimed only once (durable replay protection), so each token's
    /// faucet is created on first use and reused for later mints.
    static FAUCETS: std::cell::RefCell<std::collections::BTreeMap<String, String>> =
        const { std::cell::RefCell::new(std::collections::BTreeMap::new()) };
}

/// Mint `amount` of `token` from the test faucet and return the new coin id.
///
/// The faucet is production-shaped: `create_faucet` claims the witness and
/// stores the mint authority in an owned `Faucet<T>` object; `mint_test_coin`
/// mints from that supply handle. The faucet is created once per token type
/// (the witness claim is durable) and reused afterwards.
fn mint(
    state: &mut StateManager,
    runtime: &MoveRuntime,
    module_id: &ModuleId,
    token: &str,
    amount: u64,
    nonce: &mut Nonce,
) -> Result<Created> {
    let cached = FAUCETS.with(|faucets| faucets.borrow().get(token).cloned());
    let faucet_input = match cached {
        Some(faucet_id) => object_input(state, &faucet_id, true)?,
        None => {
            // The witness is a 1-byte pad struct (`UNISWAP_AMM { pad: u8 }`),
            // so its BCS encoding is a single zero byte.
            let faucet_create = entry(
                state,
                runtime,
                module_id,
                "create_faucet",
                type_tags(&[token])?,
                vec![vec![0u8]],
                vec![],
                nonce,
            )
            .with_context(|| format!("create_faucet ({token})"))?;
            let faucet =
                find_created(&faucet_create, |t| t.contains("::Faucet") && t.contains(token))?;
            assert_eq!(faucet.owner, *module_id.address(), "faucet must be owned by the sender");
            FAUCETS
                .with(|faucets| faucets.borrow_mut().insert(token.to_string(), faucet.id.clone()));
            owned_input(&faucet, true)
        }
    };
    let faucet_id = faucet_input.object_ref.object_id.clone();

    let changes = entry(
        state,
        runtime,
        module_id,
        "mint_test_coin",
        type_tags(&[token])?,
        vec![object_arg(&faucet_id)?, bcs::to_bytes(&amount)?],
        vec![faucet_input],
        nonce,
    )?;
    let coin = find_created(&changes, |t| t.contains("coin::Coin") && t.contains(token))?;
    assert_eq!(coin_balance(&coin.data), amount, "faucet must mint the requested amount");
    assert_eq!(coin.owner, *module_id.address(), "faucet must pay the sender");
    Ok(coin)
}

fn reserves_view(runtime: &MoveRuntime, pool: &Created) -> Result<JsonValue> {
    view(
        runtime,
        "get_reserves",
        &[USD_TYPE, KAN_TYPE],
        &[object_arg(&pool.id)?],
        &[immutable_pool_input(pool)?],
    )
}

fn lp_view(runtime: &MoveRuntime, pool: &Created) -> Result<JsonValue> {
    view(
        runtime,
        "lp_total",
        &[USD_TYPE, KAN_TYPE],
        &[object_arg(&pool.id)?],
        &[immutable_pool_input(pool)?],
    )
}

fn quote_view(runtime: &MoveRuntime, pool: &Created, amount_in: u64) -> Result<u64> {
    let value = view(
        runtime,
        "quote_swap",
        &[USD_TYPE, KAN_TYPE],
        &[object_arg(&pool.id)?, bcs::to_bytes(&amount_in)?],
        &[immutable_pool_input(pool)?],
    )?;
    value.as_u64().context("quote_swap must return a number")
}

fn view(
    runtime: &MoveRuntime,
    function: &str,
    type_args: &[&str],
    args: &[Vec<u8>],
    object_inputs: &[ObjectInput],
) -> Result<JsonValue> {
    let type_args: Vec<String> = type_args.iter().map(|t| (*t).to_string()).collect();
    runtime.execute_view_function(
        TESTER_ADDR,
        MODULE_NAME,
        function,
        &type_args,
        args,
        object_inputs,
    )
}

// ---------------------------------------------------------------------------
// ChangeSet / argument helpers
// ---------------------------------------------------------------------------

fn find_event_data<'a>(cs: &'a ChangeSet, type_suffix: &str) -> Result<&'a [u8]> {
    cs.events
        .iter()
        .find(|event| event.type_tag.ends_with(type_suffix))
        .map(|event| event.event_data.as_slice())
        .with_context(|| format!("event {type_suffix} must be emitted"))
}

fn event_u64(data: &[u8], offset: usize) -> u64 {
    u64::from_le_bytes(data[offset..offset + 8].try_into().expect("u64 event field in range"))
}

fn event_address(data: &[u8]) -> Vec<u8> {
    data[..32].to_vec()
}

fn type_tags(tokens: &[&str]) -> Result<Vec<TypeTag>> {
    tokens
        .iter()
        .map(|token| Ok::<_, anyhow::Error>(TypeTag::Struct(Box::new(StructTag::from_str(token)?))))
        .collect()
}

fn immutable_pool_input(pool: &Created) -> Result<ObjectInput> {
    Ok(owned_input(pool, false))
}

// ---------------------------------------------------------------------------
// Expected-value math (mirrors the Move formulas exactly)
// ---------------------------------------------------------------------------

/// `floor(sqrt(USD_INITIAL * KAN_INITIAL))` via integer Newton iteration.
fn initial_lp_shares() -> u64 {
    let n = USD_INITIAL as u128 * KAN_INITIAL as u128;
    let mut x = n;
    let mut y = x.div_ceil(2);
    while y < x {
        x = y;
        y = (x + n / x) / 2;
    }
    x as u64
}

/// Mirror of `bps_mul_floor_u128` + `quote_amount_out`.
fn expected_swap_out(amount_in: u64, reserve_in: u64, reserve_out: u64) -> u64 {
    let fee_in = amount_in as u128 * FEE_BPS / 10_000;
    (fee_in * reserve_out as u128 / (reserve_in as u128 + fee_in)) as u64
}

// ---------------------------------------------------------------------------
// Package build helpers (same temp-dir flow as the dynamic-field harness)
// ---------------------------------------------------------------------------
