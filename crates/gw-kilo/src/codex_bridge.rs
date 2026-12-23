//! Codex CLI & Codex Desktop ↔ Kilo `/api/v1/responses` 双向工具与 SSE 桥接层。
//!
//! 设计不变量：
//! - **出站 Kilo 线缆严格纯净**：发往 `ai-gateway.kilo.ai/api/v1/responses` 的请求体
//!   永远只包含官方 `kilo v7.9.0` 白名单字段与标准 `type: "function"` 工具，绝不泄露任何
//!   `custom` / `namespace` / `local_shell` / `additional_tools` / `web_search` / `tool_search` 特征；
//! - **无翻译零开销直通**：当入站请求未使用 Codex 专属工具（`bridge.is_empty()`）时，
//!   出站 SSE 适配器零分配、零重序列化原样直通；
//! - **无损双向还原**：将上游返回的 `function_call` SSE 生命周期与 `response.completed.response.output[]`
//!   （同时覆盖流式与 `stream: false` 非流式聚合）精准还原为 Codex CLI / Desktop 原生识别的
//!   `custom_tool_call`（如 `apply_patch` / `exec`）、带 `namespace` 的 `function_call` 或 `local_shell_call`。

use std::collections::{HashMap, HashSet};

use serde_json::{Map, Value};
use sha2::{Digest, Sha256};

use crate::stream::ParsedSseEvent;

const MAX_OPENAI_TOOL_NAME_LEN: usize = 64;
/// `local_shell` 包装为标准 `function` 工具时使用的中性默认函数名（不含任何竞品/宿主工具指纹）。
pub const DEFAULT_LOCAL_SHELL_WIRE_NAME: &str = "run_shell_command";
/// 当上游省略 `output_index` 时用于内部槽位隔离的合成索引起点，绝不输出到下游 JSON。
const SYNTHETIC_OUTPUT_INDEX_BASE: u64 = 1u64 << 62;

/// 工具查找维度（区分普通函数、命名空间函数与 custom 工具，避免同名碰撞相互污染）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum ToolLookupKind {
    NamespacedFunction,
    Custom,
}

/// 单条需要出站反向还原的工具映射目标。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TranslatedToolTarget {
    /// 入站 `type: "custom"` 工具（如 Codex CLI / Desktop 的 `apply_patch` / `exec`），
    /// 发往上游时包装为单参数 `{"input": "<raw>"}` 的 `type: "function"`，返回时还原为 `custom_tool_call`。
    Custom {
        orig_name: String,
        orig_namespace: Option<String>,
    },
    /// 入站 `type: "namespace"` 内的 `type: "function"` 子工具，发往上游时拍平为顶层 `function`，
    /// 返回时还原原始 `(namespace, name)`。
    NamespacedFunction {
        orig_name: String,
        orig_namespace: String,
    },
    /// 入站 `type: "local_shell"` / `"shell"` 工具，发往上游时包装为 `function`，返回时还原为 `local_shell_call`。
    LocalShell,
}

/// 单次请求的确定性 Codex ↔ Kilo 工具映射表（无跨请求共享可变状态）。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CodexToolBridge {
    /// `wire_name -> target`（用于出站 SSE / `response.completed` 反向还原；仅含需翻译的工具）。
    by_wire_name: HashMap<String, TranslatedToolTarget>,
    /// 已显式声明的普通顶层 `type: "function"` 工具名集合（绝不与 custom/namespace 互染）。
    plain_functions: HashSet<String>,
    /// `(kind, orig_namespace, orig_name) -> wire_name`（仅记录已翻译的 custom 与 namespaced 工具）。
    by_orig_key: HashMap<(ToolLookupKind, Option<String>, String), String>,
    /// 已占用的上游 `wire_name` 集合（保证确定性无碰撞）。
    used_wire_names: HashSet<String>,
    /// `local_shell` 分配到的上游 `wire_name`。
    local_shell_wire_name: Option<String>,
}

impl CodexToolBridge {
    pub fn is_empty(&self) -> bool {
        self.by_wire_name.is_empty()
    }

    pub fn lookup_wire(&self, wire_name: &str) -> Option<&TranslatedToolTarget> {
        self.by_wire_name.get(wire_name)
    }

    pub fn local_shell_wire_name(&self) -> Option<&str> {
        self.local_shell_wire_name.as_deref()
    }

    /// 预留一个普通顶层 `type: "function"` 工具名，确保其在任何顺序下都不会被后续扁平化/合成工具抢占或静默丢弃。
    pub fn reserve_plain_function(&mut self, name: &str) {
        self.used_wire_names.insert(name.to_owned());
        self.plain_functions.insert(name.to_owned());
    }

    /// 登记一个 `type: "custom"` 工具（顶层或 `namespace` 内），返回确定性的上游 `wire_name`。
    pub fn register_custom(&mut self, orig_namespace: Option<&str>, orig_name: &str) -> String {
        let key = (
            ToolLookupKind::Custom,
            orig_namespace.map(ToOwned::to_owned),
            orig_name.to_owned(),
        );
        if let Some(existing) = self.by_orig_key.get(&key) {
            return existing.clone();
        }
        let wire_name = self.allocate_wire_name(orig_namespace, orig_name);
        self.by_orig_key.insert(key, wire_name.clone());
        self.by_wire_name.insert(
            wire_name.clone(),
            TranslatedToolTarget::Custom {
                orig_name: orig_name.to_owned(),
                orig_namespace: orig_namespace.map(ToOwned::to_owned),
            },
        );
        wire_name
    }

    /// 登记一个 `type: "namespace"` 内的 `type: "function"` 子工具，返回确定性的上游 `wire_name`。
    pub fn register_namespaced_function(&mut self, orig_namespace: &str, orig_name: &str) -> String {
        let key = (
            ToolLookupKind::NamespacedFunction,
            Some(orig_namespace.to_owned()),
            orig_name.to_owned(),
        );
        if let Some(existing) = self.by_orig_key.get(&key) {
            return existing.clone();
        }
        let wire_name = self.allocate_wire_name(Some(orig_namespace), orig_name);
        self.by_orig_key.insert(key, wire_name.clone());
        self.by_wire_name.insert(
            wire_name.clone(),
            TranslatedToolTarget::NamespacedFunction {
                orig_name: orig_name.to_owned(),
                orig_namespace: orig_namespace.to_owned(),
            },
        );
        wire_name
    }

    /// 登记 `type: "local_shell"` 工具，返回确定性的上游 `wire_name`。
    pub fn register_local_shell(&mut self) -> String {
        if let Some(existing) = &self.local_shell_wire_name {
            return existing.clone();
        }
        let wire_name = self.allocate_unique_name(DEFAULT_LOCAL_SHELL_WIRE_NAME, "local_shell");
        self.local_shell_wire_name = Some(wire_name.clone());
        self.by_wire_name
            .insert(wire_name.clone(), TranslatedToolTarget::LocalShell);
        wire_name
    }

