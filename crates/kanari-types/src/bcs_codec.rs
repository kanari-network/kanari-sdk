// Copyright (c) KanariNetwork, Inc.
// SPDX-License-Identifier: Apache-2.0

//! Shared BCS encoding helpers used by both `kanari-core` and the Move
//! runtime, so canonical BCS layouts (map ordering, ULEB128 lengths) are
//! implemented exactly once.

use anyhow::Result;
use std::cmp::Ordering;

/// Compare two byte-string keys by their BCS serialized form
/// (`uleb128(len) ++ key`), which is the canonical map-key ordering BCS
/// requires on the wire and enforces on decode.
#[must_use]
pub fn serialized_key_cmp(a: &[u8], b: &[u8]) -> Ordering {
    fn uleb_bytes(mut value: u64, out: &mut [u8; 10]) -> &[u8] {
        let mut index = 0;
        loop {
            let mut byte = (value & 0x7f) as u8;
            value >>= 7;
            if value != 0 {
                byte |= 0x80;
            }
            out[index] = byte;
            index += 1;
            if value == 0 {
                return &out[..index];
            }
        }
    }
    let mut encoded_a = [0u8; 10];
    let mut encoded_b = [0u8; 10];
    uleb_bytes(a.len() as u64, &mut encoded_a)
        .cmp(uleb_bytes(b.len() as u64, &mut encoded_b))
        .then_with(|| a.cmp(b))
}

/// Append the ULEB128 encoding of `value` to `out`.
pub fn write_uleb128(out: &mut Vec<u8>, value: u64) {
    let mut value = value;
    loop {
        let mut byte = (value & 0x7f) as u8;
        value >>= 7;
        if value != 0 {
            byte |= 0x80;
        }
        out.push(byte);
        if value == 0 {
            break;
        }
    }
}

/// Read a ULEB128 value at `offset`, returning `(value, next_offset)`.
/// Returns `None` on truncation or overflow.
#[must_use]
pub fn read_uleb128(data: &[u8], offset: usize) -> Option<(usize, usize)> {
    let mut cursor = offset;
    let mut value = 0usize;
    let mut shift = 0u32;
    loop {
        let byte = *data.get(cursor)?;
        cursor += 1;
        value |= usize::from(byte & 0x7f).checked_shl(shift)?;
        if byte & 0x80 == 0 {
            return Some((value, cursor));
        }
        shift = shift.checked_add(7)?;
        if shift >= usize::BITS {
            return None;
        }
    }
}

/// Encode byte-string/u64 entries as a BCS map.
///
/// Entries are sorted in place by serialized-key order (BCS canonical map
/// ordering) and de-duplicated by key, then encoded with the `bcs` crate so
/// the bytes are identical to `bcs::to_bytes` of the equivalent
/// `BTreeMap<Vec<u8>, u64>` — without building the map.
///
/// # Errors
///
/// Returns an error if BCS encoding of the entries fails.
pub fn encode_u64_map_entries(entries: &mut Vec<(Vec<u8>, u64)>) -> Result<Vec<u8>> {
    entries.sort_unstable_by(|a, b| serialized_key_cmp(&a.0, &b.0));
    entries.dedup_by(|a, b| a.0 == b.0);
    Ok(::bcs::to_bytes(entries.as_slice())?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    #[test]
    fn serialized_key_order_matches_bcs_map_order() {
        // Serialized forms start with the length prefix, so the shorter
        // "owner:0x1" (0x09) sorts before "module:..." (0x12) and
        // "object:..." (0x49), regardless of content order.
        assert_eq!(serialized_key_cmp(b"owner:0x1", b"module:0x1:address"), Ordering::Less);
        // "object:0x00" serializes with length 10 < 18 for the module key.
        assert_eq!(serialized_key_cmp(b"module:0x1:address", b"object:0x00"), Ordering::Greater);
        assert_eq!(serialized_key_cmp(b"object:0x00", b"object:0x00"), Ordering::Equal);
    }

    #[test]
    fn encode_u64_map_entries_matches_btree_map_bytes() {
        let mut entries: Vec<(Vec<u8>, u64)> = vec![
            (b"object:0xabc".to_vec(), 3),
            (b"owner:0x1".to_vec(), 1),
            (b"module:0x1:address".to_vec(), 2),
            (b"owner:0x1".to_vec(), 1),
        ];
        let encoded = encode_u64_map_entries(&mut entries).unwrap();
        let expected_map: BTreeMap<Vec<u8>, u64> = entries.iter().cloned().collect();
        assert_eq!(encoded, ::bcs::to_bytes(&expected_map).unwrap());
        let decoded: BTreeMap<Vec<u8>, u64> = ::bcs::from_bytes(&encoded).unwrap();
        assert_eq!(decoded, expected_map);
        assert_eq!(decoded.len(), 3, "duplicate keys must be de-duplicated");
    }

    #[test]
    fn uleb128_round_trip_and_rejection() {
        for value in [0u64, 1, 127, 128, 300, 16_384, u64::MAX] {
            let mut encoded = Vec::new();
            write_uleb128(&mut encoded, value);
            let (decoded, next) = read_uleb128(&encoded, 0).unwrap();
            assert_eq!(decoded as u64, value);
            assert_eq!(next, encoded.len());
        }
        assert_eq!(read_uleb128(&[0x80], 0), None, "truncated");
        assert_eq!(read_uleb128(&[], 0), None);
        let overflow = [0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0x01];
        assert_eq!(read_uleb128(&overflow, 0), None, "overflow");
    }
}
