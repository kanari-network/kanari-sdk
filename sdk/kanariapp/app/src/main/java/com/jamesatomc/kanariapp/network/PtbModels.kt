// Copyright (c) KanariNetwork, Inc.
// SPDX-License-Identifier: Apache-2.0

package com.jamesatomc.kanariapp.network

import com.jamesatomc.kanariapp.network.models.GasPayment
import com.jamesatomc.kanariapp.network.models.ObjectInput
import com.jamesatomc.kanariapp.network.models.ObjectOwnerKind
import com.jamesatomc.kanariapp.network.models.PublishedModule
import kotlinx.serialization.SerialName
import kotlinx.serialization.Serializable
import kotlinx.serialization.json.JsonArray
import kotlinx.serialization.json.JsonElement
import kotlinx.serialization.json.JsonNull
import kotlinx.serialization.json.JsonPrimitive
import kotlinx.serialization.json.buildJsonArray
import kotlinx.serialization.json.buildJsonObject
import kotlinx.serialization.json.put

/**
 * Programmable transaction block (PTB) vocabulary mirroring
 * `kanari_types::transaction::{PtbArg, PtbCommand, PtbMoveCall}`.
 *
 * JSON encoding follows serde's externally-tagged enum representation —
 * the same shapes the RPC build endpoint parses into the Rust types.
 * Object inputs reuse the `ObjectInput` model and the exact object-input
 * JSON shape built by [KanariClient.buildObjectInput].
 */
sealed interface PtbArg {
    /** Raw BCS bytes for one positional argument. */
    data class Pure(val bytes: List<Int>) : PtbArg

    /** Object created by an earlier command (index into its created list). */
    data class CreatedObjectRef(val command: Int, val index: Int) : PtbArg

    /** `index`-th return value of an earlier command. */
    data class ResultRef(val command: Int, val index: Int) : PtbArg

    /** Element `index` of vector return value `result` of an earlier command. */
    data class NestedResultRef(val command: Int, val result: Int, val index: Int) : PtbArg

    /** Tx-level declared input by flattened declaration index. */
    data class InputRef(val index: Int) : PtbArg

    /** The transaction's gas payment coin. */
    data object GasCoin : PtbArg
}

data class PtbMoveCall(
    val packageAddr: String,
    val module: String,
    val function: String,
    val typeArgs: List<String> = emptyList(),
    val args: List<PtbArg>,
    val objectInputs: List<ObjectInput> = emptyList(),
)

sealed interface PtbCommand {
    data class MoveCall(val call: PtbMoveCall) : PtbCommand

    data class TransferObjects(
        val objects: List<PtbArg>,
        val address: PtbArg,
        val objectInputs: List<ObjectInput> = emptyList(),
    ) : PtbCommand

    data class SplitCoins(
        val coin: PtbArg,
        val amounts: List<PtbArg>,
        val objectInputs: List<ObjectInput> = emptyList(),
    ) : PtbCommand

    data class MergeCoins(
        val destination: PtbArg,
        val sources: List<PtbArg>,
        val objectInputs: List<ObjectInput> = emptyList(),
    ) : PtbCommand

    data class MakeMoveVec(
        val elements: List<PtbArg>,
        val objectInputs: List<ObjectInput> = emptyList(),
    ) : PtbCommand

    data class Publish(
        val modules: List<PublishedModule>,
        val dependencies: List<String> = emptyList(),
        val objectInputs: List<ObjectInput> = emptyList(),
    ) : PtbCommand

    data class Upgrade(
        val modules: List<PublishedModule>,
        val dependencies: List<String> = emptyList(),
        val objectInputs: List<ObjectInput> = emptyList(),
    ) : PtbCommand
}

/** Prepared PTB returned by `kanari_buildProgrammableTransaction`. */
@Serializable
data class ProgrammableTransactionData(
    val sender: String,
    val commands: List<JsonElement> = emptyList(),
    @SerialName("gas_payment") val gasPayment: GasPayment? = null,
    @SerialName("gas_limit") val gasLimit: ULong,
    @SerialName("gas_price") val gasPrice: ULong,
    @SerialName("transaction_bcs_hex") val transactionBcsHex: String,
    @SerialName("transaction_hash") val transactionHash: String? = null,
    @SerialName("execute_immediate") val executeImmediate: Boolean? = null,
)

internal fun PtbArg.toJson(): JsonElement = when (this) {
    is PtbArg.Pure -> buildJsonObject {
        put("Pure", JsonArray(bytes.map { JsonPrimitive(it) }))
    }
    is PtbArg.CreatedObjectRef -> buildJsonObject {
        put(
            "CreatedObject",
            buildJsonObject {
                put("command", command)
                put("index", index)
            },
        )
    }
    is PtbArg.ResultRef -> buildJsonObject {
        put(
            "Result",
            buildJsonObject {
                put("command", command)
                put("index", index)
            },
        )
    }
    is PtbArg.NestedResultRef -> buildJsonObject {
        put(
            "NestedResult",
            buildJsonObject {
                put("command", command)
                put("result", result)
                put("index", index)
            },
        )
    }
    is PtbArg.InputRef -> buildJsonObject { put("Input", index) }
    PtbArg.GasCoin -> JsonPrimitive("GasCoin")
}

