// Copyright (c) KanariNetwork, Inc.
// SPDX-License-Identifier: Apache-2.0

package com.jamesatomc.kanariapp.network

import com.jamesatomc.kanariapp.network.models.CallFunctionData
import com.jamesatomc.kanariapp.network.models.RpcRequest
import kotlinx.serialization.json.JsonArray
import kotlinx.serialization.json.add
import kotlinx.serialization.json.buildJsonArray
import kotlinx.serialization.json.buildJsonObject
import kotlinx.serialization.json.put

internal suspend fun KanariClient.buildCallFunction(
    sender: String,
    packageId: String,
    module: String,
    function: String,
    typeArgs: List<String>,
    args: JsonArray,
    gas: GasSettings = DEFAULT_GAS_SETTINGS,
    objectInputs: JsonArray? = null
): CallFunctionData {
    val request = RpcRequest(
        method = "kanari_buildCallFunction",
        params = buildJsonObject {
            put("sender", normalizeAddress(sender))
            put("package", normalizeAddress(packageId))
            put("module", module)
            put("function", function)
            put("type_args", buildJsonArray {
                typeArgs.forEach { add(normalizeTokenType(it)) }
            })
            put("args", args)
            if (objectInputs != null) put("object_inputs", objectInputs)
            putGasSettings(gas)
            put("execute_immediate", true)
        }
    )
    val response = rpcService.buildCallFunction(request)
    if (response.error != null) throw Exception(response.error.message)
    return response.result ?: throw Exception("Empty build response for $function")
}
