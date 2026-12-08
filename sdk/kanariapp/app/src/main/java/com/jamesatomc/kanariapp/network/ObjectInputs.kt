// Copyright (c) KanariNetwork, Inc.
// SPDX-License-Identifier: Apache-2.0

package com.jamesatomc.kanariapp.network

import com.jamesatomc.kanariapp.network.models.ObjectInfo
import com.jamesatomc.kanariapp.network.models.ObjectOwnerKind
import kotlinx.serialization.json.JsonObject
import kotlinx.serialization.json.JsonPrimitive
import kotlinx.serialization.json.buildJsonObject

internal suspend fun KanariClient.buildObjectInput(
    objectId: String,
    mutable: Boolean,
): JsonObject = buildObjectInput(obj = getObject(objectId), mutable = mutable)

internal fun KanariClient.buildObjectInput(
    obj: ObjectInfo,
    mutable: Boolean,
): JsonObject = buildJsonObject {
    val version = when (val owner = obj.ownerKind) {
        is ObjectOwnerKind.Shared -> JsonPrimitive(owner.initialSharedVersion)
        else -> JsonPrimitive(obj.version)
    }
    put("object_ref", buildJsonObject {
        put("object_id", JsonPrimitive(normalizeAddress(obj.id)))
        put("version", version)
        obj.digest?.takeIf { it.isNotBlank() }?.let { put("digest", JsonPrimitive(it)) }
    })
    when (val owner = obj.ownerKind) {
        // Rust Serde encodes Shared as an externally tagged struct variant:
        // {"Shared":{"initial_shared_version":N}} — a bare string is rejected.
        is ObjectOwnerKind.Shared -> put("owner", buildJsonObject {
            put("Shared", buildJsonObject {
                put("initial_shared_version", JsonPrimitive(owner.initialSharedVersion.toLong()))
            })
        })

        ObjectOwnerKind.Immutable -> put("owner", JsonPrimitive("Immutable"))
        is ObjectOwnerKind.AddressOwner -> put("owner", buildJsonObject {
            put("AddressOwner", JsonPrimitive(normalizeAddress(owner.address)))
        })

        is ObjectOwnerKind.ObjectOwner -> put("owner", buildJsonObject {
            put("ObjectOwner", JsonPrimitive(normalizeAddress(owner.objectId)))
        })

        null -> put("owner", buildJsonObject {
            put("AddressOwner", JsonPrimitive(normalizeAddress(obj.owner)))
        })
    }
    put("mutable", JsonPrimitive(mutable))
}
