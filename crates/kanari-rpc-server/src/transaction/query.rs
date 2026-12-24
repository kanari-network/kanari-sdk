// Copyright (c) KanariNetwork, Inc.
// SPDX-License-Identifier: Apache-2.0

//! Transaction read and list RPC handlers with cursor-paged detail walks.

use super::*;

pub(crate) fn tx_matches_owner(tx: &Transaction, owner_norm: Option<&str>) -> bool {
    let Some(owner) = owner_norm else {
        return true;
    };

    if let Some(native_call) = tx.native_call() {
        match native_call {
            NativeCall::Transfer { recipient, .. } => {
                return normalize_addr(tx.sender()) == owner || normalize_addr(&recipient) == owner;
            }
            NativeCall::Burn { .. } => {}
        }
    }

    // Framework object transfer (`0x2::transfer::transfer<T>(obj, recipient)`)
    // — the path every NFT transfer takes. The recipient lives in args[1] as a
    // raw BCS address and the object itself is an input (not an arg), so
    // without this branch the move never appears in the recipient's history:
    // coin enrichment skips non-coin types and the sender-only fallback below
    // only ever matches the sender.
    if let Transaction::ExecuteFunction { module, function, args, .. } = tx
        && module == &TransferModule::module_path()
        && function == TransferModule::ENTRY_TRANSFER
        && args.len() >= 2
        && let Ok(recipient) = AccountAddress::from_bytes(&args[1])
        && normalize_addr(&recipient.to_hex_literal()) == owner
    {
        return true;
    }

    normalize_addr(tx.sender()) == owner
}

/// Post-enrichment owner check: matches when the owner sent the transaction
/// or received any transfer in it. This is what makes incoming token
/// transfers visible in the recipient's activity â€” the pre-filter
/// ([`tx_matches_owner`]) cannot see recipients because entry-function calls
/// carry the coin in object inputs, not in args.
pub(crate) fn details_involve_owner(
    details: &TransactionDetails,
    owner_norm: Option<&str>,
) -> bool {
    let Some(owner) = owner_norm else {
        return true;
    };

    if normalize_addr(&details.sender) == owner {
        return true;
    }
    if details.sender_address.as_deref().is_some_and(|sender| normalize_addr(sender) == owner) {
        return true;
    }
    details.transfers.as_ref().is_some_and(|transfers| {
        transfers.iter().any(|entry| {
            entry.recipient.as_deref().is_some_and(|recipient| normalize_addr(recipient) == owner)
        })
    })
}

fn emit_unique_tx_details(
    emitted: &mut usize,
    seen_hashes: &mut HashSet<String>,
    limit: usize,
    details: TransactionDetails,
    on_row: &mut dyn FnMut(TransactionDetails) -> bool,
) -> bool {
    if *emitted >= limit {
        return false;
    }

    if !seen_hashes.insert(details.hash.to_lowercase()) {
        return true;
    }

    *emitted += 1;
    on_row(details)
}

fn extract_hash_param(params: &serde_json::Value) -> Option<String> {
    serde_json::from_value::<String>(params.clone())
        .ok()
        .or_else(|| params.get("hash").and_then(|v| v.as_str()).map(|s| s.to_string()))
}

/// Handle get transaction by hash request
pub async fn handle_get_transaction(state: &RpcServerState, request: &RpcRequest) -> RpcResponse {
    let hash_param = extract_hash_param(&request.params).unwrap_or_default();

    if hash_param.is_empty() {
        return invalid_params_response(request.id, "Invalid or missing 'hash' parameter");
    }

    let normalized = hash_param.trim_start_matches("0x").to_lowercase();
    let tx_hash_bytes = match hex::decode(&normalized) {
        Ok(bytes) => bytes,
        Err(_) => return invalid_params_response(request.id, "Invalid transaction hash hex"),
    };

    let chain = state.engine.blockchain.read().unwrap_or_else(|p| {
        error!("blockchain lock poisoned; recovering");
        p.into_inner()
    });

    if let Some((tx, height, state_root, effect)) =
        chain.get_transaction_location_with_effect(&tx_hash_bytes)
    {
        let mut details = map_transaction_to_details(
            state,
            &tx.transaction,
            &hex::encode(tx.transaction_hash()),
            "committed",
            Some(height),
            Some(hex::encode(state_root)),
        );
        apply_committed_effect(Some(state), &mut details, effect);
        return respond_with_serialize(request.id, details);
    }
    drop(chain);

    if let Some((tx, height, state_root)) =
        state.engine.get_committed_transaction_from_history(&tx_hash_bytes)
    {
        let mut details = map_transaction_to_details(
            state,
            &tx.transaction,
            &hex::encode(tx.transaction_hash()),
            "committed",
            Some(height),
            Some(hex::encode(state_root)),
        );
        let effect = state.engine.get_committed_transaction_effect_from_history(&tx_hash_bytes);
        apply_committed_effect(Some(state), &mut details, effect.as_ref());
        return respond_with_serialize(request.id, details);
    }

    if let Some(tx) = state.engine.find_pending_transaction(&tx_hash_bytes) {
        let tx_hash = hex::encode(tx.signed_tx.transaction_hash());
        let mut details = map_transaction_to_details(
            state,
            &tx.signed_tx.transaction,
            &tx_hash,
            pending_status(&tx),
            None,
            None,
        );
        apply_pending_preview_metadata(Some(state), &tx, &mut details);
        return respond_with_serialize(request.id, details);
    }

    internal_error_response(request.id, "Transaction not found")
}