    /// 严格校验并解析 `tool_choice` 目标：必须在当前请求的已声明工具中存在、类型匹配且无歧义，否则返回错误原因（HTTP 400）。
    pub fn resolve_declared_tool_choice(
        &self,
        kind: &str,
        orig_namespace: Option<&str>,
        orig_name: &str,
    ) -> Result<String, String> {
        match kind {
            "custom" => {
                let key = (
                    ToolLookupKind::Custom,
                    orig_namespace.map(ToOwned::to_owned),
                    orig_name.to_owned(),
                );
                if let Some(mapped) = self.by_orig_key.get(&key) {
                    return Ok(mapped.clone());
                }
                if orig_namespace.is_none() {
                    let mut matches = self.by_orig_key.iter().filter_map(|((k, _, n), w)| {
                        (*k == ToolLookupKind::Custom && n == orig_name).then_some(w.as_str())
                    });
                    if let Some(first) = matches.next() {
                        if matches.next().is_some() {
                            return Err(format!(
                                "tool_choice 指定 custom 工具 {orig_name:?} 存在多个命名空间歧义，请显式指定 namespace"
                            ));
                        }
                        return Ok(first.to_owned());
                    }
                }
                Err(format!(
                    "tool_choice 指定的 custom 工具 {orig_name:?} 未在当前 tools 中声明"
                ))
            }
            "function" => {
                if let Some(ns) = orig_namespace {
                    let key = (
                        ToolLookupKind::NamespacedFunction,
                        Some(ns.to_owned()),
                        orig_name.to_owned(),
                    );
                    if let Some(mapped) = self.by_orig_key.get(&key) {
                        return Ok(mapped.clone());
                    }
                    if ns == "functions" && self.plain_functions.contains(orig_name) {
                        return Ok(orig_name.to_owned());
                    }
                    return Err(format!(
                        "tool_choice 指定的命名空间函数 {ns}::{orig_name} 未在当前 tools 中声明"
                    ));
                }
                if self.plain_functions.contains(orig_name) {
                    return Ok(orig_name.to_owned());
                }
                if let Some(mapped) = self.by_orig_key.get(&(
                    ToolLookupKind::NamespacedFunction,
                    Some("functions".to_owned()),
                    orig_name.to_owned(),
                )) {
                    return Ok(mapped.clone());
                }
                let mut matches = self.by_orig_key.iter().filter_map(|((k, _, n), w)| {
                    (*k == ToolLookupKind::NamespacedFunction && n == orig_name)
                        .then_some(w.as_str())
                });
                if let Some(first) = matches.next() {
                    if matches.next().is_some() {
                        return Err(format!(
                            "tool_choice 指定函数 {orig_name:?} 存在多个命名空间歧义，请显式指定 namespace"
                        ));
                    }
                    return Ok(first.to_owned());
                }
                Err(format!(
                    "tool_choice 指定的函数 {orig_name:?} 未在当前 tools 中声明"
                ))
            }
            other => Err(format!("不支持的 tool_choice 类型: {other}")),
        }
    }

    /// 为多轮历史回放解析对应的上游 `wire_name`（按 custom / function 类型精确查找；
    /// 若历史中的工具已在后续轮次被裁剪，则按确定性回退规则生成合法名）。
    pub fn resolve_history_wire_name(
        &self,
        is_custom: bool,
        orig_namespace: Option<&str>,
        orig_name: &str,
    ) -> String {
        if is_custom {
            let key = (
                ToolLookupKind::Custom,
                orig_namespace.map(ToOwned::to_owned),
                orig_name.to_owned(),
            );
            if let Some(mapped) = self.by_orig_key.get(&key) {
                return mapped.clone();
            }
            if orig_namespace.is_none() {
                if let Some(w) = self.find_unique_by_kind(ToolLookupKind::Custom, orig_name) {
                    return w.to_owned();
                }
            }
        } else {
            if orig_namespace.is_none() && self.plain_functions.contains(orig_name) {
                return orig_name.to_owned();
            }
            if let Some(ns) = orig_namespace {
                let key = (
                    ToolLookupKind::NamespacedFunction,
                    Some(ns.to_owned()),
                    orig_name.to_owned(),
                );
                if let Some(mapped) = self.by_orig_key.get(&key) {
                    return mapped.clone();
                }
                if ns == "functions" && self.plain_functions.contains(orig_name) {
                    return orig_name.to_owned();
                }
            } else {
                if let Some(mapped) = self.by_orig_key.get(&(
                    ToolLookupKind::NamespacedFunction,
                    Some("functions".to_owned()),
                    orig_name.to_owned(),
                )) {
                    return mapped.clone();
                }
                if let Some(w) =
                    self.find_unique_by_kind(ToolLookupKind::NamespacedFunction, orig_name)
                {
                    return w.to_owned();
                }
            }
        }
        match orig_namespace {
            None => sanitize_tool_name_fragment(orig_name),
            Some("functions") => bounded_wire_name(orig_name, &format!("functions\0{orig_name}")),
            Some(ns) => bounded_wire_name(&format!("{ns}__{orig_name}"), &format!("{ns}\0{orig_name}")),
        }
    }

    fn find_unique_by_kind(&self, kind: ToolLookupKind, orig_name: &str) -> Option<&str> {
        let mut matched: Option<&str> = None;
        for ((k, _, name), wire) in &self.by_orig_key {
            if *k == kind && name == orig_name {
                if matched.is_some() {
                    return None;
                }
                matched = Some(wire.as_str());
            }
        }
        matched
    }

    fn allocate_wire_name(&mut self, orig_namespace: Option<&str>, orig_name: &str) -> String {
        let raw_candidate = match orig_namespace {
            None | Some("functions") => orig_name.to_owned(),
            Some(ns) => format!("{ns}__{orig_name}"),
        };
        let seed = match orig_namespace {
            Some(ns) => format!("{ns}\0{orig_name}"),
            None => orig_name.to_owned(),
        };
        self.allocate_unique_name(&raw_candidate, &seed)
    }

    fn allocate_unique_name(&mut self, raw_candidate: &str, seed: &str) -> String {
        let base = bounded_wire_name(raw_candidate, seed);
        if self.used_wire_names.insert(base.clone()) {
            return base;
        }
        for n in 2u32..1000 {
            let suffix = format!("_{n}");
            let prefix_len = MAX_OPENAI_TOOL_NAME_LEN.saturating_sub(suffix.len());
            let mut candidate = base.chars().take(prefix_len).collect::<String>();
            candidate.push_str(&suffix);
            if self.used_wire_names.insert(candidate.clone()) {
                return candidate;
            }
        }
        let hash = short_hash8(seed);
        let fallback = format!("tool_{hash}");
        self.used_wire_names.insert(fallback.clone());
        fallback
    }
}

fn short_hash8(seed: &str) -> String {
    let digest = Sha256::digest(seed.as_bytes());
    format!(
        "{:02x}{:02x}{:02x}{:02x}",
        digest[0], digest[1], digest[2], digest[3]
    )
}

fn sanitize_tool_name_fragment(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for ch in raw.chars() {
        if ch.is_ascii_alphanumeric() || ch == '_' || ch == '-' {
            out.push(ch);
        } else {
            out.push('_');
        }
    }
    if out.is_empty() {
        "tool".to_owned()
    } else if out.len() <= MAX_OPENAI_TOOL_NAME_LEN {
        out
    } else {
        bounded_wire_name(&out, raw)
    }
}

fn bounded_wire_name(raw_candidate: &str, seed: &str) -> String {
    let mut clean = String::with_capacity(raw_candidate.len());
    for ch in raw_candidate.chars() {
        if ch.is_ascii_alphanumeric() || ch == '_' || ch == '-' {
            clean.push(ch);
        } else {
            clean.push('_');
        }
    }
    if clean.is_empty() {
        clean.push_str("tool");
    }
    if clean.len() <= MAX_OPENAI_TOOL_NAME_LEN {
        return clean;
    }
    let hash = short_hash8(seed);
    let prefix_len = MAX_OPENAI_TOOL_NAME_LEN - 9; // '_' + 8 hex
    let prefix: String = clean.chars().take(prefix_len).collect();
    format!("{prefix}_{hash}")
}

/// 从上游 `function_call.arguments`（预期为 `{"input":"..."}`）提取 `custom_tool_call.input` 原文。
///
/// 容错策略（绝不静默丢弃补丁或命令内容）：
/// 1. 优先取 JSON 对象的 `"input"` 字符串字段；
/// 2. 若模型误用了单一字符串字段（如 `{"patch": "..."}` / `{"code": "..."}`），取该唯一字段值；
/// 3. 若顶层本身是 JSON 字符串，反序列化返回；
/// 4. 其他情况原样返回未解析文本。
pub fn extract_custom_tool_input(raw_arguments: &str) -> String {
    if let Ok(val) = serde_json::from_str::<Value>(raw_arguments) {
        match val {
            Value::Object(map) => {
                if let Some(s) = map.get("input").and_then(Value::as_str) {
                    return s.to_owned();
                }
                if map.len() == 1 {
                    if let Some((_, Value::String(s))) = map.into_iter().next() {
                        return s;
                    }
                }
            }
            Value::String(s) => return s,
            _ => {}
        }
    }
    raw_arguments.to_owned()
}

