//! 会话标识与 conversationId 稳定派生(v2:system 锚点 + 首条有效 user 纯文本,见 `derive_conversation_id_from_messages`)。

use sha2::{Digest, Sha256};
use super::MessagesRequest;

/// 当前轮的消息范围(尾部连续 user 消息的起止下标,半开区间 `start..end`)。
///
/// 🟢 借鉴 static_flow `current_user_message_range`:从最后一条 user 消息向前回溯,
/// 把**尾部连续的 user 消息**整体作为"当前轮"。end = 最后一条 user 的下标+1,
/// start = 从该处向前直到遇到非 user 消息为止。
///
/// 动机:Claude Code / 代理链常把一轮拆成多条连续 user(text 与 tool_result 分条发),
/// 旧逻辑"只取最后一条作 current"会把同一当前轮的前半截误归 history,使 history 前缀
/// 随本轮内容抖动 → 毒化 Kiro prefix cache。把尾部连续 user 整体锚定为当前轮可避免。
///
/// 前置条件:`messages` 经过 prefill 预处理,末尾必为 user(调用方保证)。若无任何 user
/// 消息返回 None(调用方应已在更早处用 EmptyMessages 拦截)。
pub(super) fn current_user_message_range(
    messages: &[crate::anthropic_types::Message],
) -> Option<std::ops::Range<usize>> {
    let end = messages.iter().rposition(|m| m.role == "user").map(|i| i + 1)?;
    let mut start = end - 1;
    while start > 0 && messages[start - 1].role == "user" {
        start -= 1;
    }
    Some(start..end)
}

/// 从 metadata.user_id 中提取 session UUID
///
/// 支持两种格式:
/// 1. 字符串格式: user_xxx_account__session_0b4445e1-f5be-49e1-87ce-62bbc28ad705
/// 2. JSON 格式: {"device_id":"...","account_uuid":"...","session_id":"UUID"}
///
/// 提取 session UUID 作为 conversationId
pub(super) fn extract_session_id(user_id: &str) -> Option<String> {
    // 先尝试 JSON 解析
    if let Ok(json) = serde_json::from_str::<serde_json::Value>(user_id) {
        if let Some(session_id) = json.get("session_id").and_then(|v| v.as_str()) {
            if is_valid_uuid(session_id) {
                return Some(session_id.to_string());
            }
        }
    }

    // 回退到字符串格式: 查找 "session_" 后面的内容
    if let Some(pos) = user_id.find("session_") {
        let session_part = &user_id[pos + 8..]; // "session_" 长度为 8
        if let Some(uuid_str) = session_part.get(..36) {
            if is_valid_uuid(uuid_str) {
                return Some(uuid_str.to_string());
            }
        }
    }
    None
}

/// 简单验证 UUID 格式（36 字符，包含 4 个连字符）
pub(super) fn is_valid_uuid(s: &str) -> bool {
    s.len() == 36 && s.chars().filter(|c| *c == '-').count() == 4
}

/// 归一化客户端 system 文本，用于 agent 身份区分。
///
/// 与 `build_history` 里 client_system 的口径**完全一致**（strip_rolling_fingerprints
/// 逐段剥除 + `\n` join），保证用于身份哈希的文本和实际折叠进 history[0] 的 system 同源。
/// 无 system 或空 system 都返回空串。
///
/// 注(块1a):strip_rolling_fingerprints 已上收到 [`super::normalize`] 作为单一实现
/// (精确 billing strip)。conversationId 锚点继续走本函数(pre-routing 的 top-level system),
/// 不含块1a 新增的 role=system 路由产物,故 conversationId 跨轮稳定。
pub(super) fn normalized_client_system(req: &MessagesRequest) -> String {
    normalized_system(req.system.as_deref())
}

/// [`normalized_client_system`] 的字段版(亲和键探针不构造整个 `MessagesRequest`)。
pub(super) fn normalized_system(system: Option<&[crate::anthropic_types::SystemMessage]>) -> String {
    system
        .map(|system| {
            system
                .iter()
                .map(|s| super::normalize::strip_rolling_fingerprints(&s.text))
                .collect::<Vec<_>>()
                .join("\n")
        })
        .unwrap_or_default()
}

// 按 UTF-8 字符边界安全截取 `s` 的前 `max_bytes` 字节(不在多字节字符中间切断),
// 与客户端识别共用 gw-core 的同一份实现。
pub(super) use gw_core::clients::safe_prefix;

