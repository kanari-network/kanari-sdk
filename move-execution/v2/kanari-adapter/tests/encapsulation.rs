//! Encapsulation guard, mirroring `sui-execution`'s `test_encapsulation`:
//! authority code (`kanari-core`) must reach the Move runtime only through
//! this adapter crate, never by depending on `kanari-move-runtime-v2`
//! directly. A direct dependency could silently execute with a different
//! runtime than the adapter-mediated path and fork consensus.

#[test]
fn kanari_core_depends_on_adapter_not_runtime_directly() {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../..").join("..");
    let manifest = std::fs::read_to_string(root.join("crates/kanari-core/Cargo.toml"))
        .expect("kanari-core Cargo.toml must be readable from the workspace");
    assert!(manifest.contains("kanari-adapter"), "kanari-core must depend on kanari-adapter");
    assert!(
        !manifest.contains("kanari-move-runtime-v2"),
        "kanari-core must not depend on kanari-move-runtime-v2 directly; \
         go through kanari-adapter (see sui-execution encapsulation)"
    );
}

#[test]
fn kanari_rpc_server_depends_on_adapter_not_runtime_directly() {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../..").join("..");
    let manifest = std::fs::read_to_string(root.join("crates/kanari-rpc-server/Cargo.toml"))
        .expect("kanari-rpc-server Cargo.toml must be readable from the workspace");
    assert!(manifest.contains("kanari-adapter"), "kanari-rpc-server must depend on kanari-adapter");
    assert!(
        !manifest.contains("kanari-move-runtime-v2"),
        "kanari-rpc-server must not depend on kanari-move-runtime-v2 directly;          go through kanari-adapter (see sui-execution encapsulation)"
    );
}

#[test]
fn kanari_e2e_tests_depend_on_adapter_not_runtime_directly() {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../..").join("..");
    let manifest = std::fs::read_to_string(root.join("crates/kanari-e2e-tests/Cargo.toml"))
        .expect("kanari-e2e-tests Cargo.toml must be readable from the workspace");
    assert!(manifest.contains("kanari-adapter"), "kanari-e2e-tests must depend on kanari-adapter");
    assert!(
        !manifest.contains("kanari-move-runtime-v2"),
        "kanari-e2e-tests must not depend on kanari-move-runtime-v2 directly;          go through kanari-adapter (see sui-execution encapsulation)"
    );
}
