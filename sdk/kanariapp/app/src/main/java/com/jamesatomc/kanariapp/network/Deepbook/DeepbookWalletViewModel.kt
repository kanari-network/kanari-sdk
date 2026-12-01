// Copyright (c) KanariNetwork, Inc.
// SPDX-License-Identifier: Apache-2.0

@file:Suppress("SpellCheckingInspection")

package com.jamesatomc.kanariapp.network.deepbook

import com.jamesatomc.kanariapp.network.extractSymbol
import com.jamesatomc.kanariapp.network.isCoinOfType
import com.jamesatomc.kanariapp.network.callViewFunction
import com.jamesatomc.kanariapp.network.toViewAddress
import com.jamesatomc.kanariapp.network.toViewULong
import com.jamesatomc.kanariapp.network.activeWalletOrError
import com.jamesatomc.kanariapp.network.settleWalletTransaction
import com.jamesatomc.kanariapp.network.submitWalletTransaction
import com.jamesatomc.kanariapp.wallet.WalletViewModel
import kotlinx.serialization.SerialName
import kotlinx.serialization.Serializable
import kotlinx.serialization.json.JsonPrimitive

@Serializable
data class DeepbookOrderType(
    val value: Int,
    val label: String
)

val DEEPBOOK_ORDER_TYPES = listOf(
    DeepbookOrderType(0, "Limit"),
    DeepbookOrderType(1, "IOC"),
    DeepbookOrderType(2, "FOK"),
    DeepbookOrderType(3, "Post-Only")
)

@Serializable
data class DeepbookBookInfo(
    val bookId: String = "",
    @SerialName("base_type") val baseType: String,
    @SerialName("quote_type") val quoteType: String,
    @SerialName("fee_bps") val feeBps: Int? = null,
    @SerialName("max_depth") val maxDepth: Int? = null,
    @SerialName("base_decimals") val baseDecimals: Int,
    @SerialName("quote_decimals") val quoteDecimals: Int,
    val baseSymbol: String = "",
    val quoteSymbol: String = ""
) {
    val displayLabel: String
        get() = "$baseSymbol/$quoteSymbol (${bookId.take(6)}...${bookId.takeLast(4)})"
}

data class DeepbookOrderLevel(
    val orderId: ULong,
    val price: ULong,
    val remaining: ULong,
    val maker: String
)

/**
 * Resolve the payment/base coin for an order from the wallet's owned
 * objects. An explicitly provided coin id wins; otherwise the first coin
 * whose `Coin<T>` type parameter matches [typeTag] is used.
 *
 * There is deliberately no "first object" fallback: handing a coin of the
 * wrong type to `place_bid`/`place_ask` only produces a node-side type error,
 * so a missing coin is reported as `null` and the caller explains what to do.
 *
 * Only the object id is needed — the node infers version, digest and owner
 * for every object-parameter arg at build time.
 */
private fun WalletViewModel.resolveTradeCoin(
    explicitCoinId: String,
    typeTag: String,
): String? {
    if (explicitCoinId.isNotBlank()) return explicitCoinId

    return accountInfo.value?.ownedObjects
        .orEmpty()
        .firstOrNull { isCoinOfType(it.getEffectiveType(), typeTag) }
        ?.id
}

/**
 * Place a bid on the order book. Follows the same signing flow as token
 * transfers: key wallets sign with the decrypted private key, zkLogin
 * wallets with the on-device Google session.
 */
suspend fun WalletViewModel.placeBid(
    bookId: String,
    price: ULong,
    quantity: ULong,
    paymentCoinId: String,
    orderType: Int,
    baseType: String,
    quoteType: String
): Boolean {
    val record = activeWalletOrError() ?: return false

    val effectiveCoinId = resolveTradeCoin(paymentCoinId, quoteType) ?: run {
        errorState.value = "No payment coin found in wallet"
        return false
    }

    val result = submitWalletTransaction(
        record,
        "Deepbook bid",
        build = { sender ->
            client.buildDeepbookBid(
                sender, environment.value.deepbook, bookId, price, quantity, effectiveCoinId,
                orderType, baseType, quoteType
            )
        },
        formatFailure = { it }
    )
    return settleWalletTransaction(result)
}

/**
 * Place an ask (sell order) on the order book.
 */
suspend fun WalletViewModel.placeAsk(
    bookId: String,
    price: ULong,
    quantity: ULong,
    baseCoinId: String,
    orderType: Int,
    baseType: String,
    quoteType: String
): Boolean {
    val record = activeWalletOrError() ?: return false

    val effectiveCoinId = resolveTradeCoin(baseCoinId, baseType) ?: run {
        errorState.value = "No base coin found in wallet"
        return false
    }

    val result = submitWalletTransaction(
        record,
        "Deepbook ask",
        build = { sender ->
            client.buildDeepbookAsk(
                sender, environment.value.deepbook, bookId, price, quantity, effectiveCoinId,
                orderType, baseType, quoteType
            )
        },
        formatFailure = { it }
    )
    return settleWalletTransaction(result)
}

