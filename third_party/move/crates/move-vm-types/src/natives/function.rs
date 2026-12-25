// Copyright (c) The Diem Core Contributors
// Copyright (c) The Move Contributors
// SPDX-License-Identifier: Apache-2.0

//! Native Function Support
//!
//! All Move native functions have the following signature:
//!
//! `pub fn native_function(
//!     context: &mut impl NativeContext,
//!     ty_args: Vec<Type>,
//!     mut arguments: VecDeque<Value>,
//! ) -> PartialVMResult<NativeResult>;`
//!
//! arguments are passed with first argument at position 0 and so forth.
//! Popping values from `arguments` gives the aguments in reverse order (last first).
//! This module contains the declarations and utilities to implement a native
//! function.

use crate::values::Value;
use smallvec::SmallVec;

pub use move_binary_format::errors::{PartialVMError, PartialVMResult};
pub use move_core_types::{gas_algebra::InternalGas, vm_status::StatusCode};

/// Result of a native function execution requires charges for execution cost.
///
/// An execution that causes an invariant violation would not return a `NativeResult` but
/// return a `PartialVMError` error directly.
/// All native functions must return a `PartialVMResult<NativeResult>` where an `Err` is returned
/// when an error condition is met that should not charge for the execution. A common example
/// is a VM invariant violation which should have been forbidden by the verifier.
/// Errors (typically user errors and aborts) that are logically part of the function execution
/// must be expressed in a `NativeResult` with a cost and a VMStatus.
pub struct NativeResult {
    /// Result of execution. This is either the return values or the error to report.
    pub cost: InternalGas,
    pub result: Result<SmallVec<Value, 1>, u64>,
}

impl NativeResult {
    /// Return values of a successful execution.
    pub fn ok(cost: InternalGas, values: SmallVec<Value, 1>) -> Self {
        NativeResult { cost, result: Ok(values) }
    }

    /// Failed execution. The failure is a runtime failure in the function and not an invariant
    /// failure of the VM which would raise a `PartialVMError` error directly.
    /// The only thing the funciton can specify is its abort code, as if it had invoked the `Abort`
    /// bytecode instruction
    pub fn err(cost: InternalGas, abort_code: u64) -> Self {
        NativeResult { cost, result: Err(abort_code) }
    }

    /// Convert a PartialVMResult<()> into a PartialVMResult<NativeResult>
    pub fn map_partial_vm_result_empty(
        cost: InternalGas,
        res: PartialVMResult<()>,
    ) -> PartialVMResult<Self> {
        let result = match res {
            Ok(_) => NativeResult::ok(cost, SmallVec::new()),
            Err(err) if err.major_status() == StatusCode::ABORTED => {
                let (_, abort_code, _, _, _, _) = err.all_data();
                NativeResult::err(
                    cost,
                    abort_code.unwrap_or(StatusCode::UNKNOWN_INVARIANT_VIOLATION_ERROR as u64),
                )
            }
            Err(err) => {
                return Err(err);
            }
        };
        Ok(result)
    }

    /// Convert a PartialVMResult<Value> into a PartialVMResult<NativeResult>
    pub fn map_partial_vm_result_one(
        cost: InternalGas,
        res: PartialVMResult<Value>,
    ) -> PartialVMResult<Self> {
        let result = match res {
            Ok(val) => NativeResult::ok(cost, SmallVec::from([val])),
            Err(err) if err.major_status() == StatusCode::ABORTED => {
                let (_, abort_code, _, _, _, _) = err.all_data();
                NativeResult::err(
                    cost,
                    abort_code.unwrap_or(StatusCode::UNKNOWN_INVARIANT_VIOLATION_ERROR as u64),
                )
            }
            Err(err) => {
                return Err(err);
            }
        };
        Ok(result)
    }
}

/// Return the argument at the top of the stack.
///
/// Arguments are passed to a native as a stack with first arg at the bottom of the stack.
/// Calling this API can help in making the code more readable.
/// It's good practice to pop all arguments in locals of the native function on function entry.
#[macro_export]
macro_rules! pop_arg {
    ($arguments:ident, $t:ty) => {{
        use $crate::natives::function::{NativeResult, PartialVMError, StatusCode};
        match $arguments.pop_back().map(|v| v.value_as::<$t>()) {
            None => {
                return Err(PartialVMError::new(StatusCode::UNKNOWN_INVARIANT_VIOLATION_ERROR));
            }
            Some(Err(e)) => return Err(e),
            Some(Ok(v)) => v,
        }
    }};
}

#[cfg(test)]
mod tests {
    use super::*;

    fn into_ok_values(result: NativeResult) -> SmallVec<Value, 1> {
        match result.result {
            Ok(values) => values,
            Err(code) => panic!("expected Ok NativeResult, got abort code {code}"),
        }
    }

