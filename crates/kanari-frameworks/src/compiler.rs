// Copyright (c) KanariNetwork, Inc.
// SPDX-License-Identifier: Apache-2.0

// Compiler for Move packages into .rpd files
// This module handles compiling Move source code into bytecode
// and packaging it into .rpd files for deployment.
use anyhow::{Context, Result};
use kanari_types::address::Address;
use log::info;
use move_command_line_common::address::NumericalAddress;
use move_compiler::{Compiler, Flags, editions::Edition};
use move_symbol_pool::Symbol;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use crate::packages_config::get_package_configs;

// v2 uses BCS instead of unmaintained bincode. Readers must reject v1 rather
// than silently guessing a legacy format.
const RPD_MAGIC: &[u8] = b"KANARI_RPD\0v2\n";

/// Kanari Package Data
#[derive(Serialize, Deserialize)]
pub struct KanariPackage {
    pub package: String,
    pub version: String,
    pub modules: Vec<ModuleData>,
    pub timestamp: u64,
}

/// Module data with hex-encoded bytecode
#[derive(Serialize, Deserialize)]
pub struct ModuleData {
    pub name: String,
    pub address: String,
    #[serde(with = "hex_serde")]
    pub bytecode: Vec<u8>,
}

/// Hex serialization for bytecode
mod hex_serde {
    use serde::{Deserialize, Deserializer, Serializer};

    pub fn serialize<S>(bytes: &[u8], serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        serializer.serialize_str(&hex::encode(bytes))
    }

    pub fn deserialize<'de, D>(deserializer: D) -> Result<Vec<u8>, D::Error>
    where
        D: Deserializer<'de>,
    {
        let s = String::deserialize(deserializer)?;
        hex::decode(&s).map_err(serde::de::Error::custom)
    }
}

/// Compile Move package and create .rpd file
pub fn compile_package(
    package_dir: &Path,
    output_dir: &Path,
    version: &str,
    address: &str,
) -> Result<PathBuf> {
    info!("Compiling: {:?}", package_dir);

    // Validate address format first
    NumericalAddress::parse_str(address)
        .map_err(|e| anyhow::anyhow!("Invalid address '{}': {}", address, e))?;

    let sources_dir = package_dir.join("sources");
    if !sources_dir.exists() {
        anyhow::bail!("Sources directory not found: {:?}", sources_dir);
    }

    let package_name = get_package_name(package_dir)?;
    let target_edition = read_move_edition(package_dir);
    let source_files = collect_move_files(&sources_dir)?;
    let dependencies =
        if is_stdlib(address)? { Vec::new() } else { load_dependency_sources(package_dir)? };

    info!(
        "  Package: {} | Sources: {} | Deps: {}",
        package_name,
        source_files.len(),
        dependencies.len()
    );

    // Compile Move sources
    let compiled_modules =
        compile_move_source(source_files, target_edition, dependencies, get_named_addresses())?;

    info!("Compiled {} modules", compiled_modules.len());

    // Create package data
    let package = KanariPackage {
        package: package_name.clone(),
        version: version.to_string(),
        modules: compiled_modules,
        timestamp: std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs(),
    };

    // `version` becomes a path component: never allow separators or ..
    anyhow::ensure!(
        !version.is_empty()
            && version != "."
            && version != ".."
            && version.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-')),
        "invalid package version {version:?}"
    );
    // Create output directory structure: output_dir/version/address/
    let version_dir = output_dir.join(version);
    let address_dir = version_dir.join(address);
    fs::create_dir_all(&address_dir)?;

    // Write .rpd file as package.rpd
    let output_file = address_dir.join("package.rpd");
    let bin_data = encode_rpd_package(&package)?;
    fs::write(&output_file, bin_data)?;

    info!("Created: {:?}", output_file);

    Ok(output_file)
}

fn encode_rpd_package(package: &KanariPackage) -> Result<Vec<u8>> {
    let payload = bcs::to_bytes(package).context("Failed to serialize package to binary")?;
    let mut data = Vec::with_capacity(RPD_MAGIC.len() + payload.len());
    data.extend_from_slice(RPD_MAGIC);
    data.extend_from_slice(&payload);
    Ok(data)
}

