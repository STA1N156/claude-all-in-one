// 来源：openai/codex core/src/responses_metadata.rs、core/src/turn_metadata.rs、utils/string/src/json.rs，tag rust-v0.170.0。
// 已修改：保留元数据字段名、workspaces 形态及 ASCII JSON 序列化，生成入口改为改写调用方提供的 Value。

use std::io;

use serde::Serialize;
use serde_json::{Map, Value};

use super::headers::{X_CODEX_INSTALLATION_ID_HEADER, X_CODEX_TURN_METADATA_HEADER};

pub const INSTALLATION_ID_KEY: &str = "installation_id";
pub const SESSION_ID_KEY: &str = "session_id";
pub const THREAD_ID_KEY: &str = "thread_id";
pub const TURN_ID_KEY: &str = "turn_id";
pub const WINDOW_ID_KEY: &str = "window_id";
pub const WORKSPACES_KEY: &str = "workspaces";
pub const ASSOCIATED_REMOTE_URLS_KEY: &str = "associated_remote_urls";
pub const LATEST_GIT_COMMIT_HASH_KEY: &str = "latest_git_commit_hash";
pub const HAS_CHANGES_KEY: &str = "has_changes";
pub const SANDBOX_KEY: &str = "sandbox";
pub const SANDBOX_MODE_KEY: &str = "sandbox_mode";

/// 将身份投影到 flat client_metadata，同时保持已有键的位置。
pub fn apply_client_metadata_identity(
    metadata: &mut Map<String, Value>,
    installation_id: &str,
    turn_metadata_json: Option<&str>,
) {
    metadata.insert(
        X_CODEX_INSTALLATION_ID_HEADER.to_owned(),
        Value::String(installation_id.to_owned()),
    );
    if let Some(turn_metadata_json) = turn_metadata_json {
        metadata.insert(
            X_CODEX_TURN_METADATA_HEADER.to_owned(),
            Value::String(turn_metadata_json.to_owned()),
        );
    }
}

struct AsciiJsonFormatter;

impl serde_json::ser::Formatter for AsciiJsonFormatter {
    fn write_string_fragment<W>(&mut self, writer: &mut W, fragment: &str) -> io::Result<()>
    where
        W: ?Sized + io::Write,
    {
        let mut start = 0;
        for (index, ch) in fragment.char_indices() {
            if ch.is_ascii() {
                continue;
            }
            if start < index {
                writer.write_all(&fragment.as_bytes()[start..index])?;
            }
            let mut utf16 = [0; 2];
            for code_unit in ch.encode_utf16(&mut utf16) {
                write!(writer, "\\u{code_unit:04x}")?;
            }
            start = index + ch.len_utf8();
        }
        if start < fragment.len() {
            writer.write_all(&fragment.as_bytes()[start..])?;
        }
        Ok(())
    }
}

/// turn-metadata 进入请求头和 client_metadata 字符串前使用纯 ASCII JSON。
pub fn to_ascii_json_string<T>(value: &T) -> serde_json::Result<String>
where
    T: Serialize + ?Sized,
{
    let mut bytes = Vec::new();
    let mut serializer = serde_json::Serializer::with_formatter(&mut bytes, AsciiJsonFormatter);
    value.serialize(&mut serializer)?;
    String::from_utf8(bytes)
        .map_err(|error| serde_json::Error::io(io::Error::new(io::ErrorKind::InvalidData, error)))
}

#[cfg(test)]
mod tests {
    use super::to_ascii_json_string;
    use serde_json::json;

    #[test]
    fn turn_metadata_uses_ascii_and_preserves_field_order() {
        let value = json!({"installation_id": "东京", "workspaces": {"🚀": {}}});
        assert_eq!(
            to_ascii_json_string(&value).unwrap(),
            r#"{"installation_id":"\u4e1c\u4eac","workspaces":{"\ud83d\ude80":{}}}"#
        );
    }
}
