//! dario 线:按客户端翻译成 Claude Code 报文(用户 10-30 定的方向)。
//!
//! - **真 Claude Code**(与 dario `isGenuineCCClient` 同一判据)→ 原样交给 dario,只修 caio 自己
//!   造成的两处偏差:请求体顶层字段被 serde_json 排成了字母序;每个请求都被补了 `service_tier`
//!   (真 CC 平时不发,只有 `/fast` 时发 `auto`,那时才改成 `standard_only` 挡掉加价档)。
//! - **认得出且支持的客户端**(OpenCode、Copilot、Pi Agent、CC 工具面的变体)→ 翻译成「dario 眼里的真 CC」,
//!   dario 走透传、不再套它自己的模板;回包里的工具调用改回客户端的名字与参数(见 [`reverse`])。
//! - **认不出 / 不支持的客户端** → 本地 400,不发上游、不扣号(`BadRequest` 不计入号的失败)。
//!
//! 为什么不交给 dario 的模板路径:它只按一张通用别名表猜工具参数(`cmd || command`),不认识
//! pi 的 developer 角色、new-api 插的 `...`;客户端的知识应该只有一份,在 caio(识别在
//! `gw_core::clients`,两条线共用)。
//!
//! 开关 `dario_cc_translate`(热设置,30 秒生效):`off` 与改造前逐字节一致;`observe` 照常转发、
//! 只记录会怎么翻译;`on` 生效。模板文件读不到时一律按 `off` 处理。

mod cleanup;
mod genuine;
mod order;
pub(crate) mod reverse;
mod scrub;
mod shape;
pub(crate) mod template;
mod tools;

use std::sync::atomic::{AtomicU8, Ordering};

use gw_core::clients::{recognize, ClientKind, ClientSignals};
use gw_core::config::dario_cc::DarioCcMode;
use serde_json::Value;

pub(crate) use reverse::ReverseMapper;
use template::CcTemplate;

/// Pi 默认系统提示的两种开头(v0.51/v0.60 与当前版本)。
const PI_PREFIXES: [&str; 2] = [
    "You are an expert coding assistant operating inside pi, a coding agent harness.",
    "You are a coding assistant running inside pi, a coding agent harness.",
];

/// 按行认 Pi 默认提示,也用于 CC 身份行包裹下的 Pi 请求。
pub(crate) fn has_pi_identity(system_text: &str) -> bool {
    system_text
        .lines()
        .map(str::trim_start)
        .any(|l| PI_PREFIXES.iter().any(|p| l.starts_with(p)))
}

/// 只检查框架指令，不把用户正文或工具结果里的 Pi 文本当作客户端身份。
pub(crate) fn has_pi_identity_in_body(body: &Value) -> bool {
    let framework_identity = |text: &str| {
        has_pi_identity(text.split("<project_context>").next().unwrap_or(text))
    };
    let contains_identity = |value: &Value| match value {
        Value::String(text) => framework_identity(text),
        Value::Array(blocks) => blocks
            .iter()
            .filter(|block| block.get("type").is_none_or(|kind| kind.as_str() == Some("text")))
            .filter_map(|block| block.get("text").and_then(Value::as_str))
            .any(&framework_identity),
        _ => false,
    };
    fn role_of(m: &Value) -> &str {
        m.get("role").and_then(Value::as_str).unwrap_or("")
    }
    body.get("system").is_some_and(&contains_identity)
        || body.get("messages").and_then(Value::as_array).is_some_and(|messages| {
            messages
                .iter()
                .take_while(|message| role_of(message) != "assistant")
                .filter(|message| matches!(role_of(message), "system" | "developer"))
                .any(|message| message.get("content").is_some_and(&contains_identity))
        })
}

/// dario 翻译层使用的客户端种类：在 `gw_core::clients::ClientKind` 基础上本地补充 `PiAgent`。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum CcClientKind {
    Core(ClientKind),
    PiAgent,
}

impl CcClientKind {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Core(k) => k.as_str(),
            Self::PiAgent => "pi_agent",
        }
    }
}

