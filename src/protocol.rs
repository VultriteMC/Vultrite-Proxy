use thiserror::Error;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use uuid::Uuid;

#[derive(Error, Debug)]
pub enum ProtoError {
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("VarInt exceeds 5 bytes")]
    VarIntTooBig,
    #[error("Packet exceeds maximum allowed size ({0} bytes)")]
    PacketTooLarge(usize),
    #[error("Invalid UTF-8 string")]
    InvalidUtf8,
    #[error("Unexpected EOF while parsing packet")]
    UnexpectedEof,
}

pub fn write_varint(mut val: i32, out: &mut Vec<u8>) {
    let mut v = val as u32;
    loop {
        if (v & !0x7F) == 0 {
            out.push(v as u8);
            break;
        }
        out.push(((v & 0x7F) | 0x80) as u8);
        v >>= 7;
    }
    let _ = &mut val;
}

pub fn read_varint_slice(buf: &[u8], cursor: &mut usize) -> Result<i32, ProtoError> {
    let mut num_read = 0u32;
    let mut result = 0i32;
    loop {
        if *cursor >= buf.len() {
            return Err(ProtoError::UnexpectedEof);
        }
        let read = buf[*cursor];
        *cursor += 1;
        result |= i32::from(read & 0x7F) << (7 * num_read);
        num_read += 1;
        if num_read > 5 {
            return Err(ProtoError::VarIntTooBig);
        }
        if (read & 0x80) == 0 {
            return Ok(result);
        }
    }
}

pub async fn read_varint_async<R: AsyncRead + Unpin>(reader: &mut R) -> Result<i32, ProtoError> {
    let mut num_read = 0u32;
    let mut result = 0i32;
    loop {
        let mut byte = [0u8; 1];
        reader.read_exact(&mut byte).await?;
        let read = byte[0];
        result |= i32::from(read & 0x7F) << (7 * num_read);
        num_read += 1;
        if num_read > 5 {
            return Err(ProtoError::VarIntTooBig);
        }
        if (read & 0x80) == 0 {
            return Ok(result);
        }
    }
}

pub fn write_string(s: &str, out: &mut Vec<u8>) {
    write_varint(s.len() as i32, out);
    out.extend_from_slice(s.as_bytes());
}

pub fn read_string_slice(buf: &[u8], cursor: &mut usize) -> Result<String, ProtoError> {
    let len = read_varint_slice(buf, cursor)?;
    if len < 0 || *cursor + (len as usize) > buf.len() {
        return Err(ProtoError::UnexpectedEof);
    }
    let slice = &buf[*cursor..*cursor + (len as usize)];
    *cursor += len as usize;
    String::from_utf8(slice.to_vec()).map_err(|_| ProtoError::InvalidUtf8)
}

/// Reads a single length-prefixed uncompressed Minecraft packet (`packet_id`, `payload`).
pub async fn read_packet<R: AsyncRead + Unpin>(
    reader: &mut R,
    max_size: usize,
) -> Result<(i32, Vec<u8>), ProtoError> {
    let len = read_varint_async(reader).await?;
    if len <= 0 || (len as usize) > max_size {
        return Err(ProtoError::PacketTooLarge(len.max(0) as usize));
    }
    let mut body = vec![0u8; len as usize];
    reader.read_exact(&mut body).await?;
    let mut cursor = 0usize;
    let packet_id = read_varint_slice(&body, &mut cursor)?;
    let payload = body[cursor..].to_vec();
    Ok((packet_id, payload))
}

/// Writes a single length-prefixed uncompressed Minecraft packet.
pub async fn write_packet<W: AsyncWrite + Unpin>(
    writer: &mut W,
    packet_id: i32,
    payload: &[u8],
) -> Result<(), ProtoError> {
    let mut inner = Vec::with_capacity(5 + payload.len());
    write_varint(packet_id, &mut inner);
    inner.extend_from_slice(payload);

    let mut frame = Vec::with_capacity(5 + inner.len());
    write_varint(inner.len() as i32, &mut frame);
    frame.extend_from_slice(&inner);

    writer.write_all(&frame).await?;
    writer.flush().await?;
    Ok(())
}

#[derive(Debug, Clone)]
pub struct Handshake {
    pub protocol_version: i32,
    pub server_address: String,
    pub server_port: u16,
    pub next_state: i32,
}

impl Handshake {
    pub fn decode(payload: &[u8]) -> Result<Self, ProtoError> {
        let mut cursor = 0;
        let protocol_version = read_varint_slice(payload, &mut cursor)?;
        let server_address = read_string_slice(payload, &mut cursor)?;
        if cursor + 2 > payload.len() {
            return Err(ProtoError::UnexpectedEof);
        }
        let server_port = u16::from_be_bytes([payload[cursor], payload[cursor + 1]]);
        cursor += 2;
        let next_state = read_varint_slice(payload, &mut cursor)?;
        Ok(Self {
            protocol_version,
            server_address,
            server_port,
            next_state,
        })
    }

    pub fn encode(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(32 + self.server_address.len());
        write_varint(self.protocol_version, &mut out);
        write_string(&self.server_address, &mut out);
        out.extend_from_slice(&self.server_port.to_be_bytes());
        write_varint(self.next_state, &mut out);
        out
    }
}

#[derive(Debug, Clone)]
pub struct LoginStart {
    pub username: String,
    pub uuid: Uuid,
}

impl LoginStart {
    pub fn decode(payload: &[u8]) -> Result<Self, ProtoError> {
        let mut cursor = 0;
        let username = read_string_slice(payload, &mut cursor)?;
        let uuid = if cursor + 16 <= payload.len() {
            let mut bytes = [0u8; 16];
            bytes.copy_from_slice(&payload[cursor..cursor + 16]);
            Uuid::from_bytes(bytes)
        } else {
            // Deterministic offline-mode UUIDv3 (matches vanilla/Vultrite)
            Uuid::new_v3(
                &Uuid::NAMESPACE_OID,
                format!("OfflinePlayer:{username}").as_bytes(),
            )
        };
        Ok(Self { username, uuid })
    }
}

/// Sends a JSON login disconnect packet (`0x00`) cleanly to a client.
pub async fn send_login_disconnect<W: AsyncWrite + Unpin>(
    writer: &mut W,
    reason: &str,
) -> Result<(), ProtoError> {
    let json = serde_json::json!({ "text": reason }).to_string();
    let mut payload = Vec::with_capacity(json.len() + 5);
    write_string(&json, &mut payload);
    write_packet(writer, 0x00, &payload).await
}
