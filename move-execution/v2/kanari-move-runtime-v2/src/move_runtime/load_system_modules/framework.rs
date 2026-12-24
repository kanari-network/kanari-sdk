use anyhow::{Context, Result, anyhow};
use kanari_types::address::Address as KanariAddress;
use kanari_types::hash::blake3_hex;
use log::warn;
use move_binary_format::compatibility::Compatibility;
use move_binary_format::file_format::CompiledModule;
use move_binary_format::normalized;
use move_bytecode_verifier::dependencies;
use move_core_types::account_address::AccountAddress;

use std::path::PathBuf;

use super::DiscoveredModule;
use super::mv_filename;
use super::{
    discover_embedded_modules, discover_modules_in_dir, ensure_production_build_artifacts,
    topo_sort_modules,
};

pub const fn module_bytecode_segments(set: &ModuleSetSpec) -> [&'static str; 7] {
    [
        "crates",
        "kanari-frameworks",
        "packages",
        set.dir_name,
        "build",
        set.package_name,
        "bytecode_modules",
    ]
}

pub fn compute_framework_manifest_and_hash(
    modules: &[DiscoveredModule],
) -> (Vec<(String, String)>, String) {
    let mut manifest: Vec<(String, String)> = modules
        .iter()
        .map(|m| {
            let id = format!("{}::{}", m.module_id.address().to_hex_literal(), m.module_id.name());
            let h = blake3_hex(&m.bytes);
            (id, h)
        })
        .collect();
    manifest.sort_by(|a, b| a.0.cmp(&b.0));

    let mut blob = Vec::new();
    for (id, h) in &manifest {
        blob.extend_from_slice(id.as_bytes());
        blob.push(0);
        blob.extend_from_slice(h.as_bytes());
        blob.push(0);
    }
    let root_hash = blake3_hex(&blob);
    (manifest, root_hash)
}

pub fn prune_framework_modules(
    runtime: &super::super::MoveRuntime,
    modules: &[DiscoveredModule],
    framework_addr: AccountAddress,
) -> Result<()> {
    #[cfg(feature = "framework-pruning")]
    {
        use std::collections::BTreeSet;

        use move_core_types::language_storage::ModuleId;
        let keep: BTreeSet<ModuleId> = modules.iter().map(|m| m.module_id.clone()).collect();
        let stage = runtime.state.should_stage_framework_updates()?;
        for id in runtime.state.get_all_module_ids()? {
            if *id.address() == framework_addr && !keep.contains(&id) {
                let result = if stage {
                    runtime.state.stage_framework_delete(&id)
                } else {
                    runtime.state.delete_module(&id)
                };
                if let Err(e) = result {
                    warn!("Warning: Failed to prune module {}: {}", id, e);
                } else if let Ok(mut mods) = runtime.published_modules.write() {
                    mods.remove(&id);
                }
            }
        }
    }

    #[cfg(not(feature = "framework-pruning"))]
    let _ = (runtime, modules, framework_addr);

    Ok(())
}

pub fn save_framework_modules(
    runtime: &super::super::MoveRuntime,
    modules: Vec<DiscoveredModule>,
    incompatible_error_prefix: &str,
) -> Result<usize> {
    let mut count = 0;
    // An already-initialized store must never be mutated before a checkpoint
    // commits the upgrade: stage writes under `meta:` and let the next
    // checkpoint apply them atomically with its state root. A fresh genesis
    // has no canonical modules and keeps the direct-write path it needs.
    let stage = runtime.state.should_stage_framework_updates()?;
    for m in modules {
        let module_file = mv_filename(&m.file_name);
        let canonical_bytes = runtime.state.try_get_canonical_module(&m.module_id)?;
        if let Some(old_bytes) = &canonical_bytes
            && old_bytes != &m.bytes
        {
            let old_compiled = CompiledModule::deserialize_with_defaults(old_bytes)?;
            let old_norm = normalized::Module::new(&old_compiled);
            let new_norm = normalized::Module::new(&m.compiled);
            Compatibility::full_check().check(&old_norm, &new_norm).map_err(|e| {
                anyhow!(
                    "Incompatible {} upgrade for {}: {:?}. Existing state layouts require an explicit migration; this runtime has no legacy compatibility mode.",
                    incompatible_error_prefix,
                    m.module_id,
                    e
                )
            })?;
        }
        // A failed persist after pruning would leave a missing or stale
        // framework module while startup reports success - consensus-critical
        // divergence, so it must abort startup.
        // Existing modules are upgraded atomically with a checkpoint. A
        // genuinely new module has no old bytes to replace, but it still has
        // to be visible to every state reader immediately (supply decoding
        // loads system modules directly), so it keeps the direct-write path.
        let needs_upgrade = canonical_bytes.as_ref().is_some_and(|old| old != &m.bytes);
        let persist = if stage && needs_upgrade {
            runtime.state.stage_framework_module(&m.module_id, &m.bytes)
        } else {
            runtime.state.save_module(&m.module_id, &m.bytes)
        };
        persist.with_context(|| {
            format!("Failed to save framework module {module_file} ({})", m.module_id)
        })?;
        if let Ok(mut mods) = runtime.published_modules.write() {
            mods.insert(m.module_id);
        }
        count += 1;
    }
    Ok(count)
}

