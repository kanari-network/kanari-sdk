// Copyright (c) KanariNetwork, Inc.
// SPDX-License-Identifier: Apache-2.0

@file:Suppress("SpellCheckingInspection")

package com.jamesatomc.kanariapp.network.deepbook

import com.jamesatomc.kanariapp.network.DEFAULT_GAS_SETTINGS
import com.jamesatomc.kanariapp.network.GasSettings
import com.jamesatomc.kanariapp.network.KanariClient
import com.jamesatomc.kanariapp.network.bcsEncodeU64
import com.jamesatomc.kanariapp.network.buildCallFunction
import com.jamesatomc.kanariapp.network.models.CallFunctionData
import com.jamesatomc.kanariapp.network.models.DeepbookDeployment
import com.jamesatomc.kanariapp.network.models.DeepbookTradeArgumentOrder
import com.jamesatomc.kanariapp.network.models.KanariEnvironment
import kotlinx.serialization.json.addAll
import kotlinx.serialization.json.buildJsonArray

const val DEEPBOOK_MODULE = "deepbook"
const val DEEPBOOK_REGISTRY_MODULE = "registry"

// ==================== DeepBook ====================
//
// All functions are extensions on [KanariClient] so they reuse its RPC
// service, address normalization, transaction prep and submission flow —
// the same path token transfers and NFT transfers go through.

/** BCS-encode an unsigned 8-bit integer as a single byte. */
private fun bcsEncodeU8(value: Int): List<Int> = listOf(value and 0xFF)

internal fun orderedTradeAmounts(
    price: ULong,
    quantity: ULong,
    order: DeepbookTradeArgumentOrder
): List<ULong> = when (order) {
    DeepbookTradeArgumentOrder.PRICE_THEN_QUANTITY -> listOf(price, quantity)
    DeepbookTradeArgumentOrder.QUANTITY_THEN_PRICE -> listOf(quantity, price)
}

/**
 * Build a `place_bid<Base, Quote>` call for the deepbook module.
 * Returns normalized [CallFunctionData] ready for signing and submission.
 *
 * No `object_inputs` block is sent: the node infers owner, version, digest
 * and mutability for every 32-byte arg at an object-parameter position from
 * the module bytecode (`infer_object_inputs`).
 */
suspend fun KanariClient.buildDeepbookBid(
    sender: String,
    deployment: DeepbookDeployment = KanariEnvironment.dev.deepbook,
    bookId: String,
    price: ULong,
    quantity: ULong,
    paymentCoinId: String,
    orderType: Int,
    baseType: String,
    quoteType: String,
    gas: GasSettings = DEFAULT_GAS_SETTINGS
): CallFunctionData {
    val normalizedBookId = normalizeAddress(bookId)
    val normalizedPaymentCoin = normalizeAddress(paymentCoinId)

    return buildCallFunction(
        sender = sender,
        packageId = deployment.packageId,
        module = DEEPBOOK_MODULE,
        function = "place_bid",
        typeArgs = listOf(baseType, quoteType),
        args = buildJsonArray {
            add(buildJsonArray { addAll(hexToBytes(normalizedBookId).map { it.toInt() and 0xFF }) })
            orderedTradeAmounts(price, quantity, deployment.tradeArgumentOrder).forEach { amount ->
                add(buildJsonArray { addAll(bcsEncodeU64(amount.toLong())) })
            }
            add(buildJsonArray { addAll(hexToBytes(normalizedPaymentCoin).map { it.toInt() and 0xFF }) })
            add(buildJsonArray { addAll(bcsEncodeU8(orderType)) })
        },
        gas = gas
    )
}

/**
 * Build a `place_ask<Base, Quote>` call for the deepbook module.
 */
suspend fun KanariClient.buildDeepbookAsk(
    sender: String,
    deployment: DeepbookDeployment = KanariEnvironment.dev.deepbook,
    bookId: String,
    price: ULong,
    quantity: ULong,
    baseCoinId: String,
    orderType: Int,
    baseType: String,
    quoteType: String,
    gas: GasSettings = DEFAULT_GAS_SETTINGS
): CallFunctionData {
    val normalizedBookId = normalizeAddress(bookId)
    val normalizedBaseCoin = normalizeAddress(baseCoinId)

    return buildCallFunction(
        sender = sender,
        packageId = deployment.packageId,
        module = DEEPBOOK_MODULE,
        function = "place_ask",
        typeArgs = listOf(baseType, quoteType),
        args = buildJsonArray {
            add(buildJsonArray { addAll(hexToBytes(normalizedBookId).map { it.toInt() and 0xFF }) })
            orderedTradeAmounts(price, quantity, deployment.tradeArgumentOrder).forEach { amount ->
                add(buildJsonArray { addAll(bcsEncodeU64(amount.toLong())) })
            }
            add(buildJsonArray { addAll(hexToBytes(normalizedBaseCoin).map { it.toInt() and 0xFF }) })
            add(buildJsonArray { addAll(bcsEncodeU8(orderType)) })
        },
        gas = gas
    )
}

/**
 * Build a `cancel_order<Base, Quote>` call for the deepbook module.
 */
suspend fun KanariClient.buildDeepbookCancel(
    sender: String,
    deployment: DeepbookDeployment = KanariEnvironment.dev.deepbook,
    bookId: String,
    orderId: ULong,
    baseType: String,
    quoteType: String,
    gas: GasSettings = DEFAULT_GAS_SETTINGS
): CallFunctionData {
    val normalizedBookId = normalizeAddress(bookId)

    return buildCallFunction(
        sender = sender,
        packageId = deployment.packageId,
        module = DEEPBOOK_MODULE,
        function = "cancel_order",
        typeArgs = listOf(baseType, quoteType),
        args = buildJsonArray {
            add(buildJsonArray { addAll(hexToBytes(normalizedBookId).map { it.toInt() and 0xFF }) })
            add(buildJsonArray { addAll(bcsEncodeU64(orderId.toLong())) })
        },
        gas = gas
    )
}