/// Collects one page of transaction details, newest first.
///
/// `cursor` is the hash of the last row from the previous page: the walk
/// resumes strictly after it in each stream, so within a stream consecutive
/// pages never repeat a row and rows newer than the cursor (arrived between
/// pages) are simply skipped. A row delivered from the pending stream before
/// the cursor can still be delivered again if it commits after the cursor
/// (execution order is not admission order); [`handle_get_all_transactions`]
/// documents that at-least-once case. A cursor that no longer exists in
/// history yields an empty page instead of replaying from the top.
fn walk_transaction_details<F, G>(
    state: &RpcServerState,
    limit: usize,
    cursor: Option<&[u8]>,
    matches_tx: F,
    matches_details: G,
    lock_context: &str,
    on_row: &mut dyn FnMut(TransactionDetails) -> bool,
) where
    F: Fn(&Transaction) -> bool,
    G: Fn(&Transaction, &TransactionDetails) -> bool,
{
    let mut emitted: usize = 0;
    let mut seen_hashes = HashSet::new();
    if let Some(cursor) = cursor {
        // The cursor row itself must never reappear, even if it moves from
        // the pending pool into a checkpoint between the two page requests.
        seen_hashes.insert(format!("0x{}", hex::encode(cursor)));
    }
    // Until the cursor is seen every candidate is skipped; without a cursor
    // the page starts at the newest transaction. The pending pool reports its
    // own cursor state: rows it returns are already after the cursor when it
    // is still pending, and an unset flag means the cursor left the pool
    // (committed or dropped). Its pending position is then unknown, so the
    // pool is skipped and the committed stream below positions it instead.
    let (pending, cursor_passed) =
        state.engine.filter_pending_transaction_records(limit, cursor, |tx| {
            matches_tx(&tx.signed_tx.transaction)
        });
    let mut cursor_passed = cursor.is_none() || cursor_passed;

    for tx in &pending {
        let mut details = map_transaction_to_details(
            state,
            &tx.signed_tx.transaction,
            &hex::encode(tx.signed_tx.transaction_hash()),
            pending_status(tx),
            None,
            None,
        );
        apply_pending_preview_metadata(Some(state), tx, &mut details);
        if !matches_details(&tx.signed_tx.transaction, &details) {
            continue;
        }
        if !emit_unique_tx_details(&mut emitted, &mut seen_hashes, limit, details, on_row) {
            break;
        }
    }

    if emitted < limit {
        let chain = state.engine.blockchain.read().unwrap_or_else(|p| {
            error!("blockchain lock poisoned while {lock_context}; recovering");
            p.into_inner()
        });

        for checkpoint in chain.dag_checkpoints.iter().rev() {
            if emitted >= limit {
                break;
            }

            for (index, tx) in checkpoint.transactions.iter().enumerate().rev() {
                if !cursor_passed {
                    if cursor == Some(tx.transaction_hash()) {
                        cursor_passed = true;
                    }
                    continue;
                }
                if !matches_tx(&tx.transaction) {
                    continue;
                }

                let mut details = map_transaction_to_details(
                    state,
                    &tx.transaction,
                    &hex::encode(tx.transaction_hash()),
                    "committed",
                    Some(checkpoint.sequence),
                    Some(hex::encode(&checkpoint.state_root)),
                );
                apply_committed_effect(
                    Some(state),
                    &mut details,
                    checkpoint.transaction_effects.get(index),
                );
                if !matches_details(&tx.transaction, &details) {
                    continue;
                }
                if !emit_unique_tx_details(&mut emitted, &mut seen_hashes, limit, details, on_row) {
                    break;
                }
            }
        }
    }

    if emitted < limit {
        // The engine walks the same newest-to-oldest order and skips down to
        // the cursor itself, so deep history is paged without replaying rows
        // from earlier pages (and without depending on the retained window).
        for (tx, height, state_root) in
            state.engine.list_committed_transactions_from_history(limit, cursor, &matches_tx)
        {
            // The engine only returns rows strictly after the cursor, so no
            // further cursor bookkeeping is needed in this final phase.
            let tx_hash = tx.transaction_hash().to_vec();
            let effect = state.engine.get_committed_transaction_effect_from_history(&tx_hash);
            let mut details = map_transaction_to_details(
                state,
                &tx.transaction,
                &hex::encode(&tx_hash),
                "committed",
                Some(height),
                Some(hex::encode(state_root)),
            );
            apply_committed_effect(Some(state), &mut details, effect.as_ref());
            if !matches_details(&tx.transaction, &details) {
                continue;
            }
            if !emit_unique_tx_details(&mut emitted, &mut seen_hashes, limit, details, on_row) {
                break;
            }
        }
    }
}

