// Copyright (c) KanariNetwork, Inc.
// SPDX-License-Identifier: Apache-2.0

package com.jamesatomc.kanariapp.network

import com.jamesatomc.kanariapp.network.models.ObjectInfo
import com.jamesatomc.kanariapp.network.models.ObjectOwnerKind
import kotlinx.serialization.json.JsonObject
import kotlinx.serialization.json.JsonPrimitive
import kotlinx.serialization.json.buildJsonObject
import kotlinx.serialization.json.put

internal suspend fun KanariClient.buildObjectInput(
    objectId: String,
    mutable: Boolean,
    includeEmptyDigest: Boolean = false,
): JsonObject = buildObjectInput(
    obj = getObject(objectId),
    mutable = mutable,
    includeEmptyDigest = includeEmptyDigest
)

internal fun KanariClient.buildObjectInput(
    obj: ObjectInfo,
    mutable: Boolean,
    includeEmptyDigest: Boolean = false,
): JsonObject = buildJsonObject {
    put("object_ref", buildJsonObject {
        put("object_id", JsonPrimitive(normalizeAddress(obj.id)))
        put("version", JsonPrimitive(obj.version))
        if (includeEmptyDigest || !obj.digest.isNullOrBlank()) {
            put("digest", JsonPrimitive(obj.digest ?: ""))
        }
    })
    when (val owner = obj.ownerKind) {
        ObjectOwnerKind.Shared -> put("owner", JsonPrimitive("Shared"))
        ObjectOwnerKind.Immutable -> put("owner", JsonPrimitive("Immutable"))
        is ObjectOwnerKind.AddressOwner -> put("owner", buildJsonObject {
            put("AddressOwner", JsonPrimitive(normalizeAddress(owner.address)))
        })

        null -> put("owner", buildJsonObject {
            put("AddressOwner", JsonPrimitive(normalizeAddress(obj.owner)))
        })
    }
    put("mutable", JsonPrimitive(mutable))
}
