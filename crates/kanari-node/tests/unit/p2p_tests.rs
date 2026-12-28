#[test]
fn p2p_sync_protocol_path_is_stable() {
    assert_eq!(crate::p2p::protocol::sync_protocol().as_ref(), "/kanari/sync/1");
}
