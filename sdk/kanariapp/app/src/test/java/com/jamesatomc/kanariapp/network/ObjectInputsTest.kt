package com.jamesatomc.kanariapp.network

import com.jamesatomc.kanariapp.network.models.KanariEnvironment
import com.jamesatomc.kanariapp.network.models.ObjectInfo
import com.jamesatomc.kanariapp.network.models.ObjectOwnerKind
import kotlinx.serialization.json.jsonObject
import kotlinx.serialization.json.jsonPrimitive
import org.junit.Assert.assertEquals
import org.junit.Test

class ObjectInputsTest {
    private val client = KanariClient(KanariEnvironment.dev)

    @Test
    fun sharedObjectInputUsesInitialSharedVersion() {
        val input = client.buildObjectInput(
            obj = ObjectInfo(
                id = "0x11",
                owner = "0x22",
                ownerKind = ObjectOwnerKind.Shared(initialSharedVersion = 1u),
                version = 9,
                digest = "current-digest"
            ),
            mutable = true
        )

        // Shared refs must carry `initial_shared_version` as the version while
        // still committing to the digest of the current object state.
        assertEquals(
            "1",
            input.getValue("object_ref").jsonObject.getValue("version").jsonPrimitive.content
        )
        assertEquals(
            "current-digest",
            input.getValue("object_ref").jsonObject.getValue("digest").jsonPrimitive.content
        )
    }

    @Test
    fun addressOwnedObjectInputKeepsCurrentVersion() {
        val input = client.buildObjectInput(
            obj = ObjectInfo(
                id = "0x11",
                owner = "0x22",
                ownerKind = ObjectOwnerKind.AddressOwner("0x22"),
                version = 9,
                digest = "current-digest"
            ),
            mutable = true
        )

        assertEquals(
            "9",
            input.getValue("object_ref").jsonObject.getValue("version").jsonPrimitive.content
        )
    }
}
