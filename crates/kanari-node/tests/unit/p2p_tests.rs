use proptest::prelude::*;

use super::{
    P2PMessage, PeerInfoMsg, decode_gossip_message, is_recovery_control_message, outbound_priority,
};

fn sample_peer_info() -> PeerInfoMsg {
    PeerInfoMsg {
        height: 0,
        peer_id: "peer".to_owned(),
        timestamp: 0,
        latest_checkpoint_hash: String::new(),
        latest_state_root: String::new(),
        total_transactions: 0,
    }
}

#[test]
fn transaction_gossip_outranks_peer_info() {
    assert!(
        outbound_priority(&P2PMessage::NewTransaction(b"tx".to_vec()))
            < outbound_priority(&P2PMessage::PeerInfo(sample_peer_info()))
    );
}

#[test]
fn no_gossip_message_bypasses_chaos_delay() {
    // Recovery traffic is pull-based RPC now; nothing on gossip is exempt.
    assert!(!is_recovery_control_message(&P2PMessage::NewTransaction(b"tx".to_vec())));
    assert!(!is_recovery_control_message(&P2PMessage::PeerInfo(sample_peer_info())));
}

#[test]
fn gossip_message_bcs_round_trips() {
    let message = P2PMessage::NewTransaction(b"transaction".to_vec());
    let encoded = bcs::to_bytes(&message).unwrap();
    let decoded = decode_gossip_message(&encoded).unwrap();
    assert!(
        matches!(decoded, P2PMessage::NewTransaction(ref data) if data.as_slice() == b"transaction")
    );
}

#[test]
fn oversized_declared_length_is_rejected_before_allocation() {
    // NewTransaction(Vec<u8>) with a declared length far beyond the payload:
    // BCS must reject it instead of allocating on the attacker's word.
    let payload = [0u8, 0x80, 0x80, 0x80, 0x80, 0x80, 0x80, 0x80, 0x80, 0x01];
    let decoded = decode_gossip_message(&payload);
    assert!(decoded.is_err(), "declared length beyond the payload must be rejected");
}

proptest! {
    #[test]
    fn arbitrary_gossip_input_never_panics(input in prop::collection::vec(any::<u8>(), 0..65_536)) {
        let _ = decode_gossip_message(&input);
    }
}
