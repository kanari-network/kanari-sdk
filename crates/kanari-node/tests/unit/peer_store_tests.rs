use super::*;
use kanari_types::error::KanariUnwrapExt;
use libp2p_core::{Multiaddr, PeerId};
use tempfile::TempDir;

#[test]
fn test_peer_store_save_load() {
    let temp_dir = TempDir::new().invariant("failed to create temp dir");
    let file_path = temp_dir.path().join("peers.bcs");

    let mut store = PeerStore::new(file_path.clone());
    let peer_id = PeerId::random();
    store.add_peer(peer_id, vec![]);
    store.save().invariant("failed to save peer store");

    let loaded = PeerStore::load(file_path).invariant("failed to load peer store");
    assert_eq!(loaded.peers.len(), 1);
}

#[test]
fn identify_addresses_replace_stale_entries() {
    let temp_dir = TempDir::new().invariant("failed to create temp dir");
    let mut store = PeerStore::new(temp_dir.path().join("peers.bcs"));
    let peer_id = PeerId::random();
    let first: Multiaddr = "/ip4/127.0.0.1/tcp/4001".parse().invariant("valid addr");
    let second: Multiaddr = "/ip4/127.0.0.1/tcp/4002".parse().invariant("valid addr");

    assert!(store.add_peer(peer_id, vec![first.clone()]));
    assert!(!store.add_peer(peer_id, vec![first.clone()]), "same set is a no-op");
    assert!(store.add_peer(peer_id, vec![second.clone()]));

    let addresses = &store.peers.get(&peer_id.to_string()).invariant("peer exists").addresses;
    assert_eq!(addresses, &vec![second.to_string()], "old address must be dropped");
}