/**
 * Cancel an order on the order book.
 */
suspend fun WalletViewModel.cancelDeepbookOrder(
    bookId: String,
    orderId: ULong,
    baseType: String,
    quoteType: String
): Boolean {
    val record = activeWalletOrError() ?: return false
    val result = submitWalletTransaction(
        record,
        "Deepbook cancel",
        build = { sender ->
            client.buildDeepbookCancel(
                sender, environment.value.deepbook, bookId, orderId, baseType, quoteType
            )
        },
        formatFailure = { it }
    )
    return settleWalletTransaction(result)
}

// ---------------------------------------------------------------------------
// View functions (read-only)
// ---------------------------------------------------------------------------

suspend fun WalletViewModel.getBidCount(
    bookId: String,
    baseType: String,
    quoteType: String
): Int? = viewCount(bookId, baseType, quoteType, "get_bid_count")

suspend fun WalletViewModel.getAskCount(
    bookId: String,
    baseType: String,
    quoteType: String
): Int? = viewCount(bookId, baseType, quoteType, "get_ask_count")

private suspend fun WalletViewModel.viewCount(
    bookId: String,
    baseType: String,
    quoteType: String,
    function: String
): Int? = try {
    client.callViewFunction(
        environment.value.deepbook.packageId, DEEPBOOK_MODULE, function,
        listOf(baseType, quoteType),
        listOf(JsonPrimitive(bookId))
    )?.toViewULong()?.toInt()
} catch (_: Exception) {
    null
}

/**
 * Look up the shared `OrderBook` for a token pair from the on-chain
 * `GlobalOrderBookRegistry`. The lookup lives in the `registry` module
 * (since the deepbook/registry split) and returns `Option<address>`.
 */
suspend fun WalletViewModel.getBookAddress(
    registryId: String = environment.value.deepbook.registryId,
    baseType: String,
    quoteType: String
): String? = try {
    client.callViewFunction(
        environment.value.deepbook.packageId, DEEPBOOK_REGISTRY_MODULE, "get_book_address",
        listOf(baseType, quoteType),
        listOf(JsonPrimitive(registryId))
    )?.toViewAddress()
} catch (_: Exception) {
    null
}

/**
 * Candidate pairs to check on-chain. Extend this list as new pairs are deployed.
 * Each entry: (baseType, quoteType, baseDecimals, quoteDecimals)
 * Symbols are derived automatically from type tags.
 */
/**
 * Discover which trading pairs have live order books by querying the registry.
 * Returns only pairs that exist on-chain (book address is not null).
 */
suspend fun WalletViewModel.discoverDeepbookBooks(): List<DeepbookBookInfo> =
    environment.value.deepbook.pairs.mapNotNull { pair ->
        val bookId = getBookAddress(environment.value.deepbook.registryId, pair.baseType, pair.quoteType)
        val info = DeepbookBookInfo(
            baseType = pair.baseType,
            quoteType = pair.quoteType,
            baseSymbol = extractSymbol(pair.baseType),
            quoteSymbol = extractSymbol(pair.quoteType),
            baseDecimals = pair.baseDecimals,
            quoteDecimals = pair.quoteDecimals
        )
        if (!bookId.isNullOrBlank()) info.copy(bookId = bookId) else null
    }

/**
 * Fetch one side of the order book level-by-level. Each level needs four
 * view calls (id, price, remaining, maker) because a whole `LimitOrder`
 * struct would come back as raw BCS bytes. Rows are fetched concurrently
 * and a row that disappears mid-refresh (book mutated between calls) is
 * skipped rather than failing the whole refresh.
 */
suspend fun WalletViewModel.getDeepbookOrderLevels(
    bookId: String,
    isBid: Boolean,
    maxLevels: Int,
    baseType: String,
    quoteType: String
): List<DeepbookOrderLevel> {
    if (bookId.isBlank()) return emptyList()
    val side = if (isBid) "bid" else "ask"
    val count = (if (isBid) getBidCount(bookId, baseType, quoteType)
    else getAskCount(bookId, baseType, quoteType)) ?: return emptyList()

    return (0 until minOf(count, maxLevels)).mapNotNull { index ->
        val indexHex = client.u64ToHex(index.toULong())
        try {
            suspend fun view(function: String) = client.callViewFunction(
                environment.value.deepbook.packageId,
                DEEPBOOK_MODULE,
                function,
                listOf(baseType, quoteType),
                listOf(JsonPrimitive(bookId), JsonPrimitive(indexHex))
            )

            val id = view("get_${side}_id_at")?.toViewULong() ?: return@mapNotNull null
            val price = view("get_${side}_price_at")?.toViewULong() ?: return@mapNotNull null
            val remaining = view("get_${side}_remaining_at")?.toViewULong() ?: return@mapNotNull null
            val maker = view("get_${side}_maker_at")?.toViewAddress() ?: return@mapNotNull null
            DeepbookOrderLevel(orderId = id, price = price, remaining = remaining, maker = maker)
        } catch (_: Exception) {
            // Index fell off the book between the count fetch and this row.
            null
        }
    }
}
