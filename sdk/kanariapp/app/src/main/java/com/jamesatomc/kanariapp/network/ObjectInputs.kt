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
    useInitialSharedVersion: Boolean = false,
): JsonObject = buildObjectInput(
    obj = getObject(objectId),
    mutable = mutable,
    includeEmptyDigest = includeEmptyDigest,
    useInitialSharedVersion = useInitialSharedVersion
)

internal fun KanariClient.buildObjectInput(
    obj: ObjectInfo,
    mutable: Boolean,
    includeEmptyDigest: Boolean = false,
    useInitialSharedVersion: Boolean = false,
): JsonObject = buildJsonObject {
    val version = when (val owner = obj.ownerKind) {
        is ObjectOwnerKind.Shared if useInitialSharedVersion ->
            JsonPrimitive(owner.initialSharedVersion)

        else -> JsonPrimitive(obj.version)
    }
    put("object_ref", buildJsonObject {
        put("object_id", JsonPrimitive(normalizeAddress(obj.id)))
        put("version", version)
        if (includeEmptyDigest || !obj.digest.isNullOrBlank()) {
            put("digest", JsonPrimitive(obj.digest ?: ""))
        }
    })
    when (val owner = obj.ownerKind) {
        // Rust serde encodes Shared as an externally tagged struct variant:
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
