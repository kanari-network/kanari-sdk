// Copyright (c) KanariNetwork, Inc.
// SPDX-License-Identifier: Apache-2.0

use kanari_rpc_api::{
    GetObjectByRefRequest, GetObjectsRequest, ModuleInfo, ObjectInfo, RpcRequest, RpcResponse,
};
use kanari_types::address::{Address, normalize_object_type_name};
use move_binary_format::CompiledModule;

use crate::{
    PageParams, RpcServerState, internal_error_response, invalid_params_response, parse_params,
    respond_with_serialize,
};

fn extract_module_functions(bytecode: &[u8]) -> Vec<String> {
    CompiledModule::deserialize_with_defaults(bytecode)
        .ok()
        .map(|module| {
            module
                .function_defs
                .iter()
                .filter_map(|def| {
                    let handle = module.function_handle_at(def.function);
                    let name = module.identifier_at(handle.name).as_str().to_string();
                    (!name.is_empty()).then_some(name)
                })
                .collect()
        })
        .unwrap_or_default()
}

fn extract_module_dependencies(bytecode: &[u8]) -> Vec<String> {
    let mut dependencies = CompiledModule::deserialize_with_defaults(bytecode)
        .ok()
        .map(|module| {
            module
                .immediate_dependencies()
                .into_iter()
                .map(|dependency| {
                    format!(
                        "{}::{}",
                        dependency.address().to_hex_literal(),
                        dependency.name().as_str()
                    )
                })
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    dependencies.sort_unstable();
    dependencies.dedup();
    dependencies
}

fn build_object_info(id: String, obj: kanari_adapter::changeset::CreatedObject) -> ObjectInfo {
    // Digest must be the canonical object_digest_v1 (same value
    // `get_object_by_ref` and runtime ref checks compare against);
    // hashing raw data bytes here produced refs no validator accepts.
    let digest = obj.digest(&id);
    ObjectInfo {
        id,
        owner: format!("{:#x}", obj.owner),
        owner_kind: obj.owner_kind,
        type_name: obj.type_name,
        data: obj.data,
        version: obj.version,
        digest: Some(digest),
    }
}

/// Handle get module
pub async fn handle_get_module(state: &RpcServerState, request: &RpcRequest) -> RpcResponse {
    #[derive(serde::Deserialize)]
    struct GetModuleParams {
        address: String,
        name: String,
    }

    let params: GetModuleParams = match parse_params(request.id, &request.params) {
        Ok(p) => p,
        Err(response) => return *response,
    };

    // Canonicalize the address up front: short (`0x2`) and padded
    // spellings resolve identically, and the response echoes the
    // canonical padded form like every other module endpoint here.
    let canonical_address = match Address::parse_to_account_address(&params.address) {
        Ok(addr) => addr.to_hex_literal(),
        Err(_) => {
            return invalid_params_response(
                request.id,
                format!("Invalid address: {}", params.address),
            );
        }
    };

    // Get module bytecode from Move storage
    match state.engine.try_get_module_bytecode(&canonical_address, &params.name) {
        Ok(Some(bytecode)) => {
            let functions = extract_module_functions(&bytecode);
            let module_info = ModuleInfo {
                address: canonical_address,
                name: params.name,
                bytecode_hash: hex::encode(&blake3::hash(&bytecode).as_bytes()[..]),
                size: bytecode.len(),
                dependencies: extract_module_dependencies(&bytecode),
                function_count: functions.len(),
                functions,
            };
            respond_with_serialize(request.id, module_info)
        }
        Ok(None) => internal_error_response(request.id, "Module not found"),
        Err(error) => internal_error_response(
            request.id,
            format!("Failed to load module bytecode: {error:#}"),
        ),
    }
}

/// Handle list modules
pub async fn handle_list_modules(state: &RpcServerState, request: &RpcRequest) -> RpcResponse {
    let page = match PageParams::parse(request.id, &request.params) {
        Ok(page) => page,
        Err(response) => return *response,
    };
    // Get modules from Move storage instead of contracts
    let modules_data = state.engine.list_all_modules();
    // Sort by the canonical cursor key first: bytecode deserialization below
    // is the expensive part, so only the requested page is materialized.
    let mut entries: Vec<(String, String, String)> = modules_data
        .iter()
        .map(|(address, name)| {
            let canonical = Address::parse_to_account_address(address)
                .map(|a| a.to_hex_literal())
                .unwrap_or_else(|_| address.clone());
            (format!("{canonical}::{name}"), address.clone(), name.clone())
        })
        .collect();
    entries.sort_by(|a, b| a.0.cmp(&b.0));

    let limit = page.effective_limit();
    let mut modules = Vec::new();
    for (key, address, name) in entries {
        if page.is_before_or_at_cursor(&key) {
            continue;
        }
        if modules.len() >= limit {
            break;
        }
        let bytecode_opt = match state.engine.try_get_module_bytecode(&address, &name) {
            Ok(bytecode) => bytecode,
            Err(error) => {
                return internal_error_response(
                    request.id,
                    format!("Failed to load module bytecode: {error:#}"),
                );
            }
        };
        let functions = bytecode_opt.as_deref().map(extract_module_functions).unwrap_or_default();
        let dependencies =
            bytecode_opt.as_deref().map(extract_module_dependencies).unwrap_or_default();
        modules.push(ModuleInfo {
            // Canonical padded form, matching get_module/verify_module.
            address: Address::parse_to_account_address(&address)
                .map(|a| a.to_hex_literal())
                .unwrap_or(address),
            name,
            bytecode_hash: bytecode_opt
                .as_ref()
                .map(|b| hex::encode(&blake3::hash(b).as_bytes()[..]))
                .unwrap_or_else(|| "unknown".to_string()),
            size: bytecode_opt.as_ref().map(|b| b.len()).unwrap_or(0),
            dependencies,
            function_count: functions.len(),
            functions,
        });
    }

    respond_with_serialize(request.id, modules)
}

/// Handle verify module
pub async fn handle_verify_module(_state: &RpcServerState, request: &RpcRequest) -> RpcResponse {
    #[derive(serde::Deserialize)]
    struct VerifyParams {
        module_bytes: Vec<u8>,
    }

    let params: VerifyParams = match parse_params(request.id, &request.params) {
        Ok(p) => p,
        Err(response) => return *response,
    };

    // The RPC dispatcher polls this handler on its bounded blocking pool.
    match CompiledModule::deserialize_with_defaults(&params.module_bytes) {
        Ok(module) => {
            let module_id = module.self_id();
            RpcResponse {
                jsonrpc: crate::constants::JSONRPC_VERSION.to_string(),
                result: Some(serde_json::json!({
                    "valid": true,
                    "address": module_id.address().to_hex_literal(),
                    "name": module_id.name().as_str()
                })),
                error: None,
                id: request.id,
            }
        }
        Err(e) => RpcResponse {
            jsonrpc: crate::constants::JSONRPC_VERSION.to_string(),
            result: Some(serde_json::json!({
                "valid": false,
                "error": e.to_string()
            })),
            error: None,
            id: request.id,
        },
    }
}

/// Handle get object request
pub async fn handle_get_object(state: &RpcServerState, request: &RpcRequest) -> RpcResponse {
    let req: kanari_rpc_api::GetObjectRequest = match parse_params(request.id, &request.params) {
        Ok(r) => r,
        Err(response) => return *response,
    };

    // Canonicalize short object ids (`0x3`) to the stored padded form
    // so lookups and the echoed id agree with every other endpoint.
    let id = kanari_types::object::canonical_object_id(&req.object_id)
        .unwrap_or_else(|| req.object_id.clone());
    let state_guard = state.engine.state_read();

    if let Ok(Some(obj)) = state_guard.get_object(&id) {
        return respond_with_serialize(request.id, build_object_info(id, obj));
    }

    internal_error_response(request.id, "Object not found")
}

/// Handle get owned objects request
pub async fn handle_get_owned_objects(state: &RpcServerState, request: &RpcRequest) -> RpcResponse {
    let req: kanari_rpc_api::GetOwnedObjectsRequest =
        match parse_params(request.id, &request.params) {
            Ok(r) => r,
            Err(response) => return *response,
        };

    // Parse owner address (lenient: the zero address owns shared system
    // objects and must be queryable here).
    let owner_addr =
        match kanari_types::address::Address::parse_to_account_address_lenient(&req.owner) {
            Ok(addr) => addr,
            Err(e) => {
                return invalid_params_response(
                    request.id,
                    format!("Invalid owner address: {}", e),
                );
            }
        };

    let state_guard = state.engine.state_read();

    // Get all owned object IDs for the owner
    let owned_ids = match state_guard.get_owned_objects(&owner_addr) {
        Ok(ids) => ids,
        Err(e) => {
            return internal_error_response(
                request.id,
                format!("Failed to get owned objects: {}", e),
            );
        }
    };

    // Filter objects by type if specified, bounded by the page size.
    let limit = req
        .limit
        .unwrap_or(crate::constants::DEFAULT_OBJECT_PAGE_SIZE)
        .clamp(1, crate::constants::MAX_OBJECT_PAGE_SIZE);
    let mut objects = Vec::new();
    let mut next_cursor = None;
    for uid in owned_ids {
        // Exclusive lexicographic cursor (ids are sorted): a cursor object
        // spent between pages still positions the walk instead of stalling it.
        if req.cursor.as_deref().is_some_and(|cursor| uid.as_str() <= cursor) {
            continue;
        }
        if let Ok(Some(obj)) = state_guard.get_object(&uid) {
            // If object_type filter is specified, check if it matches.
            // Compare normalized forms so padding differences between
            // the filter and the stored type cannot hide matches.
            if let Some(ref filter_type) = req.object_type
                && !normalize_object_type_name(&obj.type_name)
                    .contains(&normalize_object_type_name(filter_type))
            {
                continue;
            }

            objects.push(build_object_info(uid.clone(), obj));
            if objects.len() >= limit {
                next_cursor = Some(uid);
                break;
            }
        }
    }

    // Return the filtered list of objects
    respond_with_serialize(
        request.id,
        kanari_rpc_api::OwnedObjectsResponse {
            summary: Some(kanari_rpc_api::OwnerObjectSummary {
                owner: req.owner,
                total_objects: objects.len(),
                object_changes_hint: "Use kanari_getObject for object-first reads and transaction effects for mutations".to_string(),
            }),
            objects,
            next_cursor,
        },
    )
}

/// Handle get objects by type request
pub async fn handle_get_objects_by_type(
    state: &RpcServerState,
    request: &RpcRequest,
) -> RpcResponse {
    let req: kanari_rpc_api::GetObjectsByTypeRequest =
        match parse_params(request.id, &request.params) {
            Ok(r) => r,
            Err(response) => return *response,
        };

    let limit = req
        .limit
        .unwrap_or(crate::constants::DEFAULT_OBJECT_PAGE_SIZE)
        .clamp(1, crate::constants::MAX_OBJECT_PAGE_SIZE);
    let (objects, next_cursor) = match state.engine.query_objects_paged(
        None,
        None,
        Some(&req.object_type),
        None,
        None,
        Some(limit),
        req.cursor.as_deref(),
    ) {
        Ok(page) => page,
        Err(e) => {
            return internal_error_response(
                request.id,
                format!("Failed to get objects by type: {}", e),
            );
        }
    };

    respond_with_serialize(
        request.id,
        kanari_rpc_api::OwnedObjectsResponse { objects, summary: None, next_cursor },
    )
}

pub async fn handle_get_objects(state: &RpcServerState, request: &RpcRequest) -> RpcResponse {
    let req: GetObjectsRequest = match parse_params(request.id, &request.params) {
        Ok(r) => r,
        Err(response) => return *response,
    };
    let limit = req
        .limit
        .unwrap_or(crate::constants::DEFAULT_OBJECT_PAGE_SIZE)
        .clamp(1, crate::constants::MAX_OBJECT_PAGE_SIZE);

    let (objects, next_cursor) = match state.engine.query_objects_paged(
        req.owner.as_deref(),
        req.owner_kind,
        req.object_type.as_deref(),
        req.min_version,
        req.max_version,
        Some(limit),
        req.cursor.as_deref(),
    ) {
        Ok(page) => page,
        Err(e) => {
            return internal_error_response(request.id, format!("Failed to query objects: {}", e));
        }
    };

    respond_with_serialize(
        request.id,
        kanari_rpc_api::OwnedObjectsResponse {
            summary: Some(kanari_rpc_api::OwnerObjectSummary {
                owner: req.owner.unwrap_or_else(|| "*".to_string()),
                total_objects: objects.len(),
                object_changes_hint:
                    "Prefer object refs and object graph edges for versioned/object-centric reads"
                        .to_string(),
            }),
            objects,
            next_cursor,
        },
    )
}

pub async fn handle_get_object_by_ref(state: &RpcServerState, request: &RpcRequest) -> RpcResponse {
    let req: GetObjectByRefRequest = match parse_params(request.id, &request.params) {
        Ok(r) => r,
        Err(response) => return *response,
    };

    match state.engine.get_object_by_ref(&req.object_ref) {
        Ok(Some(object)) => respond_with_serialize(request.id, object),
        Ok(None) => internal_error_response(request.id, "Object ref not found"),
        Err(e) => {
            internal_error_response(request.id, format!("Failed to resolve object ref: {}", e))
        }
    }
}

/// Handle get account packages (published modules for an address, same shape as list_modules)
pub async fn handle_get_account_packages(
    state: &RpcServerState,
    request: &RpcRequest,
) -> RpcResponse {
    #[derive(serde::Deserialize)]
    struct GetAccountPackagesParams {
        address: String,
    }

    let params: GetAccountPackagesParams = match parse_params(request.id, &request.params) {
        Ok(p) => p,
        Err(response) => return *response,
    };

    let owner_addr =
        match kanari_types::address::Address::parse_to_account_address_lenient(&params.address) {
            Ok(addr) => addr,
            Err(e) => {
                return invalid_params_response(request.id, format!("Invalid address: {}", e));
            }
        };
    let modules_data = state.engine.list_all_modules();
    let modules: Vec<ModuleInfo> = modules_data
        .iter()
        // Compare parsed addresses, not strings: short (`0x3`) and padded
        // (`0x000…003`) spellings of the same address must match.
        .filter(|(address, _)| {
            kanari_types::address::Address::parse_to_account_address(address)
                .map(|parsed| parsed == owner_addr)
                .unwrap_or(false)
        })
        .map(|(address, name)| {
            let bytecode_opt = state.engine.get_module_bytecode(address, name);
            let functions =
                bytecode_opt.as_deref().map(extract_module_functions).unwrap_or_default();
            let dependencies =
                bytecode_opt.as_deref().map(extract_module_dependencies).unwrap_or_default();
            ModuleInfo {
                address: address.clone(),
                name: name.clone(),
                bytecode_hash: bytecode_opt
                    .as_ref()
                    .map(|b| hex::encode(&blake3::hash(b).as_bytes()[..]))
                    .unwrap_or_else(|| "unknown".to_string()),
                size: bytecode_opt.as_ref().map(|b| b.len()).unwrap_or(0),
                dependencies,
                function_count: functions.len(),
                functions,
            }
        })
        .collect();

    respond_with_serialize(request.id, modules)
}

#[cfg(test)]
mod tests {
    use super::*;
    use kanari_adapter::changeset::CreatedObject;
    use kanari_types::transaction::ObjectOwnerKind;
    use move_core_types::account_address::AccountAddress;

    #[test]
    fn object_info_digest_matches_canonical_object_digest() {
        // Regression: build_object_info once hashed raw data bytes
        // (blake3(data)) instead of object_digest_v1, so refs built from
        // getObject responses never matched get_object_by_ref.
        let owner = AccountAddress::from_hex_literal(
            "0x3ba63b92aac5f2bff87e580e820b61faf1c5fe9ae12f0bc8addd931a340b3146",
        )
        .unwrap();
        let created = CreatedObject {
            owner,
            owner_kind: ObjectOwnerKind::address_owner(&owner),
            uid: None,
            id: None,
            type_name: "0x2::coin::Coin<0x2::kanari::KANARI>".to_string(),
            data: vec![7u8; 40],
            version: 3,
        };
        let id = "0xa0daf7267a6d8a132ea85f2ef522b8d47080e22504e5669a88c8ff7b0c93dd97".to_string();
        let info = build_object_info(id.clone(), created.clone());
        assert_eq!(info.digest.as_deref(), Some(created.digest(&id).as_str()));
    }
}
