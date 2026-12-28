use super::*;
use crate::move_runtime::MoveRuntime;
use kanari_types::error::KanariUnwrapExt;
use move_binary_format::file_format::{IdentifierIndex, StructFieldInformation};
use move_core_types::identifier::Identifier;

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
fn incompatible_framework_upgrade_is_rejected_without_a_legacy_override() {
    let runtime = MoveRuntime::new_with_kanari_natives_in_memory().invariant("runtime");
    let err = save_framework_modules(&runtime, vec![incompatible_framework_module()], "stdlib")
        .expect_err("incompatible framework upgrade must always fail");
    assert!(err.to_string().contains("Incompatible"), "unexpected error: {err}");
    assert!(err.to_string().contains("no legacy compatibility mode"), "{err}");
}
