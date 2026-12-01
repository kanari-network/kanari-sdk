// Copyright (c) KanariNetwork, Inc.
// SPDX-License-Identifier: Apache-2.0

package com.jamesatomc.kanariapp.network

import java.nio.ByteBuffer
import java.nio.ByteOrder

internal fun u64ToLittleEndianBytes(value: ULong): ByteArray =
    ByteBuffer.allocate(8)
        .order(ByteOrder.LITTLE_ENDIAN)
        .putLong(value.toLong())
        .array()

internal fun bcsEncodeU64(value: Long): List<Int> =
    u64ToLittleEndianBytes(value.toULong()).map { it.toInt() and 0xFF }
