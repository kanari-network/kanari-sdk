// Copyright (c) KanariNetwork, Inc.
// SPDX-License-Identifier: Apache-2.0

package com.jamesatomc.kanariapp.network.escrow

import com.jamesatomc.kanariapp.network.callViewFunction
import com.jamesatomc.kanariapp.network.activeWalletOrError
import com.jamesatomc.kanariapp.network.settleWalletTransaction
import com.jamesatomc.kanariapp.network.submitWalletProgrammableTransaction
import com.jamesatomc.kanariapp.network.toViewAddress
import com.jamesatomc.kanariapp.network.toViewULong
import com.jamesatomc.kanariapp.network.models.ObjectInfo
import com.jamesatomc.kanariapp.wallet.WalletViewModel
import kotlinx.serialization.json.JsonPrimitive
import kotlinx.coroutines.withContext
import kotlinx.coroutines.Dispatchers
import java.util.Locale
import kotlin.time.Duration.Companion.milliseconds

suspend fun WalletViewModel.confirmEscrowDelivery(
    dealObjectId: String,
    proofObjectId: String,
    coinType: String
): Boolean {
    val record = activeWalletOrError() ?: return false
    val result = submitWalletProgrammableTransaction(
        record,
        "Escrow confirm",
        build = { sender ->
            client.buildEscrowConfirmDelivery(
                sender, environment.value.escrow, dealObjectId, proofObjectId, coinType
            )
        },
        formatFailure = { mapTransferError(it) }
    )
    return settleWalletTransaction(result)
}

suspend fun WalletViewModel.releaseEscrowFunds(
    dealObjectId: String,
    proofObjectId: String,
    coinType: String
): Boolean {
    val record = activeWalletOrError() ?: return false
    val result = submitWalletProgrammableTransaction(
        record,
        "Escrow release",
        build = { sender ->
            client.buildEscrowReleaseFunds(
                sender, environment.value.escrow, dealObjectId, proofObjectId, coinType
            )
        },
        formatFailure = { mapTransferError(it) }
    )
    return settleWalletTransaction(result)
}

suspend fun WalletViewModel.raiseEscrowDispute(
    dealObjectId: String,
    proofObjectId: String,
    reason: String,
    coinType: String
): Boolean {
    val record = activeWalletOrError() ?: return false
    val result = submitWalletProgrammableTransaction(
        record,
        "Escrow dispute",
        build = { sender ->
            client.buildEscrowRaiseDispute(
                sender, environment.value.escrow, dealObjectId, proofObjectId, reason, coinType
            )
        },
        formatFailure = { mapTransferError(it) }
    )
    return settleWalletTransaction(result)
}

// ---------------------------------------------------------------------------
// View helpers (read-only)
// ---------------------------------------------------------------------------

suspend fun WalletViewModel.getEscrowDealState(
    dealObjectId: String,
    coinType: String
): Int = withContext(Dispatchers.IO) {
    try {
        val obj = client.getObject(dealObjectId)
        val effectiveCoin = extractCoinType(obj.getEffectiveType()) ?: coinType
        // Rely on view RPC arg inference (server resolves object IDs from args).
        client.callViewFunction(
            environment.value.escrow.packageId, ESCROW_MODULE, "get_state",
            listOf(effectiveCoin),
            listOf(JsonPrimitive(client.normalizeAddress(dealObjectId)))
        )?.toViewULong()?.toInt() ?: -1
    } catch (_: Exception) {
        -1
    }
}

