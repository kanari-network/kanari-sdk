// Copyright (c) KanariNetwork, Inc.
// SPDX-License-Identifier: Apache-2.0

@file:Suppress("SpellCheckingInspection")

package com.jamesatomc.kanariapp.network

import com.jamesatomc.kanariapp.network.models.RpcRequest
import kotlinx.serialization.json.JsonArray
import kotlinx.serialization.json.JsonElement
import kotlinx.serialization.json.JsonObject
import kotlinx.serialization.json.JsonPrimitive
import kotlinx.serialization.json.add
import kotlinx.serialization.json.buildJsonArray
import kotlinx.serialization.json.buildJsonObject
import kotlinx.serialization.json.intOrNull
import kotlinx.serialization.json.longOrNull
import kotlinx.serialization.json.put

/**
 * Read-only view call. Object ids in [args] may be plain hex strings — the
 * server decodes them and resolves them to objects at object-parameter
 * positions from the module bytecode.
 *
 * Unlike every other RPC method (which takes the labeled param object
 * directly), `kanari_viewFunction` requires `params` as a one-element
 * array — and wraps the value as `{"status","action":"view","result":…}`.
 * Both are normalized here so callers receive the bare Move result.
 */
internal suspend fun KanariClient.callViewFunction(
    packageName: String,
    moduleName: String,
    functionName: String,
    typeArgs: List<String> = emptyList(),
    args: List<JsonElement> = emptyList(),
    objectInputs: List<JsonObject> = emptyList()
): JsonElement? {
    val request = RpcRequest(
        method = "kanari_viewFunction",
        params = buildJsonArray {
            add(buildJsonObject {
                put("package", packageName)
                put("module", moduleName)
                put("function", functionName)
                put("type_args", buildJsonArray { typeArgs.forEach { add(normalizeTokenType(it)) } })
                put("args", buildJsonArray { args.forEach { add(it) } })
                if (objectInputs.isNotEmpty()) {
                    put("object_inputs", buildJsonArray { objectInputs.forEach { add(it) } })
                }
            })
        }
    )
    val response = rpcService.call(request)
    if (response.error != null) throw Exception(response.error.message)
    val result = response.result ?: return null
    if (result is JsonObject) {
        val action = result["action"]
        if (action is JsonPrimitive && action.content == "view") return result["result"]
    }
    return result
}

/** u64 view results arrive as a JSON number; tolerate string forms too. */
internal fun JsonElement?.toViewULong(): ULong? = when (this) {
    is JsonPrimitive -> longOrNull?.toULong() ?: content.trim().removePrefix("0x").toULongOrNull()
    is JsonArray -> firstOrNull()?.toViewULong()
    else -> null
}

/**
 * Decode an `Option<address>` / `address` view result. The fast result
 * serializer emits BCS bytes for `Option`: `Some(addr)` is 33 bytes → a JSON
 * array `[1, b0..b31]`, `None` is a single `0` byte → JSON number `0`
 * (never an address — numbers are rejected below). A plain `address` comes
 * back as a `"0x…"` hex string.
 */
internal fun JsonElement?.toViewAddress(): String? = when (this) {
    is JsonPrimitive -> {
        if (isString) {
            val hex = content.removePrefix("0x").removePrefix("0X")
            if (hex.length in 1..64 && hex.all { it.isDigit() || it in "abcdefABCDEF" }) {
                "0x${hex.lowercase().padStart(64, '0')}"
            } else null
        } else null
    }

    is JsonArray -> {
        if (size == 33 && (firstOrNull() as? JsonPrimitive)?.longOrNull == 1L) {
            val hex = drop(1).joinToString("") { byte ->
                (byte as? JsonPrimitive)?.intOrNull
                    ?.let { it.toString(16).padStart(2, '0') }
                    ?: error("Bad address byte in view result")
            }
            "0x$hex"
        } else null
    }

    else -> null
}