pub fn find_modules_dir(env_var: &str, segments: &[&str]) -> PathBuf {
    if let Ok(path_str) = std::env::var(env_var) {
        return PathBuf::from(path_str);
    }
    let cwd = std::env::current_dir().unwrap_or_default();
    let mut dir = Some(cwd.as_path());
    while let Some(d) = dir {
        let mut p = PathBuf::from(d);
        for seg in segments {
            p.push(seg);
        }
        if p.exists() {
            return p;
        }
        dir = d.parent();
    }
    let mut p = cwd;
    for seg in segments {
        p.push(seg);
    }
    p
}

/// Static description of a framework package's module set: where its compiled
/// bytecode lives on disk and the copy embedded in the binary.
#[derive(Clone, Copy)]
pub struct ModuleSetSpec {
    /// Framework address (e.g. `0x1`).
    address: &'static str,
    /// Human-readable name used in warnings and the final load log.
    display_name: &'static str,
    /// Name used in the "no modules found" error message.
    error_name: &'static str,
    /// Env var that can override the on-disk modules directory.
    modules_dir_env: &'static str,
    /// Package directory name under `packages/` (e.g. `move-stdlib`).
    dir_name: &'static str,
    /// Compiled package name (e.g. `MoveStdlib`).
    package_name: &'static str,
    /// Compiled modules embedded in this binary.
    embedded: &'static [(&'static str, &'static [u8])],
}

/// Static description of a loadable framework and the framework module sets it
/// must be dependency-verified against (in addition to itself).
pub struct FrameworkSpec {
    /// Framework address, used in log/error text and hash checks.
    id: &'static str,
    /// Lowercase label used in log/error text ("stdlib", "system", "governance").
    label: &'static str,
    set: ModuleSetSpec,
    /// Dependency module sets to verify against, in addition to `set`.
    deps: Vec<ModuleSetSpec>,
}

/// Build the descriptions of every framework package in dependency order.
///
/// Centralising them here removes the per-framework duplication: adding a new
/// framework (e.g. `0x4`) only requires one more entry in this list.
/// Look up a framework spec by label. A missing entry is a build-time
/// programming error, surfaced as a normal startup error instead of a
/// panic so misconfigured framework sets fail cleanly.
fn framework_spec(label: &str) -> Result<FrameworkSpec> {
    framework_specs()
        .into_iter()
        .find(|s| s.label == label)
        .ok_or_else(|| anyhow!("framework spec {label} is always defined"))
}