/// 为 `custom_tool_call` 将上游 `fc_*` ID 映射为符合 Codex 规范的 `ctc_*` ID。
fn map_custom_item_id(orig_id: &str) -> String {
    if let Some(rest) = orig_id.strip_prefix("fc_") {
        format!("ctc_{rest}")
    } else if orig_id.is_empty() || orig_id.starts_with("ctc_") {
        orig_id.to_owned()
    } else {
        format!("ctc_{orig_id}")
    }
}

/// 为 `local_shell_call` 将上游 `fc_*` ID 映射为 `lsh_*` ID。
fn map_local_shell_item_id(orig_id: &str) -> String {
    if let Some(rest) = orig_id.strip_prefix("fc_") {
        format!("lsh_{rest}")
    } else if orig_id.is_empty() || orig_id.starts_with("lsh_") {
        orig_id.to_owned()
    } else {
        format!("lsh_{orig_id}")
    }
}

/// 增量流式解码器：从流式 `{"input":"..."}` JSON 片段中实时抽出 `"input"` 字符串的 UTF-8 增量，
/// 正确处理跨分片转义（`\"`、`\\`、`\n`、`\r`、`\t`、`\uXXXX` 及 UTF-16 代理对）。
#[derive(Debug, Default)]
struct CustomInputStreamExtractor {
    state: ExtractorState,
    key_buf: String,
    unicode_hex: String,
    pending_high_surrogate: Option<u16>,
    emitted: String,
}

#[derive(Debug, Default, PartialEq, Eq)]
enum ExtractorState {
    #[default]
    ExpectOpenBrace,
    ExpectKeyOrClose,
    InKey,
    ExpectColon,
    ExpectValueQuote,
    InValue,
    InValueEscape,
    InValueUnicode,
    Done,
    Aborted,
}

impl CustomInputStreamExtractor {
    fn push(&mut self, chunk: &str) -> String {
        let mut out = String::new();
        for ch in chunk.chars() {
            match self.state {
                ExtractorState::ExpectOpenBrace => {
                    if ch.is_ascii_whitespace() {
                        continue;
                    }
                    if ch == '{' {
                        self.state = ExtractorState::ExpectKeyOrClose;
                    } else {
                        self.state = ExtractorState::Aborted;
                    }
                }
                ExtractorState::ExpectKeyOrClose => {
                    if ch.is_ascii_whitespace() {
                        continue;
                    }
                    if ch == '"' {
                        self.key_buf.clear();
                        self.state = ExtractorState::InKey;
                    } else {
                        self.state = ExtractorState::Aborted;
                    }
                }
                ExtractorState::InKey => match ch {
                    '"' => {
                        if self.key_buf == "input" {
                            self.state = ExtractorState::ExpectColon;
                        } else {
                            self.state = ExtractorState::Aborted;
                        }
                    }
                    // 目标键 `"input"` 不含任何需要转义的字符；遇到转义键直接中止流式提取，
                    // 交由 `arguments.done` 的精确 `serde_json` 解析安全回退，避免错发错误前缀 delta。
                    '\\' => self.state = ExtractorState::Aborted,
                    other => {
                        // 目标键 `"input"` 仅 5 字节；超长非法首键立即中止，锁死缓冲上限防 O(N) 增长
                        if self.key_buf.len() >= 5 {
                            self.state = ExtractorState::Aborted;
                        } else {
                            self.key_buf.push(other);
                        }
                    }
                },
                ExtractorState::ExpectColon => {
                    if ch.is_ascii_whitespace() {
                        continue;
                    }
                    if ch == ':' {
                        self.state = ExtractorState::ExpectValueQuote;
                    } else {
                        self.state = ExtractorState::Aborted;
                    }
                }
                ExtractorState::ExpectValueQuote => {
                    if ch.is_ascii_whitespace() {
                        continue;
                    }
                    if ch == '"' {
                        self.state = ExtractorState::InValue;
                    } else {
                        self.state = ExtractorState::Aborted;
                    }
                }
                ExtractorState::InValue => match ch {
                    '"' => {
                        self.flush_dangling_surrogate(&mut out);
                        self.state = ExtractorState::Done;
                    }
                    '\\' => self.state = ExtractorState::InValueEscape,
                    other => {
                        self.flush_dangling_surrogate(&mut out);
                        out.push(other);
                    }
                },
                ExtractorState::InValueEscape => match ch {
                    '"' => {
                        self.flush_dangling_surrogate(&mut out);
                        out.push('"');
                        self.state = ExtractorState::InValue;
                    }
                    '\\' => {
                        self.flush_dangling_surrogate(&mut out);
                        out.push('\\');
                        self.state = ExtractorState::InValue;
                    }
                    '/' => {
                        self.flush_dangling_surrogate(&mut out);
                        out.push('/');
                        self.state = ExtractorState::InValue;
                    }
                    'b' => {
                        self.flush_dangling_surrogate(&mut out);
                        out.push('\u{0008}');
                        self.state = ExtractorState::InValue;
                    }
                    'f' => {
                        self.flush_dangling_surrogate(&mut out);
                        out.push('\u{000C}');
                        self.state = ExtractorState::InValue;
                    }
                    'n' => {
                        self.flush_dangling_surrogate(&mut out);
                        out.push('\n');
                        self.state = ExtractorState::InValue;
                    }
                    'r' => {
                        self.flush_dangling_surrogate(&mut out);
                        out.push('\r');
                        self.state = ExtractorState::InValue;
                    }
                    't' => {
                        self.flush_dangling_surrogate(&mut out);
                        out.push('\t');
                        self.state = ExtractorState::InValue;
                    }
                    'u' => {
                        self.unicode_hex.clear();
                        self.state = ExtractorState::InValueUnicode;
                    }
                    _ => {
                        self.state = ExtractorState::Aborted;
                    }
                },
                ExtractorState::InValueUnicode => {
                    if ch.is_ascii_hexdigit() {
                        self.unicode_hex.push(ch);
                        if self.unicode_hex.len() == 4 {
                            if let Ok(code) = u16::from_str_radix(&self.unicode_hex, 16) {
                                if let Some(hi) = self.pending_high_surrogate.take() {
                                    if (0xDC00..=0xDFFF).contains(&code) {
                                        let combined = 0x10000
                                            + (((hi as u32 - 0xD800) << 10)
                                                | (code as u32 - 0xDC00));
                                        if let Some(c) = char::from_u32(combined) {
                                            out.push(c);
                                        }
                                    } else {
                                        out.push('\u{FFFD}');
                                        if (0xD800..=0xDBFF).contains(&code) {
                                            self.pending_high_surrogate = Some(code);
                                        } else if let Some(c) = char::from_u32(code as u32) {
                                            out.push(c);
                                        }
                                    }
                                } else if (0xD800..=0xDBFF).contains(&code) {
                                    self.pending_high_surrogate = Some(code);
                                } else if let Some(c) = char::from_u32(code as u32) {
                                    out.push(c);
                                } else {
                                    out.push('\u{FFFD}');
                                }
                            }
                            self.state = ExtractorState::InValue;
                        }
                    } else {
                        self.state = ExtractorState::Aborted;
                    }
                }
                ExtractorState::Done | ExtractorState::Aborted => break,
            }
        }
        self.emitted.push_str(&out);
        out
    }

