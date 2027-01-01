//! Regression: a package whose modules depend on each other must publish.
//!
//! The publish path verified every module's dependencies against on-chain
//! storage only. A module that depends on a sibling published by the *same*
//! transaction was therefore rejected with
//! `Missing dependency: <address>::<sibling>`, and no package with
//! intra-package dependencies could ever be published — `kanari_pet` failed
//! this way as soon as `pet` started using the sibling module `nft`.
//!
//! The fix resolves sibling dependencies inside the package, and publishes the
//! package in dependency order, because the Move VM links a module against the
//! modules already published in the same session and the compiler guarantees
//! no module order.

use anyhow::{Context, Result};
use kanari_move_runtime_v2::move_runtime::MoveRuntime;
use kanari_types::error::KanariUnwrapExt;
use move_core_types::account_address::AccountAddress;

#[path = "support/common.rs"]
mod common;
use common::{compile_test_package, create_test_package_with_deps};
const TESTER_ADDR: &str = "0x4c";
const HELPER_MODULE: &str = "helper";
const DEPENDENT_MODULE: &str = "dependent";

const HELPER_SOURCE: &str = r#"
module tester::helper {
    public fun value(): u64 { 7 }
}
"#;

const DEPENDENT_SOURCE: &str = r#"
module tester::dependent {
    use tester::helper;

    public fun value(): u64 { helper::value() + 1 }
}
"#;

#[test]
fn package_publish_accepts_sibling_dependency_in_any_order() -> Result<()> {
    let package_dir = create_test_package_with_deps(
        "SiblingDependency",
        TESTER_ADDR,
        &[],
        &[("helper.move", HELPER_SOURCE), ("dependent.move", DEPENDENT_SOURCE)],
    )?;
    let modules = compile_test_package(&package_dir)?;

    for order in [vec![DEPENDENT_MODULE, HELPER_MODULE], vec![HELPER_MODULE, DEPENDENT_MODULE]] {
        let runtime = MoveRuntime::new_with_kanari_natives_in_memory().invariant("init runtime");
        let sender = AccountAddress::from_hex_literal(TESTER_ADDR)?;

        let ordered: Vec<(String, Vec<u8>)> = order
            .iter()
            .map(|name| {
                let (module_id, bytes) = modules
                    .iter()
                    .find(|(module_id, _)| module_id.name().as_str() == *name)
                    .with_context(|| format!("compiled module {name}"))?;
                Ok((module_id.name().to_string(), bytes.clone()))
            })
            .collect::<Result<_>>()?;

        let _ = runtime
            .publish_package_with_context_and_persistence(
                ordered, sender, None, None, None, true, 0,
            )
            .with_context(|| format!("publish package in order {order:?}"))?;

        for (module_id, bytes) in &modules {
            let stored = runtime
                .get_module_bytes(module_id)
                .invariant("package module must be stored after publish");
            assert_eq!(stored, *bytes);
        }
    }

    Ok(())
}

#[test]
fn package_publish_rejects_dependency_outside_the_package() -> Result<()> {
    let package_dir = create_test_package_with_deps(
        "SiblingDependency",
        TESTER_ADDR,
        &[],
        &[("helper.move", HELPER_SOURCE), ("dependent.move", DEPENDENT_SOURCE)],
    )?;
    let modules = compile_test_package(&package_dir)?;
    let runtime = MoveRuntime::new_with_kanari_natives_in_memory().invariant("init runtime");
    let sender = AccountAddress::from_hex_literal(TESTER_ADDR)?;

    // Publish only the dependent module: its sibling is neither in the
    // package nor on chain, so the dependency cannot be satisfied.
    let (dependent_id, dependent_bytes) = modules
        .iter()
        .find(|(module_id, _)| module_id.name().as_str() == DEPENDENT_MODULE)
        .with_context(|| format!("compiled module {DEPENDENT_MODULE}"))?;

    let err = runtime
        .publish_package_with_context_and_persistence(
            vec![(dependent_id.name().to_string(), dependent_bytes.clone())],
            sender,
            None,
            None,
            None,
            true,
            0,
        )
        .expect_err("a dependency outside the package must be rejected");
    let message = format!("{err:#}");
    assert!(
        message.contains("Missing dependency") && message.contains(HELPER_MODULE),
        "unexpected error: {message}"
    );
    assert!(
        runtime.get_module_bytes(dependent_id).is_none(),
        "a rejected package must not store any module"
    );

    Ok(())
}