pub fn framework_specs() -> Vec<FrameworkSpec> {
    let stdlib_set = ModuleSetSpec {
        address: KanariAddress::STD_ADDRESS,
        display_name: "Move stdlib",
        error_name: "Move stdlib",
        modules_dir_env: "MOVE_STDLIB_PATH",
        dir_name: "move-stdlib",
        package_name: "MoveStdlib",
        embedded: super::EMBEDDED_MOVE_STDLIB_MODULES,
    };
    let system_set = ModuleSetSpec {
        address: KanariAddress::KANARI_SYSTEM_ADDRESS,
        display_name: "Kanari system",
        error_name: "kanari-system",
        modules_dir_env: "KANARI_FRAMEWORK_PATH",
        dir_name: "kanari-system",
        package_name: "KanariSystem",
        embedded: super::EMBEDDED_KANARI_SYSTEM_MODULES,
    };
    let governance_set = ModuleSetSpec {
        address: KanariAddress::KANARI_GOVERNANCE_ADDRESS,
        display_name: "Kanari governance",
        error_name: "kanari-governance",
        modules_dir_env: "KANARI_GOVERNANCE_PATH",
        dir_name: "kanari-governance",
        package_name: "KanariGovernance",
        embedded: super::EMBEDDED_KANARI_GOVERNANCE_MODULES,
    };

    vec![
        FrameworkSpec {
            id: KanariAddress::STD_ADDRESS,
            label: "stdlib",
            set: stdlib_set,
            deps: Vec::new(),
        },
        FrameworkSpec {
            id: KanariAddress::KANARI_SYSTEM_ADDRESS,
            label: "system",
            set: system_set,
            deps: vec![stdlib_set],
        },
        FrameworkSpec {
            id: KanariAddress::KANARI_GOVERNANCE_ADDRESS,
            label: "governance",
            set: governance_set,
            deps: vec![stdlib_set, system_set],
        },
    ]
}

pub fn verbose_startup_enabled() -> bool {
    crate::config::RuntimeConfig::get().verbose_startup
}

pub fn capitalize_first(s: &str) -> String {
    let mut chars = s.chars();
    match chars.next() {
        Some(first) => first.to_uppercase().collect::<String>() + chars.as_str(),
        None => String::new(),
    }
}

/// Serializes on-disk discovery (including the production rebuild of
/// test-mode artifacts) within this process: parallel engine startups must
/// not read a package `build/` directory while another thread's rebuild is
/// rewriting its `.mv` files, which previously surfaced as incomplete
/// module sets failing dependency verification.
static DISK_DISCOVERY_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// Discover and topologically sort the modules of a module set, preferring
/// on-disk build artifacts and using the embedded bytecode otherwise.
///
/// `ensure_production` rebuilds test-mode artifacts; only the framework's own
/// directory is checked this way, matching the previous per-framework loaders.
pub fn discover_module_set(
    set: &ModuleSetSpec,
    use_embedded: bool,
    ensure_production: bool,
) -> Result<Vec<DiscoveredModule>> {
    let segments = module_bytecode_segments(set);
    let modules_dir = find_modules_dir(set.modules_dir_env, &segments);
    let use_disk = !use_embedded && modules_dir.exists();
    let _disk_guard = if use_disk {
        Some(DISK_DISCOVERY_LOCK.lock().unwrap_or_else(|poisoned| poisoned.into_inner()))
    } else {
        None
    };
    if use_disk && ensure_production {
        ensure_production_build_artifacts(&modules_dir)?;
    }

    let expected_addr = AccountAddress::from_hex_literal(set.address)?;
    let modules = if use_disk {
        topo_sort_modules(discover_modules_in_dir(&modules_dir, expected_addr))?
    } else {
        warn!(
            "{} artifacts not found on disk; using bytecode embedded in this binary",
            set.display_name
        );
        topo_sort_modules(discover_embedded_modules(set.embedded, expected_addr))?
    };
    if modules.is_empty() {
        anyhow::bail!("No {} modules (*.mv) found at {:?}", set.error_name, modules_dir);
    }
    Ok(modules)
}