/// 无会话号时的 conversationId 派生(**v2,2026-12-17**)。
///
/// Anthropic 客户端里只有 Claude Code 在 `metadata.user_id` 带会话号;OpenCode / Grok Build /
/// DeepSeek Harness / pi 等都不带,只能按内容派生。派生值同时用作发往上游的 conversationId
/// (`scope` = 账号盐)、worker 选号亲和键与会话级拒答闸门的键(`scope` 为空),所以它**必须
/// 从第 1 轮起跨轮不变**,否则上游 prefix cache、cache_sim 与钉号会在会话中途冷启动一次。
///
/// ## v1 的问题(为什么改)
///
/// v1 哈希「前 2 条 user 消息的整段 JSON」:
/// 1. 第 1 轮只有 1 条 user,第 2 轮才凑齐 2 条 → **第 1→2 轮必换 ID**(每个会话都中招);
/// 2. 整段 JSON 含 `cache_control`,客户端每轮把缓存标记挪到最新消息 → ID 随标记位置漂移,
///    本机 OpenCode 直连实测两轮 conversationId 不同、缓存全 miss。
///
/// 12-17 用线上 1795 条无会话号请求回放(按「后一请求以前一请求为前缀」认同一会话,1635 对
/// 相邻请求):v1 在 OpenCode 661 对里变 21 次、Grok Build 580 对里变 14 次;v2 分别为 1、0,
/// 剩余变化全部来自客户端自己改了 system 锚点内的内容。不同终端用户撞到同一 v2 指纹:0。
///
/// ## v2 的哈希输入(每段带长度前缀,见 [`uuid_from_parts`])
///
/// - `acct:` 账号盐(`scope` 非空时,放最前;语义同 v1,见下文);
/// - `conv-v2` 版本标记(与 v1 及其它派生域隔离);
/// - `sys:` system 锚点(调用方截好的前 [`super::SYSTEM_ANCHOR_PREFIX_LEN`] 字节;纯空白视同无);
/// - `dev:` **仅 system 为空时**:第一条 assistant 之前的 `role=developer` 文本(pi 把系统提示
///   放在 developer 里,不并入就只剩开场白可区分);
/// - `u1:` / `m1:` **首条有效 user** 的纯文本与媒体摘要(见 [`opening_anchor`]):只取 text 块,
///   忽略 `cache_control` 与 tool_result,剥 `<system-reminder>` 等临时提醒块,跳过空消息与
///   new-api 插的 `...` 占位。首条有效 user 在历史里不变,所以指纹从第 1 轮起稳定。
///
/// /compact 等真正重建上下文的场景,首条 user 会变,自然换槽,符合语义。
///
/// ⚠️ 上线时所有**无会话号**的在途会话会换一次 ID(冷启动一次),之后稳定;带会话号的
/// (Claude Code)不走这里,不受影响。
///
/// ⚠️ 已知代价:system 前缀与首条有效 user 都相同的**不同**会话共用一个 ID(v1 从第 2 轮起
/// 能分开)。12-17 回放:1789 条无会话号请求里约 6% 落在这种指纹上,且全部属于同一终端用户
/// (同人用同一句开场开多个会话)。后果限于同号内:钉到同一个号、`plan_session_contexts` 全局表
/// 共用一条记录(多会话同时用不同模型时首轮 session_context 可能写成别的会话的模型)。
/// 一次即拦的伪造签名闸门为此另并入前两条 user,见 gw-app `conv_refusal::forged_key`。
///
/// ## 为什么上游 ID 必须按账号分叉
///
/// 这个 ID 原先只由**请求内容**决定,于是「同一会话」在任何账号上都是同一个
/// `conversationId`。而池里的号寿命只有 ~50 分钟(2026-08-07 实测),客户端会话却能跑
/// 几小时 —— 结果是**同一个 conversationId 被依次发给一串不同的 AWS 账号**。
/// 从上游风控看,这是账号池的教科书特征:一个客户端会话不可能横跨多个订阅账号。
/// 走 `metadata.user_id` 那条路更糟 —— 那时 ID 就是客户端 session id 的原文。
///
/// 按 `(内容, 账号)` 派生同时满足两边:**同号同会话恒等**(缓存照旧命中)、
/// **换号即换 ID**(不可关联)。而且它是**纯函数**,不需要记「上次是哪个号」——
/// 无状态才能跨 router/worker 多进程与重启保持一致。随机值反而更糟:同号同会话拿到多个 ID,
/// 且上游 prefix cache 按 conversationId 分槽,随机化等于每次冷启动。
pub(super) fn derive_conversation_id_from_messages(
    messages: &[crate::anthropic_types::Message],
    system_anchor: &str,
    scope: &str,
) -> String {
    derive_conversation_id_from_role_contents(
        messages.iter().map(|m| (m.role.as_str(), Some(&m.content))),
        system_anchor,
        scope,
    )
}

