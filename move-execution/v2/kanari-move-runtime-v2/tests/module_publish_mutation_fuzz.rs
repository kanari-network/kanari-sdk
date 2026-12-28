use anyhow::{Context, Result};
use kanari_move_runtime_v2::move_runtime::MoveRuntime;
use kanari_move_runtime_v2::storage::persistent_store::PersistentStore;
use move_core_types::account_address::AccountAddress;
use move_package::BuildConfig;
use std::path::Path;
use std::sync::Arc;

#[path = "support/move_manifest.rs"]
mod move_manifest;

fn compile_test_module(package_dir: &Path) -> Result<Vec<u8>> {
    let package = BuildConfig::default().compile_package(package_dir, &mut Vec::new())?;
    let unit =
        package.root_modules().next().context("compiled package should contain a root module")?;
    Ok(unit.unit.serialize(None))
}

fn create_test_package() -> Result<tempfile::TempDir> {
    let dir = tempfile::tempdir()?;
    let package_dir = dir.path();
    std::fs::create_dir_all(package_dir.join("sources"))?;
    let dependency_path = move_manifest::kanari_system_package_path()?;
    let manifest = format!(
        "[package]\nname = \"MutationFuzz\"\n\n[dependencies]\nKanariSystem = {{ local = \"{}\" }}\n\n[addresses]\ntester = \"0x42\"\n",
        dependency_path,
    );
    std::fs::write(package_dir.join("Move.toml"), manifest)?;
    std::fs::write(
        package_dir.join("sources").join("fuzz_module.move"),
        include_str!("move_packages/dynamic_field_e2e/sources/dynamic_field_e2e.move"),
    )?;
    Ok(dir)
}

/// Mutated and truncated module bytecode must always be rejected cleanly by
/// the verifier/runtime - never panic the node.
#[test]
fn mutated_module_bytes_never_panic_the_verifier() -> Result<()> {
    let package_dir = create_test_package()?;
    let baseline = compile_test_module(package_dir.path())?;
    let sender = AccountAddress::from_hex_literal("0x42")?;

    let mut rng: u64 = 0xDEAD_BEEF_1234_5678;
    for round in 0..40 {
        rng = rng.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
        let mut mutated = baseline.clone();
        let flips = 1 + (rng % 3) as usize;
        for _ in 0..flips {
            rng = rng.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            let idx = (rng as usize) % mutated.len();
            mutated[idx] ^= ((rng >> 8) as u8) | 1;
        }
        if round % 5 == 0 {
            rng = rng.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            mutated.truncate((rng as usize) % mutated.len().max(1));
        }

        let store = Arc::new(PersistentStore::open_in_memory()?);
        let runtime =
            MoveRuntime::new_with_kanari_natives_and_store_with_embedded_frameworks(store)?;
        let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _ = runtime.publish_module(mutated, sender, None, None);
        }));
        assert!(
            outcome.is_ok(),
            "round {round}: verifier/runtime panicked on mutated module bytes"
        );
    }
    Ok(())
}
