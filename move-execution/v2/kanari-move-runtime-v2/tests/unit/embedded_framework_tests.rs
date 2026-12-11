use super::*;

#[test]
fn embedded_kanari_framework_is_nonempty_and_address_bound() {
    let modules = load_embedded_kanari_system_modules().unwrap();
    assert!(!modules.is_empty());
    let expected = AccountAddress::from_hex_literal(KanariAddress::KANARI_SYSTEM_ADDRESS).unwrap();
    assert!(modules.iter().all(|module| *module.module_id.address() == expected));
}

#[test]
fn embedded_kanari_governance_is_nonempty_and_address_bound() {
    let modules = load_embedded_kanari_governance_modules().unwrap();
    assert!(!modules.is_empty());
    let expected =
        AccountAddress::from_hex_literal(KanariAddress::KANARI_GOVERNANCE_ADDRESS).unwrap();
    assert!(modules.iter().all(|module| *module.module_id.address() == expected));
}
