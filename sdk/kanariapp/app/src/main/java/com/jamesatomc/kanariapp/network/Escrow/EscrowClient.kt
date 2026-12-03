// Copyright (c) KanariNetwork, Inc.
// SPDX-License-Identifier: Apache-2.0

package com.jamesatomc.kanariapp.network.escrow

import com.jamesatomc.kanariapp.network.DEFAULT_GAS_SETTINGS
import com.jamesatomc.kanariapp.network.GasSettings
import com.jamesatomc.kanariapp.network.KanariClient
import com.jamesatomc.kanariapp.network.bcsEncodeU64
import com.jamesatomc.kanariapp.network.buildCallFunction
import com.jamesatomc.kanariapp.network.buildObjectInput
import com.jamesatomc.kanariapp.network.models.CallFunctionData
import com.jamesatomc.kanariapp.network.models.EscrowDeployment
import com.jamesatomc.kanariapp.network.models.KanariEnvironment
import kotlinx.serialization.json.addAll
import kotlinx.serialization.json.buildJsonArray

internal const val ESCROW_MODULE = "escrow"

private fun bcsEncodeString(value: String): List<Int> {
    val bytes = value.toByteArray(Charsets.UTF_8)
    val out = mutableListOf<Int>()
    var len = bytes.size
    while (true) {
        var b = (len and 0x7F)
        len = len shr 7
        if (len != 0) b = b or 0x80
        out.add(b)
        if (len == 0) break
    }
    bytes.forEach { out.add(it.toInt() and 0xFF) }
    return out
}

suspend fun KanariClient.buildEscrowCreateDeal(
    sender: String,
    deployment: EscrowDeployment = KanariEnvironment.dev.escrow,
    dealId: String,
    sellerAddress: String,
    amount: Long,
    description: String,
    coinObjectId: String,
    tokenType: String,
    gas: GasSettings = DEFAULT_GAS_SETTINGS
): CallFunctionData {
    // Use the reference-based entry point and declare the coin as an explicit
    // mutable input so its lock mutation is part of the transaction effects.
    return buildCallFunction(
        sender = sender,
        packageId = deployment.packageId,
        module = ESCROW_MODULE,
        function = "create_deal",
        typeArgs = listOf(tokenType),
        args = buildJsonArray {
            add(buildJsonArray { addAll(bcsEncodeString(dealId)) })
            add(buildJsonArray { addAll(hexToBytes(normalizeAddress(sellerAddress)).map { it.toInt() and 0xFF }) })
            add(buildJsonArray { addAll(bcsEncodeU64(amount)) })
            add(buildJsonArray { addAll(bcsEncodeString(description)) })
            add(buildJsonArray { addAll(hexToBytes(normalizeAddress(coinObjectId)).map { it.toInt() and 0xFF }) })
        },
        gas = gas,
        objectInputs = buildJsonArray {
            add(buildObjectInput(coinObjectId, mutable = true, useInitialSharedVersion = true))
        }
    )
}

suspend fun KanariClient.buildEscrowConfirmDelivery(
    sender: String,
    deployment: EscrowDeployment = KanariEnvironment.dev.escrow,
    dealObjectId: String,
    proofObjectId: String,
    coinType: String,
    gas: GasSettings = DEFAULT_GAS_SETTINGS
): CallFunctionData {
    return buildCallFunction(
        sender = sender,
        packageId = deployment.packageId,
        module = ESCROW_MODULE,
        function = "confirm_delivery",
        typeArgs = listOf(coinType),
        args = buildJsonArray {
            add(buildJsonArray { addAll(hexToBytes(normalizeAddress(dealObjectId)).map { it.toInt() and 0xFF }) })
            add(buildJsonArray { addAll(hexToBytes(normalizeAddress(proofObjectId)).map { it.toInt() and 0xFF }) })
        },
        gas = gas,
        objectInputs = buildJsonArray {
            add(buildObjectInput(dealObjectId, mutable = true, useInitialSharedVersion = true))
            add(buildObjectInput(proofObjectId, mutable = true, useInitialSharedVersion = true))
        }
    )
}

suspend fun KanariClient.buildEscrowReleaseFunds(
    sender: String,
    deployment: EscrowDeployment = KanariEnvironment.dev.escrow,
    dealObjectId: String,
    proofObjectId: String,
    coinType: String,
    gas: GasSettings = DEFAULT_GAS_SETTINGS
): CallFunctionData {
    return buildCallFunction(
        sender = sender,
        packageId = deployment.packageId,
        module = ESCROW_MODULE,
        function = "release_funds",
        typeArgs = listOf(coinType),
        args = buildJsonArray {
            add(buildJsonArray { addAll(hexToBytes(normalizeAddress(dealObjectId)).map { it.toInt() and 0xFF }) })
            add(buildJsonArray { addAll(hexToBytes(normalizeAddress(proofObjectId)).map { it.toInt() and 0xFF }) })
        },
        gas = gas,
        objectInputs = buildJsonArray {
            add(buildObjectInput(dealObjectId, mutable = true, useInitialSharedVersion = true))
            add(buildObjectInput(proofObjectId, mutable = true, useInitialSharedVersion = true))
        }
    )
}

suspend fun KanariClient.buildEscrowRaiseDispute(
    sender: String,
    deployment: EscrowDeployment = KanariEnvironment.dev.escrow,
    dealObjectId: String,
    proofObjectId: String,
    reason: String,
    coinType: String,
    gas: GasSettings = DEFAULT_GAS_SETTINGS
): CallFunctionData {
    return buildCallFunction(
        sender = sender,
        packageId = deployment.packageId,
        module = ESCROW_MODULE,
        function = "raise_dispute",
        typeArgs = listOf(coinType),
        args = buildJsonArray {
            add(buildJsonArray { addAll(hexToBytes(normalizeAddress(dealObjectId)).map { it.toInt() and 0xFF }) })
            add(buildJsonArray { addAll(hexToBytes(normalizeAddress(proofObjectId)).map { it.toInt() and 0xFF }) })
            add(buildJsonArray { addAll(bcsEncodeString(reason)) })
        },
        gas = gas,
        objectInputs = buildJsonArray {
            add(buildObjectInput(dealObjectId, mutable = true, useInitialSharedVersion = true))
            add(buildObjectInput(proofObjectId, mutable = true, useInitialSharedVersion = true))
        }
    )
}