impl From<ClientKind> for CcClientKind {
    fn from(k: ClientKind) -> Self {
        Self::Core(k)
    }
}

static MODE: AtomicU8 = AtomicU8::new(0);

fn mode_to_u8(m: DarioCcMode) -> u8 {
    match m {
        DarioCcMode::Off => 0,
        DarioCcMode::Observe => 1,
        DarioCcMode::On => 2,
    }
}

pub(crate) fn set_mode(m: DarioCcMode) {
    MODE.store(mode_to_u8(m), Ordering::Relaxed);
}

pub(crate) fn mode() -> DarioCcMode {
    match MODE.load(Ordering::Relaxed) {
        1 => DarioCcMode::Observe,
        2 => DarioCcMode::On,
        _ => DarioCcMode::Off,
    }
}

/// 本条请求怎么发给 dario。
pub(crate) struct Prepared {
    /// `None` = 按改造前的方式(`prepare_forwarded_body` + 序列化);`Some` = 直接发这些字节。
    pub bytes: Option<Vec<u8>>,
    pub reverse: Option<ReverseMapper>,
    /// 走了透传或翻译时记下客户端类型(回包日志用)。
    pub client: Option<CcClientKind>,
    /// 仅原生 CC 的 on 模式透传为 true;翻译后的 CC 外形不继承客户端 beta。
    pub native_passthrough: bool,
}

impl Prepared {
    pub(crate) fn legacy() -> Self {
        Self { bytes: None, reverse: None, client: None, native_passthrough: false }
    }
}

/// 不支持的客户端:原因进日志,也经 `UpstreamError::bad_request_visible` 发给客户端(文案全由我方生成)。
#[derive(Debug)]
pub(crate) struct Rejected {
    pub client: CcClientKind,
    pub reason: String,
}

/// 不看开关的纯判定(observe 与 on 共用,也给离线回放用)。
pub(crate) enum Plan {
    Passthrough { body: Vec<u8> },
    Translated(shape::Translated, CcClientKind),
    Rejected(Rejected),
}

pub(crate) fn plan(body: &Value, tpl: &CcTemplate) -> Plan {
    if genuine::is_genuine_cc(body) {
        return Plan::Passthrough { body: passthrough_bytes(body, tpl) };
    }
    let signals = ClientSignals::from_body(body);
    let kind = if !signals.system_text.trim().is_empty() && has_pi_identity_in_body(body) {
        CcClientKind::PiAgent
    } else {
        CcClientKind::Core(recognize(&signals))
    };
    match shape::translate(kind, body, tpl) {
        Ok(t) => Plan::Translated(t, kind),
        Err(reason) => Plan::Rejected(Rejected { client: kind, reason }),
    }
}

/// 按当前开关决定怎么发。拒绝时返回 `Err`(调用方转成本地 400)。
pub(crate) fn prepare(body: &Value, tpl: Option<&CcTemplate>) -> Result<Prepared, Rejected> {
    let mode = mode();
    if mode == DarioCcMode::Off {
        return Ok(Prepared::legacy());
    }
    let Some(tpl) = tpl else {
        return Ok(Prepared::legacy());
    };
    let plan = plan(body, tpl);
    log_plan(mode, &plan);
    if mode == DarioCcMode::Observe {
        return Ok(Prepared::legacy());
    }
    match plan {
        Plan::Passthrough { body } => Ok(Prepared {
            bytes: Some(body), reverse: None, client: Some(CcClientKind::Core(ClientKind::ClaudeCode)), native_passthrough: true,
        }),
        Plan::Translated(t, kind) => Ok(Prepared {
            bytes: Some(t.body),
            reverse: t.map.map(ReverseMapper::new),
            client: Some(kind),
            native_passthrough: false,
        }),
        Plan::Rejected(r) => Err(r),
    }
}

