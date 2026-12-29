// Copyright (c) KanariNetwork, Inc.
// SPDX-License-Identifier: Apache-2.0

//! Data decompression for legacy compressed wallet payloads.
//!
//! Current writers store plaintext payloads (encrypted, uncompressed);
//! this reader remains so older compressed wallet files still load. The
//! former `compress_data` writer had no remaining callers.

use std::io;
use zstd::bulk::decompress;

/// Decompress data that was compressed with zstd
pub fn decompress_data(data: &[u8]) -> Result<Vec<u8>, io::Error> {
    // 100MB maximum size limit to prevent decompression bombs
    // This allows for reasonable compression ratios (100:1) for text data
    const MAX_DECOMPRESSED_SIZE: usize = 100 * 1024 * 1024; // 100MB
    const MAX_COMPRESSION_RATIO: usize = 100; // More conservative ratio

    let decompressed = decompress(data, MAX_DECOMPRESSED_SIZE)
        .map_err(|e| io::Error::other(format!("Decompression error: {}", e)))?;

    // Verify decompression ratio is reasonable (max 100:1 instead of 1000:1)
    if !data.is_empty() && decompressed.len() / data.len() > MAX_COMPRESSION_RATIO {
        return Err(io::Error::other(
            "Suspicious decompression ratio detected - possible decompression bomb",
        ));
    }

    Ok(decompressed)
}

#[cfg(test)]
#[path = "../tests/unit/compression_test.rs"]
mod tests;
