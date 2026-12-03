//! 按客户端翻译（与 Kiro / Cursor 线同一思路）：先认出是哪家客户端，再把它的报文整理成
//! Quick 文本模式能稳定处理的标准 Anthropic 形态。
//!
//! ```text
//! 识别（gw_core::clients + 本线补认 Codex）→ ① 公共整理（按形态，不分客户端）→ ② 按客户端步骤
//! ```
//!
//! # 为什么 Quick 线也要有
//!
//! Quick 是**有状态**上游：网关只发增量，靠「消息哈希前缀 + 上一轮实际下发的 assistant」
//! 判断能否续 thread。各家客户端（及其前面的中转）报文习惯不同，不整理会出两类问题：
//! - **内容丢失**：`role=developer/system` 的消息（pi、Codex 经 Responses 转换、
//!   DeepSeek Harness 中段注入）在增量里只认 user，会被静默跳过；
//! - **每轮重建**：中转 new-api 给纯工具回合的 assistant 补 `...` 正文，与网关实际下发的
//!   空正文对不上，每轮都会被判成「历史被改」而开新 thread。
//!
//! # 不变量
//!
//! - 只依赖消息自身内容，同一条消息每轮整理结果逐字节相同（否则哈希前缀会分叉）。
//! - 不认识的客户端走 ①，不报错。

use gw_core::clients::{recognize, ClientKind, ClientSignals};
use gw_core::normalize::strip_leading_billing_lines;
use serde_json::{json, Value};

use crate::media::MediaItem;

/// 本线认出的客户端（在 gw-core 的基础上补 Codex：它经 `/v1/responses` 转换进来，
/// gw-core 的识别链没有这一项）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QuickClient {
    Core(ClientKind),
    Codex,
}

impl QuickClient {
    pub fn as_str(self) -> &'static str {
        match self {
            QuickClient::Core(kind) => kind.as_str(),
            QuickClient::Codex => "codex",
        }
    }
}

/// 翻译统计（只进日志）。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Translation {
    pub lifted_system: usize,
    pub inline_system: usize,
    pub dropped_placeholders: usize,
    pub media_placeholders: usize,
}

const CODEX_PREFIXES: &[&str] = &[
    "You are Codex",
    "You are a coding agent running in the Codex CLI",
];

/// 中转 new-api 在 OpenAI→Claude 转换里补的占位正文（见 caio-client-translators 记忆）。
const RELAY_PLACEHOLDER: &str = "...";

pub fn recognize_client(body: &Value) -> QuickClient {
    let signals = ClientSignals::from_body(body);
    let head = signals.system_text.trim_start();
    if CODEX_PREFIXES.iter().any(|prefix| head.starts_with(prefix)) {
        return QuickClient::Codex;
    }
    QuickClient::Core(recognize(&signals))
}

/// 就地整理请求体，返回认出的客户端与统计。
pub fn translate(body: &mut Value) -> (QuickClient, Translation) {
    let (client, stats, _) = translate_with_media(body);
    (client, stats)
}

/// 同 [`translate`]，并交出从报文里取出的图片/文档（原位置已换成稳定占位文字）。
pub fn translate_with_media(body: &mut Value) -> (QuickClient, Translation, Vec<MediaItem>) {
    let client = recognize_client(body);
    let mut stats = Translation::default();
    strip_billing_header(body);
    lift_role_messages(body, &mut stats);
    drop_relay_placeholders(body, &mut stats);
    // 必须最后做：取出的媒体记的是整理后 messages 的下标。
    let media = take_media(body, &mut stats);
    // ② 按客户端：目前各家都只需要 ① 的形态整理；有证据了再按 client 挂步骤。
    (client, stats, media)
}

/// Claude Code 的计费头行（每请求滚动的 cch 指纹）会让 system 每轮不同；去掉它，
/// 无会话元数据时的内容锚点与上游 custom_prompt 才稳定。
fn strip_billing_header(body: &mut Value) {
    match body.get_mut("system") {
        Some(Value::String(text)) => {
            let stripped = strip_leading_billing_lines(text);
            if stripped.len() != text.len() {
                *text = stripped.to_owned();
            }
        }
        Some(Value::Array(blocks)) => {
            for block in blocks.iter_mut() {
                if let Some(Value::String(text)) = block.get_mut("text") {
                    let stripped = strip_leading_billing_lines(text);
                    if stripped.len() != text.len() {
                        *text = stripped.to_owned();
                    }
                }
            }
            blocks.retain(|block| {
                block.get("type").and_then(Value::as_str) != Some("text")
                    || block
                        .get("text")
                        .and_then(Value::as_str)
                        .is_some_and(|text| !text.trim().is_empty())
            });
        }
        _ => {}
    }
}