fn log_plan(mode: DarioCcMode, plan: &Plan) {
    match plan {
        Plan::Passthrough { .. } => {
            tracing::info!(target: "dario_cc", mode = mode.as_str(), client = "claude_code", route = "passthrough", "dario CC");
        }
        Plan::Translated(t, kind) => {
            tracing::info!(
                target: "dario_cc",
                mode = mode.as_str(),
                client = kind.as_str(),
                route = "translated",
                native = t.stats.native,
                renamed = t.stats.renamed,
                same = t.stats.same,
                "dario CC"
            );
        }
        Plan::Rejected(r) => {
            tracing::info!(target: "dario_cc", mode = mode.as_str(), client = r.client.as_str(), route = "rejected", reason = %r.reason, "dario CC");
        }
    }
}

/// 离线回放用:一条请求在 `on` 模式下会怎么发(只算不发,不打日志)。翻译过的请求另外把
/// 历史里每个客户端形态的 tool_use 做一次「客户端 → CC → 客户端」往返,按工具统计是否无损,
/// 用真实参数检验映射表。
pub(crate) fn replay_summary(body: &Value, tpl: &CcTemplate) -> Value {
    match plan(body, tpl) {
        Plan::Passthrough { body } => serde_json::json!({
            "route": "passthrough", "client": "claude_code", "body": String::from_utf8_lossy(&body),
        }),
        Plan::Translated(t, kind) => {
            let mut round_trip = serde_json::Map::new();
            if let Some(map) = &t.map {
                for (name, input) in history_tool_uses(body) {
                    let Some((wire, cc_args)) = map.forward(&name, &input) else { continue };
                    let back = map.backward(&wire, &cc_args).map(|(_, a)| a);
                    let slot = round_trip.entry(name).or_insert_with(|| serde_json::json!({"ok": 0, "lossy": 0}));
                    let key = if back.as_ref() == Some(&input) { "ok" } else { "lossy" };
                    slot[key] = serde_json::json!(slot[key].as_u64().unwrap_or(0) + 1);
                }
            }
            serde_json::json!({
                "route": "translated", "client": kind.as_str(),
                "native": t.stats.native, "renamed": t.stats.renamed, "same": t.stats.same,
                "round_trip": round_trip, "body": String::from_utf8_lossy(&t.body),
            })
        }
        Plan::Rejected(r) => serde_json::json!({"route": "rejected", "client": r.client.as_str(), "reason": r.reason}),
    }
}

/// 原始请求历史里 assistant 发出的 tool_use(客户端形态)。
fn history_tool_uses(body: &Value) -> Vec<(String, Value)> {
    let mut out = Vec::new();
    for m in body.get("messages").and_then(Value::as_array).into_iter().flatten() {
        if m.get("role").and_then(Value::as_str) != Some("assistant") {
            continue;
        }
        for b in m.get("content").and_then(Value::as_array).into_iter().flatten() {
            if b.get("type").and_then(Value::as_str) == Some("tool_use") {
                let name = b.get("name").and_then(Value::as_str).unwrap_or("").to_string();
                out.push((name, b.get("input").cloned().unwrap_or(Value::Null)));
            }
        }
    }
    out
}

