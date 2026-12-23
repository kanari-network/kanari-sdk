// Copyright (c) KanariNetwork, Inc.
// SPDX-License-Identifier: Apache-2.0

use clap::*;
use move_package::source_package::layout::SourcePackageLayout;
use std::{
    fmt::Display,
    fs::{File, create_dir_all},
    io::Write,
    path::{Path, PathBuf},
};

// --- Kanari Network Fixed Addresses and Names ---
// These are standard addresses required for Move compilation in the Kanari ecosystem.
pub const MOVE_STDLIB_ADDR_NAME: &str = "std";
pub const MOVE_STDLIB_ADDR_VALUE: &str = "0x1";
pub const KANARI_SYSTEM_ADDR_NAME: &str = "kanari_system";
pub const KANARI_SYSTEM_ADDR_VALUE: &str = "0x2";

/// Create a new Move package with name `name` at `path`. If `path` is not provided the package
/// will be created in the directory `name`.
#[derive(Parser)]
#[clap(name = "new")]
pub struct New {
    /// The name of the package to be created.
    pub name: String,
}

impl New {
    /// Execute the command using default (empty) dependencies, addresses, and custom strings.
    pub fn execute_with_defaults(self, path: Option<PathBuf>) -> anyhow::Result<()> {
        self.execute(
            path,
            std::iter::empty::<(&str, &str)>(),
            std::iter::empty::<(&str, &str)>(),
            "",
        )
    }

    /// Main logic to create the package, including manifest, source file, and tests.
    pub fn execute(
        self,
        path: Option<PathBuf>,
        deps: impl IntoIterator<Item = (impl Display, impl Display)>,
        addrs: impl IntoIterator<Item = (impl Display, impl Display)>,
        custom: &str, // anything else that needs to end up being in Move.toml (or empty string)
    ) -> anyhow::Result<()> {
        let Self { name } = self;
        // The name becomes a path component and Move identifiers; reject
        // separators, `..`, braces, whitespace and other injection shapes.
        let mut chars = name.chars();
        anyhow::ensure!(
            chars.next().is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
                && chars.all(|c| c.is_ascii_alphanumeric() || c == '_'),
            "invalid Move package name {name:?}: expected [A-Za-z_][A-Za-z0-9_]*"
        );
        let p: PathBuf;

        // Determine the root path for the new package
        let path: &Path = match path {
            Some(path) => {
                p = path;
                &p
            }
            None => Path::new(&name),
        };

        // 1. Create directory structure. The manifest and source file below
        // are opened with truncation, so refuse to touch an existing package.
        let manifest_path = path.join(SourcePackageLayout::Manifest.path());
        if manifest_path.exists() {
            anyhow::bail!(
                "a Move package already exists at {} (found {}); refusing to overwrite it",
                path.display(),
                manifest_path.display()
            );
        }
        create_dir_all(path.join(SourcePackageLayout::Sources.path()))?;

        // 2. Create the Move.toml manifest file
        let mut w = std::fs::File::create(&manifest_path)?;

        // 3. Create the initial source file (e.g., my_package/sources/my_package.move)
        let file_path =
            path.join(SourcePackageLayout::Sources.path()).join(format!("{}.move", name));
        let mut file =
            std::fs::OpenOptions::new().write(true).create_new(true).open(&file_path).map_err(
                |error| anyhow::anyhow!("cannot create {}: {error}", file_path.display()),
            )?;
        // Initial module declaration
        write!(file, "module {}::{} {{\n\n}}", name, name)?;

        // --- Write [package] section ---
        writeln!(
            w,
            r#"[package]
name = "{name}"
edition = "2024" # edition = "legacy" to use legacy (2024) Move
# license = ""           # e.g., "MIT", "GPL", "Apache 2.0"
# authors = ["..."]      # e.g., ["Joe Smith (joesmith@noemail.com)", "John Snow (johnsnow@noemail.com)"]"#
        )?;

        // Write custom package dependencies (if any)
        for (dep_name, dep_val) in deps {
            writeln!(w, "{dep_name} = {dep_val}")?;
        }

        // --- Write [dependencies] section ---
        writeln!(
            w,
            r#"
[dependencies]
# Dependencies point to the Kanari SDK for framework and stdlib
KanariSystem = {{ git = "https://github.com/kanari-network/kanari-sdk.git", subdir = "crates/kanari-frameworks/packages/kanari-system", rev = "kanari-sdk" }}
MoveStdlib = {{ git = "https://github.com/kanari-network/kanari-sdk.git", subdir = "crates/kanari-frameworks/packages/move-stdlib", rev = "kanari-sdk" }}
# For remote import, use the `{{ git = "...", subdir = "...", rev = "..." }}`.
# Revision can be a branch, a tag, and a commit hash.
# MyRemotePackage = {{ git = "https://some.remote/host.git", subdir = "remote/path", rev = "main" }}

# For local dependencies use `local = path`. Path is relative to the package root
# Local = {{ local = "../path/to" }}

# To resolve a version conflict and force a specific version for dependency
# override use `override = true`
# Override = {{ local = "../conflicting/version", override = true }}"#
        )?;

        // Write custom named addresses (if any)
        for (addr_name, addr_val) in addrs {
            writeln!(w, "{addr_name} = \"{addr_val}\"")?;
        }

        // --- Write [addresses] section ---
        // Default to 0x0 for the package address (will be overridden by CLI on publish)
        let address = "0x0";

        writeln!(
            w,
            r#"
[addresses]
{name} = "{address}"
std = "0x1"
kanari_system = "0x2"
# Named addresses will be accessible in Move as `@name`. They're also exported:
# for example, `std = "0x1"` is exported by the Standard Library.
# alice = "0xA11CE"

[dev-dependencies]
# The dev-dependencies section allows overriding dependencies for `--test` and
# `--dev` modes. You can introduce test-only dependencies here.
# Local = {{ local = "../path/to/dev-build" }}

[dev-addresses]
# The dev-addresses section allows overwriting named addresses for the `--test`
# and `--dev` modes.
# alice = "0xB0B""#
        )?;

        // custom addition in the end
        if !custom.is_empty() {
            writeln!(w, "{}", custom)?;
        }

        // 4. Create tests directory and basic test file
        create_dir_all(path.join("tests"))?;

        let test_file_path = path.join("tests").join(format!("{}_tests.move", name));
        let mut test_file = File::create(test_file_path)?;
        write!(
            test_file,
            r#"#[test_only]
module {}::{}_tests {{

}}"#,
            name, name
        )?;

        // 5. Create .gitignore file
        create_gitignore(path)?;

        Ok(())
    }
}