/// `role=developer/system` 消息：第一条 assistant 之前的并进 top-level system（它们就是
/// 系统提示，pi / Codex 都这样放）；之后的改成 user 消息并标明来源（中段注入的系统提醒）。
fn lift_role_messages(body: &mut Value, stats: &mut Translation) {
    let Some(messages) = body.get_mut("messages").and_then(Value::as_array_mut) else {
        return;
    };
    let is_role = |message: &Value| {
        matches!(
            message.get("role").and_then(Value::as_str),
            Some("developer" | "system")
        )
    };
    if !messages.iter().any(is_role) {
        return;
    }
    let mut lifted = Vec::new();
    let mut seen_assistant = false;
    let mut out = Vec::with_capacity(messages.len());
    for message in messages.drain(..) {
        if message.get("role").and_then(Value::as_str) == Some("assistant") {
            seen_assistant = true;
        }
        if !is_role(&message) {
            out.push(message);
            continue;
        }
        let text = message_text(&message);
        if text.trim().is_empty() {
            continue;
        }
        if seen_assistant {
            stats.inline_system += 1;
            out.push(json!({
                "role": "user",
                "content": [{"type": "text", "text": format!("<system-instruction>\n{text}\n</system-instruction>")}]
            }));
        } else {
            stats.lifted_system += 1;
            lifted.push(text);
        }
    }
    *messages = out;
    if lifted.is_empty() {
        return;
    }
    let extra = lifted.join("\n\n");
    let merged = match body.get("system") {
        Some(Value::String(text)) if !text.trim().is_empty() => format!("{text}\n\n{extra}"),
        Some(Value::Array(blocks)) if !blocks.is_empty() => {
            let mut blocks = blocks.clone();
            blocks.push(json!({"type": "text", "text": extra}));
            body["system"] = Value::Array(blocks);
            return;
        }
        _ => extra,
    };
    body["system"] = Value::String(merged);
}

/// 中转补的 `...`：开头整条 `...` 的 user 占位删掉；assistant 里与 tool_use 同在的
/// `...` 正文块删掉（网关下发时那里是空正文，不删会每轮判成历史被改）。
fn drop_relay_placeholders(body: &mut Value, stats: &mut Translation) {
    let Some(messages) = body.get_mut("messages").and_then(Value::as_array_mut) else {
        return;
    };
    while messages.len() > 1
        && messages[0].get("role").and_then(Value::as_str) == Some("user")
        && message_text(&messages[0]).trim() == RELAY_PLACEHOLDER
    {
        messages.remove(0);
        stats.dropped_placeholders += 1;
    }
    for message in messages.iter_mut() {
        if message.get("role").and_then(Value::as_str) != Some("assistant") {
            continue;
        }
        let Some(blocks) = message.get_mut("content").and_then(Value::as_array_mut) else {
            continue;
        };
        if !blocks
            .iter()
            .any(|block| block.get("type").and_then(Value::as_str) == Some("tool_use"))
        {
            continue;
        }
        let before = blocks.len();
        blocks.retain(|block| {
            !(block.get("type").and_then(Value::as_str) == Some("text")
                && block.get("text").and_then(Value::as_str).map(str::trim) == Some(RELAY_PLACEHOLDER))
        });
        stats.dropped_placeholders += before - blocks.len();
    }
}

/// 图片/文档取出来、原位换成占位文字（含 tool_result 里的：Claude Code 读图、Codex
/// view_image 的结果都在那里）。取出的内容由发送路径按轮挂成附件。
fn take_media(body: &mut Value, stats: &mut Translation) -> Vec<MediaItem> {
    let mut media = Vec::new();
    let Some(messages) = body.get_mut("messages").and_then(Value::as_array_mut) else {
        return media;
    };
    for (index, message) in messages.iter_mut().enumerate() {
        let Some(blocks) = message.get_mut("content").and_then(Value::as_array_mut) else {
            continue;
        };
        for block in blocks.iter_mut() {
            take_one(block, index, stats, &mut media);
            if block.get("type").and_then(Value::as_str) == Some("tool_result") {
                if let Some(inner) = block.get_mut("content").and_then(Value::as_array_mut) {
                    for part in inner.iter_mut() {
                        take_one(part, index, stats, &mut media);
                    }
                }
            }
        }
    }
    media
}