    fn flush_dangling_surrogate(&mut self, out: &mut String) {
        if self.pending_high_surrogate.take().is_some() {
            out.push('\u{FFFD}');
        }
    }

    fn emitted_str(&self) -> &str {
        &self.emitted
    }
}

struct ActiveTranslatedItem {
    target: TranslatedToolTarget,
    orig_item_id: String,
    mapped_item_id: String,
    call_id: String,
    has_real_output_index: bool,
    raw_args_buf: String,
    extractor: CustomInputStreamExtractor,
    final_input: Option<String>,
}

/// 出站 SSE 事件反向适配器：将上游 Kilo 的 `function_call` 流透明还原为 Codex CLI / Desktop
/// 原始工具调用协议（`custom_tool_call` / 带 `namespace` 的 `function_call` / `local_shell_call`）。
#[derive(Default)]
pub struct CodexStreamAdapter {
    bridge: CodexToolBridge,
    by_output_index: HashMap<u64, ActiveTranslatedItem>,
    by_item_id: HashMap<String, u64>,
    next_synthetic_index: u64,
}

impl CodexStreamAdapter {
    pub fn new(bridge: CodexToolBridge) -> Self {
        Self {
            bridge,
            by_output_index: HashMap::new(),
            by_item_id: HashMap::new(),
            next_synthetic_index: SYNTHETIC_OUTPUT_INDEX_BASE,
        }
    }

    /// 适配单条已解析的 SSE 事件，返回 0、1 或多条下游 SSE 事件。
    pub fn adapt_event(&mut self, ev: ParsedSseEvent) -> Vec<ParsedSseEvent> {
        if self.bridge.is_empty() {
            return vec![ev];
        }
        match ev.event_type.as_str() {
            "response.output_item.added" => self.adapt_output_item_added(ev),
            "response.function_call_arguments.delta" => self.adapt_fn_args_delta(ev),
            "response.function_call_arguments.done" => self.adapt_fn_args_done(ev),
            "response.output_item.done" => self.adapt_output_item_done(ev),
            "response.completed" | "response.incomplete" => vec![self.adapt_terminal_response(ev)],
            _ => vec![ev],
        }
    }

    fn alloc_synthetic_slot(&mut self) -> u64 {
        if self.next_synthetic_index < SYNTHETIC_OUTPUT_INDEX_BASE {
            self.next_synthetic_index = SYNTHETIC_OUTPUT_INDEX_BASE;
        }
        let slot = self.next_synthetic_index;
        self.next_synthetic_index = self.next_synthetic_index.saturating_add(1);
        slot
    }

    fn adapt_output_item_added(&mut self, ev: ParsedSseEvent) -> Vec<ParsedSseEvent> {
        let Some(item) = ev.value.get("item").and_then(Value::as_object) else {
            return vec![ev];
        };
        if item.get("type").and_then(Value::as_str) != Some("function_call") {
            return vec![ev];
        }
        let Some(wire_name) = item.get("name").and_then(Value::as_str) else {
            return vec![ev];
        };
        let Some(target) = self.bridge.lookup_wire(wire_name).cloned() else {
            return vec![ev];
        };
        let real_output_index = ev.value.get("output_index").and_then(Value::as_u64);
        let slot_index = real_output_index.unwrap_or_else(|| self.alloc_synthetic_slot());
        let orig_item_id = item
            .get("id")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        let call_id = item
            .get("call_id")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        let mapped_item_id = match &target {
            TranslatedToolTarget::Custom { .. } => map_custom_item_id(&orig_item_id),
            TranslatedToolTarget::NamespacedFunction { .. } => orig_item_id.clone(),
            TranslatedToolTarget::LocalShell => map_local_shell_item_id(&orig_item_id),
        };

        if !orig_item_id.is_empty() {
            self.by_item_id.insert(orig_item_id.clone(), slot_index);
        }
        self.by_output_index.insert(
            slot_index,
            ActiveTranslatedItem {
                target: target.clone(),
                orig_item_id,
                mapped_item_id: mapped_item_id.clone(),
                call_id: call_id.clone(),
                has_real_output_index: real_output_index.is_some(),
                raw_args_buf: String::new(),
                extractor: CustomInputStreamExtractor::default(),
                final_input: None,
            },
        );

        match target {
            TranslatedToolTarget::Custom {
                orig_name,
                orig_namespace,
            } => {
                let rewritten_item = build_custom_tool_call_json(
                    &mapped_item_id,
                    item.get("status").and_then(Value::as_str).unwrap_or("in_progress"),
                    &call_id,
                    &orig_name,
                    orig_namespace.as_deref(),
                    "",
                );
                vec![rebuild_envelope_with_item(&ev, rewritten_item)]
            }
            TranslatedToolTarget::NamespacedFunction {
                orig_name,
                orig_namespace,
            } => {
                let rewritten_item =
                    rewrite_namespaced_fn_item(item, &orig_name, &orig_namespace);
                vec![rebuild_envelope_with_item(&ev, rewritten_item)]
            }
            TranslatedToolTarget::LocalShell => {
                // local_shell_call 依赖完整 action.command，推迟到 output_item.done 一次性发出 added + done
                Vec::new()
            }
        }
    }

