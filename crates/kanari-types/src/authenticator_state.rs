// Copyright (c) KanariNetwork, Inc.
// SPDX-License-Identifier: Apache-2.0

//! Rust mirror of `kanari_system::authenticator_state`: the on-chain
//! zkLogin authenticator state (VK pin registry). Keep the type layout
//! in lockstep with the Move struct: `id: UID, admin: address,
//! vk_pins: vector<vector<u8>>` (BCS).

/// Authenticator-state module constants and utilities, mirroring
/// `kanari_system::authenticator_state`.
pub struct AuthenticatorStateModule;

impl AuthenticatorStateModule {
    pub const MODULE: &'static str = "authenticator_state";
    pub const STATE_STRUCT: &'static str = "AuthenticatorState";

    /// Expected size of one VK fingerprint pin (SHA-256 of compressed VK).
    pub const PIN_BYTES: usize = 32;

    /// Fully qualified `AuthenticatorState` object type.
    pub fn state_type() -> String {
        format!(
            "{}::{}::{}",
            crate::address::Address::KANARI_SYSTEM_ADDRESS,
            Self::MODULE,
            Self::STATE_STRUCT
        )
    }

    /// Parse the `vk_pins` field out of BCS-encoded `AuthenticatorState`
    /// object data: `UID (32B) || admin (32B) || BCS vector(BCS bytes[32])`.
    /// BCS vector/string lengths are ULEB128, not fixed u64. Returns every
    /// pin. Malformed, non-canonical, or trailing-byte encodings fail
    /// closed with `Err`.
    pub fn parse_vk_pins(data: &[u8]) -> Result<Vec<[u8; 32]>, String> {
        fn read_uleb128(data: &[u8], pos: &mut usize) -> Result<u64, String> {
            let mut value: u64 = 0;
            let mut shift = 0u32;
            let start = *pos;
            loop {
                let byte = *data.get(*pos).ok_or("truncated authenticator state")?;
                *pos += 1;
                if shift >= 64 {
                    return Err("bcs uleb128 overflow".to_string());
                }
                value |= u64::from(byte & 0x7f) << shift;
                if byte & 0x80 == 0 {
                    break;
                }
                shift += 7;
                if *pos - start > 10 {
                    return Err("bcs uleb128 overflow".to_string());
                }
            }
            // Canonical BCS requires the minimal encoding.
            let mut minimal = 1usize;
            let mut rest = value >> 7;
            while rest > 0 {
                minimal += 1;
                rest >>= 7;
            }
            if *pos - start != minimal {
                return Err("non-canonical bcs uleb128 length".to_string());
            }
            Ok(value)
        }

        let mut pos = 64usize; // skip UID + admin
        let count = read_uleb128(data, &mut pos)?;
        let mut pins = Vec::new();
        for _ in 0..count {
            let len = read_uleb128(data, &mut pos)?;
            if len != Self::PIN_BYTES as u64 {
                return Err(format!("vk pin length {len} != {}", Self::PIN_BYTES));
            }
            let end = pos.checked_add(Self::PIN_BYTES).ok_or("bcs overflow")?;
            let pin: [u8; 32] = data
                .get(pos..end)
                .ok_or("truncated authenticator state")?
                .try_into()
                .map_err(|_| "bad vk pin".to_string())?;
            pos = end;
            pins.push(pin);
        }
        if pos != data.len() {
            return Err("trailing bytes in authenticator state".to_string());
        }
        Ok(pins)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_vk_pins_roundtrip() {
        // BCS vector lengths are ULEB128: count=2, each pin len=32.
        let mut data = vec![7u8; 64];
        data.push(2);
        data.push(32);
        data.extend_from_slice(&[0xabu8; 32]);
        data.push(32);
        data.extend_from_slice(&[0xefu8; 32]);
        let pins = AuthenticatorStateModule::parse_vk_pins(&data).unwrap();
        assert_eq!(pins, vec![[0xabu8; 32], [0xefu8; 32]]);
        // Empty vector (genesis state) is a single 0x00 byte.
        let mut empty = vec![7u8; 64];
        empty.push(0);
        assert!(AuthenticatorStateModule::parse_vk_pins(&empty).unwrap().is_empty());
        assert!(AuthenticatorStateModule::parse_vk_pins(&data[..data.len() - 1]).is_err());
        assert!(AuthenticatorStateModule::parse_vk_pins(&data[..70]).is_err());
        let mut trailing = data.clone();
        trailing.push(0);
        assert!(AuthenticatorStateModule::parse_vk_pins(&trailing).is_err());
        assert_eq!(
            AuthenticatorStateModule::state_type(),
            format!(
                "{}::authenticator_state::AuthenticatorState",
                crate::address::Address::KANARI_SYSTEM_ADDRESS
            )
        );
    }
}