/// 真 CC:字段按 CC 顺序写回;强制流式(dario 恒以 SSE 返回);只有 `/fast`(`service_tier=auto`)
/// 时改成 `standard_only`,没发就不补。
fn passthrough_bytes(body: &Value, tpl: &CcTemplate) -> Vec<u8> {
    let stream = Value::Bool(true);
    let standard = Value::String("standard_only".into());
    let mut view: std::collections::BTreeMap<&str, &Value> = body
        .as_object()
        .into_iter()
        .flatten()
        .map(|(k, v)| (k.as_str(), v))
        .collect();
    view.insert("stream", &stream);
    if view.get("service_tier").and_then(|v| v.as_str()) == Some("auto") {
        view.insert("service_tier", &standard);
    }
    order::to_ordered_bytes_view(&view, &tpl.body_field_order)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn genuine_body() -> Value {
        json!({
            "stream": false,
            "model": "claude-opus-5-5",
            "messages": [{"role": "user", "content": "hi"}],
            "system": [{"type": "text", "text": "x-anthropic-billing-header: cc_version=2.1.312;"},
                       {"type": "text", "text": "You are Claude Code, Anthropic's official CLI for Claude."}],
            "max_tokens": 64000
        })
    }

    #[test]
    fn genuine_cc_is_passed_through_in_cc_field_order_without_service_tier() {
        let tpl = template::test_template();
        let Plan::Passthrough { body } = plan(&genuine_body(), &tpl) else { panic!("应走透传") };
        let s = String::from_utf8(body).unwrap();
        assert!(s.starts_with(r#"{"model":"claude-opus-5-5","messages":"#), "{s}");
        assert!(!s.contains("service_tier"), "真 CC 没发就不补");
        assert!(s.contains(r#""stream":true"#));
        let mut fast = genuine_body();
        fast["service_tier"] = json!("auto");
        let Plan::Passthrough { body } = plan(&fast, &tpl) else { panic!() };
        assert!(String::from_utf8(body).unwrap().contains(r#""service_tier":"standard_only""#));
    }

    #[test]
    fn native_cc_output_limits_are_not_replaced_by_translation_defaults() {
        let tpl = template::test_template();
        for limit in [16, 64000, 128000] {
            let mut request = genuine_body();
            request["max_tokens"] = json!(limit);
            let Plan::Passthrough { body } = plan(&request, &tpl) else { panic!("应走透传") };
            let sent: Value = serde_json::from_slice(&body).unwrap();
            assert_eq!(sent["max_tokens"], limit);
        }
    }

    /// 改造前的写法:复制整个顶层对象再覆盖字段。
    fn legacy_passthrough_bytes(body: &Value, tpl: &CcTemplate) -> Vec<u8> {
        let mut m = body.as_object().cloned().unwrap_or_default();
        m.insert("stream".into(), Value::Bool(true));
        if m.get("service_tier").and_then(Value::as_str) == Some("auto") {
            m.insert("service_tier".into(), Value::String("standard_only".into()));
        }
        order::to_ordered_bytes(&m, &tpl.body_field_order)
    }

    #[test]
    fn passthrough_bytes_match_the_cloned_rewrite_byte_for_byte() {
        let tpl = template::test_template();
        let mut bodies = crate::chat::fixtures::sample_bodies();
        bodies.push(genuine_body());
        bodies.push(pi_body(false, true));
        for body in bodies {
            assert_eq!(passthrough_bytes(&body, &tpl), legacy_passthrough_bytes(&body, &tpl), "{body}");
        }
    }

    fn pi_body(developer: bool, cc_names: bool) -> Value {
        let prompt = "You are an expert coding assistant operating inside pi, a coding agent harness.\n保留项目指令";
        let read = if cc_names { "Read" } else { "read" };
        let edit = if cc_names { "Edit" } else { "edit" };
        let mut body = json!({
            "model": "claude-sonnet-4-6", "system": prompt,
            "tools": [
                {"name": read, "input_schema": {"type": "object", "properties": {"path": {}, "offset": {}, "limit": {}}}},
                {"name": edit, "input_schema": {"type": "object", "properties": {"path": {}, "oldText": {}, "newText": {}}}}
            ],
            "tool_choice": {"type": "tool", "name": edit},
            "messages": [
                {"role": "user", "content": "读取文件"},
                {"role": "assistant", "content": [{"type": "text", "text": "..."},
                    {"type": "tool_use", "id": "t1", "name": read, "input": {"path": "C:\\项目😀\\a.txt", "offset": 1, "limit": 20}}]},
                {"role": "user", "content": [{"type": "tool_result", "tool_use_id": "t1", "content": "原样\r\n😀"}]}
            ]
        });
        if developer {
            body.as_object_mut().unwrap().remove("system");
            let messages = body["messages"].as_array_mut().unwrap();
            messages.insert(0, json!({"role": "developer", "content": [{"type": "text", "text": prompt}]}));
            messages.insert(0, json!({"role": "user", "content": "..."}));
        } else if cc_names {
            body["system"] = json!([{"type": "text", "text": gw_core::clients::CLAUDE_CODE_CLI_IDENTITY_LINE},
                                    {"type": "text", "text": prompt}]);
        }
        body
    }

    #[test]
    fn pi_native_developer_and_cc_wrapped_requests_are_translated() {
        let tpl = template::test_template();
        for (developer, cc_names, expected) in [
            (false, false, CcClientKind::PiAgent),
            (true, false, CcClientKind::Core(ClientKind::DeveloperRole)),
            (false, true, CcClientKind::PiAgent),
        ] {
            let body = pi_body(developer, cc_names);
            let Plan::Translated(t, kind) = plan(&body, &tpl) else { panic!("Pi 必须走翻译") };
            assert_eq!(kind, expected);
            let sent: Value = serde_json::from_slice(&t.body).unwrap();
            assert!(genuine::is_genuine_cc(&sent));
            let messages = sent["messages"].as_array().unwrap();
            assert_eq!(messages.len(), 3);
            assert_eq!(messages[0]["content"], "读取文件");
            assert_eq!(messages[1]["content"].as_array().unwrap().len(), 1);
            assert_eq!(messages[1]["content"][0]["input"], json!({"file_path": "C:\\项目😀\\a.txt", "offset": 1, "limit": 20}));
            assert_eq!(messages[2]["content"][0]["content"], "原样\r\n😀");
            assert!(sent["system"][2]["text"].as_str().unwrap().contains("保留项目指令"));
            let wire_edit = if cc_names { "mcp__workspace__Edit" } else { "mcp__workspace__edit" };
            assert_eq!(sent["tool_choice"]["name"], wire_edit);
            assert_eq!(sent["thinking"]["type"], "disabled");
            assert!(t.map.is_some());
            let Plan::Translated(again, _) = plan(&body, &tpl) else { panic!() };
            assert_eq!(t.body, again.body);
        }
    }

    #[test]
    fn pi_requests_without_tools_are_supported_without_inventing_tools() {
        let tpl = template::test_template();
        for developer in [false, true] {
            let mut body = pi_body(developer, false);
            body.as_object_mut().unwrap().remove("tools");
            let Plan::Translated(t, _) = plan(&body, &tpl) else { panic!("Pi 辅助请求应放行") };
            let sent: Value = serde_json::from_slice(&t.body).unwrap();
            assert!(sent.get("tools").is_none());
            assert!(sent.get("tool_choice").is_none());
            assert!(t.map.is_none());
        }
    }

    #[test]
    fn pi_cannot_bypass_translation_with_billing_and_cc_identity() {
        let tpl = template::test_template();
        for developer in [false, true] {
            let mut body = pi_body(false, true);
            let pi = body["system"][1]["text"].as_str().unwrap().to_owned();
            body["system"] = json!([
                {"type": "text", "text": "x-anthropic-billing-header: cc_version=2.1.312; cc_entrypoint=cli;"},
                {"type": "text", "text": gw_core::clients::CLAUDE_CODE_CLI_IDENTITY_LINE}
            ]);
            if developer {
                body["messages"].as_array_mut().unwrap().insert(0, json!({"role": "developer", "content": pi}));
            } else {
                body["system"].as_array_mut().unwrap().push(json!({"type": "text", "text": pi}));
            }
            assert!(!genuine::is_genuine_cc(&body));
            let Plan::Translated(t, kind) = plan(&body, &tpl) else { panic!("Pi 不能走原生透传") };
            assert_eq!(kind, CcClientKind::PiAgent);
            let sent: Value = serde_json::from_slice(&t.body).unwrap();
            assert!(genuine::is_genuine_cc(&sent));
            assert_eq!(sent["messages"][1]["content"][0]["input"]["file_path"], "C:\\项目😀\\a.txt");
            assert!(sent["tools"].as_array().unwrap().iter().find(|t| t["name"] == "Read").unwrap()
                ["input_schema"]["properties"].get("file_path").is_some());
        }
    }

    #[test]
    fn native_cc_preserves_pi_references_in_project_user_and_tool_text() {
        let tpl = template::test_template();
        let mut body = genuine_body();
        let pi = "You are a coding assistant running inside pi, a coding agent harness.";
        body["system"].as_array_mut().unwrap().push(json!({
            "type": "text", "text": format!("<project_context>\nReview this Pi prompt:\n{pi}\n</project_context>")
        }));
        body["messages"] = json!([
            {"role": "user", "content": format!("Explain Pi documentation and mathematical pi: {pi}")},
            {"role": "assistant", "content": [{"type": "tool_use", "id": "read", "name": "Read", "input": {"file_path": "/project/pi"}}]},
            {"role": "user", "content": [{"type": "tool_result", "tool_use_id": "read", "content": pi}]}
        ]);
        let Plan::Passthrough { body: bytes } = plan(&body, &tpl) else { panic!("用户内容不能改变框架来源") };
        let sent: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(sent["system"], body["system"]);
        assert_eq!(sent["messages"], body["messages"]);
    }

    #[test]
    fn earlier_project_blocks_cannot_hide_later_pi_framework_instructions() {
        let tpl = template::test_template();
        let project = "<project_context>\nKeep OpenCode, Copilot and mathematical pi.\n</project_context>";
        let pi = "You are a coding assistant running inside pi, a coding agent harness.\n\
            <docs>\nPi documentation (harness only):\n/mock/pi-coding-agent\n</docs>";
        for placement in ["system", "developer", "developer_blocks", "separate_docs"] {
            let mut body = pi_body(false, true);
            body["system"] = json!([
                {"type": "text", "text": "x-anthropic-billing-header: cc_version=2.1.312;"},
                {"type": "text", "text": gw_core::clients::CLAUDE_CODE_CLI_IDENTITY_LINE},
                {"type": "text", "text": project}
            ]);
            if placement == "separate_docs" {
                let (identity, docs) = pi.split_once('\n').unwrap();
                body["system"].as_array_mut().unwrap().extend([
                    json!({"type": "text", "text": identity}),
                    json!({"type": "text", "text": docs}),
                ]);
            } else if placement == "system" {
                body["system"].as_array_mut().unwrap().push(json!({"type": "text", "text": pi}));
            } else {
                let content = if placement == "developer_blocks" {
                    json!([{"type": "text", "text": project}, {"type": "text", "text": pi}])
                } else { json!(pi) };
                body["messages"].as_array_mut().unwrap().insert(0, json!({"role": "developer", "content": content}));
            }
            let Plan::Translated(t, kind) = plan(&body, &tpl) else { panic!("Pi 不能透传") };
            assert_eq!(kind, CcClientKind::PiAgent);
            let sent: Value = serde_json::from_slice(&t.body).unwrap();
            let text = sent["system"][2]["text"].as_str().unwrap();
            assert!(text.contains(project));
            assert!(!text.contains("inside pi, a coding agent harness."));
            assert!(!text.contains("Pi documentation"));
            assert!(!text.contains("/mock/pi-coding-agent"));
            assert!(genuine::is_genuine_cc(&sent));
            assert_eq!(sent["messages"][1]["content"][0]["input"]["file_path"], "C:\\项目😀\\a.txt");
        }
    }

    #[test]
    fn mode_gates_behaviour() {
        let tpl = template::test_template();
        // 带工具的 Grok Build。
        let unsupported = json!({"model": "m", "system": "You are Grok released by xAI",
                                 "tools": [{"name": "spawn_subagent"}], "messages": [{"role": "user", "content": "hi"}]});
        set_mode(DarioCcMode::Off);
        assert!(prepare(&unsupported, Some(&tpl)).unwrap().bytes.is_none());
        set_mode(DarioCcMode::Observe);
        assert!(prepare(&unsupported, Some(&tpl)).unwrap().bytes.is_none(), "observe 只记录,照常转发");
        set_mode(DarioCcMode::On);
        assert!(prepare(&unsupported, None).unwrap().bytes.is_none(), "模板读不到按 off");
        let r = prepare(&unsupported, Some(&tpl)).err().expect("on 模式拒绝不支持的客户端");
        assert_eq!(r.client, CcClientKind::Core(ClientKind::GrokBuild));
        assert!(prepare(&genuine_body(), Some(&tpl)).unwrap().bytes.is_some());
        set_mode(DarioCcMode::Off);
    }
}