    fn resolve_active_mut(&mut self, val: &Value) -> Option<(u64, &mut ActiveTranslatedItem)> {
        let item_id = val
            .get("item_id")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty());
        let idx = if let Some(out_idx) = val.get("output_index").and_then(Value::as_u64) {
            let matches_item = self.by_output_index.get(&out_idx).is_some_and(|a| {
                item_id.is_none_or(|id| a.orig_item_id.is_empty() || a.orig_item_id == id)
            });
            if matches_item {
                out_idx
            } else if let Some(id) = item_id {
                *self.by_item_id.get(id)?
            } else {
                out_idx
            }
        } else {
            let id = item_id?;
            *self.by_item_id.get(id)?
        };
        self.by_output_index.get_mut(&idx).map(|item| (idx, item))
    }

    fn resolve_active_for_done<'a>(
        &'a self,
        val: &Value,
        orig_item_id: &str,
    ) -> Option<&'a ActiveTranslatedItem> {
        if let Some(out_idx) = val.get("output_index").and_then(Value::as_u64) {
            if let Some(candidate) = self.by_output_index.get(&out_idx) {
                if orig_item_id.is_empty()
                    || candidate.orig_item_id.is_empty()
                    || candidate.orig_item_id == orig_item_id
                {
                    return Some(candidate);
                }
            }
        }
        if !orig_item_id.is_empty() {
            return self
                .by_item_id
                .get(orig_item_id)
                .and_then(|slot| self.by_output_index.get(slot));
        }
        None
    }

    fn adapt_fn_args_delta(&mut self, ev: ParsedSseEvent) -> Vec<ParsedSseEvent> {
        let Some((output_index, active)) = self.resolve_active_mut(&ev.value) else {
            return vec![ev];
        };
        let delta = ev
            .value
            .get("delta")
            .and_then(Value::as_str)
            .unwrap_or("");
        match &active.target {
            TranslatedToolTarget::Custom { .. } => {
                active.raw_args_buf.push_str(delta);
                let decoded_delta = active.extractor.push(delta);
                if decoded_delta.is_empty() {
                    return Vec::new();
                }
                let mut payload = Map::new();
                payload.insert(
                    "type".to_owned(),
                    Value::String("response.custom_tool_call_input.delta".to_owned()),
                );
                if let Some(seq) = ev.value.get("sequence_number") {
                    payload.insert("sequence_number".to_owned(), seq.clone());
                }
                if !active.mapped_item_id.is_empty() {
                    payload.insert(
                        "item_id".to_owned(),
                        Value::String(active.mapped_item_id.clone()),
                    );
                }
                if let Some(ev_idx) = ev.value.get("output_index") {
                    payload.insert("output_index".to_owned(), ev_idx.clone());
                } else if active.has_real_output_index {
                    payload.insert("output_index".to_owned(), Value::from(output_index));
                }
                payload.insert("delta".to_owned(), Value::String(decoded_delta));
                vec![make_sse_event(
                    "response.custom_tool_call_input.delta",
                    Value::Object(payload),
                )]
            }
            TranslatedToolTarget::NamespacedFunction { .. } => vec![ev],
            TranslatedToolTarget::LocalShell => {
                active.raw_args_buf.push_str(delta);
                Vec::new()
            }
        }
    }

    fn adapt_fn_args_done(&mut self, ev: ParsedSseEvent) -> Vec<ParsedSseEvent> {
        let Some((output_index, active)) = self.resolve_active_mut(&ev.value) else {
            // 上游跳过 `output_item.added` 直接发 `function_call_arguments.done` 时的兜底还原，防止扁平线缆名外泄
            let Some(ev_name) = ev.value.get("name").and_then(Value::as_str) else {
                return vec![ev];
            };
            let Some(target) = self.bridge.lookup_wire(ev_name).cloned() else {
                return vec![ev];
            };
            return match target {
                TranslatedToolTarget::NamespacedFunction {
                    orig_name,
                    orig_namespace,
                } => vec![rewrite_args_done_namespaced(&ev, &orig_name, &orig_namespace)],
                TranslatedToolTarget::Custom { .. } => {
                    let raw_args = ev
                        .value
                        .get("arguments")
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    let input_str = extract_custom_tool_input(raw_args);
                    let mapped_item_id = ev
                        .value
                        .get("item_id")
                        .and_then(Value::as_str)
                        .map(map_custom_item_id)
                        .unwrap_or_default();
                    let mut done_map = Map::new();
                    done_map.insert(
                        "type".to_owned(),
                        Value::String("response.custom_tool_call_input.done".to_owned()),
                    );
                    if let Some(seq) = ev.value.get("sequence_number") {
                        done_map.insert("sequence_number".to_owned(), seq.clone());
                    }
                    if !mapped_item_id.is_empty() {
                        done_map.insert("item_id".to_owned(), Value::String(mapped_item_id));
                    }
                    if let Some(ev_idx) = ev.value.get("output_index") {
                        done_map.insert("output_index".to_owned(), ev_idx.clone());
                    }
                    done_map.insert("input".to_owned(), Value::String(input_str));
                    vec![make_sse_event(
                        "response.custom_tool_call_input.done",
                        Value::Object(done_map),
                    )]
                }
                TranslatedToolTarget::LocalShell => Vec::new(),
            };
        };
        let emit_output_index = ev
            .value
            .get("output_index")
            .cloned()
            .or_else(|| active.has_real_output_index.then(|| Value::from(output_index)));
        let raw_args = ev
            .value
            .get("arguments")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .unwrap_or(&active.raw_args_buf)
            .to_owned();
        match &active.target {
            TranslatedToolTarget::Custom { .. } => {
                let input_str = extract_custom_tool_input(&raw_args);
                let mut out = Vec::new();
                let emitted = active.extractor.emitted_str();
                if emitted.is_empty() && !input_str.is_empty() {
                    let mut d = Map::new();
                    d.insert(
                        "type".to_owned(),
                        Value::String("response.custom_tool_call_input.delta".to_owned()),
                    );
                    if !active.mapped_item_id.is_empty() {
                        d.insert(
                            "item_id".to_owned(),
                            Value::String(active.mapped_item_id.clone()),
                        );
                    }
                    if let Some(idx_val) = &emit_output_index {
                        d.insert("output_index".to_owned(), idx_val.clone());
                    }
                    d.insert("delta".to_owned(), Value::String(input_str.clone()));
                    out.push(make_sse_event(
                        "response.custom_tool_call_input.delta",
                        Value::Object(d),
                    ));
                } else if let Some(tail) = input_str.strip_prefix(emitted) {
                    if !tail.is_empty() {
                        let mut d = Map::new();
                        d.insert(
                            "type".to_owned(),
                            Value::String("response.custom_tool_call_input.delta".to_owned()),
                        );
                        if !active.mapped_item_id.is_empty() {
                            d.insert(
                                "item_id".to_owned(),
                                Value::String(active.mapped_item_id.clone()),
                            );
                        }
                        if let Some(idx_val) = &emit_output_index {
                            d.insert("output_index".to_owned(), idx_val.clone());
                        }
                        d.insert("delta".to_owned(), Value::String(tail.to_owned()));
                        out.push(make_sse_event(
                            "response.custom_tool_call_input.delta",
                            Value::Object(d),
                        ));
                    }
                }
                active.final_input = Some(input_str.clone());
                let mut done_map = Map::new();
                done_map.insert(
                    "type".to_owned(),
                    Value::String("response.custom_tool_call_input.done".to_owned()),
                );
                if let Some(seq) = ev.value.get("sequence_number") {
                    done_map.insert("sequence_number".to_owned(), seq.clone());
                }
                if !active.mapped_item_id.is_empty() {
                    done_map.insert(
                        "item_id".to_owned(),
                        Value::String(active.mapped_item_id.clone()),
                    );
                }
                if let Some(idx_val) = emit_output_index {
                    done_map.insert("output_index".to_owned(), idx_val);
                }
                done_map.insert("input".to_owned(), Value::String(input_str));
                out.push(make_sse_event(
                    "response.custom_tool_call_input.done",
                    Value::Object(done_map),
                ));
                out
            }
            TranslatedToolTarget::NamespacedFunction {
                orig_name,
                orig_namespace,
            } => {
                if ev.value.get("name").is_some() {
                    vec![rewrite_args_done_namespaced(&ev, orig_name, orig_namespace)]
                } else {
                    vec![ev]
                }
            }
            TranslatedToolTarget::LocalShell => {
                active.raw_args_buf = raw_args;
                Vec::new()
            }
        }
    }

    fn adapt_output_item_done(&mut self, ev: ParsedSseEvent) -> Vec<ParsedSseEvent> {
        let Some(item) = ev.value.get("item").and_then(Value::as_object) else {
            return vec![ev];
        };
        if item.get("type").and_then(Value::as_str) != Some("function_call") {
            return vec![ev];
        }
        let Some(wire_name) = item.get("name").and_then(Value::as_str) else {
            return vec![ev];
        };
        let Some(target) = self.bridge.lookup_wire(wire_name).cloned() else {
            return vec![ev];
        };
        let orig_item_id = item.get("id").and_then(Value::as_str).unwrap_or("");
        let active = self.resolve_active_for_done(&ev.value, orig_item_id);
        let call_id = item
            .get("call_id")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .or_else(|| active.map(|a| a.call_id.as_str()))
            .unwrap_or("");
        let item_args = item
            .get("arguments")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty());
        let raw_args = item_args
            .or_else(|| active.map(|a| a.raw_args_buf.as_str()))
            .unwrap_or("");

        match target {
            TranslatedToolTarget::Custom {
                orig_name,
                orig_namespace,
            } => {
                let mapped_id = if !orig_item_id.is_empty() {
                    map_custom_item_id(orig_item_id)
                } else {
                    active.map(|a| a.mapped_item_id.clone()).unwrap_or_default()
                };
                // 优先采用权威 `output_item.done.item.arguments`，确保与 `response.completed` 严格一致
                let input_str = if let Some(args) = item_args {
                    extract_custom_tool_input(args)
                } else if let Some(cached) = active.and_then(|a| a.final_input.clone()) {
                    cached
                } else {
                    extract_custom_tool_input(raw_args)
                };
                let status = item
                    .get("status")
                    .and_then(Value::as_str)
                    .unwrap_or("completed");
                let rewritten_item = build_custom_tool_call_json(
                    &mapped_id,
                    status,
                    call_id,
                    &orig_name,
                    orig_namespace.as_deref(),
                    &input_str,
                );
                vec![rebuild_envelope_with_item(&ev, rewritten_item)]
            }
            TranslatedToolTarget::NamespacedFunction {
                orig_name,
                orig_namespace,
            } => {
                let rewritten_item =
                    rewrite_namespaced_fn_item(item, &orig_name, &orig_namespace);
                vec![rebuild_envelope_with_item(&ev, rewritten_item)]
            }
            TranslatedToolTarget::LocalShell => {
                let mapped_id = if !orig_item_id.is_empty() {
                    map_local_shell_item_id(orig_item_id)
                } else {
                    active.map(|a| a.mapped_item_id.clone()).unwrap_or_default()
                };
                let status = item
                    .get("status")
                    .and_then(Value::as_str)
                    .unwrap_or("completed");
                let lsh_added_item =
                    build_local_shell_call_json(&mapped_id, call_id, "in_progress", raw_args);
                let lsh_done_item =
                    build_local_shell_call_json(&mapped_id, call_id, status, raw_args);
                let added_ev = rebuild_envelope_with_type_and_item(
                    &ev,
                    "response.output_item.added",
                    lsh_added_item,
                );
                let done_ev = rebuild_envelope_with_item(&ev, lsh_done_item);
                vec![added_ev, done_ev]
            }
        }
    }

    fn adapt_terminal_response(&self, ev: ParsedSseEvent) -> ParsedSseEvent {
        let Some(orig_root) = ev.value.as_object() else {
            return ev;
        };
        let Some(resp_obj) = orig_root.get("response").and_then(Value::as_object) else {
            return ev;
        };
        let Some(output_arr) = resp_obj.get("output").and_then(Value::as_array) else {
            return ev;
        };

        let mut changed = false;
        let mut new_output = Vec::with_capacity(output_arr.len());
        for item_val in output_arr {
            if let Some(rewritten) = self.rewrite_completed_output_item(item_val) {
                changed = true;
                new_output.push(rewritten);
            } else {
                new_output.push(item_val.clone());
            }
        }
        if !changed {
            return ev;
        }

        let mut new_resp = Map::with_capacity(resp_obj.len());
        for (k, v) in resp_obj {
            if k == "output" {
                new_resp.insert(k.clone(), Value::Array(new_output.clone()));
            } else {
                new_resp.insert(k.clone(), v.clone());
            }
        }
        let mut new_root = Map::with_capacity(orig_root.len());
        for (k, v) in orig_root {
            if k == "response" {
                new_root.insert(k.clone(), Value::Object(new_resp.clone()));
            } else {
                new_root.insert(k.clone(), v.clone());
            }
        }
        make_sse_event(&ev.event_type, Value::Object(new_root))
    }

    fn rewrite_completed_output_item(&self, item_val: &Value) -> Option<Value> {
        let item = item_val.as_object()?;
        if item.get("type").and_then(Value::as_str) != Some("function_call") {
            return None;
        }
        let wire_name = item.get("name").and_then(Value::as_str)?;
        let target = self.bridge.lookup_wire(wire_name)?;
        let orig_id = item.get("id").and_then(Value::as_str).unwrap_or("");
        let call_id = item.get("call_id").and_then(Value::as_str).unwrap_or("");
        let status = item
            .get("status")
            .and_then(Value::as_str)
            .unwrap_or("completed");
        let raw_args = item.get("arguments").and_then(Value::as_str).unwrap_or("");

        match target {
            TranslatedToolTarget::Custom {
                orig_name,
                orig_namespace,
            } => {
                let mapped_id = map_custom_item_id(orig_id);
                let input_str = extract_custom_tool_input(raw_args);
                Some(build_custom_tool_call_json(
                    &mapped_id,
                    status,
                    call_id,
                    orig_name,
                    orig_namespace.as_deref(),
                    &input_str,
                ))
            }
            TranslatedToolTarget::NamespacedFunction {
                orig_name,
                orig_namespace,
            } => Some(rewrite_namespaced_fn_item(item, orig_name, orig_namespace)),
            TranslatedToolTarget::LocalShell => {
                let mapped_id = map_local_shell_item_id(orig_id);
                Some(build_local_shell_call_json(&mapped_id, call_id, status, raw_args))
            }
        }
    }
}