/// Compile Move source files to bytecode
fn compile_move_source(
    source_files: Vec<PathBuf>,
    target_edition: Edition,
    dependencies: Vec<(PathBuf, Edition)>,
    named_addresses: BTreeMap<Symbol, NumericalAddress>,
) -> Result<Vec<ModuleData>> {
    use move_compiler::shared::PackageConfig;
    use move_compiler::shared::PackagePaths;

    let to_symbols = |paths: &[PathBuf]| {
        paths.iter().map(|p| Symbol::from(p.to_string_lossy().as_ref())).collect()
    };

    let target_config = PackageConfig { edition: target_edition, ..Default::default() };
    let target_name = Symbol::from("target");

    let targets = vec![PackagePaths {
        name: Some((target_name, target_config)),
        paths: to_symbols(&source_files),
        named_address_map: named_addresses.clone(),
    }];

    let mut deps = Vec::new();
    for (dep_dir, dep_edition) in &dependencies {
        let dep_sources = collect_move_files(&dep_dir.join("sources"))?;
        let dep_config = PackageConfig { edition: *dep_edition, ..Default::default() };
        let dep_name = Symbol::from(dep_dir.file_name().and_then(|s| s.to_str()).unwrap_or("dep"));
        deps.push(PackagePaths {
            name: Some((dep_name, dep_config)),
            paths: to_symbols(&dep_sources),
            named_address_map: named_addresses.clone(),
        });
    }
    // If no deps, still pass empty vec (from_package_paths handles empty).

    let (_files, compiled_units) = Compiler::from_package_paths(None, targets, deps)?
        .set_flags(Flags::empty())
        .build_and_report()
        .context("Move compilation failed")?;

    compiled_units
        .into_iter()
        .map(|unit| {
            let module = &unit.into_compiled_unit().module;
            let module_id = module.self_id();
            let mut bytecode = Vec::new();
            module.serialize(&mut bytecode).context("Failed to serialize module")?;

            Ok(ModuleData {
                name: module_id.name().to_string(),
                address: format!("{}", module_id.address()),
                bytecode,
            })
        })
        .collect()
}

/// Get package name from `Move.toml`.
///
/// A framework package without a readable `Move.toml` (or without a `name`
/// field) is a misconfiguration and fails instead of producing a package
/// with a guessed name.
fn get_package_name(package_dir: &Path) -> Result<String> {
    let move_toml = package_dir.join("Move.toml");
    if !move_toml.exists() {
        anyhow::bail!("Move.toml not found: {:?}", move_toml);
    }
    let content = fs::read_to_string(&move_toml)?;
    parse_package_name(&content).with_context(|| format!("Missing package name in {:?}", move_toml))
}

/// Collect all .move files from directory, recursing into subdirectories.
///
/// Package sources may live in subdirectories (e.g. `sources/crypto/`).
/// A flat listing silently drops those modules, surfacing later as
/// `E03002 unbound module` errors in files that `use` them.
fn collect_move_files(dir: &Path) -> Result<Vec<PathBuf>> {
    fn walk(dir: &Path, files: &mut Vec<PathBuf>) -> Result<()> {
        let mut entries: Vec<_> = fs::read_dir(dir)?.collect::<Result<_, _>>()?;
        entries.sort_by_key(|e| e.path());
        for entry in entries {
            let path = entry.path();
            if path.is_dir() {
                walk(&path, files)?;
            } else if path.extension().and_then(|s| s.to_str()) == Some("move") {
                files.push(path);
            }
        }
        Ok(())
    }

    let mut files = Vec::new();
    walk(dir, &mut files)?;
    if files.is_empty() {
        anyhow::bail!("No Move source files found in {:?}", dir);
    }
    Ok(files)
}

/// Check if address is stdlib (0x1)
fn is_stdlib(address: &str) -> Result<bool> {
    let addr = NumericalAddress::parse_str(address)
        .map_err(|e| anyhow::anyhow!("Failed to parse address '{}': {}", address, e))?;
    let stdlib_addr =
        NumericalAddress::parse_str(Address::STD_ADDRESS).expect("Invalid stdlib address constant");
    Ok(addr == stdlib_addr)
}

