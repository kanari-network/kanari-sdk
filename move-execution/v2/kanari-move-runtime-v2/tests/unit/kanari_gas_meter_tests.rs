use super::*;
use kanari_types::error::KanariUnwrapExt;
use move_core_types::gas_algebra::NumBytes;
use move_vm_types::gas::GasMeter;

#[test]
fn native_function_uses_reported_internal_gas() {
    let mut meter = KanariGasMeter::new(10);
    let ret_vals: Option<std::iter::Empty<move_vm_types::values::Value>> = None;
    let err = meter
        .charge_native_function(InternalGas::new(11), ret_vals)
        .expect_err("native gas should count toward the execution cap");
    assert_eq!(err.major_status(), StatusCode::OUT_OF_GAS);
}

#[test]
fn gas_counter_overflow_becomes_out_of_gas() {
    let mut meter = KanariGasMeter::new(u64::MAX);
    meter.charge(u64::MAX).invariant("max charge should fit once");

    let err = meter.charge(1).expect_err("overflow should not silently disable the gas cap");
    assert_eq!(err.major_status(), StatusCode::OUT_OF_GAS);
}

#[test]
fn ld_const_scales_with_constant_size() {
    let mut meter = KanariGasMeter::new(5);
    let err = meter
        .charge_ld_const(NumBytes::new(4))
        .expect_err("large constants should consume more gas than tiny ones");
    assert_eq!(err.major_status(), StatusCode::OUT_OF_GAS);
}

#[test]
fn copying_large_values_scales_with_value_size() {
    let mut meter = KanariGasMeter::new(16);
    let value = move_vm_types::values::Value::vector_u8(vec![0; 64]);
    let err = meter
        .charge_copy_loc(value)
        .expect_err("copying a large value must consume size-dependent gas");
    assert_eq!(err.major_status(), StatusCode::OUT_OF_GAS);
}

#[test]
fn popped_values_scale_with_value_size() {
    let mut meter = KanariGasMeter::new(16);
    let value = move_vm_types::values::Value::vector_u8(vec![0; 64]);
    let err =
        meter.charge_pop(value).expect_err("popping a large value must consume size-dependent gas");
    assert_eq!(err.major_status(), StatusCode::OUT_OF_GAS);
}

#[test]
fn deserialized_constants_scale_with_value_size() {
    let mut meter = KanariGasMeter::new(16);
    let value = move_vm_types::values::Value::vector_u8(vec![0; 64]);
    let err = meter
        .charge_ld_const_after_deserialization(value)
        .expect_err("deserialized large constants must consume size-dependent gas");
    assert_eq!(err.major_status(), StatusCode::OUT_OF_GAS);
}

#[test]
fn generic_pack_and_unpack_charge_extra() {
    let mut plain_pack = KanariGasMeter::new(PACK_COST);
    plain_pack
        .charge_pack(false, std::iter::empty::<move_vm_types::values::Value>())
        .expect("plain pack should fit the base cost");

    let mut generic_pack = KanariGasMeter::new(PACK_COST);
    let err = generic_pack
        .charge_pack(true, std::iter::empty::<move_vm_types::values::Value>())
        .expect_err("generic pack should charge more than plain pack");
    assert_eq!(err.major_status(), StatusCode::OUT_OF_GAS);

    let mut plain_unpack = KanariGasMeter::new(UNPACK_COST);
    plain_unpack
        .charge_unpack(false, std::iter::empty::<move_vm_types::values::Value>())
        .expect("plain unpack should fit the base cost");

    let mut generic_unpack = KanariGasMeter::new(UNPACK_COST);
    let err = generic_unpack
        .charge_unpack(true, std::iter::empty::<move_vm_types::values::Value>())
        .expect_err("generic unpack should charge more than plain unpack");
    assert_eq!(err.major_status(), StatusCode::OUT_OF_GAS);
}