/// Load one framework into the runtime state: discover, hash-check,
/// dependency-verify, prune, and save its modules.
pub fn load_framework(
    runtime: &super::super::MoveRuntime,
    spec: &FrameworkSpec,
    use_embedded: bool,
) -> Result<()> {
    let segments = module_bytecode_segments(&spec.set);
    let modules_dir = find_modules_dir(spec.set.modules_dir_env, &segments);
    if verbose_startup_enabled() {
        tracing::info!("Looking for {} modules at {:?}", spec.set.display_name, modules_dir);
    }

    let modules = discover_module_set(&spec.set, use_embedded, true)?;

    // Pin disk artifacts to the framework bytecode compiled into this binary.
    // This is intrinsic (no environment variable can disable it): a node
    // cannot silently run a different framework than the one its release was
    // built and audited with. Operators upgrading the framework must upgrade
    // the binary too, as a coordinated protocol change.
    let (_manifest, hash_hex) = compute_framework_manifest_and_hash(&modules);
    if !use_embedded {
        let embedded = discover_module_set(&spec.set, true, false)?;
        let (_embedded_manifest, embedded_hash) = compute_framework_manifest_and_hash(&embedded);
        anyhow::ensure!(
            hash_hex == embedded_hash,
            "{} framework hash mismatch: on-disk artifacts are {hash_hex}, but this binary was built with {embedded_hash}. Use the framework artifacts shipped with this release.",
            spec.set.display_name
        );
    }
    log::info!("{} ({}) framework hash: {hash_hex}", spec.label, spec.id);

    // Dependency verification against the framework's own modules plus every
    // framework it depends on (stdlib for system; stdlib + system for governance).
    // The dependency module sets are kept alive here because `all_deps`
    // borrows from them.
    let mut dep_module_sets: Vec<Vec<DiscoveredModule>> = Vec::new();
    for dep in &spec.deps {
        dep_module_sets.push(discover_module_set(dep, use_embedded, false)?);
    }
    let mut all_deps: Vec<&CompiledModule> = Vec::new();
    for dep_modules in &dep_module_sets {
        all_deps.extend(dep_modules.iter().map(|m| &m.compiled));
    }
    all_deps.extend(modules.iter().map(|m| &m.compiled));

    let verify_label = capitalize_first(spec.label);
    for m in &modules {
        dependencies::verify_module(&m.compiled, all_deps.iter().copied()).map_err(|e| {
            anyhow::anyhow!("{} deps verify failed for {}: {:?}", verify_label, m.file_name, e)
        })?;
    }

    let framework_addr = AccountAddress::from_hex_literal(spec.set.address)?;
    prune_framework_modules(runtime, &modules, framework_addr)?;
    let count = save_framework_modules(runtime, modules, spec.label)?;

    tracing::info!(
        modules = count,
        address = spec.set.address,
        "{} modules loaded",
        spec.set.display_name
    );
    Ok(())
}

/// Load framework modules as methods on `MoveRuntime`
impl super::super::MoveRuntime {
    /// Load move-stdlib modules (`0x1::`*)
    pub(crate) fn load_move_stdlib(&self, use_embedded: bool) -> Result<()> {
        let spec = framework_spec("stdlib")?;
        load_framework(self, &spec, use_embedded)
    }

    /// Load Kanari system modules (`0x2::`*)
    pub(crate) fn load_kanari_system(&self, use_embedded: bool) -> Result<()> {
        let spec = framework_spec("system")?;
        load_framework(self, &spec, use_embedded)
    }

    /// Load Kanari governance modules (`0x3::`*)
    pub(crate) fn load_kanari_governance(&self, use_embedded: bool) -> Result<()> {
        let spec = framework_spec("governance")?;
        load_framework(self, &spec, use_embedded)
    }
}

fn load_embedded_modules_for_label(label: &str) -> Result<Vec<DiscoveredModule>> {
    let spec = framework_spec(label)?;
    let set = spec.set;
    let address = AccountAddress::from_hex_literal(set.address)?;
    topo_sort_modules(discover_embedded_modules(set.embedded, address))
}

pub fn load_embedded_move_stdlib_modules() -> Result<Vec<DiscoveredModule>> {
    load_embedded_modules_for_label("stdlib")
}

pub fn load_embedded_kanari_governance_modules() -> Result<Vec<DiscoveredModule>> {
    load_embedded_modules_for_label("governance")
}

pub fn load_embedded_kanari_system_modules() -> Result<Vec<DiscoveredModule>> {
    load_embedded_modules_for_label("system")
}

#[cfg(test)]
#[path = "../../../tests/unit/framework_tests.rs"]
mod tests;

#[cfg(test)]
#[path = "../../../tests/unit/embedded_framework_tests.rs"]
mod embedded_framework_tests;
