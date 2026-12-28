// Copyright (c) KanariNetwork, Inc.
// SPDX-License-Identifier: Apache-2.0

use crate::{
    PageParams, RpcServerState, internal_error_response, invalid_params_response,
    parse_labeled_params, respond_with_serialize,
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

/// Parameters of `kanari_getNftsByCollection`: a bare collection id (legacy)
/// or `{ id, limit?, cursor? }`.
#[derive(serde::Deserialize)]
struct CollectionNftsParams {
    id: String,
    #[serde(flatten, default)]
    page: PageParams,
}

fn parse_collection_nfts_params(
    id: u64,
    params: &serde_json::Value,
) -> Result<CollectionNftsParams, Box<crate::RpcResponse>> {
    if let serde_json::Value::String(collection) = params {
        return Ok(CollectionNftsParams { id: collection.clone(), page: PageParams::default() });
    }
    parse_labeled_params::<CollectionNftsParams>(id, params, "id")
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

/// Parameters of `kanari_getOwnedNfts`: a bare owner string (legacy) or
/// `{ owner, limit?, cursor? }`.
#[derive(serde::Deserialize)]
struct OwnedNftsParams {
    owner: String,
    #[serde(flatten, default)]
    page: PageParams,
}

fn parse_owned_nfts_params(
    id: u64,
    params: &serde_json::Value,
) -> Result<OwnedNftsParams, Box<crate::RpcResponse>> {
    if let serde_json::Value::String(owner) = params {
        return Ok(OwnedNftsParams { owner: owner.clone(), page: PageParams::default() });
    }
    parse_labeled_params::<OwnedNftsParams>(id, params, "owner")
}

pub async fn handle_get_owned_nfts(state: &RpcServerState, request: &RpcRequest) -> RpcResponse {
    let params = match parse_owned_nfts_params(request.id, &request.params) {
        Ok(params) => params,
        Err(response) => return *response,
    };
    let owner = params.owner;

    let addr = match Address::parse_to_account_address_lenient(&owner) {
        Ok(a) => a,
        Err(_) => return invalid_params_response(request.id, "Invalid owner address format"),
    };

    let state_guard = state.engine.state_read();
    let mut owned_ids = match state_guard.get_owned_objects(&addr) {
        Ok(ids) => ids,
        Err(error) => return internal_error_response(request.id, format!("{error:#}")),
    };
    // Sorted ids make the cursor a stable resume point across pages.
    owned_ids.sort();
    owned_ids.dedup();

    let limit = params.page.effective_limit();
    let mut nfts = Vec::new();
    // Collection membership is only needed for objects whose own type does not
    // already identify them as NFTs, so it is built at most once, on demand.
    let mut collection_nft_ids: Option<HashSet<String>> = None;

    for id in owned_ids {
        if params.page.is_before_or_at_cursor(&id) {
            continue;
        }
        if nfts.len() >= limit {
            break;
        }
        let Ok(Some(obj)) = state_guard.get_object(&id) else {
            continue;
        };
        // `owner_kind` records the current address owner. Some existing
        // objects retain their former owner in the legacy `owner` field.
        if !matches!(&obj.owner_kind, ObjectOwnerKind::AddressOwner(owner)
            if Address::parse_to_account_address(owner).ok() == Some(addr))
        {
            continue;
        }
        let typed_as_nft = obj.type_name.ends_with(&format!(
            "::{}::{}",
            CollectionModule::NFT_MODULE,
            CollectionModule::NFT_STRUCT
        )) || Krc721Module::is_nft_object_type(&obj.type_name);
        let is_nft = if typed_as_nft {
            true
        } else {
            if collection_nft_ids.is_none() {
                let collection_ids = match state_guard.try_get_all_collection_ids() {
                    Ok(ids) => ids,
                    Err(error) => {
                        return internal_error_response(request.id, format!("{error:#}"));
                    }
                };
                let mut members = HashSet::new();
                for collection_id in collection_ids {
                    match state_guard.try_get_collection_nft_ids(&collection_id) {
                        Ok(ids) => members.extend(ids),
                        Err(error) => {
                            return internal_error_response(request.id, format!("{error:#}"));
                        }
                    }
                }
                collection_nft_ids = Some(members);
            }
            collection_nft_ids.as_ref().is_some_and(|members| members.contains(&id))
        };
        if is_nft {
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
    let page = match PageParams::parse(request.id, &request.params) {
        Ok(page) => page,
        Err(response) => return *response,
    };
    let state_guard = state.engine.state_read();
    let mut ids = match state_guard.try_get_all_collection_ids() {
        Ok(ids) => ids,
        Err(error) => return internal_error_response(request.id, format!("{error:#}")),
    };
    ids.sort();
    ids.dedup();
    let limit = page.effective_limit();
    let mut collections = Vec::new();

    for id in ids {
        if page.is_before_or_at_cursor(&id) {
            continue;
        }
        if collections.len() >= limit {
            break;
        }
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
    let params = match parse_collection_nfts_params(request.id, &request.params) {
        Ok(params) => params,
        Err(response) => return *response,
    };

    let state_guard = state.engine.state_read();
    let mut nft_ids = match state_guard.try_get_collection_nft_ids(&params.id) {
        Ok(ids) => ids,
        Err(error) => return internal_error_response(request.id, format!("{error:#}")),
    };
    nft_ids.sort();
    nft_ids.dedup();
    let limit = params.page.effective_limit();
    let mut nfts = Vec::new();

    for id in nft_ids {
        if params.page.is_before_or_at_cursor(&id) {
            continue;
        }
        if nfts.len() >= limit {
            break;
        }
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