suspend fun WalletViewModel.createEscrowDealAndGetId(
    dealId: String,
    sellerAddress: String,
    amount: Long,
    description: String,
    tokenType: String,
    coinObjectId: String = ""
): String? {
    val record = activeWalletOrError() ?: return null
    val result = submitWalletProgrammableTransaction(
        record,
        "Escrow create",
        build = { sender ->
            val coin = if (coinObjectId.isNotBlank()) {
                client.getObject(coinObjectId)
            } else {
                accountInfo.value?.ownedObjects.orEmpty()
                    .firstOrNull { it.getEffectiveType().contains(tokenType) }
                    ?: throw Exception("No coin found for $tokenType")
            }
            client.buildEscrowCreateDeal(
                sender,
                environment.value.escrow,
                dealId,
                sellerAddress,
                amount,
                description,
                coin,
                tokenType
            )
        },
        formatFailure = { mapTransferError(it) }
    ) ?: return null
    if (!settleWalletTransaction(result)) return null

    // Effects may not be populated on the first (pending) response; poll
    // until the transaction commits or its effects arrive, whichever comes
    // first. Immediate execution previews first and commits via checkpoint
    // production, which can take noticeably longer than a few seconds on a
    // busy node (the CLI waits up to 20s for the same transition).
    var effects = result.effects
    var dealChange =
        effects?.objectChanges?.firstOrNull {
            ((it.type ?: it.typeAlternative) ?: "").contains("EscrowDeal")
        }
    if (dealChange == null) {
        val deadline = System.currentTimeMillis() + 20_000
        while (System.currentTimeMillis() < deadline) {
            kotlinx.coroutines.delay(400.milliseconds)
            try {
                val txResp = client.rpcService.getTransaction(
                    com.jamesatomc.kanariapp.network.models.RpcRequest(
                        method = "kanari_getTransaction",
                        params = kotlinx.serialization.json.buildJsonObject {
                            put("hash", JsonPrimitive(result.hash))
                        }
                    )
                )
                val details = txResp.result ?: continue
                if (details.effects != null) {
                    effects = details.effects
                    dealChange = effects.objectChanges.firstOrNull {
                        ((it.type ?: it.typeAlternative) ?: "").contains("EscrowDeal")
                    }
                    if (dealChange != null) break
                }
                if (details.committed) break
            } catch (_: Exception) {
            }
        }
    }
    if (dealChange == null) {
        errorState.value =
            "Transaction submitted, but the created deal could not be located in its effects yet. Open the Manage tab to refresh your deals."
    }
    return dealChange?.objectRef?.objectId
}
// ---------------------------------------------------------------------------
// Auto-discovery of deals owned by a buyer (like kanari_pay getAllDeals)
// ---------------------------------------------------------------------------


private suspend fun WalletViewModel.fetchObjectsPaged(
    method: String,
    baseParams: kotlinx.serialization.json.JsonObject
): List<ObjectInfo> {
    val out = mutableListOf<ObjectInfo>()
    var cursor: String? = null
    do {
        val params = kotlinx.serialization.json.buildJsonObject {
            baseParams.forEach { (key, value) -> put(key, value) }
            put("limit", JsonPrimitive(1000))
            cursor?.let { put("cursor", JsonPrimitive(it)) }
        }
        val request = com.jamesatomc.kanariapp.network.models.RpcRequest(
            method = method,
            params = params
        )
        val response = if (method == "kanari_getOwnedObjects") {
            client.rpcService.getOwnedObjects(request)
        } else {
            client.rpcService.getObjects(request)
        }
        val page = response.result ?: break
        out += page.objects
        cursor = page.nextCursor
    } while (cursor != null)
    return out
}

private suspend fun WalletViewModel.ownedEscrowObjects(owner: String): List<ObjectInfo> {
    val byId = mutableMapOf<String, ObjectInfo>()
    fun addAll(list: List<ObjectInfo>) {
        for (obj in list) {
            if (obj.id.isNotEmpty()) byId[obj.id.lowercase()] = obj
        }
    }
    // The node now bounds every page: walk next_cursor instead of assuming
    // the whole index fits in one response.
    try {
        addAll(
            fetchObjectsPaged(
                "kanari_getOwnedObjects",
                kotlinx.serialization.json.buildJsonObject {
                    put("owner", JsonPrimitive(client.normalizeAddress(owner)))
                }
            )
        )
    } catch (_: Exception) {
    }
    try {
        addAll(
            fetchObjectsPaged(
                "kanari_getObjects",
                kotlinx.serialization.json.buildJsonObject {
                    put("owner", JsonPrimitive(client.normalizeAddress(owner)))
                }
            )
        )
    } catch (_: Exception) {
    }
    // Shared EscrowDeal/EscrowProof objects have no address owner. Include
    // the global object index; the type filter below keeps only Escrow data.
    try {
        addAll(
            fetchObjectsPaged(
                "kanari_getObjects",
                kotlinx.serialization.json.buildJsonObject { }
            )
        )
    } catch (_: Exception) {
    }
    return byId.values.toList()
}

private fun isEscrowDealType(type: String?): Boolean {
    return type != null && (type.contains("::escrow::EscrowDeal<") || type.contains("EscrowDeal<"))
}

private fun isEscrowProofType(type: String?): Boolean {
    return type != null && (type.contains("::escrow::EscrowProof") || type.contains("EscrowProof"))
}