internal fun ObjectInput.toPtbJson(): kotlinx.serialization.json.JsonObject {
    val input = this
    return buildJsonObject {
        put(
            "object_ref",
            buildJsonObject {
                put("object_id", JsonPrimitive(normalizeAddress(input.objectRef.objectId)))
                put("version", JsonPrimitive((input.objectRef.version ?: 0uL).toLong()))
                input.objectRef.digest?.takeIf { it.isNotBlank() }?.let {
                    put("digest", JsonPrimitive(it))
                }
            },
        )
        when (val owner = input.owner) {
            is ObjectOwnerKind.Shared -> put(
                "owner",
                buildJsonObject {
                    put(
                        "Shared",
                        buildJsonObject {
                            put("initial_shared_version", JsonPrimitive(owner.initialSharedVersion.toLong()))
                        },
                    )
                },
            )
            ObjectOwnerKind.Immutable -> put("owner", JsonPrimitive("Immutable"))
            is ObjectOwnerKind.AddressOwner -> put(
                "owner",
                buildJsonObject { put("AddressOwner", JsonPrimitive(normalizeAddress(owner.address))) },
            )
            is ObjectOwnerKind.ObjectOwner -> put(
                "owner",
                buildJsonObject { put("ObjectOwner", JsonPrimitive(normalizeAddress(owner.objectId))) },
            )
            null -> put("owner", JsonNull)
        }
        put("mutable", JsonPrimitive(input.mutable))
    }
}

private fun publishedModuleToJson(module: PublishedModule) = buildJsonObject {
    put("module_name", module.moduleName)
    put("module_bytes", JsonArray(module.moduleBytes.map { JsonPrimitive(it.toInt()) }))
}

internal fun PtbCommand.toJson(): kotlinx.serialization.json.JsonObject = when (this) {
    is PtbCommand.MoveCall -> buildJsonObject {
        put(
            "MoveCall",
            buildJsonObject {
                put("package", call.packageAddr)
                put("module", call.module)
                put("function", call.function)
                put("type_args", JsonArray(call.typeArgs.map { JsonPrimitive(it) }))
                put("args", JsonArray(call.args.map { it.toJson() }))
                put("object_inputs", JsonArray(call.objectInputs.map { it.toPtbJson() }))
            },
        )
    }
    is PtbCommand.TransferObjects -> buildJsonObject {
        put(
            "TransferObjects",
            buildJsonObject {
                put("objects", JsonArray(objects.map { it.toJson() }))
                put("address", address.toJson())
                put("object_inputs", JsonArray(objectInputs.map { it.toPtbJson() }))
            },
        )
    }
    is PtbCommand.SplitCoins -> buildJsonObject {
        put(
            "SplitCoins",
            buildJsonObject {
                put("coin", coin.toJson())
                put("amounts", JsonArray(amounts.map { it.toJson() }))
                put("object_inputs", JsonArray(objectInputs.map { it.toPtbJson() }))
            },
        )
    }
    is PtbCommand.MergeCoins -> buildJsonObject {
        put(
            "MergeCoins",
            buildJsonObject {
                put("destination", destination.toJson())
                put("sources", JsonArray(sources.map { it.toJson() }))
                put("object_inputs", JsonArray(objectInputs.map { it.toPtbJson() }))
            },
        )
    }
    is PtbCommand.MakeMoveVec -> buildJsonObject {
        put(
            "MakeMoveVec",
            buildJsonObject {
                put("elements", JsonArray(elements.map { it.toJson() }))
                put("object_inputs", JsonArray(objectInputs.map { it.toPtbJson() }))
            },
        )
    }
    is PtbCommand.Publish -> buildJsonObject {
        put(
            "Publish",
            buildJsonObject {
                put("modules", JsonArray(modules.map { publishedModuleToJson(it) }))
                put("dependencies", JsonArray(dependencies.map { JsonPrimitive(it) }))
                put("object_inputs", JsonArray(objectInputs.map { it.toPtbJson() }))
            },
        )
    }
    is PtbCommand.Upgrade -> buildJsonObject {
        put(
            "Upgrade",
            buildJsonObject {
                put("modules", JsonArray(modules.map { publishedModuleToJson(it) }))
                put("dependencies", JsonArray(dependencies.map { JsonPrimitive(it) }))
                put("object_inputs", JsonArray(objectInputs.map { it.toPtbJson() }))
            },
        )
    }
}

/**
 * Assemble the signed-transaction BCS hex expected by
 * `kanari_submitProgrammableTransaction`: the server-built unsigned
 * transaction BCS followed by the BCS `Vec<u8>` signature
 * (ULEB128 length prefix + raw signature bytes), mirroring Rust
 * `SignedTransaction { transaction, signature }` serialization.
 */
internal fun assembleSignedProgrammableBcsHex(txBcs: ByteArray, signature: ByteArray): String {
    val out = java.io.ByteArrayOutputStream()
    out.write(txBcs)
    var remaining = signature.size
    while (true) {
        var byte = remaining and 0x7F
        remaining = remaining ushr 7
        if (remaining != 0) {
            byte = byte or 0x80
            out.write(byte)
        } else {
            out.write(byte)
            break
        }
    }
    out.write(signature)
    return "0x" + out.toByteArray().joinToString("") { "%02x".format(it) }
}