/// [`derive_conversation_id_from_messages`] 的核心:只吃按序的 `(role, content)`,
/// 供亲和键探针直接借原始 body 里的正文(不复制消息,含图时可达数 MB)。
pub(super) fn derive_conversation_id_from_role_contents<'a, I>(
    messages: I,
    system_anchor: &str,
    scope: &str,
) -> String
where
    I: IntoIterator<Item = (&'a str, Option<&'a serde_json::Value>)>,
{
    let opening = opening_anchor(messages);
    let sys = if system_anchor.trim().is_empty() { "" } else { system_anchor };
    let dev = if sys.is_empty() {
        safe_prefix(&opening.developer, super::SYSTEM_ANCHOR_PREFIX_LEN)
    } else {
        ""
    };
    let mut parts: Vec<&[u8]> = Vec::with_capacity(11);
    if !scope.is_empty() {
        parts.push(b"acct:");
        parts.push(scope.as_bytes());
    }
    parts.extend_from_slice(&[
        b"conv-v2".as_slice(),
        b"sys:",
        sys.as_bytes(),
        b"dev:",
        dev.as_bytes(),
        b"u1:",
        opening.text.as_bytes(),
        b"m1:",
        opening.media.as_bytes(),
    ]);
    uuid_from_parts(&parts)
}

/// 会话开场锚点:首条有效 user 的纯文本 / 媒体摘要,以及它之前(且在第一条 assistant 之前)
/// 出现的 developer 提示。
#[derive(Debug, Default, PartialEq, Eq)]
pub(super) struct OpeningAnchor {
    pub(super) developer: String,
    pub(super) text: String,
    pub(super) media: String,
}

/// 不算「有效开场」的 user 文本:空(纯 tool_result / 纯提醒块)与 new-api 把空正文转成的 `...`。
const PLACEHOLDER_OPENERS: [&str; 2] = ["", "..."];

/// 从 `(role, content)` 序列取会话开场锚点。输入同时适配 `Message` 切片与原始 `&Value` 消息。
///
/// 规则:按顺序扫描;第一条 assistant 之前的 developer 文本累加进 `developer`;遇到第一条
/// 「剥掉临时提醒后文本非占位、或带媒体」的 user 即返回。一条有效 user 都没有(极少见,如
/// 整段只有占位)时 `text`/`media` 为空,指纹退化为 system/developer 锚点。
pub(super) fn opening_anchor<'a, I>(messages: I) -> OpeningAnchor
where
    I: IntoIterator<Item = (&'a str, Option<&'a serde_json::Value>)>,
{
    let mut developer: Vec<String> = Vec::new();
    let mut seen_assistant = false;
    for (role, content) in messages {
        match role {
            "assistant" => seen_assistant = true,
            "developer" if !seen_assistant => {
                let t = super::history::strip_ephemeral_blocks(&super::content_plain_text(content));
                let t = t.trim();
                if !t.is_empty() {
                    developer.push(t.to_string());
                }
            }
            "user" => {
                let text = super::history::strip_ephemeral_blocks(&super::content_plain_text(content))
                    .trim()
                    .to_string();
                let media = super::content_media_digest(content);
                if media.is_empty() && PLACEHOLDER_OPENERS.contains(&text.as_str()) {
                    continue;
                }
                return OpeningAnchor { developer: developer.join("\n"), text, media };
            }
            _ => {}
        }
    }
    OpeningAnchor { developer: developer.join("\n"), ..OpeningAnchor::default() }
}

