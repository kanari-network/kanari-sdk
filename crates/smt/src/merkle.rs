// Copyright (c) KanariNetwork, Inc.
// SPDX-License-Identifier: Apache-2.0

//! Transaction Merkle tree root computation using SMT hash functions.

use crate::hash::hash_node;

fn compute_merkle_root_arrays(mut current_level: Vec<[u8; 32]>) -> [u8; 32] {
    if current_level.is_empty() {
        return [0u8; 32];
    }

    while current_level.len() > 1 {
        let mut next_level = Vec::with_capacity(current_level.len().div_ceil(2));

        for chunk in current_level.chunks(2) {
            if chunk.len() == 2 {
                next_level.push(hash_node(&chunk[0], &chunk[1]));
            } else {
                next_level.push(chunk[0]);
            }
        }

        current_level = next_level;
    }

    current_level[0]
}

fn tx_hashes_to_arrays(tx_hashes: &[Vec<u8>]) -> Vec<[u8; 32]> {
    tx_hashes.iter().map(|hash| bytes_to_hash(hash)).collect()
}

fn bytes_to_hash(bytes: &[u8]) -> [u8; 32] {
    bytes.try_into().unwrap_or([0u8; 32])
}

/// Build a merkle tree from transaction hashes and return the merkle root
/// Uses the same Blake3 hashing as the SMT for consistency
pub fn compute_merkle_root(tx_hashes: &[Vec<u8>]) -> Vec<u8> {
    if tx_hashes.len() == 1 {
        return tx_hashes[0].clone();
    }

    compute_merkle_root_arrays(tx_hashes_to_arrays(tx_hashes)).to_vec()
}

#[cfg(test)]
mod tests {
    use crate::hash::digest;

    use super::*;

    #[test]
    fn test_empty_merkle_root() {
        let root = compute_merkle_root(&[]);
        assert_eq!(root.len(), 32);
        assert_eq!(root, vec![0u8; 32]);
    }

    #[test]
    fn test_single_tx_merkle_root() {
        let tx_hash = digest(b"tx1").to_vec();
        let root = compute_merkle_root(std::slice::from_ref(&tx_hash));
        assert_eq!(root, tx_hash);
    }

    #[test]
    fn test_two_tx_merkle_root() {
        let tx1: [u8; 32] = digest(b"tx1");
        let tx2: [u8; 32] = digest(b"tx2");
        let root = compute_merkle_root(&[tx1.to_vec(), tx2.to_vec()]);

        let expected = hash_node(&tx1, &tx2);
        assert_eq!(root, expected.to_vec());
    }

    #[test]
    fn test_three_tx_merkle_root() {
        let tx1: [u8; 32] = digest(b"tx1");
        let tx2: [u8; 32] = digest(b"tx2");
        let tx3: [u8; 32] = digest(b"tx3");

        let root = compute_merkle_root(&[tx1.to_vec(), tx2.to_vec(), tx3.to_vec()]);

        // Level 1: hash pairs, pass through odd
        let h12 = hash_node(&tx1, &tx2);
        let h3 = tx3; // pass through

        // Level 2: hash results
        let expected = hash_node(&h12, &h3);
        assert_eq!(root, expected.to_vec());
    }
}
