use std::collections::BTreeMap;

use base64::engine::general_purpose::STANDARD as BASE64;
use base64::Engine;
use crc::{Crc, CRC_32_ISO_HDLC};
use serde_json::Value;
use thiserror::Error;

const CRC32: Crc<u32> = Crc::<u32>::new(&CRC_32_ISO_HDLC);
const MAX_FRAME_BYTES: usize = 16 * 1024 * 1024;

#[derive(Debug, Error)]
pub enum CodecError {
    #[error("event-stream 帧长度或边界无效")]
    InvalidFrame,
    #[error("event-stream 帧超过 16MB 上限")]
    FrameTooLarge,
    #[error("event-stream prelude CRC 不匹配")]
    PreludeCrc,
    #[error("event-stream message CRC 不匹配")]
    MessageCrc,
    #[error("event-stream header 类型 {0} 不受支持")]
    HeaderType(u8),
    #[error("event-stream 文本不是 UTF-8")]
    Utf8(#[from] std::str::Utf8Error),
    #[error("Quick JSON 无效：{0}")]
    Json(#[from] serde_json::Error),
    #[error("Quick base64 无效：{0}")]
    Base64(#[from] base64::DecodeError),
    #[error("rawOutputEvent 缺少 base64 payload")]
    MissingPayload,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HeaderValue {
    Bool(bool),
    Byte(u8),
    I16(i16),
    I32(i32),
    I64(i64),
    Bytes(Vec<u8>),
    String(String),
    Timestamp(i64),
    Uuid([u8; 16]),
}

pub type Headers = BTreeMap<String, HeaderValue>;

pub fn encode_input(value: &Value) -> Result<Vec<u8>, CodecError> {
    let inner = match value {
        Value::String(text) => text.clone(),
        _ => serde_json::to_string(value)?,
    };
    let outer = serde_json::json!({
        "eventType": "rawInputEvent",
        "payload": {"payload": BASE64.encode(inner.as_bytes())}
    });
    Ok(serde_json::to_vec(&outer)?)
}

pub fn decode_output(data: &[u8]) -> Result<Option<Value>, CodecError> {
    let (headers, body) = decode_eventstream(data)?;
    let message_type = header_string(&headers, ":message-type");
    if matches!(message_type, Some("error" | "exception")) {
        return Ok(Some(serde_json::json!({
            "type": "error",
            "code": header_string(&headers, ":error-code")
                .or_else(|| header_string(&headers, ":exception-type"))
                .or(message_type)
                .unwrap_or("upstream_error"),
            "message": header_string(&headers, ":error-message")
                .map(ToOwned::to_owned)
                .unwrap_or_else(|| String::from_utf8_lossy(body).into_owned()),
        })));
    }
    if header_string(&headers, ":event-type") != Some("rawOutputEvent") {
        return Ok(None);
    }
    let outer: Value = serde_json::from_slice(body)?;
    let wrapped = outer
        .get("payload")
        .and_then(|payload| match payload {
            Value::Object(map) => map.get("payload"),
            other => Some(other),
        })
        .and_then(Value::as_str)
        .ok_or(CodecError::MissingPayload)?;
    let decoded = BASE64.decode(wrapped)?;
    Ok(Some(serde_json::from_slice(&decoded)?))
}

fn header_string<'a>(headers: &'a Headers, name: &str) -> Option<&'a str> {
    match headers.get(name) {
        Some(HeaderValue::String(value)) => Some(value),
        _ => None,
    }
}

pub fn decode_eventstream(data: &[u8]) -> Result<(Headers, &[u8]), CodecError> {
    if data.len() < 16 {
        return Err(CodecError::InvalidFrame);
    }
    if data.len() > MAX_FRAME_BYTES {
        return Err(CodecError::FrameTooLarge);
    }
    let total = u32::from_be_bytes(data[0..4].try_into().expect("固定长度")) as usize;
    let headers_len = u32::from_be_bytes(data[4..8].try_into().expect("固定长度")) as usize;
    if total != data.len() || headers_len > total.saturating_sub(16) {
        return Err(CodecError::InvalidFrame);
    }
    let prelude_crc = u32::from_be_bytes(data[8..12].try_into().expect("固定长度"));
    if CRC32.checksum(&data[..8]) != prelude_crc {
        return Err(CodecError::PreludeCrc);
    }
    let message_crc = u32::from_be_bytes(data[total - 4..].try_into().expect("固定长度"));
    if CRC32.checksum(&data[..total - 4]) != message_crc {
        return Err(CodecError::MessageCrc);
    }
    let headers_end = 12 + headers_len;
    let headers = decode_headers(&data[12..headers_end])?;
    Ok((headers, &data[headers_end..total - 4]))
}

fn decode_headers(mut data: &[u8]) -> Result<Headers, CodecError> {
    let mut headers = Headers::new();
    while !data.is_empty() {
        let name_len = take(data, 1)?[0] as usize;
        data = &data[1..];
        let name = std::str::from_utf8(take(data, name_len)?)?.to_owned();
        data = &data[name_len..];
        let value_type = take(data, 1)?[0];
        data = &data[1..];
        let value = match value_type {
            0 => HeaderValue::Bool(true),
            1 => HeaderValue::Bool(false),
            2 => {
                let value = HeaderValue::Byte(take(data, 1)?[0]);
                data = &data[1..];
                value
            }
            3 => {
                let value = HeaderValue::I16(i16::from_be_bytes(
                    take(data, 2)?.try_into().expect("固定长度"),
                ));
                data = &data[2..];
                value
            }
            4 => {
                let value = HeaderValue::I32(i32::from_be_bytes(
                    take(data, 4)?.try_into().expect("固定长度"),
                ));
                data = &data[4..];
                value
            }
            5 | 8 => {
                let raw = i64::from_be_bytes(take(data, 8)?.try_into().expect("固定长度"));
                data = &data[8..];
                if value_type == 5 {
                    HeaderValue::I64(raw)
                } else {
                    HeaderValue::Timestamp(raw)
                }
            }
            6 => {
                let len = u16::from_be_bytes(take(data, 2)?.try_into().expect("固定长度")) as usize;
                data = &data[2..];
                let value = HeaderValue::Bytes(take(data, len)?.to_vec());
                data = &data[len..];
                value
            }
            7 => {
                let len = u16::from_be_bytes(take(data, 2)?.try_into().expect("固定长度")) as usize;
                data = &data[2..];
                let value = HeaderValue::String(std::str::from_utf8(take(data, len)?)?.to_owned());
                data = &data[len..];
                value
            }
            9 => {
                let value = HeaderValue::Uuid(take(data, 16)?.try_into().expect("固定长度"));
                data = &data[16..];
                value
            }
            other => return Err(CodecError::HeaderType(other)),
        };
        headers.insert(name, value);
    }
    Ok(headers)
}

fn take(data: &[u8], len: usize) -> Result<&[u8], CodecError> {
    data.get(..len).ok_or(CodecError::InvalidFrame)
}

pub fn encode_raw_output(value: &Value) -> Result<Vec<u8>, CodecError> {
    let body = serde_json::to_vec(&serde_json::json!({
        "payload": {"payload": BASE64.encode(serde_json::to_vec(value)?)}
    }))?;
    let headers = [
        (":event-type", "rawOutputEvent"),
        (":message-type", "event"),
        (":content-type", "application/json"),
    ];
    let mut header_bytes = Vec::new();
    for (name, value) in headers {
        header_bytes.push(name.len() as u8);
        header_bytes.extend_from_slice(name.as_bytes());
        header_bytes.push(7);
        header_bytes.extend_from_slice(&(value.len() as u16).to_be_bytes());
        header_bytes.extend_from_slice(value.as_bytes());
    }
    let total = 12 + header_bytes.len() + body.len() + 4;
    let mut frame = Vec::with_capacity(total);
    frame.extend_from_slice(&(total as u32).to_be_bytes());
    frame.extend_from_slice(&(header_bytes.len() as u32).to_be_bytes());
    frame.extend_from_slice(&CRC32.checksum(&frame).to_be_bytes());
    frame.extend_from_slice(&header_bytes);
    frame.extend_from_slice(&body);
    frame.extend_from_slice(&CRC32.checksum(&frame).to_be_bytes());
    Ok(frame)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn 上行是外层json加base64而不是eventstream() {
        let event = json!({"type": "ping", "payload": {"timestamp": 123}});
        let encoded = encode_input(&event).unwrap();
        let outer: Value = serde_json::from_slice(&encoded).unwrap();
        assert_eq!(outer["eventType"], "rawInputEvent");
        let inner = BASE64
            .decode(outer["payload"]["payload"].as_str().unwrap())
            .unwrap();
        assert_eq!(serde_json::from_slice::<Value>(&inner).unwrap(), event);
    }

    #[test]
    fn 下行eventstream编解码往返且支持中文() {
        let event = json!({"type": "text_delta", "payload": {"delta": "你好👋"}});
        let encoded = encode_raw_output(&event).unwrap();
        assert_eq!(decode_output(&encoded).unwrap(), Some(event));
    }

    #[test]
    fn crc损坏会拒绝() {
        let mut encoded = encode_raw_output(&json!({"type": "message_complete"})).unwrap();
        encoded[8] ^= 1;
        assert!(matches!(
            decode_output(&encoded),
            Err(CodecError::PreludeCrc)
        ));
        let mut encoded = encode_raw_output(&json!({"type": "message_complete"})).unwrap();
        let last = encoded.len() - 1;
        encoded[last] ^= 1;
        assert!(matches!(
            decode_output(&encoded),
            Err(CodecError::MessageCrc)
        ));
    }
}
