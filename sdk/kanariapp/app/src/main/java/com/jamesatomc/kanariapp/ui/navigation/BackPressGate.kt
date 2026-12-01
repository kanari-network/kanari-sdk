package com.jamesatomc.kanariapp.ui.navigation

internal class BackPressGate(
    private val intervalMillis: Long = 500L
) {
    private var lastAcceptedAt: Long? = null

    fun shouldHandle(nowMillis: Long): Boolean {
        val previous = lastAcceptedAt
        if (previous != null && nowMillis - previous < intervalMillis) return false

        lastAcceptedAt = nowMillis
        return true
    }
}