fn collect_transaction_details<F, G>(
    state: &RpcServerState,
    limit: usize,
    cursor: Option<&[u8]>,
    matches_tx: F,
    matches_details: G,
    lock_context: &str,
) -> Vec<TransactionDetails>
where
    F: Fn(&Transaction) -> bool,
    G: Fn(&Transaction, &TransactionDetails) -> bool,
{
    let mut results: Vec<TransactionDetails> = Vec::new();
    walk_transaction_details(
        state,
        limit,
        cursor,
        matches_tx,
        matches_details,
        lock_context,
        &mut |details| {
            results.push(details);
            true
        },
    );
    results
}

/// Walks the full newest-to-oldest stream (pending first, then committed
/// history) and counts every distinct row the same filters would return
/// across all pages, without materialising the rows themselves.
fn count_transaction_details<F, G>(
    state: &RpcServerState,
    matches_tx: F,
    matches_details: G,
    lock_context: &str,
) -> anyhow::Result<u64>
where
    F: Fn(&Transaction) -> bool,
    G: Fn(&Transaction, &TransactionDetails) -> bool,
{
    const MAX_COUNT_SCAN: usize = 100_000;
    let mut count: u64 = 0;
    walk_transaction_details(
        state,
        // Bound the materializing history API. A count that would need more
        // rows is rejected rather than turned into an OOM.
        MAX_COUNT_SCAN.saturating_add(1),
        None,
        matches_tx,
        matches_details,
        lock_context,
        &mut |_| {
            count += 1;
            true
        },
    );
    anyhow::ensure!(
        count <= MAX_COUNT_SCAN as u64,
        "owner-filtered transaction count exceeds {MAX_COUNT_SCAN} rows; page through kanari_getAllTransactions"
    );
    Ok(count)
}

/// Owner filter shared by the list and count handlers: normalized without
/// the 0x prefix, lowercased.
fn parse_owner_norm(params: &serde_json::Value) -> Option<String> {
    params
        .as_str()
        .or_else(|| params.as_object().and_then(|obj| obj.get("owner").and_then(|v| v.as_str())))
        .map(|a| a.trim_start_matches("0x").to_lowercase())
}

/// Count every distinct transaction without enriching any of them.
///
/// Enrichment (module lookups, transfer decoding, effects) is what made the
/// count hold the blockchain read lock for an unbounded time; with no owner
/// filter every row matches, so only distinct hashes matter.
fn count_all_transaction_details(state: &RpcServerState) -> u64 {
    // O(1) in committed history: the chain keeps a persisted lifetime count.
    // Only the pending pool is walked (bounded by the mempool), and a pending
    // transaction is by definition not committed, so the sets are disjoint.
    let committed = state.engine.transaction_count() as u64;
    let (pending, _) = state.engine.filter_pending_transaction_records(usize::MAX, None, |_| true);
    committed.saturating_add(pending.len() as u64)
}

