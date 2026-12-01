package com.jamesatomc.kanariapp.network.deepbook

import com.jamesatomc.kanariapp.network.models.KanariEnvironment
import org.junit.Assert.assertEquals
import org.junit.Test

class DeepbookClientTest {
    @Test
    fun currentDeploymentEncodesPriceBeforeQuantity() {
        val deployment = KanariEnvironment.dev.deepbook

        assertEquals(
            listOf(10uL, 100uL),
            orderedTradeAmounts(10uL, 100uL, deployment.tradeArgumentOrder)
        )
    }
}
