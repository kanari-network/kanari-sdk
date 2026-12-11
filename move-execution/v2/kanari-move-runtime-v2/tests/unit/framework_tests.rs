use super::*;
use crate::move_runtime::MoveRuntime;
use kanari_types::error::KanariUnwrapExt;
use move_binary_format::file_format::{IdentifierIndex, StructFieldInformation};
use move_core_types::identifier::Identifier;
use std::ffi::OsString;
use std::sync::Mutex;

const OVERRIDE_ENV: &str = "KANARI_FRAMEWORK_ALLOW_INCOMPATIBLE";

static ENV_LOCK: Mutex<()> = Mutex::new(());

/// Restores the previous value even if the assertion fails, so this test
/// cannot leak the override into other framework-loading tests.
struct EnvGuard {
    previous: Option<OsString>,
}

impl EnvGuard {
    fn remove() -> Self {
        let previous = std::env::var_os(OVERRIDE_ENV);
        // SAFETY: access is serialized by ENV_LOCK and reverted on drop.
        unsafe { std::env::remove_var(OVERRIDE_ENV) };
        Self { previous }
    }

    fn set(value: &str) -> Self {
        let previous = std::env::var_os(OVERRIDE_ENV);
        // SAFETY: access is serialized by ENV_LOCK and reverted on drop.
        unsafe { std::env::set_var(OVERRIDE_ENV, value) };
        Self { previous }
    }
}

impl Drop for EnvGuard {
    fn drop(&mut self) {
        // SAFETY: same serialized access as the constructors above.
        unsafe {
            match self.previous.take() {
                Some(value) => std::env::set_var(OVERRIDE_ENV, value),
                None => std::env::remove_var(OVERRIDE_ENV),
            }
        }
    }
}

fn incompatible_framework_module() -> DiscoveredModule {
    let runtime = MoveRuntime::new_with_kanari_natives_in_memory().invariant("runtime");
    let (module_id, mut compiled) = runtime
        .list_modules()
        .into_iter()
        .filter_map(|id| {
            let bytes = runtime.get_module_bytes(&id)?;
            let compiled = CompiledModule::deserialize_with_defaults(&bytes).ok()?;
            Some((id, compiled))
        })
        .find(|(_, compiled)| {
            compiled.struct_defs.iter().any(|s| {
                matches!(
                    &s.field_information,
                    StructFieldInformation::Declared(fields) if !fields.is_empty()
                )
            })
        })
        .invariant("expected a module with declared struct fields");

    let replacement_name = Identifier::new("incompatible_override_field").invariant("identifier");
    let replacement_idx = IdentifierIndex(compiled.identifiers.len() as u16);
    compiled.identifiers.push(replacement_name);
    for struct_def in &mut compiled.struct_defs {
        if let StructFieldInformation::Declared(fields) = &mut struct_def.field_information
            && let Some(field) = fields.first_mut()
        {
            field.name = replacement_idx;
            break;
        }
    }

    let mut bytes = Vec::new();
    compiled.serialize(&mut bytes).invariant("serialize module");
    DiscoveredModule {
        module_id,
        module_name: "incompatible_override".to_string(),
        file_name: "incompatible_override.mv".to_string(),
        bytes,
        compiled,
        deps: Vec::new(),
    }
}

#[test]
fn incompatible_framework_upgrade_requires_explicit_override() {
    let _lock = ENV_LOCK.lock().expect("framework env lock poisoned");

    {
        let _no_override = EnvGuard::remove();
        let runtime = MoveRuntime::new_with_kanari_natives_in_memory().invariant("runtime");
        let err = save_framework_modules(&runtime, vec![incompatible_framework_module()], "stdlib")
            .expect_err("incompatible framework upgrade must fail without override");
        assert!(
            err.to_string().contains("KANARI_FRAMEWORK_ALLOW_INCOMPATIBLE=1"),
            "unexpected error: {err}"
        );
    }

    let _override = EnvGuard::set("1");
    let runtime = MoveRuntime::new_with_kanari_natives_in_memory().invariant("runtime");
    save_framework_modules(&runtime, vec![incompatible_framework_module()], "stdlib")
        .invariant("explicit override must allow the incompatible framework upgrade");
}
