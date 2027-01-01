use super::strict_guard_required;

#[test]
fn strict_guard_required_defaults_by_network() {
    assert!(!strict_guard_required("local"));
    assert!(!strict_guard_required("test"));
    assert!(strict_guard_required("mainnet"));
    assert!(strict_guard_required("testnet"));
    assert!(strict_guard_required("devnet"));
}