/// Handle request to count all transactions matching the list filters
pub async fn handle_count_transactions(
    state: &RpcServerState,
    request: &RpcRequest,
) -> RpcResponse {
    let owner_norm = parse_owner_norm(&request.params);

    // Without an owner filter every row matches: count hashes directly
    // instead of enriching the whole chain.
    if owner_norm.is_none() {
        let count = count_all_transaction_details(state);
        return respond_with_serialize(request.id, count);
    }

    // An owner-filtered count walks the whole committed history. Serialize it
    // with the other expensive diagnostics so it cannot occupy every dispatch
    // slot or hold the chain lock in parallel with itself.
    let _permit = match crate::block::acquire_expensive_rpc(request.id).await {
        Ok(permit) => permit,
        Err(response) => return *response,
    };

    // Same pre-filter / post-filter pair as kanari_getAllTransactions, so
    // the count equals the number of rows a cursor walk would eventually
    // produce for identical filters.
    let count = match count_transaction_details(
        state,
        |tx| {
            tx_matches_owner(tx, owner_norm.as_deref())
                || (owner_norm.is_some()
                    && matches!(
                        tx,
                        Transaction::ExecuteFunction { .. } | Transaction::Programmable { .. }
                    ))
        },
        |tx, details| {
            tx_matches_owner(tx, owner_norm.as_deref())
                || details_involve_owner(details, owner_norm.as_deref())
        },
        "counting transactions",
    ) {
        Ok(count) => count,
        Err(error) => return invalid_params_response(request.id, error.to_string()),
    };
    respond_with_serialize(request.id, count)
}

/// Handle request to list all transactions (committed + pending)
///
/// Cursor semantics: `cursor` is the hash of the last row from the previous
/// page. Each stream positions it exactly while it is present, so a row is
/// never emitted twice within the pending stream or within the committed
/// stream, and rows newer than the cursor are skipped rather than replayed.
///
/// One case is unavoidably at-least-once: a row delivered from the pending
/// stream before the cursor can commit *after* it (execution order is not
/// admission order), so once committed it sorts behind the cursor and is
/// delivered again. Pages carry no memory of earlier deliveries, so the walk
/// cannot recognise that row; clients must dedupe by transaction hash. The
/// mirror case is at-most-once: pending rows the cursor can no longer
/// position (it has left the pool) are skipped and only reappear through the
/// committed stream.
pub async fn handle_get_all_transactions(
    state: &RpcServerState,
    request: &RpcRequest,
) -> RpcResponse {
    let limit =
        request.params.get("limit").and_then(|v| v.as_u64()).unwrap_or(50).min(500) as usize;

    let owner_norm = parse_owner_norm(&request.params);
    // Same full-history walk as the owner-filtered count; serialize it with
    // the other expensive diagnostics.
    let _permit = match crate::block::acquire_expensive_rpc(request.id).await {
        Ok(permit) => permit,
        Err(response) => return *response,
    };

    // Optional resume point: the hash of the last row the client already has
    // (with or without 0x). The page then starts strictly after it, so the
    // caller can walk the whole history `limit` rows at a time.
    let cursor = match request.params.as_object().and_then(|params| params.get("cursor")) {
        None => None,
        Some(value) => {
            let Some(raw) = value.as_str() else {
                return invalid_params_response(
                    request.id,
                    "Invalid cursor: expected a transaction hash string",
                );
            };
            let stripped = raw.strip_prefix("0x").or_else(|| raw.strip_prefix("0X")).unwrap_or(raw);
            match hex::decode(stripped) {
                Ok(bytes) if !bytes.is_empty() => Some(bytes),
                _ => {
                    return invalid_params_response(
                        request.id,
                        "Invalid cursor: expected a hex transaction hash",
                    );
                }
            }
        }
    };

    // Pre-filter is deliberately wider than the old sender-only check when an
    // owner is set: entry-function token transfers carry the coin in object
    // inputs, so recipients are only known after enrichment. The post-filter
    // below keeps results exact (sender or transfer recipient).
    let results = collect_transaction_details(
        state,
        limit,
        cursor.as_deref(),
        |tx| {
            tx_matches_owner(tx, owner_norm.as_deref())
                || (owner_norm.is_some()
                    && matches!(
                        tx,
                        Transaction::ExecuteFunction { .. } | Transaction::Programmable { .. }
                    ))
        },
        |tx, details| {
            tx_matches_owner(tx, owner_norm.as_deref())
                || details_involve_owner(details, owner_norm.as_deref())
        },
        "listing transactions",
    );
    respond_with_serialize(request.id, results)
}

