package com.jamesatomc.kanariapp.ui.navigation

import org.junit.Assert.assertFalse
import org.junit.Assert.assertTrue
import org.junit.Test

class BackPressGateTest {
    @Test
    fun ignoresRepeatedBackPressesWithinInterval() {
        val gate = BackPressGate(intervalMillis = 500L)

        assertTrue(gate.shouldHandle(1_000L))
        assertFalse(gate.shouldHandle(1_200L))
        assertTrue(gate.shouldHandle(1_500L))
    }

    @Test
    fun acceptsFirstBackPress() {
        assertTrue(BackPressGate().shouldHandle(0L))
    }
}
