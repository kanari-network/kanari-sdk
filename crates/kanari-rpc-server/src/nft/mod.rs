// Copyright (c) KanariNetwork, Inc.
// SPDX-License-Identifier: Apache-2.0

use crate::{
    RpcServerState, internal_error_response, invalid_params_response, parse_labeled_params,
    respond_with_serialize,
};
use kanari_rpc_api::{RpcRequest, RpcResponse};
use kanari_types::address::Address;
use kanari_types::collection::CollectionModule;
use kanari_types::krc_721::Krc721Module;
use kanari_types::transaction::ObjectOwnerKind;
use serde::Deserialize;
use serde_json::json;
use std::collections::HashSet;
#[allow(dead_code)]
#[derive(Deserialize)]
struct MoveString {
    bytes: Vec<u8>,
}

#[allow(dead_code)]
#[derive(Deserialize)]
struct MoveUrl {
    inner: MoveString,
}

#[allow(dead_code)]
#[derive(Deserialize)]
struct UniversalStandardNft {
    _id: [u8; 32],
    name: MoveString,
    image_url: MoveUrl,
    description: MoveString,
    attribute_keys: Vec<MoveString>,
    attribute_values: Vec<MoveString>,
    number: MoveString,
    collection_id: [u8; 32],
    creator: [u8; 32],
}

#[derive(Deserialize)]
struct Krc721Nft {
    _id: [u8; 32],
    collection: [u8; 32],
    number: u64,
    name: MoveString,
    description: Option<MoveString>,
    image_url: Option<MoveUrl>,
    attributes: Vec<(MoveString, MoveString)>,
}

#[allow(dead_code)]
#[derive(Deserialize)]
struct ParsedCollection {
    _id: [u8; 32],
    name: MoveString,
    description: MoveString,
    banner_url: MoveUrl,
    website_url: MoveUrl,
    creator: [u8; 32],
    max_supply: u64,
}

fn parse_any_nft(type_tag: &str, data: &[u8]) -> Option<serde_json::Value> {
    if Krc721Module::is_nft_object_type(type_tag)
        && let Ok(parsed) = bcs::from_bytes::<Krc721Nft>(data)
    {
        let (keys, values): (Vec<_>, Vec<_>) = parsed
            .attributes
            .iter()
            .map(|(key, value)| (move_str_to_string(key), move_str_to_string(value)))
            .unzip();
        return Some(json!({
            "name": move_str_to_string(&parsed.name),
            "image_url": parsed.image_url.map(|url| move_str_to_string(&url.inner)),
            "description": parsed.description.map(|value| move_str_to_string(&value)),
            "number": parsed.number.to_string(),
            "collection_id": format!("0x{}", hex::encode(parsed.collection)),
            "attributes": { "keys": keys, "values": values }
        }));
    }
    if let Ok(parsed) = bcs::from_bytes::<UniversalStandardNft>(data) {
        return Some(json!({
            "name": move_str_to_string(&parsed.name),
            "image_url": move_str_to_string(&parsed.image_url.inner),
            "description": move_str_to_string(&parsed.description),
            "number": move_str_to_string(&parsed.number),
            "creator": format!("0x{}", hex::encode(parsed.creator)),
            "attributes": {
                "keys": move_str_vec_to_strings(&parsed.attribute_keys),
                "values": move_str_vec_to_strings(&parsed.attribute_values),
            }
        }));
    }
    None
}

fn move_str_to_string(m: &MoveString) -> String {
    String::from_utf8_lossy(&m.bytes).to_string()
}

fn move_str_vec_to_strings(vec: &[MoveString]) -> Vec<String> {
    vec.iter().map(move_str_to_string).collect()
}

/// Single-labeled-parameter tolerance: the OpenAPI shape is a bare value
/// (`params = "0x..."`), but some clients wrap it as `{ "field": value }`.
/// Accept both so one wire change cannot strand either caller.
struct LabeledSingleParam {
    value: String,
}

impl<'de> Deserialize<'de> for LabeledSingleParam {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let map = serde_json::Map::<String, serde_json::Value>::deserialize(deserializer)?;
        let value = map
            .values()
            .next()
            .and_then(|v| v.as_str())
            .ok_or_else(|| {
                serde::de::Error::custom(
                    "expected a single string param or { \"field\": \"value\" }",
                )
            })?
            .to_string();
        Ok(LabeledSingleParam { value })
    }
}

fn parse_single_string_param(
    id: u64,
    params: &serde_json::Value,
    field: &str,
) -> Result<String, Box<crate::RpcResponse>> {
    if let serde_json::Value::String(s) = params {
        return Ok(s.clone());
    }
    match parse_labeled_params::<LabeledSingleParam>(id, params, field) {
        Ok(labeled) => Ok(labeled.value),
        Err(response) => Err(response),
    }
}