pub async fn handle_get_fungible_asset_transactions(
    state: &RpcServerState,
    request: &RpcRequest,
) -> RpcResponse {
    let req_data: GetFungibleAssetTransactionsRequest =
        match parse_labeled_params(request.id, &request.params, "fungible asset transaction query")
        {
            Ok(data) => data,
            Err(response) => return *response,
        };
    let _permit = match crate::block::acquire_expensive_rpc(request.id).await {
        Ok(permit) => permit,
        Err(response) => return *response,
    };

    let token_type = CoinModule::normalize_token_type(&req_data.token_type);
    let limit = req_data.limit.unwrap_or(50).min(500);
    let owner_norm =
        req_data.owner.as_deref().map(|owner| owner.trim_start_matches("0x").to_lowercase());

    // Incoming token transfers must be visible in the recipient's view even
    // when the call goes through a router module that never mentions the
    // token at tx level: the post-filter matches (token, recipient) pairs
    // from enriched transfers. Ambiguous typeless entries never match.
    let results = collect_transaction_details(
        state,
        limit,
        None,
        |tx| {
            if owner_norm.is_none() {
                return tx_mentions_token_type(tx, &token_type);
            }
            (tx_mentions_token_type(tx, &token_type) && tx_matches_owner(tx, owner_norm.as_deref()))
                || matches!(
                    tx,
                    Transaction::ExecuteFunction { .. } | Transaction::Programmable { .. }
                )
        },
        |tx, details| {
            if owner_norm.is_none() {
                return tx_mentions_token_type(tx, &token_type);
            }
            let owner = owner_norm.as_deref();
            (tx_mentions_token_type(tx, &token_type) && tx_matches_owner(tx, owner))
                || details.transfers.as_ref().is_some_and(|transfers| {
                    transfers.iter().any(|entry| {
                        entry
                            .transfer_token_type
                            .as_deref()
                            .is_some_and(|t| CoinModule::normalize_token_type(t) == token_type)
                            && entry.recipient.as_deref().is_some_and(|recipient| {
                                normalize_addr(recipient) == owner.unwrap_or_default()
                            })
                    })
                })
        },
        "listing asset transactions",
    );

    respond_with_serialize(
        request.id,
        FungibleAssetTransactionsResponse { token_type, transactions: results },
    )
}

#[cfg(test)]
mod cursor_tests {
    use super::*;
    use crate::RpcServerState;
    use kanari_core::{BlockchainEngine, Checkpoint};
    use kanari_crypto::keys::{CurveType, KeyPair, generate_keypair};
    use kanari_types::transaction::{ObjectRef, SignedTransaction, Transaction};
    use std::sync::Arc;

    fn list_request(limit: u64, cursor: Option<&str>) -> RpcRequest {
        let mut params = serde_json::json!({ "limit": limit });
        if let Some(cursor) = cursor {
            params["cursor"] = serde_json::json!(cursor);
        }
        RpcRequest {
            jsonrpc: "2.0".to_string(),
            method: kanari_rpc_api::methods::GET_ALL_TRANSACTIONS.to_string(),
            params,
            id: 1,
        }
    }

    async fn list_page(
        state: &RpcServerState,
        limit: u64,
        cursor: Option<&str>,
    ) -> Vec<serde_json::Value> {
        let response = handle_get_all_transactions(state, &list_request(limit, cursor)).await;
        assert!(response.error.is_none(), "unexpected error: {:?}", response.error);
        response.result.expect("list result").as_array().expect("list array").clone()
    }

    fn hash_of(tx: &SignedTransaction) -> String {
        format!("0x{}", hex::encode(tx.transaction_hash()))
    }

    fn page_hashes(page: &[serde_json::Value]) -> Vec<String> {
        page.iter().map(|row| row["hash"].as_str().expect("row hash").to_string()).collect()
    }

    fn signed_transfer(sender: &KeyPair, recipient: &str, object_id: &str) -> SignedTransaction {
        let transaction = Transaction::new_transfer_with_object_ref_and_gas(
            sender.tagged_address(),
            ObjectRef::new(object_id.to_string(), 1, "0xtest".to_string()),
            recipient.to_string(),
            1,
            1_000_000,
            1,
        );
        let mut signed = SignedTransaction::new(transaction);
        signed.sign(&sender.private_key, sender.curve_type).expect("sign transfer");
        signed
    }

