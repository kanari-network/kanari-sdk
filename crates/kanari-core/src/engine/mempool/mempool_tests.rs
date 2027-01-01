#[test]
fn zklogin_replay_guard_must_use_tagged_sender() {
    // The admission loop keeps both forms: `normalized_sender` for indexing
    // and `sender_address` for curve detection. Only the latter retains
    // `ZkLogin:`; parsing the normalized form silently skips the guard.
    let tagged = "ZkLogin:0x1234567890abcdef";
    let normalized = kanari_types::address::normalize_address(tagged);
    assert!(kanari_crypto::keys::KeyPair::parse_tagged_address(tagged).is_some());
    assert!(kanari_crypto::keys::KeyPair::parse_tagged_address(&normalized).is_none());
}
