package com.jamesatomc.kanariapp.ui.screens

import com.jamesatomc.kanariapp.network.models.AccountInfo
import com.jamesatomc.kanariapp.network.models.ObjectInfo
import com.jamesatomc.kanariapp.network.models.TokenBalance
import org.junit.Assert.assertEquals
import org.junit.Test

class MaxSpendableAmountTest {
    @Test
    fun usdMaxKeepsTheWholeSeparateGasCoinWhenNativeGasIsUnavailable() {
        val usdBalance = 4_600_000L
        val account = AccountInfo(
            ownedObjects = listOf(
                coin("0x1", USD, 600_000uL),
                coin("0x2", USD, 4_000_000uL),
                coin("0x3", KANARI, 99_900uL),
            )
        )

        assertEquals(4_000_000L, maxSpendableAmount(token(USD, "USD", usdBalance), account))
    }

    @Test
    fun usdMaxCanSpendAllTokensWhenANativeGasCoinIsAvailable() {
        val usdBalance = 4_000_000L
        val account = AccountInfo(
            ownedObjects = listOf(
                coin("0x1", USD, 4_000_000uL),
                coin("0x2", KANARI, 100_000uL),
            )
        )

        assertEquals(usdBalance, maxSpendableAmount(token(USD, "USD", usdBalance), account))
    }

    @Test
    fun maxIsZeroWhenNoSeparateEligibleGasCoinExists() {
        val account = AccountInfo(
            ownedObjects = listOf(
                coin("0x1", USD, 99_999uL),
                coin("0x2", KANARI, 99_900uL),
            )
        )

        assertEquals(0L, maxSpendableAmount(token(USD, "USD", 99_999L), account))
    }

    private fun token(type: String, symbol: String, amount: Long) =
        TokenBalance(tokenType = type, symbol = symbol, amount = amount, decimals = 6)

    private fun coin(id: String, tokenType: String, balance: ULong): ObjectInfo {
        val data = MutableList(40) { 0 }
        repeat(8) { index ->
            data[32 + index] = ((balance shr (index * 8)) and 0xffuL).toInt()
        }
        return ObjectInfo(
            id = id,
            owner = "0xa",
            type = "0x2::coin::Coin<$tokenType>",
            data = data,
        )
    }

    private companion object {
        const val KANARI = "0x2::kanari::KANARI"
        const val USD = "0x2::usd::USD"
    }
}
