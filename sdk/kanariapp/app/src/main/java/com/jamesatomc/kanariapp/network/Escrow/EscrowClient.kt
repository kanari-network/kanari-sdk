// Copyright (c) KanariNetwork, Inc.
// SPDX-License-Identifier: Apache-2.0

package com.jamesatomc.kanariapp.network.escrow

import com.jamesatomc.kanariapp.network.DEFAULT_GAS_SETTINGS
import com.jamesatomc.kanariapp.network.GasSettings
import com.jamesatomc.kanariapp.network.KanariClient
import com.jamesatomc.kanariapp.network.bcsEncodeU64
import com.jamesatomc.kanariapp.network.PtbArg
import com.jamesatomc.kanariapp.network.PtbCommand
import com.jamesatomc.kanariapp.network.PtbMoveCall
import com.jamesatomc.kanariapp.network.ProgrammableTransactionData
import com.jamesatomc.kanariapp.network.models.EscrowDeployment
import com.jamesatomc.kanariapp.network.models.KanariEnvironment
import com.jamesatomc.kanariapp.network.models.ObjectInfo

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
    coin: ObjectInfo,
    tokenType: String,
    gas: GasSettings = DEFAULT_GAS_SETTINGS
): ProgrammableTransactionData {
    val commands = listOf(
        PtbCommand.MoveCall(
            PtbMoveCall(
                packageAddr = deployment.packageId,
                module = ESCROW_MODULE,
                function = "create_deal",
                typeArgs = listOf(tokenType),
                args = listOf(
                    PtbArg.Pure(bcsEncodeString(dealId)),
                    PtbArg.Pure(hexToBytes(normalizeAddress(sellerAddress)).map { it.toInt() and 0xFF }),
                    PtbArg.Pure(bcsEncodeU64(amount)),
                    PtbArg.Pure(bcsEncodeString(description)),
                    PtbArg.InputRef(0),
                ),
                objectInputs = listOf(ptbObjectInput(coin, mutable = true)),
            )
        )
    )
    return buildProgrammableTransaction(sender, commands, gas)
        ?: throw Exception("Failed to build escrow create deal: RPC returned no data")
}

suspend fun KanariClient.buildEscrowConfirmDelivery(
    sender: String,
    deployment: EscrowDeployment = KanariEnvironment.dev.escrow,
    dealObjectId: String,
    proofObjectId: String,
    coinType: String,
    gas: GasSettings = DEFAULT_GAS_SETTINGS
): ProgrammableTransactionData {
    val deal = getObject(dealObjectId)
    val proof = getObject(proofObjectId)
    val commands = listOf(
        PtbCommand.MoveCall(
            PtbMoveCall(
                packageAddr = deployment.packageId,
                module = ESCROW_MODULE,
                function = "confirm_delivery",
                typeArgs = listOf(coinType),
                args = listOf(PtbArg.InputRef(0), PtbArg.InputRef(1)),
                objectInputs = listOf(
                    ptbObjectInput(deal, mutable = true),
                    ptbObjectInput(proof, mutable = true),
                ),
            )
        )
    )
    return buildProgrammableTransaction(sender, commands, gas)
        ?: throw Exception("Failed to build escrow confirm delivery: RPC returned no data")
}

suspend fun KanariClient.buildEscrowReleaseFunds(
    sender: String,
    deployment: EscrowDeployment = KanariEnvironment.dev.escrow,
    dealObjectId: String,
    proofObjectId: String,
    coinType: String,
    gas: GasSettings = DEFAULT_GAS_SETTINGS
): ProgrammableTransactionData {
    val deal = getObject(dealObjectId)
    val proof = getObject(proofObjectId)
    val commands = listOf(
        PtbCommand.MoveCall(
            PtbMoveCall(
                packageAddr = deployment.packageId,
                module = ESCROW_MODULE,
                function = "release_funds",
                typeArgs = listOf(coinType),
                args = listOf(PtbArg.InputRef(0), PtbArg.InputRef(1)),
                objectInputs = listOf(
                    ptbObjectInput(deal, mutable = true),
                    ptbObjectInput(proof, mutable = true),
                ),
            )
        )
    )
    return buildProgrammableTransaction(sender, commands, gas)
        ?: throw Exception("Failed to build escrow release funds: RPC returned no data")
}

suspend fun KanariClient.buildEscrowRaiseDispute(
    sender: String,
    deployment: EscrowDeployment = KanariEnvironment.dev.escrow,
    dealObjectId: String,
    proofObjectId: String,
    reason: String,
    coinType: String,
    gas: GasSettings = DEFAULT_GAS_SETTINGS
): ProgrammableTransactionData {
    val deal = getObject(dealObjectId)
    val proof = getObject(proofObjectId)
    val commands = listOf(
        PtbCommand.MoveCall(
            PtbMoveCall(
                packageAddr = deployment.packageId,
                module = ESCROW_MODULE,
                function = "raise_dispute",
                typeArgs = listOf(coinType),
                args = listOf(
                    PtbArg.InputRef(0),
                    PtbArg.InputRef(1),
                    PtbArg.Pure(bcsEncodeString(reason)),
                ),
                objectInputs = listOf(
                    ptbObjectInput(deal, mutable = true),
                    ptbObjectInput(proof, mutable = true),
                ),
            )
        )
    )
    return buildProgrammableTransaction(sender, commands, gas)
        ?: throw Exception("Failed to build escrow raise dispute: RPC returned no data")
}
