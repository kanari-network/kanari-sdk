// Copyright (c) KanariNetwork, Inc.
// SPDX-License-Identifier: Apache-2.0

//! Deterministic gas-payment and coin-object selection.

use super::*;

fn object_ref(object: &kanari_rpc_api::ObjectInfo) -> anyhow::Result<ObjectRef> {
    let digest = object
        .digest
        .clone()
        .filter(|digest| !digest.is_empty())
        .ok_or_else(|| anyhow::anyhow!("Object {} is missing its digest", object.id))?;
    Ok(ObjectRef::new(object.id.clone(), object.version, digest))
}

fn gas_payment(
    sender: &str,
    payment_object: ObjectRef,
    gas_limit: u64,
    gas_price: u64,
    coin_type: Option<String>,
    price_version: Option<u64>,
) -> GasPayment {
    GasPayment {
        payment_objects: vec![payment_object],
        owner: sender.to_string(),
        budget: gas_limit,
        price: gas_price,
        coin_type,
        price_version,
    }
}

fn select_smallest_sufficient_coin(
    owned_objects: &[kanari_rpc_api::ObjectInfo],
    required_amount: u64,
    excluded: &HashSet<String>,
    pending_access_keys: &HashSet<String>,
    is_coin: impl Fn(&kanari_rpc_api::ObjectInfo) -> bool,
) -> anyhow::Result<Option<(ObjectRef, u64)>> {
    let mut best: Option<(ObjectRef, u64)> = None;
    for object in owned_objects {
        if excluded.contains(&normalize_addr(&object.id))
            || pending_access_keys.contains(&format!("mut:gas:{}", object.id))
            || !is_coin(object)
        {
            continue;
        }
        let Some(balance) = CoinModule::read_balance(&object.data) else {
            continue;
        };
        if balance < required_amount {
            continue;
        }
        if best.as_ref().is_some_and(|(_, current)| *current <= balance) {
            continue;
        }
        best = Some((object_ref(object)?, balance));
    }
    Ok(best)
}

pub(crate) fn select_native_gas_payment(
    owned_objects: &[kanari_rpc_api::ObjectInfo],
    sender: &str,
    required_amount: u64,
    gas_limit: u64,
    gas_price: u64,
    exclude_object_ids: &[String],
    pending_access_keys: &HashSet<String>,
) -> anyhow::Result<GasPayment> {
    let excluded = exclude_object_ids.iter().map(|id| normalize_addr(id)).collect::<HashSet<_>>();
    let native_coin_type = CoinModule::coin_type(GAS_COIN);
    let (payment_object, _) = select_smallest_sufficient_coin(
        owned_objects,
        required_amount,
        &excluded,
        pending_access_keys,
        |object| object.type_name == native_coin_type,
    )?
    .ok_or_else(|| {
        anyhow::anyhow!(
            "No spendable native gas coin object found with required balance {}",
            required_amount
        )
    })?;

    Ok(gas_payment(sender, payment_object, gas_limit, gas_price, None, None))
}

/// Node-local gas price table for multi-coin quotation (see
/// `kanari_types::gas_market::GasPriceTable::from_env_or_default`).
pub(crate) fn node_gas_price_table() -> kanari_types::gas_market::GasPriceTable {
    kanari_types::gas_market::GasPriceTable::from_env_or_default()
}

/// Select gas for a token transfer using a distinct gas object. The transfer
/// amount is already handled by the excluded transfer coin and must not inflate
/// the balance required from a separate gas coin.
pub(crate) fn select_token_transfer_gas_payment(
    owned_objects: &[kanari_rpc_api::ObjectInfo],
    sender: &str,
    gas_limit: u64,
    gas_price: u64,
    transfer_coin_object_id: &str,
    pending_access_keys: &HashSet<String>,
) -> anyhow::Result<(GasPayment, u64)> {
    let excluded = vec![transfer_coin_object_id.to_string()];
    select_gas_payment_auto(
        owned_objects,
        sender,
        gas_limit,
        gas_price,
        &excluded,
        pending_access_keys,
        &std::collections::BTreeMap::new(),
    )
}

