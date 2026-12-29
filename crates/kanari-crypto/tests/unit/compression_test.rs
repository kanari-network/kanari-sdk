// Copyright (c) KanariNetwork, Inc.
// SPDX-License-Identifier: Apache-2.0

use super::*;

/// Fixture builder: legacy payloads were produced with zstd level 10.
/// Production writers no longer compress; this only constructs inputs
/// for the decompression reader.
fn legacy_compress(data: &[u8]) -> Vec<u8> {
    zstd::bulk::compress(data, 10).unwrap()
}

#[test]
fn test_decompress_roundtrip() {
    let original = b"This is some test data that should compress well due to repetition. \
                     This is some test data that should compress well due to repetition.";

    let compressed = legacy_compress(original);
    let decompressed = decompress_data(&compressed).unwrap();

    assert_eq!(decompressed, original);
    assert!(compressed.len() < original.len());
}

#[test]
fn test_decompress_empty_roundtrip() {
    let compressed = legacy_compress(b"");
    let decompressed = decompress_data(&compressed).unwrap();
    assert!(decompressed.is_empty());
}

#[test]
fn test_decompress_invalid_data_fails() {
    assert!(decompress_data(b"not valid zstd data").is_err());
}

#[test]
fn test_decompress_binary_roundtrip() {
    let original: Vec<u8> = (0u8..=255).cycle().take(4096).collect();
    let compressed = legacy_compress(&original);
    let decompressed = decompress_data(&compressed).unwrap();
    assert_eq!(decompressed, original);
}