fn parse_collection_fields(
    obj: &kanari_adapter::changeset::CreatedObject,
) -> (String, String, String, String, u64) {
    let mut name = "Unknown Collection".to_string();
    let mut description = String::new();
    let mut banner_url = String::new();
    let mut website_url = String::new();
    let mut max_supply = 0u64;

    if CollectionModule::is_collection_type(&obj.type_name)
        && let Ok(parsed) = bcs::from_bytes::<ParsedCollection>(&obj.data)
    {
        name = move_str_to_string(&parsed.name);
        description = move_str_to_string(&parsed.description);
        banner_url = move_str_to_string(&parsed.banner_url.inner);
        website_url = move_str_to_string(&parsed.website_url.inner);
        max_supply = parsed.max_supply;
    }

    (name, description, banner_url, website_url, max_supply)
}

pub async fn handle_get_owned_nfts(state: &RpcServerState, request: &RpcRequest) -> RpcResponse {
    let owner: String = match parse_single_string_param(request.id, &request.params, "owner") {
        Ok(owner) => owner,
        Err(response) => return *response,
    };

    let addr = match Address::parse_to_account_address_lenient(&owner) {
        Ok(a) => a,
        Err(_) => return invalid_params_response(request.id, "Invalid owner address format"),
    };

    let state_guard = state.engine.state_read();
    let owned_ids = match state_guard.get_owned_objects(&addr) {
        Ok(ids) => ids,
        Err(error) => return internal_error_response(request.id, format!("{error:#}")),
    };

    let mut nfts = Vec::new();
    let collection_ids = match state_guard.try_get_all_collection_ids() {
        Ok(ids) => ids,
        Err(error) => return internal_error_response(request.id, format!("{error:#}")),
    };
    let mut collection_nft_ids = HashSet::new();
    for collection_id in collection_ids {
        match state_guard.try_get_collection_nft_ids(&collection_id) {
            Ok(ids) => collection_nft_ids.extend(ids),
            Err(error) => return internal_error_response(request.id, format!("{error:#}")),
        }
    }

    for id in owned_ids {
        if let Ok(Some(obj)) = state_guard.get_object(&id)
            // `owner_kind` records the current address owner. Some existing
            // objects retain their former owner in the legacy `owner` field.
            && matches!(&obj.owner_kind, ObjectOwnerKind::AddressOwner(owner)
                if Address::parse_to_account_address(owner).ok() == Some(addr))
            && (collection_nft_ids.contains(&id)
                    || obj
                        .type_name
                        .ends_with(&format!(
                        "::{}::{}",
                        CollectionModule::NFT_MODULE,
                        CollectionModule::NFT_STRUCT
                    ))
                    || Krc721Module::is_nft_object_type(&obj.type_name))
        {
            nfts.push(json!({
                "object_id": id,
                "type": obj.type_name,
                "owner": owner,
                "version": obj.version,
                "parsed": parse_any_nft(&obj.type_name, &obj.data),
                "data": obj.data,
            }));
        }
    }

    respond_with_serialize(request.id, nfts)
}

pub async fn handle_list_collections(state: &RpcServerState, request: &RpcRequest) -> RpcResponse {
    let state_guard = state.engine.state_read();
    let ids = match state_guard.try_get_all_collection_ids() {
        Ok(ids) => ids,
        Err(error) => return internal_error_response(request.id, format!("{error:#}")),
    };
    let mut collections = Vec::new();

    for id in ids {
        if let Ok(Some(obj)) = state_guard.get_object(&id) {
            let (name, description, banner_url, website_url, max_supply) =
                parse_collection_fields(&obj);

            collections.push(serde_json::json!({
                "id": id,
                "type": obj.type_name,
                "name": name,
                "description": description,
                "banner_url": banner_url,
                "website_url": website_url,
                "max_supply": max_supply,
                "owner": format!("{:#x}", obj.owner),
                "data": obj.data,
            }));
        }
    }
    respond_with_serialize(request.id, collections)
}

pub async fn handle_get_nfts_by_collection(
    state: &RpcServerState,
    request: &RpcRequest,
) -> RpcResponse {
    let coll_id: String = match parse_single_string_param(request.id, &request.params, "id") {
        Ok(id) => id,
        Err(response) => return *response,
    };

    let state_guard = state.engine.state_read();
    let nft_ids = match state_guard.try_get_collection_nft_ids(&coll_id) {
        Ok(ids) => ids,
        Err(error) => return internal_error_response(request.id, format!("{error:#}")),
    };
    let mut nfts = Vec::new();

    for id in nft_ids {
        if let Ok(Some(obj)) = state_guard.get_object(&id) {
            nfts.push(serde_json::json!({
                "object_id": id,
                "type": obj.type_name,
                "parsed": parse_any_nft(&obj.type_name, &obj.data),
                "data": obj.data,
            }));
        }
    }
    respond_with_serialize(request.id, nfts)
}
