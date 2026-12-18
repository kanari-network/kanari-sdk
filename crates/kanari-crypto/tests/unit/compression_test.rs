// Copyright (c) KanariNetwork, Inc.
// SPDX-License-Identifier: Apache-2.0

use super::*;

#[test]
fn test_compression_roundtrip() {
    let original = b"This is some test data that should compress well due to repetition. \
                     This is some test data that should compress well due to repetition.";

    let compressed = compress_data(original).unwrap();
    let decompressed = decompress_data(&compressed).unwrap();

    assert_eq!(decompressed, original);
    assert!(compressed.len() < original.len());
}

#[test]
fn test_compression_empty_roundtrip() {
    let compressed = compress_data(b"").unwrap();
    let decompressed = decompress_data(&compressed).unwrap();
    assert!(decompressed.is_empty());
}

#[test]
fn test_decompress_invalid_data_fails() {
    assert!(decompress_data(b"not valid zstd data").is_err());
}

#[test]
fn test_compression_roundtrip_binary() {
    let original: Vec<u8> = (0u8..=255).cycle().take(4096).collect();
    let compressed = compress_data(&original).unwrap();
    let decompressed = decompress_data(&compressed).unwrap();
    assert_eq!(decompressed, original);
}
