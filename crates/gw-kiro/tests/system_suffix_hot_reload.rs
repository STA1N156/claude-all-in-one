//! `kiro_system_suffix` 热设置「热改 → 下一次请求的 wire」全链路。
//!
//! 设置存在进程级全局里,lib 单测并行跑会互相污染,所以全链路放在独立进程的集成测试里
//! (同 `history_thinking_turns_hot_reload.rs`);本文件用例共享全局,靠 `SERIAL` 串行。

use std::sync::Mutex;

use gw_kiro::converter::convert_request;
use gw_kiro::converter::system_suffix::DEFAULT_SYSTEM_SUFFIX;
use gw_kiro::kiro_types::conversation::Message;

static SERIAL: Mutex<()> = Mutex::new(());

/// 带 system + 一个工具的最小请求,返回 history[0](系统对的 user 半边)文本;没有系统对返回 None。
fn system_text(with_tools: bool) -> Option<String> {
    let mut body = serde_json::json!({
        "model": "claude-opus-4-8",
        "max_tokens": 256,
        "system": "client-sys",
        "messages": [{"role": "user", "content": "hi"}],
    });
    if with_tools {
        body["tools"] = serde_json::json!([{
            "name": "read_file",
            "description": "read a file",
            "input_schema": {"type": "object", "properties": {"path": {"type": "string"}}}
        }]);
    }
    let req: gw_kiro::anthropic_types::MessagesRequest = serde_json::from_value(body).expect("构造请求");
    let result = convert_request(&req, "").expect("转换应成功");
    match result.conversation_state.history.first() {
        Some(Message::User(u)) => Some(u.user_input_message.content.clone()),
        _ => None,
    }
}

#[test]
fn hot_changed_suffix_reaches_the_wire_and_restores() {
    let _g = SERIAL.lock().unwrap();
    let provider = gw_kiro::KiroProvider::from_config(&serde_json::json!({}), reqwest::Client::new())
        .expect("构造 provider");

    // 出厂态 = 内置默认,只在带工具时追加。
    assert_eq!(system_text(true).unwrap(), format!("client-sys\n{DEFAULT_SYSTEM_SUFFIX}"));
    assert_eq!(system_text(false).unwrap(), "client-sys", "无工具不追加");

    provider.apply_hot_settings(&serde_json::json!({"kiro_system_suffix": "off"})).unwrap();
    assert_eq!(system_text(true).unwrap(), "client-sys", "off 后不追加,不需要重启");

    provider
        .apply_hot_settings(&serde_json::json!({"kiro_system_suffix": "  Call tools here.  "}))
        .unwrap();
    assert_eq!(system_text(true).unwrap(), "client-sys\nCall tools here.", "自定义文字去首尾空白后追加");

    // 字段缺失 = 不动当前值。
    provider.apply_hot_settings(&serde_json::json!({})).unwrap();
    assert_eq!(system_text(true).unwrap(), "client-sys\nCall tools here.");

    // 超长 / 非字符串:返回 Err,沿用上一份。
    let too_long = "x".repeat(gw_core::config::KIRO_SYSTEM_SUFFIX_MAX_CHARS + 1);
    assert!(provider.apply_hot_settings(&serde_json::json!({"kiro_system_suffix": too_long})).is_err());
    assert_eq!(system_text(true).unwrap(), "client-sys\nCall tools here.", "超长拒收,沿用上一份");
    assert!(provider.apply_hot_settings(&serde_json::json!({"kiro_system_suffix": 1})).is_err());
    assert_eq!(system_text(true).unwrap(), "client-sys\nCall tools here.");

    // 有工具、无 system、off:不造系统对。
    provider.apply_hot_settings(&serde_json::json!({"kiro_system_suffix": "off"})).unwrap();
    let req: gw_kiro::anthropic_types::MessagesRequest = serde_json::from_value(serde_json::json!({
        "model": "claude-opus-4-8", "max_tokens": 64,
        "messages": [{"role": "user", "content": "hi"}],
        "tools": [{"name": "t", "description": "d", "input_schema": {"type": "object"}}]
    })).unwrap();
    assert!(convert_request(&req, "").unwrap().conversation_state.history.is_empty());

    // 空串 = 回到内置默认(overlay 删键后 from_effective 带空串)。
    provider.apply_hot_settings(&serde_json::json!({"kiro_system_suffix": ""})).unwrap();
    assert_eq!(system_text(true).unwrap(), format!("client-sys\n{DEFAULT_SYSTEM_SUFFIX}"));
}