/// Auto-select gas payment: USD first, then native KANARI, then the best
/// remaining whitelisted coin the wallet can afford.
///
/// Returns the payment plus the effective per-unit price in settlement-token
/// base units, which callers must echo into the built transaction's
/// `gas_price` so engine accounting (`units * price`) matches the quote.
#[allow(clippy::too_many_arguments)]
pub(crate) fn select_gas_payment_auto(
    owned_objects: &[kanari_rpc_api::ObjectInfo],
    sender: &str,
    gas_limit: u64,
    gas_price: u64,
    exclude_object_ids: &[String],
    pending_access_keys: &HashSet<String>,
    transfer_needs: &std::collections::BTreeMap<String, u64>,
) -> anyhow::Result<(GasPayment, u64)> {
    let table = node_gas_price_table();
    select_gas_payment_with_table(
        owned_objects,
        sender,
        gas_limit,
        gas_price,
        exclude_object_ids,
        pending_access_keys,
        transfer_needs,
        &table,
    )
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn select_gas_payment_with_table(
    owned_objects: &[kanari_rpc_api::ObjectInfo],
    sender: &str,
    gas_limit: u64,
    gas_price: u64,
    exclude_object_ids: &[String],
    pending_access_keys: &HashSet<String>,
    transfer_needs: &std::collections::BTreeMap<String, u64>,
    table: &kanari_types::gas_market::GasPriceTable,
) -> anyhow::Result<(GasPayment, u64)> {
    let excluded: HashSet<String> =
        exclude_object_ids.iter().map(|id| normalize_addr(id)).collect();
    let required_for = |coin_type: &str| {
        transfer_needs
            .iter()
            .find(|(token, _)| {
                CoinModule::normalize_token_type(token)
                    == CoinModule::normalize_token_type(coin_type)
            })
            .map(|(_, amount)| *amount)
            .unwrap_or(0)
    };

    // USD gas is quoted from the gas-market table. KANARI is different: its
    // charged unit price is the protocol gas price, so do not use the USD
    // conversion quote as a KANARI balance threshold.
    let usd_coin = kanari_types::usd_coin::USD_COIN;
    let fee_units = kanari_types::gas::billable_gas_units(gas_limit.max(1));
    if let Ok(usd_quote) = table.quote_in_token(fee_units, usd_coin) {
        let usd_required = usd_quote.saturating_add(required_for(usd_coin));
        if let Some((payment_ref, _)) = select_smallest_sufficient_coin(
            owned_objects,
            usd_required,
            &excluded,
            pending_access_keys,
            |object| {
                CoinModule::token_type_of_coin_object(&object.type_name)
                    .is_some_and(|token| CoinModule::normalize_token_type(&token) == usd_coin)
            },
        )? {
            let unit_price = if usd_quote >= fee_units { usd_quote / fee_units } else { 1 };
            return Ok((
                gas_payment(
                    sender,
                    payment_ref,
                    gas_limit,
                    unit_price,
                    Some(usd_coin.to_string()),
                    Some(table.version),
                ),
                unit_price,
            ));
        }
    }

    let native_required =
        kanari_types::gas::gas_fee_for_units(gas_limit, effective_gas_price(gas_price))
            .saturating_add(required_for(GAS_COIN));
    if let Ok(payment) = select_native_gas_payment(
        owned_objects,
        sender,
        native_required,
        gas_limit,
        gas_price,
        exclude_object_ids,
        pending_access_keys,
    ) {
        return Ok((payment, gas_price));
    }

    anyhow::bail!(
        "No spendable gas coin object found (tried KANARI and {} whitelisted coin(s))",
        table.entries.len().saturating_sub(1)
    )
}

pub(crate) fn build_call_native_burn_amount(build_data: &BuildCallFunctionRequest) -> Option<u64> {
    if normalize_addr(&build_data.package) != normalize_addr(Address::KANARI_SYSTEM_ADDRESS) {
        return None;
    }
    if build_data.module != GasModule::GAS_MODULE
        || build_data.function != GasModule::function_names().burn
    {
        return None;
    }
    if build_data.args.len() != 1 {
        return None;
    }

    bcs::from_bytes::<u64>(&build_data.args[0]).ok()
}

pub(crate) fn select_native_transfer_and_gas_payment(
    owned_objects: &[kanari_rpc_api::ObjectInfo],
    sender: &str,
    transfer_amount: u64,
    gas_limit: u64,
    gas_price: u64,
    pending_access_keys: &HashSet<String>,
    excluded_object_ids: &HashSet<String>,
) -> anyhow::Result<(ObjectRef, GasPayment)> {
    let native_coin_type = CoinModule::coin_type(GAS_COIN);
    let required_gas =
        kanari_types::gas::gas_fee_for_units(gas_limit, effective_gas_price(gas_price));
    let mut native_coins: Vec<(ObjectRef, u64)> = Vec::new();
    for object in owned_objects
        .iter()
        .filter(|object| object.type_name == native_coin_type)
        .filter(|object| !excluded_object_ids.contains(&object.id))
        .filter(|object| !pending_access_keys.contains(&format!("mut:object:{}", object.id)))
        .filter(|object| !pending_access_keys.contains(&format!("mut:gas:{}", object.id)))
    {
        if let Some(balance) = CoinModule::read_balance(&object.data) {
            native_coins.push((object_ref(object)?, balance));
        }
    }

    native_coins.sort_by_key(|(_, balance)| *balance);

    // Match Sui's native transfer behavior: prefer the gas coin as the
    // transfer coin when it can cover both the amount and maximum gas budget.
    if let Some((coin_ref, _)) = native_coins
        .iter()
        .filter(|(_, balance)| {
            *balance >= transfer_amount && balance.saturating_sub(transfer_amount) >= required_gas
        })
        .min_by_key(|(_, balance)| *balance)
    {
        return Ok((
            coin_ref.clone(),
            gas_payment(sender, coin_ref.clone(), gas_limit, gas_price, None, None),
        ));
    }

    let mut best_pair: Option<((ObjectRef, u64), (ObjectRef, u64))> = None;
    for (transfer_ref, transfer_balance) in
        native_coins.iter().filter(|(_, balance)| *balance >= transfer_amount)
    {
        let Some((gas_ref, gas_balance)) = native_coins
            .iter()
            .filter(|(gas_ref, gas_balance)| {
                gas_ref.object_id != transfer_ref.object_id && *gas_balance >= required_gas
            })
            .min_by_key(|(_, gas_balance)| *gas_balance)
            .cloned()
        else {
            continue;
        };

        let candidate = ((transfer_ref.clone(), *transfer_balance), (gas_ref, gas_balance));
        // Keep the smallest sufficient coin as the long-lived gas reserve.
        // Preferring the smallest transfer coin can consume it completely and
        // strand the wallet with one funded coin plus one zero-balance coin,
        // making every subsequent native transfer violate the distinct-gas
        // policy.
        match &best_pair {
            Some(((best_transfer_ref, best_transfer_balance), (_, best_gas_balance)))
                if (
                    *best_gas_balance,
                    std::cmp::Reverse(*best_transfer_balance),
                    &best_transfer_ref.object_id,
                ) <= (
                    candidate.1.1,
                    std::cmp::Reverse(candidate.0.1),
                    &candidate.0.0.object_id,
                ) => {}
            _ => best_pair = Some(candidate),
        }
    }

    if let Some(((coin_object_ref, _), (gas_object_ref, _))) = best_pair {
        return Ok((
            coin_object_ref,
            gas_payment(sender, gas_object_ref, gas_limit, gas_price, None, None),
        ));
    }

    let has_transfer_coin = native_coins.iter().any(|(_, balance)| *balance >= transfer_amount);
    if !has_transfer_coin {
        anyhow::bail!(
            "No single Coin<{}> object can cover requested amount {}",
            GAS_COIN,
            transfer_amount
        );
    }

    let has_gas_coin = native_coins.iter().any(|(_, balance)| *balance >= required_gas);
    if !has_gas_coin {
        anyhow::bail!(
            "No spendable native gas coin object found with at least {} Mist",
            required_gas
        );
    }

    anyhow::bail!(
        "Native transfer needs one Coin<{}> with enough balance for transfer plus gas, or two distinct coins with enough balance for each",
        GAS_COIN
    )
}

pub(crate) fn select_coin_object_for_token(
    owned_objects: &[kanari_rpc_api::ObjectInfo],
    token_type: &str,
    required_amount: u64,
) -> anyhow::Result<ObjectRef> {
    let wanted_token = CoinModule::normalize_token_type(token_type);
    let mut best: Option<(ObjectRef, u64)> = None;
    let mut largest: Option<(ObjectRef, u64)> = None;

    for object in owned_objects {
        let Some(obj_token) = coin_token_type_from_object_type(&object.type_name) else {
            continue;
        };
        if obj_token != wanted_token {
            continue;
        }
        let Some(balance) = CoinModule::read_balance(&object.data) else {
            continue;
        };
        let object_ref = object_ref(object)?;
        if balance >= required_amount {
            match &best {
                Some((_, current)) if *current <= balance => {}
                _ => best = Some((object_ref.clone(), balance)),
            }
        }
        match &largest {
            Some((_, current)) if *current >= balance => {}
            _ => largest = Some((object_ref, balance)),
        }
    }

    let (selected, selected_balance) = best
        .or(largest)
        .ok_or_else(|| anyhow::anyhow!("No spendable Coin<{}> object found", wanted_token))?;
    if selected_balance < required_amount {
        anyhow::bail!(
            "No single Coin<{}> object can cover requested amount {}",
            wanted_token,
            required_amount
        );
    }
    Ok(selected)
}

/// How many `Balance` objects a single KRC-1155 transfer may draw from. The
/// contract exposes exactly `transfer`, `transfer_two` and `transfer_three`,
/// so a transaction can join at most three objects.
pub(crate) const MAX_KRC1155_TRANSFER_OBJECTS: usize = 3;

/// Select the owned KRC-1155 `Balance` objects of `token_type` that cover
/// `required_amount`, largest first so the common case stays a single-object
/// `transfer`.
///
/// Mirrors [`select_coin_object_for_token`]: the caller only knows the token
/// type and the amount, the server resolves how the holding is split across
/// objects. Errors when the sender owns no balance of that type, when the
/// total is short, or when covering the amount would need more than
/// [`MAX_KRC1155_TRANSFER_OBJECTS`] objects.
pub(crate) fn select_krc1155_balances<'a>(
    owned_objects: &'a [kanari_rpc_api::ObjectInfo],
    token_type: &str,
    required_amount: u64,
) -> anyhow::Result<Vec<&'a kanari_rpc_api::ObjectInfo>> {
    use kanari_types::krc_1155::Krc1155Module;

    let wanted = normalize_addr(token_type);
    let mut candidates: Vec<(&kanari_rpc_api::ObjectInfo, u64)> = Vec::new();
    for object in owned_objects {
        if !Krc1155Module::is_krc1155_object_type(&object.type_name) {
            continue;
        }
        let Some(object_token) = Krc1155Module::token_type_from_balance_bcs(&object.data) else {
            continue;
        };
        if normalize_addr(&object_token.to_string()) != wanted {
            continue;
        }
        let Some(amount) = Krc1155Module::amount_from_balance_bcs(&object.data) else {
            continue;
        };
        candidates.push((object, amount));
    }

    if candidates.is_empty() {
        anyhow::bail!("No KRC-1155 balance object found for token type {token_type}");
    }
    // Largest balance first minimises the object count; the object id breaks
    // ties so the selection is deterministic for equal amounts.
    candidates.sort_by(|left, right| {
        right
            .1
            .cmp(&left.1)
            .then_with(|| normalize_addr(&left.0.id).cmp(&normalize_addr(&right.0.id)))
    });

    let total = candidates.iter().map(|(_, amount)| *amount).sum::<u64>();
    if total < required_amount {
        anyhow::bail!(
            "Insufficient KRC-1155 balance for token type {token_type}: available {total}, required {required_amount}"
        );
    }

    let mut selected = Vec::new();
    let mut covered = 0u64;
    for (object, amount) in &candidates {
        if covered >= required_amount {
            break;
        }
        selected.push(*object);
        covered += amount;
    }
    if selected.len() > MAX_KRC1155_TRANSFER_OBJECTS {
        anyhow::bail!(
            "Transfer of {required_amount} units of token type {token_type} needs {} balance objects, but at most {MAX_KRC1155_TRANSFER_OBJECTS} can be spent in one transaction",
            selected.len()
        );
    }
    Ok(selected)
}
