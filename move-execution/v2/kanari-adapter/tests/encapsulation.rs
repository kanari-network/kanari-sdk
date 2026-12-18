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

#[test]
fn no_workspace_member_depends_on_runtime_directly_except_adapter() {
    // Sweep EVERY workspace member manifest instead of a hand-kept list:
    // a crate added later cannot silently reintroduce a direct runtime
    // dependency. The adapter itself, the runtime crate, and the legacy
    // v0/v1 snapshots (outside the live workspace) are the only allowed
    // holders of the direct dependency name.
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../..").join("..");
    let workspace_toml = std::fs::read_to_string(root.join("Cargo.toml"))
        .expect("workspace Cargo.toml must be readable");
    let members_section = workspace_toml
        .split("members = [")
        .nth(1)
        .and_then(|rest| rest.split("]").next())
        .expect("workspace members list must parse");
    let mut checked = 0usize;
    for line in members_section.lines() {
        let Some(member) = line.trim().trim_matches(',').trim_matches('"').pipe(|s| {
            let s = s.trim();
            (!s.is_empty() && !s.starts_with('#')).then(|| s.to_string())
        }) else {
            continue;
        };
        if member == "move-execution/v2/kanari-adapter"
            || member == "move-execution/v2/kanari-move-runtime-v2"
        {
            continue;
        }
        let manifest_path = root.join(&member).join("Cargo.toml");
        let Ok(manifest) = std::fs::read_to_string(&manifest_path) else {
            continue;
        };
        checked += 1;
        assert!(
            !manifest.contains("kanari-move-runtime-v2"),
            "workspace member {member} depends on kanari-move-runtime-v2 directly;              go through kanari-adapter"
        );
    }
    assert!(checked >= 20, "sweep must cover the workspace, checked only {checked} manifests");
}

trait Pipe: Sized {
    fn pipe<R>(self, f: impl FnOnce(Self) -> R) -> R {
        f(self)
    }
}
impl<T> Pipe for T {}
