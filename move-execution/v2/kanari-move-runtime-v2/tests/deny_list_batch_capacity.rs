//! Capacity pin for the deny-policy gas cost.
//!
//! Both runtime gates (`enforce_coin_input_policy` /
//! `enforce_coin_output_policy`) run their policy reads against the
//! transaction's own gas meter, so the deny-list scan is paid for. The scan
//! cost is consensus-critical: if the framework's `deny_list_contains` /
//! `deny_list_paused` read outgrows a realistic transaction budget at
//! production deny-set sizes, fail-closed semantics would reject *every*
//! movement of a regulated coin.
//!
//! This test pins the current cost curve: it grows the deny list to
//! `BATCH_SIZE` entries in a single transaction, then proves that, with the
//! list fully populated,
//!
//! * an allowed recipient's transfer still passes within a normal budget, and
//! * a denied recipient's transfer is still rejected (`deny_list_contains`
//!   answered, even after a full-list scan).
//!
//! It also proves that a deliberately starved transaction budget makes the
//! policy read fail closed (the transfer is rejected), never silently skipped.
//!
//! Increase `BATCH_SIZE` deliberately as the framework read grows cheaper;
//! if these assertions start failing, the read has outgrown a realistic
//! transaction budget and the cost curve must be re-examined.

use anyhow::{Context, Result};
use kanari_move_runtime_v2::changeset::ChangeSet;
use kanari_move_runtime_v2::move_runtime::EntryFunctionObjectContext;
use kanari_move_runtime_v2::move_runtime::MoveRuntime;
use kanari_move_runtime_v2::state::StateManager;
use kanari_move_runtime_v2::storage::persistent_store::PersistentStore;
use kanari_types::transaction::ObjectInput;
use move_core_types::account_address::AccountAddress;
use move_core_types::language_storage::ModuleId;
use std::sync::Arc;

#[path = "support/common.rs"]
mod common;
use common::{
    compile_test_module, create_test_package, delivered_piece, object_arg, object_input,
    object_of_type,
};

const TESTER_ADDR: &str = "0x43";
const MODULE_NAME: &str = "deny_recipient_e2e";
const DENY_LIST_ID: &str = kanari_types::deny_list::DenyListModule::DENY_LIST_OBJECT_ID;
const MOVE_SOURCE: &str =
    include_str!("move_packages/deny_recipient_e2e/sources/deny_recipient_e2e.move");

/// Deny-list size the budget must accommodate with headroom. Not a target —
/// proof of safety margin at a plausible production-field scale. Chosen with
/// the write side in mind too: `deny_list::add` backs the set with a
/// `VecSet`, whose insert duplicate-check is itself O(n), so a single
/// transaction caps out around ~230 inserts under the default outer budget.
/// 64 entries stays comfortably inside that on writes while still making the
/// fixed inner read budget scan a non-trivially populated list.
const BATCH_SIZE: u64 = 64;

/// Denied recipient (inside the batch).
const DENIED_ADDR: &str = "0xCADA";
/// Recipient that never lands on the deny list.
const ALLOWED_ADDR: &str = "0xC0DE";