fn build_custom_tool_call_json(
    id: &str,
    status: &str,
    call_id: &str,
    name: &str,
    namespace: Option<&str>,
    input: &str,
) -> Value {
    let mut map = Map::new();
    if !id.is_empty() {
        map.insert("id".to_owned(), Value::String(id.to_owned()));
    }
    map.insert(
        "type".to_owned(),
        Value::String("custom_tool_call".to_owned()),
    );
    map.insert("status".to_owned(), Value::String(status.to_owned()));
    map.insert("call_id".to_owned(), Value::String(call_id.to_owned()));
    map.insert("name".to_owned(), Value::String(name.to_owned()));
    if let Some(ns) = namespace {
        map.insert("namespace".to_owned(), Value::String(ns.to_owned()));
    }
    map.insert("input".to_owned(), Value::String(input.to_owned()));
    Value::Object(map)
}

fn rewrite_namespaced_fn_item(
    orig: &Map<String, Value>,
    orig_name: &str,
    orig_namespace: &str,
) -> Value {
    let mut map = Map::with_capacity(orig.len() + 1);
    let mut inserted_ns = false;
    for (k, v) in orig {
        if k == "name" {
            map.insert("name".to_owned(), Value::String(orig_name.to_owned()));
            map.insert(
                "namespace".to_owned(),
                Value::String(orig_namespace.to_owned()),
            );
            inserted_ns = true;
        } else if k == "namespace" {
            if !inserted_ns {
                map.insert(
                    "namespace".to_owned(),
                    Value::String(orig_namespace.to_owned()),
                );
                inserted_ns = true;
            }
        } else {
            map.insert(k.clone(), v.clone());
        }
    }
    if !inserted_ns {
        map.insert(
            "namespace".to_owned(),
            Value::String(orig_namespace.to_owned()),
        );
    }
    Value::Object(map)
}

fn build_local_shell_call_json(id: &str, call_id: &str, status: &str, raw_args: &str) -> Value {
    let parsed = serde_json::from_str::<Value>(raw_args).ok();
    let obj = parsed.as_ref().and_then(Value::as_object);
    let command: Vec<Value> = obj
        .and_then(|m| m.get("command"))
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(|s| Value::String(s.to_owned()))
                .collect()
        })
        .filter(|v: &Vec<Value>| !v.is_empty())
        .unwrap_or_else(|| {
            if let Some(cmd_str) = obj.and_then(|m| m.get("command")).and_then(Value::as_str) {
                vec![
                    Value::String("sh".to_owned()),
                    Value::String("-lc".to_owned()),
                    Value::String(cmd_str.to_owned()),
                ]
            } else {
                vec![Value::String("true".to_owned())]
            }
        });
    let mut action = Map::new();
    action.insert("type".to_owned(), Value::String("exec".to_owned()));
    action.insert("command".to_owned(), Value::Array(command));
    if let Some(wd) = obj.and_then(|m| m.get("working_directory")).and_then(Value::as_str) {
        action.insert("working_directory".to_owned(), Value::String(wd.to_owned()));
    }
    if let Some(t) = obj.and_then(|m| m.get("timeout_ms")).and_then(Value::as_u64) {
        action.insert("timeout_ms".to_owned(), Value::from(t));
    }

    let mut map = Map::new();
    if !id.is_empty() {
        map.insert("id".to_owned(), Value::String(id.to_owned()));
    }
    map.insert(
        "type".to_owned(),
        Value::String("local_shell_call".to_owned()),
    );
    map.insert("call_id".to_owned(), Value::String(call_id.to_owned()));
    map.insert("status".to_owned(), Value::String(status.to_owned()));
    map.insert("action".to_owned(), Value::Object(action));
    Value::Object(map)
}