private fun extractCoinType(objectType: String?): String? {
    if (objectType == null) return null
    val start = objectType.indexOf('<')
    val end = objectType.lastIndexOf('>')
    if (start == -1 || end == -1 || end <= start) return null
    val ct = objectType.substring(start + 1, end).trim()
    return ct.ifEmpty { null }
}

suspend fun WalletViewModel.getAllEscrowDeals(): List<Map<String, Any>> {
    val walletAddress = activeWallet.value?.address ?: return emptyList()
    val normalizedWallet = canonicalEscrowAddress(walletAddress) ?: return emptyList()
    val objects = ownedEscrowObjects(walletAddress)
    val dealObjects = objects.filter { isEscrowDealType(it.getEffectiveType()) }
    val proofObjects = objects.filter { isEscrowProofType(it.getEffectiveType()) }
    val result = mutableListOf<Map<String, Any>>()
    for (obj in dealObjects) {
        val coinType = extractCoinType(obj.getEffectiveType()).orEmpty().ifBlank {
            try {
                extractCoinType(client.getObject(obj.id).getEffectiveType()).orEmpty()
            } catch (_: Exception) {
                ""
            }
        }
        // Fetch current on-chain details through the reference-based getter.
        // EscrowDeal is shared, so the global index can contain other wallets'
        // objects; only display records where this wallet is a participant.
        val details = if (coinType.isNotBlank()) {
            try {
                getEscrowDealDetails(obj.id, coinType)
            } catch (_: Exception) {
                null
            }
        } else null
        val (buyer, seller, amount) = details ?: Triple("", "", 0UL)
        if (details != null &&
            normalizedWallet != canonicalEscrowAddress(buyer) &&
            normalizedWallet != canonicalEscrowAddress(seller)
        ) continue
        val state = if (coinType.isNotBlank()) {
            try {
                getEscrowDealState(obj.id, coinType)
            } catch (_: Exception) {
                -1
            }
        } else -1
        // Match the proof by the deal label stored inside the object data (kanari_pay parity).
        val dealLabel = decodeObjectDealLabel(obj)
        val proofId = (proofObjects.firstOrNull { decodeObjectDealLabel(it) == dealLabel && dealLabel != null }
            ?: proofObjects.firstOrNull())?.id ?: ""
        result.add(
            mapOf(
                "object_id" to obj.id,
                "coin_type" to coinType,
                "proof_id" to proofId,
                "state" to state,
                "buyer" to buyer,
                "seller" to seller,
                "amount" to amount
            )
        )
    }
    return result
}

private suspend fun WalletViewModel.getEscrowDealDetails(
    dealObjectId: String,
    coinType: String
): Triple<String, String, ULong>? {
    val obj = client.getObject(dealObjectId)
    val effectiveCoin = extractCoinType(obj.getEffectiveType()) ?: coinType
    // Rely on view RPC arg inference (server resolves object IDs from args).
    val result = client.callViewFunction(
        environment.value.escrow.packageId,
        ESCROW_MODULE,
        "get_deal_details",
        listOf(effectiveCoin),
        listOf(JsonPrimitive(client.normalizeAddress(dealObjectId)))
    ) as? kotlinx.serialization.json.JsonArray ?: return null
    if (result.size < 4) return null
    val buyer = result[1].toViewAddress() ?: return null
    val seller = result[2].toViewAddress() ?: return null
    val amount = result[3].toViewULong() ?: return null
    return Triple(buyer, seller, amount)
}

private fun canonicalEscrowAddress(address: String): String? {
    val hex = address.trim().removePrefix("0x").removePrefix("0X")
    if (hex.isEmpty() || hex.any { it.digitToIntOrNull(16) == null } || hex.length > 64) return null
    return hex.lowercase(Locale.US).padStart(64, '0')
}

private fun decodeObjectDealLabel(obj: ObjectInfo): String? {
    val data = obj.data
    if (data.size < 32) return null
    var offset = 32
    // Variable-length integer prefix, followed by the UTF-8 string.
    var len = 0
    var shift = 0
    var ok = false
    while (offset < data.size) {
        val b = data[offset++]
        len = len or ((b and 0x7f) shl shift)
        if ((b and 0x80) == 0) {
            ok = true; break
        }
        shift += 7
        if (shift > 28) return null
    }
    if (!ok || len < 0 || offset + len > data.size) return null
    val lit = IntArray(len) { i -> data[offset + i] }
    return lit.map { it.toByte() }.toByteArray().toString(Charsets.UTF_8)
}
