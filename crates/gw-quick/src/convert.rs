use gw_core::account::Account;
use serde_json::{json, Value};
use uuid::Uuid;

use crate::config::QuickAccount;
use crate::models::AgentMode;

fn capability_fields(payload: &mut serde_json::Map<String, Value>) {
    for key in [
        "acp_first_text",
        "user_notification",
        "subtask_progress",
        "external_agent_sign_in",
        "recents_promotion",
    ] {
        payload.insert(key.to_owned(), json!(1));
    }
}

fn client_fields(account: &QuickAccount<'_>, app_version: &str) -> serde_json::Map<String, Value> {
    let mut fields = serde_json::Map::new();
    fields.insert("surfaceType".to_owned(), json!(account.surface));
    if let Some(outpost_id) = account.outpost_id {
        fields.insert("outpostId".to_owned(), json!(outpost_id));
    }
    fields.insert("appVersion".to_owned(), json!(app_version));
    fields
}

pub fn handshake_frames(
    account: &QuickAccount<'_>,
    full_account: &Account,
    app_version: &str,
) -> Vec<Value> {
    let mut connect = client_fields(account, app_version);
    connect.insert("actor_id".to_owned(), json!(account.actor_arn));
    capability_fields(&mut connect);
    vec![
        json!({"type": "session_connect", "payload": Value::Object(connect)}),
        json!({
            "type": "federate_status",
            "payload": {"user": full_account.extra.get("user_info").cloned().unwrap_or(Value::Null)}
        }),
    ]
}

pub fn get_settings() -> Value {
    json!({
        "type": "get_settings",
        "payload": {
            "profileGeneration": 0,
            "settingsRequestId": format!("{}:1", Uuid::new_v4())
        }
    })
}

pub fn new_thread_id() -> String {
    format!("thread-{}", Uuid::new_v4())
}

#[allow(clippy::too_many_arguments)]
pub fn user_message(
    account: &QuickAccount<'_>,
    app_version: &str,
    text: &str,
    thread_id: &str,
    mode: AgentMode,
    thinking_effort: &str,
    custom_prompt: Option<&str>,
    attachments: &[Value],
) -> Value {
    let mut payload = client_fields(account, app_version);
    capability_fields(&mut payload);
    payload.extend(serde_json::Map::from_iter([
        ("traceId".to_owned(), json!(Uuid::new_v4().to_string())),
        ("text".to_owned(), json!(text)),
        ("send_origin".to_owned(), json!("composer")),
        ("had_physical_input".to_owned(), json!(true)),
        (
            "message_id".to_owned(),
            json!(format!("msg-{}", &Uuid::new_v4().simple().to_string()[..8])),
        ),
        ("thread_id".to_owned(), json!(thread_id)),
    ]));
    // 官方键序：thread_id … attachments … agent_mode；没有附件时不带这个键。
    if !attachments.is_empty() {
        payload.insert("attachments".to_owned(), json!(attachments));
    }
    payload.extend(serde_json::Map::from_iter([
        ("agent_mode".to_owned(), json!(mode.as_str())),
        ("thinking_effort".to_owned(), json!(thinking_effort)),
        ("user_timezone".to_owned(), json!("Asia/Singapore")),
        ("user_locale".to_owned(), json!("en-US")),
        (
            "custom_prompt".to_owned(),
            custom_prompt.map(|text| json!(text)).unwrap_or(Value::Null),
        ),
        ("chat_agent_id".to_owned(), Value::Null),
        ("auto_routing".to_owned(), json!(false)),
        ("web_search_enabled".to_owned(), json!(false)),
        ("direct_chat".to_owned(), json!(false)),
        ("voice_mode".to_owned(), json!(false)),
        ("voice_id".to_owned(), json!("matthew")),
        ("tts_speed".to_owned(), json!(1.1)),
    ]));
    json!({"type": "user_message", "payload": payload})
}

pub fn ping(timestamp_ms: u64) -> Value {
    json!({"type": "ping", "payload": {"timestamp": timestamp_ms}})
}

pub fn thinking_effort(body: &Value) -> &'static str {
    if let Some(effort) = body
        .pointer("/output_config/effort")
        .and_then(Value::as_str)
    {
        return match effort {
            "low" => "low",
            "medium" => "medium",
            "high" | "max" | "xhigh" => "high",
            _ => "off",
        };
    }
    match body.pointer("/thinking/type").and_then(Value::as_str) {
        Some("enabled") => "high",
        _ => "off",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{QuickAccount, QuickConfig};

    #[test]
    fn 握手严格先connect再federate且不含工具schema() {
        let account = crate::config::test_account();
        let quick = QuickAccount::parse(&account).unwrap();
        let config = QuickConfig::new(reqwest::Client::new());
        let frames = handshake_frames(&quick, &account, &config.app_version);
        assert_eq!(frames[0]["type"], "session_connect");
        assert_eq!(frames[1]["type"], "federate_status");
        assert_eq!(frames[0]["payload"]["actor_id"], "test-actor");
        assert!(frames[0]["payload"].get("tools").is_none());
        assert!(frames[0]["payload"].get("capabilities").is_none());
    }

    #[test]
    fn 用户消息只带当前文本和档位() {
        let account = crate::config::test_account();
        let quick = QuickAccount::parse(&account).unwrap();
        let frame = user_message(
            &quick,
            DEFAULT_APP_VERSION,
            "只发增量",
            "thread-test",
            AgentMode::Fast,
            "off",
            Some("系统提示"),
            &[],
        );
        assert_eq!(frame["payload"]["text"], "只发增量");
        assert_eq!(frame["payload"]["agent_mode"], "fast");
        assert_eq!(frame["payload"]["web_search_enabled"], false);
        assert!(frame["payload"].get("messages").is_none());
        assert!(frame["payload"].get("seed_history").is_none());
    }

    use crate::config::DEFAULT_APP_VERSION;
}