    fn expect_abort_code(result: NativeResult, expected: u64) {
        match result.result {
            Err(code) => assert_eq!(code, expected),
            Ok(values) => panic!("expected abort code {expected}, got {} values", values.len()),
        }
    }

    fn into_native_result(mapped: PartialVMResult<NativeResult>) -> NativeResult {
        match mapped {
            Ok(result) => result,
            Err(err) => panic!("expected mapped NativeResult, got {:?}", err.major_status()),
        }
    }

    #[test]
    fn native_result_ok_empty() {
        let result = NativeResult::ok(InternalGas::new(3), SmallVec::new());
        assert_eq!(result.cost, InternalGas::new(3));
        assert_eq!(into_ok_values(result).len(), 0);
    }

    #[test]
    fn native_result_ok_single_value() {
        let result = NativeResult::ok(InternalGas::new(0), SmallVec::from([Value::bool(true)]));
        let mut values = into_ok_values(result).into_iter();
        assert_eq!(values.len(), 1);
        let value = values.next().expect("exactly one value");
        assert!(value.value_as::<bool>().expect("bool value"));
    }

    #[test]
    fn native_result_ok_spills_beyond_inline_capacity() {
        // INLINE is 1: a multi-value result must spill without losing or
        // reordering elements. This is the behavior the smallvec 2.x
        // migration (SmallVec<Value, 1>) has to preserve for natives that
        // return more than one value.
        let values: SmallVec<Value, 1> =
            SmallVec::from([Value::u64(1), Value::u64(2), Value::u64(3)]);
        let result = NativeResult::ok(InternalGas::new(0), values);
        let spilled: Vec<u64> = into_ok_values(result)
            .into_iter()
            .map(|value| value.value_as::<u64>().expect("u64 value"))
            .collect();
        assert_eq!(spilled, [1, 2, 3], "return values must keep order after spilling");
    }

    #[test]
    fn native_result_err_keeps_abort_code() {
        let result = NativeResult::err(InternalGas::new(5), 42);
        assert_eq!(result.cost, InternalGas::new(5));
        expect_abort_code(result, 42);
    }

    #[test]
    fn map_empty_ok_is_empty_success() {
        let mapped = NativeResult::map_partial_vm_result_empty(InternalGas::new(0), Ok(()));
        assert_eq!(into_ok_values(into_native_result(mapped)).len(), 0);
    }

    #[test]
    fn map_empty_aborted_with_substatus_becomes_native_err() {
        let err = PartialVMError::new(StatusCode::ABORTED).with_sub_status(7);
        let mapped = NativeResult::map_partial_vm_result_empty(InternalGas::new(0), Err(err));
        expect_abort_code(into_native_result(mapped), 7);
    }

    #[test]
    fn map_empty_aborted_without_substatus_falls_back() {
        let err = PartialVMError::new(StatusCode::ABORTED);
        let mapped = NativeResult::map_partial_vm_result_empty(InternalGas::new(0), Err(err));
        expect_abort_code(
            into_native_result(mapped),
            StatusCode::UNKNOWN_INVARIANT_VIOLATION_ERROR as u64,
        );
    }

    #[test]
    fn map_empty_non_aborted_propagates() {
        let err = PartialVMError::new(StatusCode::UNKNOWN_INVARIANT_VIOLATION_ERROR);
        match NativeResult::map_partial_vm_result_empty(InternalGas::new(0), Err(err)) {
            Ok(_) => panic!("non-aborted errors must propagate as Err"),
            Err(err) => {
                assert_eq!(err.major_status(), StatusCode::UNKNOWN_INVARIANT_VIOLATION_ERROR)
            }
        }
    }

    #[test]
    fn map_one_ok_wraps_single_value() {
        let mapped =
            NativeResult::map_partial_vm_result_one(InternalGas::new(0), Ok(Value::u64(9)));
        let mut values = into_ok_values(into_native_result(mapped)).into_iter();
        assert_eq!(values.len(), 1);
        let value = values.next().expect("exactly one value");
        assert_eq!(value.value_as::<u64>().expect("u64 value"), 9);
    }

    #[test]
    fn map_one_aborted_becomes_native_err() {
        let err = PartialVMError::new(StatusCode::ABORTED).with_sub_status(11);
        let mapped = NativeResult::map_partial_vm_result_one(InternalGas::new(0), Err(err));
        expect_abort_code(into_native_result(mapped), 11);
    }

    #[test]
    fn map_one_non_aborted_propagates() {
        let err = PartialVMError::new(StatusCode::UNKNOWN_INVARIANT_VIOLATION_ERROR);
        match NativeResult::map_partial_vm_result_one(InternalGas::new(0), Err(err)) {
            Ok(_) => panic!("non-aborted errors must propagate as Err"),
            Err(err) => {
                assert_eq!(err.major_status(), StatusCode::UNKNOWN_INVARIANT_VIOLATION_ERROR)
            }
        }
    }
}