fn take_one(block: &mut Value, index: usize, stats: &mut Translation, media: &mut Vec<MediaItem>) {
    if let Some(item) = crate::media::take_media_block(block, index) {
        stats.media_placeholders += 1;
        media.extend(item);
    }
}

fn message_text(message: &Value) -> String {
    match message.get("content") {
        Some(Value::String(text)) => text.clone(),
        Some(Value::Array(blocks)) => blocks
            .iter()
            .filter(|block| block.get("type").and_then(Value::as_str) == Some("text"))
            .filter_map(|block| block.get("text").and_then(Value::as_str))
            .collect::<Vec<_>>()
            .join("\n"),
        _ => String::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn 认出codex() {
        let body = json!({"system":"You are Codex, based on GPT-5.","messages":[]});
        assert_eq!(recognize_client(&body), QuickClient::Codex);
        let body = json!({"system":"You are OpenCode, the best coding agent","messages":[]});
        assert_eq!(recognize_client(&body).as_str(), "opencode");
    }

    #[test]
    fn 首个assistant之前的developer并进system之后的变user() {
        let mut body = json!({"messages":[
            {"role":"user","content":"..."},
            {"role":"developer","content":"你是 pi"},
            {"role":"user","content":"hi"},
            {"role":"assistant","content":"ok"},
            {"role":"system","content":[{"type":"text","text":"提醒：注意格式"}]},
            {"role":"user","content":"next"}
        ]});
        let (_, stats) = translate(&mut body);
        assert_eq!(stats.lifted_system, 1);
        assert_eq!(stats.inline_system, 1);
        assert_eq!(stats.dropped_placeholders, 1);
        assert_eq!(body["system"], "你是 pi");
        let roles: Vec<_> = body["messages"].as_array().unwrap().iter().map(|m| m["role"].as_str().unwrap()).collect();
        assert_eq!(roles, ["user", "assistant", "user", "user"]);
        assert!(body["messages"][2]["content"][0]["text"].as_str().unwrap().contains("提醒：注意格式"));
    }

    #[test]
    fn developer追加到已有system块后() {
        let mut body = json!({"system":[{"type":"text","text":"S"}],"messages":[
            {"role":"developer","content":"D"},{"role":"user","content":"q"}
        ]});
        translate(&mut body);
        assert_eq!(body["system"], json!([{"type":"text","text":"S"},{"type":"text","text":"D"}]));
    }

    #[test]
    fn 工具回合的占位正文被删且翻译稳定() {
        let original = json!({"messages":[
            {"role":"user","content":"q"},
            {"role":"assistant","content":[{"type":"text","text":"..."},{"type":"tool_use","id":"t","name":"grep","input":{}}]},
            {"role":"user","content":[{"type":"tool_result","tool_use_id":"t","content":"x"}]}
        ]});
        let mut first = original.clone();
        translate(&mut first);
        assert_eq!(first["messages"][1]["content"].as_array().unwrap().len(), 1);
        let mut second = first.clone();
        translate(&mut second);
        assert_eq!(first, second);
    }

    #[test]
    fn 图片取出并换成占位包括tool_result里的() {
        let mut body = json!({"messages":[{"role":"user","content":[
            {"type":"image","source":{"type":"base64","media_type":"image/png","data":"AAAA"}},
            {"type":"tool_result","tool_use_id":"t","content":[{"type":"image","source":{}},{"type":"text","text":"ok"}]}
        ]}]});
        let (_, stats, media) = translate_with_media(&mut body);
        assert_eq!(stats.media_placeholders, 2);
        assert_eq!(media.len(), 1, "空 source 的图只留说明，不当附件");
        assert!(!body.to_string().contains("\"image\""));
    }

    #[test]
    fn 计费头行被去掉() {
        let mut body = json!({"system":[
            {"type":"text","text":"x-anthropic-billing-header: cc_version=2.1; cch=abc;"},
            {"type":"text","text":"You are Claude Code, Anthropic's official CLI for Claude."}
        ],"messages":[{"role":"user","content":"q"}]});
        let (client, _) = translate(&mut body);
        assert_eq!(client.as_str(), "claude_code");
        assert_eq!(body["system"].as_array().unwrap().len(), 1);
    }
}
