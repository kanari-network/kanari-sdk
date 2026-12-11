package com.jamesatomc.kanariapp.network

import com.jamesatomc.kanariapp.network.models.KanariEnvironment
import com.jamesatomc.kanariapp.network.models.ObjectInfo
import com.jamesatomc.kanariapp.network.models.ObjectOwnerKind
import kotlinx.serialization.json.jsonArray
import kotlinx.serialization.json.jsonObject
import kotlinx.serialization.json.jsonPrimitive
import org.junit.Assert.assertEquals
import org.junit.Assert.assertTrue
import org.junit.Test

class PtbModelsTest {
    private val client = KanariClient(KanariEnvironment.dev)

    @Test
    fun moveCallCommandEncodesExternallyTaggedJson() {
        val input = client.ptbObjectInput(
            ObjectInfo(
                id = "0x11",
                owner = "0x22",
                ownerKind = ObjectOwnerKind.Shared(initialSharedVersion = 7u),
                version = 9,
                digest = "d",
            ),
            mutable = true,
        )
        val command = PtbCommand.MoveCall(
            PtbMoveCall(
                packageAddr = "0x2",
                module = "pay",
                function = "split_and_transfer",
                typeArgs = listOf("0x2::kanari::KANARI"),
                args = listOf(
                    PtbArg.CreatedObjectRef(command = 0, index = 1),
                    PtbArg.GasCoin,
                    PtbArg.Pure(listOf(1, 2, 3)),
                ),
                objectInputs = listOf(input),
            ),
        )

        val json = command.toJson().getValue("MoveCall").jsonObject
        assertEquals("0x2", json.getValue("package").jsonPrimitive.content)
        assertEquals("pay", json.getValue("module").jsonPrimitive.content)
        val args = json.getValue("args")
        assertEquals(
            "0",
            args.jsonArray[0].jsonObject.getValue("CreatedObject").jsonObject
                .getValue("command").jsonPrimitive.content,
        )
        assertEquals("GasCoin", args.jsonArray[1].jsonPrimitive.content)
        assertEquals(
            "3",
            args.jsonArray[2].jsonObject.getValue("Pure").jsonArray.size.toString(),
        )
        val objectInput = json.getValue("object_inputs").jsonArray[0].jsonObject
        assertEquals(
            "7",
            objectInput.getValue("object_ref").jsonObject.getValue("version").jsonPrimitive.content,
        )
    }

    @Test
    fun splitCoinsCommandEncodesNestedResultArgs() {
        val command = PtbCommand.SplitCoins(
            coin = PtbArg.InputRef(0),
            amounts = listOf(PtbArg.Pure(listOf(5))),
        )
        val json = command.toJson().getValue("SplitCoins").jsonObject
        assertEquals(
            "0",
            json.getValue("coin").jsonObject.getValue("Input").jsonPrimitive.content,
        )
        assertTrue(json.getValue("amounts").jsonArray.size == 1)
    }

    @Test
    fun signedBcsAssemblyAppendsLengthPrefixedSignature() {
        val txBcs = byteArrayOf(0x05, 0x01, 0x02)
        val signature = ByteArray(300) { 0xAB.toByte() }
        val hex = assembleSignedProgrammableBcsHex(txBcs, signature)
        // 300 as ULEB128 = 0xAC 0x02, then 300 signature bytes.
        assertTrue(hex.startsWith("0x050102ac02"))
        assertEquals(2 + (txBcs.size + 2 + signature.size) * 2, hex.length)
        assertTrue(hex.endsWith("abab"))
    }
}