/// Load dependency package sources for a non-stdlib package.
///
/// Dependencies come from `packages_config` (e.g. `kanari-governance` depends
/// on `move-stdlib` and `kanari-system`); only loading the sibling
/// `move-stdlib/sources` left framework dependencies unresolved and failed the
/// build with `E03002 unbound module` in files that `use` them.
///
/// A package without a `packages_config` entry or with a missing dependency
/// directory is an error, so silent half-configured builds cannot produce
/// incomplete bytecode.
fn load_dependency_sources(package_dir: &Path) -> Result<Vec<(PathBuf, Edition)>> {
    let directory = package_dir
        .file_name()
        .and_then(|s| s.to_str())
        .with_context(|| format!("Cannot determine package directory name from {package_dir:?}"))?;
    let config =
        get_package_configs().into_iter().find(|c| c.directory == directory).with_context(
            || format!("No packages_config entry for framework package directory {directory:?}"),
        )?;

    let mut dependencies = Vec::new();
    for dep in config.get_dependencies() {
        let dep_dir = package_dir.join("..").join(dep);
        if !dep_dir.exists() {
            anyhow::bail!("Dependency directory not found: {:?}", dep_dir);
        }
        let dep_sources = dep_dir.join("sources");
        if !dep_sources.exists() {
            anyhow::bail!("Dependency sources not found: {:?}", dep_sources);
        }
        let dep_edition = read_move_edition(&dep_dir);
        dependencies.push((dep_dir, dep_edition));
    }
    Ok(dependencies)
}

/// Read the `edition` field from a package's `Move.toml`, defaulting to
/// legacy when unspecified or unreadable.
fn read_move_edition(package_dir: &Path) -> Edition {
    let content = std::fs::read_to_string(package_dir.join("Move.toml")).unwrap_or_default();
    super::packages_config::parse_move_edition(&content)
}

/// Get standard named addresses from packages_config
pub fn get_named_addresses() -> BTreeMap<Symbol, NumericalAddress> {
    get_package_configs()
        .iter()
        .filter_map(|config| {
            NumericalAddress::parse_str(config.address)
                .ok()
                .map(|addr| (Symbol::from(config.address_name), addr))
        })
        .collect()
}

/// Parse package name from Move.toml (handles comments)
fn parse_package_name(content: &str) -> Option<String> {
    for line in content.lines() {
        let line = line.split('#').next()?.trim();
        if line.starts_with("name")
            && let Some(name_part) = line.split('=').nth(1)
        {
            return Some(name_part.trim().trim_matches(|c| c == '"' || c == '\'').to_string());
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Regression test: `sources/` subdirectories (e.g. `sources/crypto/`)
    /// must be included. A flat listing silently drops those modules and
    /// surfaces later as `E03002 unbound module` in files that `use` them.
    #[test]
    fn collect_move_files_recurses_into_subdirectories() {
        let dir = tempfile::tempdir().unwrap();
        let nested = dir.path().join("crypto");
        fs::create_dir_all(&nested).unwrap();
        fs::write(dir.path().join("a.move"), "module 0x1::a {}").unwrap();
        fs::write(nested.join("b.move"), "module 0x1::b {}").unwrap();
        fs::write(nested.join("notes.txt"), "not a move file").unwrap();

        let mut files = collect_move_files(dir.path()).unwrap();
        files.sort();
        assert_eq!(files, vec![dir.path().join("a.move"), nested.join("b.move")]);
    }

    /// Strictness: a package directory without a `packages_config` entry must
    /// error instead of silently producing incomplete bytecode.
    #[test]
    fn load_dependency_sources_requires_config_entry() {
        let dir = tempfile::tempdir().unwrap();
        let bogus = dir.path().join("not-a-real-package");
        fs::create_dir_all(&bogus).unwrap();
        assert!(load_dependency_sources(&bogus).is_err());
    }

    /// Strictness: a missing dependency directory must error.
    #[test]
    fn load_dependency_sources_errors_on_missing_dep_dir() {
        // Use a real configured package (kanari-governance) but point it at a
        // temp dir so its declared deps (move-stdlib, kanari-system) are absent.
        let dir = tempfile::tempdir().unwrap();
        let fake_gov = dir.path().join("kanari-governance");
        fs::create_dir_all(&fake_gov).unwrap();
        // Mimic a config entry by using the real package name via a sibling
        // layout is not possible here; instead just assert that an unknown
        // directory errors.
        assert!(load_dependency_sources(&fake_gov).is_err());
    }

    #[test]
    fn read_move_edition_defaults_to_legacy() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(read_move_edition(dir.path()), Edition::LEGACY);
    }
}