fn rebuild_envelope_with_item(ev: &ParsedSseEvent, new_item: Value) -> ParsedSseEvent {
    rebuild_envelope_with_type_and_item(ev, &ev.event_type, new_item)
}

fn rebuild_envelope_with_type_and_item(
    ev: &ParsedSseEvent,
    event_type: &str,
    new_item: Value,
) -> ParsedSseEvent {
    let mut map = Map::new();
    if let Some(orig) = ev.value.as_object() {
        for (k, v) in orig {
            if k == "type" {
                map.insert(k.clone(), Value::String(event_type.to_owned()));
            } else if k == "item" {
                map.insert(k.clone(), new_item.clone());
            } else {
                map.insert(k.clone(), v.clone());
            }
        }
    } else {
        map.insert("type".to_owned(), Value::String(event_type.to_owned()));
        map.insert("item".to_owned(), new_item);
    }
    make_sse_event(event_type, Value::Object(map))
}

fn rewrite_args_done_namespaced(
    ev: &ParsedSseEvent,
    orig_name: &str,
    orig_namespace: &str,
) -> ParsedSseEvent {
    let mut map = Map::new();
    let mut inserted_ns = false;
    if let Some(orig_map) = ev.value.as_object() {
        for (k, v) in orig_map {
            if k == "name" {
                map.insert("name".to_owned(), Value::String(orig_name.to_owned()));
                map.insert(
                    "namespace".to_owned(),
                    Value::String(orig_namespace.to_owned()),
                );
                inserted_ns = true;
            } else if k == "namespace" {
                if !inserted_ns {
                    map.insert(
                        "namespace".to_owned(),
                        Value::String(orig_namespace.to_owned()),
                    );
                    inserted_ns = true;
                }
            } else {
                map.insert(k.clone(), v.clone());
            }
        }
    }
    if !inserted_ns {
        map.insert(
            "namespace".to_owned(),
            Value::String(orig_namespace.to_owned()),
        );
    }
    make_sse_event(&ev.event_type, Value::Object(map))
}

