// Copyright (c) KanariNetwork, Inc.
// SPDX-License-Identifier: Apache-2.0

//! Token metadata is read from the canonical `CoinMetadata<T>` object.
//!
//! Display readers decode the object bytes directly. Metadata is never copied
//! into a separate value store.

use super::{AccountAddress, CoinModule, Deserialize, Result, StateManager};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CoinMetadataView {
    pub decimals: u8,
    pub name: String,
    pub symbol: String,
    pub description: String,
    pub icon_url: Option<String>,
}

#[derive(Deserialize)]
struct MoveString {
    bytes: Vec<u8>,
}

#[derive(Deserialize)]
struct MoveUrl {
    inner: MoveString,
}

#[derive(Deserialize)]
struct MoveOption<T> {
    vec: Vec<T>,
}

#[derive(Deserialize)]
struct ParsedCoinMetadata {
    id: AccountAddress,
    decimals: u8,
    // On-chain order is `name` then `symbol`
    // (see kanari_system::coin::CoinMetadata).
    name: MoveString,
    symbol: MoveString,
    description: MoveString,
    icon_url: MoveOption<MoveUrl>,
}

fn decode_coin_metadata(data: &[u8]) -> Option<CoinMetadataView> {
    // The UID is the object identity, not display data.
    let meta = bcs::from_bytes::<ParsedCoinMetadata>(data).ok()?;
    let _ = meta.id;
    (meta.decimals <= 9).then_some(CoinMetadataView {
        decimals: meta.decimals,
        name: String::from_utf8(meta.name.bytes).unwrap_or_default(),
        symbol: String::from_utf8(meta.symbol.bytes).unwrap_or_default(),
        description: String::from_utf8(meta.description.bytes).unwrap_or_default(),
        icon_url: meta
            .icon_url
            .vec
            .into_iter()
            .next()
            .and_then(|url| String::from_utf8(url.inner.bytes).ok()),
    })
}

impl StateManager {
    /// Read metadata from the unique canonical `CoinMetadata<T>` object.
    ///
    /// A missing, malformed, duplicated or non-canonical object is treated as
    /// "no metadata" for display purposes. Consensus never depends on this
    /// value: supply and balances are decoded from `TreasuryCap<T>`/`Coin<T>`.
    pub fn get_coin_metadata(&self, token_type: &str) -> Result<Option<CoinMetadataView>> {
        let object_type = CoinModule::coin_metadata_type(token_type);
        let objects = self.get_objects_by_type(&object_type)?;
        if objects.len() != 1 {
            if objects.len() > 1 {
                log::warn!(
                    "Multiple CoinMetadata objects for {token_type}: {}; refusing to pick one",
                    objects.len()
                );
            }
            return Ok(None);
        }
        Ok(decode_coin_metadata(&objects[0].1.data))
    }

    /// Get token decimals from the canonical metadata object.
    pub fn get_token_decimals(&self, token_type: &str) -> Result<Option<u8>> {
        Ok(self.get_coin_metadata(token_type)?.map(|meta| meta.decimals))
    }

    /// Get token name from the canonical metadata object.
    pub fn get_token_name(&self, token_type: &str) -> Result<Option<String>> {
        Ok(self
            .get_coin_metadata(token_type)?
            .map(|meta| meta.name)
            .filter(|name| !name.is_empty()))
    }

    /// Get token symbol from the canonical metadata object.
    pub fn get_token_symbol(&self, token_type: &str) -> Result<Option<String>> {
        Ok(self
            .get_coin_metadata(token_type)?
            .map(|meta| meta.symbol)
            .filter(|symbol| !symbol.is_empty()))
    }

    /// Get token description from the canonical metadata object.
    pub fn get_token_description(&self, token_type: &str) -> Result<Option<String>> {
        Ok(self
            .get_coin_metadata(token_type)?
            .map(|meta| meta.description)
            .filter(|description| !description.is_empty()))
    }

    /// Get token icon URL from the canonical metadata object.
    pub fn get_token_icon_url(&self, token_type: &str) -> Result<Option<String>> {
        Ok(self.get_coin_metadata(token_type)?.and_then(|meta| meta.icon_url))
    }
}
