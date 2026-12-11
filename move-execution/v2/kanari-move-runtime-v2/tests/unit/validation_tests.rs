use super::*;

#[test]
fn test_validate_empty_function_name() {
    assert!(validate_function_name("").is_err());
}

#[test]
fn test_validate_long_function_name() {
    let long = "a".repeat(MAX_FUNCTION_NAME_LENGTH + 1);
    assert!(validate_function_name(&long).is_err());
}

#[test]
fn test_validate_gas_overflow() {
    assert!(validate_gas_info(u64::MAX, 2).is_err());
}

#[test]
fn test_validate_too_many_type_args() {
    let too_many: Vec<TypeTag> = vec![TypeTag::Bool; MAX_TYPE_ARGS + 1];
    assert!(validate_type_tags(&too_many).is_err());
}

#[test]
fn test_validate_too_many_args() {
    let too_many: Vec<Vec<u8>> = vec![vec![1u8]; MAX_ARGS + 1];
    assert!(validate_args(&too_many).is_err());
}

#[test]
fn test_validated_gas_info() {
    let result = ValidatedGasInfo::new(1000, 1);
    assert!(result.is_ok());
}
