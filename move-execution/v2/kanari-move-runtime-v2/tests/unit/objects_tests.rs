use super::normalize_object_type;

#[test]
fn object_type_matching_is_address_form_insensitive() {
    let short = normalize_object_type("0x2::authenticator_state::AuthenticatorState");
    let padded = normalize_object_type(
        "0x0000000000000000000000000000000000000000000000000000000000000002::authenticator_state::AuthenticatorState",
    );
    assert_eq!(short, padded);
    // Non-address types compare verbatim.
    assert_eq!(normalize_object_type("weird-type"), "weird-type");
    assert_eq!(
        normalize_object_type("0x2::coin::Coin<0x2::kanari::KANARI>"),
        normalize_object_type(
            "0x0000000000000000000000000000000000000000000000000000000000000002::coin::Coin<0x2::kanari::KANARI>"
        )
    );
}