    /// Simulates the commit that happens between two page requests: the
    /// transactions leave the mempool and land in one checkpoint, in the
    /// given (execution) order.
    fn commit(engine: &BlockchainEngine, transactions: Vec<SignedTransaction>) {
        let hashes: Vec<Vec<u8>> =
            transactions.iter().map(|tx| tx.transaction_hash().to_vec()).collect();
        let _ = engine.remove_pending_transactions_by_hashes(&hashes);
        let mut chain = engine.blockchain.write().expect("chain lock");
        let sequence = chain.latest_checkpoint().sequence + 1;
        let prev_hash = chain.latest_checkpoint().hash().expect("checkpoint hash");
        let checkpoint =
            Checkpoint::new(sequence, Vec::new(), transactions, vec![9u8; 32], 42, prev_hash);
        chain.add_checkpoint_with_validation(checkpoint, false).expect("append checkpoint");
    }

    async fn engine_with_pending(
        object_ids: &[&str],
    ) -> (Arc<BlockchainEngine>, Vec<SignedTransaction>) {
        let engine = Arc::new(BlockchainEngine::new_in_memory().expect("in-memory engine"));
        let sender = generate_keypair(CurveType::Ed25519).expect("sender keypair");
        let recipient = generate_keypair(CurveType::Ed25519).expect("recipient keypair");
        let batch: Vec<SignedTransaction> = object_ids
            .iter()
            .map(|object_id| signed_transfer(&sender, &recipient.address, object_id))
            .collect();
        engine.submit_transactions_batch(batch.clone()).expect("submit pending batch");
        (engine, batch)
    }

    /// Committing the cursor row between pages must not replay rows the walk
    /// can position: the cursor itself and everything after it in the
    /// committed stream are emitted at most once.
    #[tokio::test]
    async fn committing_the_cursor_between_pages_does_not_repeat_positioned_rows() {
        let (engine, batch) = engine_with_pending(&["0xaaa1", "0xaaa2", "0xaaa3", "0xaaa4"]).await;
        let state = RpcServerState::new(engine.clone());

        // Newest-first pending order is D, C, B, A: page one is [D, C].
        let page_one = list_page(&state, 2, None).await;
        let cursor = page_hashes(&page_one)[1].clone();
        assert_eq!(cursor, hash_of(&batch[2]), "cursor is the last delivered row");

        // Between pages A, B and C commit with execution order [A, B, C], so
        // the committed walk from C continues with B then A.
        commit(&engine, vec![batch[0].clone(), batch[1].clone(), batch[2].clone()]);

        let page_two = list_page(&state, 2, Some(&cursor)).await;
        assert_eq!(
            page_hashes(&page_two),
            vec![hash_of(&batch[1]), hash_of(&batch[0])],
            "page two resumes strictly after the committed cursor"
        );

        let page_three = list_page(&state, 2, Some(&hash_of(&batch[0]))).await;
        assert!(page_three.is_empty(), "walk stops at the oldest committed row");

        let mut seen = page_hashes(&page_one);
        for hash in page_hashes(&page_two) {
            assert!(!seen.contains(&hash), "positioned row repeated across pages: {hash}");
            seen.push(hash);
        }
        assert_eq!(seen.len(), batch.len(), "every row delivered exactly once");
    }

    /// The documented at-least-once case: a row delivered while pending can
    /// commit *after* the cursor (execution order is not admission order) and
    /// therefore be delivered again. Clients dedupe by hash.
    #[tokio::test]
    async fn pending_row_committed_after_the_cursor_is_delivered_again() {
        let (engine, batch) = engine_with_pending(&["0xaaa1", "0xaaa2", "0xaaa3"]).await;
        let state = RpcServerState::new(engine.clone());

        // Newest-first pending order is C, B, A: page one is [C, B].
        let page_one = list_page(&state, 2, None).await;
        let cursor = page_hashes(&page_one)[1].clone();
        assert_eq!(cursor, hash_of(&batch[1]));

        // C commits *older* than the cursor B even though it was delivered
        // first: the committed walk from B reaches C again.
        commit(&engine, vec![batch[2].clone(), batch[1].clone()]);

        let page_two = list_page(&state, 2, Some(&cursor)).await;
        assert_eq!(
            page_hashes(&page_two),
            vec![hash_of(&batch[2])],
            "row delivered while pending is repeated after committing behind the cursor"
        );
    }
}