/// 把若干段字节哈希成 UUID 形态字符串。
///
/// 抽出来给 [`super::scope_session_id`] 复用:客户端 session id 按账号重派生时,
/// 输出必须仍然长得像 Kiro 客户端会发的 UUID(拼前缀会造出上游没见过的形状)。
/// 每段自带长度前缀,防止跨段拼接碰撞。
pub(super) fn uuid_from_parts(parts: &[&[u8]]) -> String {
    let mut h = Sha256::new();
    for p in parts {
        h.update((p.len() as u64).to_be_bytes());
        h.update(p);
    }
    uuid_shape(&h.finalize())
}

/// sha256 摘要 → UUID 串(不强求真 v4 标志位,Kiro 只看字符串相等)。
fn uuid_shape(digest: &[u8]) -> String {
    let bytes: [u8; 16] = digest[..16].try_into().expect("sha256 has 32 bytes");
    format!(
        "{:08x}-{:04x}-{:04x}-{:04x}-{:012x}",
        u32::from_be_bytes(bytes[0..4].try_into().unwrap()),
        u16::from_be_bytes(bytes[4..6].try_into().unwrap()),
        u16::from_be_bytes(bytes[6..8].try_into().unwrap()),
        u16::from_be_bytes(bytes[8..10].try_into().unwrap()),
        u64::from_be_bytes({
            let mut b = [0u8; 8];
            b[2..].copy_from_slice(&bytes[10..16]);
            b
        }) & 0x0000_ffff_ffff_ffff,
    )
}

/// 基于 conversationId 派生 **稳定** 的 agentContinuationId(同一对话恒等)。
///
/// 与 `derive_conversation_id_from_messages` 同款哈希,但加固定盐 `agent-continuation:` 区分
/// 两个 ID(避免相等)。逐字节对齐 kiro.rs `converter.rs::derive_agent_continuation_id`。
///
/// 【2026-06-15 修正】此前(2026-06-13)误判"发 agentContinuationId 即破缓存"而删除,理由是
/// "kiro.rs/static_flow 都不发"——**经核对 kiro.rs 生产明确在发**(且其代码实测注释:稳定的
/// agentContinuationId 让 metering 降 ~36%,fresh/不稳定才 miss)。caio 自身 2026-05-24 A/B 命中
/// 时该字段也**在发**(基线含它,6-13 才删)。删除后线上实测 0% 真实命中、credit +49% vs kiro.rs。
/// 故此处恢复派生,经 [`super::agent_continuation_enabled`] 开关上 wire(默认关,A/B 灰度)。
pub(super) fn derive_agent_continuation_id(conversation_id: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(b"agent-continuation:");
    hasher.update(conversation_id.as_bytes());
    let digest = hasher.finalize();
    let bytes: [u8; 16] = digest[..16].try_into().expect("sha256 has 32 bytes");
    format!(
        "{:08x}-{:04x}-{:04x}-{:04x}-{:012x}",
        u32::from_be_bytes(bytes[0..4].try_into().unwrap()),
        u16::from_be_bytes(bytes[4..6].try_into().unwrap()),
        u16::from_be_bytes(bytes[6..8].try_into().unwrap()),
        u16::from_be_bytes(bytes[8..10].try_into().unwrap()),
        u64::from_be_bytes({
            let mut b = [0u8; 8];
            b[2..].copy_from_slice(&bytes[10..16]);
            b
        }) & 0x0000_ffff_ffff_ffff,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extract_session_id_handles_multibyte_utf8_across_byte_36() {
        // 35 字节 ASCII + 3 字节中文字符('中' 占字节 35..38),第 36 字节落在字符内部:
        // 旧实现 `&session_part[..36]` 会 panic,新实现必须安全返回 None。
        let cjk_straddle = "user_x_session_01234567-89ab-cdef-0123-456789abcde中";
        assert_eq!(extract_session_id(cjk_straddle), None);

        // 34 字节 ASCII + 4 字节 emoji('😀' 占字节 34..38),第 36 字节同样不在字符边界。
        let emoji_straddle = format!("prefix_session_{}😀tail", "a".repeat(34));
        assert_eq!(extract_session_id(&emoji_straddle), None);

        // 合法 36 字节 ASCII UUID 后紧跟多字节 UTF-8 仍正常提取。
        let valid_with_utf8 = "user_x_session_0b4445e1-f5be-49e1-87ce-62bbc28ad705中文";
        assert_eq!(
            extract_session_id(valid_with_utf8).as_deref(),
            Some("0b4445e1-f5be-49e1-87ce-62bbc28ad705")
        );
    }
}
