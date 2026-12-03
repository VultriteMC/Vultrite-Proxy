//! Velocity Modern Forwarding (HMAC-SHA256) implementation.
//!
//! Wire-compatible with Vultrite (`crates/vultrite-core/src/net/proxy/velocity.rs`)
//! and Paper/Purpur Velocity forwarding v1.

use crate::protocol::{ProtoError, read_string_slice, read_varint_slice, write_string, write_varint};
use hmac::{Hmac, Mac};
use sha2::Sha256;
use std::net::IpAddr;
use uuid::Uuid;

type HmacSha256 = Hmac<Sha256>;

pub const VELOCITY_PLAYER_INFO_CHANNEL: &str = "velocity:player_info";
pub const FORWARDING_VERSION_MODERN: i32 = 1;

#[derive(Debug, Clone)]
pub struct GameProfileProperty {
    pub name: String,
    pub value: String,
    pub signature: Option<String>,
}

/// Decoded `CLoginPluginRequest` (`packet_id = 0x04`) from a Vultrite/Paper backend.
#[derive(Debug, Clone)]
pub struct LoginPluginRequest {
    pub message_id: i32,
    pub channel: String,
    pub data: Vec<u8>,
}

impl LoginPluginRequest {
    pub fn decode(payload: &[u8]) -> Result<Self, ProtoError> {
        let mut cursor = 0;
        let message_id = read_varint_slice(payload, &mut cursor)?;
        let channel = read_string_slice(payload, &mut cursor)?;
        let data = payload[cursor..].to_vec();
        Ok(Self {
            message_id,
            channel,
            data,
        })
    }
}

/// Builds the signed Velocity Modern Forwarding payload (`32-byte HMAC-SHA256 || data`)
/// ready to be wrapped inside `SLoginPluginResponse` (`packet_id = 0x02`).
pub fn build_velocity_forwarding_data(
    secret: &str,
    client_ip: IpAddr,
    uuid: Uuid,
    username: &str,
    properties: &[GameProfileProperty],
) -> Result<Vec<u8>, String> {
    if secret.is_empty() {
        return Err("forwarding_secret cannot be empty in modern mode".to_string());
    }

    let mut data = Vec::with_capacity(64 + username.len());
    // 1. Forwarding version = 1
    write_varint(FORWARDING_VERSION_MODERN, &mut data);
    // 2. Client real IP address string
    write_string(&client_ip.to_string(), &mut data);
    // 3. Player UUID (16 bytes big-endian)
    data.extend_from_slice(uuid.as_bytes());
    // 4. Player username
    write_string(username, &mut data);
    // 5. Game profile properties list
    write_varint(properties.len() as i32, &mut data);
    for prop in properties {
        write_string(&prop.name, &mut data);
        write_string(&prop.value, &mut data);
        match &prop.signature {
            Some(sig) => {
                data.push(1);
                write_string(sig, &mut data);
            }
            None => data.push(0),
        }
    }

    let mut mac = HmacSha256::new_from_slice(secret.as_bytes())
        .map_err(|e| format!("Invalid HMAC key: {e}"))?;
    mac.update(&data);
    let signature = mac.finalize().into_bytes();

    let mut signed = Vec::with_capacity(32 + data.len());
    signed.extend_from_slice(&signature);
    signed.extend_from_slice(&data);
    Ok(signed)
}

/// Encodes `SLoginPluginResponse` (`packet_id = 0x02`) payload for a Velocity request.
pub fn encode_login_plugin_response(message_id: i32, data: Option<&[u8]>) -> Vec<u8> {
    let mut out = Vec::with_capacity(16 + data.map_or(0, <[u8]>::len));
    write_varint(message_id, &mut out);
    match data {
        Some(bytes) => {
            out.push(1); // successful = true
            out.extend_from_slice(bytes);
        }
        None => {
            out.push(0); // successful = false
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::Ipv4Addr;

    #[test]
    fn velocity_hmac_signature_verifies_identically_to_vultrite() {
        let secret = "super-secret-vultrite-key-12345";
        let ip = IpAddr::V4(Ipv4Addr::new(192, 168, 1, 50));
        let uuid = Uuid::new_v4();
        let signed =
            build_velocity_forwarding_data(secret, ip, uuid, "ZNRiver", &[]).expect("signed");

        assert!(signed.len() > 32);
        let (sig, body) = signed.split_at(32);

        // Verify exact HMAC-SHA256 just like Vultrite's `velocity::check_integrity`
        let mut verifier = HmacSha256::new_from_slice(secret.as_bytes()).unwrap();
        verifier.update(body);
        assert!(verifier.verify_slice(sig).is_ok());

        // Parse back version, IP, UUID, username
        let mut cursor = 0;
        assert_eq!(read_varint_slice(body, &mut cursor).unwrap(), 1);
        assert_eq!(read_string_slice(body, &mut cursor).unwrap(), "192.168.1.50");
        assert_eq!(&body[cursor..cursor + 16], uuid.as_bytes());
        cursor += 16;
        assert_eq!(read_string_slice(body, &mut cursor).unwrap(), "ZNRiver");
        assert_eq!(read_varint_slice(body, &mut cursor).unwrap(), 0);
    }
}