/// Helper function to create the .gitignore file.
fn create_gitignore(project_path: &Path) -> std::io::Result<()> {
    let gitignore_content = r#"# Move build output
build/

# Move cache
.move/

# IDE
.idea/
.vscode/

# OS
.DS_Store
Thumbs.db

# Move coverage and test files
*.coverage
*.test
"#;

    std::fs::write(project_path.join(".gitignore"), gitignore_content)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn new_creates_package_layout() {
        let dir = tempfile::tempdir().unwrap();
        let pkg = dir.path().join("hello");
        New { name: "hello".to_string() }.execute_with_defaults(Some(pkg.clone())).unwrap();
        assert!(pkg.join("Move.toml").is_file());
        assert!(pkg.join("sources").join("hello.move").is_file());
        assert!(pkg.join("tests").join("hello_tests.move").is_file());
    }

    #[test]
    fn new_refuses_to_overwrite_an_existing_package() {
        let dir = tempfile::tempdir().unwrap();
        let pkg = dir.path().join("pkg");
        New { name: "pkg".to_string() }.execute_with_defaults(Some(pkg.clone())).unwrap();
        let manifest = pkg.join("Move.toml");
        let source = pkg.join("sources").join("pkg.move");
        let manifest_before = std::fs::read_to_string(&manifest).unwrap();
        let source_before = std::fs::read_to_string(&source).unwrap();

        let err = New { name: "pkg".to_string() }
            .execute_with_defaults(Some(pkg.clone()))
            .expect_err("re-running move new on an existing package must fail");
        assert!(format!("{err:#}").contains("already exists"), "{err:#}");
        assert_eq!(std::fs::read_to_string(&manifest).unwrap(), manifest_before);
        assert_eq!(std::fs::read_to_string(&source).unwrap(), source_before);
    }
}