fn make_sse_event(event_type: &str, value: Value) -> ParsedSseEvent {
    let json = serde_json::to_string(&value).unwrap_or_else(|_| "{}".to_owned());
    ParsedSseEvent {
        event_type: event_type.to_owned(),
        json,
        value,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn mk_ev(event_type: &str, value: Value) -> ParsedSseEvent {
        ParsedSseEvent {
            event_type: event_type.to_owned(),
            json: serde_json::to_string(&value).unwrap(),
            value,
        }
    }

    #[test]
    fn custom_tool_sse_roundtrip_streams_decoded_deltas_and_rewrites_completed() {
        let mut bridge = CodexToolBridge::default();
        let wire = bridge.register_custom(None, "apply_patch");
        assert_eq!(wire, "apply_patch");

        let mut adapter = CodexStreamAdapter::new(bridge);

        // 1. added
        let added = adapter.adapt_event(mk_ev(
            "response.output_item.added",
            json!({
                "type": "response.output_item.added",
                "output_index": 0,
                "item": {
                    "id": "fc_01",
                    "type": "function_call",
                    "status": "in_progress",
                    "call_id": "call_patch_1",
                    "name": "apply_patch",
                    "arguments": ""
                }
            }),
        ));
        assert_eq!(added.len(), 1);
        assert_eq!(added[0].value["item"]["type"], "custom_tool_call");
        assert_eq!(added[0].value["item"]["id"], "ctc_01");
        assert_eq!(added[0].value["item"]["name"], "apply_patch");
        assert_eq!(added[0].value["item"]["input"], "");
        assert!(added[0].value["item"].get("arguments").is_none());

        // 2. chunked deltas including split escape & UTF-16 surrogate pair (emoji 🚲 = \uD83D\uDEB2)
        let mut streamed_input = String::new();
        for chunk in [
            r#"{"inp"#,
            r#"ut":"*** Begin Patch\n"#,
            r#"line \"quoted\" \uD83D"#,
            r#"\uDEB2\n*** End Patch"}"#,
        ] {
            let evs = adapter.adapt_event(mk_ev(
                "response.function_call_arguments.delta",
                json!({
                    "type": "response.function_call_arguments.delta",
                    "item_id": "fc_01",
                    "output_index": 0,
                    "delta": chunk
                }),
            ));
            for e in evs {
                assert_eq!(e.event_type, "response.custom_tool_call_input.delta");
                assert_eq!(e.value["item_id"], "ctc_01");
                streamed_input.push_str(e.value["delta"].as_str().unwrap());
            }
        }
        assert_eq!(
            streamed_input,
            "*** Begin Patch\nline \"quoted\" 🚲\n*** End Patch"
        );

        // 3. arguments.done -> custom_tool_call_input.done
        let done_evs = adapter.adapt_event(mk_ev(
            "response.function_call_arguments.done",
            json!({
                "type": "response.function_call_arguments.done",
                "item_id": "fc_01",
                "output_index": 0,
                "arguments": r#"{"input":"*** Begin Patch\nline \"quoted\" \uD83D\uDEB2\n*** End Patch"}"#
            }),
        ));
        assert_eq!(done_evs.len(), 1);
        assert_eq!(done_evs[0].event_type, "response.custom_tool_call_input.done");
        assert_eq!(
            done_evs[0].value["input"],
            "*** Begin Patch\nline \"quoted\" 🚲\n*** End Patch"
        );

        // 4. output_item.done -> custom_tool_call
        let item_done = adapter.adapt_event(mk_ev(
            "response.output_item.done",
            json!({
                "type": "response.output_item.done",
                "output_index": 0,
                "item": {
                    "id": "fc_01",
                    "type": "function_call",
                    "status": "completed",
                    "call_id": "call_patch_1",
                    "name": "apply_patch",
                    "arguments": r#"{"input":"*** Begin Patch\nline \"quoted\" \uD83D\uDEB2\n*** End Patch"}"#
                }
            }),
        ));
        assert_eq!(item_done.len(), 1);
        assert_eq!(item_done[0].value["item"]["type"], "custom_tool_call");
        assert_eq!(item_done[0].value["item"]["id"], "ctc_01");
        assert_eq!(
            item_done[0].value["item"]["input"],
            "*** Begin Patch\nline \"quoted\" 🚲\n*** End Patch"
        );

        // 5. response.completed -> rewrites response.output[]
        let completed = adapter.adapt_event(mk_ev(
            "response.completed",
            json!({
                "type": "response.completed",
                "response": {
                    "id": "resp_1",
                    "status": "completed",
                    "output": [
                        {
                            "id": "fc_01",
                            "type": "function_call",
                            "status": "completed",
                            "call_id": "call_patch_1",
                            "name": "apply_patch",
                            "arguments": r#"{"input":"*** Begin Patch\nline \"quoted\" \uD83D\uDEB2\n*** End Patch"}"#
                        }
                    ]
                }
            }),
        ));
        assert_eq!(completed.len(), 1);
        let out_item = &completed[0].value["response"]["output"][0];
        assert_eq!(out_item["type"], "custom_tool_call");
        assert_eq!(out_item["id"], "ctc_01");
        assert_eq!(
            out_item["input"],
            "*** Begin Patch\nline \"quoted\" 🚲\n*** End Patch"
        );
        assert!(out_item.get("arguments").is_none());
    }

    #[test]
    fn namespaced_function_and_local_shell_restore_original_shapes() {
        let mut bridge = CodexToolBridge::default();
        let mcp_wire = bridge.register_namespaced_function("mcp_github", "list_issues");
        assert_eq!(mcp_wire, "mcp_github__list_issues");
        let shell_wire = bridge.register_local_shell();
        assert_eq!(shell_wire, DEFAULT_LOCAL_SHELL_WIRE_NAME);
        assert!(!shell_wire.to_ascii_lowercase().contains("codex"));

        let mut adapter = CodexStreamAdapter::new(bridge);

        // Namespaced function restores namespace & short name
        let ns_done = adapter.adapt_event(mk_ev(
            "response.output_item.done",
            json!({
                "type": "response.output_item.done",
                "output_index": 0,
                "item": {
                    "id": "fc_ns",
                    "type": "function_call",
                    "status": "completed",
                    "call_id": "call_ns_1",
                    "name": "mcp_github__list_issues",
                    "arguments": "{\"state\":\"open\"}"
                }
            }),
        ));
        assert_eq!(ns_done[0].value["item"]["type"], "function_call");
        assert_eq!(ns_done[0].value["item"]["name"], "list_issues");
        assert_eq!(ns_done[0].value["item"]["namespace"], "mcp_github");

        // Local shell emits added (in_progress) + done (completed) with action.type=exec
        let lsh_added = adapter.adapt_event(mk_ev(
            "response.output_item.added",
            json!({
                "type": "response.output_item.added",
                "output_index": 1,
                "item": {
                    "id": "fc_sh",
                    "type": "function_call",
                    "status": "in_progress",
                    "call_id": "call_sh_1",
                    "name": DEFAULT_LOCAL_SHELL_WIRE_NAME,
                    "arguments": ""
                }
            }),
        ));
        assert!(lsh_added.is_empty());

        let lsh_done = adapter.adapt_event(mk_ev(
            "response.output_item.done",
            json!({
                "type": "response.output_item.done",
                "output_index": 1,
                "item": {
                    "id": "fc_sh",
                    "type": "function_call",
                    "status": "completed",
                    "call_id": "call_sh_1",
                    "name": DEFAULT_LOCAL_SHELL_WIRE_NAME,
                    "arguments": "{\"command\":[\"git\",\"status\"],\"working_directory\":\"/repo\"}"
                }
            }),
        ));
        assert_eq!(lsh_done.len(), 2);
        assert_eq!(lsh_done[0].event_type, "response.output_item.added");
        assert_eq!(lsh_done[0].value["item"]["status"], "in_progress");
        assert_eq!(lsh_done[1].event_type, "response.output_item.done");
        assert_eq!(lsh_done[1].value["item"]["status"], "completed");
        assert_eq!(lsh_done[1].value["item"]["type"], "local_shell_call");
        assert_eq!(lsh_done[1].value["item"]["action"]["type"], "exec");
        assert_eq!(
            lsh_done[1].value["item"]["action"]["command"],
            json!(["git", "status"])
        );
        assert_eq!(lsh_done[1].value["item"]["action"]["working_directory"], "/repo");
    }

    #[test]
    fn escaped_json_key_does_not_emit_wrong_delta_and_missing_output_index_does_not_corrupt_parallel_items() {
        let mut bridge = CodexToolBridge::default();
        bridge.register_custom(None, "apply_patch");
        bridge.register_namespaced_function("mcp_github", "list_issues");
        let mut adapter = CodexStreamAdapter::new(bridge);

        // 1. Escaped key {"i\nput":"WRONG","input":"RIGHT"} must NOT emit "WRONG" delta
        let _ = adapter.adapt_event(mk_ev(
            "response.output_item.added",
            json!({
                "type": "response.output_item.added",
                "item": {
                    "id": "fc_a",
                    "type": "function_call",
                    "status": "in_progress",
                    "call_id": "call_a",
                    "name": "apply_patch",
                    "arguments": ""
                }
            }),
        ));
        // Second parallel item ALSO omitting output_index must NOT clobber fc_a!
        let _ = adapter.adapt_event(mk_ev(
            "response.output_item.added",
            json!({
                "type": "response.output_item.added",
                "item": {
                    "id": "fc_b",
                    "type": "function_call",
                    "status": "in_progress",
                    "call_id": "call_b",
                    "name": "apply_patch",
                    "arguments": ""
                }
            }),
        ));

        let delta_a = adapter.adapt_event(mk_ev(
            "response.function_call_arguments.delta",
            json!({
                "type": "response.function_call_arguments.delta",
                "item_id": "fc_a",
                "delta": r#"{"i\nput":"WRONG","input":"RIGHT_A"}"#
            }),
        ));
        assert!(delta_a.is_empty(), "转义 key 绝不能流式错发 WRONG delta: {delta_a:?}");

        let done_a = adapter.adapt_event(mk_ev(
            "response.function_call_arguments.done",
            json!({
                "type": "response.function_call_arguments.done",
                "item_id": "fc_a",
                "arguments": r#"{"i\nput":"WRONG","input":"RIGHT_A"}"#
            }),
        ));
        assert_eq!(done_a.len(), 2);
        assert_eq!(done_a[0].event_type, "response.custom_tool_call_input.delta");
        assert_eq!(done_a[0].value["item_id"], "ctc_a");
        assert_eq!(done_a[0].value["delta"], "RIGHT_A");
        assert!(done_a[0].value.get("output_index").is_none());
        assert_eq!(done_a[1].event_type, "response.custom_tool_call_input.done");
        assert_eq!(done_a[1].value["input"], "RIGHT_A");

        // Item B output_item.done omits output_index -> must resolve to fc_b and NEVER receive fc_a's id/input!
        let item_done_b = adapter.adapt_event(mk_ev(
            "response.output_item.done",
            json!({
                "type": "response.output_item.done",
                "item": {
                    "id": "fc_b",
                    "type": "function_call",
                    "status": "completed",
                    "call_id": "call_b",
                    "name": "apply_patch",
                    "arguments": r#"{"input":"RIGHT_B"}"#
                }
            }),
        ));
        assert_eq!(item_done_b[0].value["item"]["id"], "ctc_b");
        assert_eq!(item_done_b[0].value["item"]["input"], "RIGHT_B");

        // Missing output_item.added on function_call_arguments.done still restores namespaced tool name
        let orphan_ns = adapter.adapt_event(mk_ev(
            "response.function_call_arguments.done",
            json!({
                "type": "response.function_call_arguments.done",
                "item_id": "fc_orphan",
                "name": "mcp_github__list_issues",
                "arguments": "{}"
            }),
        ));
        assert_eq!(orphan_ns[0].value["name"], "list_issues");
        assert_eq!(orphan_ns[0].value["namespace"], "mcp_github");
    }

    #[test]
    fn plain_function_pre_reservation_never_collides_with_custom_or_namespaced_tools() {
        let mut bridge = CodexToolBridge::default();
        bridge.reserve_plain_function("apply_patch");
        let custom_wire = bridge.register_custom(None, "apply_patch");
        assert_eq!(custom_wire, "apply_patch_2");
        assert!(bridge.lookup_wire("apply_patch").is_none());
        assert!(matches!(
            bridge.lookup_wire("apply_patch_2"),
            Some(TranslatedToolTarget::Custom { orig_name, orig_namespace: None }) if orig_name == "apply_patch"
        ));
        assert_eq!(
            bridge.resolve_declared_tool_choice("function", None, "apply_patch").unwrap(),
            "apply_patch"
        );
        assert_eq!(
            bridge.resolve_declared_tool_choice("custom", None, "apply_patch").unwrap(),
            "apply_patch_2"
        );
        assert!(bridge.resolve_declared_tool_choice("custom", None, "missing").is_err());
        assert!(bridge.resolve_declared_tool_choice("function", None, "missing").is_err());
    }

    #[test]
    fn long_namespaced_tool_stays_within_64_chars_deterministically() {
        let mut b1 = CodexToolBridge::default();
        let mut b2 = CodexToolBridge::default();
        let w1 = b1.register_namespaced_function(
            "very_long_mcp_namespace_server_identifier_123456",
            "extremely_long_tool_method_name_exceeding_limit_987654",
        );
        let w2 = b2.register_namespaced_function(
            "very_long_mcp_namespace_server_identifier_123456",
            "extremely_long_tool_method_name_exceeding_limit_987654",
        );
        assert_eq!(w1, w2);
        assert!(w1.len() <= 64);
    }
}