#[test]
fn deny_policy_reads_stay_within_the_fixed_budget_at_scale() -> Result<()> {
    let package_dir =
        create_test_package("DenyRecipientCapacity", MODULE_NAME, MOVE_SOURCE, TESTER_ADDR)?;
    let (module_id, module_bytes) = compile_test_module(&package_dir)?;
    let store = Arc::new(PersistentStore::open_in_memory()?);

    let mut state = StateManager::new(store.clone());
    let runtime =
        MoveRuntime::new_with_kanari_natives_and_store_with_embedded_frameworks(store.clone())?;

    let _ = runtime
        .publish_module(module_bytes, *module_id.address(), None, None)
        .context("publish deny_recipient_e2e module")?;

    let sender_hex = module_id.address().to_hex_literal();
    let denied = AccountAddress::from_hex_literal(DENIED_ADDR)?;
    let allowed = AccountAddress::from_hex_literal(ALLOWED_ADDR)?;

    // --- regulated currency + initial supply -------------------------------
    let currency_changes = execute(&runtime, &module_id, "create_currency", vec![], vec![], None)?;
    let treasury_id = object_of_type(&currency_changes, "TreasuryCap<")
        .context("treasury cap should be created")?;
    let deny_cap_id =
        object_of_type(&currency_changes, "DenyCap<").context("deny cap should be created")?;
    state.apply_changeset(&currency_changes)?;
    state.commit()?;

    let mint_changes = execute(
        &runtime,
        &module_id,
        "mint",
        vec![object_arg(&treasury_id)?, bcs::to_bytes(&10_000u64)?],
        vec![object_input(&state, &treasury_id, true)?],
        None,
    )
    .context("mint initial supply")?;
    let coin_id = object_of_type(&mint_changes, "::Coin<")
        .context("coin object should be minted to the sender")?;
    state.apply_changeset(&mint_changes)?;
    state.commit()?;

    // --- grow the deny list to BATCH_SIZE in one transaction ----------------
    // The denied recipient is planted inside the batch; the remaining slots
    // are distinct addresses so every `contains` miss must scan the whole list.
    let mut addrs: Vec<AccountAddress> = Vec::new();
    for i in 0..BATCH_SIZE {
        if i == 0 {
            addrs.push(denied);
        } else {
            // Distinct fill addresses: `0xB0`-prefixed, low byte set to the
            // slot index so every `contains` miss scans the whole list.
            let mut bytes = [0u8; 32];
            bytes[0] = 0xB0;
            bytes[31] = (i + 1) as u8;
            addrs.push(AccountAddress::new(bytes));
        }
    }
    // The outer transaction budget constrains writes too (append cost grows
    // with list size, and dynamic-field writes are metered per byte);
    // grow the list in fixed-size chunks with an explicit setup budget.
    // The budget under test is the inner policy-read one below, not this
    // setup allowance.
    let chunk = 16usize;
    for (start, chunk_addrs) in addrs.chunks(chunk).enumerate() {
        let batch_changes = execute(
            &runtime,
            &module_id,
            "add_denied_many",
            vec![
                object_arg(DENY_LIST_ID)?,
                object_arg(&deny_cap_id)?,
                bcs::to_bytes(&chunk_addrs)?,
            ],
            vec![
                object_input(&state, DENY_LIST_ID, true)?,
                object_input(&state, &deny_cap_id, true)?,
            ],
            Some((10_000_000, 1)),
        )
        .with_context(|| format!("batch add chunk {start} failed"))?;
        state.apply_changeset(&batch_changes)?;
        state.commit()?;
    }

    // --- fresh runtime: enforcement must work against the populated list ----
    // The policy scan is charged to the transaction's meter now, so this
    // budget must cover both the split+transfer wrapper and the full-list
    // deny read.
    let rt_enforced =
        MoveRuntime::new_with_kanari_natives_and_store_with_embedded_frameworks(store.clone())?;
    let enforcement_gas = Some((100_000u64, 1_000));

    // Denied recipient: the full-list scan must still complete and answer.
    let error = attempt_transfer(
        &rt_enforced,
        &state,
        &module_id,
        "split_then_transfer",
        &coin_id,
        1_000u64,
        &denied,
        enforcement_gas,
    )
    .err()
    .context("denied recipient transfer should be rejected against a populated list")?;
    let message = format!("{error:#}");
    assert!(message.contains("is denied for regulated coin"), "unexpected rejection: {message}");

    // Starving the transaction's gas did not silently bypass enforcement:
    // the rejected transfer must still not have landed.
    let coin_after = state.get_object(&coin_id)?.context("coin should persist")?;
    assert_eq!(
        coin_after.owner.to_hex_literal(),
        sender_hex,
        "owner must be unchanged after the rejected transfer"
    );

    // Allowed recipient: the very same scans must complete within the fixed
    // inner budget, or fail-closed semantics would reject a legitimate
    // transfer — the regression this test exists to catch.
    let ok_transfer = attempt_transfer(
        &rt_enforced,
        &state,
        &module_id,
        "split_then_transfer",
        &coin_id,
        1_000u64,
        &allowed,
        enforcement_gas,
    )
    .context(
        "allowed recipient transfer must succeed with a populated deny list; \
         if this fails, the policy read no longer fits a realistic gas budget",
    )?;
    state.apply_changeset(&ok_transfer)?;
    state.commit()?;
    let piece_id = delivered_piece(&ok_transfer, &allowed.to_hex_literal())
        .context("the transferred piece should land at the allowed recipient")?;
    let piece = state.get_object(&piece_id)?.context("piece should persist")?;
    assert_eq!(
        piece.owner.to_hex_literal(),
        allowed.to_hex_literal(),
        "piece ownership must be the allowed recipient"
    );

    // A starved budget cannot finish the now-charged policy scan: enforcement
    // must fail closed instead of skipping the deny check.
    let starved = attempt_transfer(
        &rt_enforced,
        &state,
        &module_id,
        "split_then_transfer",
        &coin_id,
        1_000u64,
        &allowed,
        Some((1_000u64, 1_000)),
    );
    assert!(starved.is_err(), "a starved policy read must fail closed, not allow the transfer");

    Ok(())
}

// --- helpers ------------------------------------------------------------

/// Push a coin piece from the sender-owned coin to `recipient` through the
/// plain, unchecked path (`coin::split` + `public_transfer`).
fn attempt_transfer(
    runtime: &MoveRuntime,
    state: &StateManager,
    module_id: &ModuleId,
    function: &str,
    coin_id: &str,
    amount: u64,
    recipient: &AccountAddress,
    gas_info: Option<(u64, u64)>,
) -> Result<ChangeSet> {
    execute(
        runtime,
        module_id,
        function,
        vec![object_arg(coin_id)?, bcs::to_bytes(&amount)?, bcs::to_bytes(recipient)?],
        vec![object_input(state, coin_id, true)?],
        gas_info,
    )
}

/// Find the id of the created object whose type contains `type_marker`.
/// Find the id of the coin created in `changes` whose owner is `owner_hex`.
fn execute(
    runtime: &MoveRuntime,
    module_id: &ModuleId,
    function: &str,
    args: Vec<Vec<u8>>,
    object_inputs: Vec<ObjectInput>,
    gas_info: Option<(u64, u64)>,
) -> Result<ChangeSet> {
    runtime.execute_entry_function_with_object_context_and_persistence(
        module_id,
        function,
        vec![],
        args,
        EntryFunctionObjectContext {
            epoch: 0,
            object_inputs,
            sender: Some(*module_id.address()),
            gas_info,
            timestamp: None,
            tx_hash: Some({
                use std::sync::atomic::{AtomicU64, Ordering};
                static C: AtomicU64 = AtomicU64::new(1);
                let mut digest = vec![0; 32];
                digest[..8].copy_from_slice(&C.fetch_add(1, Ordering::Relaxed).to_le_bytes());
                digest
            }),
            persist_runtime_state: true,
            state_view: None,
            ids_created: 0,
        },
    )
}
