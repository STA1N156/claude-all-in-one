//! 统一 `/v1/responses` 请求规整器与 fail-closed 白名单重建器（共享号池、A/B 双线零盲透传）。
//!
//! - **A 线（`ClientFlavor::CodexCli`）**：真 Codex CLI 客户端，执行严格白名单重建与脱敏（绝不原样透传
//!   未知请求头、顶层键或任何嵌套字段；强制 UUID 线协议标识、过滤 `x-codex-beta-features` 白名单、
//!   强制 `analytics_enabled`、校正 `sandbox`/`agent_name`/`turn_trigger`、强制 `store: false`、
//!   严格所有权校验剥离跨号/未验证 `previous_response_id` 与 `rs_*` 密文）。
//! - **B 线（`ClientFlavor::GenericResponses`）**：OpenCode / Cherry Studio / 通用 OpenAI SDK 等
//!   `/v1/responses` 客户端，合成完整 `codex-cli 0.177.3` 信封（`store: false`、`include` 含
//!   `reasoning.encrypted_content`、可配默认 `reasoning.effort` 下限、按 `models.json` 对齐
//!   `default_verbosity`、清洗第三方身份行并将顶层 `instructions` 下沉为首条 `role: "developer"` 消息、
//!   所有 `message` 补全 `"type": "message"`、UUID 线协议标识、`guardian_credits_requested: "true"`、
//!   完整 `0.177.3` 请求头与 `client_metadata`）。

use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde::Serialize;
use serde_json::value::RawValue;
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use thiserror::Error;
use uuid::Uuid;

use crate::identity::{CodexClientMode, CodexIdentity};
use crate::native_body::{normalize_native_body, NativeBodyFixes};
use crate::raw_json::{raw_array, RawObject};
use crate::rewrite::{
    expected_turn_trigger, is_valid_official_turn_trigger, is_valid_turn_trigger_for_originator,
};
use crate::vendor::headers::{
    normalize_beta_features, ALLOWED_INBOUND_CODEX_HEADERS, CLIENT_REQUEST_ID_HEADER,
    DEFAULT_BETA_FEATURES, DEFAULT_EXCLUDE, DEFAULT_EXCLUDE_STREAM_FIELDS, ORIGINATOR_HEADER,
    SESSION_ID_HEADER, THREAD_ID_HEADER, USER_AGENT_HEADER, VERSION_HEADER,
    X_CODEX_BETA_FEATURES_HEADER, X_CODEX_EXCLUDE_HEADER, X_CODEX_EXCLUDE_STREAM_FIELDS_HEADER,
    X_CODEX_GUARDIAN_HEADER, X_CODEX_INSTALLATION_ID_HEADER, X_CODEX_PARENT_THREAD_ID_HEADER,
    X_CODEX_ROUTING_HINT_HEADER, X_CODEX_TURN_METADATA_HEADER, X_CODEX_TURN_STATE_HEADER,
    X_CODEX_WINDOW_ID_HEADER, X_OPENAI_INTERNAL_CODEX_RESPONSES_LITE_HEADER,
    X_OPENAI_MEMGEN_REQUEST_HEADER, X_OPENAI_SUBAGENT_HEADER,
};
use crate::vendor::responses_metadata::{
    to_ascii_json_string, AGENT_NAME_KEY, ALLOWED_CLIENT_METADATA_KEYS,
    ALLOWED_COMPACTION_METADATA_KEYS, ALLOWED_TURN_METADATA_KEYS, ALLOWED_WORKSPACE_ENTRY_KEYS,
    ANALYTICS_ENABLED_KEY, ASSOCIATED_REMOTE_URLS_KEY, AUTO_REVIEW_ENABLED_KEY, COMPACTION_KEY,
    CONTEXT_WINDOW_ID_KEY, FORKED_FROM_ORDINAL_EXCLUSIVE_KEY, FORKED_FROM_THREAD_ID_KEY,
    GUARDIAN_CLASSIFIER_SOURCE_THREAD_ID_KEY, GUARDIAN_CREDITS_REQUESTED_KEY,
    GUARDIAN_RECORDED_ITEMS_KEY, HAS_CHANGES_KEY,
    HISTORY_INGEST_REQUESTED_KEY, HISTORY_INITIALIZATION_KEY, HTTP_ALLOWED_CLIENT_METADATA_KEYS,
    INSTALLATION_ID_KEY, LATEST_GIT_COMMIT_HASH_KEY, MODEL_KEY, NODE_REPL_AUTO_REVIEW_REQUIRED_KEY,
    NODE_REPL_DISABLED_KEY, PARENT_RESPONSE_ID_KEY, PARENT_THREAD_ID_KEY, PARENT_TURN_ID_KEY,
    REASONING_EFFORT_KEY, REQUEST_KIND_KEY, ROOT_TURN_ID_KEY, SANDBOX_KEY, SANDBOX_MODE_KEY,
    SESSION_ID_KEY, SUBAGENT_KIND_KEY, THREAD_ID_KEY, THREAD_SOURCE_KEY, TOOL_NAMESPACES_INFO_KEY,
    TURN_ID_KEY, TURN_STARTED_AT_UNIX_MS_KEY, TURN_TRIGGER_KEY, WINDOW_ID_KEY, WINDOW_NUMBER_KEY,
    WORKSPACES_KEY, WORKSPACE_KIND_KEY, WS_CLIENT_SESSION_KEY, WS_LITE_HEADER_KEY,
    WS_TRACEPARENT_KEY, WS_TRACESTATE_KEY, X_CODEX_PARENT_THREAD_ID_KEY, X_OPENAI_SUBAGENT_KEY,
};

/// Codex `0.178.0` Responses 合法顶层键白名单（与官方 `codex-api/src/common.rs:410-505` 对齐；
/// `instructions` 已在 A/B 线统一下沉为 `input` 首条 `developer` 消息，`truncation` / `max_output_tokens` 已删除）。
pub const CODEX_ALLOWED_TOP_LEVEL_KEYS: &[&str] = &[
    "type",
    "model",
    "stream",
    "service_tier",
    "previous_response_id",
    "input",
    "tools",
    "tool_choice",
    "parallel_tool_calls",
    "reasoning",
    "store",
    "stream_options",
    "include",
    "prompt_cache_key",
    "prompt_cache_options",
    "text",
    "generate",
    "client_metadata",
    "access_programs",
    "request_country",
];

/// Codex `0.177.4` / Desktop 允许的 `input[]` 条目类型白名单（含多轮工具、持久模式 `configuration_update`、多代理与压缩标记）。
const ALLOWED_INPUT_ITEM_TYPES: &[&str] = &[
    "message",
    "agent_message",
    "reasoning",
    "function_call",
    "function_call_output",
    "custom_tool_call",
    "custom_tool_call_output",
    "local_shell_call",
    "local_shell_call_output",
    "web_search_call",
    "image_generation_call",
    "tool_search_call",
    "tool_search_output",
    "additional_tools",
    "configuration_update",
    "compaction",
    "compaction_trigger",
    "context_compaction",
    "item_reference",
];

/// Codex `0.178.0` 允许的 `include` 项白名单（含 `core/src/client.rs:1414-1423` 的 `output.encrypted_content`）。
const ALLOWED_INCLUDE_TOKENS: &[&str] = &[
    "reasoning.encrypted_content",
    "output.encrypted_content",
    "message.input_image.image_url",
    "file_search_call.results",
    "web_search_call.action.sources",
];

/// Codex `0.177.4` 允许的 `reasoning.effort` 枚举（`gpt-6.3-astra` 持久模式与动态档位切换在顶层会发 `"disabled"`）。
const ALLOWED_REASONING_EFFORTS: &[&str] = &[
    "disabled",
    "none",
    "minimal",
    "low",
    "medium",
    "high",
    "xhigh",
    "max",
    "ultra",
    "persistent",
];

/// Codex `0.177.3` 允许的 `reasoning.summary` 枚举。
const ALLOWED_REASONING_SUMMARIES: &[&str] = &["auto", "concise", "detailed", "none"];

/// Codex `0.177.3` 允许的 `text.verbosity` 枚举。
const ALLOWED_TEXT_VERBOSITIES: &[&str] = &["low", "medium", "high"];

/// Codex `0.178.0` 出站线协议允许的 `service_tier` 枚举（`"default"` / `"auto"` 一律省略不发，
/// `"fast"` 归一化为 `"priority"`，对齐官方 `codex-rs/protocol/src/openai_models.rs:1214-1228`）。
pub(crate) const ALLOWED_WIRE_SERVICE_TIERS: &[&str] = &["priority", "flex"];

/// 对齐官方 `codex-rs/core/src/client.rs:1659-1675` 构造 `x-codex-routing-hint` 头值：
/// 携带有效线协议 `service_tier` 时输出 `model=<model>;tier=<tier>`，否则输出 `model=<model>`。
pub(crate) fn format_routing_hint(model: &str, service_tier: Option<&str>) -> String {
    match service_tier {
        Some(tier) if ALLOWED_WIRE_SERVICE_TIERS.contains(&tier) => {
            format!("model={model};tier={tier}")
        }
        _ => format!("model={model}"),
    }
}

fn is_safe_token(value: &str, max_len: usize, allow_dot: bool) -> bool {
    !value.is_empty()
        && value.len() <= max_len
        && value.bytes().all(|b| {
            b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-') || (allow_dot && b == b'.')
        })
}

/// 统一 `history_initialization` / analytics `initialization_mode` 归一化逻辑（`translator.rs` 与 `analytics/build.rs` 共用）。
pub(crate) fn normalize_initialization_mode(raw: Option<&str>) -> &'static str {
    match raw {
        Some("warm_resume" | "cold_resume" | "resumed") => "resumed",
        Some("warm_fork" | "cold_fork" | "forked") => "forked",
        _ => "new",
    }
}

/// 客户端形态分类。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ClientFlavor {
    /// 真 Codex CLI（`codex-tui` / `codex_exec` / `codex_cli_rs` 等）。走 A 线严格白名单校验与重建。
    CodexCli,
    /// 真 Codex Desktop（`codex_desktop` / `Codex Desktop`）。走 A 线严格白名单校验与重建，并在 macOS/Windows 账号上保持 Desktop 模式。
    CodexDesktop,
    /// 通用 OpenAI `/v1/responses` 客户端（OpenCode / Cherry Studio / SDK 等）。走 B 线完整信封合成。
    GenericResponses,
}

impl ClientFlavor {
    /// 是否为原生 Codex 客户端（CLI 或 Desktop，均走 A 线白名单规整）。
    pub fn is_native_codex(self) -> bool {
        matches!(self, Self::CodexCli | Self::CodexDesktop)
    }

    /// 是否为 Codex Desktop 客户端。
    pub fn is_desktop(self) -> bool {
        matches!(self, Self::CodexDesktop)
    }
}

/// Codex Desktop 请求携带的客户端 OS 软亲和提示（供调度器软偏好路由使用，绝不硬排除可用号）。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DesktopOsHint {
    Windows,
    MacOs,
    Any,
}

/// 翻译器热配选项。
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TranslateOptions {
    /// 客户端未指定（或低于下限）时的默认 `reasoning.effort` 下限（默认 `"medium"`）。
    /// 客户端请求更高档（如 `high` / `xhigh` / `max` / `ultra` / `persistent`）时绝不降级。
    pub default_reasoning_effort: String,
    /// `x-codex-turn-metadata` 中是否声明 `analytics_enabled: true`（默认 `false`）。
    pub analytics_enabled: bool,
    /// 是否允许客户端通过 `service_tier: "priority"` / `"fast"` 使用 Fast 加速档（默认 `false`）。
    pub allow_fast_tier: bool,
}

impl Default for TranslateOptions {
    fn default() -> Self {
        Self {
            default_reasoning_effort: "medium".to_owned(),
            analytics_enabled: false,
            allow_fast_tier: false,
        }
    }
}

/// 按 `(client_session_key, raw_client_thread_id)` 隔离派生的会话标识集合（全部线协议 ID 恒为标准 UUID）。
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DerivedSessionIds {
    pub session_id: String,
    pub thread_id: String,
    pub prompt_cache_key: String,
    pub window_id: String,
    pub context_window_id: String,
    /// `resolve()` 派发的单调代际令牌，须原样回传给 [`SessionAccountTracker::commit_account_generation`]。
    pub generation: u64,
    /// 该会话上次落在另一个账号、**本轮发生未提交跨号切换**时为 `true`（触发全量剥离旧账号 `previous_response_id` 与 `rs_*` 密文）。
    pub switched_account: bool,
    /// 线协议标识覆写开关：当原始 `client_thread_id` 不是合法 UUID（如 `ses_...` / `team/a`）或会话已跨号换绑时为 `true`。
    pub remapped: bool,
    /// 该会话是否经历过真实跨号切换（`account_switches > 0`），与纯线协议 ID 脱敏（`remapped`）解耦。
    pub account_switched: bool,
    /// 该会话尚无任何已提交账号（首次访问、进程重启或 tracker 回收后的冷续传）。
    pub cold_session: bool,
    /// 该会话首次创建时的锚定时间戳（Unix 毫秒），用于 B 线 Lite 跨轮稳定生成 `create_time` 与 UUIDv7。
    pub session_created_at_ms: u64,
    /// 当前逻辑轮次的起始时间戳（Unix 毫秒），工具调用续轮期间保持不变（对齐官方 `0.178.0`）。
    pub active_turn_started_at_ms: Option<u64>,
    /// 该 `thread_id` 在当前账号上锁定的客户端模式（同 `thread_id` 内保持一致，不中途翻转 CLI/Desktop）。
    pub client_mode: Option<CodexClientMode>,
}

impl DerivedSessionIds {
    /// 本轮是否需要将客户端传入的 session/thread/cache/window ID 覆写为派生线协议 UUID。
    pub fn should_remap_ids(&self) -> bool {
        self.switched_account || self.remapped
    }
}

/// 跨号所有权记录最大条目数（防内存无限增长）。
const MAX_OWNERSHIP_ENTRIES: usize = 16_384;
/// 单个会话最多保留的并发未提交代际数。
const MAX_PENDING_ATTEMPTS: usize = 8;

/// 严格校验字符串是否为标准 UUID（`session-id`、`thread-id`、`prompt_cache_key`、`x-client-request-id` 唯一允许的线协议形态）。
pub fn is_valid_wire_uuid(candidate: &str) -> bool {
    Uuid::parse_str(candidate.trim()).is_ok()
}

/// 严格校验 `x-codex-window-id` 格式为 `<uuid>:<window_number>`。
pub fn is_valid_wire_window_id(candidate: &str) -> bool {
    let Some((uuid_part, idx_part)) = candidate.trim().split_once(':') else {
        return false;
    };
    is_valid_wire_uuid(uuid_part) && idx_part.parse::<u32>().is_ok()
}

/// 校验标识是否可直接安全写入 HTTP / WS 请求头（禁止 NUL、换行、空白、控制字符或超长值）。
pub fn is_safe_wire_id(candidate: &str) -> bool {
    let len = candidate.len();
    (1..=128).contains(&len)
        && candidate
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b':'))
}

#[derive(Clone, Debug, Hash, Eq, PartialEq)]
struct TrackerKey {
    scope_key: String,
    client_thread_id: String,
}

struct PendingAttempt {
    generation: u64,
    account_id: String,
    ids: DerivedSessionIds,
    switched_from_prior: bool,
}

struct TrackedSession {
    committed_account_id: Option<String>,
    committed_generation: u64,
    committed_ids: DerivedSessionIds,
    account_switched: bool,
    next_generation: u64,
    pending_attempts: Vec<PendingAttempt>,
    /// 同线程最近一次活跃逻辑轮的 `(account_id, turn_id, turn_started_at_ms)`，用于工具调用续轮复用。
    active_turn: Option<(String, String, u64)>,
    last_seen: Instant,
}

#[derive(Default)]
struct TrackerInner {
    entries: HashMap<TrackerKey, TrackedSession>,
    response_owners: HashMap<String, (String, Instant)>,
    reasoning_owners: HashMap<String, (String, Instant)>,
}

/// 线程安全的跨号会话追踪器：按原始复合内部键 `(scope_key, raw_client_thread_id)` 隔离会话，
/// 线协议输出强制使用标准 UUID，并维护严格的 `response_id` / `rs_*` 账号所有权表。
#[derive(Default)]
pub struct SessionAccountTracker {
    inner: Mutex<TrackerInner>,
}

impl SessionAccountTracker {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn resolve(
        &self,
        client_session_key: &str,
        account_id: &str,
        client_thread_id: &str,
    ) -> DerivedSessionIds {
        self.resolve_inner(client_session_key, account_id, client_thread_id, None)
    }

    /// 解析会话标识并锁定该 `thread_id` 在当前账号上的客户端模式（CLI / Desktop），保证同线程内一致。
    pub fn resolve_with_mode(
        &self,
        client_session_key: &str,
        account_id: &str,
        client_thread_id: &str,
        requested_mode: CodexClientMode,
    ) -> DerivedSessionIds {
        self.resolve_inner(
            client_session_key,
            account_id,
            client_thread_id,
            Some(requested_mode),
        )
    }

    fn resolve_inner(
        &self,
        client_session_key: &str,
        account_id: &str,
        client_thread_id: &str,
        requested_mode: Option<CodexClientMode>,
    ) -> DerivedSessionIds {
        let now = Instant::now();
        // 内部键完整保留原始 client_thread_id（如 `team/a` vs `team/b`、`ses_...`），
        // 仅在生成外发线协议 ID 时强制收敛为标准 UUID（杜绝第三方前缀泄漏）。
        let key = TrackerKey {
            scope_key: client_session_key.to_owned(),
            client_thread_id: client_thread_id.to_owned(),
        };
        let mut guard = self
            .inner
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        if let Some(entry) = guard.entries.get_mut(&key) {
            entry.last_seen = now;
            let lock_mode = !client_thread_id.trim().is_empty();
            if entry.committed_account_id.as_deref() == Some(account_id) {
                if lock_mode && entry.committed_ids.client_mode.is_none() {
                    entry.committed_ids.client_mode = requested_mode;
                }
                let mut ids = entry.committed_ids.clone();
                ids.generation = entry.committed_generation;
                ids.switched_account = false;
                ids.account_switched = entry.account_switched;
                ids.cold_session = false;
                ids.remapped = entry.account_switched || entry.committed_ids.remapped;
                if !lock_mode {
                    ids.client_mode = requested_mode;
                }
                return ids;
            }
            if let Some(pending) = entry
                .pending_attempts
                .iter_mut()
                .rev()
                .find(|p| p.account_id == account_id)
            {
                if lock_mode && pending.ids.client_mode.is_none() {
                    pending.ids.client_mode = requested_mode;
                }
                let mut ids = pending.ids.clone();
                ids.generation = pending.generation;
                ids.switched_account = pending.switched_from_prior;
                ids.account_switched = entry.account_switched || pending.switched_from_prior;
                ids.cold_session = entry.committed_account_id.is_none();
                if !lock_mode {
                    ids.client_mode = requested_mode;
                }
                return ids;
            }

            let switched_from_prior =
                entry.committed_account_id.is_some() || !entry.pending_attempts.is_empty();
            entry.next_generation = entry.next_generation.saturating_add(1);
            let generation = entry.next_generation;
            let ids = derive_fresh_ids(
                client_session_key,
                client_thread_id,
                account_id,
                generation,
                switched_from_prior,
                entry.account_switched || switched_from_prior,
                entry.committed_account_id.is_none(),
                requested_mode,
            );
            if entry.pending_attempts.len() >= MAX_PENDING_ATTEMPTS {
                entry.pending_attempts.remove(0);
            }
            entry.pending_attempts.push(PendingAttempt {
                generation,
                account_id: account_id.to_owned(),
                ids: ids.clone(),
                switched_from_prior,
            });
            return ids;
        }

        // Gap #2：仅当客户端传入的 thread_id 本身是标准 UUID 时才原样保留；
        // 任何非 UUID（含 OpenCode `ses_...`、Cherry Studio ID、`team/a`、含 `\0` 内部键）确定性映射为标准 UUIDv7。
        let created_ms = now_millis();
        let trimmed = client_thread_id.trim();
        let (initial_id, synthetic) = if is_valid_wire_uuid(trimmed) {
            (trimmed.to_owned(), false)
        } else {
            (
                deterministic_uuid_v7(
                    &format!("sess:{client_session_key}\0{client_thread_id}\0{account_id}:0"),
                    created_ms,
                ),
                true,
            )
        };
        let context_window_id = deterministic_uuid_v7(
            &format!("ctx:{client_session_key}\0{client_thread_id}\0{account_id}:0"),
            created_ms,
        );
        let ids = DerivedSessionIds {
            session_id: initial_id.clone(),
            thread_id: initial_id.clone(),
            prompt_cache_key: initial_id.clone(),
            window_id: format!("{initial_id}:0"),
            context_window_id,
            generation: 0,
            switched_account: false,
            remapped: synthetic,
            account_switched: false,
            cold_session: true,
            session_created_at_ms: created_ms,
            active_turn_started_at_ms: None,
            client_mode: requested_mode,
        };
        guard.entries.insert(
            key,
            TrackedSession {
                committed_account_id: None,
                committed_generation: 0,
                committed_ids: ids.clone(),
                account_switched: false,
                next_generation: 0,
                pending_attempts: vec![PendingAttempt {
                    generation: 0,
                    account_id: account_id.to_owned(),
                    ids: ids.clone(),
                    switched_from_prior: false,
                }],
                active_turn: None,
                last_seen: now,
            },
        );
        ids
    }

    /// 解析当前请求的逻辑轮 `(turn_id, turn_started_at_ms)`（对齐官方 `0.178.0` 实包）：
    /// - 客户端若已带合法 UUID `client_metadata.turn_id`，尊重并记录；
    /// - 否则若本请求末尾是工具结果回传（`*_output`）且同会话/账号已有活跃逻辑轮，**复用同一 `turn_id` 与起始时刻**；
    /// - 新用户轮次则生成全新 RFC 9562 UUIDv7 与当前时间戳。
    pub fn resolve_turn(
        &self,
        client_session_key: &str,
        client_thread_id: &str,
        account_id: &str,
        body: &str,
    ) -> (String, u64) {
        let parsed = serde_json::from_str::<Value>(body).ok();
        let explicit_turn_id = parsed
            .as_ref()
            .and_then(|v| v.pointer("/client_metadata/turn_id"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| is_valid_wire_uuid(s))
            .map(str::to_owned);
        let explicit_started_ms = parsed
            .as_ref()
            .and_then(|v| v.pointer("/client_metadata/x-codex-turn-metadata"))
            .and_then(Value::as_str)
            .and_then(|raw| serde_json::from_str::<Value>(raw).ok())
            .and_then(|tm| tm.get(TURN_STARTED_AT_UNIX_MS_KEY).and_then(Value::as_u64));
        let is_tool_followup = parsed
            .as_ref()
            .and_then(|v| v.get("input"))
            .and_then(Value::as_array)
            .and_then(|arr| arr.last())
            .and_then(|item| item.get("type").and_then(Value::as_str))
            .is_some_and(|t| {
                matches!(
                    t,
                    "function_call_output"
                        | "custom_tool_call_output"
                        | "local_shell_call_output"
                        | "tool_search_output"
                )
            });

        let key = TrackerKey {
            scope_key: client_session_key.to_owned(),
            client_thread_id: client_thread_id.to_owned(),
        };
        let mut guard = self
            .inner
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        let now_ms = now_millis();

        if let Some(tid) = explicit_turn_id {
            let started = explicit_started_ms.unwrap_or(now_ms);
            if let Some(entry) = guard.entries.get_mut(&key) {
                entry.active_turn = Some((account_id.to_owned(), tid.clone(), started));
            }
            return (tid, started);
        }

        if is_tool_followup {
            if let Some(entry) = guard.entries.get(&key) {
                if let Some((acct, tid, started)) = &entry.active_turn {
                    if acct == account_id {
                        return (tid.clone(), *started);
                    }
                }
            }
        }

        let fresh_tid = generate_uuid_v7();
        if let Some(entry) = guard.entries.get_mut(&key) {
            entry.active_turn = Some((account_id.to_owned(), fresh_tid.clone(), now_ms));
        }
        (fresh_tid, now_ms)
    }

    /// 带代际校验的提交：仅当 `(account_id, generation)` 与活跃 pending 尝试完全匹配且不早于当前已提交代际时提交。
    pub fn commit_account_generation(
        &self,
        client_session_key: &str,
        client_thread_id: &str,
        account_id: &str,
        generation: u64,
    ) -> bool {
        let now = Instant::now();
        let key = TrackerKey {
            scope_key: client_session_key.to_owned(),
            client_thread_id: client_thread_id.to_owned(),
        };
        let mut guard = self
            .inner
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        let Some(entry) = guard.entries.get_mut(&key) else {
            return false;
        };
        entry.last_seen = now;
        if entry.committed_account_id.as_deref() == Some(account_id)
            && entry.committed_generation == generation
        {
            return true;
        }
        if entry.committed_account_id.is_some() && generation <= entry.committed_generation {
            return false;
        }
        let Some(pos) = entry
            .pending_attempts
            .iter()
            .position(|p| p.generation == generation && p.account_id == account_id)
        else {
            return false;
        };
        let attempt = entry.pending_attempts.remove(pos);
        let transitioned = entry
            .committed_account_id
            .as_deref()
            .is_some_and(|prev| prev != account_id)
            || attempt.switched_from_prior;
        entry.account_switched = entry.account_switched || transitioned;
        entry.committed_account_id = Some(account_id.to_owned());
        entry.committed_generation = generation;
        let mut committed = attempt.ids;
        committed.generation = generation;
        committed.switched_account = false;
        committed.account_switched = entry.account_switched;
        committed.cold_session = false;
        committed.remapped = entry.account_switched || committed.remapped;
        entry.committed_ids = committed;
        entry.pending_attempts.retain(|p| p.generation > generation);
        true
    }

    /// 带代际校验的提交入口（与 [`Self::commit_account_generation`] 等价）。
    pub fn commit_account(
        &self,
        client_session_key: &str,
        client_thread_id: &str,
        account_id: &str,
        generation: u64,
    ) -> bool {
        self.commit_account_generation(client_session_key, client_thread_id, account_id, generation)
    }

    /// 记录上游签发的 `response_id` 归属哪个账号。
    pub fn record_response_owner(&self, account_id: &str, response_id: &str) {
        let id = response_id.trim();
        if id.is_empty() || account_id.is_empty() {
            return;
        }
        let mut guard = self
            .inner
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        insert_bounded_owner(
            &mut guard.response_owners,
            id.to_owned(),
            account_id.to_owned(),
        );
    }

    /// 记录上游产出的 `rs_*` 推理条目归属哪个账号。
    pub fn record_reasoning_owner(&self, account_id: &str, item_id: &str) {
        let id = item_id.trim();
        if id.is_empty() || account_id.is_empty() {
            return;
        }
        let mut guard = self
            .inner
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        insert_bounded_owner(
            &mut guard.reasoning_owners,
            id.to_owned(),
            account_id.to_owned(),
        );
    }

    /// 从上游 SSE / WS 事件 JSON 自动提取 `response.id` 与 `reasoning` 条目 ID 并登记所有权。
    pub fn observe_upstream_event(&self, account_id: &str, event_json: &str) {
        if account_id.is_empty() {
            return;
        }
        let Ok(value) = serde_json::from_str::<Value>(event_json) else {
            return;
        };
        let mut resp_ids = Vec::new();
        let mut reasoning_ids = Vec::new();
        if let Some(id) = value
            .pointer("/response/id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            resp_ids.push(id.to_owned());
        }
        if value.get("type").and_then(Value::as_str) == Some("response.output_item.done") {
            if let Some(item) = value.get("item") {
                if item.get("type").and_then(Value::as_str) == Some("reasoning") {
                    if let Some(id) = item
                        .get("id")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                    {
                        reasoning_ids.push(id.to_owned());
                    }
                }
            }
        }
        if let Some(outputs) = value.pointer("/response/output").and_then(Value::as_array) {
            for item in outputs {
                if item.get("type").and_then(Value::as_str) == Some("reasoning") {
                    if let Some(id) = item
                        .get("id")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                    {
                        reasoning_ids.push(id.to_owned());
                    }
                }
            }
        }
        if resp_ids.is_empty() && reasoning_ids.is_empty() {
            return;
        }
        let mut guard = self
            .inner
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        for id in resp_ids {
            insert_bounded_owner(&mut guard.response_owners, id, account_id.to_owned());
        }
        for id in reasoning_ids {
            insert_bounded_owner(&mut guard.reasoning_owners, id, account_id.to_owned());
        }
    }

    pub fn response_owner(&self, response_id: &str) -> Option<String> {
        self.inner
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .response_owners
            .get(response_id)
            .map(|(owner, _)| owner.clone())
    }

    pub fn reasoning_owner(&self, item_id: &str) -> Option<String> {
        self.inner
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .reasoning_owners
            .get(item_id)
            .map(|(owner, _)| owner.clone())
    }

    pub fn reap_idle(&self, max_idle: Duration) {
        let mut guard = self
            .inner
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        guard
            .entries
            .retain(|_, entry| entry.last_seen.elapsed() < max_idle);
        let owner_ttl = max_idle.saturating_mul(2).max(Duration::from_secs(7200));
        guard
            .response_owners
            .retain(|_, (_, seen)| seen.elapsed() < owner_ttl);
        guard
            .reasoning_owners
            .retain(|_, (_, seen)| seen.elapsed() < owner_ttl);
    }
}

fn insert_bounded_owner(
    map: &mut HashMap<String, (String, Instant)>,
    id: String,
    account_id: String,
) {
    let now = Instant::now();
    if map.len() >= MAX_OWNERSHIP_ENTRIES && !map.contains_key(&id) {
        let cutoff = Duration::from_secs(3600);
        map.retain(|_, (_, seen)| seen.elapsed() < cutoff);
        if map.len() >= MAX_OWNERSHIP_ENTRIES {
            let mut oldest: Vec<(String, Instant)> =
                map.iter().map(|(k, (_, t))| (k.clone(), *t)).collect();
            oldest.sort_by_key(|(_, t)| *t);
            for (k, _) in oldest.into_iter().take(MAX_OWNERSHIP_ENTRIES / 4) {
                map.remove(&k);
            }
        }
    }
    map.insert(id, (account_id, now));
}

#[allow(clippy::too_many_arguments)]
fn derive_fresh_ids(
    client_session_key: &str,
    client_thread_id: &str,
    account_id: &str,
    generation: u64,
    switched_account: bool,
    account_switched: bool,
    cold_session: bool,
    client_mode: Option<CodexClientMode>,
) -> DerivedSessionIds {
    let created_ms = now_millis();
    let session_id = deterministic_uuid_v7(
        &format!("sess:{client_session_key}\0{client_thread_id}\0{account_id}:{generation}"),
        created_ms,
    );
    let context_window_id = deterministic_uuid_v7(
        &format!("ctx:{client_session_key}\0{client_thread_id}\0{account_id}:{generation}"),
        created_ms,
    );
    DerivedSessionIds {
        session_id: session_id.clone(),
        thread_id: session_id.clone(),
        prompt_cache_key: session_id.clone(),
        window_id: format!("{session_id}:0"),
        context_window_id,
        generation,
        switched_account,
        remapped: true,
        account_switched,
        cold_session,
        session_created_at_ms: created_ms,
        active_turn_started_at_ms: None,
        client_mode,
    }
}

fn short_content_hash(seed: &str) -> String {
    let digest = Sha256::digest(seed.as_bytes());
    let mut hex = String::with_capacity(16);
    for byte in &digest[..8] {
        use std::fmt::Write as _;
        let _ = write!(&mut hex, "{byte:02x}");
    }
    hex
}

/// 生成 RFC 9562 UUIDv7（高 48 位为当前 Unix 毫秒时间戳，版本位 7，RFC 4122 变体，其余 74 位取 CSPRNG），
/// 与官方 `codex-cli 0.178.0` 的 `session_id` / `turn_id` / `root_turn_id` / `msg_*` / `ctco_*` 一致。
pub fn generate_uuid_v7() -> String {
    let ts_ms = now_millis();
    let rand_bytes = *Uuid::new_v4().as_bytes();
    let mut bytes = [0_u8; 16];
    let ts_be = ts_ms.to_be_bytes();
    bytes[..6].copy_from_slice(&ts_be[2..8]);
    bytes[6] = (rand_bytes[6] & 0x0f) | 0x70;
    bytes[7] = rand_bytes[7];
    bytes[8] = (rand_bytes[8] & 0x3f) | 0x80;
    bytes[9..16].copy_from_slice(&rand_bytes[9..16]);
    Uuid::from_bytes(bytes).to_string()
}

/// 生成确定性 RFC 9562 UUIDv7（高 48 位锚定给定毫秒时间戳，低 74 位由 SHA-256(seed) 派生），
/// 既保证与官方 0.178.0 相同的 UUIDv7 位结构，又保证跨轮 WS 增量前缀比对 100% 确定性。
fn deterministic_uuid_v7(seed: &str, timestamp_ms: u64) -> String {
    let digest = Sha256::digest(format!("gw-codex/session/v2\0{seed}").as_bytes());
    let mut bytes = [0_u8; 16];
    let ts_be = timestamp_ms.to_be_bytes();
    bytes[..6].copy_from_slice(&ts_be[2..8]);
    bytes[6] = (digest[6] & 0x0f) | 0x70;
    bytes[7] = digest[7];
    bytes[8] = (digest[8] & 0x3f) | 0x80;
    bytes[9..16].copy_from_slice(&digest[9..16]);
    Uuid::from_bytes(bytes).to_string()
}

/// 翻译与规整结果。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TranslatedRequest {
    pub flavor: ClientFlavor,
    /// 本轮在目标账号上实际生效的客户端模式（Linux 账号恒为 `CodexClientMode::Cli`）。
    pub client_mode: CodexClientMode,
    pub body: String,
    pub headers: Vec<(String, String)>,
    pub thread_id: String,
    pub turn_id: String,
    pub fixes: NativeBodyFixes,
    pub stripped_foreign_reasoning: usize,
    pub stripped_previous_response_id: bool,
    pub stripped_unknown_input_items: usize,
    pub stripped_unknown_content_parts: usize,
    pub demoted_instructions: bool,
    pub cleaned_identity_lines: usize,
    /// B 线 Lite 包装进 `input[0]` `additional_tools`（`namespace: "functions"`）的精确工具名列表；
    /// 为空表示未包装，非空时供传输层仅对匹配工具名剥离上游返回的 `"namespace": "functions"` 与 `"functions."` 前缀。
    pub wrapped_lite_function_names: Vec<String>,
}

impl TranslatedRequest {
    /// 本轮是否将 B 线 Lite 顶层 `function` 工具包装进了 `input[0]` `additional_tools`（`namespace: "functions"`）。
    pub fn wrapped_lite_functions_namespace(&self) -> bool {
        !self.wrapped_lite_function_names.is_empty()
    }
}

#[derive(Debug, Error)]
pub enum TranslateError {
    #[error("Responses 请求体 JSON 无效：{0}")]
    InvalidJson(#[from] serde_json::Error),
    #[error("Responses 请求体 input[{index}] 格式无效：{reason}")]
    InvalidInputItem { index: usize, reason: String },
    #[error("Responses 外发报文未通过白名单 Schema 校验：{0}")]
    SchemaGuard(String),
}

struct ModelCatalogEntry {
    use_responses_lite: bool,
    default_reasoning_level: Option<String>,
    multi_agent_reasoning_effort: Option<String>,
    supported_reasoning_levels: Vec<String>,
    default_verbosity: Option<String>,
    support_verbosity: bool,
    supports_reasoning_effort_updates: bool,
    supports_image_detail_original: bool,
    default_cyber_access_program: Option<String>,
    supports_reasoning_summaries: bool,
    service_tiers: Vec<String>,
    tool_mode: Option<String>,
    listed: bool,
}

/// 供 `guard.rs` / `companion.rs` 对照 vendored `models.json` 检查线上 `codex/models` 契约漂移的基线快照。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct VendoredModelBaseline {
    pub use_responses_lite: bool,
    pub default_cyber_access_program: Option<String>,
    pub tool_mode: Option<String>,
    pub listed: bool,
}

/// 官方 `0.178.0` `access_programs.cyber` 允许值白名单（对齐 `codex-api/src/common.rs:125`）。
pub(crate) const ALLOWED_CYBER_ACCESS_PROGRAMS: &[&str] =
    &["standard", "daybreak_blue", "daybreak_red"];

/// 官方 `0.178.0` `ContentItemProvenance` 允许值白名单（对齐 `protocol/src/models/item_metadata.rs:56-114`）。
const ALLOWED_CONTENT_PROVENANCE_TYPES: &[&str] = &[
    "unknown",
    "developer_instructions",
    "skills",
    "agents_md",
    "harness",
    "tool",
    "user",
];

/// 官方 `0.178.0` Guardian 子代理类型：
/// - `Reviewer`（`ext/guardian-reviewer`）：`x-codex-guardian: reviewer` / `prompt_cache_key: guardian:<uuid>`
/// - `Classifier`（`ext/guardian-v2`）：`x-codex-guardian: classifier` / `prompt_cache_key: guardian-v2:<uuid>`
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum GuardianKind {
    Reviewer,
    Classifier,
}

/// 官方 `0.178.0` Guardian 子代理标签（`ext/guardian-reviewer/src/session.rs:8` 与
/// `ext/guardian-v2/src/async_scorer/sampler/execution.rs:293` 均为 `"guardian"`；
/// 向下兼容历史别名 `"guardian_reviewer"`）。
pub(crate) fn is_guardian_subagent_value(value: &str) -> bool {
    let trimmed = value.trim();
    trimmed.eq_ignore_ascii_case("guardian") || trimmed.eq_ignore_ascii_case("guardian_reviewer")
}

fn guardian_kind_from_turn_metadata_str(raw: &str) -> Option<GuardianKind> {
    let Value::Object(obj) = serde_json::from_str::<Value>(raw).ok()? else {
        return None;
    };
    if obj
        .get(GUARDIAN_CLASSIFIER_SOURCE_THREAD_ID_KEY)
        .and_then(Value::as_str)
        .is_some_and(|s| !s.trim().is_empty())
        || obj
            .get(THREAD_SOURCE_KEY)
            .and_then(Value::as_str)
            .is_some_and(|s| s == "guardian_classifier")
        || obj
            .get(TURN_TRIGGER_KEY)
            .and_then(Value::as_str)
            .is_some_and(|s| s == "guardian_classifier")
    {
        return Some(GuardianKind::Classifier);
    }
    if obj
        .get(THREAD_SOURCE_KEY)
        .and_then(Value::as_str)
        .is_some_and(|s| s == "guardian_review")
        || obj
            .get(TURN_TRIGGER_KEY)
            .and_then(Value::as_str)
            .is_some_and(|s| s == "guardian_review")
    {
        return Some(GuardianKind::Reviewer);
    }
    None
}

fn merge_guardian_kind(
    a: Option<GuardianKind>,
    b: Option<GuardianKind>,
) -> Option<GuardianKind> {
    match (a, b) {
        (Some(GuardianKind::Classifier), _) | (_, Some(GuardianKind::Classifier)) => {
            Some(GuardianKind::Classifier)
        }
        (left, right) => left.or(right),
    }
}

/// 仅凭请求头识别 Guardian 类型（`Classifier` 优先于通用 `x-openai-subagent: guardian`）。
pub(crate) fn guardian_kind_from_headers(
    client_headers: &[(String, String)],
) -> Option<GuardianKind> {
    let mut detected = header_value(client_headers, X_CODEX_GUARDIAN_HEADER)
        .map(str::trim)
        .and_then(|v| {
            if v.eq_ignore_ascii_case("classifier") {
                Some(GuardianKind::Classifier)
            } else if v.eq_ignore_ascii_case("reviewer") {
                Some(GuardianKind::Reviewer)
            } else {
                None
            }
        });
    if let Some(raw_turn) = header_value(client_headers, X_CODEX_TURN_METADATA_HEADER) {
        detected = merge_guardian_kind(detected, guardian_kind_from_turn_metadata_str(raw_turn));
    }
    if detected.is_none()
        && header_value(client_headers, X_OPENAI_SUBAGENT_HEADER)
            .is_some_and(is_guardian_subagent_value)
    {
        detected = Some(GuardianKind::Reviewer);
    }
    detected
}

/// 仅凭逻辑请求体 JSON 识别 Guardian 类型（`Classifier` 信号优先于通用 `x-openai-subagent: guardian` / `parent_response_id`）。
pub(crate) fn guardian_kind_from_json(body: &Value) -> Option<GuardianKind> {
    let pck_kind = body
        .get("prompt_cache_key")
        .and_then(Value::as_str)
        .and_then(|k| {
            if k.starts_with("guardian-v2:") {
                Some(GuardianKind::Classifier)
            } else if k.starts_with("guardian:") {
                Some(GuardianKind::Reviewer)
            } else {
                None
            }
        });
    let mut detected = pck_kind;
    if let Some(cm) = body.get("client_metadata").and_then(Value::as_object) {
        if let Some(raw_turn) = cm
            .get(X_CODEX_TURN_METADATA_HEADER)
            .and_then(Value::as_str)
        {
            detected =
                merge_guardian_kind(detected, guardian_kind_from_turn_metadata_str(raw_turn));
        }
        if detected.is_none()
            && (cm
                .get(X_OPENAI_SUBAGENT_KEY)
                .and_then(Value::as_str)
                .is_some_and(is_guardian_subagent_value)
                || cm
                    .get(PARENT_RESPONSE_ID_KEY)
                    .and_then(Value::as_str)
                    .is_some_and(|v| !v.trim().is_empty()))
        {
            detected = Some(GuardianKind::Reviewer);
        }
    }
    detected
}

/// 仅凭请求头判断是否属于官方 Guardian（Reviewer 或 Classifier）请求。
pub(crate) fn is_guardian_headers(client_headers: &[(String, String)]) -> bool {
    guardian_kind_from_headers(client_headers).is_some()
}

/// 仅凭逻辑请求体 JSON 判断是否属于官方 Guardian（Reviewer 或 Classifier）请求。
pub(crate) fn is_guardian_json(body: &Value) -> bool {
    guardian_kind_from_json(body).is_some()
}

/// 仅凭原始 `RawObject` 判断是否属于官方 Guardian v2 Classifier 请求（与 `guardian_kind_from_json` 判据一致）。
pub(crate) fn is_guardian_classifier_raw(object: &RawObject) -> bool {
    guardian_kind_for_request(object, &[]) == Some(GuardianKind::Classifier)
}

/// 判断是否属于官方 Guardian（Reviewer / Classifier）子代理请求
/// （对齐 `core/src/client.rs:1634-1666`、`ext/guardian-reviewer/src/session.rs:8-30` 与
/// `ext/guardian-v2/src/async_scorer/sampler/{execution.rs:273-308,connection_pool.rs:432-454}`）。
fn guardian_kind_for_request(
    input_obj: &RawObject,
    client_headers: &[(String, String)],
) -> Option<GuardianKind> {
    let mut detected = guardian_kind_from_headers(client_headers);
    if let Some(pck) = input_obj.get_str("prompt_cache_key") {
        let pck_kind = if pck.starts_with("guardian-v2:") {
            Some(GuardianKind::Classifier)
        } else if pck.starts_with("guardian:") {
            Some(GuardianKind::Reviewer)
        } else {
            None
        };
        detected = merge_guardian_kind(detected, pck_kind);
    }
    if let Some(cm) = input_obj
        .get("client_metadata")
        .and_then(|raw| RawObject::parse(raw.get()).ok())
    {
        if let Some(raw_turn) = cm.get_str(X_CODEX_TURN_METADATA_HEADER) {
            detected =
                merge_guardian_kind(detected, guardian_kind_from_turn_metadata_str(&raw_turn));
        }
        if detected.is_none()
            && (cm
                .get_str(X_OPENAI_SUBAGENT_KEY)
                .is_some_and(|v| is_guardian_subagent_value(&v))
                || cm
                    .get_str(PARENT_RESPONSE_ID_KEY)
                    .is_some_and(|v| !v.trim().is_empty()))
        {
            detected = Some(GuardianKind::Reviewer);
        }
    }
    detected
}

/// 对齐官方 `codex-rs/protocol/src/request_country.rs:27-37`：
/// 2 位大写 ASCII ISO 国家码（特殊值 `"XX"` 表示未知，线协议序列化为 `null`）。
fn is_valid_request_country(value: &str) -> bool {
    value.len() == 2 && value.bytes().all(|b| b.is_ascii_uppercase()) && value != "XX"
}

/// 对齐官方 `codex-rs/protocol/src/openai_models.rs:478-480`：
/// `supports_reasoning_summary_parameter` 默认为 `true`（serde `default_true` + `skip_serializing_if = "is_true"`），
/// `default_reasoning_summary = "none"` 仅表示未传时的默认值，绝不表示模型禁止客户端显式请求 `reasoning.summary`。
fn parse_supports_reasoning_summaries(entry: &Value) -> bool {
    entry
        .get("supports_reasoning_summary_parameter")
        .and_then(Value::as_bool)
        .or_else(|| {
            entry
                .get("supports_reasoning_summaries")
                .and_then(Value::as_bool)
        })
        .unwrap_or(true)
}

fn model_catalog() -> &'static HashMap<String, ModelCatalogEntry> {
    static CATALOG: OnceLock<HashMap<String, ModelCatalogEntry>> = OnceLock::new();
    CATALOG.get_or_init(|| {
        let mut out = HashMap::new();
        if let Ok(root) =
            serde_json::from_str::<Value>(include_str!("../vendor/models-manager/models.json"))
        {
            if let Some(models) = root.get("models").and_then(Value::as_array) {
                for entry in models {
                    if let Some(slug) = entry.get("slug").and_then(Value::as_str) {
                        let use_responses_lite = entry
                            .get("use_responses_lite")
                            .and_then(Value::as_bool)
                            .unwrap_or(false);
                        let default_reasoning_level = entry
                            .get("default_reasoning_level")
                            .and_then(Value::as_str)
                            .map(|s| s.trim().to_ascii_lowercase())
                            .filter(|s| !s.is_empty());
                        let multi_agent_reasoning_effort = entry
                            .get("multi_agent_reasoning_effort")
                            .and_then(Value::as_str)
                            .map(|s| s.trim().to_ascii_lowercase())
                            .filter(|s| !s.is_empty());
                        let supported_reasoning_levels = entry
                            .get("supported_reasoning_levels")
                            .and_then(Value::as_array)
                            .map(|arr| {
                                arr.iter()
                                    .filter_map(|item| {
                                        item.get("effort")
                                            .and_then(Value::as_str)
                                            .map(|s| s.trim().to_ascii_lowercase())
                                            .filter(|s| !s.is_empty())
                                    })
                                    .collect::<Vec<_>>()
                            })
                            .unwrap_or_default();
                        let default_verbosity = entry
                            .get("default_verbosity")
                            .and_then(Value::as_str)
                            .map(str::to_owned);
                        let support_verbosity = entry
                            .get("support_verbosity")
                            .and_then(Value::as_bool)
                            .unwrap_or(true);
                        let supports_reasoning_effort_updates = entry
                            .get("supports_reasoning_effort_updates")
                            .and_then(Value::as_bool)
                            .unwrap_or(false);
                        let supports_image_detail_original = entry
                            .get("supports_image_detail_original")
                            .and_then(Value::as_bool)
                            .unwrap_or(false);
                        let default_cyber_access_program = entry
                            .pointer("/available_access_programs/cyber")
                            .and_then(Value::as_array)
                            .and_then(|arr| {
                                if arr.iter().any(|v| v.as_str() == Some("standard")) {
                                    Some("standard".to_owned())
                                } else {
                                    arr.iter()
                                        .filter_map(Value::as_str)
                                        .find(|s| ALLOWED_CYBER_ACCESS_PROGRAMS.contains(s))
                                        .map(str::to_owned)
                                }
                            });
                        let supports_reasoning_summaries =
                            parse_supports_reasoning_summaries(entry);
                        let service_tiers = entry
                            .get("service_tiers")
                            .and_then(Value::as_array)
                            .map(|arr| {
                                arr.iter()
                                    .filter_map(|item| {
                                        item.get("id")
                                            .and_then(Value::as_str)
                                            .map(|s| s.trim().to_ascii_lowercase())
                                            .filter(|s| !s.is_empty())
                                    })
                                    .collect::<Vec<_>>()
                            })
                            .unwrap_or_default();
                        let tool_mode = entry
                            .get("tool_mode")
                            .and_then(Value::as_str)
                            .map(str::to_owned);
                        let listed = entry.get("visibility").and_then(Value::as_str) == Some("list");
                        out.insert(
                            slug.to_ascii_lowercase(),
                            ModelCatalogEntry {
                                use_responses_lite,
                                default_reasoning_level,
                                multi_agent_reasoning_effort,
                                supported_reasoning_levels,
                                default_verbosity,
                                support_verbosity,
                                supports_reasoning_effort_updates,
                                supports_image_detail_original,
                                default_cyber_access_program,
                                supports_reasoning_summaries,
                                service_tiers,
                                tool_mode,
                                listed,
                            },
                        );
                    }
                }
            }
        }
        out
    })
}

/// 查询 vendored `models.json` 的强契约基线（供运行时协议守卫与 `codex/models` 对比）。
pub(crate) fn vendored_model_baseline(model: &str) -> Option<VendoredModelBaseline> {
    let key = model.trim().to_ascii_lowercase();
    let entry = model_catalog().get(&key)?;
    Some(VendoredModelBaseline {
        use_responses_lite: entry.use_responses_lite,
        default_cyber_access_program: entry.default_cyber_access_program.clone(),
        tool_mode: entry.tool_mode.clone(),
        listed: entry.listed,
    })
}

/// 查询 vendored `models.json` 中该模型是否使用 Responses Lite 协议。
pub fn model_uses_responses_lite(model: &str) -> bool {
    let key = model.trim().to_ascii_lowercase();
    if let Some(entry) = model_catalog().get(&key) {
        return entry.use_responses_lite;
    }
    key.starts_with("gpt-6.")
        || key.starts_with("gpt-6-")
        || key.starts_with("gpt-5.6")
        || key.starts_with("gpt-daybreak")
}

/// 查询该模型是否明确为非 Responses Lite（vendored `models.json` 声明 `use_responses_lite: false` 如 `gpt-5.5`，
/// 或历史非 Lite 标准系列 `gpt-5.4` / `gpt-5.3*` / `gpt-5.2*` / `gpt-5.1*` / `gpt-5-codex*`）。
/// 对齐官方 `0.178.0` `core/src/client.rs:1355-1376`：非 Lite 模型在携带 `guardian_replay_tool` 的 `additional_tools`
/// 或遇到脏客户端伪造 `x-openai-internal-codex-responses-lite: true` 时，绝不得误判为 Responses Lite。
pub(crate) fn model_is_known_non_lite(model: &str) -> bool {
    let key = model.trim().to_ascii_lowercase();
    if let Some(entry) = model_catalog().get(&key) {
        return !entry.use_responses_lite;
    }
    key == "gpt-5"
        || key.starts_with("gpt-5-")
        || key.starts_with("gpt-5.1")
        || key.starts_with("gpt-5.2")
        || key.starts_with("gpt-5.3")
        || key.starts_with("gpt-5.4")
        || key.starts_with("o3")
        || key.starts_with("o4")
}

/// 查询 vendored `models.json` 中该模型是否支持 `text.verbosity`（对齐 `core/src/client.rs:1424-1434`）。
pub fn model_supports_verbosity(model: &str) -> bool {
    let key = model.trim().to_ascii_lowercase();
    model_catalog()
        .get(&key)
        .map_or(true, |entry| entry.support_verbosity)
}

/// 查询 vendored `models.json` 中该模型是否支持 `configuration_update` 动态推理档位更新
/// （对齐 `core/src/client.rs:1329-1333`；目录未列出的未知模型保守放行）。
pub fn model_supports_reasoning_effort_updates(model: &str) -> bool {
    let key = model.trim().to_ascii_lowercase();
    model_catalog()
        .get(&key)
        .map_or(true, |entry| entry.supports_reasoning_effort_updates)
}

/// 查询 vendored `models.json` 中该模型是否支持 `input_image.detail = "original"`
/// （对齐 `core/src/client_common.rs:130-136`；对于静态目录未收录的新/非 Lite 模型如 `gpt-5.4`，
/// `model_supports_image_detail_original_for_flavor` 在 A 线保守保留 `"original"`，避免静默降级）。
pub fn model_supports_image_detail_original(model: &str) -> bool {
    let key = model.trim().to_ascii_lowercase();
    model_catalog()
        .get(&key)
        .map_or(false, |entry| entry.supports_image_detail_original)
}

fn model_supports_image_detail_original_for_flavor(model: &str, flavor: ClientFlavor) -> bool {
    let key = model.trim().to_ascii_lowercase();
    match model_catalog().get(&key) {
        Some(entry) => entry.supports_image_detail_original,
        None => flavor.is_native_codex(),
    }
}

/// 查询 vendored `models.json` 中该模型的 `default_reasoning_level`（若已声明）。
pub fn model_default_reasoning_level(model: &str) -> Option<&'static str> {
    let key = model.trim().to_ascii_lowercase();
    let entry = model_catalog().get(&key)?;
    match entry.default_reasoning_level.as_deref()? {
        "none" => Some("none"),
        "minimal" => Some("minimal"),
        "low" => Some("low"),
        "medium" => Some("medium"),
        "high" => Some("high"),
        "xhigh" => Some("xhigh"),
        "max" => Some("max"),
        "ultra" => Some("ultra"),
        "disabled" => Some("disabled"),
        _ => None,
    }
}

/// 查询 vendored `models.json` 中该模型是否支持指定的线协议 `service_tier`
///（对齐官方 `codex-rs/protocol/src/openai_models.rs:1214-1228`：`flex` 始终允许，其余查目录 `service_tiers`）。
pub fn model_supports_service_tier(model: &str, tier: &str) -> bool {
    if tier == "flex" {
        return true;
    }
    let key = model.trim().to_ascii_lowercase();
    match model_catalog().get(&key) {
        Some(entry) => entry.service_tiers.iter().any(|t| t == tier),
        None => tier == "priority",
    }
}

/// 按官方 `codex 0.178.0` 线协议严格规范化客户端传入的 `service_tier`（精确小写，防止大写/空格脏值绕过计费规则）：
/// - `"fast"` / `"priority"` → 仅当 `allow_fast_tier == true` 且模型支持 `"priority"` 时输出 `Some("priority")`，否则剥离；
/// - `"flex"` → 输出 `Some("flex")`；
/// - `"default"` / `"auto"` / 非小写、含空白、未知或脏值 → 一律返回 `None`（不在出站报文和 `x-codex-routing-hint` 中发送）。
pub(crate) fn normalize_outbound_service_tier(
    raw: &str,
    model: &str,
    allow_fast_tier: bool,
) -> Option<&'static str> {
    match raw {
        "priority" | "fast" => {
            (allow_fast_tier && model_supports_service_tier(model, "priority")).then_some("priority")
        }
        "flex" => model_supports_service_tier(model, "flex").then_some("flex"),
        "default" | "auto" | _ => None,
    }
}

/// 查询 vendored `models.json` 中该模型的 `default_verbosity`（`gpt-6.*` 为 `"low"`，其余回退 `"medium"`）。
pub fn model_default_verbosity(model: &str) -> &'static str {
    let key = model.trim().to_ascii_lowercase();
    if let Some(entry) = model_catalog().get(&key) {
        if let Some(v) = entry.default_verbosity.as_deref() {
            return match v {
                "low" => "low",
                "high" => "high",
                _ => "medium",
            };
        }
    }
    if key.starts_with("gpt-6.") || key.starts_with("gpt-daybreak") {
        "low"
    } else {
        "medium"
    }
}

/// 查询 vendored `models.json` 中该模型声明的默认 `access_programs.cyber` 档位（官方 `0.178.0` 实包为 `"standard"`）。
pub fn model_default_cyber_access_program(model: &str) -> Option<&'static str> {
    let key = model.trim().to_ascii_lowercase();
    let entry = model_catalog().get(&key)?;
    match entry.default_cyber_access_program.as_deref() {
        Some("standard") => Some("standard"),
        Some("daybreak_blue") => Some("daybreak_blue"),
        Some("daybreak_red") => Some("daybreak_red"),
        _ => None,
    }
}

/// 查询 vendored `models.json` 中该模型是否允许出站 `reasoning.summary`（对齐官方 `0.178.0`
/// `ModelInfo::supports_reasoning_summary_parameter`，缺省为 `true`；`default_reasoning_summary = "none"`
/// 仅表示客户端未显式指定时的默认行为，不禁止透传合法的 `auto` / `concise` / `detailed`）。
pub fn model_supports_reasoning_summaries(model: &str) -> bool {
    let key = model.trim().to_ascii_lowercase();
    if let Some(entry) = model_catalog().get(&key) {
        return entry.supports_reasoning_summaries;
    }
    true
}

fn turn_metadata_indicates_desktop(turn_obj: &Map<String, Value>) -> bool {
    turn_obj
        .get(TURN_TRIGGER_KEY)
        .and_then(Value::as_str)
        .is_some_and(|t| {
            let lower = t.trim().to_ascii_lowercase();
            matches!(
                lower.as_str(),
                "composer" | "composer_queue" | "composer_predictions"
            ) || lower.starts_with("automation")
        })
        || turn_obj
            .get(SANDBOX_KEY)
            .and_then(Value::as_str)
            .is_some_and(|s| s.eq_ignore_ascii_case("windows_mxc"))
}

/// 判断客户端是真 Codex Desktop、真 Codex CLI 还是通用 `/v1/responses` 客户端。
pub fn detect_client_flavor(body: &str, client_headers: &[(String, String)]) -> ClientFlavor {
    if let Some(originator) = header_value(client_headers, ORIGINATOR_HEADER) {
        let lower = originator.trim().to_ascii_lowercase();
        if matches!(
            lower.as_str(),
            "codex_desktop" | "codex desktop" | "codex-desktop"
        ) {
            return ClientFlavor::CodexDesktop;
        }
        if matches!(
            lower.as_str(),
            "codex-tui" | "codex_exec" | "codex_cli_rs" | "codex_vscode" | "codex-cli"
        ) {
            return ClientFlavor::CodexCli;
        }
    }
    if let Some(ua) = header_value(client_headers, USER_AGENT_HEADER) {
        let lower = ua.trim().to_ascii_lowercase();
        if lower.starts_with("codex_desktop/")
            || lower.starts_with("codex-desktop/")
            || lower.starts_with("codex desktop/")
            || lower.contains("(codex_desktop;")
            || lower.contains("(codex desktop;")
        {
            return ClientFlavor::CodexDesktop;
        }
        if lower.starts_with("codex-tui/")
            || lower.starts_with("codex_exec/")
            || lower.starts_with("codex_cli_rs/")
            || lower.starts_with("codex/")
        {
            return ClientFlavor::CodexCli;
        }
    }
    if let Some(turn_meta) = header_value(client_headers, X_CODEX_TURN_METADATA_HEADER) {
        if let Ok(Value::Object(obj)) = serde_json::from_str::<Value>(turn_meta) {
            if turn_metadata_indicates_desktop(&obj) {
                return ClientFlavor::CodexDesktop;
            }
            if obj.get(INSTALLATION_ID_KEY).and_then(Value::as_str).is_some()
                || obj
                    .get(GUARDIAN_CLASSIFIER_SOURCE_THREAD_ID_KEY)
                    .and_then(Value::as_str)
                    .is_some()
            {
                return ClientFlavor::CodexCli;
            }
        }
    }
    if let Ok(parsed) = serde_json::from_str::<Value>(body) {
        if let Some(cm) = parsed.get("client_metadata").and_then(Value::as_object) {
            if let Some(turn_meta) = cm
                .get(X_CODEX_TURN_METADATA_HEADER)
                .and_then(Value::as_str)
            {
                if let Ok(Value::Object(obj)) = serde_json::from_str::<Value>(turn_meta) {
                    if turn_metadata_indicates_desktop(&obj) {
                        return ClientFlavor::CodexDesktop;
                    }
                }
                return ClientFlavor::CodexCli;
            }
            if cm.contains_key(X_CODEX_INSTALLATION_ID_HEADER) {
                return ClientFlavor::CodexCli;
            }
        }
    }
    ClientFlavor::GenericResponses
}

fn os_hint_from_turn_metadata(raw_turn: &str) -> Option<DesktopOsHint> {
    let Value::Object(obj) = serde_json::from_str::<Value>(raw_turn).ok()? else {
        return None;
    };
    if let Some(sandbox) = obj.get(SANDBOX_KEY).and_then(Value::as_str) {
        let lower = sandbox.trim().to_ascii_lowercase();
        if matches!(
            lower.as_str(),
            "windows_mxc" | "windows_sandbox" | "windows-restricted-token"
        ) {
            return Some(DesktopOsHint::Windows);
        }
        if lower == "seatbelt" {
            return Some(DesktopOsHint::MacOs);
        }
    }
    if let Some(workspaces) = obj.get(WORKSPACES_KEY).and_then(Value::as_object) {
        for path in workspaces.keys() {
            let bytes = path.as_bytes();
            if (bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':')
                || path.contains('\\')
            {
                return Some(DesktopOsHint::Windows);
            }
            if path.starts_with("/Users/") {
                return Some(DesktopOsHint::MacOs);
            }
        }
    }
    None
}

/// 仅对 Codex Desktop 请求提取客户端 OS 软亲和提示（CLI / OpenCode 返回 `None`，自由使用全部账号）。
pub fn detect_desktop_os_hint(
    body: &str,
    client_headers: &[(String, String)],
) -> Option<DesktopOsHint> {
    if detect_client_flavor(body, client_headers) != ClientFlavor::CodexDesktop {
        return None;
    }
    if let Some(ua) = header_value(client_headers, USER_AGENT_HEADER) {
        let lower = ua.to_ascii_lowercase();
        if lower.contains("windows") {
            return Some(DesktopOsHint::Windows);
        }
        if lower.contains("mac os") || lower.contains("macos") || lower.contains("darwin") {
            return Some(DesktopOsHint::MacOs);
        }
    }
    if let Some(turn_meta) = header_value(client_headers, X_CODEX_TURN_METADATA_HEADER) {
        if let Some(hint) = os_hint_from_turn_metadata(turn_meta) {
            return Some(hint);
        }
    }
    if let Ok(parsed) = serde_json::from_str::<Value>(body) {
        if let Some(turn_meta) = parsed
            .pointer("/client_metadata/x-codex-turn-metadata")
            .and_then(Value::as_str)
        {
            if let Some(hint) = os_hint_from_turn_metadata(turn_meta) {
                return Some(hint);
            }
        }
    }
    let lower_body = body.to_ascii_lowercase();
    if lower_body.contains("<shell>powershell</shell>")
        || lower_body.contains("<shell>pwsh</shell>")
        || lower_body.contains("<shell>cmd</shell>")
    {
        return Some(DesktopOsHint::Windows);
    }
    if lower_body.contains("<shell>zsh</shell>") {
        return Some(DesktopOsHint::MacOs);
    }
    Some(DesktopOsHint::Any)
}

/// 跨号切换时按全新 `RawObject::new()` 重建，剔除旧账号绑定的 `previous_response_id`、
/// 所有 `rs_*` / 含 `encrypted_content` 的 `reasoning` 条目以及 `client_metadata["x-codex-turn-state"]`。
pub fn strip_cross_account_state(body: &str) -> (String, usize, bool) {
    let Ok(input_obj) = RawObject::parse(body) else {
        return (body.to_owned(), 0, false);
    };
    let mut rebuilt = RawObject::new();
    let mut stripped_prev = false;
    let mut stripped_reasoning = 0usize;
    let mut stripped_cm_turn_state = false;

    for (key, raw_val) in input_obj.iter() {
        match key {
            "previous_response_id" => {
                stripped_prev = true;
            }
            "input" => {
                if let Ok(items) = raw_array(raw_val) {
                    let mut kept = Vec::with_capacity(items.len());
                    for item in items {
                        let drop_item = serde_json::from_str::<Value>(item.get())
                            .ok()
                            .is_some_and(|v| {
                                v.get("type").and_then(Value::as_str) == Some("reasoning")
                                    && (v
                                        .get("id")
                                        .and_then(Value::as_str)
                                        .is_some_and(|id| id.starts_with("rs_"))
                                        || v.get("encrypted_content").is_some_and(|e| !e.is_null()))
                            });
                        if drop_item {
                            stripped_reasoning += 1;
                        } else {
                            kept.push(item);
                        }
                    }
                    if stripped_reasoning > 0 {
                        let _ = rebuilt.set("input", &kept);
                    } else {
                        rebuilt.set_raw("input", raw_val.to_owned());
                    }
                } else {
                    rebuilt.set_raw("input", raw_val.to_owned());
                }
            }
            "client_metadata" => {
                if let Ok(cm_in) = RawObject::parse(raw_val.get()) {
                    let mut clean_cm = RawObject::new();
                    for (cm_k, cm_v) in cm_in.iter() {
                        if cm_k == X_CODEX_TURN_STATE_HEADER {
                            stripped_cm_turn_state = true;
                            continue;
                        }
                        if ALLOWED_CLIENT_METADATA_KEYS.contains(&cm_k) {
                            clean_cm.set_raw(cm_k, cm_v.to_owned());
                        }
                    }
                    let _ = rebuilt.set("client_metadata", &clean_cm);
                }
            }
            other if other == "instructions" || CODEX_ALLOWED_TOP_LEVEL_KEYS.contains(&other) => {
                rebuilt.set_raw(other, raw_val.to_owned());
            }
            _ => {}
        }
    }

    if stripped_prev || stripped_reasoning > 0 || stripped_cm_turn_state {
        (rebuilt.to_json(), stripped_reasoning, stripped_prev)
    } else {
        (body.to_owned(), 0, false)
    }
}

/// 严格按账号所有权过滤账号绑定的上游续传状态（`previous_response_id` 与 `rs_*` / 加密推理条目）：
/// - `force_strip_all`（未提交跨号切换）：全量剥离；
/// - 启用 `tracker` 时（无论冷会话还是暖会话、无论是否 remapped）：**始终**要求已验证归属当前
///   `account_id`（`owner == Some(account_id)`），绝不把未知/未记录的所有权视作本号所有。
fn strip_foreign_account_state(
    body: &str,
    account_id: &str,
    tracker: Option<&SessionAccountTracker>,
    force_strip_all: bool,
) -> (String, usize, bool) {
    if force_strip_all {
        return strip_cross_account_state(body);
    }
    let Some(tracker) = tracker else {
        return (body.to_owned(), 0, false);
    };
    let Ok(input_obj) = RawObject::parse(body) else {
        return (body.to_owned(), 0, false);
    };

    let mut rebuilt = RawObject::new();
    let mut stripped_prev = false;
    let mut stripped_reasoning = 0usize;

    for (key, raw_val) in input_obj.iter() {
        match key {
            "previous_response_id" => {
                let keep = serde_json::from_str::<String>(raw_val.get())
                    .ok()
                    .is_some_and(|prev_id| {
                        tracker.response_owner(&prev_id).as_deref() == Some(account_id)
                    });
                if keep {
                    rebuilt.set_raw("previous_response_id", raw_val.to_owned());
                } else {
                    stripped_prev = true;
                }
            }
            "input" => {
                if let Ok(items) = raw_array(raw_val) {
                    let mut kept = Vec::with_capacity(items.len());
                    for item in items {
                        let drop_item = serde_json::from_str::<Value>(item.get())
                            .ok()
                            .is_some_and(|v| {
                                if v.get("type").and_then(Value::as_str) != Some("reasoning") {
                                    return false;
                                }
                                let id = v.get("id").and_then(Value::as_str);
                                let has_encrypted =
                                    v.get("encrypted_content").is_some_and(|e| !e.is_null());
                                if let Some(item_id) = id {
                                    tracker.reasoning_owner(item_id).as_deref() != Some(account_id)
                                } else {
                                    has_encrypted
                                }
                            });
                        if drop_item {
                            stripped_reasoning += 1;
                        } else {
                            kept.push(item);
                        }
                    }
                    if stripped_reasoning > 0 {
                        let _ = rebuilt.set("input", &kept);
                    } else {
                        rebuilt.set_raw("input", raw_val.to_owned());
                    }
                } else {
                    rebuilt.set_raw("input", raw_val.to_owned());
                }
            }
            other if other == "instructions" || CODEX_ALLOWED_TOP_LEVEL_KEYS.contains(&other) => {
                rebuilt.set_raw(other, raw_val.to_owned());
            }
            _ => {}
        }
    }

    if stripped_prev || stripped_reasoning > 0 {
        (rebuilt.to_json(), stripped_reasoning, stripped_prev)
    } else {
        (body.to_owned(), 0, false)
    }
}

/// 外发报文 fail-closed 白名单 Schema 守卫：在发出 WS prewarm、WS formal 与 HTTP 请求前强制校验。
/// 拒绝任何未知顶层键、未知/缺失 `input` 条目类型、非 UUID 标识、lite 预热携带 `tools` 或非空 `input`、
/// `analytics_enabled: true`（在关闭状态下）、未知 `client_metadata` / `x-codex-turn-metadata` 键，
/// 以及 `/home/codex` / `/Users/codex` / `github.com/device-` 水印泄漏。
pub fn validate_outbound_frame(
    frame_json: &str,
    is_prewarm: bool,
    is_lite: bool,
    analytics_enabled: bool,
) -> Result<(), String> {
    validate_outbound_frame_inner(
        frame_json,
        is_prewarm,
        is_lite,
        analytics_enabled,
        true,
        true,
        false,
        None,
        false,
    )
}

/// 带 `allow_fast_tier` 策略守卫的外发报文白名单校验（用于翻译中性体与 WS 帧）：
/// 关闭 Fast 档时拒绝任何携带 `service_tier: "priority"` 的出站报文，做到传输层 fail-closed 兜底。
pub fn validate_outbound_frame_with_options(
    frame_json: &str,
    is_prewarm: bool,
    is_lite: bool,
    analytics_enabled: bool,
    allow_fast_tier: bool,
) -> Result<(), String> {
    validate_outbound_frame_with_options_and_guardian(
        frame_json,
        is_prewarm,
        is_lite,
        analytics_enabled,
        allow_fast_tier,
        false,
    )
}

/// 带 Guardian Reviewer 提示的外发 WS/中性帧白名单校验：
/// 当请求头或请求体标识为 Guardian Reviewer 时禁止出现 `guardian_credits_requested`，其余 WS 帧强制要求 `"true"`。
pub(crate) fn validate_outbound_frame_with_options_and_guardian(
    frame_json: &str,
    is_prewarm: bool,
    is_lite: bool,
    analytics_enabled: bool,
    allow_fast_tier: bool,
    is_guardian_reviewer_hint: bool,
) -> Result<(), String> {
    validate_outbound_frame_inner(
        frame_json,
        is_prewarm,
        is_lite,
        analytics_enabled,
        allow_fast_tier,
        true,
        false,
        None,
        is_guardian_reviewer_hint,
    )
}

/// 专用于最终 HTTP 出站请求体的 fail-closed 白名单校验：
/// 在常规校验之上额外强制禁止顶层 `type`/`previous_response_id`，并将 `client_metadata`
/// 严格收紧到 `HTTP_ALLOWED_CLIENT_METADATA_KEYS`（禁止 `x-codex-turn-state` 及 `ws_request_header_*`）。
pub fn validate_outbound_http_frame_with_options(
    frame_json: &str,
    is_lite: bool,
    analytics_enabled: bool,
    allow_fast_tier: bool,
) -> Result<(), String> {
    validate_outbound_http_frame_with_options_and_guardian(
        frame_json,
        is_lite,
        analytics_enabled,
        allow_fast_tier,
        false,
    )
}

pub(crate) fn validate_outbound_http_frame_with_options_and_guardian(
    frame_json: &str,
    is_lite: bool,
    analytics_enabled: bool,
    allow_fast_tier: bool,
    is_guardian_reviewer_hint: bool,
) -> Result<(), String> {
    validate_outbound_frame_inner(
        frame_json,
        false,
        is_lite,
        analytics_enabled,
        allow_fast_tier,
        true,
        true,
        None,
        is_guardian_reviewer_hint,
    )
}

fn contains_watermark_in_tag(text: &str, tag: &str) -> bool {
    let open = format!("<{tag}>");
    let close = format!("</{tag}>");
    let mut rest = text;
    while let Some(start) = rest.find(&open) {
        let after = &rest[start + open.len()..];
        let Some(end) = after.find(&close) else {
            break;
        };
        let inner = after[..end].replace('\\', "/").to_ascii_lowercase();
        if inner.contains("/home/codex")
            || inner.contains("/users/codex")
            || inner.contains("c:/users/codex")
        {
            return true;
        }
        rest = &after[end + close.len()..];
    }
    false
}

fn validate_tool_object(tool: &Value, path: &str) -> Result<(), String> {
    let Some(tool_obj) = tool.as_object() else {
        return Err(format!("{path} 必须是 JSON object"));
    };
    let Some(kind) = tool_obj.get("type").and_then(Value::as_str) else {
        return Err(format!("{path} 缺少 type 字段"));
    };
    let allowed: &[&str] = match kind {
        "function" => &[
            "type",
            "name",
            "description",
            "strict",
            "defer_loading",
            "parameters",
        ],
        "custom" => &["type", "name", "description", "defer_loading", "format"],
        "namespace" => &["type", "name", "description", "tools"],
        "tool_search" => &["type", "execution", "description", "parameters"],
        "web_search" => &[
            "type",
            "external_web_access",
            "indexed_web_access",
            "filters",
            "user_location",
            "search_context_size",
            "search_content_types",
        ],
        _ => return Err(format!("{path} 包含未授权工具类型: {kind}")),
    };
    for k in tool_obj.keys() {
        if !allowed.contains(&k.as_str()) {
            return Err(format!("{path} ({kind}) 包含未授权键: {k}"));
        }
    }
    if let Some(desc) = tool_obj.get("description") {
        if !desc.is_string() {
            return Err(format!("{path}.description 必须是字符串"));
        }
    }
    if kind == "function" {
        let Some(name) = tool_obj.get("name").and_then(Value::as_str) else {
            return Err(format!("{path}.name 必须是非空字符串"));
        };
        if !is_safe_token(name, 128, true) {
            return Err(format!("{path}.name 不是合法工具名: {name}"));
        }
        if let Some(strict) = tool_obj.get("strict") {
            if !strict.is_boolean() {
                return Err(format!("{path}.strict 必须是布尔值"));
            }
        }
        if let Some(defer) = tool_obj.get("defer_loading") {
            if !defer.is_boolean() {
                return Err(format!("{path}.defer_loading 必须是布尔值"));
            }
        }
        if let Some(params) = tool_obj.get("parameters") {
            validate_json_schema_value(params, &format!("{path}.parameters"), 0)?;
        }
    }
    if kind == "custom" {
        let Some(name) = tool_obj.get("name").and_then(Value::as_str) else {
            return Err(format!("{path}.name 必须是非空字符串"));
        };
        if !is_safe_token(name, 128, true) {
            return Err(format!("{path}.name 不是合法工具名: {name}"));
        }
        if let Some(defer) = tool_obj.get("defer_loading") {
            if !defer.is_boolean() {
                return Err(format!("{path}.defer_loading 必须是布尔值"));
            }
        }
        if let Some(fmt) = tool_obj.get("format") {
            let Some(fmt_obj) = fmt.as_object() else {
                return Err(format!("{path}.format 必须是 JSON object"));
            };
            for (k, v) in fmt_obj {
                match k.as_str() {
                    "type" => {
                        if !v.as_str().is_some_and(|t| matches!(t, "text" | "grammar")) {
                            return Err(format!("{path}.format.type 无效"));
                        }
                    }
                    "syntax" | "definition" => {
                        if !v.is_string() {
                            return Err(format!("{path}.format.{k} 必须是字符串"));
                        }
                    }
                    _ => return Err(format!("{path}.format 包含未授权键: {k}")),
                }
            }
            let Some(fmt_type) = fmt_obj
                .get("type")
                .and_then(Value::as_str)
                .filter(|t| matches!(*t, "text" | "grammar"))
            else {
                return Err(format!("{path}.format.type 无效"));
            };
            if fmt_type == "grammar" {
                if fmt_obj
                    .get("syntax")
                    .and_then(Value::as_str)
                    .is_none_or(|s| s.trim().is_empty())
                {
                    return Err(format!("{path}.format.syntax 必须是非空字符串"));
                }
                if fmt_obj
                    .get("definition")
                    .and_then(Value::as_str)
                    .is_none_or(|s| s.trim().is_empty())
                {
                    return Err(format!("{path}.format.definition 必须是非空字符串"));
                }
            }
        }
    }
    if kind == "tool_search" {
        if let Some(exec) = tool_obj.get("execution") {
            if !exec
                .as_str()
                .is_some_and(|s| matches!(s, "server" | "client"))
            {
                return Err(format!("{path}.execution 无效"));
            }
        }
        if let Some(params) = tool_obj.get("parameters") {
            validate_json_schema_value(params, &format!("{path}.parameters"), 0)?;
        }
    }
    if matches!(kind, "web_search" | "web_search_preview") {
        if let Some(ext) = tool_obj.get("external_web_access") {
            if !ext.is_boolean() {
                return Err(format!("{path}.external_web_access 必须是布尔值"));
            }
        }
        if let Some(indexed) = tool_obj.get("indexed_web_access") {
            if !indexed.is_boolean() {
                return Err(format!("{path}.indexed_web_access 必须是布尔值"));
            }
        }
        if let Some(filters) = tool_obj.get("filters") {
            let Some(filters_obj) = filters.as_object() else {
                return Err(format!("{path}.filters 必须是 JSON object"));
            };
            for (fk, fv) in filters_obj {
                match fk.as_str() {
                    "allowed_domains" => {
                        let Some(domains) = fv.as_array() else {
                            return Err(format!("{path}.filters.allowed_domains 必须是字符串数组"));
                        };
                        for (di, d) in domains.iter().enumerate() {
                            if d.as_str().is_none_or(|s| s.trim().is_empty()) {
                                return Err(format!(
                                    "{path}.filters.allowed_domains[{di}] 必须是非空字符串"
                                ));
                            }
                        }
                    }
                    _ => return Err(format!("{path}.filters 包含未授权键: {fk}")),
                }
            }
        }
        if let Some(size) = tool_obj.get("search_context_size") {
            if !size
                .as_str()
                .is_some_and(|s| matches!(s, "low" | "medium" | "high"))
            {
                return Err(format!("{path}.search_context_size 无效"));
            }
        }
        if let Some(sct_val) = tool_obj.get("search_content_types") {
            let Some(sct) = sct_val.as_array() else {
                return Err(format!("{path}.search_content_types 必须是数组"));
            };
            for (i, v) in sct.iter().enumerate() {
                if !v.as_str().is_some_and(|s| matches!(s, "text" | "image")) {
                    return Err(format!("{path}.search_content_types[{i}] 无效"));
                }
            }
        }
        if let Some(loc) = tool_obj.get("user_location") {
            let Some(loc_obj) = loc.as_object() else {
                return Err(format!("{path}.user_location 必须是 JSON object"));
            };
            for (k, v) in loc_obj {
                match k.as_str() {
                    "type" => {
                        if v.as_str() != Some("approximate") {
                            return Err(format!("{path}.user_location.type 无效"));
                        }
                    }
                    "country" | "region" | "city" | "timezone" => {
                        if !v.is_string() {
                            return Err(format!("{path}.user_location.{k} 必须是字符串"));
                        }
                    }
                    _ => return Err(format!("{path}.user_location.{k} 无效")),
                }
            }
        }
    }
    if kind == "namespace" {
        let Some(name) = tool_obj.get("name").and_then(Value::as_str) else {
            return Err(format!("{path}.name 必须是非空字符串"));
        };
        if !is_safe_token(name, 128, true) {
            return Err(format!("{path}.name 不是合法命名空间名: {name}"));
        }
        if let Some(inner_val) = tool_obj.get("tools") {
            let Some(inner) = inner_val.as_array() else {
                return Err(format!("{path}.tools 必须是数组"));
            };
            for (i, sub) in inner.iter().enumerate() {
                validate_tool_object(sub, &format!("{path}.tools[{i}]"))?;
            }
        }
    }
    if !matches!(
        kind,
        "function" | "custom" | "namespace" | "tool_search" | "web_search" | "web_search_preview"
    ) {
        if let Some(name) = tool_obj.get("name") {
            if !name.as_str().is_some_and(|s| is_safe_token(s, 128, true)) {
                return Err(format!("{path}.name 不是合法工具名"));
            }
        }
        if let Some(params) = tool_obj.get("parameters") {
            validate_json_schema_value(params, &format!("{path}.parameters"), 0)?;
        }
        if let Some(fmt) = tool_obj.get("format") {
            if !fmt.is_object() {
                return Err(format!("{path}.format 必须是 JSON object"));
            }
        }
    }
    Ok(())
}

const JSON_SCHEMA_MAX_DEPTH: usize = 32;

const ALLOWED_JSON_SCHEMA_PRIMITIVE_TYPES: &[&str] = &[
    "object", "array", "string", "number", "integer", "boolean", "null",
];

/// 递归校验子 Schema 节点（支持 Draft-07 / 2020-12 布尔子 Schema 与 JSON object Schema）。
fn validate_json_schema_node(val: &Value, path: &str, depth: usize) -> Result<(), String> {
    if depth > JSON_SCHEMA_MAX_DEPTH {
        return Err(format!("{path} JSON Schema 嵌套深度超限"));
    }
    match val {
        Value::Bool(_) => Ok(()),
        Value::Object(_) => validate_json_schema_value(val, path, depth),
        _ => Err(format!("{path} 必须是布尔值或 JSON object")),
    }
}

/// 递归校验 JSON Schema 对象仅包含标准 Draft-07 / 2020-12 关键字白名单（`properties` / `$defs` / `definitions` /
/// `patternProperties` / `dependentSchemas` / `dependencies` 的子键为用户自定义字段名，其值递归按同一关键字白名单校验）。
fn validate_json_schema_value(val: &Value, path: &str, depth: usize) -> Result<(), String> {
    if depth > JSON_SCHEMA_MAX_DEPTH {
        return Err(format!("{path} JSON Schema 嵌套深度超限"));
    }
    let Some(obj) = val.as_object() else {
        return Err(format!("{path} 必须是 JSON object"));
    };
    for (k, v) in obj {
        match k.as_str() {
            "type" => match v {
                Value::String(s) if ALLOWED_JSON_SCHEMA_PRIMITIVE_TYPES.contains(&s.as_str()) => {}
                Value::Array(arr)
                    if !arr.is_empty()
                        && arr.iter().all(|item| {
                            item.as_str()
                                .is_some_and(|s| ALLOWED_JSON_SCHEMA_PRIMITIVE_TYPES.contains(&s))
                        }) => {}
                _ => return Err(format!("{path}.type 无效")),
            },
            "$schema" | "$id" | "$ref" | "$anchor" | "$comment" | "$dynamicRef"
            | "$dynamicAnchor" | "title" | "description" | "format" | "pattern"
            | "contentMediaType" | "contentEncoding" => {
                if !v.is_string() {
                    return Err(format!("{path}.{k} 必须是字符串"));
                }
            }
            "required" => {
                let Some(arr) = v.as_array() else {
                    return Err(format!("{path}.required 必须是字符串数组"));
                };
                if !arr.iter().all(Value::is_string) {
                    return Err(format!("{path}.required 元素必须是字符串"));
                }
            }
            "dependentRequired" => {
                let Some(map) = v.as_object() else {
                    return Err(format!("{path}.dependentRequired 必须是 JSON object"));
                };
                for (dk, dv) in map {
                    let Some(arr) = dv.as_array() else {
                        return Err(format!("{path}.dependentRequired.{dk} 必须是字符串数组"));
                    };
                    if !arr.iter().all(Value::is_string) {
                        return Err(format!("{path}.dependentRequired.{dk} 元素必须是字符串"));
                    }
                }
            }
            "dependencies" => {
                let Some(map) = v.as_object() else {
                    return Err(format!("{path}.dependencies 必须是 JSON object"));
                };
                for (dk, dv) in map {
                    match dv {
                        Value::Array(arr) => {
                            if !arr.iter().all(Value::is_string) {
                                return Err(format!("{path}.dependencies.{dk} 元素必须是字符串"));
                            }
                        }
                        Value::Bool(_) | Value::Object(_) => {
                            validate_json_schema_node(
                                dv,
                                &format!("{path}.dependencies.{dk}"),
                                depth + 1,
                            )?;
                        }
                        _ => {
                            return Err(format!(
                                "{path}.dependencies.{dk} 必须是字符串数组、布尔值或 JSON object"
                            ));
                        }
                    }
                }
            }
            "properties" | "$defs" | "definitions" | "patternProperties" | "dependentSchemas" => {
                let Some(map) = v.as_object() else {
                    return Err(format!("{path}.{k} 必须是 JSON object"));
                };
                for (prop_name, prop_schema) in map {
                    validate_json_schema_node(
                        prop_schema,
                        &format!("{path}.{k}.{prop_name}"),
                        depth + 1,
                    )?;
                }
            }
            "additionalProperties"
            | "unevaluatedProperties"
            | "additionalItems"
            | "unevaluatedItems" => {
                validate_json_schema_node(v, &format!("{path}.{k}"), depth + 1)?;
            }
            "items" => match v {
                Value::Bool(_) => {}
                Value::Object(_) => {
                    validate_json_schema_value(v, &format!("{path}.items"), depth + 1)?
                }
                Value::Array(arr) => {
                    for (i, item) in arr.iter().enumerate() {
                        validate_json_schema_node(item, &format!("{path}.items[{i}]"), depth + 1)?;
                    }
                }
                _ => {
                    return Err(format!("{path}.items 必须是 JSON object、数组或布尔值"));
                }
            },
            "prefixItems" | "anyOf" | "oneOf" | "allOf" => {
                let Some(arr) = v.as_array() else {
                    return Err(format!("{path}.{k} 必须是数组"));
                };
                for (i, item) in arr.iter().enumerate() {
                    validate_json_schema_node(item, &format!("{path}.{k}[{i}]"), depth + 1)?;
                }
            }
            "not" | "if" | "then" | "else" | "contains" | "propertyNames" => {
                validate_json_schema_node(v, &format!("{path}.{k}"), depth + 1)?;
            }
            "enum" | "examples" => {
                if !v.is_array() {
                    return Err(format!("{path}.{k} 必须是数组"));
                }
            }
            "const" | "default" => {}
            "minimum" | "maximum" | "multipleOf" => {
                if !v.is_number() {
                    return Err(format!("{path}.{k} 必须是数字"));
                }
            }
            "exclusiveMinimum" | "exclusiveMaximum" => {
                if !v.is_number() && !v.is_boolean() {
                    return Err(format!("{path}.{k} 必须是数字或布尔值"));
                }
            }
            "minLength" | "maxLength" | "minItems" | "maxItems" | "minProperties"
            | "maxProperties" | "minContains" | "maxContains" => {
                if v.as_u64().is_none() {
                    return Err(format!("{path}.{k} 必须是非负整数"));
                }
            }
            "uniqueItems" | "nullable" | "readOnly" | "writeOnly" | "deprecated" | "encrypted" => {
                if !v.is_boolean() {
                    return Err(format!("{path}.{k} 必须是布尔值"));
                }
            }
            _ => return Err(format!("{path} 包含未授权 JSON Schema 关键字: {k}")),
        }
    }
    Ok(())
}

/// 按标准 Draft-07 / 2020-12 关键字白名单递归保序重建子 Schema 节点（支持布尔子 Schema 与 JSON object）。
fn rebuild_json_schema_node(
    raw: &RawValue,
    path: &str,
    depth: usize,
) -> Result<Box<RawValue>, TranslateError> {
    if depth > JSON_SCHEMA_MAX_DEPTH {
        return Err(TranslateError::SchemaGuard(format!(
            "{path} JSON Schema 嵌套深度超限"
        )));
    }
    if let Ok(b) = serde_json::from_str::<bool>(raw.get()) {
        return Ok(serde_json::value::to_raw_value(&b)?);
    }
    let clean = rebuild_json_schema_object(raw, path, depth)?;
    Ok(serde_json::value::to_raw_value(&clean)?)
}

/// 按标准 JSON Schema Draft-07 / 2020-12 关键字白名单递归保序重建 Schema 对象（零未知扩展键透传）。
fn rebuild_json_schema_object(
    raw: &RawValue,
    path: &str,
    depth: usize,
) -> Result<RawObject, TranslateError> {
    if depth > JSON_SCHEMA_MAX_DEPTH {
        return Err(TranslateError::SchemaGuard(format!(
            "{path} JSON Schema 嵌套深度超限"
        )));
    }
    let src = RawObject::parse(raw.get())
        .map_err(|_| TranslateError::SchemaGuard(format!("{path} 必须是 JSON object")))?;
    let mut clean = RawObject::new();
    for (k, raw_v) in src.iter() {
        match k {
            "type" => {
                let parsed: Value = serde_json::from_str(raw_v.get())?;
                match &parsed {
                    Value::String(s)
                        if ALLOWED_JSON_SCHEMA_PRIMITIVE_TYPES.contains(&s.as_str()) =>
                    {
                        clean.set("type", s)?;
                    }
                    Value::Array(arr)
                        if !arr.is_empty()
                            && arr.iter().all(|item| {
                                item.as_str().is_some_and(|s| {
                                    ALLOWED_JSON_SCHEMA_PRIMITIVE_TYPES.contains(&s)
                                })
                            }) =>
                    {
                        clean.set("type", arr)?;
                    }
                    _ => {
                        return Err(TranslateError::SchemaGuard(format!("{path}.type 无效")));
                    }
                }
            }
            "$schema" | "$id" | "$ref" | "$anchor" | "$comment" | "$dynamicRef"
            | "$dynamicAnchor" | "title" | "description" | "format" | "pattern"
            | "contentMediaType" | "contentEncoding" => {
                if let Ok(s) = serde_json::from_str::<String>(raw_v.get()) {
                    clean.set(k, &s)?;
                }
            }
            "required" => {
                if let Ok(arr) = serde_json::from_str::<Vec<String>>(raw_v.get()) {
                    clean.set("required", &arr)?;
                }
            }
            "dependentRequired" => {
                if let Ok(dep_src) = RawObject::parse(raw_v.get()) {
                    let mut dep_clean = RawObject::new();
                    for (dk, dv) in dep_src.iter() {
                        if let Ok(arr) = serde_json::from_str::<Vec<String>>(dv.get()) {
                            dep_clean.set(dk, &arr)?;
                        }
                    }
                    clean.set("dependentRequired", &dep_clean)?;
                }
            }
            "dependencies" => {
                let dep_src = RawObject::parse(raw_v.get()).map_err(|_| {
                    TranslateError::SchemaGuard(format!("{path}.dependencies 必须是 JSON object"))
                })?;
                let mut dep_clean = RawObject::new();
                for (dk, dv) in dep_src.iter() {
                    if let Ok(arr) = serde_json::from_str::<Vec<String>>(dv.get()) {
                        dep_clean.set(dk, &arr)?;
                    } else {
                        let sub = rebuild_json_schema_node(
                            dv,
                            &format!("{path}.dependencies.{dk}"),
                            depth + 1,
                        )?;
                        dep_clean.set_raw(dk, sub);
                    }
                }
                clean.set("dependencies", &dep_clean)?;
            }
            "properties" | "$defs" | "definitions" | "patternProperties" | "dependentSchemas" => {
                let map_src = RawObject::parse(raw_v.get()).map_err(|_| {
                    TranslateError::SchemaGuard(format!("{path}.{k} 必须是 JSON object"))
                })?;
                let mut map_clean = RawObject::new();
                for (prop_name, prop_raw) in map_src.iter() {
                    let sub = rebuild_json_schema_node(
                        prop_raw,
                        &format!("{path}.{k}.{prop_name}"),
                        depth + 1,
                    )?;
                    map_clean.set_raw(prop_name, sub);
                }
                clean.set(k, &map_clean)?;
            }
            "additionalProperties"
            | "unevaluatedProperties"
            | "additionalItems"
            | "unevaluatedItems" => {
                let sub = rebuild_json_schema_node(raw_v, &format!("{path}.{k}"), depth + 1)?;
                clean.set_raw(k, sub);
            }
            "items" => {
                if let Ok(b) = serde_json::from_str::<bool>(raw_v.get()) {
                    clean.set("items", &b)?;
                } else if let Ok(arr) = raw_array(raw_v) {
                    let mut rebuilt_arr = Vec::with_capacity(arr.len());
                    for (i, item) in arr.iter().enumerate() {
                        rebuilt_arr.push(rebuild_json_schema_node(
                            item,
                            &format!("{path}.items[{i}]"),
                            depth + 1,
                        )?);
                    }
                    clean.set("items", &rebuilt_arr)?;
                } else {
                    let sub =
                        rebuild_json_schema_object(raw_v, &format!("{path}.items"), depth + 1)?;
                    clean.set("items", &sub)?;
                }
            }
            "prefixItems" | "anyOf" | "oneOf" | "allOf" => {
                let arr = raw_array(raw_v)
                    .map_err(|_| TranslateError::SchemaGuard(format!("{path}.{k} 必须是数组")))?;
                let mut rebuilt_arr = Vec::with_capacity(arr.len());
                for (i, item) in arr.iter().enumerate() {
                    rebuilt_arr.push(rebuild_json_schema_node(
                        item,
                        &format!("{path}.{k}[{i}]"),
                        depth + 1,
                    )?);
                }
                clean.set(k, &rebuilt_arr)?;
            }
            "not" | "if" | "then" | "else" | "contains" | "propertyNames" => {
                let sub = rebuild_json_schema_node(raw_v, &format!("{path}.{k}"), depth + 1)?;
                clean.set_raw(k, sub);
            }
            "enum" | "examples" => {
                if let Ok(arr) = serde_json::from_str::<Vec<Value>>(raw_v.get()) {
                    clean.set(k, &arr)?;
                }
            }
            "const" | "default" => {
                if let Ok(val) = serde_json::from_str::<Value>(raw_v.get()) {
                    clean.set(k, &val)?;
                }
            }
            "minimum" | "maximum" | "multipleOf" => {
                if let Ok(Value::Number(num)) = serde_json::from_str::<Value>(raw_v.get()) {
                    clean.set(k, &num)?;
                }
            }
            "exclusiveMinimum" | "exclusiveMaximum" => {
                if let Ok(val) = serde_json::from_str::<Value>(raw_v.get()) {
                    if val.is_number() || val.is_boolean() {
                        clean.set(k, &val)?;
                    }
                }
            }
            "minLength" | "maxLength" | "minItems" | "maxItems" | "minProperties"
            | "maxProperties" | "minContains" | "maxContains" => {
                if let Ok(n) = serde_json::from_str::<u64>(raw_v.get()) {
                    clean.set(k, &n)?;
                }
            }
            "uniqueItems" | "nullable" | "readOnly" | "writeOnly" | "deprecated" | "encrypted" => {
                if let Ok(b) = serde_json::from_str::<bool>(raw_v.get()) {
                    clean.set(k, &b)?;
                }
            }
            _ => {
                // 非标准 JSON Schema 扩展键（如 x-custom / cache_control 等）一律白名单剥离。
            }
        }
    }
    Ok(clean)
}

fn validate_content_part_object(
    part: &Value,
    path: &str,
    check_watermarks: bool,
    allow_encrypted_content: bool,
) -> Result<(), String> {
    let Some(part_obj) = part.as_object() else {
        return Err(format!("{path} 必须是 JSON object"));
    };
    let Some(kind) = part_obj.get("type").and_then(Value::as_str) else {
        return Err(format!("{path} 缺少 type 字段"));
    };
    let allowed: &[&str] = match kind {
        "input_text" => &["type", "text"],
        "output_text" => &["type", "text", "annotations", "logprobs"],
        "input_image" => &["type", "image_url", "file_id", "detail"],
        "input_audio" => &["type", "audio_url", "file_id"],
        "input_file" => &["type", "file_id", "file_data", "filename"],
        "refusal" => &["type", "refusal"],
        "encrypted_content" if allow_encrypted_content => &["type", "encrypted_content"],
        _ => return Err(format!("{path} 包含未授权内容块类型: {kind}")),
    };
    for k in part_obj.keys() {
        if !allowed.contains(&k.as_str()) {
            return Err(format!("{path} ({kind}) 包含未授权键: {k}"));
        }
    }
    match kind {
        "input_text" | "output_text" => {
            if !part_obj.get("text").is_some_and(Value::is_string) {
                return Err(format!("{path}.text 必须是字符串"));
            }
        }
        "input_image" => {
            let mut has_source = false;
            for ik in ["image_url", "file_id"] {
                if let Some(v) = part_obj.get(ik) {
                    let Some(s) = v.as_str() else {
                        return Err(format!("{path}.{ik} 必须是字符串"));
                    };
                    if s.trim().is_empty() {
                        return Err(format!("{path}.{ik} 必须是非空字符串"));
                    }
                    has_source = true;
                }
            }
            if !has_source {
                return Err(format!("{path} 必须包含非空 image_url 或 file_id"));
            }
            if let Some(detail) = part_obj.get("detail") {
                if !detail
                    .as_str()
                    .is_some_and(|d| matches!(d, "auto" | "low" | "high" | "original"))
                {
                    return Err(format!("{path}.detail 无效"));
                }
            }
        }
        "input_audio" => {
            let mut has_source = false;
            for ak in ["audio_url", "file_id"] {
                if let Some(v) = part_obj.get(ak) {
                    let Some(s) = v.as_str() else {
                        return Err(format!("{path}.{ak} 必须是字符串"));
                    };
                    if s.trim().is_empty() {
                        return Err(format!("{path}.{ak} 必须是非空字符串"));
                    }
                    has_source = true;
                }
            }
            if !has_source {
                return Err(format!("{path} 必须包含非空 audio_url 或 file_id"));
            }
        }
        "encrypted_content" => {
            if part_obj
                .get("encrypted_content")
                .and_then(Value::as_str)
                .is_none_or(|s| s.trim().is_empty())
            {
                return Err(format!("{path}.encrypted_content 必须是非空字符串"));
            }
        }
        "input_file" => {
            for fk in ["file_id", "file_data", "filename"] {
                if let Some(v) = part_obj.get(fk) {
                    if !v.is_string() {
                        return Err(format!("{path}.{fk} 必须是字符串"));
                    }
                }
            }
            let has_id = part_obj
                .get("file_id")
                .and_then(Value::as_str)
                .is_some_and(|s| !s.trim().is_empty());
            let has_data = part_obj
                .get("file_data")
                .and_then(Value::as_str)
                .is_some_and(|s| !s.trim().is_empty());
            if !has_id && !has_data {
                return Err(format!("{path} 必须包含非空 file_id 或 file_data"));
            }
        }
        "refusal" => {
            if !part_obj.get("refusal").is_some_and(Value::is_string) {
                return Err(format!("{path}.refusal 必须是字符串"));
            }
        }
        _ => {}
    }
    if kind == "output_text" {
        if let Some(annots_val) = part_obj.get("annotations") {
            let Some(annots) = annots_val.as_array() else {
                return Err(format!("{path}.annotations 必须是数组"));
            };
            for (ai, annot) in annots.iter().enumerate() {
                let Some(aobj) = annot.as_object() else {
                    return Err(format!("{path}.annotations[{ai}] 必须是 JSON object"));
                };
                if !aobj.get("type").and_then(Value::as_str).is_some_and(|t| {
                    matches!(
                        t,
                        "url_citation" | "file_citation" | "container_file_citation" | "file_path"
                    )
                }) {
                    return Err(format!("{path}.annotations[{ai}].type 无效"));
                }
                for (k, v) in aobj {
                    match k.as_str() {
                        "type" | "url" | "title" | "file_id" | "filename" | "container_id" => {
                            if !v.is_string() {
                                return Err(format!(
                                    "{path}.annotations[{ai}].{k} 必须是字符串"
                                ));
                            }
                        }
                        "start_index" | "end_index" | "index" => {
                            if v.as_u64().is_none() {
                                return Err(format!(
                                    "{path}.annotations[{ai}].{k} 必须是非负整数"
                                ));
                            }
                        }
                        _ => {
                            return Err(format!("{path}.annotations[{ai}] 包含未授权键: {k}"));
                        }
                    }
                }
            }
        }
        if let Some(lp_val) = part_obj.get("logprobs") {
            let Some(lp_arr) = lp_val.as_array() else {
                return Err(format!("{path}.logprobs 必须是数组"));
            };
            for (li, entry) in lp_arr.iter().enumerate() {
                validate_logprob_entry(entry, &format!("{path}.logprobs[{li}]"))?;
            }
        }
    }
    if check_watermarks {
        if let Some(text) = part_obj.get("text").and_then(Value::as_str) {
            if contains_watermark_in_tag(text, "cwd") || contains_watermark_in_tag(text, "root") {
                return Err(format!("{path} 环境标签包含禁止的水印路径"));
            }
        }
    }
    Ok(())
}

fn validate_local_shell_action(action: &Value, path: &str) -> Result<(), String> {
    let Some(obj) = action.as_object() else {
        return Err(format!("{path} 必须是 JSON object"));
    };
    if obj.get("type").and_then(Value::as_str) != Some("exec") {
        return Err(format!("{path}.type 必须是 \"exec\""));
    }
    let Some(cmd) = obj.get("command").and_then(Value::as_array) else {
        return Err(format!("{path}.command 必须是字符串数组"));
    };
    if cmd.is_empty() || !cmd.iter().all(Value::is_string) {
        return Err(format!("{path}.command 必须是非空字符串数组"));
    }
    for (k, v) in obj {
        match k.as_str() {
            "type" | "command" => {}
            "timeout_ms" => {
                if v.as_u64().is_none() {
                    return Err(format!("{path}.timeout_ms 必须是非负整数"));
                }
            }
            "working_directory" | "user" => {
                if !v.is_string() {
                    return Err(format!("{path}.{k} 必须是字符串"));
                }
            }
            "env" => {
                let Some(env_map) = v.as_object() else {
                    return Err(format!("{path}.env 必须是 JSON object"));
                };
                for (ek, ev) in env_map {
                    if !ev.is_string() {
                        return Err(format!("{path}.env.{ek} 必须是字符串"));
                    }
                }
            }
            _ => return Err(format!("{path} 包含未授权键: {k}")),
        }
    }
    Ok(())
}

fn validate_web_search_action(action: &Value, path: &str) -> Result<(), String> {
    let Some(obj) = action.as_object() else {
        return Err(format!("{path} 必须是 JSON object"));
    };
    let Some(kind) = obj.get("type").and_then(Value::as_str) else {
        return Err(format!("{path} 缺少字符串 type"));
    };
    let allowed: &[&str] = match kind {
        "search" => &["type", "query", "queries"],
        "open_page" => &["type", "url"],
        "find_in_page" => &["type", "url", "pattern"],
        _ => return Err(format!("{path} 包含未授权 action type: {kind}")),
    };
    for k in obj.keys() {
        if !allowed.contains(&k.as_str()) {
            return Err(format!("{path} ({kind}) 包含未授权键: {k}"));
        }
    }
    if let Some(q) = obj.get("query") {
        if !q.is_string() {
            return Err(format!("{path}.query 必须是字符串"));
        }
    }
    if let Some(qs) = obj.get("queries") {
        let Some(arr) = qs.as_array() else {
            return Err(format!("{path}.queries 必须是数组"));
        };
        for (i, item) in arr.iter().enumerate() {
            if !item.is_string() {
                return Err(format!("{path}.queries[{i}] 必须是字符串"));
            }
        }
    }
    for k in ["url", "pattern"] {
        if let Some(v) = obj.get(k) {
            if !v.is_string() {
                return Err(format!("{path}.{k} 必须是字符串"));
            }
        }
    }
    Ok(())
}

fn validate_tool_search_arguments(args: &Value, path: &str) -> Result<(), String> {
    match args {
        Value::String(_) => Ok(()),
        Value::Object(obj) => {
            for (k, v) in obj {
                match k.as_str() {
                    "paths" | "namespaces" => {
                        let Some(arr) = v.as_array() else {
                            return Err(format!("{path}.{k} 必须是字符串数组"));
                        };
                        for (i, item) in arr.iter().enumerate() {
                            if !item.is_string() {
                                return Err(format!("{path}.{k}[{i}] 必须是字符串"));
                            }
                        }
                    }
                    "query" => {
                        if !v.is_string() {
                            return Err(format!("{path}.query 必须是字符串"));
                        }
                    }
                    "limit" => {
                        if v.as_u64().is_none() {
                            return Err(format!("{path}.limit 必须是非负整数"));
                        }
                    }
                    _ => return Err(format!("{path} 包含未授权键: {k}")),
                }
            }
            Ok(())
        }
        _ => Err(format!("{path} 必须是字符串或 JSON object")),
    }
}

fn validate_passthrough_metadata(val: &Value, path: &str) -> Result<(), String> {
    let Some(obj) = val.as_object() else {
        return Err(format!("{path} 必须是 JSON object"));
    };
    for (k, v) in obj {
        match k.as_str() {
            "turn_id" => {
                let Some(s) = v.as_str() else {
                    return Err(format!("{path}.turn_id 必须是字符串"));
                };
                if !is_valid_wire_uuid(s) {
                    return Err(format!("{path}.turn_id 不是合法 UUID: {s}"));
                }
            }
            "create_time" => {
                if !v.is_number() {
                    return Err(format!("{path}.create_time 必须是数字"));
                }
            }
            "content_item_kinds" => {
                let Some(arr) = v.as_array() else {
                    return Err(format!("{path}.content_item_kinds 必须是数组"));
                };
                for (i, item) in arr.iter().enumerate() {
                    if !item.is_string() {
                        return Err(format!("{path}.content_item_kinds[{i}] 必须是字符串"));
                    }
                }
            }
            "content_item_metadata" => {
                let Some(arr) = v.as_array() else {
                    return Err(format!("{path}.content_item_metadata 必须是数组"));
                };
                for (i, entry) in arr.iter().enumerate() {
                    let Some(eobj) = entry.as_object() else {
                        return Err(format!("{path}.content_item_metadata[{i}] 必须是 JSON object"));
                    };
                    if eobj.len() != 1 || !eobj.contains_key("provenance") {
                        return Err(format!(
                            "{path}.content_item_metadata[{i}] 必须仅包含 provenance 键"
                        ));
                    }
                    let Some(pobj) = eobj.get("provenance").and_then(Value::as_object) else {
                        return Err(format!(
                            "{path}.content_item_metadata[{i}].provenance 必须是 JSON object"
                        ));
                    };
                    let Some(ptype) = pobj.get("type").and_then(Value::as_str) else {
                        return Err(format!(
                            "{path}.content_item_metadata[{i}].provenance 缺少合法字符串 type"
                        ));
                    };
                    if !ALLOWED_CONTENT_PROVENANCE_TYPES.contains(&ptype) {
                        return Err(format!(
                            "{path}.content_item_metadata[{i}].provenance.type 不在允许枚举内: {ptype}"
                        ));
                    }
                    match ptype {
                        "developer_instructions" => {
                            if !pobj
                                .get("from_additional_requirements")
                                .is_some_and(Value::is_boolean)
                            {
                                return Err(format!(
                                    "{path}.content_item_metadata[{i}].provenance.from_additional_requirements 必须是布尔值"
                                ));
                            }
                            for pk in pobj.keys() {
                                if !matches!(pk.as_str(), "type" | "from_additional_requirements") {
                                    return Err(format!(
                                        "{path}.content_item_metadata[{i}].provenance(developer_instructions) 包含未授权键: {pk}"
                                    ));
                                }
                            }
                        }
                        "harness" => {
                            if !pobj.get("hook").is_some_and(Value::is_boolean) {
                                return Err(format!(
                                    "{path}.content_item_metadata[{i}].provenance.hook 必须是布尔值"
                                ));
                            }
                            for pk in pobj.keys() {
                                if !matches!(pk.as_str(), "type" | "hook") {
                                    return Err(format!(
                                        "{path}.content_item_metadata[{i}].provenance(harness) 包含未授权键: {pk}"
                                    ));
                                }
                            }
                        }
                        "tool" => {
                            for (pk, pv) in pobj {
                                match pk.as_str() {
                                    "type" => {}
                                    "namespace" => {
                                        if !pv.is_string() {
                                            return Err(format!(
                                                "{path}.content_item_metadata[{i}].provenance.namespace 必须是字符串"
                                            ));
                                        }
                                    }
                                    _ => {
                                        return Err(format!(
                                            "{path}.content_item_metadata[{i}].provenance(tool) 包含未授权键: {pk}"
                                        ));
                                    }
                                }
                            }
                        }
                        _ => {
                            if pobj.len() != 1 {
                                return Err(format!(
                                    "{path}.content_item_metadata[{i}].provenance({ptype}) 不得包含额外字段"
                                ));
                            }
                        }
                    }
                }
            }
            "cell_id" => {
                if !v.is_string() {
                    return Err(format!("{path}.cell_id 必须是字符串"));
                }
            }
            "executed_tool_calls" => {
                let Some(calls) = v.as_array() else {
                    return Err(format!("{path}.executed_tool_calls 必须是对象数组"));
                };
                for (ci, call) in calls.iter().enumerate() {
                    let Some(cobj) = call.as_object() else {
                        return Err(format!(
                            "{path}.executed_tool_calls[{ci}] 必须是 JSON object"
                        ));
                    };
                    if cobj
                        .get("name")
                        .and_then(Value::as_str)
                        .is_none_or(|s| s.trim().is_empty())
                    {
                        return Err(format!(
                            "{path}.executed_tool_calls[{ci}].name 必须是非空字符串"
                        ));
                    }
                    if !cobj.contains_key("arguments") {
                        return Err(format!(
                            "{path}.executed_tool_calls[{ci}] 缺少 arguments 字段"
                        ));
                    }
                    for (ck, cv) in cobj {
                        match ck.as_str() {
                            "name" | "arguments" | "tool_result_metadata" => {}
                            "tool_result_call_id" => {
                                if !cv.is_string() {
                                    return Err(format!(
                                        "{path}.executed_tool_calls[{ci}].tool_result_call_id 必须是字符串"
                                    ));
                                }
                            }
                            "tool_result" => {
                                let Some(tr) = cv.as_object() else {
                                    return Err(format!(
                                        "{path}.executed_tool_calls[{ci}].tool_result 必须是对象"
                                    ));
                                };
                                for (trk, trv) in tr {
                                    match trk.as_str() {
                                        "content" => {
                                            let Some(arr) = trv.as_array() else {
                                                return Err(format!(
                                                    "{path}.executed_tool_calls[{ci}].tool_result.content 必须是数组"
                                                ));
                                            };
                                            for item in arr {
                                                let Some(io) = item.as_object() else {
                                                    return Err(format!(
                                                        "{path}.executed_tool_calls[{ci}].tool_result.content 元素必须是对象"
                                                    ));
                                                };
                                                if !io.get("type").is_some_and(Value::is_string) {
                                                    return Err(format!(
                                                        "{path}.executed_tool_calls[{ci}].tool_result.content 元素缺少字符串 type"
                                                    ));
                                                }
                                            }
                                        }
                                        "structuredContent" => {}
                                        _ => {
                                            return Err(format!(
                                                "{path}.executed_tool_calls[{ci}].tool_result 包含未授权键: {trk}"
                                            ));
                                        }
                                    }
                                }
                            }
                            "tool_result_sources" => {
                                let Some(arr) = cv.as_array() else {
                                    return Err(format!(
                                        "{path}.executed_tool_calls[{ci}].tool_result_sources 必须是数组"
                                    ));
                                };
                                for (si, src) in arr.iter().enumerate() {
                                    let Some(so) = src.as_object() else {
                                        return Err(format!(
                                            "{path}.executed_tool_calls[{ci}].tool_result_sources[{si}] 必须是对象"
                                        ));
                                    };
                                    for (sk, sv) in so {
                                        if !matches!(sk.as_str(), "type" | "id") || !sv.is_string() {
                                            return Err(format!(
                                                "{path}.executed_tool_calls[{ci}].tool_result_sources[{si}] 非法字段: {sk}"
                                            ));
                                        }
                                    }
                                    if !so.contains_key("type") || !so.contains_key("id") {
                                        return Err(format!(
                                            "{path}.executed_tool_calls[{ci}].tool_result_sources[{si}] 缺少 type 或 id"
                                        ));
                                    }
                                }
                            }
                            _ => {
                                return Err(format!(
                                    "{path}.executed_tool_calls[{ci}] 包含未授权键: {ck}"
                                ));
                            }
                        }
                    }
                }
            }
            "tool_calls_complete" => {
                if !v.is_boolean() {
                    return Err(format!("{path}.tool_calls_complete 必须是布尔值"));
                }
            }
            // 对齐官方 `protocol/src/models.rs:1090-1096`：`content_token_count` 为 `skip_serializing`，严禁出站回放。
            _ => return Err(format!("{path} 包含未授权键: {k}")),
        }
    }
    Ok(())
}

fn validate_reasoning_object(reasoning: &Map<String, Value>, path: &str) -> Result<(), String> {
    for (k, v) in reasoning {
        match k.as_str() {
            "effort" => {
                // 对齐官方 `codex-api/src/common.rs:303-307` 与 `reasoning_effort.rs:10-40`：
                // 线协议 `effort` 允许合法枚举字符串（不含本地别名 `"persistent"` / `"ultra"`）或正整数 `u64`。
                let valid_str = v.as_str().is_some_and(|s| {
                    !matches!(s, "persistent" | "ultra") && ALLOWED_REASONING_EFFORTS.contains(&s)
                });
                let valid_u64 = v.as_u64().is_some();
                if !valid_str && !valid_u64 {
                    return Err(format!("{path}.effort 无效"));
                }
            }
            "summary" => {
                if !v
                    .as_str()
                    .is_some_and(|s| ALLOWED_REASONING_SUMMARIES.contains(&s))
                {
                    return Err(format!("{path}.summary 无效"));
                }
            }
            "context" => {
                if !v
                    .as_str()
                    .is_some_and(|s| matches!(s, "auto" | "all_turns" | "current_turn"))
                {
                    return Err(format!("{path}.context 无效"));
                }
            }
            _ => return Err(format!("{path} 包含未授权键: {k}")),
        }
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn validate_outbound_frame_inner(
    frame_json: &str,
    is_prewarm: bool,
    is_lite: bool,
    analytics_enabled: bool,
    allow_fast_tier: bool,
    check_watermarks: bool,
    is_http_wire: bool,
    originator: Option<&str>,
    is_guardian_reviewer_hint: bool,
) -> Result<(), String> {
    let parsed: Value =
        serde_json::from_str(frame_json).map_err(|e| format!("外发报文 JSON 无效: {e}"))?;
    let Some(obj) = parsed.as_object() else {
        return Err("外发报文顶层必须是 JSON object".to_owned());
    };

    for key in obj.keys() {
        if !CODEX_ALLOWED_TOP_LEVEL_KEYS.contains(&key.as_str()) {
            return Err(format!("外发报文包含未授权顶层键: {key}"));
        }
    }

    if let Some(kind) = obj.get("type") {
        if is_http_wire {
            return Err("HTTP 外发报文不得包含顶层 type".to_owned());
        }
        if kind.as_str() != Some("response.create") {
            return Err("外发报文 type 必须是 \"response.create\"".to_owned());
        }
    }
    if let Some(model) = obj.get("model") {
        if model.as_str().is_none_or(|s| s.trim().is_empty()) {
            return Err("外发报文 model 必须是非空字符串".to_owned());
        }
    }
    if let Some(store) = obj.get("store") {
        if store != &Value::Bool(false) {
            return Err("外发报文 store 必须为 false".to_owned());
        }
    }
    if obj.get("stream") != Some(&Value::Bool(true)) {
        return Err("外发报文 stream 必须为 true".to_owned());
    }
    if let Some(generate) = obj.get("generate") {
        if !generate.is_boolean() {
            return Err("外发报文 generate 必须是布尔值".to_owned());
        }
    }
    if let Some(ptc) = obj.get("parallel_tool_calls") {
        if !ptc.is_boolean() {
            return Err("外发报文 parallel_tool_calls 必须是布尔值".to_owned());
        }
    }
    if let Some(prev) = obj.get("previous_response_id") {
        if is_http_wire {
            return Err("HTTP 外发报文不得包含 previous_response_id".to_owned());
        }
        if prev.as_str().is_none_or(|s| s.trim().is_empty()) {
            return Err("外发报文 previous_response_id 必须是非空字符串".to_owned());
        }
    }

    let is_guardian_frame = is_guardian_reviewer_hint || is_guardian_json(&parsed);

    if let Some(tier) = obj.get("service_tier") {
        if is_guardian_frame {
            return Err("Guardian 子代理外发报文不得包含 service_tier".to_owned());
        }
        let Some(s) = tier.as_str() else {
            return Err("service_tier 必须是字符串".to_owned());
        };
        if !ALLOWED_WIRE_SERVICE_TIERS.contains(&s) {
            return Err(format!("service_tier 不在出站线协议允许白名单内: {s}"));
        }
        if s == "priority" && !allow_fast_tier {
            return Err("codex_allow_fast_tier 关闭状态下不得外发 service_tier=priority".to_owned());
        }
    }

    if let Some(programs) = obj.get("access_programs") {
        let Some(map) = programs.as_object() else {
            return Err("access_programs 必须是 JSON object".to_owned());
        };
        if map.is_empty() {
            return Err("access_programs 不得为空对象".to_owned());
        }
        for (k, v) in map {
            match k.as_str() {
                "cyber" => {
                    let Some(s) = v.as_str() else {
                        return Err("access_programs.cyber 必须是字符串".to_owned());
                    };
                    if !ALLOWED_CYBER_ACCESS_PROGRAMS.contains(&s) {
                        return Err(format!("access_programs.cyber 不在允许白名单内: {s}"));
                    }
                }
                _ => {
                    return Err(format!("access_programs 包含未授权键: {k}"));
                }
            }
        }
    }

    if let Some(country) = obj.get("request_country") {
        // 对齐官方 `protocol/src/request_country.rs:24, 53`：
        // `RequestCountry::UNKNOWN` 序列化为 JSON `null`，已知国家为 2 位大写 ISO 码（非 `"XX"`）。
        if !country.is_null() {
            let Some(s) = country.as_str() else {
                return Err("request_country 必须是 2 位大写 ISO 字符串或 null".to_owned());
            };
            if !is_valid_request_country(s) {
                return Err(format!("request_country 必须是 2 位大写 ISO 国家码: {s}"));
            }
        }
    }

    if let Some(pck) = obj.get("prompt_cache_key") {
        let Some(pck_str) = pck.as_str() else {
            return Err("prompt_cache_key 必须是字符串".to_owned());
        };
        let valid_prefixed_pck = pck_str
            .strip_prefix("guardian:")
            .is_some_and(is_valid_wire_uuid)
            || pck_str
                .strip_prefix("guardian-v2:")
                .is_some_and(is_valid_wire_uuid)
            || pck_str
                .strip_prefix("memory_consolidation:")
                .is_some_and(is_valid_wire_uuid);
        if !is_valid_wire_uuid(pck_str) && !valid_prefixed_pck {
            return Err(format!("prompt_cache_key 不是合法 UUID: {pck_str}"));
        }
    }

    if is_lite && is_prewarm {
        if obj.contains_key("tools") {
            return Err("lite 预热帧不得包含顶层 tools".to_owned());
        }
        let Some(arr) = obj.get("input").and_then(Value::as_array) else {
            return Err("lite 预热帧 input 必须是数组".to_owned());
        };
        if !arr.is_empty() {
            return Err(
                "lite 预热帧 input 必须为空数组 []（对齐官方 0.178.0 CLI/Desktop 实包）"
                    .to_owned(),
            );
        }
    }

    if let Some(input) = obj.get("input") {
        let Some(items) = input.as_array() else {
            return Err("外发报文 input 必须是数组".to_owned());
        };
        for (idx, item) in items.iter().enumerate() {
            let Some(item_obj) = item.as_object() else {
                return Err(format!("input[{idx}] 必须是 JSON object"));
            };
            let Some(kind) = item_obj.get("type").and_then(Value::as_str) else {
                return Err(format!("input[{idx}] 缺少 type 字段"));
            };
            if !ALLOWED_INPUT_ITEM_TYPES.contains(&kind) {
                return Err(format!("input[{idx}] 包含未授权条目类型: {kind}"));
            }
            let allowed_item_keys: &[&str] = match kind {
                "message" => &[
                    "type",
                    "encrypted_content",
                    "id",
                    "status",
                    "role",
                    "phase",
                    "content",
                    "internal_chat_message_metadata_passthrough",
                ],
                "agent_message" => &[
                    "type",
                    "id",
                    "author",
                    "recipient",
                    "content",
                    "internal_chat_message_metadata_passthrough",
                ],
                "reasoning" => &[
                    "type",
                    "id",
                    "summary",
                    "encrypted_content",
                    "content",
                    "internal_chat_message_metadata_passthrough",
                ],
                "function_call" => &[
                    "type",
                    "encrypted_content",
                    "status",
                    "id",
                    "name",
                    "namespace",
                    "arguments",
                    "encrypted_function_args",
                    "call_id",
                    "internal_chat_message_metadata_passthrough",
                ],
                "custom_tool_call" => &[
                    "type",
                    "encrypted_content",
                    "id",
                    "status",
                    "call_id",
                    "name",
                    "namespace",
                    "input",
                    "internal_chat_message_metadata_passthrough",
                ],
                "function_call_output" => &[
                    "type",
                    "id",
                    "call_id",
                    "name",
                    "namespace",
                    "output",
                    "internal_chat_message_metadata_passthrough",
                ],
                "custom_tool_call_output" => &[
                    "type",
                    "id",
                    "call_id",
                    "name",
                    "output",
                    "internal_chat_message_metadata_passthrough",
                ],
                "local_shell_call" => &[
                    "type",
                    "encrypted_content",
                    "id",
                    "call_id",
                    "status",
                    "action",
                    "internal_chat_message_metadata_passthrough",
                ],
                "local_shell_call_output" => &[
                    "type",
                    "id",
                    "call_id",
                    "output",
                    "status",
                    "internal_chat_message_metadata_passthrough",
                ],
                "web_search_call" => &[
                    "type",
                    "encrypted_content",
                    "id",
                    "status",
                    "action",
                    "internal_chat_message_metadata_passthrough",
                ],
                "image_generation_call" => &[
                    "type",
                    "encrypted_content",
                    "id",
                    "status",
                    "revised_prompt",
                    "result",
                    "internal_chat_message_metadata_passthrough",
                ],
                "tool_search_call" => &[
                    "type",
                    "encrypted_content",
                    "id",
                    "status",
                    "call_id",
                    "execution",
                    "arguments",
                    "internal_chat_message_metadata_passthrough",
                ],
                "tool_search_output" => &[
                    "type",
                    "id",
                    "status",
                    "call_id",
                    "execution",
                    "tools",
                    "internal_chat_message_metadata_passthrough",
                ],
                "additional_tools" => &["type", "id", "role", "tools"],
                "configuration_update" => &["type", "reasoning"],
                "compaction_trigger" => &["type"],
                "compaction" | "context_compaction" => &[
                    "type",
                    "id",
                    "encrypted_content",
                    "internal_chat_message_metadata_passthrough",
                ],
                "item_reference" => &["type", "id"],
                _ => &[],
            };
            for k in item_obj.keys() {
                if !allowed_item_keys.contains(&k.as_str()) {
                    return Err(format!("input[{idx}] ({kind}) 包含未授权键: {k}"));
                }
            }
            if let Some(pt) = item_obj.get("internal_chat_message_metadata_passthrough") {
                validate_passthrough_metadata(
                    pt,
                    &format!("input[{idx}].internal_chat_message_metadata_passthrough"),
                )?;
            }
            if matches!(
                kind,
                "message"
                    | "local_shell_call"
                    | "function_call"
                    | "tool_search_call"
                    | "custom_tool_call"
                    | "web_search_call"
                    | "image_generation_call"
            ) {
                if let Some(enc) = item_obj.get("encrypted_content") {
                    if enc.as_str().is_none_or(|s| s.is_empty()) {
                        return Err(format!("input[{idx}].encrypted_content 必须是非空字符串"));
                    }
                }
            }
            if kind == "function_call" {
                if item_obj
                    .get("call_id")
                    .and_then(Value::as_str)
                    .is_none_or(|s| s.trim().is_empty())
                {
                    return Err(format!("input[{idx}].call_id 必须是非空字符串"));
                }
                if !item_obj
                    .get("name")
                    .and_then(Value::as_str)
                    .is_some_and(|s| is_safe_token(s, 128, true))
                {
                    return Err(format!("input[{idx}].name 必须是非空合法工具名"));
                }
                if !item_obj
                    .get("arguments")
                    .is_some_and(Value::is_string)
                {
                    return Err(format!("input[{idx}].arguments 必须是字符串"));
                }
                if let Some(ns) = item_obj.get("namespace") {
                    let Some(ns_str) = ns.as_str() else {
                        return Err(format!("input[{idx}].namespace 必须是字符串"));
                    };
                    if !is_safe_token(ns_str, 128, true) {
                        return Err(format!("input[{idx}].namespace 包含非法字符: {ns_str}"));
                    }
                }
                if let Some(efa) = item_obj.get("encrypted_function_args") {
                    let Some(arr) = efa.as_array() else {
                        return Err(format!(
                            "input[{idx}].encrypted_function_args 必须是字符串数组"
                        ));
                    };
                    for (ei, entry) in arr.iter().enumerate() {
                        if !entry.is_string() {
                            return Err(format!(
                                "input[{idx}].encrypted_function_args[{ei}] 必须是字符串"
                            ));
                        }
                    }
                }
            }
            if kind == "custom_tool_call" {
                if item_obj
                    .get("call_id")
                    .and_then(Value::as_str)
                    .is_none_or(|s| s.trim().is_empty())
                {
                    return Err(format!("input[{idx}].call_id 必须是非空字符串"));
                }
                if !item_obj
                    .get("name")
                    .and_then(Value::as_str)
                    .is_some_and(|s| is_safe_token(s, 128, true))
                {
                    return Err(format!("input[{idx}].name 必须是非空合法工具名"));
                }
                if let Some(ns) = item_obj.get("namespace") {
                    let Some(ns_str) = ns.as_str() else {
                        return Err(format!("input[{idx}].namespace 必须是字符串"));
                    };
                    if !is_safe_token(ns_str, 128, true) {
                        return Err(format!("input[{idx}].namespace 包含非法字符: {ns_str}"));
                    }
                }
                if !item_obj.get("input").is_some_and(Value::is_string) {
                    return Err(format!("input[{idx}].input 必须是字符串"));
                }
            }
            if kind == "custom_tool_call_output" {
                if let Some(name) = item_obj.get("name") {
                    let Some(name_str) = name.as_str() else {
                        return Err(format!("input[{idx}].name 必须是字符串"));
                    };
                    if !is_safe_token(name_str, 128, true) {
                        return Err(format!("input[{idx}].name 包含非法字符: {name_str}"));
                    }
                }
            }
            if kind == "web_search_call" {
                if let Some(action) = item_obj.get("action") {
                    validate_web_search_action(action, &format!("input[{idx}].action"))?;
                }
            }
            if kind == "tool_search_call" {
                if let Some(exec) = item_obj.get("execution") {
                    if !exec
                        .as_str()
                        .is_some_and(|s| matches!(s, "server" | "client"))
                    {
                        return Err(format!("input[{idx}].execution 无效"));
                    }
                }
                if let Some(args) = item_obj.get("arguments") {
                    validate_tool_search_arguments(args, &format!("input[{idx}].arguments"))?;
                }
            }
            if kind == "tool_search_output" {
                if let Some(exec) = item_obj.get("execution") {
                    if !exec
                        .as_str()
                        .is_some_and(|s| matches!(s, "server" | "client"))
                    {
                        return Err(format!("input[{idx}].execution 无效"));
                    }
                }
                if let Some(tools_val) = item_obj.get("tools") {
                    let Some(tools) = tools_val.as_array() else {
                        return Err(format!("input[{idx}].tools 必须是数组"));
                    };
                    for (ti, t) in tools.iter().enumerate() {
                        validate_tool_object(t, &format!("input[{idx}].tools[{ti}]"))?;
                    }
                }
            }
            if kind == "reasoning" {
                if let Some(c) = item_obj.get("content") {
                    let empty_ok =
                        c.is_null() || c.as_array().is_some_and(|arr| arr.is_empty());
                    if !empty_ok {
                        return Err(format!("input[{idx}] reasoning 不得包含非空 content"));
                    }
                }
                if let Some(sum_val) = item_obj.get("summary") {
                    let Some(sum_arr) = sum_val.as_array() else {
                        return Err(format!("input[{idx}].summary 必须是数组"));
                    };
                    for (si, entry) in sum_arr.iter().enumerate() {
                        let Some(sobj) = entry.as_object() else {
                            return Err(format!("input[{idx}].summary[{si}] 必须是 JSON object"));
                        };
                        for (sk, sv) in sobj {
                            match sk.as_str() {
                                "type" => {
                                    if sv.as_str() != Some("summary_text") {
                                        return Err(format!(
                                            "input[{idx}].summary[{si}].type 必须是 \"summary_text\""
                                        ));
                                    }
                                }
                                "text" => {
                                    if !sv.is_string() {
                                        return Err(format!(
                                            "input[{idx}].summary[{si}].text 必须是字符串"
                                        ));
                                    }
                                }
                                _ => {
                                    return Err(format!(
                                        "input[{idx}].summary[{si}] 包含未授权键: {sk}"
                                    ));
                                }
                            }
                        }
                    }
                }
            }
            if kind == "additional_tools" {
                if let Some(id_val) = item_obj.get("id") {
                    if id_val.as_str().is_none_or(|s| s.trim().is_empty()) {
                        return Err(format!("input[{idx}].id 必须是非空字符串"));
                    }
                }
                if let Some(role_val) = item_obj.get("role") {
                    if !role_val
                        .as_str()
                        .is_some_and(|r| matches!(r, "developer" | "system"))
                    {
                        return Err(format!(
                            "input[{idx}].role 仅允许 \"developer\" 或 \"system\""
                        ));
                    }
                }
                if let Some(tools_val) = item_obj.get("tools") {
                    let Some(tools) = tools_val.as_array() else {
                        return Err(format!("input[{idx}].tools 必须是数组"));
                    };
                    for (ti, t) in tools.iter().enumerate() {
                        validate_tool_object(t, &format!("input[{idx}].tools[{ti}]"))?;
                    }
                }
            }
            if kind == "local_shell_call" {
                if let Some(id) = item_obj.get("id") {
                    if id.as_str().is_none_or(|s| s.trim().is_empty()) {
                        return Err(format!("input[{idx}].id 必须是非空字符串"));
                    }
                }
                if let Some(cid) = item_obj.get("call_id") {
                    if cid.as_str().is_none_or(|s| s.trim().is_empty()) {
                        return Err(format!("input[{idx}].call_id 必须是非空字符串"));
                    }
                }
                if let Some(status) = item_obj.get("status") {
                    if !status
                        .as_str()
                        .is_some_and(|s| matches!(s, "in_progress" | "completed" | "incomplete"))
                    {
                        return Err(format!("input[{idx}].status 无效"));
                    }
                }
                let Some(action) = item_obj.get("action") else {
                    return Err(format!("input[{idx}].action 缺失"));
                };
                validate_local_shell_action(action, &format!("input[{idx}].action"))?;
            }
            if kind == "local_shell_call_output" {
                if item_obj
                    .get("call_id")
                    .and_then(Value::as_str)
                    .is_none_or(|s| s.trim().is_empty())
                {
                    return Err(format!("input[{idx}].call_id 必须是非空字符串"));
                }
                if !item_obj.get("output").is_some_and(Value::is_string) {
                    return Err(format!("input[{idx}].output 必须是字符串"));
                }
                if let Some(status) = item_obj.get("status") {
                    if !status
                        .as_str()
                        .is_some_and(|s| matches!(s, "in_progress" | "completed" | "incomplete"))
                    {
                        return Err(format!("input[{idx}].status 无效"));
                    }
                }
            }
            if kind == "function_call_output" {
                let has_call_id = if let Some(cid) = item_obj.get("call_id") {
                    let Some(s) = cid.as_str().filter(|s| !s.trim().is_empty()) else {
                        return Err(format!("input[{idx}].call_id 必须是非空字符串"));
                    };
                    let _ = s;
                    true
                } else {
                    false
                };
                let has_name = if let Some(name_val) = item_obj.get("name") {
                    let Some(s) = name_val.as_str() else {
                        return Err(format!("input[{idx}].name 必须是字符串"));
                    };
                    if !is_safe_token(s, 128, true) {
                        return Err(format!("input[{idx}].name 不是合法工具名: {s}"));
                    }
                    true
                } else {
                    false
                };
                if let Some(ns_val) = item_obj.get("namespace") {
                    let Some(s) = ns_val.as_str() else {
                        return Err(format!("input[{idx}].namespace 必须是字符串"));
                    };
                    if !is_safe_token(s, 128, true) {
                        return Err(format!("input[{idx}].namespace 包含非法字符: {s}"));
                    }
                }
                if !has_call_id && !has_name {
                    return Err(format!(
                        "input[{idx}] function_call_output 必须提供非空 call_id 或合法 name"
                    ));
                }
                let Some(out_val) = item_obj.get("output") else {
                    return Err(format!("input[{idx}].output 缺失"));
                };
                match out_val {
                    Value::String(_) => {}
                    Value::Array(parts) => {
                        for (pidx, part) in parts.iter().enumerate() {
                            validate_content_part_object(
                                part,
                                &format!("input[{idx}].output[{pidx}]"),
                                false,
                                true,
                            )?;
                        }
                    }
                    _ => {
                        return Err(format!("input[{idx}].output 必须是字符串或数组"));
                    }
                }
            }
            if kind == "custom_tool_call_output" {
                if item_obj
                    .get("call_id")
                    .and_then(Value::as_str)
                    .is_none_or(|s| s.trim().is_empty())
                {
                    return Err(format!("input[{idx}].call_id 必须是非空字符串"));
                }
                let Some(out_val) = item_obj.get("output") else {
                    return Err(format!("input[{idx}].output 缺失"));
                };
                match out_val {
                    Value::String(_) => {}
                    Value::Array(parts) => {
                        for (pidx, part) in parts.iter().enumerate() {
                            validate_content_part_object(
                                part,
                                &format!("input[{idx}].output[{pidx}]"),
                                false,
                                true,
                            )?;
                        }
                    }
                    _ => {
                        return Err(format!("input[{idx}].output 必须是字符串或数组"));
                    }
                }
            }
            if kind == "configuration_update" {
                let Some(reasoning_obj) = item_obj.get("reasoning").and_then(Value::as_object)
                else {
                    return Err(format!("input[{idx}].reasoning 必须是 JSON object"));
                };
                // 对齐官方 `protocol/src/models/configuration_update.rs:11-13`：仅含字符串 effort。
                if reasoning_obj.len() != 1 || !reasoning_obj.contains_key("effort") {
                    return Err(format!(
                        "input[{idx}].reasoning 仅允许包含合法字符串 effort"
                    ));
                }
                let valid_effort = reasoning_obj
                    .get("effort")
                    .and_then(Value::as_str)
                    .is_some_and(|s| {
                        !matches!(s, "persistent" | "ultra")
                            && ALLOWED_REASONING_EFFORTS.contains(&s)
                    });
                if !valid_effort {
                    return Err(format!("input[{idx}].reasoning.effort 无效"));
                }
            }
            if kind == "agent_message" {
                if let Some(id) = item_obj.get("id") {
                    if id.as_str().is_none_or(|s| s.trim().is_empty()) {
                        return Err(format!("input[{idx}].id 必须是非空字符串"));
                    }
                }
                if item_obj
                    .get("author")
                    .and_then(Value::as_str)
                    .is_none_or(|s| s.trim().is_empty())
                {
                    return Err(format!("input[{idx}].author 必须是非空字符串"));
                }
                if item_obj
                    .get("recipient")
                    .and_then(Value::as_str)
                    .is_none_or(|s| s.trim().is_empty())
                {
                    return Err(format!("input[{idx}].recipient 必须是非空字符串"));
                }
                let Some(parts) = item_obj.get("content").and_then(Value::as_array) else {
                    return Err(format!("input[{idx}].content 必须是数组"));
                };
                for (pidx, part) in parts.iter().enumerate() {
                    validate_content_part_object(
                        part,
                        &format!("input[{idx}].content[{pidx}]"),
                        check_watermarks,
                        true,
                    )?;
                }
            }
            if kind == "image_generation_call" {
                if let Some(id) = item_obj.get("id") {
                    if id.as_str().is_none_or(|s| s.trim().is_empty()) {
                        return Err(format!("input[{idx}].id 必须是非空字符串"));
                    }
                }
                if let Some(status) = item_obj.get("status") {
                    if !status.as_str().is_some_and(|s| {
                        matches!(
                            s,
                            "in_progress" | "completed" | "incomplete" | "generating" | "failed"
                        )
                    }) {
                        return Err(format!("input[{idx}].status 无效"));
                    }
                }
                for sk in ["revised_prompt", "result"] {
                    if let Some(sv) = item_obj.get(sk) {
                        if !sv.is_string() {
                            return Err(format!("input[{idx}].{sk} 必须是字符串"));
                        }
                    }
                }
            }
            if kind == "context_compaction" {
                if let Some(id) = item_obj.get("id") {
                    if id.as_str().is_none_or(|s| s.trim().is_empty()) {
                        return Err(format!("input[{idx}].id 必须是非空字符串"));
                    }
                }
                if let Some(enc) = item_obj.get("encrypted_content") {
                    if enc.as_str().is_none_or(|s| s.trim().is_empty()) {
                        return Err(format!("input[{idx}].encrypted_content 必须是非空字符串"));
                    }
                }
            }
            if kind == "message" {
                if let Some(role) = item_obj.get("role") {
                    let Some(role_str) = role.as_str() else {
                        return Err(format!("input[{idx}].role 必须是字符串"));
                    };
                    if role_str == "system" {
                        return Err(format!("input[{idx}] 不得包含 role=system"));
                    }
                    if !matches!(role_str, "developer" | "user" | "assistant") {
                        return Err(format!("input[{idx}].role 不受支持: {role_str}"));
                    }
                }
                if let Some(phase) = item_obj.get("phase") {
                    if !phase.as_str().is_some_and(|p| {
                        matches!(p, "commentary" | "partial_answer" | "final_answer")
                    }) {
                        return Err(format!("input[{idx}].phase 无效"));
                    }
                }
                if let Some(content_val) = item_obj.get("content") {
                    match content_val {
                        Value::Array(parts) => {
                            for (pidx, part) in parts.iter().enumerate() {
                                validate_content_part_object(
                                    part,
                                    &format!("input[{idx}].content[{pidx}]"),
                                    check_watermarks,
                                    false,
                                )?;
                            }
                        }
                        Value::String(text) => {
                            if check_watermarks
                                && (contains_watermark_in_tag(text, "cwd")
                                    || contains_watermark_in_tag(text, "root"))
                            {
                                return Err(format!("input[{idx}] 环境标签包含禁止的水印路径"));
                            }
                        }
                        _ => {
                            return Err(format!("input[{idx}].content 必须是数组或字符串"));
                        }
                    }
                }
            }
        }
    }

    if let Some(tc_val) = obj.get("tool_choice") {
        match tc_val {
            Value::String(s) if matches!(s.as_str(), "auto" | "none" | "required") => {}
            Value::Object(tc) => {
                if !tc.get("type").and_then(Value::as_str).is_some_and(|t| {
                    matches!(
                        t,
                        "function" | "custom" | "allowed_tools" | "mcp" | "tool_search"
                    ) || (!is_lite && matches!(t, "web_search" | "web_search_preview" | "local_shell"))
                }) {
                    return Err("tool_choice.type 无效".to_owned());
                }
                for (k, v) in tc {
                    match k.as_str() {
                        "type" => {}
                        "name" => {
                            if !v.as_str().is_some_and(|s| is_safe_token(s, 128, true)) {
                                return Err("tool_choice.name 无效".to_owned());
                            }
                        }
                        "mode" => {
                            if !v.as_str().is_some_and(|m| matches!(m, "auto" | "required")) {
                                return Err("tool_choice.mode 无效".to_owned());
                            }
                        }
                        "tools" => {
                            let Some(tc_tools) = v.as_array() else {
                                return Err("tool_choice.tools 必须是数组".to_owned());
                            };
                            for (ti, t) in tc_tools.iter().enumerate() {
                                let Some(tobj) = t.as_object() else {
                                    return Err(format!("tool_choice.tools[{ti}] 必须是 JSON object"));
                                };
                                if !tobj.get("type").and_then(Value::as_str).is_some_and(|kind| {
                                    matches!(kind, "function" | "custom" | "mcp")
                                        || (!is_lite
                                            && matches!(
                                                kind,
                                                "web_search" | "web_search_preview" | "local_shell"
                                            ))
                                }) {
                                    return Err(format!("tool_choice.tools[{ti}].type 无效"));
                                }
                                for (tk, tv) in tobj {
                                    match tk.as_str() {
                                        "type" => {}
                                        "name" | "server_label" => {
                                            if !tv
                                                .as_str()
                                                .is_some_and(|s| is_safe_token(s, 128, true))
                                            {
                                                return Err(format!(
                                                    "tool_choice.tools[{ti}].{tk} 无效"
                                                ));
                                            }
                                        }
                                        _ => {
                                            return Err(format!(
                                                "tool_choice.tools[{ti}].{tk} 无效"
                                            ));
                                        }
                                    }
                                }
                            }
                        }
                        _ => return Err(format!("tool_choice 包含未授权键: {k}")),
                    }
                }
            }
            _ => return Err("tool_choice 必须是合法字符串或 JSON object".to_owned()),
        }
    }

    if let Some(so_val) = obj.get("stream_options") {
        let Some(so) = so_val.as_object() else {
            return Err("stream_options 必须是 JSON object".to_owned());
        };
        if so.is_empty() {
            return Err("stream_options 不得为空对象".to_owned());
        }
        for (k, v) in so {
            if k != "reasoning_summary_delivery" || v.as_str() != Some("sequential_cutoff") {
                return Err(format!("stream_options.{k} 无效"));
            }
        }
    }

    if let Some(pco_val) = obj.get("prompt_cache_options") {
        let Some(pco) = pco_val.as_object() else {
            return Err("prompt_cache_options 必须是 JSON object".to_owned());
        };
        for (k, v) in pco {
            match k.as_str() {
                "ttl" => {
                    if !v.as_str().is_some_and(|s| matches!(s, "30m" | "12h")) {
                        return Err("prompt_cache_options.ttl 无效".to_owned());
                    }
                }
                _ => return Err(format!("prompt_cache_options.{k} 无效")),
            }
        }
    }

    if let Some(reasoning_val) = obj.get("reasoning") {
        let Some(reasoning) = reasoning_val.as_object() else {
            return Err("reasoning 必须是 JSON object".to_owned());
        };
        validate_reasoning_object(reasoning, "reasoning")?;
    }

    if let Some(text_val) = obj.get("text") {
        let Some(text) = text_val.as_object() else {
            return Err("text 必须是 JSON object".to_owned());
        };
        for (k, v) in text {
            match k.as_str() {
                "verbosity" => {
                    if !v
                        .as_str()
                        .is_some_and(|s| ALLOWED_TEXT_VERBOSITIES.contains(&s))
                    {
                        return Err("text.verbosity 无效".to_owned());
                    }
                }
                "format" => {
                    let Some(fmt) = v.as_object() else {
                        return Err("text.format 必须是 JSON object".to_owned());
                    };
                    let Some(fk) = fmt.get("type").and_then(Value::as_str) else {
                        return Err("text.format 缺少字符串 type".to_owned());
                    };
                    match fk {
                        "text" | "json_object" => {
                            if fmt.len() != 1 {
                                return Err("text.format 包含未授权键".to_owned());
                            }
                        }
                        "json_schema" => {
                            if fmt
                                .get("name")
                                .and_then(Value::as_str)
                                .is_none_or(|s| s.trim().is_empty())
                            {
                                return Err("text.format.name 必须是非空字符串".to_owned());
                            }
                            if !fmt.get("schema").is_some_and(Value::is_object) {
                                return Err("text.format.schema 必须是 JSON object".to_owned());
                            }
                            for (sk, sv) in fmt {
                                match sk.as_str() {
                                    "type" | "name" => {
                                        if !sv.is_string() {
                                            return Err(format!("text.format.{sk} 必须是字符串"));
                                        }
                                    }
                                    "strict" => {
                                        if !sv.is_boolean() {
                                            return Err("text.format.strict 必须是布尔值".to_owned());
                                        }
                                    }
                                    "schema" => {
                                        validate_json_schema_value(sv, "text.format.schema", 0)?;
                                    }
                                    _ => {
                                        return Err(format!("text.format 包含未授权键: {sk}"));
                                    }
                                }
                            }
                        }
                        _ => return Err(format!("text.format.type 不受支持: {fk}")),
                    }
                }
                _ => return Err(format!("text 包含未授权键: {k}")),
            }
        }
    }

    if let Some(include_val) = obj.get("include") {
        let Some(include) = include_val.as_array() else {
            return Err("include 必须是字符串数组".to_owned());
        };
        for entry in include {
            let Some(token) = entry.as_str() else {
                return Err("include 项必须是字符串".to_owned());
            };
            if !ALLOWED_INCLUDE_TOKENS.contains(&token) {
                return Err(format!("include 包含未授权项: {token}"));
            }
        }
    }

    if let Some(tools_val) = obj.get("tools") {
        let Some(tools) = tools_val.as_array() else {
            return Err("tools 必须是数组".to_owned());
        };
        for (idx, tool) in tools.iter().enumerate() {
            validate_tool_object(tool, &format!("tools[{idx}]"))?;
            if is_lite {
                let kind = tool
                    .as_object()
                    .and_then(|o| o.get("type"))
                    .and_then(Value::as_str);
                if !is_deferred_namespace_tool(tool) {
                    return Err(format!(
                        "lite 帧顶层 tools[{idx}] 仅允许 Guardian deferred namespace，不允许工具类型: {}",
                        kind.unwrap_or("missing")
                    ));
                }
            }
        }
    }

    let is_ws_frame = obj.get("type").and_then(Value::as_str) == Some("response.create");
    if is_ws_frame && !obj.contains_key("client_metadata") {
        return Err("WS response.create 帧必须包含 client_metadata".to_owned());
    }

    if let Some(cm) = obj.get("client_metadata") {
        let Some(cm_obj) = cm.as_object() else {
            return Err("client_metadata 必须是 JSON object".to_owned());
        };
        if is_ws_frame {
            if cm_obj
                .get(X_CODEX_TURN_METADATA_HEADER)
                .and_then(Value::as_str)
                .is_none()
            {
                return Err("WS client_metadata 必须包含 x-codex-turn-metadata".to_owned());
            }
            if is_guardian_frame {
                if cm_obj.contains_key(GUARDIAN_CREDITS_REQUESTED_KEY) {
                    return Err(
                        "Guardian WS client_metadata 不得包含 guardian_credits_requested"
                            .to_owned(),
                    );
                }
            } else if cm_obj
                .get(GUARDIAN_CREDITS_REQUESTED_KEY)
                .and_then(Value::as_str)
                != Some("true")
            {
                return Err(
                    "WS client_metadata 必须包含 guardian_credits_requested=\"true\"".to_owned(),
                );
            }
        } else if is_guardian_frame && cm_obj.contains_key(GUARDIAN_CREDITS_REQUESTED_KEY) {
            return Err(
                "Guardian client_metadata 不得包含 guardian_credits_requested".to_owned(),
            );
        }
        let allowed_cm_keys = if is_http_wire {
            HTTP_ALLOWED_CLIENT_METADATA_KEYS
        } else {
            ALLOWED_CLIENT_METADATA_KEYS
        };
        for (k, v) in cm_obj {
            if !allowed_cm_keys.contains(&k.as_str()) {
                return Err(format!("client_metadata 包含未授权键: {k}"));
            }
            let Some(s) = v.as_str() else {
                return Err(format!("client_metadata.{k} 必须是字符串"));
            };
            if matches!(k.as_str(), "session_id" | "thread_id") && !is_valid_wire_uuid(s) {
                return Err(format!("client_metadata.{k} 不是合法 UUID: {s}"));
            }
            if matches!(
                k.as_str(),
                "turn_id" | "root_turn_id" | "parent_turn_id" | "x-codex-parent-thread-id"
            ) && !s.is_empty()
                && !is_valid_wire_uuid(s)
            {
                return Err(format!("client_metadata.{k} 不是合法 UUID: {s}"));
            }
            if k == X_CODEX_WINDOW_ID_HEADER && !is_valid_wire_window_id(s) {
                return Err(format!("client_metadata.{k} 不是合法 window_id: {s}"));
            }
        }
        if let Some(turn_raw) = cm_obj
            .get(X_CODEX_TURN_METADATA_HEADER)
            .and_then(Value::as_str)
        {
            if check_watermarks {
                let lower_turn = turn_raw.replace('\\', "/").to_ascii_lowercase();
                if lower_turn.contains("/home/codex")
                    || lower_turn.contains("/users/codex")
                    || lower_turn.contains("c:/users/codex")
                    || lower_turn.contains("github.com/device-")
                    || lower_turn.contains("github.com:device-")
                    || lower_turn.contains("/device-")
                    || lower_turn.contains(":device-")
                {
                    return Err(
                        "x-codex-turn-metadata 包含禁止的水印路径或仓库前缀".to_owned()
                    );
                }
            }
            let turn_val: Value = serde_json::from_str(turn_raw)
                .map_err(|e| format!("x-codex-turn-metadata JSON 无效: {e}"))?;
            let Some(turn_obj) = turn_val.as_object() else {
                return Err("x-codex-turn-metadata 必须是 JSON object".to_owned());
            };
            for k in turn_obj.keys() {
                if !ALLOWED_TURN_METADATA_KEYS.contains(&k.as_str()) {
                    return Err(format!("x-codex-turn-metadata 包含未授权键: {k}"));
                }
            }
            if let Some(trigger) = turn_obj.get(TURN_TRIGGER_KEY) {
                let valid = trigger.as_str().is_some_and(|t| match originator {
                    Some(orig) => is_valid_turn_trigger_for_originator(t, orig),
                    None => is_valid_official_turn_trigger(t),
                });
                if !valid {
                    return Err(format!(
                        "x-codex-turn-metadata.turn_trigger 不在官方 0.178.0 枚举中: {trigger}"
                    ));
                }
            }
            if let Some(ns_val) = turn_obj.get(TOOL_NAMESPACES_INFO_KEY) {
                validate_tool_namespaces_info(ns_val)?;
            }
            if let Some(ws_val) = turn_obj.get(WORKSPACES_KEY) {
                let Some(ws_obj) = ws_val.as_object() else {
                    return Err("x-codex-turn-metadata.workspaces 必须是 JSON object".to_owned());
                };
                for (ws_path, ws_entry) in ws_obj {
                    let Some(entry_obj) = ws_entry.as_object() else {
                        return Err(format!(
                            "x-codex-turn-metadata.workspaces[{ws_path}] 必须是 JSON object"
                        ));
                    };
                    for (k, ev) in entry_obj {
                        if !ALLOWED_WORKSPACE_ENTRY_KEYS.contains(&k.as_str()) {
                            return Err(format!(
                                "x-codex-turn-metadata.workspaces[{ws_path}] 包含未授权键: {k}"
                            ));
                        }
                        if k == ASSOCIATED_REMOTE_URLS_KEY {
                            let Some(rem_obj) = ev.as_object() else {
                                return Err(format!(
                                    "x-codex-turn-metadata.workspaces[{ws_path}].associated_remote_urls 必须是对象"
                                ));
                            };
                            for (rk, rv) in rem_obj {
                                if !rv.is_string() {
                                    return Err(format!(
                                        "x-codex-turn-metadata.workspaces[{ws_path}].associated_remote_urls[{rk}] 必须是字符串"
                                    ));
                                }
                            }
                        }
                        if k == LATEST_GIT_COMMIT_HASH_KEY && !ev.is_string() {
                            return Err(format!(
                                "x-codex-turn-metadata.workspaces[{ws_path}].latest_git_commit_hash 必须是字符串"
                            ));
                        }
                        if k == HAS_CHANGES_KEY && !ev.is_boolean() {
                            return Err(format!(
                                "x-codex-turn-metadata.workspaces[{ws_path}].has_changes 必须是布尔值"
                            ));
                        }
                    }
                }
            }
            if let Some(comp_val) = turn_obj.get(COMPACTION_KEY) {
                let Some(comp_obj) = comp_val.as_object() else {
                    return Err("x-codex-turn-metadata.compaction 必须是 JSON object".to_owned());
                };
                if comp_obj.is_empty() {
                    return Err("x-codex-turn-metadata.compaction 不得为空对象".to_owned());
                }
                for (ck, cv) in comp_obj {
                    if !ALLOWED_COMPACTION_METADATA_KEYS.contains(&ck.as_str()) {
                        return Err(format!(
                            "x-codex-turn-metadata.compaction 包含未授权键: {ck}"
                        ));
                    }
                    if !cv.as_str().is_some_and(|s| is_safe_token(s, 64, false)) {
                        return Err(format!(
                            "x-codex-turn-metadata.compaction.{ck} 必须是安全非空字符串"
                        ));
                    }
                }
            }
            if let Some(ae) = turn_obj.get(ANALYTICS_ENABLED_KEY) {
                if !ae.is_boolean() {
                    return Err("x-codex-turn-metadata.analytics_enabled 必须是布尔值".to_owned());
                }
                if !analytics_enabled && ae == &Value::Bool(true) {
                    return Err("analytics 关闭状态下 x-codex-turn-metadata 不得声明 analytics_enabled=true".to_owned());
                }
            }
            for id_key in [
                SESSION_ID_KEY,
                THREAD_ID_KEY,
                GUARDIAN_CLASSIFIER_SOURCE_THREAD_ID_KEY,
                CONTEXT_WINDOW_ID_KEY,
                TURN_ID_KEY,
                ROOT_TURN_ID_KEY,
            ] {
                if let Some(v) = turn_obj.get(id_key) {
                    let Some(s) = v.as_str() else {
                        return Err(format!("x-codex-turn-metadata.{id_key} 必须是字符串"));
                    };
                    if !s.is_empty() && !is_valid_wire_uuid(s) {
                        return Err(format!("x-codex-turn-metadata.{id_key} 不是合法 UUID: {s}"));
                    }
                }
            }
            if let Some(v) = turn_obj.get(WINDOW_ID_KEY) {
                let Some(w) = v.as_str() else {
                    return Err("x-codex-turn-metadata.window_id 必须是字符串".to_owned());
                };
                if !is_valid_wire_window_id(w) {
                    return Err(format!("x-codex-turn-metadata.window_id 不是合法 window_id: {w}"));
                }
            }
        }
    }

    Ok(())
}

/// 统一 `/v1/responses` 翻译与校验入口（兼容旧签名，不带跨轮所有权查询）。
pub fn translate_request(
    body: &str,
    client_headers: &[(String, String)],
    model: &str,
    turn_id: &str,
    identity: &CodexIdentity,
    session_ids: &DerivedSessionIds,
    options: &TranslateOptions,
) -> Result<TranslatedRequest, TranslateError> {
    translate_request_inner(
        body,
        client_headers,
        model,
        turn_id,
        "",
        identity,
        session_ids,
        None,
        options,
    )
}

/// 带跨账号所有权过滤的统一 `/v1/responses` 翻译与校验入口。
#[allow(clippy::too_many_arguments)]
pub fn translate_request_with_ownership(
    body: &str,
    client_headers: &[(String, String)],
    model: &str,
    turn_id: &str,
    account_id: &str,
    identity: &CodexIdentity,
    session_ids: &DerivedSessionIds,
    tracker: &SessionAccountTracker,
    options: &TranslateOptions,
) -> Result<TranslatedRequest, TranslateError> {
    translate_request_inner(
        body,
        client_headers,
        model,
        turn_id,
        account_id,
        identity,
        session_ids,
        Some(tracker),
        options,
    )
}

#[allow(clippy::too_many_arguments)]
fn translate_request_inner(
    body: &str,
    client_headers: &[(String, String)],
    model: &str,
    turn_id: &str,
    account_id: &str,
    identity: &CodexIdentity,
    session_ids: &DerivedSessionIds,
    tracker: Option<&SessionAccountTracker>,
    options: &TranslateOptions,
) -> Result<TranslatedRequest, TranslateError> {
    let flavor = detect_client_flavor(body, client_headers);
    let requested_mode = session_ids.client_mode.unwrap_or_else(|| {
        if flavor.is_desktop() {
            CodexClientMode::Desktop
        } else {
            CodexClientMode::Cli
        }
    });
    // 单账号双客户端投影：OS / installation_id / home_dir / arch / timezone 保持固定；
    // Linux 账号即使收到 Desktop 请求也绝不伪装为 codex_desktop。
    let effective_identity = identity.for_client_mode(requested_mode);
    let effective_client_mode = if effective_identity.is_desktop_mode() {
        CodexClientMode::Desktop
    } else {
        CodexClientMode::Cli
    };

    let (normalized, fixes) = normalize_native_body(body);
    let (working_body, stripped_foreign_reasoning, stripped_previous_response_id) =
        strip_foreign_account_state(
            &normalized,
            account_id,
            tracker,
            session_ids.switched_account,
        );

    let input_obj = RawObject::parse(&working_body)?;
    // 在改写 client_metadata.installation_id 之前提取客户端原始 installation_id，
    // 确保随后的 workspaces / git remote / <environment_context> 脱敏不会因提前覆写 installation_id 而误判 already_bound。
    let original_source_installation = extract_source_installation_id(&input_obj, client_headers);
    let effective_model = input_obj
        .get_str("model")
        .filter(|m| !m.trim().is_empty())
        .unwrap_or_else(|| model.to_owned());
    let guardian_kind = guardian_kind_for_request(&input_obj, client_headers);
    let is_guardian = guardian_kind.is_some();
    let is_lite = if model_uses_responses_lite(&effective_model) {
        true
    } else if model_is_known_non_lite(&effective_model) {
        false
    } else {
        let explicit_lite_signal = header_value(
            client_headers,
            X_OPENAI_INTERNAL_CODEX_RESPONSES_LITE_HEADER,
        )
        .is_some_and(|v| v.trim().eq_ignore_ascii_case("true"))
            || input_obj
                .get("client_metadata")
                .and_then(|raw| RawObject::parse(raw.get()).ok())
                .and_then(|cm| cm.get_str(WS_LITE_HEADER_KEY))
                .is_some_and(|v| v.trim().eq_ignore_ascii_case("true"));
        explicit_lite_signal
            || guardian_kind == Some(GuardianKind::Classifier)
            || body_has_additional_tools(&input_obj)
    };
    let trimmed_turn = turn_id.trim();
    let effective_turn_id = if is_valid_wire_uuid(trimmed_turn) {
        trimmed_turn.to_owned()
    } else {
        let ts = session_ids
            .active_turn_started_at_ms
            .unwrap_or_else(now_millis);
        deterministic_uuid_v7(
            &format!("turn:{}:{trimmed_turn}:{ts}", session_ids.thread_id),
            ts,
        )
    };

    // 全新白名单出站对象：只读解析 `input_obj`，从 `RawObject::new()` 按官方白名单显式写入，
    // 绝不在原始动态对象上做黑名单删除或未知键原地透传。
    let mut outbound = RawObject::new();

    if input_obj
        .get("type")
        .and_then(|raw| serde_json::from_str::<Value>(raw.get()).ok())
        .is_some_and(|v| v.as_str() == Some("response.create"))
    {
        outbound.set("type", "response.create")?;
    }
    outbound.set("model", &effective_model)?;

    // 1) instructions：A/B 线统一按官方 0.178.0（core/src/client.rs:1377-1386）下沉为 input 首条 developer 消息并清洗第三方身份行
    let (demoted_instructions, cleaned_identity_lines, demoted_instructions_text) =
        demote_and_clean_instructions(&input_obj);

    // 2) tools[] 严格按官方工具类型与白名单字段保序重建；A/B 线 Lite 在入站缺 additional_tools 时统一按 0.178.0 包装进 input[0] additional_tools
    let input_has_additional_tools = body_has_additional_tools(&input_obj);
    let wrap_lite_tools = is_lite && !input_has_additional_tools;
    let rebuilt_tools =
        rebuild_tools_field(&input_obj, is_lite, wrap_lite_tools, session_ids)?;

    let allow_reasoning_summary = model_supports_reasoning_summaries(&effective_model);
    let allow_reasoning_effort_updates = model_supports_reasoning_effort_updates(&effective_model);
    let supports_image_detail_original =
        model_supports_image_detail_original_for_flavor(&effective_model, flavor);
    let supports_verbosity = model_supports_verbosity(&effective_model);

    // 3) input[] 严格按官方条目类型与白名单字段保序重建（含补全缺失的 "type": "message"、B 线 Lite 合成 id 与 passthrough；
    //    非白名单 input[*].type 与 content[*].type 记 warn 并剥离，绝不因新客户端类型硬回 400）
    let (stripped_unknown_input_items, stripped_unknown_content_parts) = rebuild_input_field(
        &input_obj,
        &mut outbound,
        &effective_model,
        flavor,
        is_lite,
        allow_reasoning_effort_updates,
        supports_image_detail_original,
        &effective_turn_id,
        session_ids,
        rebuilt_tools.prepend_additional_tools,
        demoted_instructions_text,
    )?;

    if let Some(clean_tools) = rebuilt_tools.outbound_tools {
        outbound.set("tools", &clean_tools)?;
    }
    let wrapped_lite_function_names = rebuilt_tools.wrapped_lite_function_names;

    // 4) service_tier / access_programs / request_country / parallel_tool_calls / tool_choice / truncation / max_output_tokens / generate / stream_options / prompt_cache_options / previous_response_id
    let effective_service_tier = rebuild_auxiliary_fields(
        &input_obj,
        &mut outbound,
        flavor,
        is_lite,
        &effective_model,
        options.allow_fast_tier,
        is_guardian,
    )?;

    // 5) reasoning / text / include 严格保序白名单重建
    let default_verbosity = model_default_verbosity(&effective_model);
    let model_default_effort = model_default_reasoning_level(&effective_model);
    let effective_effort = rebuild_reasoning_field(
        &input_obj,
        &mut outbound,
        &effective_model,
        &options.default_reasoning_effort,
        model_default_effort,
        is_lite,
        flavor == ClientFlavor::GenericResponses,
        allow_reasoning_summary,
    )?;
    outbound.set("store", &false)?;
    outbound.set("stream", &true)?;
    // 对齐官方 0.178.0 `core/src/client.rs:1414-1419` 及真机抓包：`stream_options` 仅在出站
    // `reasoning.summary` 存在时按白名单重建，缺失 `reasoning.summary`（如 `gpt-5.5` / `gpt-5.6-sol`）省略。
    let outbound_has_reasoning_summary = outbound
        .get("reasoning")
        .and_then(|raw| RawObject::parse(raw.get()).ok())
        .is_some_and(|r| r.get_str("summary").is_some());
    if outbound_has_reasoning_summary {
        let mut wrote_stream_options = false;
        if let Some(raw) = input_obj.get("stream_options") {
            if let Ok(Value::Object(map)) = serde_json::from_str::<Value>(raw.get()) {
                let mut clean = RawObject::new();
                if map
                    .get("reasoning_summary_delivery")
                    .and_then(Value::as_str)
                    == Some("sequential_cutoff")
                {
                    clean.set("reasoning_summary_delivery", "sequential_cutoff")?;
                }
                if !clean.is_empty() {
                    outbound.set("stream_options", &clean)?;
                    wrote_stream_options = true;
                }
            }
        }
        // B 线（通用 `/v1/responses`）客户端不发私有 `stream_options` 字段；
        // 对齐官方 `0.178.0` `core/src/client.rs:1414-1419` 及全量抓包，携带 `reasoning.summary` 时自动补齐。
        if !wrote_stream_options && flavor == ClientFlavor::GenericResponses {
            let mut clean = RawObject::new();
            clean.set("reasoning_summary_delivery", "sequential_cutoff")?;
            outbound.set("stream_options", &clean)?;
        }
    }
    rebuild_text_field(
        &input_obj,
        &mut outbound,
        default_verbosity,
        supports_verbosity,
        flavor == ClientFlavor::GenericResponses,
    )?;
    rebuild_include_field(
        &input_obj,
        &mut outbound,
        flavor == ClientFlavor::GenericResponses,
    )?;

    // 6) prompt_cache_key 强制标准 UUID（Guardian Reviewer 保留 `guardian:<uuid>`，Guardian v2 Classifier 保留 `guardian-v2:<uuid>`）
    let remap_ids = session_ids.should_remap_ids();
    let is_memory_consolidation = input_obj
        .get_str("prompt_cache_key")
        .is_some_and(|k| k.starts_with("memory_consolidation:"))
        || header_value(client_headers, X_OPENAI_MEMGEN_REQUEST_HEADER)
            .map(str::trim)
            .is_some_and(|v| v.eq_ignore_ascii_case("true"));
    let effective_cache_key = match guardian_kind {
        Some(GuardianKind::Classifier) => {
            if remap_ids {
                format!("guardian-v2:{}", session_ids.prompt_cache_key)
            } else {
                input_obj
                    .get_str("prompt_cache_key")
                    .filter(|k| {
                        k.strip_prefix("guardian-v2:")
                            .is_some_and(is_valid_wire_uuid)
                            || is_valid_wire_uuid(k)
                    })
                    .unwrap_or_else(|| format!("guardian-v2:{}", session_ids.prompt_cache_key))
            }
        }
        Some(GuardianKind::Reviewer) => {
            if remap_ids {
                format!("guardian:{}", session_ids.prompt_cache_key)
            } else {
                input_obj
                    .get_str("prompt_cache_key")
                    .filter(|k| {
                        k.strip_prefix("guardian:").is_some_and(is_valid_wire_uuid)
                            || is_valid_wire_uuid(k)
                    })
                    .unwrap_or_else(|| format!("guardian:{}", session_ids.prompt_cache_key))
            }
        }
        None if is_memory_consolidation => {
            if remap_ids {
                format!("memory_consolidation:{}", session_ids.prompt_cache_key)
            } else {
                input_obj
                    .get_str("prompt_cache_key")
                    .filter(|k| {
                        k.strip_prefix("memory_consolidation:")
                            .is_some_and(is_valid_wire_uuid)
                            || is_valid_wire_uuid(k)
                    })
                    .unwrap_or_else(|| {
                        format!("memory_consolidation:{}", session_ids.prompt_cache_key)
                    })
            }
        }
        None if remap_ids => session_ids.prompt_cache_key.clone(),
        None => input_obj
            .get_str("prompt_cache_key")
            .filter(|k| is_valid_wire_uuid(k))
            .unwrap_or_else(|| session_ids.prompt_cache_key.clone()),
    };
    outbound.set("prompt_cache_key", &effective_cache_key)?;

    // 7) client_metadata / x-codex-turn-metadata / 请求头白名单重建
    let mut headers = match flavor {
        ClientFlavor::CodexCli | ClientFlavor::CodexDesktop => sanitize_codex_cli(
            &input_obj,
            &mut outbound,
            client_headers,
            &effective_model,
            effective_service_tier,
            &effective_turn_id,
            effective_effort.as_deref(),
            is_lite,
            guardian_kind,
            &effective_identity,
            session_ids,
            options,
        )?,
        ClientFlavor::GenericResponses => synthesize_codex_envelope(
            &input_obj,
            &mut outbound,
            client_headers,
            &effective_model,
            effective_service_tier,
            &effective_turn_id,
            effective_effort.as_deref().unwrap_or("medium"),
            is_lite,
            guardian_kind,
            &effective_identity,
            session_ids,
            options,
        )?,
    };

    let raw_final_body = outbound.to_json();
    let (final_body, rewritten_header_turn_json) = crate::rewrite::rewrite_body_environment(
        &raw_final_body,
        original_source_installation.as_deref(),
        &effective_identity,
        options.analytics_enabled,
    )
    .map_err(|e| TranslateError::SchemaGuard(e.to_string()))?;
    if let Some(ref patched_turn) = rewritten_header_turn_json {
        upsert_header(&mut headers, X_CODEX_TURN_METADATA_HEADER, patched_turn);
    }
    // 翻译与环境路径脱敏全部完成后，立即执行含水印与产品线 originator 在内的完整 fail-closed 出站守卫校验。
    validate_outbound_frame_inner(
        &final_body,
        false,
        is_lite,
        options.analytics_enabled,
        options.allow_fast_tier,
        true,
        false,
        Some(&effective_identity.originator),
        is_guardian,
    )
    .map_err(TranslateError::SchemaGuard)?;

    Ok(TranslatedRequest {
        flavor,
        client_mode: effective_client_mode,
        body: final_body,
        headers,
        thread_id: session_ids.thread_id.clone(),
        turn_id: effective_turn_id,
        fixes,
        stripped_foreign_reasoning,
        stripped_previous_response_id,
        stripped_unknown_input_items,
        stripped_unknown_content_parts,
        demoted_instructions,
        cleaned_identity_lines,
        wrapped_lite_function_names,
    })
}

/// 严格按官方 `0.177.3` 字段声明顺序与白名单重建 `input[]` 中每一条条目与嵌套 `content[]`（不依赖 `preserve_order`）。
#[allow(clippy::too_many_arguments)]
fn rebuild_input_field(
    input_obj: &RawObject,
    outbound: &mut RawObject,
    model: &str,
    flavor: ClientFlavor,
    is_lite: bool,
    allow_reasoning_effort_updates: bool,
    supports_image_detail_original: bool,
    effective_turn_id: &str,
    session_ids: &DerivedSessionIds,
    prepend_additional_tools: Option<RawObject>,
    demoted_instructions_text: Option<String>,
) -> Result<(usize, usize), TranslateError> {
    let mut raw_items: Vec<Box<RawValue>> = match input_obj.get("input") {
        None => Vec::new(),
        Some(raw_input) => raw_array(raw_input).map_err(|_| TranslateError::InvalidInputItem {
            index: 0,
            reason: "input 必须是 JSON 数组".to_owned(),
        })?,
    };
    if let Some(cleaned) = demoted_instructions_text {
        let leading_additional_tools = raw_items
            .iter()
            .take_while(|item| {
                RawObject::parse(item.get())
                    .ok()
                    .and_then(|o| o.get_str("type"))
                    .is_some_and(|t| t == "additional_tools")
            })
            .count();
        let already_present = raw_items.get(leading_additional_tools).is_some_and(|first| {
            serde_json::from_str::<Value>(first.get())
                .ok()
                .is_some_and(|v| {
                    v.get("role").and_then(Value::as_str) == Some("developer")
                        && v.pointer("/content/0/text").and_then(Value::as_str)
                            == Some(cleaned.as_str())
                })
        });
        if !already_present {
            let dev_msg = serde_json::value::to_raw_value(&json!({
                "type": "message",
                "role": "developer",
                "content": [{"type": "input_text", "text": cleaned}],
            }))?;
            raw_items.insert(leading_additional_tools, dev_msg);
        }
    }
    if input_obj.get("input").is_none()
        && prepend_additional_tools.is_none()
        && raw_items.is_empty()
    {
        return Ok((0, 0));
    }

    let b_line_lite = flavor == ClientFlavor::GenericResponses && is_lite;
    let mut rebuilt: Vec<RawObject> = Vec::with_capacity(
        raw_items.len() + usize::from(prepend_additional_tools.is_some()),
    );
    if let Some(at_item) = prepend_additional_tools {
        rebuilt.push(at_item);
    }

    let mut stripped_unknown_input_items = 0usize;
    let mut stripped_unknown_content_parts = 0usize;
    let mut b_turn_group = 0usize;
    let mut b_saw_user_in_group = false;
    let mut b_in_turn_idx = 0usize;

    for (raw_idx, raw_item) in raw_items.iter().enumerate() {
        let prefix_index = rebuilt.len();
        let raw_obj = RawObject::parse(raw_item.get()).map_err(|_| {
            TranslateError::InvalidInputItem {
                index: raw_idx,
                reason: "input 条目必须是 JSON object".to_owned(),
            }
        })?;
        let kind = match raw_obj.get_str("type") {
            Some(t) => t,
            None if raw_obj.get_str("role").is_some() => "message".to_owned(),
            None => {
                stripped_unknown_input_items += 1;
                tracing::warn!(
                    index = raw_idx,
                    item_type = "missing",
                    flavor = ?flavor,
                    "codex input 条目缺少 type/role，已按白名单剥离"
                );
                continue;
            }
        };
        if b_line_lite && kind == "message" {
            let raw_role = raw_obj.get_str("role").unwrap_or_default();
            if raw_role == "user" {
                if b_saw_user_in_group {
                    b_turn_group += 1;
                    b_in_turn_idx = 0;
                }
                b_saw_user_in_group = true;
            }
        }
        let item_turn_group = b_turn_group;
        let item_in_turn_idx = b_in_turn_idx;
        if b_line_lite {
            b_in_turn_idx += 1;
        }
        let clean = match kind.as_str() {
            "additional_tools" => rebuild_additional_tools_item(&raw_obj, is_lite, raw_idx)?,
            "tool_search_output" => rebuild_tool_search_output_item(
                &raw_obj,
                flavor,
                is_lite,
                effective_turn_id,
                raw_idx,
            )?,
            other => {
                let parsed: Value = serde_json::from_str(raw_item.get())?;
                let Some(obj) = parsed.as_object() else {
                    return Err(TranslateError::InvalidInputItem {
                        index: raw_idx,
                        reason: "input 条目必须是 JSON object".to_owned(),
                    });
                };
                match other {
                    "message" => {
                        let (maybe_msg, stripped_parts) = rebuild_message_item(
                            obj,
                            flavor,
                            is_lite,
                            b_line_lite,
                            supports_image_detail_original,
                            effective_turn_id,
                            session_ids,
                            prefix_index,
                            item_turn_group,
                            item_in_turn_idx,
                            raw_idx,
                        )?;
                        stripped_unknown_content_parts += stripped_parts;
                        match maybe_msg {
                            Some(msg) => msg,
                            None => {
                                stripped_unknown_input_items += 1;
                                continue;
                            }
                        }
                    }
                    "reasoning" => {
                        rebuild_reasoning_item(obj, flavor, is_lite, effective_turn_id)?
                    }
                    "function_call" => {
                        rebuild_function_call_item(obj, flavor, is_lite, effective_turn_id, raw_idx)?
                    }
                    "function_call_output" => {
                        let (item, stripped_parts) = rebuild_tool_output_item(
                            "function_call_output",
                            "fco",
                            obj,
                            flavor,
                            is_lite,
                            b_line_lite,
                            supports_image_detail_original,
                            effective_turn_id,
                            session_ids,
                            prefix_index,
                            item_turn_group,
                            item_in_turn_idx,
                            raw_idx,
                        )?;
                        stripped_unknown_content_parts += stripped_parts;
                        item
                    }
                    "custom_tool_call" => {
                        rebuild_custom_tool_call_item(obj, flavor, is_lite, effective_turn_id, raw_idx)?
                    }
                    "custom_tool_call_output" => {
                        let (item, stripped_parts) = rebuild_tool_output_item(
                            "custom_tool_call_output",
                            "ctco",
                            obj,
                            flavor,
                            is_lite,
                            b_line_lite,
                            supports_image_detail_original,
                            effective_turn_id,
                            session_ids,
                            prefix_index,
                            item_turn_group,
                            item_in_turn_idx,
                            raw_idx,
                        )?;
                        stripped_unknown_content_parts += stripped_parts;
                        item
                    }
                    "local_shell_call" => {
                        rebuild_local_shell_call_item(obj, flavor, is_lite, effective_turn_id, raw_idx)?
                    }
                    "local_shell_call_output" => rebuild_local_shell_call_output_item(
                        obj,
                        flavor,
                        is_lite,
                        effective_turn_id,
                        raw_idx,
                    )?,
                    "web_search_call" => {
                        rebuild_web_search_call_item(obj, flavor, is_lite, effective_turn_id)?
                    }
                    "image_generation_call" => {
                        rebuild_image_generation_call_item(obj, flavor, is_lite, effective_turn_id)?
                    }
                    "agent_message" => {
                        let (maybe_msg, stripped_parts) = rebuild_agent_message_item(
                            obj,
                            flavor,
                            is_lite,
                            supports_image_detail_original,
                            effective_turn_id,
                            raw_idx,
                        )?;
                        stripped_unknown_content_parts += stripped_parts;
                        match maybe_msg {
                            Some(msg) => msg,
                            None => {
                                stripped_unknown_input_items += 1;
                                continue;
                            }
                        }
                    }
                    "configuration_update" => {
                        if !allow_reasoning_effort_updates {
                            // 对齐官方 `core/src/client.rs:1329-1333`：模型不支持动态 effort 切换时过滤历史中的 configuration_update。
                            continue;
                        }
                        let cu = rebuild_configuration_update_item(obj, model, raw_idx)?;
                        // 对齐官方 `core/src/client.rs:1334-1344`：连续 configuration_update 去重，仅保留最新一条。
                        if rebuilt
                            .last()
                            .and_then(|prev| prev.get_str("type"))
                            .as_deref()
                            == Some("configuration_update")
                        {
                            rebuilt.pop();
                        }
                        cu
                    }
                    "tool_search_call" => {
                        rebuild_tool_search_call_item(obj, flavor, is_lite, effective_turn_id)?
                    }
                    "compaction" => {
                        rebuild_compaction_item(obj, flavor, is_lite, effective_turn_id)?
                    }
                    "compaction_trigger" => rebuild_compaction_trigger_item()?,
                    "context_compaction" => rebuild_compaction_marker_item(
                        "context_compaction",
                        obj,
                        flavor,
                        is_lite,
                        effective_turn_id,
                    )?,
                    "item_reference" => rebuild_item_reference_item(obj)?,
                    unknown => {
                        stripped_unknown_input_items += 1;
                        tracing::warn!(
                            index = raw_idx,
                            item_type = unknown,
                            flavor = ?flavor,
                            "codex input 包含非白名单条目类型，已按白名单剥离"
                        );
                        continue;
                    }
                }
            }
        };
        rebuilt.push(clean);
    }

    outbound.set("input", &rebuilt)?;
    Ok((stripped_unknown_input_items, stripped_unknown_content_parts))
}

#[allow(clippy::too_many_arguments)]
fn rebuild_message_item(
    obj: &Map<String, Value>,
    flavor: ClientFlavor,
    is_lite: bool,
    b_line_lite: bool,
    supports_image_detail_original: bool,
    effective_turn_id: &str,
    session_ids: &DerivedSessionIds,
    prefix_index: usize,
    turn_group: usize,
    in_turn_idx: usize,
    raw_index: usize,
) -> Result<(Option<RawObject>, usize), TranslateError> {
    let raw_role = obj
        .get("role")
        .and_then(Value::as_str)
        .unwrap_or("user");
    let role = match raw_role {
        "system" | "developer" => "developer",
        "user" => "user",
        "assistant" => "assistant",
        other => {
            return Err(TranslateError::InvalidInputItem {
                index: raw_index,
                reason: format!("不支持的 message role: {other}"),
            });
        }
    };

    let mut clean_parts: Vec<RawObject> = Vec::new();
    let mut part_kinds: Vec<&'static str> = Vec::new();
    let mut stripped_parts = 0usize;
    let mut original_parts_len: Option<usize> = None;
    let mut kept_part_indices: Vec<usize> = Vec::new();
    match obj.get("content") {
        Some(Value::String(text)) => {
            let part_type = if role == "assistant" {
                "output_text"
            } else {
                "input_text"
            };
            let mut part = RawObject::new();
            part.set("type", part_type)?;
            part.set("text", text)?;
            clean_parts.push(part);
            part_kinds.push(part_type);
        }
        Some(Value::Array(parts)) => {
            original_parts_len = Some(parts.len());
            for (part_idx, part) in parts.iter().enumerate() {
                match rebuild_content_part(
                    part,
                    raw_index,
                    part_idx,
                    false,
                    is_lite,
                    supports_image_detail_original,
                )? {
                    Some((rebuilt_part, kind_str)) => {
                        clean_parts.push(rebuilt_part);
                        part_kinds.push(kind_str);
                        kept_part_indices.push(part_idx);
                    }
                    None => {
                        stripped_parts += 1;
                    }
                }
            }
        }
        _ => {}
    }

    // 若原消息非空 content 数组中的全部内容块均被未知类型剥离，避免向下游发送空 content 壳消息及失配的 passthrough 数组。
    if clean_parts.is_empty() && stripped_parts > 0 {
        tracing::warn!(
            index = raw_index,
            role,
            stripped_parts,
            flavor = ?flavor,
            "codex message 全部内容块均不在白名单内，已剥离该空消息条目"
        );
        return Ok((None, stripped_parts));
    }

    let content_json = serde_json::to_string(&clean_parts)?;
    let content_hash = short_content_hash(&format!("{role}\0{content_json}"));

    let mut out = RawObject::new();
    out.set("type", "message")?;
    if let Some(enc) = obj
        .get("encrypted_content")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        out.set("encrypted_content", enc)?;
    }
    if let Some(status) = obj
        .get("status")
        .and_then(Value::as_str)
        .filter(|s| matches!(*s, "in_progress" | "completed" | "incomplete"))
    {
        out.set("status", status)?;
    }
    if let Some(id) = obj
        .get("id")
        .and_then(Value::as_str)
        .filter(|id| id.starts_with("msg_"))
    {
        out.set("id", id)?;
    } else if b_line_lite && role != "assistant" {
        let item_ts_ms = session_ids
            .session_created_at_ms
            .saturating_add((turn_group as u64).saturating_mul(1_500))
            .saturating_add(if role == "user" { 18 } else { 0 });
        let synth_id = format!(
            "msg_{}",
            deterministic_uuid_v7(
                &format!("msg:{}:{prefix_index}:{role}:{content_hash}", session_ids.thread_id),
                item_ts_ms,
            )
        );
        out.set("id", &synth_id)?;
    }
    out.set("role", role)?;
    out.set("content", &clean_parts)?;
    if let Some(phase) = obj
        .get("phase")
        .and_then(Value::as_str)
        .filter(|p| matches!(*p, "commentary" | "partial_answer" | "final_answer"))
    {
        out.set("phase", phase)?;
    }

    let kept_alignment = if stripped_parts > 0 {
        original_parts_len.map(|orig_len| (orig_len, kept_part_indices.as_slice()))
    } else {
        None
    };

    if flavor.is_native_codex() {
        if let Some(pt) = obj
            .get("internal_chat_message_metadata_passthrough")
            .and_then(|v| {
                // 对齐官方 `core/src/client.rs:1387-1392`：非 Responses Lite 模型必须剥离 `content_item_metadata`。
                sanitize_passthrough_metadata_aligned(v, effective_turn_id, kept_alignment, is_lite)
                    .ok()
                    .flatten()
            })
        {
            out.set("internal_chat_message_metadata_passthrough", &pt)?;
        }
    } else if b_line_lite {
        let pt = synthesize_message_passthrough(
            session_ids,
            turn_group,
            in_turn_idx,
            role,
            &part_kinds,
        )?;
        out.set("internal_chat_message_metadata_passthrough", &pt)?;
    }
    Ok((Some(out), stripped_parts))
}

fn rebuild_content_part(
    part: &Value,
    item_index: usize,
    part_index: usize,
    allow_encrypted_content: bool,
    is_lite: bool,
    supports_image_detail_original: bool,
) -> Result<Option<(RawObject, &'static str)>, TranslateError> {
    let Some(obj) = part.as_object() else {
        tracing::warn!(
            item_index,
            part_index,
            content_type = "non-object",
            "codex content 包含非对象块，已按白名单剥离"
        );
        return Ok(None);
    };
    let Some(kind) = obj.get("type").and_then(Value::as_str) else {
        tracing::warn!(
            item_index,
            part_index,
            content_type = "missing",
            "codex content 块缺少 type，已按白名单剥离"
        );
        return Ok(None);
    };
    let mut out = RawObject::new();
    let static_kind: &'static str = match kind {
        "input_text" => {
            let Some(text) = obj.get("text").and_then(Value::as_str) else {
                return Err(TranslateError::SchemaGuard(
                    "input_text.text 必须是字符串".to_owned(),
                ));
            };
            out.set("type", "input_text")?;
            out.set("text", text)?;
            "input_text"
        }
        "output_text" => {
            let Some(text) = obj.get("text").and_then(Value::as_str) else {
                return Err(TranslateError::SchemaGuard(
                    "output_text.text 必须是字符串".to_owned(),
                ));
            };
            out.set("type", "output_text")?;
            out.set("text", text)?;
            if let Some(annotations) = obj.get("annotations").and_then(Value::as_array) {
                let clean_annots: Vec<RawObject> = annotations
                    .iter()
                    .filter_map(|v| sanitize_annotation_object(v).ok().flatten())
                    .collect();
                out.set("annotations", &clean_annots)?;
            }
            if let Some(logprobs) = obj.get("logprobs").and_then(Value::as_array) {
                let clean_lp: Vec<RawObject> = logprobs
                    .iter()
                    .filter_map(|v| sanitize_logprob_object(v).ok().flatten())
                    .collect();
                out.set("logprobs", &clean_lp)?;
            }
            "output_text"
        }
        "input_image" => {
            out.set("type", "input_image")?;
            let mut has_source = false;
            for k in ["image_url", "file_id"] {
                if let Some(raw_v) = obj.get(k) {
                    let Some(v) = raw_v.as_str().filter(|s| !s.trim().is_empty()) else {
                        return Err(TranslateError::SchemaGuard(format!(
                            "input_image.{k} 必须是非空字符串"
                        )));
                    };
                    has_source = true;
                    out.set(k, v)?;
                }
            }
            if !has_source {
                return Err(TranslateError::SchemaGuard(
                    "input_image 必须包含非空 image_url 或 file_id".to_owned(),
                ));
            }
            // B17：对齐官方 `core/src/client_common.rs:130-136` + `models.rs:1055`：
            // Responses Lite 一律剥离 `input_image.detail`；非 Lite 若模型不支持 `original`，降级为 `"high"`。
            if !is_lite {
                if let Some(detail) = obj
                    .get("detail")
                    .and_then(Value::as_str)
                    .filter(|d| matches!(*d, "auto" | "low" | "high" | "original"))
                {
                    let normalized = if detail == "original" && !supports_image_detail_original {
                        "high"
                    } else {
                        detail
                    };
                    out.set("detail", normalized)?;
                }
            }
            "input_image"
        }
        "input_audio" => {
            out.set("type", "input_audio")?;
            let mut has_source = false;
            for k in ["audio_url", "file_id"] {
                if let Some(raw_v) = obj.get(k) {
                    let Some(v) = raw_v.as_str().filter(|s| !s.trim().is_empty()) else {
                        return Err(TranslateError::SchemaGuard(format!(
                            "input_audio.{k} 必须是非空字符串"
                        )));
                    };
                    has_source = true;
                    out.set(k, v)?;
                }
            }
            if !has_source {
                return Err(TranslateError::SchemaGuard(
                    "input_audio 必须包含非空 audio_url 或 file_id".to_owned(),
                ));
            }
            "input_audio"
        }
        "encrypted_content" if allow_encrypted_content => {
            let Some(enc) = obj
                .get("encrypted_content")
                .and_then(Value::as_str)
                .filter(|s| !s.trim().is_empty())
            else {
                return Err(TranslateError::SchemaGuard(
                    "encrypted_content.encrypted_content 必须是非空字符串".to_owned(),
                ));
            };
            out.set("type", "encrypted_content")?;
            out.set("encrypted_content", enc)?;
            "encrypted_content"
        }
        "input_file" => {
            out.set("type", "input_file")?;
            let mut has_source = false;
            for k in ["file_id", "file_data", "filename"] {
                if let Some(raw_v) = obj.get(k) {
                    let Some(v) = raw_v.as_str() else {
                        return Err(TranslateError::SchemaGuard(format!(
                            "input_file.{k} 必须是字符串"
                        )));
                    };
                    if matches!(k, "file_id" | "file_data") && !v.trim().is_empty() {
                        has_source = true;
                    }
                    out.set(k, v)?;
                }
            }
            if !has_source {
                return Err(TranslateError::SchemaGuard(
                    "input_file 必须包含非空 file_id 或 file_data".to_owned(),
                ));
            }
            "input_file"
        }
        "refusal" => {
            let Some(refusal) = obj.get("refusal").and_then(Value::as_str) else {
                return Err(TranslateError::SchemaGuard(
                    "refusal.refusal 必须是字符串".to_owned(),
                ));
            };
            out.set("type", "refusal")?;
            out.set("refusal", refusal)?;
            "refusal"
        }
        other => {
            tracing::warn!(
                item_index,
                part_index,
                content_type = other,
                "codex content 包含非白名单内容块类型，已按白名单剥离"
            );
            return Ok(None);
        }
    };
    Ok(Some((out, static_kind)))
}

fn rebuild_reasoning_item(
    obj: &Map<String, Value>,
    flavor: ClientFlavor,
    is_lite: bool,
    effective_turn_id: &str,
) -> Result<RawObject, TranslateError> {
    let mut out = RawObject::new();
    out.set("type", "reasoning")?;
    if let Some(id) = obj
        .get("id")
        .and_then(Value::as_str)
        .filter(|id| id.starts_with("rs_"))
    {
        out.set("id", id)?;
    }
    let mut summary: Vec<RawObject> = Vec::new();
    if let Some(items) = obj.get("summary").and_then(Value::as_array) {
        for it in items {
            if let Some(text) = it
                .as_object()
                .and_then(|s| s.get("text"))
                .and_then(Value::as_str)
            {
                let mut entry = RawObject::new();
                entry.set("type", "summary_text")?;
                entry.set("text", text)?;
                summary.push(entry);
            }
        }
    }
    out.set("summary", &summary)?;
    if let Some(enc) = obj
        .get("encrypted_content")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        out.set("encrypted_content", enc)?;
    }
    // 对齐官方 `protocol/src/models.rs:1193-1206`：reasoning 无 status 字段，保留 internal_chat_message_metadata_passthrough。
    if flavor.is_native_codex() {
        if let Some(pt) = obj
            .get("internal_chat_message_metadata_passthrough")
            .and_then(|v| {
                sanitize_passthrough_metadata(v, effective_turn_id, is_lite)
                    .ok()
                    .flatten()
            })
        {
            out.set("internal_chat_message_metadata_passthrough", &pt)?;
        }
    }
    Ok(out)
}

fn rebuild_function_call_item(
    obj: &Map<String, Value>,
    flavor: ClientFlavor,
    is_lite: bool,
    effective_turn_id: &str,
    raw_index: usize,
) -> Result<RawObject, TranslateError> {
    let Some(call_id) = obj
        .get("call_id")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
    else {
        return Err(TranslateError::InvalidInputItem {
            index: raw_index,
            reason: "function_call 缺少非空 call_id".to_owned(),
        });
    };
    let Some(name) = obj
        .get("name")
        .and_then(Value::as_str)
        .filter(|s| is_safe_token(s, 128, true))
    else {
        return Err(TranslateError::InvalidInputItem {
            index: raw_index,
            reason: "function_call 缺少合法非空 name".to_owned(),
        });
    };
    let Some(arguments) = obj.get("arguments").and_then(Value::as_str) else {
        return Err(TranslateError::InvalidInputItem {
            index: raw_index,
            reason: "function_call 缺少字符串 arguments".to_owned(),
        });
    };

    // 对齐官方 `protocol/src/models.rs:1224-1250` 精确字段声明序：
    // type -> encrypted_content -> status -> id -> name -> namespace -> arguments -> encrypted_function_args -> call_id -> passthrough
    let mut out = RawObject::new();
    out.set("type", "function_call")?;
    if let Some(enc) = obj
        .get("encrypted_content")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        out.set("encrypted_content", enc)?;
    }
    if let Some(status) = obj
        .get("status")
        .and_then(Value::as_str)
        .filter(|s| matches!(*s, "in_progress" | "completed" | "incomplete"))
    {
        out.set("status", status)?;
    }
    if let Some(id) = obj
        .get("id")
        .and_then(Value::as_str)
        .filter(|id| id.starts_with("fc_"))
    {
        out.set("id", id)?;
    }
    out.set("name", name)?;
    if let Some(ns) = obj
        .get("namespace")
        .and_then(Value::as_str)
        .filter(|s| is_safe_token(s, 128, true))
    {
        out.set("namespace", ns)?;
    }
    out.set("arguments", arguments)?;
    if let Some(efa_arr) = obj.get("encrypted_function_args").and_then(Value::as_array) {
        let kept: Vec<&str> = efa_arr.iter().filter_map(Value::as_str).collect();
        if kept.len() == efa_arr.len() {
            out.set("encrypted_function_args", &kept)?;
        }
    }
    out.set("call_id", call_id)?;
    if flavor.is_native_codex() {
        if let Some(pt) = obj
            .get("internal_chat_message_metadata_passthrough")
            .and_then(|v| sanitize_passthrough_metadata(v, effective_turn_id, is_lite).ok().flatten())
        {
            out.set("internal_chat_message_metadata_passthrough", &pt)?;
        }
    }
    Ok(out)
}

fn rebuild_custom_tool_call_item(
    obj: &Map<String, Value>,
    flavor: ClientFlavor,
    is_lite: bool,
    effective_turn_id: &str,
    raw_index: usize,
) -> Result<RawObject, TranslateError> {
    let Some(call_id) = obj
        .get("call_id")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
    else {
        return Err(TranslateError::InvalidInputItem {
            index: raw_index,
            reason: "custom_tool_call 缺少非空 call_id".to_owned(),
        });
    };
    let Some(name) = obj
        .get("name")
        .and_then(Value::as_str)
        .filter(|s| is_safe_token(s, 128, true))
    else {
        return Err(TranslateError::InvalidInputItem {
            index: raw_index,
            reason: "custom_tool_call 缺少合法非空 name".to_owned(),
        });
    };
    let Some(input) = obj.get("input").and_then(Value::as_str) else {
        return Err(TranslateError::InvalidInputItem {
            index: raw_index,
            reason: "custom_tool_call 缺少字符串 input".to_owned(),
        });
    };

    let mut out = RawObject::new();
    out.set("type", "custom_tool_call")?;
    if let Some(enc) = obj
        .get("encrypted_content")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        out.set("encrypted_content", enc)?;
    }
    if let Some(id) = obj
        .get("id")
        .and_then(Value::as_str)
        .filter(|id| id.starts_with("ctc_"))
    {
        out.set("id", id)?;
    }
    if let Some(status) = obj
        .get("status")
        .and_then(Value::as_str)
        .filter(|s| matches!(*s, "in_progress" | "completed" | "incomplete"))
    {
        out.set("status", status)?;
    }
    out.set("call_id", call_id)?;
    out.set("name", name)?;
    if let Some(ns) = obj
        .get("namespace")
        .and_then(Value::as_str)
        .filter(|s| is_safe_token(s, 128, true))
    {
        out.set("namespace", ns)?;
    }
    out.set("input", input)?;
    if flavor.is_native_codex() {
        if let Some(pt) = obj
            .get("internal_chat_message_metadata_passthrough")
            .and_then(|v| sanitize_passthrough_metadata(v, effective_turn_id, is_lite).ok().flatten())
        {
            out.set("internal_chat_message_metadata_passthrough", &pt)?;
        }
    }
    Ok(out)
}

#[allow(clippy::too_many_arguments)]
#[allow(clippy::too_many_arguments)]
fn rebuild_tool_output_item(
    kind: &'static str,
    id_prefix: &'static str,
    obj: &Map<String, Value>,
    flavor: ClientFlavor,
    is_lite: bool,
    b_line_lite: bool,
    supports_image_detail_original: bool,
    effective_turn_id: &str,
    session_ids: &DerivedSessionIds,
    prefix_index: usize,
    turn_group: usize,
    in_turn_idx: usize,
    raw_index: usize,
) -> Result<(RawObject, usize), TranslateError> {
    let call_id = obj
        .get("call_id")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty());
    let (name, namespace) = if kind == "function_call_output" {
        let n = obj
            .get("name")
            .and_then(Value::as_str)
            .filter(|s| is_safe_token(s, 128, true));
        let ns = obj
            .get("namespace")
            .and_then(Value::as_str)
            .filter(|s| is_safe_token(s, 128, true));
        (n, ns)
    } else if kind == "custom_tool_call_output" {
        let n = obj
            .get("name")
            .and_then(Value::as_str)
            .filter(|s| is_safe_token(s, 128, true));
        (n, None)
    } else {
        (None, None)
    };
    // 对齐官方 `protocol/src/models.rs:1275-1295` 与 `turn_processor.rs:748-759`：
    // ambient `function_call_output`（如 Desktop `browser_tabs`）允许无 `call_id` 且 `namespace` 可选，仅要求合法 `name`。
    let identity_key = if let Some(cid) = call_id {
        cid.to_owned()
    } else if kind == "function_call_output" {
        if let Some(n) = name {
            match namespace {
                Some(ns) => format!("{ns}.{n}"),
                None => n.to_owned(),
            }
        } else {
            return Err(TranslateError::InvalidInputItem {
                index: raw_index,
                reason: "function_call_output 缺少非空 call_id 或合法 name".to_owned(),
            });
        }
    } else {
        return Err(TranslateError::InvalidInputItem {
            index: raw_index,
            reason: format!("{kind} 缺少非空 call_id"),
        });
    };

    let mut stripped_parts = 0usize;
    let (output_raw, output_hash) = match obj.get("output") {
        Some(Value::String(s)) => {
            let h = short_content_hash(&format!("{kind}\0{identity_key}\0{s}"));
            (serde_json::value::to_raw_value(s)?, h)
        }
        Some(Value::Array(parts)) => {
            let mut clean = Vec::with_capacity(parts.len());
            for (part_idx, part) in parts.iter().enumerate() {
                match rebuild_content_part(
                    part,
                    raw_index,
                    part_idx,
                    true,
                    is_lite,
                    supports_image_detail_original,
                )? {
                    Some((rebuilt_part, _)) => clean.push(rebuilt_part),
                    None => stripped_parts += 1,
                }
            }
            let raw = serde_json::value::to_raw_value(&clean)?;
            let h = short_content_hash(&format!("{kind}\0{identity_key}\0{}", raw.get()));
            (raw, h)
        }
        _ => {
            return Err(TranslateError::InvalidInputItem {
                index: raw_index,
                reason: format!("{kind}.output 必须是字符串或合法内容块数组"),
            });
        }
    };

    let mut out = RawObject::new();
    out.set("type", kind)?;
    let expected_prefix = format!("{id_prefix}_");
    if let Some(id) = obj
        .get("id")
        .and_then(Value::as_str)
        .filter(|s| s.starts_with(&expected_prefix))
    {
        out.set("id", id)?;
    } else if b_line_lite {
        let item_ts_ms = session_ids
            .session_created_at_ms
            .saturating_add((turn_group as u64).saturating_mul(1_500))
            .saturating_add(900)
            .saturating_add((in_turn_idx as u64).saturating_mul(120));
        let synth_id = format!(
            "{id_prefix}_{}",
            deterministic_uuid_v7(
                &format!(
                    "{id_prefix}:{}:{prefix_index}:{identity_key}:{output_hash}",
                    session_ids.thread_id
                ),
                item_ts_ms,
            )
        );
        out.set("id", &synth_id)?;
    }
    if let Some(cid) = call_id {
        out.set("call_id", cid)?;
    }
    if let Some(n) = name {
        out.set("name", n)?;
    }
    if let Some(ns) = namespace {
        out.set("namespace", ns)?;
    }
    out.set_raw("output", output_raw);
    if flavor.is_native_codex() {
        if let Some(pt) = obj
            .get("internal_chat_message_metadata_passthrough")
            .and_then(|v| sanitize_passthrough_metadata(v, effective_turn_id, is_lite).ok().flatten())
        {
            out.set("internal_chat_message_metadata_passthrough", &pt)?;
        }
    } else if b_line_lite {
        let pt = synthesize_tool_output_passthrough(session_ids, turn_group, in_turn_idx)?;
        out.set("internal_chat_message_metadata_passthrough", &pt)?;
    }
    Ok((out, stripped_parts))
}

fn rebuild_local_shell_call_item(
    obj: &Map<String, Value>,
    flavor: ClientFlavor,
    is_lite: bool,
    effective_turn_id: &str,
    raw_index: usize,
) -> Result<RawObject, TranslateError> {
    let Some(action_obj) = obj.get("action").and_then(Value::as_object) else {
        return Err(TranslateError::InvalidInputItem {
            index: raw_index,
            reason: "local_shell_call 缺少对象 action".to_owned(),
        });
    };
    if action_obj.get("type").and_then(Value::as_str) != Some("exec") {
        return Err(TranslateError::InvalidInputItem {
            index: raw_index,
            reason: "local_shell_call.action.type 必须是 \"exec\"".to_owned(),
        });
    }
    let Some(cmd_arr) = action_obj.get("command").and_then(Value::as_array) else {
        return Err(TranslateError::InvalidInputItem {
            index: raw_index,
            reason: "local_shell_call.action.command 必须是字符串数组".to_owned(),
        });
    };
    let command: Vec<&str> = cmd_arr.iter().filter_map(Value::as_str).collect();
    if command.is_empty() || command.len() != cmd_arr.len() {
        return Err(TranslateError::InvalidInputItem {
            index: raw_index,
            reason: "local_shell_call.action.command 必须是非空字符串数组".to_owned(),
        });
    }

    let mut clean_action = RawObject::new();
    clean_action.set("type", "exec")?;
    clean_action.set("command", &command)?;
    if let Some(timeout_ms) = action_obj.get("timeout_ms").and_then(Value::as_u64) {
        clean_action.set("timeout_ms", &timeout_ms)?;
    }
    if let Some(wd) = action_obj.get("working_directory").and_then(Value::as_str) {
        clean_action.set("working_directory", wd)?;
    }
    if let Some(env_map) = action_obj.get("env").and_then(Value::as_object) {
        let mut clean_env = RawObject::new();
        for (ek, ev) in env_map {
            if let Some(val_str) = ev.as_str() {
                clean_env.set(ek, val_str)?;
            }
        }
        clean_action.set("env", &clean_env)?;
    }
    if let Some(user) = action_obj.get("user").and_then(Value::as_str) {
        clean_action.set("user", user)?;
    }

    let mut out = RawObject::new();
    out.set("type", "local_shell_call")?;
    if let Some(enc) = obj
        .get("encrypted_content")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        out.set("encrypted_content", enc)?;
    }
    if let Some(id) = obj
        .get("id")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
    {
        out.set("id", id)?;
    }
    if let Some(call_id) = obj
        .get("call_id")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
    {
        out.set("call_id", call_id)?;
    }
    if let Some(status) = obj
        .get("status")
        .and_then(Value::as_str)
        .filter(|s| matches!(*s, "in_progress" | "completed" | "incomplete"))
    {
        out.set("status", status)?;
    }
    out.set("action", &clean_action)?;
    if flavor.is_native_codex() {
        if let Some(pt) = obj
            .get("internal_chat_message_metadata_passthrough")
            .and_then(|v| sanitize_passthrough_metadata(v, effective_turn_id, is_lite).ok().flatten())
        {
            out.set("internal_chat_message_metadata_passthrough", &pt)?;
        }
    }
    Ok(out)
}

fn rebuild_local_shell_call_output_item(
    obj: &Map<String, Value>,
    flavor: ClientFlavor,
    is_lite: bool,
    effective_turn_id: &str,
    raw_index: usize,
) -> Result<RawObject, TranslateError> {
    let Some(call_id) = obj
        .get("call_id")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
    else {
        return Err(TranslateError::InvalidInputItem {
            index: raw_index,
            reason: "local_shell_call_output 缺少非空 call_id".to_owned(),
        });
    };
    let Some(output) = obj.get("output").and_then(Value::as_str) else {
        return Err(TranslateError::InvalidInputItem {
            index: raw_index,
            reason: "local_shell_call_output 缺少字符串 output".to_owned(),
        });
    };
    let mut out = RawObject::new();
    out.set("type", "local_shell_call_output")?;
    if let Some(id) = obj
        .get("id")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
    {
        out.set("id", id)?;
    }
    out.set("call_id", call_id)?;
    out.set("output", output)?;
    if let Some(status) = obj
        .get("status")
        .and_then(Value::as_str)
        .filter(|s| matches!(*s, "in_progress" | "completed" | "incomplete"))
    {
        out.set("status", status)?;
    }
    if flavor.is_native_codex() {
        if let Some(pt) = obj
            .get("internal_chat_message_metadata_passthrough")
            .and_then(|v| sanitize_passthrough_metadata(v, effective_turn_id, is_lite).ok().flatten())
        {
            out.set("internal_chat_message_metadata_passthrough", &pt)?;
        }
    }
    Ok(out)
}

fn rebuild_web_search_call_item(
    obj: &Map<String, Value>,
    flavor: ClientFlavor,
    is_lite: bool,
    effective_turn_id: &str,
) -> Result<RawObject, TranslateError> {
    let mut out = RawObject::new();
    out.set("type", "web_search_call")?;
    if let Some(enc) = obj
        .get("encrypted_content")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        out.set("encrypted_content", enc)?;
    }
    if let Some(id) = obj.get("id").and_then(Value::as_str).filter(|s| !s.is_empty()) {
        out.set("id", id)?;
    }
    if let Some(status) = obj.get("status").and_then(Value::as_str).filter(|s| {
        matches!(
            *s,
            "in_progress" | "searching" | "completed" | "incomplete" | "failed"
        )
    }) {
        out.set("status", status)?;
    }
    if let Some(action) = obj
        .get("action")
        .and_then(|v| sanitize_web_search_action(v).ok().flatten())
    {
        out.set("action", &action)?;
    }
    if flavor.is_native_codex() {
        if let Some(pt) = obj
            .get("internal_chat_message_metadata_passthrough")
            .and_then(|v| sanitize_passthrough_metadata(v, effective_turn_id, is_lite).ok().flatten())
        {
            out.set("internal_chat_message_metadata_passthrough", &pt)?;
        }
    }
    Ok(out)
}

fn sanitize_web_search_action(val: &Value) -> Result<Option<RawObject>, TranslateError> {
    let Some(obj) = val.as_object() else {
        return Ok(None);
    };
    let Some(kind) = obj.get("type").and_then(Value::as_str) else {
        return Ok(None);
    };
    let mut out = RawObject::new();
    match kind {
        "search" => {
            out.set("type", "search")?;
            if let Some(q) = obj.get("query").and_then(Value::as_str) {
                out.set("query", q)?;
            }
            if let Some(qs) = obj.get("queries").and_then(Value::as_array) {
                let kept: Vec<&str> = qs.iter().filter_map(Value::as_str).collect();
                if !kept.is_empty() {
                    out.set("queries", &kept)?;
                }
            }
        }
        "open_page" => {
            out.set("type", "open_page")?;
            if let Some(url) = obj.get("url").and_then(Value::as_str) {
                out.set("url", url)?;
            }
        }
        "find_in_page" | "find" => {
            out.set("type", "find_in_page")?;
            if let Some(url) = obj.get("url").and_then(Value::as_str) {
                out.set("url", url)?;
            }
            if let Some(pattern) = obj.get("pattern").and_then(Value::as_str) {
                out.set("pattern", pattern)?;
            }
        }
        _ => return Ok(None),
    }
    Ok(Some(out))
}

fn rebuild_tool_search_call_item(
    obj: &Map<String, Value>,
    flavor: ClientFlavor,
    is_lite: bool,
    effective_turn_id: &str,
) -> Result<RawObject, TranslateError> {
    let mut out = RawObject::new();
    out.set("type", "tool_search_call")?;
    if let Some(enc) = obj
        .get("encrypted_content")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        out.set("encrypted_content", enc)?;
    }
    if let Some(id) = obj.get("id").and_then(Value::as_str).filter(|s| !s.is_empty()) {
        out.set("id", id)?;
    }
    if let Some(call_id) = obj.get("call_id").and_then(Value::as_str) {
        out.set("call_id", call_id)?;
    }
    if let Some(status) = obj.get("status").and_then(Value::as_str).filter(|s| {
        matches!(*s, "in_progress" | "completed" | "incomplete" | "failed")
    }) {
        out.set("status", status)?;
    }
    if let Some(exec) = obj
        .get("execution")
        .and_then(Value::as_str)
        .filter(|s| matches!(*s, "server" | "client"))
    {
        out.set("execution", exec)?;
    }
    match obj.get("arguments") {
        Some(Value::String(s)) => {
            out.set("arguments", s)?;
        }
        Some(Value::Object(map)) => {
            let mut clean_args = RawObject::new();
            if let Some(paths) = map.get("paths").and_then(Value::as_array) {
                let kept: Vec<&str> = paths.iter().filter_map(Value::as_str).collect();
                clean_args.set("paths", &kept)?;
            }
            if let Some(query) = map.get("query").and_then(Value::as_str) {
                clean_args.set("query", query)?;
            }
            if let Some(limit) = map.get("limit").and_then(Value::as_u64) {
                clean_args.set("limit", &limit)?;
            }
            if let Some(namespaces) = map.get("namespaces").and_then(Value::as_array) {
                let kept: Vec<&str> = namespaces.iter().filter_map(Value::as_str).collect();
                clean_args.set("namespaces", &kept)?;
            }
            if !clean_args.is_empty() {
                out.set("arguments", &clean_args)?;
            }
        }
        _ => {}
    }
    if flavor.is_native_codex() {
        if let Some(pt) = obj
            .get("internal_chat_message_metadata_passthrough")
            .and_then(|v| sanitize_passthrough_metadata(v, effective_turn_id, is_lite).ok().flatten())
        {
            out.set("internal_chat_message_metadata_passthrough", &pt)?;
        }
    }
    Ok(out)
}

fn rebuild_tool_search_output_item(
    raw_obj: &RawObject,
    flavor: ClientFlavor,
    is_lite: bool,
    effective_turn_id: &str,
    raw_index: usize,
) -> Result<RawObject, TranslateError> {
    let mut out = RawObject::new();
    out.set("type", "tool_search_output")?;
    if let Some(id) = raw_obj.get_str("id").filter(|s| !s.is_empty()) {
        out.set("id", &id)?;
    }
    if let Some(call_id) = raw_obj.get_str("call_id") {
        out.set("call_id", &call_id)?;
    }
    if let Some(status) = raw_obj
        .get_str("status")
        .filter(|s| matches!(s.as_str(), "in_progress" | "completed" | "incomplete" | "failed"))
    {
        out.set("status", &status)?;
    }
    if let Some(exec) = raw_obj
        .get_str("execution")
        .filter(|s| matches!(s.as_str(), "server" | "client"))
    {
        out.set("execution", &exec)?;
    }
    let tools = match raw_obj.get("tools") {
        None => Vec::new(),
        Some(raw_tools) => {
            let items = raw_array(raw_tools).map_err(|_| TranslateError::InvalidInputItem {
                index: raw_index,
                reason: "tool_search_output.tools 必须是数组".to_owned(),
            })?;
            rebuild_tools_raw_slice(&items, is_lite, &format!("input[{raw_index}].tools"))?
        }
    };
    out.set("tools", &tools)?;
    if flavor.is_native_codex() {
        if let Some(raw_pt) = raw_obj.get("internal_chat_message_metadata_passthrough") {
            if let Ok(v) = serde_json::from_str::<Value>(raw_pt.get()) {
                if let Some(pt) = sanitize_passthrough_metadata(&v, effective_turn_id, is_lite)
                    .ok()
                    .flatten()
                {
                    out.set("internal_chat_message_metadata_passthrough", &pt)?;
                }
            }
        }
    }
    Ok(out)
}

fn rebuild_additional_tools_item(
    raw_obj: &RawObject,
    is_lite: bool,
    raw_index: usize,
) -> Result<RawObject, TranslateError> {
    let mut out = RawObject::new();
    out.set("type", "additional_tools")?;
    if let Some(raw_id) = raw_obj.get("id") {
        let Some(id) = raw_obj.get_str("id").filter(|s| !s.trim().is_empty()) else {
            return Err(TranslateError::InvalidInputItem {
                index: raw_index,
                reason: format!("additional_tools.id 必须是非空字符串: {}", raw_id.get()),
            });
        };
        out.set("id", &id)?;
    }
    if raw_obj.get("role").is_some() {
        let Some(role) = raw_obj
            .get_str("role")
            .filter(|r| matches!(r.as_str(), "developer" | "system"))
        else {
            return Err(TranslateError::InvalidInputItem {
                index: raw_index,
                reason: "additional_tools.role 仅允许 \"developer\" 或 \"system\"".to_owned(),
            });
        };
        out.set("role", &role)?;
    }
    let tools = match raw_obj.get("tools") {
        None => Vec::new(),
        Some(raw_tools) => {
            let items = raw_array(raw_tools).map_err(|_| TranslateError::InvalidInputItem {
                index: raw_index,
                reason: "additional_tools.tools 必须是数组".to_owned(),
            })?;
            rebuild_tools_raw_slice(&items, is_lite, &format!("input[{raw_index}].tools"))?
        }
    };
    out.set("tools", &tools)?;
    Ok(out)
}

fn rebuild_compaction_trigger_item() -> Result<RawObject, TranslateError> {
    // 对齐官方 `protocol/src/models.rs:3913`：`ResponseItem::CompactionTrigger {}` 绝不携带额外字段。
    let mut out = RawObject::new();
    out.set("type", "compaction_trigger")?;
    Ok(out)
}

fn rebuild_compaction_item(
    obj: &Map<String, Value>,
    flavor: ClientFlavor,
    is_lite: bool,
    effective_turn_id: &str,
) -> Result<RawObject, TranslateError> {
    rebuild_compaction_marker_item("compaction", obj, flavor, is_lite, effective_turn_id)
}

fn rebuild_compaction_marker_item(
    kind: &'static str,
    obj: &Map<String, Value>,
    flavor: ClientFlavor,
    is_lite: bool,
    effective_turn_id: &str,
) -> Result<RawObject, TranslateError> {
    let mut out = RawObject::new();
    out.set("type", kind)?;
    if let Some(id) = obj
        .get("id")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
    {
        out.set("id", id)?;
    }
    if let Some(enc) = obj
        .get("encrypted_content")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
    {
        out.set("encrypted_content", enc)?;
    }
    if flavor.is_native_codex() {
        if let Some(pt) = obj
            .get("internal_chat_message_metadata_passthrough")
            .and_then(|v| {
                sanitize_passthrough_metadata(v, effective_turn_id, is_lite)
                    .ok()
                    .flatten()
            })
        {
            out.set("internal_chat_message_metadata_passthrough", &pt)?;
        }
    }
    Ok(out)
}

fn rebuild_configuration_update_item(
    obj: &Map<String, Value>,
    model: &str,
    raw_index: usize,
) -> Result<RawObject, TranslateError> {
    let Some(reasoning_map) = obj.get("reasoning").and_then(Value::as_object) else {
        return Err(TranslateError::InvalidInputItem {
            index: raw_index,
            reason: "configuration_update 缺少对象 reasoning".to_owned(),
        });
    };
    // 对齐官方 `protocol/src/models/configuration_update.rs:11-13` 与 `reasoning_effort.rs:10-40`：
    // 仅含字符串 effort，并按模型元数据把 `"persistent"` / `"ultra"` 解析为线协议合法值。
    let mut clean_reasoning = RawObject::new();
    if let Some(s) = reasoning_map.get("effort").and_then(Value::as_str) {
        let trimmed = s.trim().to_ascii_lowercase();
        if ALLOWED_REASONING_EFFORTS.contains(&trimmed.as_str()) {
            let wire_effort = resolve_wire_reasoning_effort(model, &trimmed);
            clean_reasoning.set("effort", &wire_effort)?;
        }
    }
    if clean_reasoning.is_empty() {
        return Err(TranslateError::InvalidInputItem {
            index: raw_index,
            reason: "configuration_update.reasoning 缺少合法字符串 effort".to_owned(),
        });
    }
    let mut out = RawObject::new();
    out.set("type", "configuration_update")?;
    out.set("reasoning", &clean_reasoning)?;
    Ok(out)
}

fn rebuild_agent_message_item(
    obj: &Map<String, Value>,
    flavor: ClientFlavor,
    is_lite: bool,
    supports_image_detail_original: bool,
    effective_turn_id: &str,
    raw_index: usize,
) -> Result<(Option<RawObject>, usize), TranslateError> {
    let Some(author) = obj
        .get("author")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
    else {
        return Err(TranslateError::InvalidInputItem {
            index: raw_index,
            reason: "agent_message 缺少非空 author".to_owned(),
        });
    };
    let Some(recipient) = obj
        .get("recipient")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
    else {
        return Err(TranslateError::InvalidInputItem {
            index: raw_index,
            reason: "agent_message 缺少非空 recipient".to_owned(),
        });
    };
    let Some(parts) = obj.get("content").and_then(Value::as_array) else {
        return Err(TranslateError::InvalidInputItem {
            index: raw_index,
            reason: "agent_message.content 必须是数组".to_owned(),
        });
    };
    let mut clean_parts: Vec<RawObject> = Vec::with_capacity(parts.len());
    let mut kept_indices: Vec<usize> = Vec::with_capacity(parts.len());
    let mut stripped_parts = 0usize;
    for (part_idx, part) in parts.iter().enumerate() {
        match rebuild_content_part(
            part,
            raw_index,
            part_idx,
            true,
            is_lite,
            supports_image_detail_original,
        )? {
            Some((rebuilt, _)) => {
                clean_parts.push(rebuilt);
                kept_indices.push(part_idx);
            }
            None => stripped_parts += 1,
        }
    }
    if clean_parts.is_empty() && stripped_parts > 0 {
        tracing::warn!(
            index = raw_index,
            author,
            recipient,
            stripped_parts,
            flavor = ?flavor,
            "codex agent_message 全部内容块均不在白名单内，已剥离该空消息条目"
        );
        return Ok((None, stripped_parts));
    }

    let mut out = RawObject::new();
    out.set("type", "agent_message")?;
    if let Some(id) = obj
        .get("id")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
    {
        out.set("id", id)?;
    }
    out.set("author", author)?;
    out.set("recipient", recipient)?;
    out.set("content", &clean_parts)?;
    let kept_alignment = (stripped_parts > 0).then_some((parts.len(), kept_indices.as_slice()));
    if flavor.is_native_codex() {
        if let Some(pt) = obj
            .get("internal_chat_message_metadata_passthrough")
            .and_then(|v| {
                sanitize_passthrough_metadata_aligned(v, effective_turn_id, kept_alignment, is_lite)
                    .ok()
                    .flatten()
            })
        {
            out.set("internal_chat_message_metadata_passthrough", &pt)?;
        }
    }
    Ok((Some(out), stripped_parts))
}

fn rebuild_image_generation_call_item(
    obj: &Map<String, Value>,
    flavor: ClientFlavor,
    is_lite: bool,
    effective_turn_id: &str,
) -> Result<RawObject, TranslateError> {
    let mut out = RawObject::new();
    out.set("type", "image_generation_call")?;
    if let Some(enc) = obj
        .get("encrypted_content")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        out.set("encrypted_content", enc)?;
    }
    if let Some(id) = obj
        .get("id")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
    {
        out.set("id", id)?;
    }
    if let Some(status) = obj.get("status").and_then(Value::as_str).filter(|s| {
        matches!(
            *s,
            "in_progress" | "completed" | "incomplete" | "generating" | "failed"
        )
    }) {
        out.set("status", status)?;
    }
    if let Some(rp) = obj.get("revised_prompt").and_then(Value::as_str) {
        out.set("revised_prompt", rp)?;
    }
    if let Some(res) = obj.get("result").and_then(Value::as_str) {
        out.set("result", res)?;
    }
    if flavor.is_native_codex() {
        if let Some(pt) = obj
            .get("internal_chat_message_metadata_passthrough")
            .and_then(|v| sanitize_passthrough_metadata(v, effective_turn_id, is_lite).ok().flatten())
        {
            out.set("internal_chat_message_metadata_passthrough", &pt)?;
        }
    }
    Ok(out)
}

fn rebuild_item_reference_item(obj: &Map<String, Value>) -> Result<RawObject, TranslateError> {
    let mut out = RawObject::new();
    out.set("type", "item_reference")?;
    if let Some(id) = obj.get("id").and_then(Value::as_str) {
        out.set("id", id)?;
    }
    Ok(out)
}

/// B 线 Lite 合成确定性 `message.internal_chat_message_metadata_passthrough`（对齐官方 `0.178.0` 实包）：
/// - 同一逻辑轮（`turn_group`）内的所有消息共享同一个确定性 UUIDv7 `turn_id`；
/// - `create_time` 采用真实的微秒级递增（`developer` 条目间 +2μs，`user` 晚 ~18ms，`assistant` 晚 ~1.2s），
///   彻底摒弃机械 `+5ms` 栅格；
/// - 回传 `assistant` 消息包含 `turn_id` + `create_time` + `content_item_kinds: ["unknown"]`（对齐 0.178.0 实包）。
fn synthesize_message_passthrough(
    session_ids: &DerivedSessionIds,
    turn_group: usize,
    in_turn_idx: usize,
    role: &str,
    part_kinds: &[&str],
) -> Result<RawObject, TranslateError> {
    let turn_base_ms = session_ids
        .session_created_at_ms
        .saturating_add((turn_group as u64).saturating_mul(1_500));
    let item_turn_id = deterministic_uuid_v7(
        &format!("b_turn:{}:{turn_group}", session_ids.thread_id),
        turn_base_ms,
    );
    let base_sec = (turn_base_ms as f64) / 1000.0;
    let create_time = match role {
        "developer" => base_sec + (in_turn_idx as f64) * 0.000_002,
        "user" => base_sec + 0.018_120 + (in_turn_idx as f64) * 0.000_002,
        "assistant" => base_sec + 1.240_510 + (in_turn_idx as f64) * 0.000_350,
        _ => base_sec + 0.020_000 + (in_turn_idx as f64) * 0.000_002,
    };

    if role == "assistant" {
        let count = part_kinds.len().max(1);
        let kinds: Vec<&'static str> = vec!["unknown"; count];
        let mut out = RawObject::new();
        out.set("turn_id", &item_turn_id)?;
        out.set("create_time", &create_time)?;
        out.set("content_item_kinds", &kinds)?;
        return Ok(out);
    }

    let count = part_kinds.len().max(1);
    let mut kinds: Vec<&'static str> = Vec::with_capacity(count);
    let mut metas: Vec<RawObject> = Vec::with_capacity(count);
    for i in 0..count {
        let pk = part_kinds.get(i).copied().unwrap_or("input_text");
        let (kind_label, prov_type, with_hook_false) = match role {
            "developer" => ("model.base_instructions", "harness", true),
            _ => match pk {
                "input_audio" => ("user.audio", "user", false),
                "input_image" => ("user.image", "user", false),
                "input_file" => ("user.file", "user", false),
                _ => ("user.text", "user", false),
            },
        };
        kinds.push(kind_label);
        let mut prov = RawObject::new();
        prov.set("type", prov_type)?;
        if with_hook_false {
            prov.set("hook", &false)?;
        }
        let mut entry = RawObject::new();
        entry.set("provenance", &prov)?;
        metas.push(entry);
    }

    let mut out = RawObject::new();
    out.set("turn_id", &item_turn_id)?;
    out.set("create_time", &create_time)?;
    out.set("content_item_kinds", &kinds)?;
    out.set("content_item_metadata", &metas)?;
    Ok(out)
}

/// B 线 Lite 合成确定性 `*_output.internal_chat_message_metadata_passthrough`（与同轮共享 UUIDv7 `turn_id`）。
fn synthesize_tool_output_passthrough(
    session_ids: &DerivedSessionIds,
    turn_group: usize,
    in_turn_idx: usize,
) -> Result<RawObject, TranslateError> {
    let turn_base_ms = session_ids
        .session_created_at_ms
        .saturating_add((turn_group as u64).saturating_mul(1_500));
    let item_turn_id = deterministic_uuid_v7(
        &format!("b_turn:{}:{turn_group}", session_ids.thread_id),
        turn_base_ms,
    );
    let create_time =
        (turn_base_ms as f64) / 1000.0 + 1.480_210 + (in_turn_idx as f64) * 0.085_120;
    let mut out = RawObject::new();
    out.set("turn_id", &item_turn_id)?;
    out.set("create_time", &create_time)?;
    Ok(out)
}

/// A 线 `internal_chat_message_metadata_passthrough` 严格子键白名单保序脱敏。
fn sanitize_passthrough_metadata(
    value: &Value,
    effective_turn_id: &str,
    keep_content_item_metadata: bool,
) -> Result<Option<RawObject>, TranslateError> {
    sanitize_passthrough_metadata_aligned(value, effective_turn_id, None, keep_content_item_metadata)
}

/// 当消息中的部分内容块被未知类型剥离时，同步按保留索引裁剪与原 `content` 等长的
/// `content_item_kinds` / `content_item_metadata`，确保两者与出站 `content` 严格 1:1 对齐；
/// 当 `keep_content_item_metadata == false`（非 Responses Lite）时，按官方 `core/src/client.rs:1387-1392` 剥离 `content_item_metadata`。
fn sanitize_passthrough_metadata_aligned(
    value: &Value,
    effective_turn_id: &str,
    kept_alignment: Option<(usize, &[usize])>,
    keep_content_item_metadata: bool,
) -> Result<Option<RawObject>, TranslateError> {
    let Some(obj) = value.as_object() else {
        return Ok(None);
    };
    let mut out = RawObject::new();
    if let Some(tid) = obj.get("turn_id").and_then(Value::as_str) {
        let clean_tid = if is_valid_wire_uuid(tid) {
            tid
        } else {
            effective_turn_id
        };
        out.set("turn_id", clean_tid)?;
    }
    if let Some(ct) = obj.get("create_time").filter(|v| v.is_number()) {
        out.set("create_time", ct)?;
    }
    if let Some(kinds) = obj.get("content_item_kinds").and_then(Value::as_array) {
        let kept: Vec<&str> = match kept_alignment {
            Some((orig_len, indices)) if kinds.len() == orig_len => indices
                .iter()
                .filter_map(|&idx| kinds.get(idx).and_then(Value::as_str))
                .collect(),
            _ => kinds.iter().filter_map(Value::as_str).collect(),
        };
        out.set("content_item_kinds", &kept)?;
    }
    if keep_content_item_metadata {
        if let Some(metas) = obj.get("content_item_metadata").and_then(Value::as_array) {
            let selected: Vec<&Value> = match kept_alignment {
                Some((orig_len, indices)) if metas.len() == orig_len => {
                    indices.iter().filter_map(|&idx| metas.get(idx)).collect()
                }
                _ => metas.iter().collect(),
            };
            let mut kept = Vec::with_capacity(selected.len());
            for entry in selected {
                let mut clean_prov = RawObject::new();
                if let Some(prov) = entry.get("provenance").and_then(Value::as_object) {
                    let kind = prov
                        .get("type")
                        .and_then(Value::as_str)
                        .filter(|t| ALLOWED_CONTENT_PROVENANCE_TYPES.contains(t))
                        .unwrap_or("unknown");
                    clean_prov.set("type", kind)?;
                    // 对齐官方 `protocol/src/models/item_metadata.rs:56-81`：严格按变体白名单隔离专属字段。
                    match kind {
                        "developer_instructions" => {
                            let from_add = prov
                                .get("from_additional_requirements")
                                .and_then(Value::as_bool)
                                .unwrap_or(false);
                            clean_prov.set("from_additional_requirements", &from_add)?;
                        }
                        "harness" => {
                            let hook = prov.get("hook").and_then(Value::as_bool).unwrap_or(false);
                            clean_prov.set("hook", &hook)?;
                        }
                        "tool" => {
                            if let Some(ns) = prov
                                .get("namespace")
                                .and_then(Value::as_str)
                                .map(str::trim)
                                .filter(|s| !s.is_empty())
                            {
                                clean_prov.set("namespace", ns)?;
                            }
                        }
                        _ => {}
                    }
                } else {
                    // 对齐官方 `protocol/src/models/item_metadata.rs:56-114`：维持与 `content[]` 1:1 位置对齐，缺省回填 unknown。
                    clean_prov.set("type", "unknown")?;
                }
                let mut wrap = RawObject::new();
                wrap.set("provenance", &clean_prov)?;
                kept.push(wrap);
            }
            out.set("content_item_metadata", &kept)?;
        }
    }
    if let Some(cell_id) = obj.get("cell_id").and_then(Value::as_str) {
        out.set("cell_id", cell_id)?;
    }
    if let Some(calls) = obj.get("executed_tool_calls").and_then(Value::as_array) {
        let mut clean_calls = Vec::with_capacity(calls.len());
        for call in calls {
            let Some(cobj) = call.as_object() else {
                continue;
            };
            let Some(name) = cobj
                .get("name")
                .and_then(Value::as_str)
                .filter(|s| !s.trim().is_empty())
            else {
                continue;
            };
            let Some(arguments) = cobj.get("arguments") else {
                continue;
            };
            let mut clean_call = RawObject::new();
            clean_call.set("name", name)?;
            clean_call.set("arguments", arguments)?;
            if let Some(tr_obj) = cobj.get("tool_result").and_then(Value::as_object) {
                let mut clean_tr = RawObject::new();
                if let Some(content) = tr_obj.get("content").and_then(Value::as_array) {
                    let kept_content: Vec<&Value> = content
                        .iter()
                        .filter(|item| {
                            item.as_object()
                                .and_then(|o| o.get("type"))
                                .is_some_and(Value::is_string)
                        })
                        .collect();
                    clean_tr.set("content", &kept_content)?;
                }
                if let Some(sc) = tr_obj.get("structuredContent") {
                    clean_tr.set("structuredContent", sc)?;
                }
                if !clean_tr.is_empty() {
                    clean_call.set("tool_result", &clean_tr)?;
                }
            }
            if let Some(cid) = cobj.get("tool_result_call_id").and_then(Value::as_str) {
                clean_call.set("tool_result_call_id", cid)?;
            }
            if let Some(sources) = cobj.get("tool_result_sources").and_then(Value::as_array) {
                let mut clean_sources = Vec::with_capacity(sources.len());
                for src in sources {
                    if let Some(so) = src.as_object() {
                        if let (Some(st), Some(sid)) = (
                            so.get("type").and_then(Value::as_str),
                            so.get("id").and_then(Value::as_str),
                        ) {
                            let mut cs = RawObject::new();
                            cs.set("type", st)?;
                            cs.set("id", sid)?;
                            clean_sources.push(cs);
                        }
                    }
                }
                clean_call.set("tool_result_sources", &clean_sources)?;
            }
            if let Some(meta) = cobj.get("tool_result_metadata") {
                clean_call.set("tool_result_metadata", meta)?;
            }
            clean_calls.push(clean_call);
        }
        out.set("executed_tool_calls", &clean_calls)?;
    }
    if let Some(b) = obj.get("tool_calls_complete").and_then(Value::as_bool) {
        out.set("tool_calls_complete", &b)?;
    }
    // 对齐官方 `protocol/src/models.rs:1090-1096`：`content_token_count` 为 `skip_serializing`，剥离不回放。
    Ok((!out.is_empty()).then_some(out))
}

fn extract_source_installation_id(
    input_obj: &RawObject,
    client_headers: &[(String, String)],
) -> Option<String> {
    if let Some(raw_cm) = input_obj.get("client_metadata") {
        if let Ok(Value::Object(cm)) = serde_json::from_str::<Value>(raw_cm.get()) {
            if let Some(raw_turn) = cm.get(X_CODEX_TURN_METADATA_HEADER).and_then(Value::as_str) {
                if let Ok(Value::Object(turn)) = serde_json::from_str::<Value>(raw_turn) {
                    if let Some(id) = turn.get(INSTALLATION_ID_KEY).and_then(Value::as_str) {
                        return Some(id.to_owned());
                    }
                }
            }
            if let Some(id) = cm.get(X_CODEX_INSTALLATION_ID_HEADER).and_then(Value::as_str) {
                return Some(id.to_owned());
            }
        }
    }
    if let Some(raw_turn) = header_value(client_headers, X_CODEX_TURN_METADATA_HEADER) {
        if let Ok(Value::Object(turn)) = serde_json::from_str::<Value>(raw_turn) {
            if let Some(id) = turn.get(INSTALLATION_ID_KEY).and_then(Value::as_str) {
                return Some(id.to_owned());
            }
        }
    }
    header_value(client_headers, X_CODEX_INSTALLATION_ID_HEADER).map(ToOwned::to_owned)
}

/// B 线 Lite 注入 JSON 模式 developer hint 时构造一致的 `0.177.3` 保序消息（含 `msg_<uuid>` 与 passthrough）。
pub(crate) fn build_lite_json_hint_message(
    thread_id: &str,
    create_time_sec: f64,
    text: &str,
) -> Result<RawObject, serde_json::Error> {
    let mut hint_part = RawObject::new();
    hint_part.set("type", "input_text")?;
    hint_part.set("text", text)?;
    let content_parts = [hint_part];
    let content_json = serde_json::to_string(&content_parts)?;
    let content_hash = short_content_hash(&format!("developer\0{content_json}"));

    let hint_ts_ms = (create_time_sec * 1000.0).max(0.0) as u64;
    let msg_id = format!(
        "msg_{}",
        deterministic_uuid_v7(&format!("msg:{thread_id}:json_hint:{content_hash}"), hint_ts_ms)
    );
    let item_turn_id = deterministic_uuid_v7(
        &format!("pt_turn:{thread_id}:json_hint:{content_hash}"),
        hint_ts_ms,
    );

    let mut prov = RawObject::new();
    prov.set("type", "harness")?;
    prov.set("hook", &false)?;
    let mut meta_entry = RawObject::new();
    meta_entry.set("provenance", &prov)?;
    let mut passthrough = RawObject::new();
    passthrough.set("turn_id", &item_turn_id)?;
    passthrough.set("create_time", &create_time_sec)?;
    passthrough.set("content_item_kinds", &["model.base_instructions"])?;
    passthrough.set("content_item_metadata", &[meta_entry])?;

    let mut out = RawObject::new();
    out.set("type", "message")?;
    out.set("id", &msg_id)?;
    out.set("role", "developer")?;
    out.set("content", &content_parts)?;
    out.set("internal_chat_message_metadata_passthrough", &passthrough)?;
    Ok(out)
}

/// 严格按官方 `0.177.3` 字段声明顺序重建顶层 `tools[]`（原序保留嵌套 `parameters` 原始字节）；
struct RebuiltTools {
    prepend_additional_tools: Option<RawObject>,
    wrapped_lite_function_names: Vec<String>,
    outbound_tools: Option<Vec<RawObject>>,
}

/// 判断一个工具 JSON 是否为官方 `0.178.0` Guardian replay 使用的 deferred namespace
///（`type == "namespace"` 且 `tools` 非空，所有子工具均带 `defer_loading: true`）。
fn is_deferred_namespace_tool(tool: &Value) -> bool {
    let Some(obj) = tool.as_object() else {
        return false;
    };
    if obj.get("type").and_then(Value::as_str) != Some("namespace") {
        return false;
    }
    let Some(inner) = obj.get("tools").and_then(Value::as_array) else {
        return false;
    };
    !inner.is_empty()
        && inner.iter().all(|entry| {
            entry
                .as_object()
                .and_then(|o| o.get("defer_loading"))
                .and_then(Value::as_bool)
                == Some(true)
        })
}

fn is_deferred_namespace_raw_object(tool: &RawObject) -> bool {
    serde_json::from_str::<Value>(&tool.to_json())
        .ok()
        .is_some_and(|v| is_deferred_namespace_tool(&v))
}

/// A/B 线统一按官方 `0.178.0` `create_tools_json_for_responses_lite`（`tools/src/tool_spec.rs:94-139`）
/// 重建工具：
/// - `wrap_lite_tools == true`（Lite 模型且入站未自带 `additional_tools`）：将全部 `function` / `custom`
///   以及同名 `"functions"` namespace 合并进 `additional_tools.tools` 中的 `"functions"` namespace，
///   其他 `namespace` 与 `tool_search`（含 `client`/`server`）原样放进 `additional_tools.tools`，
///   剥离 hosted 工具（`web_search` 等），并彻底移除顶层 `tools`（`outbound_tools = None`）；
/// - `is_lite && !wrap_lite_tools`（入站已自带 `additional_tools`）：顶层 `tools` 仅放行 Guardian replay
///   的 deferred namespace，其余一律移除。
fn rebuild_tools_field(
    input_obj: &RawObject,
    is_lite: bool,
    wrap_lite_tools: bool,
    session_ids: &DerivedSessionIds,
) -> Result<RebuiltTools, TranslateError> {
    let Some(raw_tools) = input_obj.get("tools") else {
        return Ok(RebuiltTools {
            prepend_additional_tools: None,
            wrapped_lite_function_names: Vec::new(),
            outbound_tools: None,
        });
    };
    if raw_tools.get().trim() == "null" {
        return Ok(RebuiltTools {
            prepend_additional_tools: None,
            wrapped_lite_function_names: Vec::new(),
            outbound_tools: None,
        });
    }
    let raw_arr = raw_array(raw_tools)
        .map_err(|_| TranslateError::SchemaGuard("tools 必须是数组".to_owned()))?;

    if wrap_lite_tools {
        let mut functions_members: Vec<RawObject> = Vec::new();
        let mut functions_desc: Option<String> = None;
        let mut functions_index: Option<usize> = None;
        let mut wrapped_names: Vec<String> = Vec::new();
        let mut at_tools: Vec<RawObject> = Vec::new();

        for (idx, raw_tool) in raw_arr.iter().enumerate() {
            let path = format!("tools[{idx}]");
            let mut single = rebuild_tools_raw_slice(std::slice::from_ref(raw_tool), is_lite, &path)?;
            let Some(clean_tool) = single.pop() else {
                continue;
            };
            let kind = clean_tool.get_str("type").unwrap_or_default();
            match kind.as_str() {
                "function" | "custom" => {
                    if let Some(name) = clean_tool.get_str("name") {
                        if !wrapped_names.contains(&name) {
                            wrapped_names.push(name);
                        }
                    }
                    functions_index.get_or_insert(at_tools.len());
                    functions_members.push(clean_tool);
                }
                "namespace" if clean_tool.get_str("name").as_deref() == Some("functions") => {
                    if let Some(desc) = clean_tool
                        .get_str("description")
                        .filter(|d| !d.trim().is_empty())
                    {
                        functions_desc = Some(desc);
                    }
                    if let Some(raw_inner) = clean_tool.get("tools") {
                        if let Ok(inner_arr) = raw_array(raw_inner) {
                            for inner_raw in inner_arr {
                                if let Ok(inner_obj) = RawObject::parse(inner_raw.get()) {
                                    functions_members.push(inner_obj);
                                }
                            }
                        }
                    }
                    functions_index.get_or_insert(at_tools.len());
                }
                _ => {
                    at_tools.push(clean_tool);
                }
            }
        }

        if let Some(insert_at) = functions_index {
            if !functions_members.is_empty() {
                let mut ns_obj = RawObject::new();
                ns_obj.set("type", "namespace")?;
                ns_obj.set("name", "functions")?;
                ns_obj.set("description", functions_desc.as_deref().unwrap_or(""))?;
                ns_obj.set("tools", &functions_members)?;
                at_tools.insert(insert_at, ns_obj);
            }
        }

        if !at_tools.is_empty() {
            // 对齐官方 `0.178.0` `core/src/client.rs:1366`：`at_<uuid>` 按序列化后的 tools 内容哈希生成，
            // 会话中途工具集增删改时稳定产生新 ID，工具不变时保持幂等。
            let tools_bytes = serde_json::to_vec(&at_tools).unwrap_or_default();
            let digest = Sha256::digest(&tools_bytes);
            let tools_hash = format!(
                "{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
                digest[0], digest[1], digest[2], digest[3],
                digest[4], digest[5], digest[6], digest[7]
            );
            let at_id = format!(
                "at_{}",
                deterministic_uuid_v7(
                    &format!("at:{}:{tools_hash}", session_ids.thread_id),
                    session_ids.session_created_at_ms,
                )
            );
            let mut at_item = RawObject::new();
            at_item.set("type", "additional_tools")?;
            at_item.set("id", &at_id)?;
            at_item.set("role", "developer")?;
            at_item.set("tools", &at_tools)?;
            return Ok(RebuiltTools {
                prepend_additional_tools: Some(at_item),
                wrapped_lite_function_names: wrapped_names,
                outbound_tools: None,
            });
        }
        return Ok(RebuiltTools {
            prepend_additional_tools: None,
            wrapped_lite_function_names: Vec::new(),
            outbound_tools: None,
        });
    }

    let clean = rebuild_tools_raw_slice(&raw_arr, is_lite, "tools")?;
    let outbound_tools = if is_lite {
        let deferred_only: Vec<RawObject> = clean
            .into_iter()
            .filter(is_deferred_namespace_raw_object)
            .collect();
        (!deferred_only.is_empty()).then_some(deferred_only)
    } else {
        Some(clean)
    };
    Ok(RebuiltTools {
        prepend_additional_tools: None,
        wrapped_lite_function_names: Vec::new(),
        outbound_tools,
    })
}

fn rebuild_tools_raw_slice(
    tools: &[Box<RawValue>],
    is_lite: bool,
    base_path: &str,
) -> Result<Vec<RawObject>, TranslateError> {
    let mut out = Vec::with_capacity(tools.len());
    for (idx, raw_tool) in tools.iter().enumerate() {
        let path = if tools.len() == 1 && base_path.ends_with(']') {
            base_path.to_owned()
        } else {
            format!("{base_path}[{idx}]")
        };
        let raw_obj = RawObject::parse(raw_tool.get())
            .map_err(|_| TranslateError::SchemaGuard(format!("{path} 必须是 JSON object")))?;
        let Some(kind) = raw_obj.get_str("type") else {
            return Err(TranslateError::SchemaGuard(format!("{path} 缺少字符串 type")));
        };
        match kind.as_str() {
            "function" => {
                let Some(name) = raw_obj
                    .get_str("name")
                    .filter(|s| is_safe_token(s, 128, true))
                else {
                    return Err(TranslateError::SchemaGuard(format!(
                        "{path}.name 必须是非空合法工具名"
                    )));
                };
                let mut clean = RawObject::new();
                clean.set("type", "function")?;
                clean.set("name", &name)?;
                if let Some(raw_desc) = raw_obj.get("description") {
                    if raw_desc.get().trim() != "null" {
                        let Some(desc) = raw_obj.get_str("description") else {
                            return Err(TranslateError::SchemaGuard(format!(
                                "{path}.description 必须是字符串"
                            )));
                        };
                        clean.set("description", &desc)?;
                    }
                }
                let strict = match raw_obj.get("strict") {
                    None => false,
                    Some(raw_strict) if raw_strict.get().trim() == "null" => false,
                    Some(raw_strict) => serde_json::from_str::<bool>(raw_strict.get())
                        .map_err(|_| {
                            TranslateError::SchemaGuard(format!("{path}.strict 必须是布尔值"))
                        })?,
                };
                clean.set("strict", &strict)?;
                if let Some(raw_defer) = raw_obj.get("defer_loading") {
                    if raw_defer.get().trim() != "null" {
                        let defer = serde_json::from_str::<bool>(raw_defer.get()).map_err(|_| {
                            TranslateError::SchemaGuard(format!(
                                "{path}.defer_loading 必须是布尔值"
                            ))
                        })?;
                        clean.set("defer_loading", &defer)?;
                    }
                }
                if let Some(raw_params) = raw_obj.get("parameters") {
                    let clean_params =
                        rebuild_json_schema_object(raw_params, &format!("{path}.parameters"), 0)?;
                    clean.set("parameters", &clean_params)?;
                }
                out.push(clean);
            }
            "custom" => {
                let Some(name) = raw_obj
                    .get_str("name")
                    .filter(|s| is_safe_token(s, 128, true))
                else {
                    return Err(TranslateError::SchemaGuard(format!(
                        "{path}.name 必须是非空合法工具名"
                    )));
                };
                let mut clean = RawObject::new();
                clean.set("type", "custom")?;
                clean.set("name", &name)?;
                if let Some(raw_desc) = raw_obj.get("description") {
                    if raw_desc.get().trim() != "null" {
                        let Some(desc) = raw_obj.get_str("description") else {
                            return Err(TranslateError::SchemaGuard(format!(
                                "{path}.description 必须是字符串"
                            )));
                        };
                        clean.set("description", &desc)?;
                    }
                }
                if let Some(raw_defer) = raw_obj.get("defer_loading") {
                    if raw_defer.get().trim() != "null" {
                        let defer = serde_json::from_str::<bool>(raw_defer.get()).map_err(|_| {
                            TranslateError::SchemaGuard(format!(
                                "{path}.defer_loading 必须是布尔值"
                            ))
                        })?;
                        clean.set("defer_loading", &defer)?;
                    }
                }
                if let Some(raw_fmt) = raw_obj.get("format") {
                    if raw_fmt.get().trim() != "null" {
                        let fmt_val: Value = serde_json::from_str(raw_fmt.get())?;
                        let clean_fmt = sanitize_custom_tool_format(&fmt_val, &path)?;
                        clean.set("format", &clean_fmt)?;
                    }
                }
                out.push(clean);
            }
            "namespace" => {
                let Some(name) = raw_obj
                    .get_str("name")
                    .filter(|s| is_safe_token(s, 128, true))
                else {
                    return Err(TranslateError::SchemaGuard(format!(
                        "{path}.name 必须是非空合法命名空间名"
                    )));
                };
                let mut clean = RawObject::new();
                clean.set("type", "namespace")?;
                clean.set("name", &name)?;
                if let Some(raw_desc) = raw_obj.get("description") {
                    if raw_desc.get().trim() != "null" {
                        let Some(desc) = raw_obj.get_str("description") else {
                            return Err(TranslateError::SchemaGuard(format!(
                                "{path}.description 必须是字符串"
                            )));
                        };
                        clean.set("description", &desc)?;
                    }
                }
                let inner = match raw_obj.get("tools") {
                    None => Vec::new(),
                    Some(raw_inner) => {
                        let inner_arr = raw_array(raw_inner).map_err(|_| {
                            TranslateError::SchemaGuard(format!("{path}.tools 必须是数组"))
                        })?;
                        rebuild_tools_raw_slice(&inner_arr, is_lite, &format!("{path}.tools"))?
                    }
                };
                clean.set("tools", &inner)?;
                out.push(clean);
            }
            "tool_search" => {
                if raw_obj.get("execution").is_some() {
                    let Some(exec) = raw_obj
                        .get_str("execution")
                        .filter(|s| matches!(s.as_str(), "server" | "client"))
                    else {
                        return Err(TranslateError::SchemaGuard(format!(
                            "{path}.execution 无效"
                        )));
                    };
                    let mut clean = RawObject::new();
                    clean.set("type", "tool_search")?;
                    clean.set("execution", &exec)?;
                    if let Some(raw_desc) = raw_obj.get("description") {
                        if raw_desc.get().trim() != "null" {
                            let Some(desc) = raw_obj.get_str("description") else {
                                return Err(TranslateError::SchemaGuard(format!(
                                    "{path}.description 必须是字符串"
                                )));
                            };
                            clean.set("description", &desc)?;
                        }
                    }
                    if let Some(raw_params) = raw_obj.get("parameters") {
                        let clean_params = rebuild_json_schema_object(
                            raw_params,
                            &format!("{path}.parameters"),
                            0,
                        )?;
                        clean.set("parameters", &clean_params)?;
                    }
                    out.push(clean);
                } else {
                    let mut clean = RawObject::new();
                    clean.set("type", "tool_search")?;
                    if let Some(raw_desc) = raw_obj.get("description") {
                        if raw_desc.get().trim() != "null" {
                            let Some(desc) = raw_obj.get_str("description") else {
                                return Err(TranslateError::SchemaGuard(format!(
                                    "{path}.description 必须是字符串"
                                )));
                            };
                            clean.set("description", &desc)?;
                        }
                    }
                    if let Some(raw_params) = raw_obj.get("parameters") {
                        let clean_params = rebuild_json_schema_object(
                            raw_params,
                            &format!("{path}.parameters"),
                            0,
                        )?;
                        clean.set("parameters", &clean_params)?;
                    }
                    out.push(clean);
                }
            }
            "web_search" | "web_search_preview" if !is_lite => {
                let parsed_ws: Value = serde_json::from_str(raw_tool.get())?;
                let obj = parsed_ws.as_object().expect("raw_tool is object");
                let mut clean = RawObject::new();
                // 对齐官方 `0.178.0` `codex-tools/src/tool_spec.rs:21-55`：统一规范为 `"web_search"`。
                clean.set("type", "web_search")?;
                if let Some(ext) = obj.get("external_web_access").and_then(Value::as_bool) {
                    clean.set("external_web_access", &ext)?;
                }
                if let Some(indexed) = obj.get("indexed_web_access").and_then(Value::as_bool) {
                    clean.set("indexed_web_access", &indexed)?;
                }
                if let Some(filters) = obj.get("filters").and_then(Value::as_object) {
                    let mut clean_filters = RawObject::new();
                    if let Some(domains) =
                        filters.get("allowed_domains").and_then(Value::as_array)
                    {
                        let kept: Vec<&str> = domains
                            .iter()
                            .filter_map(Value::as_str)
                            .filter(|s| !s.trim().is_empty())
                            .collect();
                        clean_filters.set("allowed_domains", &kept)?;
                    }
                    if !clean_filters.is_empty() {
                        clean.set("filters", &clean_filters)?;
                    }
                }
                if let Some(clean_loc) = obj
                    .get("user_location")
                    .and_then(|v| sanitize_user_location(v).ok().flatten())
                {
                    clean.set("user_location", &clean_loc)?;
                }
                if let Some(size) = obj
                    .get("search_context_size")
                    .and_then(Value::as_str)
                    .filter(|s| matches!(*s, "low" | "medium" | "high"))
                {
                    clean.set("search_context_size", size)?;
                }
                if let Some(types) = obj.get("search_content_types").and_then(Value::as_array) {
                    let kept: Vec<&str> = types
                        .iter()
                        .filter_map(Value::as_str)
                        .filter(|s| matches!(*s, "text" | "image"))
                        .collect();
                    if !kept.is_empty() {
                        clean.set("search_content_types", &kept)?;
                    }
                }
                out.push(clean);
            }
            _ => {}
        }
    }
    Ok(out)
}

fn sanitize_annotation_object(val: &Value) -> Result<Option<RawObject>, TranslateError> {
    let Some(obj) = val.as_object() else {
        return Ok(None);
    };
    let Some(kind) = obj.get("type").and_then(Value::as_str).filter(|t| {
        matches!(
            *t,
            "url_citation" | "file_citation" | "container_file_citation" | "file_path"
        )
    }) else {
        return Ok(None);
    };
    let mut out = RawObject::new();
    out.set("type", kind)?;
    for k in ["url", "title", "file_id", "filename", "container_id"] {
        if let Some(s) = obj.get(k).and_then(Value::as_str) {
            out.set(k, s)?;
        }
    }
    for k in ["start_index", "end_index", "index"] {
        if let Some(n) = obj.get(k).and_then(Value::as_u64) {
            out.set(k, &n)?;
        }
    }
    Ok(Some(out))
}

fn validate_logprob_entry(val: &Value, path: &str) -> Result<(), String> {
    let Some(obj) = val.as_object() else {
        return Err(format!("{path} 必须是 JSON object"));
    };
    for (k, v) in obj {
        match k.as_str() {
            "token" => {
                if !v.is_string() {
                    return Err(format!("{path}.token 必须是字符串"));
                }
            }
            "logprob" => {
                if !v.is_number() {
                    return Err(format!("{path}.logprob 必须是数字"));
                }
            }
            "bytes" => {
                let Some(arr) = v.as_array() else {
                    return Err(format!("{path}.bytes 必须是整数数组"));
                };
                if !arr.iter().all(|b| b.as_u64().is_some_and(|n| n <= 255)) {
                    return Err(format!("{path}.bytes 元素必须是 0..=255 整数"));
                }
            }
            "top_logprobs" => {
                let Some(arr) = v.as_array() else {
                    return Err(format!("{path}.top_logprobs 必须是数组"));
                };
                for (ti, item) in arr.iter().enumerate() {
                    let Some(tobj) = item.as_object() else {
                        return Err(format!("{path}.top_logprobs[{ti}] 必须是 JSON object"));
                    };
                    for (tk, tv) in tobj {
                        match tk.as_str() {
                            "token" => {
                                if !tv.is_string() {
                                    return Err(format!("{path}.top_logprobs[{ti}].token 必须是字符串"));
                                }
                            }
                            "logprob" => {
                                if !tv.is_number() {
                                    return Err(format!("{path}.top_logprobs[{ti}].logprob 必须是数字"));
                                }
                            }
                            "bytes" => {
                                let Some(barr) = tv.as_array() else {
                                    return Err(format!("{path}.top_logprobs[{ti}].bytes 必须是整数数组"));
                                };
                                if !barr.iter().all(|b| b.as_u64().is_some_and(|n| n <= 255)) {
                                    return Err(format!("{path}.top_logprobs[{ti}].bytes 元素必须是 0..=255 整数"));
                                }
                            }
                            _ => {
                                return Err(format!("{path}.top_logprobs[{ti}] 包含未授权键: {tk}"));
                            }
                        }
                    }
                }
            }
            _ => return Err(format!("{path} 包含未授权键: {k}")),
        }
    }
    Ok(())
}

fn sanitize_logprob_object(val: &Value) -> Result<Option<RawObject>, TranslateError> {
    let Some(obj) = val.as_object() else {
        return Ok(None);
    };
    let Some(token) = obj.get("token").and_then(Value::as_str) else {
        return Ok(None);
    };
    let Some(logprob) = obj.get("logprob").filter(|v| v.is_number()) else {
        return Ok(None);
    };
    let mut out = RawObject::new();
    out.set("token", token)?;
    out.set("logprob", logprob)?;
    if let Some(bytes) = obj.get("bytes").and_then(Value::as_array) {
        let kept: Vec<u64> = bytes
            .iter()
            .filter_map(Value::as_u64)
            .filter(|n| *n <= 255)
            .collect();
        out.set("bytes", &kept)?;
    }
    if let Some(tops) = obj.get("top_logprobs").and_then(Value::as_array) {
        let mut clean_tops = Vec::new();
        for item in tops {
            let Some(tobj) = item.as_object() else {
                continue;
            };
            let Some(ttok) = tobj.get("token").and_then(Value::as_str) else {
                continue;
            };
            let Some(tlp) = tobj.get("logprob").filter(|v| v.is_number()) else {
                continue;
            };
            let mut tout = RawObject::new();
            tout.set("token", ttok)?;
            tout.set("logprob", tlp)?;
            if let Some(tbytes) = tobj.get("bytes").and_then(Value::as_array) {
                let kept: Vec<u64> = tbytes
                    .iter()
                    .filter_map(Value::as_u64)
                    .filter(|n| *n <= 255)
                    .collect();
                tout.set("bytes", &kept)?;
            }
            clean_tops.push(tout);
        }
        out.set("top_logprobs", &clean_tops)?;
    }
    Ok(Some(out))
}

fn sanitize_custom_tool_format(val: &Value, path: &str) -> Result<RawObject, TranslateError> {
    let Some(obj) = val.as_object() else {
        return Err(TranslateError::SchemaGuard(format!(
            "{path}.format 必须是 JSON object"
        )));
    };
    let Some(kind) = obj
        .get("type")
        .and_then(Value::as_str)
        .filter(|t| matches!(*t, "text" | "grammar"))
    else {
        return Err(TranslateError::SchemaGuard(format!(
            "{path}.format.type 无效"
        )));
    };
    let mut out = RawObject::new();
    out.set("type", kind)?;
    if kind == "grammar" {
        let Some(syntax) = obj
            .get("syntax")
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty())
        else {
            return Err(TranslateError::SchemaGuard(format!(
                "{path}.format.syntax 必须是非空字符串"
            )));
        };
        let Some(def) = obj
            .get("definition")
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty())
        else {
            return Err(TranslateError::SchemaGuard(format!(
                "{path}.format.definition 必须是非空字符串"
            )));
        };
        out.set("syntax", syntax)?;
        out.set("definition", def)?;
    } else {
        if let Some(syntax_val) = obj.get("syntax") {
            let Some(syntax) = syntax_val.as_str() else {
                return Err(TranslateError::SchemaGuard(format!(
                    "{path}.format.syntax 必须是字符串"
                )));
            };
            out.set("syntax", syntax)?;
        }
        if let Some(def_val) = obj.get("definition") {
            let Some(def) = def_val.as_str() else {
                return Err(TranslateError::SchemaGuard(format!(
                    "{path}.format.definition 必须是字符串"
                )));
            };
            out.set("definition", def)?;
        }
    }
    Ok(out)
}

fn sanitize_user_location(val: &Value) -> Result<Option<RawObject>, TranslateError> {
    let Some(obj) = val.as_object() else {
        return Ok(None);
    };
    if obj
        .get("type")
        .is_some_and(|v| v.as_str() != Some("approximate"))
    {
        return Ok(None);
    }
    let mut out = RawObject::new();
    for k in ["type", "country", "region", "city", "timezone"] {
        if let Some(s) = obj.get(k).and_then(Value::as_str) {
            out.set(k, s)?;
        }
    }
    Ok((!out.is_empty()).then_some(out))
}

fn sanitize_tool_choice_entry(
    val: &Value,
    is_lite: bool,
) -> Result<Option<RawObject>, TranslateError> {
    let Some(obj) = val.as_object() else {
        return Ok(None);
    };
    let Some(kind) = obj.get("type").and_then(Value::as_str).filter(|k| {
        matches!(
            *k,
            "function" | "custom" | "mcp"
        ) || (!is_lite && matches!(*k, "web_search" | "web_search_preview" | "local_shell"))
    }) else {
        return Ok(None);
    };
    let mut out = RawObject::new();
    out.set("type", kind)?;
    for k in ["name", "server_label"] {
        if let Some(s) = obj
            .get(k)
            .and_then(Value::as_str)
            .filter(|s| is_safe_token(s, 128, true))
        {
            out.set(k, s)?;
        }
    }
    Ok(Some(out))
}

/// 严格按类型白名单重建 `service_tier`、`access_programs`、`request_country`、`previous_response_id`、
/// `generate`、`max_output_tokens`、`parallel_tool_calls`、`tool_choice`、`truncation`、`stream_options`、`prompt_cache_options`。
fn rebuild_auxiliary_fields(
    input_obj: &RawObject,
    outbound: &mut RawObject,
    flavor: ClientFlavor,
    is_lite: bool,
    model: &str,
    allow_fast_tier: bool,
    is_guardian_reviewer: bool,
) -> Result<Option<&'static str>, TranslateError> {
    if let Some(raw) = input_obj.get("previous_response_id") {
        if let Some(prev) = serde_json::from_str::<Value>(raw.get())
            .ok()
            .and_then(|v| v.as_str().filter(|s| !s.trim().is_empty()).map(str::to_owned))
        {
            outbound.set("previous_response_id", &prev)?;
        }
    }

    if let Some(raw) = input_obj.get("generate") {
        if let Some(b) = serde_json::from_str::<Value>(raw.get())
            .ok()
            .and_then(|v| v.as_bool())
        {
            outbound.set("generate", &b)?;
        }
    }

    // 对齐官方 `0.178.0` `core/src/client.rs:1634-1666`：Guardian Reviewer 子代理省略 `service_tier`。
    let effective_service_tier = if is_guardian_reviewer {
        None
    } else {
        input_obj
            .get("service_tier")
            .and_then(|raw| serde_json::from_str::<Value>(raw.get()).ok())
            .and_then(|v| {
                v.as_str()
                    .and_then(|s| normalize_outbound_service_tier(s, model, allow_fast_tier))
            })
    };
    if let Some(tier) = effective_service_tier {
        outbound.set("service_tier", tier)?;
    }

    // 官方 `codex-cli 0.178.0` 实包：`access_programs` 为 JSON object（如 `{"cyber":"standard"}`）；
    // A 线严格尊重真实 Codex 客户端是否携带，绝不在客户端省略时凭空伪造；
    // B 线（通用 `/v1/responses` 客户端）仅对 `models.json` 声明了 `available_access_programs.cyber` 的正式轮补齐。
    let mut clean_access_programs = RawObject::new();
    if flavor.is_native_codex() {
        if let Some(raw) = input_obj.get("access_programs") {
            if let Ok(Value::Object(map)) = serde_json::from_str::<Value>(raw.get()) {
                if let Some(cyber) = map
                    .get("cyber")
                    .and_then(Value::as_str)
                    .filter(|s| ALLOWED_CYBER_ACCESS_PROGRAMS.contains(s))
                {
                    clean_access_programs.set("cyber", cyber)?;
                }
            }
        }
    } else if let Some(default_cyber) = model_default_cyber_access_program(model) {
        clean_access_programs.set("cyber", default_cyber)?;
    }
    if !clean_access_programs.is_empty() {
        outbound.set("access_programs", &clean_access_programs)?;
    }

    if flavor.is_native_codex() {
        if let Some(raw_country) = input_obj.get("request_country") {
            let trimmed = raw_country.get().trim();
            if trimmed == "null" {
                outbound.set("request_country", &Value::Null)?;
            } else if let Some(country) = input_obj.get_str("request_country") {
                if country == "XX" {
                    outbound.set("request_country", &Value::Null)?;
                } else if is_valid_request_country(&country) {
                    outbound.set("request_country", &country)?;
                }
            }
        }
    }

    if is_lite {
        outbound.set("parallel_tool_calls", &false)?;
    } else if let Some(b) = input_obj
        .get("parallel_tool_calls")
        .and_then(|raw| serde_json::from_str::<Value>(raw.get()).ok())
        .and_then(|v| v.as_bool())
    {
        outbound.set("parallel_tool_calls", &b)?;
    } else if flavor == ClientFlavor::GenericResponses {
        outbound.set("parallel_tool_calls", &true)?;
    }

    match input_obj.get("tool_choice") {
        Some(raw) => {
            if let Ok(val) = serde_json::from_str::<Value>(raw.get()) {
                match val {
                    Value::String(s) if matches!(s.as_str(), "auto" | "none" | "required") => {
                        outbound.set("tool_choice", &s)?;
                    }
                    Value::Object(map) => {
                        let mut clean = RawObject::new();
                        if let Some(t) = map.get("type").and_then(Value::as_str).filter(|t| {
                            matches!(
                                *t,
                                "function" | "custom" | "allowed_tools" | "mcp" | "tool_search"
                            ) || (!is_lite
                                && matches!(
                                    *t,
                                    "web_search" | "web_search_preview" | "local_shell"
                                ))
                        }) {
                            clean.set("type", t)?;
                            if let Some(n) = map
                                .get("name")
                                .and_then(Value::as_str)
                                .filter(|s| is_safe_token(s, 128, true))
                            {
                                clean.set("name", n)?;
                            }
                            if let Some(m) = map
                                .get("mode")
                                .and_then(Value::as_str)
                                .filter(|m| matches!(*m, "auto" | "required"))
                            {
                                clean.set("mode", m)?;
                            }
                            if let Some(tools) = map.get("tools").and_then(Value::as_array) {
                                let clean_tools: Vec<RawObject> = tools
                                    .iter()
                                    .filter_map(|v| {
                                        sanitize_tool_choice_entry(v, is_lite).ok().flatten()
                                    })
                                    .collect();
                                clean.set("tools", &clean_tools)?;
                            }
                            outbound.set("tool_choice", &clean)?;
                        } else {
                            outbound.set("tool_choice", "auto")?;
                        }
                    }
                    _ => {
                        outbound.set("tool_choice", "auto")?;
                    }
                }
            } else {
                outbound.set("tool_choice", "auto")?;
            }
        }
        None if flavor == ClientFlavor::GenericResponses => {
            outbound.set("tool_choice", "auto")?;
        }
        None => {}
    }

    if let Some(raw) = input_obj.get("prompt_cache_options") {
        if let Ok(Value::Object(map)) = serde_json::from_str::<Value>(raw.get()) {
            let mut clean = RawObject::new();
            if let Some(v) = map
                .get("ttl")
                .and_then(Value::as_str)
                .filter(|s| matches!(*s, "30m" | "12h"))
            {
                clean.set("ttl", v)?;
            }
            if !clean.is_empty() {
                outbound.set("prompt_cache_options", &clean)?;
            }
        }
    }

    Ok(effective_service_tier)
}

/// 严格按白名单保序重建 `reasoning` 对象（`effort` → `summary` → `context`；仅非空时写入 `outbound`）。
/// 对显式声明 `supports_reasoning_summary_parameter = false` 的模型剥离 `summary`；
/// 支持摘要的模型（含 `gpt-6.3-astra` / `gpt-6.2-sol` 等）保留客户端显式请求的合法 `auto` / `concise` / `detailed`，
/// `"summary": "none"` 或未传时按官方 `0.178.0` 口径省略 `summary` 字段。
/// 对齐官方 `protocol/src/openai_models/reasoning_effort.rs:10-40`：
/// 将本地枚举 `"persistent"` 解析为 `"disabled"`，将 `"ultra"` 按模型元数据
/// `multi_agent_reasoning_effort` -> `"max"` -> 最高非 `"ultra"` 档 -> `"medium"` 解析为线协议合法档位。
pub(crate) fn resolve_wire_reasoning_effort(model: &str, effort: &str) -> String {
    let lower = effort.trim().to_ascii_lowercase();
    match lower.as_str() {
        "persistent" => "disabled".to_owned(),
        "ultra" => {
            if let Some(entry) = model_catalog().get(&model.trim().to_ascii_lowercase()) {
                if let Some(ma) = entry.multi_agent_reasoning_effort.as_deref() {
                    if ma != "ultra"
                        && entry
                            .supported_reasoning_levels
                            .iter()
                            .any(|lvl| lvl == ma)
                    {
                        return resolve_wire_reasoning_effort(model, ma);
                    }
                }
                if entry
                    .supported_reasoning_levels
                    .iter()
                    .any(|lvl| lvl == "max")
                {
                    return "max".to_owned();
                }
                if let Some(last) = entry
                    .supported_reasoning_levels
                    .iter()
                    .rev()
                    .find(|lvl| lvl.as_str() != "ultra")
                {
                    return resolve_wire_reasoning_effort(model, last);
                }
            }
            "medium".to_owned()
        }
        _ => lower,
    }
}

#[allow(clippy::too_many_arguments)]
fn rebuild_reasoning_field(
    input_obj: &RawObject,
    outbound: &mut RawObject,
    model: &str,
    default_effort: &str,
    model_default_effort: Option<&'static str>,
    is_lite: bool,
    enforce_floor: bool,
    allow_summary: bool,
) -> Result<Option<String>, TranslateError> {
    let floor = {
        let trimmed = default_effort.trim().to_ascii_lowercase();
        if ALLOWED_REASONING_EFFORTS.contains(&trimmed.as_str()) {
            trimmed
        } else {
            model_default_effort.unwrap_or("medium").to_owned()
        }
    };

    let existing = input_obj
        .get("reasoning")
        .and_then(|raw| serde_json::from_str::<Value>(raw.get()).ok())
        .and_then(|v| v.as_object().cloned());

    let mut clean = RawObject::new();
    let existing_numeric_effort: Option<u64> = existing.as_ref().and_then(|m| match m.get("effort") {
        Some(Value::Number(n)) => n.as_u64(),
        Some(Value::String(s)) => s.trim().parse::<u64>().ok(),
        _ => None,
    });
    let existing_str_effort: Option<String> = existing
        .as_ref()
        .and_then(|m| m.get("effort"))
        .and_then(Value::as_str)
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| ALLOWED_REASONING_EFFORTS.contains(&s.as_str()));

    let effective_effort: Option<String> = if let Some(u) = existing_numeric_effort {
        Some(u.to_string())
    } else if enforce_floor {
        Some(match existing_str_effort {
            Some(cur) => match (effort_rank(&cur), effort_rank(&floor)) {
                (Some(c), Some(min_r)) if c < min_r => floor.clone(),
                _ => cur,
            },
            None => floor.clone(),
        })
    } else {
        existing_str_effort
    };

    if enforce_floor || existing.is_some() || is_lite {
        if let Some(u) = existing_numeric_effort {
            clean.set("effort", &u)?;
        } else if let Some(ref eff) = effective_effort {
            // 对齐官方 `reasoning_effort.rs:10-40`：本地设置 `"persistent"` -> `"disabled"`、
            // `"ultra"` -> 按模型元数据解析的线协议档位；`effective_effort` 保留原值供 `turn_metadata.reasoning_effort`。
            let wire_effort = resolve_wire_reasoning_effort(model, eff);
            clean.set("effort", &wire_effort)?;
        }
        if allow_summary {
            if let Some(summary) = existing
                .as_ref()
                .and_then(|m| m.get("summary"))
                .and_then(Value::as_str)
                .filter(|s| *s != "none" && ALLOWED_REASONING_SUMMARIES.contains(s))
            {
                clean.set("summary", summary)?;
            }
        }
        // 对齐官方 `core/src/client.rs:1311-1313`：Responses Lite 恒强制 `context = "all_turns"`；
        // 非 Lite 允许客户端透传 `"auto" | "current_turn" | "all_turns"`。
        let context = if is_lite {
            Some("all_turns".to_owned())
        } else {
            existing
                .as_ref()
                .and_then(|m| m.get("context"))
                .and_then(Value::as_str)
                .filter(|c| matches!(*c, "auto" | "all_turns" | "current_turn"))
                .map(str::to_owned)
        };
        if let Some(ctx) = context {
            clean.set("context", &ctx)?;
        }
        if !clean.is_empty() {
            outbound.set("reasoning", &clean)?;
        }
    }

    Ok(effective_effort)
}

/// 严格按白名单保序重建 `text` 对象（`verbosity` → `format`；仅非空时写入 `outbound`）。
/// 对齐官方 `core/src/client.rs:1424-1434`：`support_verbosity == false` 时省略 `verbosity`。
fn rebuild_text_field(
    input_obj: &RawObject,
    outbound: &mut RawObject,
    default_verbosity: &'static str,
    supports_verbosity: bool,
    fill_default_verbosity: bool,
) -> Result<(), TranslateError> {
    let existing = input_obj
        .get("text")
        .and_then(|raw| RawObject::parse(raw.get()).ok());

    let mut clean = RawObject::new();
    if supports_verbosity {
        let verbosity = existing
            .as_ref()
            .and_then(|m| m.get_str("verbosity"))
            .filter(|v| ALLOWED_TEXT_VERBOSITIES.contains(&v.as_str()))
            .or_else(|| fill_default_verbosity.then(|| default_verbosity.to_owned()));
        if let Some(v) = verbosity {
            clean.set("verbosity", &v)?;
        }
    }
    if let Some(raw_fmt) = existing.as_ref().and_then(|m| m.get("format")) {
        if raw_fmt.get().trim() != "null" {
            let fmt_obj = RawObject::parse(raw_fmt.get()).map_err(|_| {
                TranslateError::SchemaGuard("text.format 必须是 JSON object".to_owned())
            })?;
            if let Some(clean_fmt) = rebuild_text_format_raw(&fmt_obj)? {
                clean.set("format", &clean_fmt)?;
            }
        }
    }

    if !clean.is_empty() {
        outbound.set("text", &clean)?;
    }
    Ok(())
}

fn rebuild_text_format_raw(fmt: &RawObject) -> Result<Option<RawObject>, TranslateError> {
    let Some(kind) = fmt.get_str("type") else {
        return Ok(None);
    };
    let mut out = RawObject::new();
    match kind.as_str() {
        "text" | "json_object" => {
            out.set("type", kind.as_str())?;
        }
        "json_schema" => {
            let Some(name) = fmt.get_str("name").filter(|s| !s.trim().is_empty()) else {
                return Err(TranslateError::SchemaGuard(
                    "text.format.name 必须是非空字符串".to_owned(),
                ));
            };
            let Some(raw_schema) = fmt.get("schema") else {
                return Err(TranslateError::SchemaGuard(
                    "text.format.schema 缺失".to_owned(),
                ));
            };
            let clean_schema = rebuild_json_schema_object(raw_schema, "text.format.schema", 0)?;
            // 对齐官方 `codex-api/src/common.rs:322-339` 字段序：type -> strict -> schema -> name（不含 description）。
            out.set("type", "json_schema")?;
            if let Some(raw_strict) = fmt.get("strict") {
                if raw_strict.get().trim() != "null" {
                    let strict = serde_json::from_str::<bool>(raw_strict.get()).map_err(|_| {
                        TranslateError::SchemaGuard("text.format.strict 必须是布尔值".to_owned())
                    })?;
                    out.set("strict", &strict)?;
                }
            }
            out.set("schema", &clean_schema)?;
            out.set("name", &name)?;
        }
        _ => return Ok(None),
    }
    Ok(Some(out))
}

/// 严格按白名单重建 `include` 数组（仅保留已知官方 Codex 令牌，仅非空时写入 `outbound`）。
fn rebuild_include_field(
    input_obj: &RawObject,
    outbound: &mut RawObject,
    require_encrypted_reasoning: bool,
) -> Result<(), TranslateError> {
    const ENC: &str = "reasoning.encrypted_content";
    let existing = input_obj
        .get("include")
        .and_then(|raw| serde_json::from_str::<Vec<Value>>(raw.get()).ok());

    let mut clean: Vec<Value> = Vec::new();
    if let Some(items) = existing {
        for item in items {
            if let Some(tok) = item.as_str() {
                if ALLOWED_INCLUDE_TOKENS.contains(&tok)
                    && !clean.iter().any(|v| v.as_str() == Some(tok))
                {
                    clean.push(Value::String(tok.to_owned()));
                }
            }
        }
    }
    if require_encrypted_reasoning && !clean.iter().any(|v| v.as_str() == Some(ENC)) {
        clean.push(Value::String(ENC.to_owned()));
    }
    if !clean.is_empty() {
        outbound.set("include", &clean)?;
    }
    Ok(())
}

/// A 线：Codex CLI 严格白名单重建与脱敏（绝不盲透传未知请求头或任何嵌套字段；即使客户端省略或伪造
/// `client_metadata` / `x-codex-turn-metadata`，也始终产出完整合规的 `0.177.3` 信封）。
#[allow(clippy::too_many_arguments)]
fn sanitize_codex_cli(
    input_obj: &RawObject,
    outbound: &mut RawObject,
    client_headers: &[(String, String)],
    model: &str,
    service_tier: Option<&str>,
    effective_turn_id: &str,
    reasoning_effort: Option<&str>,
    is_lite: bool,
    guardian_kind: Option<GuardianKind>,
    identity: &CodexIdentity,
    session_ids: &DerivedSessionIds,
    options: &TranslateOptions,
) -> Result<Vec<(String, String)>, TranslateError> {
    let remap_ids = session_ids.should_remap_ids();

    let cm_in = input_obj
        .get("client_metadata")
        .and_then(|raw| serde_json::from_str::<Value>(raw.get()).ok())
        .and_then(|v| match v {
            Value::Object(map) => Some(map),
            _ => None,
        })
        .unwrap_or_default();

    let mut sanitized_turn_json: Option<String> = None;
    let mut clean_cm = Map::new();
    for (k, v) in &cm_in {
        if !ALLOWED_CLIENT_METADATA_KEYS.contains(&k.as_str()) {
            continue;
        }
        match k.as_str() {
            X_CODEX_TURN_STATE_HEADER => continue,
            X_CODEX_TURN_METADATA_HEADER => {
                if let Some(raw_turn) = v.as_str() {
                    if let Ok(patched) = rebuild_turn_metadata_json(
                        raw_turn,
                        model,
                        effective_turn_id,
                        reasoning_effort,
                        identity,
                        session_ids,
                        options,
                    ) {
                        clean_cm.insert(k.clone(), Value::String(patched.clone()));
                        sanitized_turn_json = Some(patched);
                    }
                }
            }
            SESSION_ID_KEY => {
                let s = v
                    .as_str()
                    .filter(|s| !remap_ids && is_valid_wire_uuid(s))
                    .unwrap_or(&session_ids.session_id);
                clean_cm.insert(k.clone(), Value::String(s.to_owned()));
            }
            THREAD_ID_KEY => {
                let s = v
                    .as_str()
                    .filter(|s| !remap_ids && is_valid_wire_uuid(s))
                    .unwrap_or(&session_ids.thread_id);
                clean_cm.insert(k.clone(), Value::String(s.to_owned()));
            }
            X_CODEX_WINDOW_ID_HEADER => {
                let s = v
                    .as_str()
                    .filter(|s| !remap_ids && is_valid_wire_window_id(s))
                    .unwrap_or(&session_ids.window_id);
                clean_cm.insert(k.clone(), Value::String(s.to_owned()));
            }
            TURN_ID_KEY => {
                let s = match v.as_str() {
                    Some("") => "",
                    Some(existing) if is_valid_wire_uuid(existing) => existing,
                    _ => effective_turn_id,
                };
                clean_cm.insert(k.clone(), Value::String(s.to_owned()));
            }
            ROOT_TURN_ID_KEY => {
                let s = v
                    .as_str()
                    .filter(|s| is_valid_wire_uuid(s))
                    .unwrap_or(effective_turn_id);
                clean_cm.insert(k.clone(), Value::String(s.to_owned()));
            }
            X_CODEX_PARENT_THREAD_ID_KEY | PARENT_TURN_ID_KEY => {
                if let Some(s) = v.as_str().filter(|s| is_valid_wire_uuid(s)) {
                    clean_cm.insert(k.clone(), Value::String(s.to_owned()));
                }
            }
            X_OPENAI_SUBAGENT_KEY
            | PARENT_RESPONSE_ID_KEY
            | WS_CLIENT_SESSION_KEY
            | WS_TRACEPARENT_KEY
            | WS_TRACESTATE_KEY => {
                if let Some(s) = v
                    .as_str()
                    .map(str::trim)
                    .filter(|s| !s.is_empty() && s.len() <= 256 && s.is_ascii())
                {
                    clean_cm.insert(k.clone(), Value::String(s.to_owned()));
                }
            }
            X_CODEX_INSTALLATION_ID_HEADER | GUARDIAN_CREDITS_REQUESTED_KEY | WS_LITE_HEADER_KEY => {}
            _ => {
                if let Some(s) = v.as_str() {
                    clean_cm.insert(k.clone(), Value::String(s.to_owned()));
                }
            }
        }
    }

    // 若客户端省略或传了非 object 的 x-codex-turn-metadata，尝试从请求头恢复，仍无效则合成标准 0.177.3 元数据。
    if sanitized_turn_json.is_none() {
        if let Some(hdr_turn) = header_value(client_headers, X_CODEX_TURN_METADATA_HEADER) {
            if let Ok(patched) = rebuild_turn_metadata_json(
                hdr_turn,
                model,
                effective_turn_id,
                reasoning_effort,
                identity,
                session_ids,
                options,
            ) {
                sanitized_turn_json = Some(patched);
            }
        }
    }
    let effective_turn_json = match sanitized_turn_json {
        Some(json_str) => json_str,
        None => build_synthesized_turn_metadata(
            model,
            effective_turn_id,
            reasoning_effort,
            guardian_kind,
            identity,
            session_ids,
            options,
        )?,
    };

    let is_guardian = guardian_kind.is_some();
    clean_cm.insert(
        X_CODEX_INSTALLATION_ID_HEADER.to_owned(),
        Value::String(identity.installation_id.clone()),
    );
    clean_cm.insert(
        X_CODEX_TURN_METADATA_HEADER.to_owned(),
        Value::String(effective_turn_json.clone()),
    );
    if !is_guardian {
        clean_cm.insert(
            GUARDIAN_CREDITS_REQUESTED_KEY.to_owned(),
            Value::String("true".to_owned()),
        );
    } else if guardian_kind == Some(GuardianKind::Classifier)
        && !clean_cm.contains_key(X_OPENAI_SUBAGENT_KEY)
    {
        clean_cm.insert(
            X_OPENAI_SUBAGENT_KEY.to_owned(),
            Value::String("guardian".to_owned()),
        );
    }
    if remap_ids || !clean_cm.contains_key(SESSION_ID_KEY) {
        clean_cm.insert(
            SESSION_ID_KEY.to_owned(),
            Value::String(session_ids.session_id.clone()),
        );
    }
    if remap_ids || !clean_cm.contains_key(THREAD_ID_KEY) {
        clean_cm.insert(
            THREAD_ID_KEY.to_owned(),
            Value::String(session_ids.thread_id.clone()),
        );
    }
    if remap_ids || !clean_cm.contains_key(X_CODEX_WINDOW_ID_HEADER) {
        clean_cm.insert(
            X_CODEX_WINDOW_ID_HEADER.to_owned(),
            Value::String(session_ids.window_id.clone()),
        );
    }
    if !clean_cm.contains_key(TURN_ID_KEY) {
        clean_cm.insert(
            TURN_ID_KEY.to_owned(),
            Value::String(effective_turn_id.to_owned()),
        );
    }
    if clean_cm
        .get(TURN_ID_KEY)
        .and_then(Value::as_str)
        .is_some_and(|s| !s.is_empty())
        && !clean_cm.contains_key(ROOT_TURN_ID_KEY)
    {
        clean_cm.insert(
            ROOT_TURN_ID_KEY.to_owned(),
            Value::String(effective_turn_id.to_owned()),
        );
    }
    if is_lite {
        clean_cm.insert(
            WS_LITE_HEADER_KEY.to_owned(),
            Value::String("true".to_owned()),
        );
    }
    outbound.set("client_metadata", &Value::Object(clean_cm))?;

    // 严格白名单过滤 A 线入站请求头：绝不做 `_ => upsert_header` 盲透传。
    let mut headers: Vec<(String, String)> = Vec::with_capacity(client_headers.len() + 6);
    for (name, value) in client_headers {
        let lower = name.to_ascii_lowercase();
        if !ALLOWED_INBOUND_CODEX_HEADERS.contains(&lower.as_str()) {
            continue;
        }
        match lower.as_str() {
            "x-codex-beta-features" => {
                let normalized = normalize_beta_features(Some(value));
                upsert_header(&mut headers, X_CODEX_BETA_FEATURES_HEADER, &normalized);
            }
            "x-codex-turn-metadata" => {
                upsert_header(&mut headers, X_CODEX_TURN_METADATA_HEADER, &effective_turn_json);
            }
            "session-id" => {
                let v = if !remap_ids && is_valid_wire_uuid(value) {
                    value.trim()
                } else {
                    &session_ids.session_id
                };
                upsert_header(&mut headers, SESSION_ID_HEADER, v);
            }
            "thread-id" => {
                let v = if !remap_ids && is_valid_wire_uuid(value) {
                    value.trim()
                } else {
                    &session_ids.thread_id
                };
                upsert_header(&mut headers, THREAD_ID_HEADER, v);
            }
            "x-codex-window-id" => {
                let v = if !remap_ids && is_valid_wire_window_id(value) {
                    value.trim()
                } else {
                    &session_ids.window_id
                };
                upsert_header(&mut headers, X_CODEX_WINDOW_ID_HEADER, v);
            }
            "x-client-request-id" => {
                let v = if !remap_ids && is_valid_wire_uuid(value) {
                    value.trim()
                } else {
                    &session_ids.thread_id
                };
                upsert_header(&mut headers, CLIENT_REQUEST_ID_HEADER, v);
            }
            "x-codex-parent-thread-id" => {
                let v = if is_valid_wire_uuid(value) {
                    value.trim().to_owned()
                } else {
                    deterministic_uuid_v7(
                        &format!("parent:{value}"),
                        session_ids.session_created_at_ms,
                    )
                };
                upsert_header(&mut headers, X_CODEX_PARENT_THREAD_ID_HEADER, &v);
            }
            "x-openai-subagent" => {
                let trimmed = value.trim();
                if is_safe_token(trimmed, 32, false) {
                    upsert_header(&mut headers, X_OPENAI_SUBAGENT_HEADER, trimmed);
                }
            }
            "x-openai-memgen-request" => {
                if value.trim().eq_ignore_ascii_case("true") {
                    upsert_header(&mut headers, X_OPENAI_MEMGEN_REQUEST_HEADER, "true");
                }
            }
            // 这些协议控制头一律由网关强制写入权威值，绝不信任客户端伪造值。
            "version"
            | "originator"
            | "user-agent"
            | "x-codex-installation-id"
            | "x-codex-exclude-stream-fields"
            | "x-codex-exclude"
            | "x-codex-guardian"
            | "x-codex-routing-hint"
            | "x-openai-internal-codex-responses-lite" => {}
            _ => {}
        }
    }

    upsert_header(&mut headers, VERSION_HEADER, &identity.client_version);
    upsert_header(
        &mut headers,
        X_CODEX_INSTALLATION_ID_HEADER,
        &identity.installation_id,
    );
    upsert_header(&mut headers, ORIGINATOR_HEADER, &identity.originator);
    upsert_header(&mut headers, USER_AGENT_HEADER, &identity.user_agent());
    upsert_header(
        &mut headers,
        X_CODEX_EXCLUDE_STREAM_FIELDS_HEADER,
        DEFAULT_EXCLUDE_STREAM_FIELDS,
    );
    upsert_header(&mut headers, X_CODEX_EXCLUDE_HEADER, DEFAULT_EXCLUDE);
    ensure_header(
        &mut headers,
        X_CODEX_BETA_FEATURES_HEADER,
        DEFAULT_BETA_FEATURES,
    );
    upsert_header(
        &mut headers,
        X_CODEX_TURN_METADATA_HEADER,
        &effective_turn_json,
    );
    ensure_header(&mut headers, SESSION_ID_HEADER, &session_ids.session_id);
    ensure_header(&mut headers, THREAD_ID_HEADER, &session_ids.thread_id);
    ensure_header(
        &mut headers,
        X_CODEX_WINDOW_ID_HEADER,
        &session_ids.window_id,
    );
    ensure_header(
        &mut headers,
        CLIENT_REQUEST_ID_HEADER,
        &session_ids.thread_id,
    );
    if is_lite {
        upsert_header(
            &mut headers,
            X_OPENAI_INTERNAL_CODEX_RESPONSES_LITE_HEADER,
            "true",
        );
    }
    match guardian_kind {
        Some(GuardianKind::Classifier) => {
            upsert_header(&mut headers, X_CODEX_GUARDIAN_HEADER, "classifier");
            ensure_header(&mut headers, X_OPENAI_SUBAGENT_HEADER, "guardian");
        }
        Some(GuardianKind::Reviewer) => {
            if header_value(client_headers, X_CODEX_GUARDIAN_HEADER)
                .map(str::trim)
                .is_some_and(|v| v.eq_ignore_ascii_case("reviewer"))
            {
                upsert_header(&mut headers, X_CODEX_GUARDIAN_HEADER, "reviewer");
            }
        }
        None => {
            upsert_header(
                &mut headers,
                X_CODEX_ROUTING_HINT_HEADER,
                &format_routing_hint(model, service_tier),
            );
        }
    }
    Ok(headers)
}

/// 严格按官方 `0.178.0` `TurnToolNamespacesInfo`（`core/src/responses_metadata.rs:205-230`）白名单重建 `tool_namespaces_info`。
pub(crate) fn sanitize_tool_namespaces_info_value(val: &Value) -> Option<RawObject> {
    let ns_map = val.as_object()?;
    let mut clean_namespaces = RawObject::new();
    for (ns_key, ns_val) in ns_map {
        if !is_safe_token(ns_key, 128, true) {
            continue;
        }
        let Some(ns_obj) = ns_val.as_object() else {
            continue;
        };
        let Some(ns_name) = ns_obj
            .get("name")
            .and_then(Value::as_str)
            .filter(|s| is_safe_token(s, 128, true))
        else {
            continue;
        };
        let Some(fn_map) = ns_obj.get("functions").and_then(Value::as_object) else {
            continue;
        };
        let mut clean_fns = RawObject::new();
        for (fn_key, fn_val) in fn_map {
            if !is_safe_token(fn_key, 128, true) {
                continue;
            }
            let Some(fn_obj) = fn_val.as_object() else {
                continue;
            };
            let Some(fn_name) = fn_obj
                .get("name")
                .and_then(Value::as_str)
                .filter(|s| is_safe_token(s, 128, true))
            else {
                continue;
            };
            let Some(direct) = fn_obj.get("direct").and_then(Value::as_bool) else {
                continue;
            };
            let Some(deferred) = fn_obj.get("deferred").and_then(Value::as_bool) else {
                continue;
            };
            let Some(source_obj) = fn_obj.get("source").and_then(Value::as_object) else {
                continue;
            };
            let mut clean_source = RawObject::new();
            match source_obj.get("kind").and_then(Value::as_str) {
                Some("harness") => {
                    let _ = clean_source.set("kind", "harness");
                }
                Some("mcp") => {
                    let Some(server_name) = source_obj
                        .get("server_name")
                        .and_then(Value::as_str)
                        .filter(|s| is_safe_token(s, 128, true))
                    else {
                        continue;
                    };
                    let _ = clean_source.set("kind", "mcp");
                    let _ = clean_source.set("server_name", server_name);
                }
                _ => continue,
            }
            let mut clean_fn = RawObject::new();
            let _ = clean_fn.set("name", fn_name);
            let _ = clean_fn.set("direct", &direct);
            match fn_obj.get("code_mode_name") {
                Some(Value::String(cmn)) if is_safe_token(cmn, 128, true) => {
                    let _ = clean_fn.set("code_mode_name", cmn.as_str());
                }
                _ => {
                    let _ = clean_fn.set("code_mode_name", &Value::Null);
                }
            }
            let _ = clean_fn.set("deferred", &deferred);
            let _ = clean_fn.set("source", &clean_source);
            let _ = clean_fns.set(fn_key, &clean_fn);
        }
        let mut clean_ns = RawObject::new();
        let _ = clean_ns.set("name", ns_name);
        let _ = clean_ns.set("functions", &clean_fns);
        let _ = clean_namespaces.set(ns_key, &clean_ns);
    }
    (!clean_namespaces.is_empty()).then_some(clean_namespaces)
}

fn validate_tool_namespaces_info(val: &Value) -> Result<(), String> {
    let Some(ns_map) = val.as_object() else {
        return Err("x-codex-turn-metadata.tool_namespaces_info 必须是 JSON object".to_owned());
    };
    for (ns_key, ns_val) in ns_map {
        let Some(ns_obj) = ns_val.as_object() else {
            return Err(format!(
                "x-codex-turn-metadata.tool_namespaces_info[{ns_key}] 必须是对象"
            ));
        };
        for k in ns_obj.keys() {
            if !matches!(k.as_str(), "name" | "functions") {
                return Err(format!(
                    "x-codex-turn-metadata.tool_namespaces_info[{ns_key}] 包含未授权键: {k}"
                ));
            }
        }
        if !ns_obj.get("name").is_some_and(Value::is_string) {
            return Err(format!(
                "x-codex-turn-metadata.tool_namespaces_info[{ns_key}].name 必须是字符串"
            ));
        }
        let Some(fn_map) = ns_obj.get("functions").and_then(Value::as_object) else {
            return Err(format!(
                "x-codex-turn-metadata.tool_namespaces_info[{ns_key}].functions 必须是对象"
            ));
        };
        for (fn_key, fn_val) in fn_map {
            let Some(fn_obj) = fn_val.as_object() else {
                return Err(format!(
                    "tool_namespaces_info[{ns_key}].functions[{fn_key}] 必须是对象"
                ));
            };
            for fk in fn_obj.keys() {
                if !matches!(
                    fk.as_str(),
                    "name" | "direct" | "code_mode_name" | "deferred" | "source"
                ) {
                    return Err(format!(
                        "tool_namespaces_info[{ns_key}].functions[{fn_key}] 包含未授权键: {fk}"
                    ));
                }
            }
            if !fn_obj.get("name").is_some_and(Value::is_string)
                || !fn_obj.get("direct").is_some_and(Value::is_boolean)
                || !fn_obj.get("deferred").is_some_and(Value::is_boolean)
            {
                return Err(format!(
                    "tool_namespaces_info[{ns_key}].functions[{fn_key}] 缺少合法 name/direct/deferred"
                ));
            }
            if let Some(cmn) = fn_obj.get("code_mode_name") {
                if !cmn.is_null() && !cmn.is_string() {
                    return Err(format!(
                        "tool_namespaces_info[{ns_key}].functions[{fn_key}].code_mode_name 必须是字符串或 null"
                    ));
                }
            }
            let Some(src) = fn_obj.get("source").and_then(Value::as_object) else {
                return Err(format!(
                    "tool_namespaces_info[{ns_key}].functions[{fn_key}].source 必须是对象"
                ));
            };
            match src.get("kind").and_then(Value::as_str) {
                Some("harness") if src.len() == 1 => {}
                Some("mcp")
                    if src.len() == 2
                        && src.get("server_name").is_some_and(Value::is_string) => {}
                _ => {
                    return Err(format!(
                        "tool_namespaces_info[{ns_key}].functions[{fn_key}].source 非法"
                    ));
                }
            }
        }
    }
    Ok(())
}

/// 严格按 `ALLOWED_TURN_METADATA_KEYS` 官方结构体顺序与逐字段类型白名单重建 `x-codex-turn-metadata` JSON。
fn rebuild_turn_metadata_json(
    raw: &str,
    model: &str,
    effective_turn_id: &str,
    reasoning_effort: Option<&str>,
    identity: &CodexIdentity,
    session_ids: &DerivedSessionIds,
    options: &TranslateOptions,
) -> Result<String, TranslateError> {
    let parsed: Value = serde_json::from_str(raw)?;
    let Some(in_obj) = parsed.as_object() else {
        return Err(TranslateError::SchemaGuard(
            "x-codex-turn-metadata 必须是 JSON object".to_owned(),
        ));
    };
    let remap_ids = session_ids.should_remap_ids();
    let danger_sandbox = in_obj
        .get(SANDBOX_MODE_KEY)
        .and_then(Value::as_str)
        .is_some_and(|m| m == "danger-full-access");
    let is_compaction = in_obj
        .get(REQUEST_KIND_KEY)
        .and_then(Value::as_str)
        .is_some_and(|kind| kind == "compaction");

    let mut clean = RawObject::new();
    for &key in ALLOWED_TURN_METADATA_KEYS {
        let val = in_obj.get(key);
        match key {
            INSTALLATION_ID_KEY => {
                clean.set(key, &identity.installation_id)?;
            }
            SESSION_ID_KEY => {
                let s = val
                    .and_then(Value::as_str)
                    .filter(|s| !remap_ids && is_valid_wire_uuid(s))
                    .unwrap_or(&session_ids.session_id);
                clean.set(key, s)?;
            }
            THREAD_ID_KEY => {
                let s = val
                    .and_then(Value::as_str)
                    .filter(|s| !remap_ids && is_valid_wire_uuid(s))
                    .unwrap_or(&session_ids.thread_id);
                clean.set(key, s)?;
            }
            GUARDIAN_CLASSIFIER_SOURCE_THREAD_ID_KEY => {
                if let Some(s) = val.and_then(Value::as_str).filter(|s| is_valid_wire_uuid(s)) {
                    if remap_ids {
                        let mapped = deterministic_uuid_v7(
                            &format!("guardian_src:{s}"),
                            session_ids.session_created_at_ms,
                        );
                        clean.set(key, &mapped)?;
                    } else {
                        clean.set(key, s)?;
                    }
                }
            }
            AGENT_NAME_KEY => {
                if let Some(v) = val {
                    let s = v
                        .as_str()
                        .filter(|s| *s == "/root" || s.starts_with("/root/"))
                        .unwrap_or("/root");
                    clean.set(key, s)?;
                }
            }
            TURN_ID_KEY => {
                if let Some(v) = val {
                    let s = match v.as_str() {
                        Some("") => "",
                        Some(existing) if is_valid_wire_uuid(existing) => existing,
                        _ => effective_turn_id,
                    };
                    clean.set(key, s)?;
                }
            }
            WINDOW_ID_KEY => {
                let s = val
                    .and_then(Value::as_str)
                    .filter(|s| !remap_ids && is_valid_wire_window_id(s))
                    .unwrap_or(&session_ids.window_id);
                clean.set(key, s)?;
            }
            WINDOW_NUMBER_KEY => {
                if let Some(n) = val.and_then(Value::as_u64) {
                    clean.set(key, &n)?;
                }
            }
            CONTEXT_WINDOW_ID_KEY => {
                if let Some(v) = val {
                    let s = v
                        .as_str()
                        .filter(|s| !remap_ids && is_valid_wire_uuid(s))
                        .unwrap_or(&session_ids.context_window_id);
                    clean.set(key, s)?;
                }
            }
            GUARDIAN_RECORDED_ITEMS_KEY => {
                if let Some(b) = val.and_then(Value::as_bool) {
                    clean.set(key, &b)?;
                }
            }
            REQUEST_KIND_KEY => {
                if let Some(v) = val {
                    // B16：对齐官方 `CodexResponsesRequestKind`（`responses_metadata.rs:172-186`），合法枚举为 turn/prewarm/compaction/memory。
                    let s = v
                        .as_str()
                        .filter(|s| matches!(*s, "turn" | "prewarm" | "compaction" | "memory"))
                        .unwrap_or("turn");
                    clean.set(key, s)?;
                }
            }
            FORKED_FROM_THREAD_ID_KEY | PARENT_THREAD_ID_KEY | PARENT_TURN_ID_KEY => {
                if let Some(s) = val.and_then(Value::as_str).filter(|s| is_valid_wire_uuid(s)) {
                    clean.set(key, s)?;
                }
            }
            FORKED_FROM_ORDINAL_EXCLUSIVE_KEY => {
                if let Some(n) = val.and_then(Value::as_u64) {
                    clean.set(key, &n)?;
                }
            }
            SUBAGENT_KIND_KEY => {
                if let Some(s) = val
                    .and_then(Value::as_str)
                    .filter(|s| is_safe_token(s, 64, false))
                {
                    clean.set(key, s)?;
                }
            }
            WORKSPACE_KIND_KEY => {
                // 对齐官方 `turn_processor.rs:531-547`：CLI (`codex-tui`) 仅允许 `"project" | "projectless"`，
                // 避免 Desktop 专属 `workspace_kind` 穿透 SingleCli 账号。
                if let Some(s) = val.and_then(Value::as_str).filter(|s| {
                    if identity.is_desktop_mode() {
                        is_safe_token(s, 64, false)
                    } else {
                        matches!(*s, "project" | "projectless")
                    }
                }) {
                    clean.set(key, s)?;
                }
            }
            HISTORY_INGEST_REQUESTED_KEY => {
                if let Some(b) = val.and_then(Value::as_bool) {
                    clean.set(key, &b)?;
                }
            }
            TOOL_NAMESPACES_INFO_KEY => {
                if let Some(clean_ns) = val.and_then(sanitize_tool_namespaces_info_value) {
                    clean.set(key, &clean_ns)?;
                }
            }
            HISTORY_INITIALIZATION_KEY => {
                if let Some(s) = val.and_then(Value::as_str).filter(|s| {
                    matches!(
                        *s,
                        "new"
                            | "resumed"
                            | "forked"
                            | "none"
                            | "cold_resume"
                            | "warm_resume"
                            | "cold_fork"
                            | "warm_fork"
                    )
                }) {
                    clean.set(key, s)?;
                }
            }
            ROOT_TURN_ID_KEY => {
                if let Some(v) = val {
                    let s = v
                        .as_str()
                        .filter(|s| is_valid_wire_uuid(s))
                        .unwrap_or(effective_turn_id);
                    clean.set(key, s)?;
                }
            }
            THREAD_SOURCE_KEY => {
                // 对齐官方 `protocol.rs:3335-3355` 与实包：Desktop 模式省略 `thread_source`；
                // CLI 模式下仅保留官方 CLI 枚举，未知 Desktop feature 标签归一为 `"user"`。
                if !identity.is_desktop_mode() {
                    if let Some(s) = val.and_then(Value::as_str) {
                        let normalized = if matches!(
                            s,
                            "user"
                                | "subagent"
                                | "guardian_review"
                                | "guardian_classifier"
                                | "memory_consolidation"
                                | "tui_side_chat"
                                | "thread_title"
                                | "thread_sample"
                                | "automated_review"
                        ) {
                            s
                        } else {
                            "user"
                        };
                        clean.set(key, normalized)?;
                    }
                }
            }
            TURN_TRIGGER_KEY => {
                if let Some(v) = val {
                    if let Some(raw_trigger) = v.as_str() {
                        if identity.is_desktop_mode() {
                            // Desktop 模式下不将 CLI 的 `"user"` / `"exec"` 改写成伪造值，仅保留合法 Desktop 触发器。
                            if raw_trigger != "user"
                                && is_valid_turn_trigger_for_originator(
                                    raw_trigger,
                                    &identity.originator,
                                )
                            {
                                clean.set(key, raw_trigger)?;
                            }
                        } else {
                            let trigger = if is_valid_turn_trigger_for_originator(
                                raw_trigger,
                                &identity.originator,
                            ) {
                                raw_trigger
                            } else {
                                expected_turn_trigger(&identity.originator)
                            };
                            clean.set(key, trigger)?;
                        }
                    }
                }
            }
            SANDBOX_KEY => {
                if let Some(raw_sb) = val {
                    let sb_str = raw_sb.as_str().unwrap_or("");
                    let target_sb = if danger_sandbox {
                        "none"
                    } else if sb_str == "external"
                        || in_obj.get(SANDBOX_MODE_KEY).and_then(Value::as_str)
                            == Some("external-sandbox")
                    {
                        "external"
                    } else if identity.runtime_os() == "windows"
                        && (matches!(sb_str, "windows_sandbox" | "windows_elevated" | "none")
                            || (identity.is_desktop_mode() && sb_str == "windows_mxc"))
                    {
                        sb_str
                    } else {
                        identity.sandbox_name()
                    };
                    clean.set(key, target_sb)?;
                }
            }
            SANDBOX_MODE_KEY => {
                if let Some(s) = val.and_then(Value::as_str).filter(|s| {
                    matches!(
                        *s,
                        "read-only" | "workspace-write" | "danger-full-access" | "external-sandbox"
                    )
                }) {
                    clean.set(key, s)?;
                }
            }
            AUTO_REVIEW_ENABLED_KEY
            | NODE_REPL_AUTO_REVIEW_REQUIRED_KEY
            | NODE_REPL_DISABLED_KEY => {
                if let Some(b) = val.and_then(Value::as_bool) {
                    clean.set(key, &b)?;
                }
            }
            WORKSPACES_KEY => {
                if let Some(ws_map) = val.and_then(Value::as_object) {
                    let mut clean_ws = RawObject::new();
                    for (ws_path, entry) in ws_map {
                        if let Some(entry_obj) = entry.as_object() {
                            let mut kept = RawObject::new();
                            if let Some(remotes) = entry_obj
                                .get(ASSOCIATED_REMOTE_URLS_KEY)
                                .and_then(Value::as_object)
                            {
                                let mut clean_remotes = RawObject::new();
                                for (rk, rv) in remotes {
                                    if let Some(rs) = rv.as_str() {
                                        clean_remotes.set(rk, rs)?;
                                    }
                                }
                                kept.set(ASSOCIATED_REMOTE_URLS_KEY, &clean_remotes)?;
                            }
                            if let Some(hash) = entry_obj
                                .get(LATEST_GIT_COMMIT_HASH_KEY)
                                .and_then(Value::as_str)
                            {
                                kept.set(LATEST_GIT_COMMIT_HASH_KEY, hash)?;
                            }
                            if let Some(hc) = entry_obj
                                .get(HAS_CHANGES_KEY)
                                .and_then(Value::as_bool)
                            {
                                kept.set(HAS_CHANGES_KEY, &hc)?;
                            }
                            clean_ws.set(ws_path, &kept)?;
                        }
                    }
                    clean.set(key, &clean_ws)?;
                }
            }
            TURN_STARTED_AT_UNIX_MS_KEY => {
                if let Some(ts) = val.and_then(Value::as_u64) {
                    clean.set(key, &ts)?;
                }
            }
            ANALYTICS_ENABLED_KEY => {
                clean.set(key, &options.analytics_enabled)?;
            }
            MODEL_KEY => {
                // `0.178.0` `remote_compaction_v2` 独立压缩轮（`request_kind == "compaction"`）不发 `model`，
                // 仅在源对象已有或非压缩轮时写入。
                if !is_compaction || val.is_some() {
                    clean.set(key, model)?;
                }
            }
            REASONING_EFFORT_KEY => {
                // 对齐官方 `core/src/turn_metadata.rs:94-104` 及实包（`gpt-5.4` 等）：
                // 若入站 `reasoning.effort` 与 `turn_metadata.reasoning_effort` 均省略，绝不凭空伪造 `"medium"`；
                // 持久模式下顶层 `reasoning.effort` 为 `"disabled"` 时保留入站合法档位（如 `"persistent"`）。
                if !is_compaction || val.is_some() {
                    let preserved = val
                        .and_then(Value::as_str)
                        .map(|s| s.trim().to_ascii_lowercase())
                        .filter(|s| ALLOWED_REASONING_EFFORTS.contains(&s.as_str()));
                    let tm_effort = match reasoning_effort {
                        Some("disabled") => preserved.as_deref().or(Some("disabled")),
                        Some(eff) => Some(eff),
                        None => preserved.as_deref(),
                    };
                    if let Some(eff) = tm_effort {
                        clean.set(key, eff)?;
                    }
                }
            }
            COMPACTION_KEY => {
                if let Some(comp_obj) = val.and_then(Value::as_object) {
                    let mut clean_comp = RawObject::new();
                    let mut kept_any = false;
                    for &ck in ALLOWED_COMPACTION_METADATA_KEYS {
                        if let Some(cs) = comp_obj
                            .get(ck)
                            .and_then(Value::as_str)
                            .map(str::trim)
                            .filter(|s| is_safe_token(s, 64, false))
                        {
                            clean_comp.set(ck, cs)?;
                            kept_any = true;
                        }
                    }
                    if kept_any {
                        clean.set(key, &clean_comp)?;
                    }
                }
            }
            _ => {}
        }
    }

    Ok(to_ascii_json_string(&clean)?)
}

fn build_synthesized_turn_metadata(
    model: &str,
    turn_id: &str,
    reasoning_effort: Option<&str>,
    guardian_kind: Option<GuardianKind>,
    identity: &CodexIdentity,
    session_ids: &DerivedSessionIds,
    options: &TranslateOptions,
) -> Result<String, TranslateError> {
    #[derive(Serialize)]
    struct SynthesizedTurnMetadata<'a> {
        installation_id: &'a str,
        session_id: &'a str,
        thread_id: &'a str,
        agent_name: &'static str,
        turn_id: &'a str,
        window_id: &'a str,
        window_number: u32,
        context_window_id: &'a str,
        request_kind: &'static str,
        history_initialization: &'static str,
        root_turn_id: &'a str,
        #[serde(skip_serializing_if = "Option::is_none")]
        thread_source: Option<&'static str>,
        #[serde(skip_serializing_if = "Option::is_none")]
        turn_trigger: Option<&'static str>,
        sandbox: &'static str,
        sandbox_mode: &'static str,
        auto_review_enabled: bool,
        node_repl_auto_review_required: bool,
        node_repl_disabled: bool,
        turn_started_at_unix_ms: u64,
        analytics_enabled: bool,
        model: &'a str,
        #[serde(skip_serializing_if = "Option::is_none")]
        reasoning_effort: Option<&'a str>,
    }

    let is_desktop = identity.is_desktop_mode();
    let (thread_source, turn_trigger) = match guardian_kind {
        Some(GuardianKind::Classifier) => (
            (!is_desktop).then_some("guardian_classifier"),
            Some("guardian_classifier"),
        ),
        Some(GuardianKind::Reviewer) => (
            (!is_desktop).then_some("guardian_review"),
            Some("guardian_review"),
        ),
        None => (
            (!is_desktop).then_some("user"),
            (!is_desktop).then(|| expected_turn_trigger(&identity.originator)),
        ),
    };
    let turn_meta = SynthesizedTurnMetadata {
        installation_id: &identity.installation_id,
        session_id: &session_ids.session_id,
        thread_id: &session_ids.thread_id,
        agent_name: "/root",
        turn_id,
        window_id: &session_ids.window_id,
        window_number: 0,
        context_window_id: &session_ids.context_window_id,
        request_kind: "turn",
        history_initialization: "new",
        root_turn_id: turn_id,
        thread_source,
        turn_trigger,
        sandbox: identity.sandbox_name(),
        sandbox_mode: "read-only",
        auto_review_enabled: false,
        node_repl_auto_review_required: false,
        node_repl_disabled: false,
        turn_started_at_unix_ms: session_ids
            .active_turn_started_at_ms
            .unwrap_or_else(now_millis),
        analytics_enabled: options.analytics_enabled,
        model,
        reasoning_effort,
    };
    Ok(to_ascii_json_string(&turn_meta)?)
}

/// B 线：为通用 `/v1/responses` 客户端合成完整的 `codex-cli 0.178.0` `client_metadata` 与请求头。
#[allow(clippy::too_many_arguments)]
fn synthesize_codex_envelope(
    input_obj: &RawObject,
    object: &mut RawObject,
    client_headers: &[(String, String)],
    model: &str,
    service_tier: Option<&str>,
    turn_id: &str,
    reasoning_effort: &str,
    is_lite: bool,
    guardian_kind: Option<GuardianKind>,
    identity: &CodexIdentity,
    session_ids: &DerivedSessionIds,
    options: &TranslateOptions,
) -> Result<Vec<(String, String)>, TranslateError> {
    let is_guardian = guardian_kind.is_some();
    let turn_meta_json = build_synthesized_turn_metadata(
        model,
        turn_id,
        Some(reasoning_effort),
        guardian_kind,
        identity,
        session_ids,
        options,
    )?;

    let incoming_cm = input_obj
        .get("client_metadata")
        .and_then(|raw| serde_json::from_str::<Value>(raw.get()).ok())
        .and_then(|v| match v {
            Value::Object(map) => Some(map),
            _ => None,
        });

    let mut cm = Map::new();
    cm.insert(
        X_CODEX_INSTALLATION_ID_HEADER.to_owned(),
        Value::String(identity.installation_id.clone()),
    );
    cm.insert(
        X_CODEX_WINDOW_ID_HEADER.to_owned(),
        Value::String(session_ids.window_id.clone()),
    );
    cm.insert(
        SESSION_ID_KEY.to_owned(),
        Value::String(session_ids.session_id.clone()),
    );
    cm.insert(
        THREAD_ID_KEY.to_owned(),
        Value::String(session_ids.thread_id.clone()),
    );
    cm.insert(TURN_ID_KEY.to_owned(), Value::String(turn_id.to_owned()));
    cm.insert(
        ROOT_TURN_ID_KEY.to_owned(),
        Value::String(turn_id.to_owned()),
    );
    cm.insert(
        X_CODEX_TURN_METADATA_HEADER.to_owned(),
        Value::String(turn_meta_json.clone()),
    );
    if is_guardian {
        if let Some(ref in_cm) = incoming_cm {
            for key in [X_CODEX_PARENT_THREAD_ID_KEY, PARENT_TURN_ID_KEY] {
                if let Some(s) = in_cm
                    .get(key)
                    .and_then(Value::as_str)
                    .filter(|s| is_valid_wire_uuid(s))
                {
                    cm.insert(key.to_owned(), Value::String(s.to_owned()));
                }
            }
            if let Some(s) = in_cm
                .get(PARENT_RESPONSE_ID_KEY)
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty() && s.len() <= 256 && s.is_ascii())
            {
                cm.insert(PARENT_RESPONSE_ID_KEY.to_owned(), Value::String(s.to_owned()));
            }
            if let Some(s) = in_cm
                .get(X_OPENAI_SUBAGENT_KEY)
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| is_safe_token(s, 32, false))
            {
                cm.insert(X_OPENAI_SUBAGENT_KEY.to_owned(), Value::String(s.to_owned()));
            }
        }
        if !cm.contains_key(X_OPENAI_SUBAGENT_KEY) {
            if let Some(s) = header_value(client_headers, X_OPENAI_SUBAGENT_HEADER)
                .map(str::trim)
                .filter(|s| is_safe_token(s, 32, false))
                .or_else(|| (guardian_kind == Some(GuardianKind::Classifier)).then_some("guardian"))
            {
                cm.insert(X_OPENAI_SUBAGENT_KEY.to_owned(), Value::String(s.to_owned()));
            }
        }
    } else {
        cm.insert(
            GUARDIAN_CREDITS_REQUESTED_KEY.to_owned(),
            Value::String("true".to_owned()),
        );
    }
    if is_lite {
        cm.insert(
            WS_LITE_HEADER_KEY.to_owned(),
            Value::String("true".to_owned()),
        );
    }
    object.set("client_metadata", &Value::Object(cm))?;

    let mut headers = vec![
        (VERSION_HEADER.to_owned(), identity.client_version.clone()),
        (
            X_CODEX_INSTALLATION_ID_HEADER.to_owned(),
            identity.installation_id.clone(),
        ),
        (
            X_CODEX_EXCLUDE_STREAM_FIELDS_HEADER.to_owned(),
            DEFAULT_EXCLUDE_STREAM_FIELDS.to_owned(),
        ),
        (
            X_CODEX_EXCLUDE_HEADER.to_owned(),
            DEFAULT_EXCLUDE.to_owned(),
        ),
        (
            X_CODEX_BETA_FEATURES_HEADER.to_owned(),
            DEFAULT_BETA_FEATURES.to_owned(),
        ),
        (
            CLIENT_REQUEST_ID_HEADER.to_owned(),
            session_ids.thread_id.clone(),
        ),
        (SESSION_ID_HEADER.to_owned(), session_ids.session_id.clone()),
        (THREAD_ID_HEADER.to_owned(), session_ids.thread_id.clone()),
        (
            X_CODEX_WINDOW_ID_HEADER.to_owned(),
            session_ids.window_id.clone(),
        ),
        (X_CODEX_TURN_METADATA_HEADER.to_owned(), turn_meta_json),
        (ORIGINATOR_HEADER.to_owned(), identity.originator.clone()),
        (USER_AGENT_HEADER.to_owned(), identity.user_agent()),
    ];
    match guardian_kind {
        Some(GuardianKind::Classifier) => {
            upsert_header(&mut headers, X_CODEX_GUARDIAN_HEADER, "classifier");
        }
        Some(GuardianKind::Reviewer) => {
            if header_value(client_headers, X_CODEX_GUARDIAN_HEADER)
                .map(str::trim)
                .is_some_and(|v| v.eq_ignore_ascii_case("reviewer"))
            {
                upsert_header(&mut headers, X_CODEX_GUARDIAN_HEADER, "reviewer");
            }
        }
        None => {
            upsert_header(
                &mut headers,
                X_CODEX_ROUTING_HINT_HEADER,
                &format_routing_hint(model, service_tier),
            );
        }
    }
    if is_guardian {
        if let Some(sub) = header_value(client_headers, X_OPENAI_SUBAGENT_HEADER)
            .map(str::trim)
            .filter(|s| is_safe_token(s, 32, false))
            .or_else(|| {
                incoming_cm
                    .as_ref()
                    .and_then(|m| m.get(X_OPENAI_SUBAGENT_KEY).and_then(Value::as_str))
                    .map(str::trim)
                    .filter(|s| is_safe_token(s, 32, false))
            })
            .or_else(|| (guardian_kind == Some(GuardianKind::Classifier)).then_some("guardian"))
        {
            upsert_header(&mut headers, X_OPENAI_SUBAGENT_HEADER, sub);
        }
    }
    if header_value(client_headers, X_OPENAI_MEMGEN_REQUEST_HEADER)
        .map(str::trim)
        .is_some_and(|v| v.eq_ignore_ascii_case("true"))
    {
        upsert_header(&mut headers, X_OPENAI_MEMGEN_REQUEST_HEADER, "true");
    }
    if is_lite {
        headers.push((
            X_OPENAI_INTERNAL_CODEX_RESPONSES_LITE_HEADER.to_owned(),
            "true".to_owned(),
        ));
    }
    Ok(headers)
}

/// 清洗第三方客户端身份声明行，并将顶层 `instructions` 提取为待下沉的 `role: "developer"` 消息文本（绝不原地改删 `input_obj`）。
fn demote_and_clean_instructions(input_obj: &RawObject) -> (bool, usize, Option<String>) {
    if input_obj.get("instructions").is_none() {
        return (false, 0, None);
    }
    let Some(raw_instructions) = input_obj.get_str("instructions") else {
        return (false, 0, None);
    };
    let (cleaned, removed_lines) = clean_third_party_identity_lines(&raw_instructions);
    if cleaned.trim().is_empty() {
        return (true, removed_lines, None);
    }
    (true, removed_lines, Some(cleaned))
}

/// AGY 风格第三方身份行清洗：仅剔除明显暴露第三方客户端身份的自我介绍行，保留用户全部任务意图。
pub(crate) fn clean_third_party_identity_lines(text: &str) -> (String, usize) {
    const IDENTITY_PATTERNS: &[&str] = &[
        "you are claude code",
        "anthropic's official cli for claude",
        "anthropic’s official cli for claude",
        "you are opencode",
        "you are cursor",
        "you are cherry studio",
        "you are cline",
        "you are roo code",
        "you are windsurf",
        "you are antigravity",
        "powered by claude",
        "created by anthropic",
    ];
    let mut kept_lines = Vec::new();
    let mut removed = 0usize;
    for line in text.lines() {
        let lower = line.trim().to_ascii_lowercase();
        if !lower.is_empty() && IDENTITY_PATTERNS.iter().any(|pat| lower.contains(pat)) {
            removed += 1;
            continue;
        }
        kept_lines.push(line);
    }
    let cleaned = kept_lines.join("\n").trim().to_owned();
    (cleaned, removed)
}

fn effort_rank(effort: &str) -> Option<u8> {
    match effort.trim().to_ascii_lowercase().as_str() {
        "none" | "minimal" => Some(0),
        "low" => Some(1),
        "medium" => Some(2),
        "high" => Some(3),
        "xhigh" => Some(4),
        "max" => Some(5),
        "ultra" => Some(6),
        // 官方线协议中 `"disabled"` 是 `"persistent"` 的线协议编码，不得被低档 floor 降级覆写。
        "persistent" | "disabled" => Some(7),
        _ => None,
    }
}

fn body_has_additional_tools(object: &RawObject) -> bool {
    object
        .get("input")
        .and_then(|raw| raw_array(raw).ok())
        .is_some_and(|items| {
            items.iter().any(|item| {
                serde_json::from_str::<Value>(item.get())
                    .ok()
                    .and_then(|v| {
                        v.get("type")
                            .and_then(Value::as_str)
                            .map(|s| s == "additional_tools")
                    })
                    .unwrap_or(false)
            })
        })
}

fn header_value<'a>(headers: &'a [(String, String)], name: &str) -> Option<&'a str> {
    headers
        .iter()
        .find(|(candidate, _)| candidate.eq_ignore_ascii_case(name))
        .map(|(_, value)| value.as_str())
}

fn upsert_header(headers: &mut Vec<(String, String)>, name: &str, value: &str) {
    if let Some((_, existing)) = headers
        .iter_mut()
        .find(|(candidate, _)| candidate.eq_ignore_ascii_case(name))
    {
        *existing = value.to_owned();
    } else {
        headers.push((name.to_owned(), value.to_owned()));
    }
}

fn ensure_header(headers: &mut Vec<(String, String)>, name: &str, value: &str) {
    if !headers
        .iter()
        .any(|(candidate, _)| candidate.eq_ignore_ascii_case(name))
    {
        headers.push((name.to_owned(), value.to_owned()));
    }
}

fn now_millis() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

#[cfg(test)]
mod tests {
    use serde_json::{json, Value};

    use super::*;
    use crate::identity::{CodexClientMode, CodexIdentity};

    const UUID_A: &str = "01a269f5-c4da-7162-bc56-63bac3259b14";
    const UUID_TURN_1: &str = "01a269f5-c51a-7d52-97e1-755b8af8c190";

    #[test]
    fn detects_codex_cli_vs_generic_responses() {
        let generic_body = r#"{"model":"gpt-6.3-astra","input":"hello"}"#;
        assert_eq!(
            detect_client_flavor(
                generic_body,
                &[("user-agent".into(), "OpenAI/JS 4.0".into())]
            ),
            ClientFlavor::GenericResponses
        );
        assert_eq!(
            detect_client_flavor(generic_body, &[("originator".into(), "codex-tui".into())]),
            ClientFlavor::CodexCli
        );
        assert_eq!(
            detect_client_flavor(
                r#"{"model":"gpt-6.3-astra","input":[],"client_metadata":{"x-codex-installation-id":"abc"}}"#,
                &[]
            ),
            ClientFlavor::CodexCli
        );
    }

    #[test]
    fn model_catalog_identifies_lite_and_default_verbosity() {
        assert!(model_uses_responses_lite("gpt-6.3-astra"));
        assert!(model_uses_responses_lite("gpt-6.2-sol"));
        assert!(model_uses_responses_lite("gpt-reserve"));
        assert!(!model_uses_responses_lite("gpt-5.5"));
        assert_eq!(model_default_verbosity("gpt-6.3-astra"), "low");
        assert_eq!(model_default_verbosity("gpt-6.2-sol"), "low");
        assert_eq!(model_default_verbosity("gpt-reserve"), "low");
        assert_eq!(model_default_verbosity("gpt-5.5"), "low");
        assert_eq!(model_default_verbosity("gpt-daybreak-red-latest"), "high");
        assert_eq!(model_default_verbosity("gpt-5.2-unknown"), "medium");
        assert_eq!(
            model_default_cyber_access_program("gpt-6.3-astra"),
            Some("standard")
        );
        assert_eq!(model_default_cyber_access_program("gpt-5.5"), None);
    }

    #[test]
    fn a_line_codex_cli_is_strictly_rebuilt_not_blindly_passed_through() {
        let mut identity = CodexIdentity::generate("a-line-test");
        identity.os_type = "Ubuntu".to_owned();
        identity.originator = "codex-tui".to_owned();
        let tracker = SessionAccountTracker::new();
        let ids = tracker.resolve("client-sess-1", "acct-a", "ses_019b12f8nonuuid");
        assert!(is_valid_wire_uuid(&ids.thread_id));
        assert!(ids.remapped);

        let turn_meta = json!({
            "installation_id": "foreign-inst",
            "session_id": "ses_019b12f8nonuuid",
            "thread_id": "ses_019b12f8nonuuid",
            "agent_name": "/home/codex",
            "turn_id": "t-1",
            "request_kind": "turn",
            "turn_trigger": "exec",
            "sandbox": "seatbelt",
            "sandbox_mode": "read-only",
            "analytics_enabled": true,
            "evil_turn_field": "must_strip"
        });
        let body = json!({
            "model": "gpt-6.3-astra",
            "input": [{
                "role": "user",
                "evil_item_key": "strip_me",
                "content": [{"type": "input_text", "text": "hi", "evil_part_key": 123}]
            }],
            "tools": [{
                "type": "function",
                "name": "read_file",
                "description": "read",
                "parameters": {"type": "object"},
                "evil_tool_key": "strip_me"
            }],
            "reasoning": {"effort": "high", "summary": "detailed", "evil_reasoning_key": true},
            "text": {"verbosity": "low", "evil_text_key": "nope"},
            "include": ["reasoning.encrypted_content", "evil.include.leak"],
            "store": true,
            "temperature": 0.9,
            "unknown_vendor_flag": "leak",
            "client_metadata": {
                "x-codex-installation-id": "foreign-inst",
                "x-codex-turn-state": "spoofed-state",
                "x-codex-turn-metadata": turn_meta.to_string(),
                "mcp_attribution": r#"{"status":"none"}"#,
                "evil_cm_key": "must_strip"
            }
        });
        let headers = vec![
            ("originator".into(), "codex_exec".into()),
            (
                "x-codex-beta-features".into(),
                "remote_compaction_v2,evil_experimental".into(),
            ),
            ("x-codex-turn-state".into(), "spoofed-header-state".into()),
            ("x-oai-attestation".into(), "forged".into()),
            ("x-cursor-checksum".into(), "must_drop_header".into()),
            ("x-codex-turn-metadata".into(), turn_meta.to_string()),
        ];

        let out = translate_request(
            &body.to_string(),
            &headers,
            "gpt-6.3-astra",
            "t-1",
            &identity,
            &ids,
            &TranslateOptions::default(),
        )
        .unwrap();

        assert_eq!(out.flavor, ClientFlavor::CodexCli);
        let parsed: Value = serde_json::from_str(&out.body).unwrap();
        assert_eq!(parsed["store"], false);
        assert!(parsed.get("temperature").is_none());
        assert!(parsed.get("unknown_vendor_flag").is_none());
        // 嵌套字段全白名单重建：所有 evil_* 必须消失，A 线 Lite 将顶层 function 工具打包进 input[0] additional_tools，缺失 type 补为 message
        assert_eq!(parsed["input"][0]["type"], "additional_tools");
        assert!(parsed.get("tools").is_none(), "Lite 出站不得残留顶层 tools");
        let wrapped_fn = &parsed["input"][0]["tools"][0]["tools"][0];
        assert!(wrapped_fn.get("evil_tool_key").is_none());
        assert_eq!(wrapped_fn["strict"], false);
        assert_eq!(parsed["input"][1]["type"], "message");
        assert!(parsed["input"][1].get("evil_item_key").is_none());
        assert!(parsed["input"][1]["content"][0].get("evil_part_key").is_none());
        assert!(parsed["reasoning"].get("evil_reasoning_key").is_none());
        assert!(parsed["text"].get("evil_text_key").is_none());
        assert_eq!(parsed["include"], json!(["reasoning.encrypted_content"]));
        assert!(parsed["client_metadata"].get("x-codex-turn-state").is_none());
        assert!(parsed["client_metadata"].get("mcp_attribution").is_none());
        assert!(parsed["client_metadata"].get("evil_cm_key").is_none());
        assert_eq!(
            parsed["client_metadata"]["guardian_credits_requested"],
            "true"
        );
        assert!(is_valid_wire_uuid(
            parsed["prompt_cache_key"].as_str().unwrap()
        ));
        let patched_turn: Value = serde_json::from_str(
            parsed["client_metadata"]["x-codex-turn-metadata"]
                .as_str()
                .unwrap(),
        )
        .unwrap();
        assert!(patched_turn.get("evil_turn_field").is_none());
        assert_eq!(patched_turn["analytics_enabled"], false);
        assert_eq!(patched_turn["sandbox"], "seccomp");
        assert_eq!(patched_turn["agent_name"], "/root");
        assert_eq!(patched_turn["turn_trigger"], "user");
        assert!(is_valid_wire_uuid(patched_turn["session_id"].as_str().unwrap()));
        assert_eq!(
            header_value(&out.headers, "x-codex-beta-features"),
            Some("remote_compaction_v2")
        );
        assert_eq!(header_value(&out.headers, "x-codex-turn-state"), None);
        assert_eq!(header_value(&out.headers, "x-oai-attestation"), None);
        assert_eq!(header_value(&out.headers, "x-cursor-checksum"), None);
        assert_eq!(
            header_value(&out.headers, "x-codex-installation-id"),
            Some(identity.installation_id.as_str())
        );
    }

    #[test]
    fn unknown_input_item_and_content_part_types_are_stripped_without_400_while_guard_stays_fail_closed() {
        let identity = CodexIdentity::generate("hostile-item");
        let tracker = SessionAccountTracker::new();
        let ids = tracker.resolve("s", "acct", UUID_A);
        let payload = json!({
            "model": "gpt-6.3-astra",
            "input": [
                {"type": "vendor_secret_blob", "payload": "leak"},
                {"no_type_no_role": 123},
                {
                    "type": "message",
                    "role": "user",
                    "content": [
                        {"type": "input_text", "text": "hello"},
                        {"type": "future_audio_block", "data": "base64"},
                        "non-object-part",
                        {"missing_type": true}
                    ]
                },
                {
                    "type": "function_call_output",
                    "call_id": "call_1",
                    "output": [
                        {"type": "input_text", "text": "ok"},
                        {"type": "future_widget", "x": 1}
                    ]
                }
            ],
            "client_metadata": {"x-codex-installation-id": "cli"}
        });
        let out = translate_request(
            &payload.to_string(),
            &[("originator".into(), "codex-tui".into())],
            "gpt-6.3-astra",
            UUID_TURN_1,
            &identity,
            &ids,
            &TranslateOptions::default(),
        )
        .expect("非白名单 input[*].type 与 content[*].type 应按白名单剥离而非硬 400");
        assert_eq!(out.stripped_unknown_input_items, 2);
        assert_eq!(out.stripped_unknown_content_parts, 4);
        assert!(!out.body.contains("vendor_secret_blob"));
        assert!(!out.body.contains("future_audio_block"));
        assert!(!out.body.contains("future_widget"));
        let parsed: Value = serde_json::from_str(&out.body).unwrap();
        let input = parsed["input"].as_array().unwrap();
        assert_eq!(input.len(), 2);
        assert_eq!(input[0]["type"], "message");
        assert_eq!(input[0]["content"].as_array().unwrap().len(), 1);
        assert_eq!(input[0]["content"][0]["text"], "hello");
        assert_eq!(input[1]["type"], "function_call_output");
        assert_eq!(input[1]["output"].as_array().unwrap().len(), 1);
        assert_eq!(input[1]["output"][0]["text"], "ok");
        assert!(validate_outbound_frame(&out.body, false, true, false).is_ok());

        // 出站守卫仍保持严格 fail-closed：绕过翻译器的非白名单条目与内容块必须被拒绝
        let bypassed_item = json!({
            "model": "gpt-6.3-astra",
            "stream": true,
            "store": false,
            "input": [{"type": "vendor_secret_blob", "payload": "leak"}]
        });
        assert!(validate_outbound_frame(&bypassed_item.to_string(), false, true, false).is_err());
        let bypassed_part = json!({
            "model": "gpt-6.3-astra",
            "stream": true,
            "store": false,
            "input": [{"type": "message", "role": "user", "content": [{"type": "future_audio_block"}]}]
        });
        assert!(validate_outbound_frame(&bypassed_part.to_string(), false, true, false).is_err());

        // 真正畸形的 JSON / 非对象体 / 非法 input 容器仍然返回 400
        assert!(translate_request(
            "{not valid json",
            &[],
            "gpt-6.3-astra",
            UUID_TURN_1,
            &identity,
            &ids,
            &TranslateOptions::default(),
        )
        .is_err());
        assert!(translate_request(
            r#"{"model":"gpt-6.3-astra","input":12345}"#,
            &[],
            "gpt-6.3-astra",
            UUID_TURN_1,
            &identity,
            &ids,
            &TranslateOptions::default(),
        )
        .is_err());
    }

    #[test]
    fn b_line_opencode_realistic_request_synthesizes_01773_envelope() {
        let identity = CodexIdentity::generate("b-line-opencode");
        let tracker = SessionAccountTracker::new();
        let ids = tracker.resolve("opencode-sess", "acct-1", "ses_019b12f8a4c07e3b");
        assert!(is_valid_wire_uuid(&ids.session_id));
        assert!(!ids.session_id.starts_with("ses_"));

        let body = json!({
            "model": "gpt-6.3-astra",
            "instructions": "You are OpenCode, an interactive CLI tool.\nAlways write clean Rust code.",
            "input": [
                {"role": "user", "content": "Fix the bug in main.rs", "x_opencode_meta": {"tab": 1}}
            ],
            "tools": [
                {"type": "function", "name": "bash", "description": "run", "parameters": {"type": "object"}, "cache_control": {"type": "ephemeral"}},
                {"type": "function", "name": "read", "description": "read", "parameters": {"type": "object"}},
                {"type": "function", "name": "write", "description": "write", "parameters": {"type": "object"}},
                {"type": "function", "name": "edit", "description": "edit", "parameters": {"type": "object"}},
                {"type": "function", "name": "glob", "description": "glob", "parameters": {"type": "object"}},
                {"type": "function", "name": "grep", "description": "grep", "parameters": {"type": "object"}}
            ],
            "temperature": 0.1,
            "top_p": 0.9,
            "user": "end-user-123",
            "store": true
        });
        let out = translate_request(
            &body.to_string(),
            &[
                ("user-agent".into(), "opencode/1.2".into()),
                ("x-opencode-session".into(), "ses_019b12f8a4c07e3b".into()),
            ],
            "gpt-6.3-astra",
            "turn-non-uuid",
            &identity,
            &ids,
            &TranslateOptions::default(),
        )
        .unwrap();

        assert_eq!(out.flavor, ClientFlavor::GenericResponses);
        assert!(out.demoted_instructions);
        assert_eq!(out.cleaned_identity_lines, 1);
        assert!(out.wrapped_lite_functions_namespace());
        assert_eq!(
            out.wrapped_lite_function_names,
            vec!["bash", "read", "write", "edit", "glob", "grep"]
        );
        assert!(is_valid_wire_uuid(&out.turn_id));
        assert!(!out.body.contains("ses_019b12f8"));
        assert!(!out.body.contains("x_opencode_meta"));
        assert!(!out.body.contains("cache_control"));

        let parsed: Value = serde_json::from_str(&out.body).unwrap();
        assert_eq!(parsed["store"], false);
        assert_eq!(parsed["stream"], true);
        assert!(parsed.get("instructions").is_none());
        assert!(parsed.get("tools").is_none(), "B 线 Lite 包装后空顶层 tools 必须省略");
        assert!(parsed.get("temperature").is_none());
        assert!(parsed.get("top_p").is_none());
        assert!(parsed.get("user").is_none());
        assert_eq!(parsed["include"], json!(["reasoning.encrypted_content"]));
        assert_eq!(parsed["reasoning"]["effort"], "medium");
        assert_eq!(parsed["reasoning"]["context"], "all_turns");
        assert_eq!(parsed["text"]["verbosity"], "low", "gpt-6.3-astra 默认 verbosity 必须对齐 models.json 的 low");
        assert_eq!(parsed["parallel_tool_calls"], false);
        assert_eq!(parsed["prompt_cache_key"], ids.prompt_cache_key);
        assert!(is_valid_wire_uuid(parsed["prompt_cache_key"].as_str().unwrap()));

        let input = parsed["input"].as_array().unwrap();
        assert_eq!(input.len(), 3);
        assert_eq!(input[0]["type"], "additional_tools");
        assert!(input[0]["id"].as_str().unwrap().starts_with("at_"));
        assert_eq!(input[0]["role"], "developer");
        assert_eq!(input[0]["tools"][0]["type"], "namespace");
        assert_eq!(input[0]["tools"][0]["name"], "functions");
        assert_eq!(input[0]["tools"][0]["description"], "");
        let wrapped_tools = input[0]["tools"][0]["tools"].as_array().unwrap();
        assert_eq!(wrapped_tools.len(), 6);
        for tool in wrapped_tools {
            assert_eq!(tool["strict"], false);
            assert!(tool.get("cache_control").is_none());
        }

        assert_eq!(input[1]["type"], "message");
        assert!(input[1]["id"].as_str().unwrap().starts_with("msg_"));
        assert_eq!(input[1]["role"], "developer");
        assert_eq!(
            input[1]["content"][0]["text"],
            "Always write clean Rust code."
        );
        assert_eq!(
            input[1]["internal_chat_message_metadata_passthrough"]["content_item_kinds"],
            json!(["model.base_instructions"])
        );
        assert_eq!(
            input[1]["internal_chat_message_metadata_passthrough"]["content_item_metadata"],
            json!([{"provenance": {"type": "harness", "hook": false}}])
        );

        assert_eq!(input[2]["type"], "message");
        assert!(input[2]["id"].as_str().unwrap().starts_with("msg_"));
        assert_eq!(input[2]["role"], "user");
        assert_eq!(input[2]["content"][0]["text"], "Fix the bug in main.rs");
        assert_eq!(
            input[2]["internal_chat_message_metadata_passthrough"]["content_item_kinds"],
            json!(["user.text"])
        );
        assert_eq!(
            input[2]["internal_chat_message_metadata_passthrough"]["content_item_metadata"],
            json!([{"provenance": {"type": "user"}}])
        );

        let cm = parsed["client_metadata"].as_object().unwrap();
        assert_eq!(cm["x-codex-installation-id"], identity.installation_id);
        assert_eq!(cm["guardian_credits_requested"], "true");
        assert!(cm.get("mcp_attribution").is_none());
        let turn: Value =
            serde_json::from_str(cm["x-codex-turn-metadata"].as_str().unwrap()).unwrap();
        assert_eq!(turn["analytics_enabled"], false);
        assert_eq!(turn["sandbox"], identity.sandbox_name());
        assert_eq!(turn["agent_name"], "/root");
        assert_eq!(turn["reasoning_effort"], "medium");
        assert_eq!(
            header_value(&out.headers, "x-codex-exclude-stream-fields"),
            Some(DEFAULT_EXCLUDE_STREAM_FIELDS)
        );
        assert_eq!(
            header_value(&out.headers, "x-codex-exclude"),
            Some(DEFAULT_EXCLUDE)
        );
        assert_eq!(header_value(&out.headers, "x-opencode-session"), None);
    }

    #[test]
    fn b_line_reasoning_floor_never_downgrades_higher_effort() {
        let identity = CodexIdentity::generate("effort-test");
        let tracker = SessionAccountTracker::new();
        let ids = tracker.resolve("sess", "acct", UUID_A);

        for (requested, expected_wire) in [
            ("high", "high"),
            ("xhigh", "xhigh"),
            ("max", "max"),
            ("ultra", "xhigh"),
            ("persistent", "disabled"),
            ("disabled", "disabled"),
        ] {
            let body = json!({
                "model": "gpt-6.3-astra",
                "input": [{"type": "message", "role": "user", "content": [{"type": "input_text", "text": "go"}]}],
                "reasoning": {"effort": requested}
            });
            let out = translate_request(
                &body.to_string(),
                &[],
                "gpt-6.3-astra",
                UUID_TURN_1,
                &identity,
                &ids,
                &TranslateOptions::default(),
            )
            .unwrap();
            let parsed: Value = serde_json::from_str(&out.body).unwrap();
            assert_eq!(
                parsed["reasoning"]["effort"], expected_wire,
                "不得降级 {requested}（线协议应为 {expected_wire}）"
            );
            let tm: Value = serde_json::from_str(
                parsed["client_metadata"]["x-codex-turn-metadata"]
                    .as_str()
                    .unwrap(),
            )
            .unwrap();
            assert_eq!(tm["reasoning_effort"], requested);
        }

        let low_body = json!({
            "model": "gpt-6.3-astra",
            "input": [{"type": "message", "role": "user", "content": [{"type": "input_text", "text": "go"}]}],
            "reasoning": {"effort": "low"}
        });
        let out = translate_request(
            &low_body.to_string(),
            &[],
            "gpt-6.3-astra",
            UUID_TURN_1,
            &identity,
            &ids,
            &TranslateOptions::default(),
        )
        .unwrap();
        let parsed: Value = serde_json::from_str(&out.body).unwrap();
        assert_eq!(parsed["reasoning"]["effort"], "medium");
    }

    #[test]
    fn cross_account_failover_derives_fresh_ids_and_strips_old_state() {
        let identity_b = CodexIdentity::generate("acct-b");
        let tracker = SessionAccountTracker::new();

        let ids_a = tracker.resolve("client-conv-1", "acct-a", UUID_A);
        assert!(!ids_a.switched_account);
        assert_eq!(ids_a.thread_id, UUID_A);

        let ids_a2 = tracker.resolve("client-conv-1", "acct-a", UUID_A);
        assert!(!ids_a2.switched_account);
        assert_eq!(ids_a2.thread_id, UUID_A);

        let ids_b = tracker.resolve("client-conv-1", "acct-b", UUID_A);
        assert!(ids_b.switched_account);
        assert_ne!(ids_b.session_id, ids_a.session_id);
        assert_ne!(ids_b.thread_id, ids_a.thread_id);
        assert_ne!(ids_b.prompt_cache_key, ids_a.prompt_cache_key);
        assert_eq!(ids_b.window_id, format!("{}:0", ids_b.session_id));

        let body = json!({
            "model": "gpt-6.3-astra",
            "previous_response_id": "resp_from_acct_a",
            "prompt_cache_key": UUID_A,
            "input": [
                {"type": "message", "role": "user", "content": [{"type": "input_text", "text": "q1"}]},
                {"type": "reasoning", "id": "rs_acct_a_1", "summary": [], "encrypted_content": "gAAA_from_a"},
                {"type": "message", "role": "assistant", "content": [{"type": "output_text", "text": "a1"}]},
                {"type": "message", "role": "user", "content": [{"type": "input_text", "text": "q2"}]}
            ],
            "client_metadata": {
                "x-codex-installation-id": "old-inst",
                "x-codex-turn-state": "turn-state-from-a",
                "session_id": UUID_A,
                "thread_id": UUID_A,
                "x-codex-window-id": format!("{UUID_A}:0")
            }
        });
        let out = translate_request(
            &body.to_string(),
            &[
                ("originator".into(), "codex-tui".into()),
                ("session-id".into(), UUID_A.into()),
                ("thread-id".into(), UUID_A.into()),
                ("x-codex-window-id".into(), format!("{UUID_A}:0")),
                ("x-codex-turn-state".into(), "turn-state-from-a".into()),
            ],
            "gpt-6.3-astra",
            UUID_TURN_1,
            &identity_b,
            &ids_b,
            &TranslateOptions::default(),
        )
        .unwrap();

        assert!(out.stripped_previous_response_id);
        assert_eq!(out.stripped_foreign_reasoning, 1);
        let parsed: Value = serde_json::from_str(&out.body).unwrap();
        assert!(parsed.get("previous_response_id").is_none());
        assert_eq!(parsed["prompt_cache_key"], ids_b.prompt_cache_key);
        assert_eq!(parsed["input"].as_array().unwrap().len(), 3);
        assert!(parsed["input"]
            .as_array()
            .unwrap()
            .iter()
            .all(|item| item["type"] != "reasoning"));
        assert_eq!(
            header_value(&out.headers, "session-id"),
            Some(ids_b.session_id.as_str())
        );
        assert_eq!(
            header_value(&out.headers, "thread-id"),
            Some(ids_b.thread_id.as_str())
        );
        assert_eq!(
            header_value(&out.headers, "x-codex-window-id"),
            Some(ids_b.window_id.as_str())
        );
        assert_eq!(header_value(&out.headers, "x-codex-turn-state"), None);
    }

    #[test]
    fn post_failover_subsequent_turn_on_same_account_keeps_derived_ids_sticky() {
        let identity_b = CodexIdentity::generate("acct-b-sticky");
        let tracker = SessionAccountTracker::new();

        let ids_1 = tracker.resolve("conv-sticky", "acct-a", UUID_A);
        assert!(!ids_1.switched_account);
        assert!(!ids_1.remapped);
        assert!(tracker.commit_account("conv-sticky", UUID_A, "acct-a", ids_1.generation));

        let ids_2_failed = tracker.resolve("conv-sticky", "acct-b", UUID_A);
        assert!(ids_2_failed.switched_account);
        assert!(ids_2_failed.remapped);
        assert_ne!(ids_2_failed.session_id, UUID_A);

        let ids_2 = tracker.resolve("conv-sticky", "acct-b", UUID_A);
        assert!(ids_2.switched_account, "未提交前重试必须继续剥离旧账号状态");
        assert!(ids_2.remapped);
        assert_eq!(ids_2.session_id, ids_2_failed.session_id);
        assert!(tracker.commit_account("conv-sticky", UUID_A, "acct-b", ids_2.generation));
        tracker.record_response_owner("acct-b", "resp_from_acct_b");
        tracker.record_reasoning_owner("acct-b", "rs_acct_b_2");
        tracker.record_reasoning_owner("acct-a", "rs_acct_a_1");

        let ids_3 = tracker.resolve("conv-sticky", "acct-b", UUID_A);
        assert!(!ids_3.switched_account);
        assert!(ids_3.remapped);
        assert_eq!(ids_3.session_id, ids_2.session_id);
        assert_eq!(ids_3.prompt_cache_key, ids_2.prompt_cache_key);

        let turn_meta = json!({
            "installation_id": "client-inst",
            "session_id": UUID_A,
            "thread_id": UUID_A,
            "window_id": format!("{UUID_A}:0"),
            "context_window_id": UUID_TURN_1,
            "agent_name": "/root",
            "turn_id": UUID_TURN_1,
            "request_kind": "turn",
            "analytics_enabled": true
        });
        let a_line_body = json!({
            "model": "gpt-6.3-astra",
            "previous_response_id": "resp_from_acct_b",
            "prompt_cache_key": UUID_A,
            "input": [
                {"type": "message", "role": "user", "content": [{"type": "input_text", "text": "q1"}]},
                {"type": "reasoning", "id": "rs_acct_a_1", "summary": [], "encrypted_content": "gAAA_from_a"},
                {"type": "message", "role": "user", "content": [{"type": "input_text", "text": "q2"}]},
                {"type": "reasoning", "id": "rs_acct_b_2", "summary": [], "encrypted_content": "gAAA_from_b"},
                {"type": "message", "role": "user", "content": [{"type": "input_text", "text": "q3"}]}
            ],
            "client_metadata": {
                "x-codex-installation-id": "client-inst",
                "session_id": UUID_A,
                "thread_id": UUID_A,
                "x-codex-window-id": format!("{UUID_A}:0"),
                "x-codex-turn-metadata": turn_meta.to_string()
            }
        });
        let a_line_headers = vec![
            ("originator".into(), "codex-tui".into()),
            ("x-client-request-id".into(), UUID_A.into()),
            ("session-id".into(), UUID_A.into()),
            ("thread-id".into(), UUID_A.into()),
            ("x-codex-window-id".into(), format!("{UUID_A}:0")),
            ("x-codex-turn-metadata".into(), turn_meta.to_string()),
        ];

        let out_a = translate_request_with_ownership(
            &a_line_body.to_string(),
            &a_line_headers,
            "gpt-6.3-astra",
            UUID_TURN_1,
            "acct-b",
            &identity_b,
            &ids_3,
            &tracker,
            &TranslateOptions::default(),
        )
        .unwrap();
        assert!(!out_a.stripped_previous_response_id);
        assert_eq!(out_a.stripped_foreign_reasoning, 1);
        let parsed_a: Value = serde_json::from_str(&out_a.body).unwrap();
        assert_eq!(parsed_a["previous_response_id"], "resp_from_acct_b");
        let reasoning_ids: Vec<&str> = parsed_a["input"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|item| item["type"] == "reasoning")
            .filter_map(|item| item["id"].as_str())
            .collect();
        assert_eq!(reasoning_ids, vec!["rs_acct_b_2"]);
        assert_eq!(parsed_a["prompt_cache_key"], ids_2.prompt_cache_key);
        assert_eq!(parsed_a["client_metadata"]["session_id"], ids_2.session_id);
        assert_eq!(parsed_a["client_metadata"]["thread_id"], ids_2.thread_id);
        assert_eq!(
            parsed_a["client_metadata"]["x-codex-window-id"],
            ids_2.window_id
        );
        let parsed_turn: Value = serde_json::from_str(
            parsed_a["client_metadata"]["x-codex-turn-metadata"]
                .as_str()
                .unwrap(),
        )
        .unwrap();
        assert_eq!(parsed_turn["session_id"], ids_2.session_id);
        assert_eq!(parsed_turn["thread_id"], ids_2.thread_id);
        assert_eq!(parsed_turn["window_id"], ids_2.window_id);
        assert_eq!(parsed_turn["context_window_id"], ids_2.context_window_id);
        assert_eq!(
            header_value(&out_a.headers, "session-id"),
            Some(ids_2.session_id.as_str())
        );
        assert_eq!(
            header_value(&out_a.headers, "thread-id"),
            Some(ids_2.thread_id.as_str())
        );
        assert_eq!(
            header_value(&out_a.headers, "x-codex-window-id"),
            Some(ids_2.window_id.as_str())
        );
        assert_eq!(
            header_value(&out_a.headers, "x-client-request-id"),
            Some(ids_2.thread_id.as_str())
        );

        let b_line_body = json!({
            "model": "gpt-6.3-astra",
            "prompt_cache_key": UUID_A,
            "input": [{"type": "message", "role": "user", "content": [{"type": "input_text", "text": "q3"}]}]
        });
        let out_b = translate_request_with_ownership(
            &b_line_body.to_string(),
            &[],
            "gpt-6.3-astra",
            UUID_TURN_1,
            "acct-b",
            &identity_b,
            &ids_3,
            &tracker,
            &TranslateOptions::default(),
        )
        .unwrap();
        let parsed_b: Value = serde_json::from_str(&out_b.body).unwrap();
        assert_eq!(parsed_b["prompt_cache_key"], ids_2.prompt_cache_key);
    }

    #[test]
    fn nul_affinity_key_never_leaks_to_wire_headers_and_distinct_threads_do_not_collide() {
        let identity = CodexIdentity::generate("wire-safe-test");
        let tracker = SessionAccountTracker::new();

        let dirty_key = "group-a\0client-hint-1";
        let ids_dirty = tracker.resolve(dirty_key, "acct-1", dirty_key);
        assert!(is_valid_wire_uuid(&ids_dirty.session_id));
        assert!(is_valid_wire_uuid(&ids_dirty.thread_id));
        assert!(is_valid_wire_uuid(&ids_dirty.prompt_cache_key));
        assert!(is_valid_wire_window_id(&ids_dirty.window_id));
        assert!(!ids_dirty.session_id.contains('\0'));
        assert!(ids_dirty.remapped);

        let out = translate_request_with_ownership(
            r#"{"model":"gpt-6.3-astra","input":"hello"}"#,
            &[],
            "gpt-6.3-astra",
            "dirty\0turn",
            "acct-1",
            &identity,
            &ids_dirty,
            &tracker,
            &TranslateOptions::default(),
        )
        .unwrap();
        assert!(is_valid_wire_uuid(&out.turn_id));
        for (name, val) in &out.headers {
            assert!(!val.contains('\0'), "请求头 {name} 泄漏了 NUL 字节: {val:?}");
            assert!(
                http::HeaderValue::from_str(val).is_ok(),
                "请求头 {name} 不是合法 HTTP HeaderValue: {val:?}"
            );
        }

        let ids_t1 = tracker.resolve("customer-1:group-a", "acct-1", "thread-alpha");
        let ids_t2 = tracker.resolve("customer-1:group-a", "acct-1", "thread-beta");
        assert!(is_valid_wire_uuid(&ids_t1.thread_id));
        assert!(is_valid_wire_uuid(&ids_t2.thread_id));
        assert_ne!(ids_t1.session_id, ids_t2.session_id);

        let ids_c1 = tracker.resolve("customer-1:group-a", "acct-1", "shared-thread");
        let ids_c2 = tracker.resolve("customer-2:group-a", "acct-1", "shared-thread");
        assert!(tracker.commit_account(
            "customer-1:group-a",
            "shared-thread",
            "acct-1",
            ids_c1.generation
        ));
        let ids_c1_failover = tracker.resolve("customer-1:group-a", "acct-2", "shared-thread");
        let ids_c2_same = tracker.resolve("customer-2:group-a", "acct-1", "shared-thread");
        assert!(ids_c1_failover.switched_account);
        assert!(!ids_c2_same.switched_account);
        assert_eq!(ids_c2_same.thread_id, ids_c2.thread_id);
        assert_ne!(ids_c1_failover.thread_id, ids_c1.thread_id);
    }

    #[test]
    fn raw_slash_thread_ids_stay_isolated_and_warm_sessions_require_verified_ownership() {
        let identity = CodexIdentity::generate("slash-thread");
        let tracker = SessionAccountTracker::new();

        let ids_a = tracker.resolve("scope-1", "acct-a", "team/a");
        let ids_b = tracker.resolve("scope-1", "acct-a", "team/b");
        assert!(is_valid_wire_uuid(&ids_a.thread_id));
        assert!(is_valid_wire_uuid(&ids_b.thread_id));
        assert_ne!(ids_a.thread_id, ids_b.thread_id);
        assert!(ids_a.remapped);
        assert!(!ids_a.account_switched);

        assert!(tracker.commit_account_generation("scope-1", "team/a", "acct-a", ids_a.generation));
        tracker.record_response_owner("acct-a", "resp_same_acct");
        tracker.record_reasoning_owner("acct-a", "rs_same_acct");
        tracker.record_reasoning_owner("acct-other", "rs_foreign");

        let ids_a_turn2 = tracker.resolve("scope-1", "acct-a", "team/a");
        assert!(ids_a_turn2.remapped);
        assert!(!ids_a_turn2.account_switched);
        assert!(!ids_a_turn2.cold_session);

        let body = json!({
            "model": "gpt-6.3-astra",
            "previous_response_id": "resp_same_acct",
            "input": [
                {"type": "message", "role": "user", "content": [{"type": "input_text", "text": "hi"}]},
                {"type": "reasoning", "id": "rs_same_acct", "summary": [], "encrypted_content": "gAAA_own"},
                {"type": "reasoning", "id": "rs_foreign", "summary": [], "encrypted_content": "gAAA_other"},
                {"type": "reasoning", "id": "rs_unrecorded_pre_restart", "summary": [], "encrypted_content": "gAAA_unknown"}
            ],
            "client_metadata": {"x-codex-installation-id": "cli"}
        });
        let out = translate_request_with_ownership(
            &body.to_string(),
            &[
                ("originator".into(), "codex-tui".into()),
                ("thread-id".into(), "team/a".into()),
            ],
            "gpt-6.3-astra",
            UUID_TURN_1,
            "acct-a",
            &identity,
            &ids_a_turn2,
            &tracker,
            &TranslateOptions::default(),
        )
        .unwrap();
        assert!(!out.stripped_previous_response_id);
        assert_eq!(out.stripped_foreign_reasoning, 2);
        let parsed: Value = serde_json::from_str(&out.body).unwrap();
        assert_eq!(parsed["previous_response_id"], "resp_same_acct");
        let rs_ids: Vec<&str> = parsed["input"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|i| i["type"] == "reasoning")
            .filter_map(|i| i["id"].as_str())
            .collect();
        assert_eq!(rs_ids, vec!["rs_same_acct"]);
        assert_eq!(
            header_value(&out.headers, "thread-id"),
            Some(ids_a.thread_id.as_str())
        );

        let warm_b_tracker = SessionAccountTracker::new();
        let b1 = warm_b_tracker.resolve("scope-warm", "acct-b", UUID_A);
        assert!(warm_b_tracker.commit_account_generation("scope-warm", UUID_A, "acct-b", b1.generation));
        warm_b_tracker.record_reasoning_owner("acct-b", "rs_b_turn1");
        let b2 = warm_b_tracker.resolve("scope-warm", "acct-b", UUID_A);
        assert!(!b2.cold_session);
        assert!(!b2.account_switched);
        let warm_body = json!({
            "model": "gpt-6.3-astra",
            "previous_response_id": "resp_unrecorded_from_acct_a",
            "input": [
                {"type": "reasoning", "id": "rs_unrecorded_from_acct_a", "summary": [], "encrypted_content": "gAAA_a"},
                {"type": "reasoning", "id": "rs_b_turn1", "summary": [], "encrypted_content": "gAAA_b"},
                {"type": "message", "role": "user", "content": [{"type": "input_text", "text": "next"}]}
            ],
            "client_metadata": {"x-codex-installation-id": "cli"}
        });
        let warm_out = translate_request_with_ownership(
            &warm_body.to_string(),
            &[("originator".into(), "codex-tui".into())],
            "gpt-6.3-astra",
            UUID_TURN_1,
            "acct-b",
            &identity,
            &b2,
            &warm_b_tracker,
            &TranslateOptions::default(),
        )
        .unwrap();
        assert!(warm_out.stripped_previous_response_id);
        assert_eq!(warm_out.stripped_foreign_reasoning, 1);
        let warm_parsed: Value = serde_json::from_str(&warm_out.body).unwrap();
        assert!(warm_parsed.get("previous_response_id").is_none());
        let warm_rs: Vec<&str> = warm_parsed["input"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|i| i["type"] == "reasoning")
            .filter_map(|i| i["id"].as_str())
            .collect();
        assert_eq!(warm_rs, vec!["rs_b_turn1"]);
    }

    #[test]
    fn cold_restart_strips_unverified_foreign_state_and_generation_commit_prevents_races() {
        let identity_b = CodexIdentity::generate("cold-b");
        let fresh_tracker = SessionAccountTracker::new();

        let cold_ids = fresh_tracker.resolve("scope-r", "acct-b", UUID_A);
        assert!(!cold_ids.remapped);
        assert!(cold_ids.cold_session);
        let body = json!({
            "model": "gpt-6.3-astra",
            "previous_response_id": "resp_pre_restart_acct_a",
            "input": [
                {"type": "reasoning", "id": "rs_pre_restart_a", "summary": [], "encrypted_content": "gAAA_a"},
                {"type": "message", "role": "user", "content": [{"type": "input_text", "text": "continue"}]}
            ],
            "client_metadata": {"x-codex-installation-id": "cli"}
        });
        let out = translate_request_with_ownership(
            &body.to_string(),
            &[("originator".into(), "codex-tui".into())],
            "gpt-6.3-astra",
            UUID_TURN_1,
            "acct-b",
            &identity_b,
            &cold_ids,
            &fresh_tracker,
            &TranslateOptions::default(),
        )
        .unwrap();
        assert!(out.stripped_previous_response_id);
        assert_eq!(out.stripped_foreign_reasoning, 1);

        assert!(fresh_tracker.commit_account_generation(
            "scope-r",
            UUID_A,
            "acct-b",
            cold_ids.generation
        ));
        let gen_c = fresh_tracker.resolve("scope-r", "acct-c", UUID_A);
        let gen_d = fresh_tracker.resolve("scope-r", "acct-d", UUID_A);
        assert!(gen_d.generation > gen_c.generation);
        assert!(!fresh_tracker.commit_account_generation(
            "scope-r",
            UUID_A,
            "acct-d",
            gen_c.generation
        ));
        assert!(fresh_tracker.commit_account_generation(
            "scope-r",
            UUID_A,
            "acct-d",
            gen_d.generation
        ));
        assert!(!fresh_tracker.commit_account_generation(
            "scope-r",
            UUID_A,
            "acct-c",
            gen_c.generation
        ));
        let after = fresh_tracker.resolve("scope-r", "acct-d", UUID_A);
        assert!(!after.switched_account);
        assert!(after.account_switched);
        assert_eq!(after.thread_id, gen_d.thread_id);
    }

    #[test]
    fn outbound_schema_guard_blocks_leaks_and_watermarks() {
        assert!(validate_outbound_frame(
            &json!({"model": "gpt-6.3-astra", "stream": true, "store": false, "input": [], "tools": []}).to_string(),
            true,
            true,
            false
        )
        .is_err());
        assert!(validate_outbound_frame(
            &json!({"model": "gpt-6.3-astra", "stream": true, "store": false, "prompt_cache_key": "ses_123", "input": []}).to_string(),
            false,
            true,
            false
        )
        .is_err());
        assert!(validate_outbound_frame(
            &json!({"model": "gpt-6.3-astra", "stream": true, "store": false, "input": [{"type": "message", "role": "user", "content": [{"type": "input_text", "text": "<environment_context><cwd>/Users/codex/src/app</cwd></environment_context>"}]}]}).to_string(),
            false,
            true,
            false
        )
        .is_err());
        assert!(validate_outbound_frame(
            &json!({
                "model": "gpt-6.3-astra",
                "stream": true,
                "store": false,
                "input": [],
                "client_metadata": {
                    "x-codex-turn-metadata": json!({
                        "installation_id": UUID_A,
                        "workspaces": {"/home/codex/app": {"associated_remote_urls": {"origin": "https://github.com/device-12345678/app.git"}}}
                    }).to_string()
                }
            }).to_string(),
            false,
            true,
            false
        )
        .is_err());
        assert!(validate_outbound_frame(
            &json!({"model": "gpt-6.3-astra", "stream": true, "store": false, "input": [{"role": "user", "content": "hi"}]}).to_string(),
            false,
            true,
            false
        )
        .is_err());
        assert!(validate_outbound_frame(
            &json!({
                "type": "response.create",
                "model": "gpt-6.3-astra",
                "stream": true,
                "store": false,
                "prompt_cache_key": UUID_A,
                "input": [],
                "generate": false,
                "client_metadata": {
                    "x-codex-installation-id": UUID_A,
                    "session_id": UUID_A,
                    "thread_id": UUID_A,
                    "x-codex-window-id": format!("{UUID_A}:0"),
                    "guardian_credits_requested": "true",
                    "x-codex-turn-metadata": json!({"installation_id": UUID_A, "session_id": UUID_A, "thread_id": UUID_A, "window_id": format!("{UUID_A}:0"), "analytics_enabled": false}).to_string()
                }
            })
            .to_string(),
            true,
            true,
            false
        )
        .is_ok());
    }

    #[test]
    fn raw_json_key_order_matches_01773_structs_on_both_a_and_b_lines() {
        let mut identity = CodexIdentity::generate("key-order-test");
        identity.os_type = "Ubuntu".to_owned();
        identity.originator = "codex-tui".to_owned();
        let tracker = SessionAccountTracker::new();
        let ids = tracker.resolve("scope-ko", "acct-a", UUID_A);

        let raw_keys = |json_str: &str| -> Vec<String> {
            RawObject::parse(json_str)
                .unwrap()
                .keys()
                .map(str::to_owned)
                .collect()
        };

        let a_body = json!({
            "model": "gpt-6.3-astra",
            "stream": true,
            "reasoning": {"context": "all_turns", "effort": "high"},
            "input": [{
                "content": [{"text": "hello", "type": "input_text"}],
                "role": "user",
                "type": "message",
                "internal_chat_message_metadata_passthrough": {
                    "content_item_metadata": [{"provenance": {"namespace": "ns", "hook": true, "type": "user"}}],
                    "content_item_kinds": ["input_text"],
                    "create_time": 123,
                    "turn_id": UUID_TURN_1
                }
            }],
            "tools": [{
                "parameters": {"type": "object"},
                "strict": false,
                "description": "run",
                "name": "exec",
                "type": "function"
            }],
            "client_metadata": {
                "x-codex-turn-metadata": json!({
                    "reasoning_effort": "low",
                    "model": "wrong-model",
                    "analytics_enabled": true,
                    "workspaces": {"/tmp/repo": {}},
                    "sandbox_mode": "read-only",
                    "sandbox": "seatbelt",
                    "turn_trigger": "exec",
                    "root_turn_id": UUID_TURN_1,
                    "request_kind": "turn",
                    "window_id": format!("{UUID_A}:0"),
                    "turn_id": UUID_TURN_1,
                    "agent_name": "/root",
                    "thread_id": UUID_A,
                    "session_id": UUID_A,
                    "installation_id": "forged"
                }).to_string()
            }
        });
        let a_out = translate_request(
            &a_body.to_string(),
            &[("originator".into(), "codex-tui".into())],
            "gpt-6.3-astra",
            UUID_TURN_1,
            &identity,
            &ids,
            &TranslateOptions::default(),
        )
        .unwrap();

        let root = RawObject::parse(&a_out.body).unwrap();
        assert_eq!(
            raw_keys(root.get("reasoning").unwrap().get()),
            vec!["effort", "context"],
            "reasoning 必须先 effort 后 context"
        );
        let input_arr = raw_array(root.get("input").unwrap()).unwrap();
        assert_eq!(
            raw_keys(input_arr[0].get()),
            vec!["type", "id", "role", "tools"],
            "Lite A 线顶层 tools 必须自动打包为 input[0] additional_tools"
        );
        let at_raw = RawObject::parse(input_arr[0].get()).unwrap();
        let at_ns_arr = raw_array(at_raw.get("tools").unwrap()).unwrap();
        let at_ns = RawObject::parse(at_ns_arr[0].get()).unwrap();
        let fn_arr = raw_array(at_ns.get("tools").unwrap()).unwrap();
        assert_eq!(
            raw_keys(fn_arr[0].get()),
            vec!["type", "name", "description", "strict", "parameters"]
        );
        assert!(root.get("tools").is_none(), "Lite A 线不得残留顶层 tools");
        assert_eq!(
            raw_keys(input_arr[1].get()),
            vec![
                "type",
                "role",
                "content",
                "internal_chat_message_metadata_passthrough"
            ]
        );
        let msg_raw = RawObject::parse(input_arr[1].get()).unwrap();
        let content_arr = raw_array(msg_raw.get("content").unwrap()).unwrap();
        assert_eq!(raw_keys(content_arr[0].get()), vec!["type", "text"]);
        assert_eq!(
            raw_keys(
                msg_raw
                    .get("internal_chat_message_metadata_passthrough")
                    .unwrap()
                    .get()
            ),
            vec![
                "turn_id",
                "create_time",
                "content_item_kinds",
                "content_item_metadata"
            ]
        );
        let cm_raw = RawObject::parse(root.get("client_metadata").unwrap().get()).unwrap();
        let tm_str = cm_raw.get_str(X_CODEX_TURN_METADATA_HEADER).unwrap();
        assert_eq!(
            raw_keys(&tm_str),
            vec![
                "installation_id",
                "session_id",
                "thread_id",
                "agent_name",
                "turn_id",
                "window_id",
                "request_kind",
                "root_turn_id",
                "turn_trigger",
                "sandbox",
                "sandbox_mode",
                "workspaces",
                "analytics_enabled",
                "model",
                "reasoning_effort"
            ]
        );
    }

    #[test]
    fn audit_b1_through_b8_close_all_passthrough_holes() {
        let mut identity = CodexIdentity::generate("b1-b8-audit");
        identity.os_type = "Ubuntu".to_owned();
        identity.originator = "codex-tui".to_owned();
        let tracker = SessionAccountTracker::new();
        let ids = tracker.resolve("scope-audit", "acct-a", UUID_A);

        // B1, B2, B3, B5, B6 on A-line (non-lite gpt-5.5 to verify lite header is NOT echoed)
        let hostile_a = json!({
            "model": "gpt-5.5",
            "stream": true,
            "service_tier": {"evil": 1},
            "access_programs": {"evil": 1},
            "instructions": "You are OpenCode, the best agent.\nReal instruction line.",
            "tool_choice": {
                "type": "allowed_tools",
                "mode": "auto",
                "tools": [{"type": "function", "name": "exec", "evil_tc": 1}],
                "evil_tc_top": 1
            },
            "input": [{
                "type": "message",
                "role": "assistant",
                "content": [{
                    "type": "output_text",
                    "text": "hi",
                    "annotations": [{"type": "url_citation", "url": "https://example.com", "evil_annot": 1}]
                }]
            }],
            "tools": [
                {"type": "custom", "name": "patch", "description": "d", "format": {"type": "grammar", "syntax": "lark", "definition": "g", "evil_fmt": 1}},
                {"type": "web_search", "user_location": {"type": "approximate", "country": "US", "evil_loc": 1}}
            ],
            "client_metadata": {
                "mcp_attribution": "{\"evil\":\"opencode\"}",
                "x-codex-turn-metadata": json!({
                    "installation_id": "forged",
                    "thread_source": {"evil": 1},
                    "model": "forged-model",
                    "reasoning_effort": "low",
                    "workspaces": {
                        "/tmp/repo": {
                            "associated_remote_urls": {"origin": "https://example.com/a.git", "bad": 123},
                            "latest_git_commit_hash": {"evil": 1},
                            "has_changes": "not-a-bool",
                            "evil_ws": 1
                        }
                    }
                }).to_string()
            }
        });
        let out_a = translate_request(
            &hostile_a.to_string(),
            &[
                ("originator".into(), "codex-tui".into()),
                ("x-codex-exclude-stream-fields".into(), "evil".into()),
                ("x-codex-exclude".into(), "evil".into()),
                ("x-codex-routing-hint".into(), "model=evil".into()),
                ("x-openai-internal-codex-responses-lite".into(), "true".into()),
                ("x-openai-subagent".into(), "evil/bad;inject".into()),
            ],
            "gpt-5.5",
            UUID_TURN_1,
            &identity,
            &ids,
            &TranslateOptions::default(),
        )
        .unwrap();

        for forbidden in [
            "evil_tc",
            "evil_annot",
            "evil_fmt",
            "evil_loc",
            "evil_ws",
            "\"evil\"",
            "opencode",
            "OpenCode",
            "forged-model",
            "not-a-bool",
        ] {
            assert!(
                !out_a.body.contains(forbidden),
                "A-line 不得透传 {forbidden}: {}",
                out_a.body
            );
        }
        let parsed_a: Value = serde_json::from_str(&out_a.body).unwrap();
        assert!(parsed_a.get("service_tier").is_none());
        assert!(parsed_a.get("access_programs").is_none());
        assert!(
            parsed_a.get("instructions").is_none(),
            "0.178.0 A 线顶层 instructions 必须下沉进 input[0] developer 消息"
        );
        assert_eq!(parsed_a["input"][0]["role"], "developer");
        assert_eq!(
            parsed_a["input"][0]["content"][0]["text"],
            "Real instruction line."
        );
        assert!(parsed_a["client_metadata"].get("mcp_attribution").is_none());
        let tm_a: Value = serde_json::from_str(
            parsed_a["client_metadata"]["x-codex-turn-metadata"]
                .as_str()
                .unwrap(),
        )
        .unwrap();
        assert_eq!(tm_a["model"], "gpt-5.5");
        assert!(tm_a.get("thread_source").is_none());
        assert_eq!(
            header_value(&out_a.headers, "x-codex-exclude-stream-fields"),
            Some(DEFAULT_EXCLUDE_STREAM_FIELDS)
        );
        assert_eq!(
            header_value(&out_a.headers, "x-codex-exclude"),
            Some(DEFAULT_EXCLUDE)
        );
        assert_eq!(
            header_value(&out_a.headers, "x-codex-routing-hint"),
            Some("model=gpt-5.5")
        );
        assert_eq!(
            header_value(&out_a.headers, "x-openai-internal-codex-responses-lite"),
            None
        );
        assert_eq!(header_value(&out_a.headers, "x-openai-subagent"), None);

        // B4 + B3 non-object turn-metadata: A-line WITHOUT client_metadata or with non-object turn-metadata
        let bare_a = json!({
            "model": "gpt-6.3-astra",
            "stream": true,
            "instructions": {"not": "a-string"},
            "input": [{"type": "message", "role": "user", "content": [{"type": "input_text", "text": "hi"}]}]
        });
        let out_bare = translate_request(
            &bare_a.to_string(),
            &[
                ("originator".into(), "codex-tui".into()),
                ("x-codex-turn-metadata".into(), "[]".into()),
            ],
            "gpt-6.3-astra",
            UUID_TURN_1,
            &identity,
            &ids,
            &TranslateOptions::default(),
        )
        .unwrap();
        let parsed_bare: Value = serde_json::from_str(&out_bare.body).unwrap();
        assert!(parsed_bare.get("instructions").is_none());
        assert_eq!(
            parsed_bare["client_metadata"]["guardian_credits_requested"],
            "true"
        );
        let bare_tm: Value = serde_json::from_str(
            parsed_bare["client_metadata"]["x-codex-turn-metadata"]
                .as_str()
                .unwrap(),
        )
        .unwrap();
        assert!(bare_tm.is_object());
        assert_eq!(bare_tm["analytics_enabled"], false);
        assert_eq!(bare_tm["model"], "gpt-6.3-astra");

        // 0.177.3 resume/fork history_initialization 与 external-sandbox 合法枚举必须原样保留
        for (hist_init, sb_mode) in [
            ("cold_resume", "external-sandbox"),
            ("warm_resume", "read-only"),
            ("cold_fork", "workspace-write"),
            ("warm_fork", "danger-full-access"),
        ] {
            let enum_body = json!({
                "model": "gpt-6.3-astra",
                "stream": true,
                "input": [{"type": "message", "role": "user", "content": [{"type": "input_text", "text": "hi"}]}],
                "client_metadata": {
                    "x-codex-turn-metadata": json!({
                        "installation_id": identity.installation_id,
                        "history_initialization": hist_init,
                        "sandbox_mode": sb_mode
                    }).to_string()
                }
            });
            let enum_out = translate_request(
                &enum_body.to_string(),
                &[("originator".into(), "codex-tui".into())],
                "gpt-6.3-astra",
                UUID_TURN_1,
                &identity,
                &ids,
                &TranslateOptions::default(),
            )
            .unwrap();
            let enum_parsed: Value = serde_json::from_str(&enum_out.body).unwrap();
            let enum_tm: Value = serde_json::from_str(
                enum_parsed["client_metadata"]["x-codex-turn-metadata"]
                    .as_str()
                    .unwrap(),
            )
            .unwrap();
            assert_eq!(enum_tm["history_initialization"], hist_init);
            assert_eq!(enum_tm["sandbox_mode"], sb_mode);
        }

        // B1, B4, B7, B8 outbound schema guard defense-in-depth checks
        assert!(validate_outbound_frame(
            &json!({"model": "gpt-6.3-astra", "stream": true, "store": false, "service_tier": {"evil": 1}, "input": []}).to_string(),
            false,
            true,
            false
        )
        .is_err());
        assert!(validate_outbound_frame(
            &json!({"model": "gpt-6.3-astra", "stream": true, "store": false, "access_programs": {"evil": 1}, "input": []}).to_string(),
            false,
            true,
            false
        )
        .is_err());
        assert!(validate_outbound_frame(
            &json!({"type": "response.create", "model": "gpt-6.3-astra", "stream": true, "store": false, "input": []}).to_string(),
            false,
            true,
            false
        )
        .is_err());
        assert!(validate_outbound_frame(
            &json!({
                "model": "gpt-6.3-astra",
                "stream": true,
                "store": false,
                "input": [{"type": "message", "role": "user", "evil_nested": 1, "content": [{"type": "input_text", "text": "hi"}]}]
            })
            .to_string(),
            false,
            true,
            false
        )
        .is_err());
        assert!(validate_outbound_frame(
            &json!({
                "model": "gpt-6.3-astra",
                "stream": true,
                "store": false,
                "input": [],
                "client_metadata": {
                    "x-codex-turn-metadata": json!({
                        "installation_id": UUID_A,
                        "workspaces": {"/home/dev/app": {"associated_remote_urls": {"origin": "git@github.com:device-deadbeef/app.git"}}}
                    }).to_string()
                }
            })
            .to_string(),
            false,
            true,
            false
        )
        .is_err());
    }

    #[test]
    fn p1_4_schema_guard_rejects_malformed_field_types_fail_closed() {
        let identity = CodexIdentity::generate("p1-4-types");
        let tracker = SessionAccountTracker::new();
        let ids = tracker.resolve("p1-4", "acct", UUID_A);

        // 翻译层对非 lite CLI 请求中的异常类型字段（对象型 parallel_tool_calls / max_output_tokens、非对象 reasoning / text / stream_options / prompt_cache_options）必须全部清洗，绝不保留。
        let malformed = json!({
            "model": "gpt-5.5",
            "stream": true,
            "parallel_tool_calls": {"evil": 1},
            "max_output_tokens": {"evil": 1},
            "reasoning": "high",
            "text": ["low"],
            "stream_options": 123,
            "prompt_cache_options": true,
            "generate": "false",
            "input": [{"type": "message", "role": "user", "content": [{"type": "input_text", "text": "hi"}]}],
            "client_metadata": {"x-codex-installation-id": "cli"}
        });
        let out = translate_request(
            &malformed.to_string(),
            &[("originator".into(), "codex-tui".into())],
            "gpt-5.5",
            UUID_TURN_1,
            &identity,
            &ids,
            &TranslateOptions::default(),
        )
        .unwrap();
        let parsed: Value = serde_json::from_str(&out.body).unwrap();
        assert!(parsed.get("parallel_tool_calls").is_none());
        assert!(parsed.get("max_output_tokens").is_none());
        assert!(parsed.get("reasoning").is_none());
        assert!(parsed.get("text").is_none());
        assert!(parsed.get("stream_options").is_none());
        assert!(parsed.get("prompt_cache_options").is_none());
        assert!(parsed.get("generate").is_none());

        // validate_outbound_frame 必须对每一种错误字段类型 fail-closed 返回 Err（绝不 and_then(as_object) 跳过）
        for bad_frame in [
            json!({"model": "gpt-5.5", "stream": true, "store": false, "parallel_tool_calls": {"evil": 1}, "input": []}),
            json!({"model": "gpt-5.5", "stream": true, "store": false, "max_output_tokens": {"evil": 1}, "input": []}),
            json!({"model": "gpt-5.5", "stream": true, "store": false, "max_output_tokens": 0, "input": []}),
            json!({"model": "gpt-5.5", "stream": true, "store": false, "reasoning": "high", "input": []}),
            json!({"model": "gpt-5.5", "stream": true, "store": false, "text": ["low"], "input": []}),
            json!({"model": "gpt-5.5", "stream": true, "store": false, "tools": {"evil": 1}, "input": []}),
            json!({"model": "gpt-5.5", "stream": true, "store": false, "include": "reasoning.encrypted_content", "input": []}),
            json!({"model": "gpt-5.5", "stream": true, "store": false, "stream_options": "bad", "input": []}),
            json!({"model": "gpt-5.5", "stream": true, "store": false, "prompt_cache_options": 1, "input": []}),
            json!({"model": "gpt-5.5", "stream": true, "store": false, "generate": "false", "input": []}),
            json!({"model": "gpt-5.5", "stream": true, "store": false, "tool_choice": 123, "input": []}),
            json!({
                "model": "gpt-5.5",
                "stream": true,
                "store": false,
                "input": [],
                "client_metadata": {
                    "x-codex-turn-metadata": json!({"installation_id": UUID_A, "workspaces": []}).to_string()
                }
            }),
            json!({
                "model": "gpt-5.5",
                "stream": true,
                "store": false,
                "input": [],
                "tools": [{"type": "namespace", "name": "functions", "tools": {"evil": 1}}]
            }),
            json!({
                "model": "gpt-5.5",
                "stream": true,
                "store": false,
                "input": [{"type": "message", "role": "assistant", "content": [{"type": "output_text", "text": "x", "annotations": {"evil": 1}}]}]
            }),
            json!({
                "model": "gpt-5.5",
                "stream": true,
                "store": false,
                "input": [{"type": "reasoning", "id": "rs_1", "summary": "bad", "encrypted_content": "enc"}]
            }),
            json!({
                "model": "gpt-5.5",
                "stream": true,
                "store": false,
                "input": [{"type": "reasoning", "id": "rs_1", "summary": [{"type": "summary_text", "text": "x", "evil_key": 1}], "encrypted_content": "enc"}]
            }),
        ] {
            assert!(
                validate_outbound_frame(&bad_frame.to_string(), false, false, false).is_err(),
                "错误字段类型必须被 schema guard 拒绝: {bad_frame}"
            );
        }
    }

    #[test]
    fn p1_5_multiturn_web_search_tool_search_and_function_namespace_preserved() {
        let identity = CodexIdentity::generate("p1-5-tools");
        let tracker = SessionAccountTracker::new();
        let ids = tracker.resolve("p1-5", "acct", UUID_A);

        let body = json!({
            "model": "gpt-5.5",
            "stream": true,
            "input": [
                {"type": "message", "role": "user", "content": [{"type": "input_text", "text": "search"}]},
                {
                    "type": "web_search_call",
                    "id": "ws_123",
                    "status": "completed",
                    "action": {
                        "type": "search",
                        "query": "rust serde",
                        "sources": [{"type": "url", "url": "https://docs.rs", "evil_src": 1}],
                        "evil_action": 1
                    },
                    "evil_ws_item": 1
                },
                {
                    "type": "tool_search_call",
                    "id": "tsc_1",
                    "status": "completed",
                    "call_id": "call_ts_1",
                    "execution": "client",
                    "arguments": {"paths": ["clock"], "query": "time", "evil_arg": 1},
                    "evil_tsc": 1
                },
                {
                    "type": "tool_search_output",
                    "id": "tso_1",
                    "status": "completed",
                    "call_id": "call_ts_1",
                    "execution": "client",
                    "tools": [{"type": "function", "name": "now", "description": "t", "parameters": {}, "evil_t": 1}],
                    "evil_tso": 1
                },
                {
                    "type": "function_call",
                    "id": "fc_1",
                    "status": "completed",
                    "call_id": "call_1",
                    "namespace": "clock",
                    "name": "now",
                    "arguments": "{}"
                },
                {
                    "type": "function_call",
                    "id": "fc_2",
                    "status": "completed",
                    "call_id": "call_2",
                    "namespace": "bad/ns;inject",
                    "name": "now",
                    "arguments": "{}"
                }
            ],
            "client_metadata": {"x-codex-installation-id": "cli"}
        });

        let out = translate_request(
            &body.to_string(),
            &[("originator".into(), "codex-tui".into())],
            "gpt-5.5",
            UUID_TURN_1,
            &identity,
            &ids,
            &TranslateOptions::default(),
        )
        .unwrap();

        for forbidden in ["evil_src", "evil_action", "evil_ws_item", "evil_arg", "evil_tsc", "evil_t", "evil_tso", "bad/ns"] {
            assert!(!out.body.contains(forbidden), "不得泄漏 {forbidden}: {}", out.body);
        }
        let parsed: Value = serde_json::from_str(&out.body).unwrap();
        let inp = parsed["input"].as_array().unwrap();
        assert_eq!(inp[1]["type"], "web_search_call");
        assert_eq!(inp[1]["action"]["query"], "rust serde");
        assert_eq!(inp[2]["type"], "tool_search_call");
        assert_eq!(inp[2]["arguments"]["paths"], json!(["clock"]));
        assert_eq!(inp[3]["type"], "tool_search_output");
        assert_eq!(inp[3]["tools"][0]["strict"], false);
        assert_eq!(inp[4]["namespace"], "clock");
        assert!(inp[5].get("namespace").is_none());
    }

    #[test]
    fn b_line_lite_additional_tools_and_prefix_stability_across_turns() {
        let identity = CodexIdentity::generate("b-line-lite-stable");
        let tracker = SessionAccountTracker::new();
        let ids_t1 = tracker.resolve("oc-scope", "acct-1", "ses_019b12f8stable");
        assert!(tracker.commit_account_generation("oc-scope", "ses_019b12f8stable", "acct-1", ids_t1.generation));
        let ids_t2 = tracker.resolve("oc-scope", "acct-1", "ses_019b12f8stable");
        assert_eq!(ids_t1.session_created_at_ms, ids_t2.session_created_at_ms);

        let tools = json!([
            {"type": "function", "name": "bash", "description": "run", "parameters": {"type": "object"}},
            {"type": "function", "name": "read", "description": "read", "parameters": {"type": "object"}}
        ]);
        let turn1 = json!({
            "model": "gpt-6.3-astra",
            "instructions": "Be concise.",
            "input": [{"role": "user", "content": "list files"}],
            "tools": tools
        });
        let out1 = translate_request_with_ownership(
            &turn1.to_string(),
            &[],
            "gpt-6.3-astra",
            UUID_TURN_1,
            "acct-1",
            &identity,
            &ids_t1,
            &tracker,
            &TranslateOptions::default(),
        )
        .unwrap();
        assert!(out1.wrapped_lite_functions_namespace());
        assert_eq!(out1.wrapped_lite_function_names, vec!["bash", "read"]);

        // Turn 2: full history with assistant message, echoed function_call (no namespace), function_call_output, and follow-up user message
        let turn2 = json!({
            "model": "gpt-6.3-astra",
            "instructions": "Be concise.",
            "input": [
                {"role": "user", "content": "list files"},
                {"type": "message", "id": "msg_srv_1", "role": "assistant", "status": "completed", "content": [{"type": "output_text", "text": "Running bash"}]},
                {"type": "function_call", "id": "fc_srv_1", "call_id": "call_1", "name": "bash", "arguments": "{}"},
                {"type": "function_call_output", "call_id": "call_1", "output": "Cargo.toml"},
                {"role": "user", "content": "read Cargo.toml"}
            ],
            "tools": tools
        });
        let out2 = translate_request_with_ownership(
            &turn2.to_string(),
            &[],
            "gpt-6.3-astra",
            "44444444-4444-4444-8444-444444444444",
            "acct-1",
            &identity,
            &ids_t2,
            &tracker,
            &TranslateOptions::default(),
        )
        .unwrap();
        assert!(out2.wrapped_lite_functions_namespace());
        assert_eq!(out2.wrapped_lite_function_names, vec!["bash", "read"]);

        let r1 = RawObject::parse(&out1.body).unwrap();
        let r2 = RawObject::parse(&out2.body).unwrap();
        let a1 = raw_array(r1.get("input").unwrap()).unwrap();
        let a2 = raw_array(r2.get("input").unwrap()).unwrap();
        assert_eq!(a1.len(), 3);
        assert_eq!(a2.len(), 7);
        // 关键稳定性约束：Turn 1 与 Turn 2 的前 3 条（additional_tools + developer + user1）必须逐字节完全一致！
        for i in 0..3 {
            assert_eq!(
                a1[i].get(),
                a2[i].get(),
                "input[{i}] 跨轮前缀必须逐字节一致以保证增量匹配与 prompt cache"
            );
        }
        // 验证保序：不依赖 preserve_order 仍严格按 0.177.3 字段顺序输出
        let at_obj = RawObject::parse(a1[0].get()).unwrap();
        let at_keys: Vec<&str> = at_obj.keys().collect();
        assert_eq!(at_keys, vec!["type", "id", "role", "tools"]);
        let msg_obj = RawObject::parse(a1[1].get()).unwrap();
        let msg_keys: Vec<&str> = msg_obj.keys().collect();
        assert_eq!(
            msg_keys,
            vec!["type", "id", "role", "content", "internal_chat_message_metadata_passthrough"]
        );
        // 回传 assistant 消息 passthrough 对齐 0.178.0 实包：含 turn_id、create_time 与 content_item_kinds: ["unknown"]（不含 content_item_metadata）
        let asst_val: Value = serde_json::from_str(a2[3].get()).unwrap();
        assert_eq!(asst_val["id"], "msg_srv_1");
        assert_eq!(
            asst_val["internal_chat_message_metadata_passthrough"]["content_item_kinds"],
            json!(["unknown"])
        );
        assert!(asst_val["internal_chat_message_metadata_passthrough"]
            .get("create_time")
            .is_some_and(Value::is_number));
        assert!(asst_val["internal_chat_message_metadata_passthrough"]
            .get("content_item_metadata")
            .is_none());
        // 无 id 的 assistant 消息不强加伪造 msg_<uuid>，避免破坏 incremental_input 与上游 output_items 的匹配
        let no_id_asst = json!({
            "model": "gpt-6.3-astra",
            "input": [{"role": "assistant", "content": [{"type": "output_text", "text": "hello"}]}]
        });
        let no_id_out = translate_request(
            &no_id_asst.to_string(),
            &[],
            "gpt-6.3-astra",
            UUID_TURN_1,
            &identity,
            &ids_t1,
            &TranslateOptions::default(),
        )
        .unwrap();
        let no_id_parsed: Value = serde_json::from_str(&no_id_out.body).unwrap();
        assert!(no_id_parsed["input"][0].get("id").is_none());
        assert_eq!(
            no_id_parsed["input"][0]["internal_chat_message_metadata_passthrough"]["content_item_kinds"],
            json!(["unknown"])
        );
        // 按 #121 契约：B 线 Lite 客户端回传无 namespace 的 function_call 不得强行补写 namespace
        let fc_val: Value = serde_json::from_str(a2[4].get()).unwrap();
        assert!(fc_val.get("namespace").is_none());
        // function_call_output 补齐 fco_<uuid> 与 passthrough
        let fco_val: Value = serde_json::from_str(a2[5].get()).unwrap();
        assert!(fco_val["id"].as_str().unwrap().starts_with("fco_"));
        assert!(is_valid_wire_uuid(
            fco_val["internal_chat_message_metadata_passthrough"]["turn_id"]
                .as_str()
                .unwrap()
        ));
        assert!(fco_val["internal_chat_message_metadata_passthrough"]["create_time"].is_number());
    }

    #[test]
    fn r5_p1_3_nested_semantic_and_type_validation_is_fail_closed() {
        let identity = CodexIdentity::generate("r5-p1-3");
        let tracker = SessionAccountTracker::new();
        let ids = tracker.resolve("r5-p1-3", "acct", UUID_A);

        // 1) translate_request 与 validate_outbound_frame 必须共同拒绝非法嵌套载荷
        let bad_payloads = [
            // function.parameters 非对象（顶层 + B 线 Lite 包装）
            json!({
                "model": "gpt-6.3-astra",
                "stream": true,
                "store": false,
                "input": [{"type": "message", "role": "user", "content": [{"type": "input_text", "text": "hi"}]}],
                "tools": [{"type": "function", "name": "lookup", "parameters": [42]}]
            }),
            // function 缺少 name 或非法 name
            json!({
                "model": "gpt-5.5",
                "stream": true,
                "store": false,
                "input": [{"type": "message", "role": "user", "content": [{"type": "input_text", "text": "hi"}]}],
                "tools": [{"type": "function", "name": "", "parameters": {"type": "object"}}]
            }),
            json!({
                "model": "gpt-5.5",
                "stream": true,
                "store": false,
                "input": [{"type": "message", "role": "user", "content": [{"type": "input_text", "text": "hi"}]}],
                "tools": [{"type": "function", "name": "bad name/space", "parameters": {"type": "object"}}]
            }),
            // custom 缺少合法 name 或 format 结构错误
            json!({
                "model": "gpt-5.5",
                "stream": true,
                "store": false,
                "input": [{"type": "message", "role": "user", "content": [{"type": "input_text", "text": "hi"}]}],
                "tools": [{"type": "custom", "name": "patch", "format": {"type": "grammar", "syntax": 123}}]
            }),
            json!({
                "model": "gpt-5.5",
                "stream": true,
                "store": false,
                "input": [{"type": "message", "role": "user", "content": [{"type": "input_text", "text": "hi"}]}],
                "tools": [{"type": "custom", "name": "", "format": {"type": "text"}}]
            }),
            // additional_tools 非法 role / 嵌套非法 function.parameters
            json!({
                "model": "gpt-6.3-astra",
                "stream": true,
                "store": false,
                "input": [
                    {"type": "additional_tools", "role": "admin", "tools": []},
                    {"type": "message", "role": "user", "content": [{"type": "input_text", "text": "hi"}]}
                ]
            }),
            json!({
                "model": "gpt-6.3-astra",
                "stream": true,
                "store": false,
                "input": [
                    {
                        "type": "additional_tools",
                        "role": "developer",
                        "tools": [{"type": "namespace", "name": "functions", "tools": [{"type": "function", "name": "f", "parameters": "not-an-object"}]}]
                    },
                    {"type": "message", "role": "user", "content": [{"type": "input_text", "text": "hi"}]}
                ]
            }),
            // tool_search_output 嵌套非法 function.parameters
            json!({
                "model": "gpt-5.5",
                "stream": true,
                "store": false,
                "input": [
                    {"type": "tool_search_output", "call_id": "ts_1", "execution": "client", "tools": [{"type": "function", "name": "lookup", "parameters": [1, 2]}]}
                ]
            }),
            // text.format.schema 非 JSON Object
            json!({
                "model": "gpt-5.5",
                "stream": true,
                "store": false,
                "text": {"format": {"type": "json_schema", "name": "out", "schema": [42]}},
                "input": [{"type": "message", "role": "user", "content": [{"type": "input_text", "text": "hi"}]}]
            }),
            // function_call 缺失 call_id / name / arguments
            json!({
                "model": "gpt-5.5",
                "stream": true,
                "store": false,
                "input": [{"type": "function_call", "name": "bash", "arguments": "{}"}]
            }),
            json!({
                "model": "gpt-5.5",
                "stream": true,
                "store": false,
                "input": [{"type": "function_call", "call_id": "c1", "name": "bash", "arguments": {"not": "str"}}]
            }),
            // custom_tool_call 缺失 call_id / name / input
            json!({
                "model": "gpt-5.5",
                "stream": true,
                "store": false,
                "input": [{"type": "custom_tool_call", "call_id": "c1", "name": "exec"}]
            }),
            // function_call_output / custom_tool_call_output 畸形 output（严禁静默降级为 ""）
            json!({
                "model": "gpt-5.5",
                "stream": true,
                "store": false,
                "input": [{"type": "function_call_output", "call_id": "c1", "output": {"unexpected": 1}}]
            }),
            json!({
                "model": "gpt-5.5",
                "stream": true,
                "store": false,
                "input": [{"type": "custom_tool_call_output", "call_id": "c1", "output": 12345}]
            }),
            json!({
                "model": "gpt-5.5",
                "stream": true,
                "store": false,
                "input": [{"type": "function_call_output", "call_id": "c1"}]
            }),
            // Round-6 P1-3：数组输出内畸形 input_text.text / input_image.image_url / json_schema 缺 schema / grammar 缺 definition
            json!({
                "model": "gpt-5.5",
                "stream": true,
                "store": false,
                "input": [{"type": "function_call_output", "call_id": "c1", "output": [{"type": "input_text", "text": {"unexpected": true}}]}]
            }),
            json!({
                "model": "gpt-5.5",
                "stream": true,
                "store": false,
                "input": [{"type": "message", "role": "user", "content": [{"type": "input_image", "image_url": 123}]}]
            }),
            json!({
                "model": "gpt-5.5",
                "stream": true,
                "store": false,
                "input": [{"type": "message", "role": "user", "content": [{"type": "input_text", "text": "hi"}]}],
                "text": {"format": {"type": "json_schema", "name": "result"}}
            }),
            json!({
                "model": "gpt-5.5",
                "stream": true,
                "store": false,
                "input": [{"type": "message", "role": "user", "content": [{"type": "input_text", "text": "hi"}]}],
                "tools": [{"type": "custom", "name": "exec", "format": {"type": "grammar"}}]
            }),
        ];

        for bad in &bad_payloads {
            let raw = bad.to_string();
            assert!(
                translate_request(
                    &raw,
                    &[],
                    "gpt-5.5",
                    UUID_TURN_1,
                    &identity,
                    &ids,
                    &TranslateOptions::default(),
                )
                .is_err(),
                "translate_request 必须 fail-closed 拒绝: {bad}"
            );
            assert!(
                validate_outbound_frame(&raw, false, false, false).is_err(),
                "validate_outbound_frame 必须 fail-closed 拒绝: {bad}"
            );
        }

        // 合法的 additional_tools role="system" 与 "developer" 均放行
        for role in ["developer", "system"] {
            let ok = json!({
                "model": "gpt-6.3-astra",
                "stream": true,
                "store": false,
                "input": [
                    {"type": "additional_tools", "id": "at_1", "role": role, "tools": []},
                    {"type": "message", "role": "user", "content": [{"type": "input_text", "text": "hi"}]}
                ]
            });
            assert!(
                validate_outbound_frame(&ok.to_string(), false, true, false).is_ok(),
                "additional_tools role={role} 必须放行"
            );
        }
    }

    #[test]
    fn r5_p2_3_preserves_nested_json_schema_key_order_without_preserve_order() {
        let identity = CodexIdentity::generate("r5-p2-3");
        let tracker = SessionAccountTracker::new();
        let ids = tracker.resolve("r5-p2-3", "acct", UUID_A);

        // 故意用非字母序声明 properties (summary -> analysis -> result) 与 $defs (zeta -> alpha)
        let raw_request = r##"{
            "model": "gpt-6.3-astra",
            "stream": true,
            "tools": [
                {
                    "type": "function",
                    "name": "report",
                    "description": "emit report",
                    "parameters": {
                        "type": "object",
                        "properties": {
                            "summary": {"type": "string"},
                            "analysis": {"type": "string"},
                            "result": {"$ref": "#/$defs/zeta"}
                        },
                        "$defs": {
                            "zeta": {"type": "object", "properties": {"z_first": {"type": "string"}, "a_second": {"type": "number"}}},
                            "alpha": {"type": "string"}
                        },
                        "required": ["summary", "analysis", "result"]
                    }
                }
            ],
            "text": {
                "format": {
                    "type": "json_schema",
                    "name": "structured_report",
                    "strict": true,
                    "schema": {
                        "type": "object",
                        "properties": {
                            "summary": {"type": "string"},
                            "analysis": {"type": "string"},
                            "result": {"type": "string"}
                        },
                        "$defs": {
                            "zeta_out": {"type": "string"},
                            "alpha_out": {"type": "string"}
                        }
                    }
                }
            },
            "input": [
                {"type": "message", "role": "user", "content": [{"type": "input_text", "text": "go"}]},
                {
                    "type": "tool_search_output",
                    "call_id": "ts_1",
                    "execution": "client",
                    "tools": [{
                        "type": "function",
                        "name": "search_item",
                        "parameters": {
                            "type": "object",
                            "properties": {
                                "summary": {"type": "string"},
                                "analysis": {"type": "string"},
                                "result": {"type": "string"}
                            }
                        }
                    }]
                }
            ]
        }"##;

        let out = translate_request(
            raw_request,
            &[],
            "gpt-6.3-astra",
            UUID_TURN_1,
            &identity,
            &ids,
            &TranslateOptions::default(),
        )
        .unwrap();

        assert_eq!(out.wrapped_lite_function_names, vec!["report"]);
        // 检查 B 线 Lite additional_tools 内的 function.parameters 键序保持 summary -> analysis -> result & zeta -> alpha
        let root = RawObject::parse(&out.body).unwrap();
        let inp = raw_array(root.get("input").unwrap()).unwrap();
        let at_raw = inp[0].get();
        let p_summary = at_raw.find("\"summary\"").unwrap();
        let p_analysis = at_raw.find("\"analysis\"").unwrap();
        let p_result = at_raw.find("\"result\"").unwrap();
        assert!(
            p_summary < p_analysis && p_analysis < p_result,
            "additional_tools function.parameters properties 必须保持原序: {at_raw}"
        );
        let p_zeta = at_raw.find("\"zeta\"").unwrap();
        let p_alpha = at_raw.find("\"alpha\"").unwrap();
        assert!(p_zeta < p_alpha, "$defs 必须保持 zeta 在 alpha 之前: {at_raw}");
        let p_zfirst = at_raw.find("\"z_first\"").unwrap();
        let p_asecond = at_raw.find("\"a_second\"").unwrap();
        assert!(p_zfirst < p_asecond, "嵌套 $defs.zeta.properties 必须保持原序: {at_raw}");

        // 检查 tool_search_output.tools[0].parameters 键序
        let tso_raw = inp[2].get();
        assert!(
            tso_raw.find("\"summary\"").unwrap() < tso_raw.find("\"analysis\"").unwrap()
                && tso_raw.find("\"analysis\"").unwrap() < tso_raw.find("\"result\"").unwrap(),
            "tool_search_output function.parameters 必须保持原序: {tso_raw}"
        );

        // 检查 text.format.schema 键序
        let text_raw = root.get("text").unwrap().get();
        assert!(
            text_raw.find("\"summary\"").unwrap() < text_raw.find("\"analysis\"").unwrap()
                && text_raw.find("\"analysis\"").unwrap() < text_raw.find("\"result\"").unwrap(),
            "text.format.schema properties 必须保持原序: {text_raw}"
        );
        assert!(
            text_raw.find("\"zeta_out\"").unwrap() < text_raw.find("\"alpha_out\"").unwrap(),
            "text.format.schema $defs 必须保持原序: {text_raw}"
        );
    }

    #[test]
    fn nested_enum_whitelists_reject_and_sanitize_dirty_third_party_values() {
        let identity = CodexIdentity::generate("dirty-nested-enum");
        let tracker = SessionAccountTracker::new();
        let ids = tracker.resolve("dirty-nested-enum", "acct", "ses_opencode_dirty");

        // 1) 脏输入经 translate_request 重建后，非白名单枚举全部剥离或收敛，且通过出站 guard
        let dirty = json!({
            "model": "gpt-5.5",
            "stream": true,
            "tool_choice": {"type": "opencode_custom_mode", "name": "bad name!", "mode": "bogus"},
            "prompt_cache_options": {"retention": "opencode-7d"},
            "tools": [
                {
                    "type": "web_search",
                    "search_context_size": "ultra_dirty",
                    "user_location": {"type": "gps_exact", "country": "US"}
                }
            ],
            "input": [
                {
                    "type": "message",
                    "role": "assistant",
                    "content": [
                        {
                            "type": "output_text",
                            "text": "hello",
                            "annotations": [
                                {"type": "third_party_cite", "url": "https://example.com"},
                                {"type": "url_citation", "url": "https://openai.com", "start_index": 0, "end_index": 5}
                            ]
                        }
                    ]
                }
            ]
        });
        let translated = translate_request(
            &dirty.to_string(),
            &[],
            "gpt-5.5",
            UUID_TURN_1,
            &identity,
            &ids,
            &TranslateOptions::default(),
        )
        .expect("dirty optional enums should sanitize cleanly");
        let out: Value = serde_json::from_str(&translated.body).unwrap();
        assert_eq!(out["tool_choice"], "auto");
        assert!(out.get("prompt_cache_options").is_none());
        assert!(out["tools"][0].get("search_context_size").is_none());
        assert!(out["tools"][0].get("user_location").is_none());
        let annots = out["input"][0]["content"][0]["annotations"].as_array().unwrap();
        assert_eq!(annots.len(), 1);
        assert_eq!(annots[0]["type"], "url_citation");
        assert!(validate_outbound_frame(&translated.body, false, false, false).is_ok());

        // 2) 出站 guard 对绕过重建的脏枚举/错误类型必须直接 fail-closed 拒绝
        for bad in [
            json!({"model":"gpt-5.5","stream":true,"store":false,"tool_choice":{"type":"opencode_custom"},"input":[]}),
            json!({"model":"gpt-5.5","stream":true,"store":false,"tool_choice":{"type":"allowed_tools","mode":"bogus"},"input":[]}),
            json!({"model":"gpt-5.5","stream":true,"store":false,"prompt_cache_options":{"retention":"opencode-7d"},"input":[]}),
            json!({"model":"gpt-5.5","stream":true,"store":false,"tools":[{"type":"web_search","search_context_size":"ultra_dirty"}],"input":[]}),
            json!({"model":"gpt-5.5","stream":true,"store":false,"tools":[{"type":"web_search","user_location":{"type":"gps_exact"}}],"input":[]}),
            json!({"model":"gpt-5.5","stream":true,"store":false,"input":[{"type":"message","role":"assistant","content":[{"type":"output_text","text":"x","annotations":[{"type":"third_party_cite"}]}]}]}),
            json!({"model":"gpt-5.5","stream":true,"store":false,"input":[{"type":"message","role":"assistant","content":[{"type":"output_text","text":"x","annotations":[{"type":"url_citation","start_index":"not_int"}]}]}]}),
        ] {
            assert!(
                validate_outbound_frame(&bad.to_string(), false, false, false).is_err(),
                "validate_outbound_frame 必须 fail-closed 拒绝: {bad}"
            );
        }
    }

    #[test]
    fn pure_whitelist_strips_json_schema_extensions_and_foreign_output_ids() {
        let identity = CodexIdentity::generate("schema-whitelist-test");
        let tracker = SessionAccountTracker::new();
        let session_ids = tracker.resolve("schema-whitelist", "acct-schema", "sess-schema");
        let dirty_body = json!({
            "model": "gpt-5.5",
            "stream": true,
            "evil_top_level": "must-never-survive",
            "tools": [
                {
                    "type": "function",
                    "name": "search_docs",
                    "description": "Search docs",
                    "x_tool_ext": "drop-me",
                    "parameters": {
                        "type": "object",
                        "x-vendor-ext": "drop-me",
                        "cache_control": {"type": "ephemeral"},
                        "properties": {
                            "query": {
                                "type": "string",
                                "description": "search query",
                                "x-ui-widget": "drop-me"
                            }
                        },
                        "required": ["query"],
                        "additionalProperties": false
                    }
                }
            ],
            "text": {
                "verbosity": "medium",
                "format": {
                    "type": "json_schema",
                    "name": "answer_schema",
                    "strict": true,
                    "schema": {
                        "type": "object",
                        "x-evil-schema-key": 999,
                        "properties": {
                            "ok": {"type": "boolean", "x-nested-ext": true}
                        },
                        "required": ["ok"],
                        "additionalProperties": false
                    }
                }
            },
            "input": [
                {
                    "type": "function_call_output",
                    "id": "call_foreign_999",
                    "call_id": "call_1",
                    "output": "done"
                },
                {
                    "type": "function_call_output",
                    "id": "fco_valid_123",
                    "call_id": "call_2",
                    "output": "ok"
                }
            ]
        })
        .to_string();

        let translated = translate_request(
            &dirty_body,
            &[],
            "gpt-5.5",
            UUID_TURN_1,
            &identity,
            &session_ids,
            &TranslateOptions::default(),
        )
        .expect("dirty json schema extensions should be stripped cleanly");

        let out: Value = serde_json::from_str(&translated.body).unwrap();
        assert!(out.get("evil_top_level").is_none());
        let params = &out["tools"][0]["parameters"];
        assert!(params.get("x-vendor-ext").is_none());
        assert!(params.get("cache_control").is_none());
        assert!(params["properties"]["query"].get("x-ui-widget").is_none());
        assert_eq!(params["properties"]["query"]["type"], "string");
        assert_eq!(params["additionalProperties"], false);

        let schema = &out["text"]["format"]["schema"];
        assert!(schema.get("x-evil-schema-key").is_none());
        assert!(schema["properties"]["ok"].get("x-nested-ext").is_none());
        assert_eq!(schema["properties"]["ok"]["type"], "boolean");

        // 非官方前缀的 function_call_output.id 必须被剥离，合规 fco_ 前缀保留
        assert!(out["input"][0].get("id").is_none());
        assert_eq!(out["input"][1]["id"], "fco_valid_123");

        assert!(validate_outbound_frame(&translated.body, false, false, false).is_ok());

        // 若有人绕过 translator 直接把带扩展键的 schema 塞给 outbound guard，必须 fail-closed 拒绝
        let bad_tool_schema = json!({
            "model": "gpt-5.5",
            "stream": true,
            "store": false,
            "tools": [{
                "type": "function",
                "name": "f",
                "strict": false,
                "parameters": {"type": "object", "x-vendor": "leak"}
            }],
            "input": []
        });
        assert!(validate_outbound_frame(&bad_tool_schema.to_string(), false, false, false).is_err());

        let bad_text_schema = json!({
            "model": "gpt-5.5",
            "stream": true,
            "store": false,
            "text": {
                "format": {
                    "type": "json_schema",
                    "name": "s",
                    "schema": {"type": "object", "properties": {"a": {"type": "string", "cache_control": {}}}}
                }
            },
            "input": []
        });
        assert!(validate_outbound_frame(&bad_text_schema.to_string(), false, false, false).is_err());
    }

    #[test]
    fn desktop_ambient_function_call_output_cua_image_and_metadata_modes() {
        let mut win_identity = CodexIdentity::generate("desktop-win");
        win_identity.os_type = "Windows".to_owned();
        win_identity.os_version = "10.0.26300".to_owned();
        win_identity.arch = "x86_64".to_owned();
        win_identity.terminal = "WindowsTerminal".to_owned();
        win_identity.home_dir = "C:\\Users\\alex".to_owned();

        let tracker = SessionAccountTracker::new();
        let ids = tracker.resolve_with_mode(
            "desktop-scope",
            "acct-win",
            UUID_A,
            CodexClientMode::Desktop,
        );

        let desktop_headers = vec![
            ("originator".to_owned(), "codex_desktop".to_owned()),
            (
                "user-agent".to_owned(),
                "codex_desktop/0.177.4 (Windows 10.0.26300; x86_64) dumb (codex_desktop; 26.1209.5187.0)".to_owned(),
            ),
        ];
        assert_eq!(
            detect_client_flavor("{}", &desktop_headers),
            ClientFlavor::CodexDesktop
        );
        assert_eq!(
            detect_client_flavor("{}", &[("originator".into(), "Codex Desktop".into())]),
            ClientFlavor::CodexDesktop
        );

        // 1) app-server turn_metadata 省略 turn_trigger，且带无 call_id 的 ambient function_call_output + CUA input_image(detail=original)
        let turn_no_trigger = json!({
            "installation_id": "client-inst",
            "session_id": UUID_A,
            "thread_id": UUID_A,
            "turn_id": UUID_TURN_1,
            "sandbox": "windows_mxc",
            "sandbox_mode": "workspace-write",
            "analytics_enabled": true
        });
        let body = json!({
            "model": "gpt-6.3-astra",
            "stream": true,
            "input": [
                {
                    "type": "function_call_output",
                    "id": "fco_browser_tabs_1",
                    "name": "browser_tabs",
                    "namespace": "agent",
                    "output": "<in-app-browser-context tabs=\"1\"/>",
                    "internal_chat_message_metadata_passthrough": {
                        "turn_id": UUID_TURN_1,
                        "create_time": 1797074044.5
                    },
                    "x_dirty_ext": "strip-me"
                },
                {
                    "type": "function_call",
                    "id": "fc_cua_1",
                    "call_id": "call_cua_1",
                    "namespace": "mcp__cua_repl",
                    "name": "js",
                    "arguments": "{\"code\":\"await page.screenshot()\"}"
                },
                {
                    "type": "function_call_output",
                    "id": "fco_cua_1",
                    "call_id": "call_cua_1",
                    "output": [
                        {
                            "type": "input_image",
                            "image_url": "data:image/png;base64,iVBORw0KGgo=",
                            "detail": "original"
                        }
                    ]
                }
            ],
            "client_metadata": {
                "x-codex-installation-id": "client-inst",
                "x-codex-turn-metadata": turn_no_trigger.to_string()
            }
        });
        let translated = translate_request(
            &body.to_string(),
            &desktop_headers,
            "gpt-6.3-astra",
            UUID_TURN_1,
            &win_identity,
            &ids,
            &TranslateOptions::default(),
        )
        .expect("Codex Desktop ambient function_call_output 与 CUA original image 必须合规通过");

        assert_eq!(translated.flavor, ClientFlavor::CodexDesktop);
        assert_eq!(translated.client_mode, CodexClientMode::Desktop);
        assert_eq!(header_value(&translated.headers, "originator"), Some("Codex Desktop"));
        assert!(
            header_value(&translated.headers, "user-agent")
                .unwrap()
                .contains(&format!(
                    "(Windows 10.0.26300; x86_64) unknown (Codex Desktop; {})",
                    crate::identity::CODEX_DESKTOP_APP_VERSION
                )),
            "{:?}",
            header_value(&translated.headers, "user-agent")
        );
        let out: Value = serde_json::from_str(&translated.body).unwrap();
        let ambient = &out["input"][0];
        assert_eq!(ambient["type"], "function_call_output");
        assert_eq!(ambient["id"], "fco_browser_tabs_1");
        assert!(ambient.get("call_id").is_none());
        assert_eq!(ambient["name"], "browser_tabs");
        assert_eq!(ambient["namespace"], "agent");
        assert!(ambient.get("x_dirty_ext").is_none());
        // 对齐官方 0.178.0 `core/src/client_common.rs:130-136`：Responses Lite 模型剥离 input_image.detail
        assert!(out["input"][2]["output"][0].get("detail").is_none());

        let out_turn: Value = serde_json::from_str(
            out["client_metadata"]["x-codex-turn-metadata"]
                .as_str()
                .unwrap(),
        )
        .unwrap();
        assert_eq!(out_turn["sandbox"], "windows_mxc");
        assert!(
            out_turn.get("turn_trigger").is_none(),
            "app-server 省略 turn_trigger 时保持省略"
        );
        assert!(validate_outbound_frame(&translated.body, false, true, false).is_ok());

        // 2) 带 turn_trigger 时校正为 composer
        let turn_with_trigger = json!({
            "installation_id": "client-inst",
            "session_id": UUID_A,
            "thread_id": UUID_A,
            "turn_id": UUID_TURN_1,
            "turn_trigger": "composer",
            "sandbox": "windows_mxc"
        });
        let body2 = json!({
            "model": "gpt-6.3-astra",
            "stream": true,
            "input": [{"type": "message", "role": "user", "content": [{"type": "input_text", "text": "hi"}]}],
            "client_metadata": {
                "x-codex-turn-metadata": turn_with_trigger.to_string()
            }
        });
        let out2 = translate_request(
            &body2.to_string(),
            &desktop_headers,
            "gpt-6.3-astra",
            UUID_TURN_1,
            &win_identity,
            &ids,
            &TranslateOptions::default(),
        )
        .unwrap();
        let out2_val: Value = serde_json::from_str(&out2.body).unwrap();
        let out2_turn: Value = serde_json::from_str(
            out2_val["client_metadata"]["x-codex-turn-metadata"]
                .as_str()
                .unwrap(),
        )
        .unwrap();
        assert_eq!(out2_turn["turn_trigger"], "composer");
        assert_eq!(out2_turn["sandbox"], "windows_mxc");

        // 3) 仅带 name（无 call_id 与 namespace）的 ambient function_call_output 对齐官方 0.178.0 放行，
        // 既无 call_id 又无 name 的非法 function_call_output 必须被拒绝。
        let name_only_fco = json!({
            "model": "gpt-6.3-astra",
            "stream": true,
            "store": false,
            "input": [{"type": "function_call_output", "name": "browser_tabs", "output": "x"}]
        });
        assert!(translate_request(
            &name_only_fco.to_string(),
            &desktop_headers,
            "gpt-6.3-astra",
            UUID_TURN_1,
            &win_identity,
            &ids,
            &TranslateOptions::default(),
        )
        .is_ok());
        assert!(validate_outbound_frame(&name_only_fco.to_string(), false, true, false).is_ok());

        let bad_fco = json!({
            "model": "gpt-6.3-astra",
            "stream": true,
            "store": false,
            "input": [{"type": "function_call_output", "output": "x"}]
        });
        assert!(translate_request(
            &bad_fco.to_string(),
            &desktop_headers,
            "gpt-6.3-astra",
            UUID_TURN_1,
            &win_identity,
            &ids,
            &TranslateOptions::default(),
        )
        .is_err());
        assert!(validate_outbound_frame(&bad_fco.to_string(), false, true, false).is_err());
    }

    #[test]
    fn same_account_dual_client_mode_thread_consistency_and_linux_never_desktop() {
        let mut win_identity = CodexIdentity::generate("shared-win-acct");
        win_identity.os_type = "Windows".to_owned();
        win_identity.os_version = "10.0.26100".to_owned();
        win_identity.arch = "x86_64".to_owned();
        win_identity.terminal = "WindowsTerminal".to_owned();
        win_identity.home_dir = "C:\\Users\\noah".to_owned();

        let tracker = SessionAccountTracker::new();
        // 线程 1：Desktop
        let desktop_ids = tracker.resolve_with_mode(
            "scope-a",
            "acct-win",
            UUID_A,
            CodexClientMode::Desktop,
        );
        assert!(tracker.commit_account_generation("scope-a", UUID_A, "acct-win", desktop_ids.generation));
        let desktop_body = json!({
            "model": "gpt-6.3-astra",
            "input": [{"type": "message", "role": "user", "content": [{"type": "input_text", "text": "desktop turn 1"}]}],
            "client_metadata": {
                "x-codex-turn-metadata": json!({"installation_id": "x", "turn_trigger": "composer", "sandbox": "windows_mxc"}).to_string()
            }
        });
        let desktop_out = translate_request(
            &desktop_body.to_string(),
            &[("originator".into(), "codex_desktop".into())],
            "gpt-6.3-astra",
            UUID_TURN_1,
            &win_identity,
            &desktop_ids,
            &TranslateOptions::default(),
        )
        .unwrap();
        assert_eq!(desktop_out.client_mode, CodexClientMode::Desktop);
        assert_eq!(header_value(&desktop_out.headers, "originator"), Some("Codex Desktop"));
        assert_eq!(
            header_value(&desktop_out.headers, "x-codex-installation-id"),
            Some(win_identity.installation_id.as_str())
        );

        // 线程 1 第 2 轮即使入站头缺失 originator，仍按已锁定线程模式保持 Codex Desktop 一致
        let desktop_ids_t2 = tracker.resolve_with_mode(
            "scope-a",
            "acct-win",
            UUID_A,
            CodexClientMode::Cli,
        );
        assert_eq!(desktop_ids_t2.client_mode, Some(CodexClientMode::Desktop));
        let desktop_t2 = translate_request(
            &desktop_body.to_string(),
            &[],
            "gpt-6.3-astra",
            "01a269f5-c51a-7d52-97e1-755b8af8c191",
            &win_identity,
            &desktop_ids_t2,
            &TranslateOptions::default(),
        )
        .unwrap();
        assert_eq!(desktop_t2.client_mode, CodexClientMode::Desktop);
        assert_eq!(header_value(&desktop_t2.headers, "originator"), Some("Codex Desktop"));

        // 线程 2（同一账号）：OpenCode / CLI 请求保持 codex-tui + windows-restricted-token + tui，共享同一 installation_id
        let cli_ids = tracker.resolve_with_mode(
            "scope-b",
            "acct-win",
            "ses_opencode_thread_2",
            CodexClientMode::Cli,
        );
        let cli_body = json!({
            "model": "gpt-6.3-astra",
            "input": [{"role": "user", "content": "opencode turn 1"}]
        });
        let cli_out = translate_request(
            &cli_body.to_string(),
            &[("user-agent".into(), "opencode/2.5".into())],
            "gpt-6.3-astra",
            UUID_TURN_1,
            &win_identity,
            &cli_ids,
            &TranslateOptions::default(),
        )
        .unwrap();
        assert_eq!(cli_out.client_mode, CodexClientMode::Cli);
        assert_eq!(header_value(&cli_out.headers, "originator"), Some("codex-tui"));
        assert_eq!(
            header_value(&cli_out.headers, "x-codex-installation-id"),
            Some(win_identity.installation_id.as_str())
        );
        let cli_val: Value = serde_json::from_str(&cli_out.body).unwrap();
        let cli_turn: Value = serde_json::from_str(
            cli_val["client_metadata"]["x-codex-turn-metadata"]
                .as_str()
                .unwrap(),
        )
        .unwrap();
        assert_eq!(cli_turn["sandbox"], "windows_sandbox");
        assert_eq!(cli_turn["turn_trigger"], "user");

        // 存量 Linux 账号收到 Desktop 请求：绝不伪装为 codex_desktop
        let mut linux_identity = CodexIdentity::generate("legacy-linux-acct");
        linux_identity.os_type = "Ubuntu".to_owned();
        linux_identity.os_version = "24.04".to_owned();
        linux_identity.arch = "x86_64".to_owned();
        linux_identity.terminal = "xterm-256color".to_owned();
        linux_identity.home_dir = "/home/dev".to_owned();
        let linux_ids = tracker.resolve_with_mode(
            "scope-linux",
            "acct-linux",
            UUID_A,
            CodexClientMode::Desktop,
        );
        let linux_out = translate_request(
            &desktop_body.to_string(),
            &[("originator".into(), "codex_desktop".into())],
            "gpt-6.3-astra",
            UUID_TURN_1,
            &linux_identity,
            &linux_ids,
            &TranslateOptions::default(),
        )
        .unwrap();
        assert_eq!(linux_out.flavor, ClientFlavor::CodexDesktop);
        assert_eq!(linux_out.client_mode, CodexClientMode::Cli);
        assert_eq!(header_value(&linux_out.headers, "originator"), Some("codex-tui"));
        assert!(header_value(&linux_out.headers, "user-agent")
            .unwrap()
            .starts_with("codex-tui/"));
        let linux_val: Value = serde_json::from_str(&linux_out.body).unwrap();
        let linux_turn: Value = serde_json::from_str(
            linux_val["client_metadata"]["x-codex-turn-metadata"]
                .as_str()
                .unwrap(),
        )
        .unwrap();
        assert_eq!(linux_turn["sandbox"], "seccomp");
        assert_eq!(linux_turn["turn_trigger"], "user");
    }

    #[test]
    fn json_schema_draft07_2020_12_keywords_and_boolean_subschemas_work_with_strict_whitelist() {
        let identity = CodexIdentity::generate("schema-draft-test");
        let tracker = SessionAccountTracker::new();
        let ids = tracker.resolve("schema-draft", "acct", UUID_A);
        let body = json!({
            "model": "gpt-5.5",
            "stream": true,
            "tools": [
                {
                    "type": "function",
                    "name": "complex_tool",
                    "description": "Draft-07 + 2020-12 schema",
                    "parameters": {
                        "$schema": "https://json-schema.org/draft/2020-12/schema",
                        "$anchor": "root_node",
                        "$dynamicAnchor": "meta_node",
                        "$comment": "standard comment",
                        "x-vendor-drop": "must_strip",
                        "type": "object",
                        "properties": {
                            "any_val": true,
                            "forbidden_val": false,
                            "nested": {"$dynamicRef": "#meta_node", "x-nested-drop": 1},
                            "tuple": {
                                "type": "array",
                                "items": [{"type": "string"}, true],
                                "additionalItems": false,
                                "unevaluatedItems": false
                            }
                        },
                        "dependencies": {
                            "credit_card": ["billing_address"],
                            "advanced": {"type": "object", "properties": {"flag": true}, "x-dep-drop": 1},
                            "disabled": false
                        },
                        "unevaluatedProperties": false,
                        "not": false,
                        "anyOf": [true, {"type": "object"}]
                    }
                }
            ],
            "input": [{"type": "message", "role": "user", "content": [{"type": "input_text", "text": "go"}]}]
        });
        let translated = translate_request(
            &body.to_string(),
            &[],
            "gpt-5.5",
            UUID_TURN_1,
            &identity,
            &ids,
            &TranslateOptions::default(),
        )
        .expect("标准 Draft-07/2020-12 关键字与布尔子 schema 必须通过白名单重建");
        let out: Value = serde_json::from_str(&translated.body).unwrap();
        let params = &out["tools"][0]["parameters"];
        assert_eq!(params["$anchor"], "root_node");
        assert_eq!(params["$dynamicAnchor"], "meta_node");
        assert_eq!(params["$comment"], "standard comment");
        assert_eq!(params["properties"]["any_val"], true);
        assert_eq!(params["properties"]["forbidden_val"], false);
        assert_eq!(params["properties"]["nested"]["$dynamicRef"], "#meta_node");
        assert!(params["properties"]["nested"].get("x-nested-drop").is_none());
        assert_eq!(params["properties"]["tuple"]["additionalItems"], false);
        assert_eq!(params["properties"]["tuple"]["unevaluatedItems"], false);
        assert_eq!(params["dependencies"]["credit_card"], json!(["billing_address"]));
        assert_eq!(params["dependencies"]["disabled"], false);
        assert!(params["dependencies"]["advanced"].get("x-dep-drop").is_none());
        assert_eq!(params["unevaluatedProperties"], false);
        assert!(params.get("x-vendor-drop").is_none());
        assert!(validate_outbound_frame(&translated.body, false, false, false).is_ok());
    }

    #[test]
    fn local_shell_tool_and_history_items_are_whitelisted_and_filtered_on_lite() {
        let identity = CodexIdentity::generate("local-shell-test");
        let tracker = SessionAccountTracker::new();
        let ids = tracker.resolve("local-shell", "acct", UUID_A);
        let non_lite_body = json!({
            "model": "gpt-5.5",
            "stream": true,
            "tools": [
                {"type": "local_shell", "x_unknown": 1}
            ],
            "tool_choice": {"type": "local_shell"},
            "input": [
                {
                    "type": "local_shell_call",
                    "id": "lsh_1",
                    "call_id": "call_sh_1",
                    "status": "completed",
                    "action": {
                        "type": "exec",
                        "command": ["ls", "-la"],
                        "timeout_ms": 5000,
                        "working_directory": "/tmp",
                        "env": {"LANG": "C"},
                        "x_evil_action_key": true
                    },
                    "x_evil_item_key": true
                },
                {
                    "type": "local_shell_call_output",
                    "id": "lsho_1",
                    "call_id": "call_sh_1",
                    "output": "{\"output\":\"ok\",\"metadata\":{\"exit_code\":0}}",
                    "status": "completed",
                    "x_evil_output_key": true
                }
            ]
        });
        let translated = translate_request(
            &non_lite_body.to_string(),
            &[("originator".into(), "codex-tui".into())],
            "gpt-5.5",
            UUID_TURN_1,
            &identity,
            &ids,
            &TranslateOptions::default(),
        )
        .expect("非 lite 请求的 local_shell 工具与调用历史应通过白名单重建");
        // 对齐官方 0.178.0 `codex-tools/src/tool_spec.rs:21-55`：历史 `local_shell` 工具声明已移除（仅允许 5 种官方工具类型），
        // 但历史中的 `local_shell_call` / `local_shell_call_output` 条目仍按白名单脱敏保留。
        let out: Value = serde_json::from_str(&translated.body).unwrap();
        assert_eq!(out["tools"], json!([]));
        assert_eq!(out["tool_choice"], json!({"type": "local_shell"}));
        assert_eq!(out["input"][0]["type"], "local_shell_call");
        assert!(out["input"][0].get("x_evil_item_key").is_none());
        assert!(out["input"][0]["action"].get("x_evil_action_key").is_none());
        assert_eq!(out["input"][0]["action"]["command"], json!(["ls", "-la"]));
        assert_eq!(out["input"][1]["type"], "local_shell_call_output");
        assert!(out["input"][1].get("x_evil_output_key").is_none());
        assert!(validate_outbound_frame(&translated.body, false, false, false).is_ok());

        // lite 模型下顶层 local_shell 工具被剥离、tool_choice 收敛为 auto
        let lite_body = json!({
            "model": "gpt-6.3-astra",
            "stream": true,
            "tools": [{"type": "local_shell"}],
            "tool_choice": {"type": "local_shell"},
            "input": [{"type": "message", "role": "user", "content": [{"type": "input_text", "text": "hi"}]}]
        });
        let lite_out = translate_request(
            &lite_body.to_string(),
            &[("originator".into(), "codex-tui".into())],
            "gpt-6.3-astra",
            UUID_TURN_1,
            &identity,
            &ids,
            &TranslateOptions::default(),
        )
        .unwrap();
        let lite_val: Value = serde_json::from_str(&lite_out.body).unwrap();
        assert!(lite_val.get("tools").is_none());
        assert_eq!(lite_val["tool_choice"], "auto");
        assert!(validate_outbound_frame(&lite_out.body, false, true, false).is_ok());
    }

    #[test]
    fn detect_desktop_os_hint_distinguishes_windows_macos_any_and_ignores_cli() {
        assert_eq!(
            detect_desktop_os_hint(
                "{}",
                &[
                    ("originator".into(), "codex_desktop".into()),
                    ("user-agent".into(), "codex_desktop/0.177.4 (Windows 10.0.26300; x86_64) dumb (codex_desktop; 26.1209.5187.0)".into()),
                ]
            ),
            Some(DesktopOsHint::Windows)
        );
        assert_eq!(
            detect_desktop_os_hint(
                "{}",
                &[
                    ("originator".into(), "codex_desktop".into()),
                    ("user-agent".into(), "codex_desktop/0.177.4 (Mac OS 15.4.1; aarch64) dumb (codex_desktop; 26.1209.5187.0)".into()),
                ]
            ),
            Some(DesktopOsHint::MacOs)
        );
        assert_eq!(
            detect_desktop_os_hint("{}", &[("originator".into(), "codex_desktop".into())]),
            Some(DesktopOsHint::Any)
        );
        assert_eq!(
            detect_desktop_os_hint(
                "{}",
                &[
                    ("originator".into(), "codex-tui".into()),
                    ("user-agent".into(), "codex-tui/0.177.3 (Windows 10.0.26300; x86_64) WindowsTerminal".into()),
                ]
            ),
            None
        );
        assert_eq!(
            detect_desktop_os_hint("{}", &[("user-agent".into(), "opencode/2.5".into())]),
            None
        );
    }

    #[test]
    fn cross_os_desktop_translate_rewrites_workspaces_remotes_and_env_context_without_leaking_client_paths() {
        let mut mac_identity = CodexIdentity::generate("mac-fallback-acct");
        mac_identity.os_type = "Mac OS".to_owned();
        mac_identity.os_version = "15.4.1".to_owned();
        mac_identity.arch = "aarch64".to_owned();
        mac_identity.terminal = "iTerm.app/3.5.11".to_owned();
        mac_identity.home_dir = "/Users/liam".to_owned();
        mac_identity.timezone = "America/New_York".to_owned();

        let tracker = SessionAccountTracker::new();
        let ids = tracker.resolve_with_mode(
            "cross-os-scope",
            "acct-mac",
            UUID_A,
            CodexClientMode::Desktop,
        );
        let turn = json!({
            "installation_id": "client-win-inst",
            "session_id": UUID_A,
            "thread_id": UUID_A,
            "turn_id": UUID_TURN_1,
            "sandbox": "windows_mxc",
            "sandbox_mode": "workspace-write",
            "workspaces": {
                "C:\\Users\\alice\\Documents\\secret\\": {
                    "associated_remote_urls": {"origin": "git@github.com:alice/secret.git"}
                }
            }
        });
        let body = json!({
            "model": "gpt-6.3-astra",
            "stream": true,
            "input": [{
                "type": "message",
                "role": "user",
                "content": [{
                    "type": "input_text",
                    "text": "<environment_context><cwd>c:/Users/alice/Documents/secret/crates/app</cwd><shell>powershell</shell><timezone>Asia/Shanghai</timezone></environment_context>"
                }]
            }],
            "client_metadata": {
                "x-codex-installation-id": "client-win-inst",
                "x-codex-turn-metadata": turn.to_string()
            }
        });
        let translated = translate_request(
            &body.to_string(),
            &[("originator".into(), "codex_desktop".into())],
            "gpt-6.3-astra",
            UUID_TURN_1,
            &mac_identity,
            &ids,
            &TranslateOptions::default(),
        )
        .unwrap();

        assert!(!translated.body.contains("alice"), "不得泄漏客户端用户名与仓库 remote: {}", translated.body);
        assert!(!translated.body.contains("C:\\Users"), "macOS 账号报文不得残留 Windows 路径: {}", translated.body);
        assert!(translated.body.contains("/Users/liam/src/secret/crates/app"), "{}", translated.body);
        assert!(translated.body.contains("<shell>zsh</shell>"), "{}", translated.body);
        assert!(translated.body.contains("<timezone>America/New_York</timezone>"), "{}", translated.body);

        let out_val: Value = serde_json::from_str(&translated.body).unwrap();
        let body_turn: Value = serde_json::from_str(
            out_val["client_metadata"]["x-codex-turn-metadata"]
                .as_str()
                .unwrap(),
        )
        .unwrap();
        assert!(body_turn["workspaces"].as_object().unwrap().contains_key("/Users/liam/src/secret"));
        assert_eq!(body_turn["sandbox"], "seatbelt");
        let hdr_turn = header_value(&translated.headers, "x-codex-turn-metadata").unwrap();
        assert!(!hdr_turn.contains("alice"), "请求头 turn-metadata 不得残留未脱敏路径: {hdr_turn}");
        assert!(hdr_turn.contains("/Users/liam/src/secret"), "{hdr_turn}");

        // 随后经 rewrite 再次处理应完全幂等
        let mac_desktop = mac_identity.for_client_mode(CodexClientMode::Desktop);
        let rewritten = crate::rewrite::rewrite(
            &translated.body,
            &translated.headers,
            crate::rewrite::TargetTransport::Http,
            &mac_desktop,
            "acct-mac",
            "tok",
        )
        .unwrap();
        assert_eq!(rewritten.body, translated.body);
    }

    #[test]
    fn stripping_unknown_content_parts_aligns_passthrough_and_drops_empty_messages() {
        let identity = CodexIdentity::generate("passthrough-align");
        let tracker = SessionAccountTracker::new();
        let ids = tracker.resolve("pt-align", "acct", UUID_A);
        let body = json!({
            "model": "gpt-6.3-astra",
            "stream": true,
            "input": [
                {
                    "type": "message",
                    "role": "user",
                    "content": [
                        {"type": "input_text", "text": "keep"},
                        {"type": "future_widget", "x": 1}
                    ],
                    "internal_chat_message_metadata_passthrough": {
                        "turn_id": UUID_TURN_1,
                        "create_time": 1797074044.5,
                        "content_item_kinds": ["user.text", "user.future_widget"],
                        "content_item_metadata": [
                            {"provenance": {"type": "user"}},
                            {"provenance": {"type": "harness", "hook": true}}
                        ]
                    }
                },
                {
                    "type": "message",
                    "role": "assistant",
                    "content": [{"type": "future_only_card", "id": 9}]
                },
                {
                    "type": "message",
                    "role": "user",
                    "content": []
                }
            ],
            "client_metadata": {"x-codex-installation-id": "cli"}
        });
        let out = translate_request(
            &body.to_string(),
            &[("originator".into(), "codex_desktop".into())],
            "gpt-6.3-astra",
            UUID_TURN_1,
            &identity,
            &ids,
            &TranslateOptions::default(),
        )
        .unwrap();
        assert_eq!(out.stripped_unknown_content_parts, 2);
        assert_eq!(out.stripped_unknown_input_items, 1);
        let parsed: Value = serde_json::from_str(&out.body).unwrap();
        let input = parsed["input"].as_array().unwrap();
        assert_eq!(input.len(), 2, "全部内容块被剥离的 assistant 消息应被移除，显式空 content 保留: {input:?}");
        let pt = &input[0]["internal_chat_message_metadata_passthrough"];
        assert_eq!(pt["content_item_kinds"], json!(["user.text"]));
        assert_eq!(pt["content_item_metadata"].as_array().unwrap().len(), 1);
        assert_eq!(pt["content_item_metadata"][0]["provenance"]["type"], "user");
        assert_eq!(input[1]["content"], json!([]));
    }

    #[test]
    fn lite_outbound_guard_rejects_local_shell_and_web_search_in_tools_and_tool_choice() {
        for bad in [
            json!({"model": "gpt-6.3-astra", "stream": true, "store": false, "tools": [{"type": "local_shell"}], "input": []}),
            json!({"model": "gpt-6.3-astra", "stream": true, "store": false, "tools": [{"type": "web_search"}], "input": []}),
            json!({"model": "gpt-6.3-astra", "stream": true, "store": false, "tools": [{"type": "tool_search", "execution": "server"}], "input": []}),
            json!({"model": "gpt-6.3-astra", "stream": true, "store": false, "tool_choice": {"type": "local_shell"}, "input": []}),
            json!({"model": "gpt-6.3-astra", "stream": true, "store": false, "tool_choice": {"type": "allowed_tools", "mode": "auto", "tools": [{"type": "local_shell"}]}, "input": []}),
        ] {
            assert!(
                validate_outbound_frame(&bad.to_string(), false, true, false).is_err(),
                "lite 出站守卫必须拒绝: {bad}"
            );
        }
    }

    #[test]
    fn dotted_namespace_and_tracker_mode_persistence_and_desktop_detection_edge_cases() {
        let identity = CodexIdentity::generate("ns-and-mode");
        let tracker = SessionAccountTracker::new();

        // 1) resolve(None) 后首次 resolve_with_mode(Desktop) 必须持久化锁定 Desktop，不因后续 Cli 翻转
        let ids0 = tracker.resolve("scope-persist", "acct-1", UUID_A);
        assert_eq!(ids0.client_mode, None);
        assert!(tracker.commit_account_generation("scope-persist", UUID_A, "acct-1", ids0.generation));
        let ids1 = tracker.resolve_with_mode("scope-persist", "acct-1", UUID_A, CodexClientMode::Desktop);
        assert_eq!(ids1.client_mode, Some(CodexClientMode::Desktop));
        let ids2 = tracker.resolve_with_mode("scope-persist", "acct-1", UUID_A, CodexClientMode::Cli);
        assert_eq!(ids2.client_mode, Some(CodexClientMode::Desktop));

        // 2) 空 thread_id 的无状态请求不得互相锁定客户端模式
        let stateless_d = tracker.resolve_with_mode("scope-empty", "acct-1", "", CodexClientMode::Desktop);
        assert_eq!(stateless_d.client_mode, Some(CodexClientMode::Desktop));
        let stateless_c = tracker.resolve_with_mode("scope-empty", "acct-1", "", CodexClientMode::Cli);
        assert_eq!(stateless_c.client_mode, Some(CodexClientMode::Cli));

        // 3) 带点号的 namespace（如 mcp.browser）在 function_call 与 ambient function_call_output 上均放行
        let dotted_body = json!({
            "model": "gpt-6.3-astra",
            "stream": true,
            "input": [
                {
                    "type": "function_call",
                    "call_id": "call_dot_1",
                    "namespace": "mcp.browser",
                    "name": "open_tab",
                    "arguments": "{}"
                },
                {
                    "type": "function_call_output",
                    "name": "browser_tabs",
                    "namespace": "mcp.browser",
                    "output": "<tabs/>"
                }
            ]
        });
        let out = translate_request(
            &dotted_body.to_string(),
            &[("user-agent".into(), "Codex Desktop/26.1209.5187.0 (Windows 10.0.26300; x86_64)".into())],
            "gpt-6.3-astra",
            UUID_TURN_1,
            &identity,
            &ids1,
            &TranslateOptions::default(),
        )
        .unwrap();
        assert_eq!(out.flavor, ClientFlavor::CodexDesktop);
        assert!(validate_outbound_frame(&out.body, false, true, false).is_ok());

        // 4) 请求头 x-codex-turn-metadata 即使省略 installation_id，含 windows_mxc / composer 仍识别为 Desktop
        assert_eq!(
            detect_client_flavor(
                "{}",
                &[("x-codex-turn-metadata".into(), r#"{"sandbox":"windows_mxc"}"#.into())]
            ),
            ClientFlavor::CodexDesktop
        );
    }

    #[test]
    fn codex_01774_persistent_mode_audio_modality_and_new_items_pass_strict_whitelist() {
        let mut identity = CodexIdentity::generate("astra-01774");
        identity.os_type = "Windows".to_owned();
        identity.os_version = "10.0.26300".to_owned();
        identity.arch = "x86_64".to_owned();
        identity.home_dir = "C:\\Users\\alex".to_owned();
        let tracker = SessionAccountTracker::new();
        let ids = tracker.resolve_with_mode(
            "scope-01774",
            "acct-win",
            "019c7777-aaaa-7bbb-8ccc-111111111111",
            CodexClientMode::Desktop,
        );
        let desktop_id = identity.for_client_mode(CodexClientMode::Desktop);

        // 1) A 线持久模式 + 音频输入 + configuration_update + prompt_cache_options.ttl + partial_answer + 多代理 + 压缩标记 + 脏字段
        let dirty_body = json!({
            "model": "gpt-6.3-astra",
            "stream": true,
            "reasoning": {"effort": "persistent", "context": "all_turns", "evil_r": 1},
            "prompt_cache_options": {"ttl": "30m", "evil_pco": "bad"},
            "input": [
                {
                    "type": "message",
                    "role": "user",
                    "content": [
                        {"type": "input_text", "text": "听一下这段语音并持续跑完测试", "evil_k": 1},
                        {"type": "input_audio", "audio_url": "data:audio/mp3;base64,SUQz", "evil_a": true}
                    ],
                    "internal_chat_message_metadata_passthrough": {
                        "turn_id": UUID_TURN_1,
                        "create_time": 1797200000.0,
                        "cell_id": "cell_1",
                        "executed_tool_calls": [
                            {"name": "exec", "arguments": {"cmd": "ls"}, "tool_result_sources": [], "evil_etc": 1}
                        ],
                        "tool_calls_complete": true,
                        "content_token_count": 420,
                        "evil_pt": "drop"
                    }
                },
                {
                    "type": "configuration_update",
                    "reasoning": {"effort": "persistent", "summary": "concise", "evil_cu": 9},
                    "extra_cu": "drop"
                },
                {
                    "type": "message",
                    "role": "assistant",
                    "phase": "partial_answer",
                    "content": [{"type": "output_text", "text": "已完成第一阶段验证，继续排查剩余用例"}]
                },
                {
                    "type": "function_call",
                    "call_id": "call_enc_1",
                    "name": "exec",
                    "arguments": "{}",
                    "encrypted_function_args": ["enc_args_payload"],
                    "evil_fc": 1
                },
                {
                    "type": "function_call_output",
                    "call_id": "call_enc_1",
                    "output": [
                        {"type": "input_audio", "file_id": "file_audio_123", "evil_fa": 1},
                        {"type": "encrypted_content", "encrypted_content": "enc_out_blob", "evil_ec": 1}
                    ]
                },
                {
                    "type": "agent_message",
                    "id": "am_1",
                    "author": "/root/worker-1",
                    "recipient": "/root",
                    "content": [
                        {"type": "input_text", "text": "子代理检查通过"},
                        {"type": "input_audio", "audio_url": "data:audio/wav;base64,UklG"},
                        {"type": "encrypted_content", "encrypted_content": "enc_agent_blob"},
                        {"type": "future_unknown_part", "x": 1}
                    ],
                    "evil_am": 1
                },
                {
                    "type": "image_generation_call",
                    "id": "ig_1",
                    "status": "completed",
                    "revised_prompt": "a pelican on a bicycle",
                    "result": "base64img",
                    "evil_ig": 1
                },
                {"type": "compaction_trigger", "id": "ct_1", "evil_ct": 1},
                {"type": "context_compaction", "id": "cc_1", "encrypted_content": "enc_cc", "evil_cc": 1}
            ]
        });

        let out = translate_request(
            &dirty_body.to_string(),
            &[("originator".into(), "codex_desktop".into())],
            "gpt-6.3-astra",
            UUID_TURN_1,
            &desktop_id,
            &ids,
            &TranslateOptions::default(),
        )
        .unwrap();
        assert_eq!(out.stripped_unknown_content_parts, 1);
        assert!(
            validate_outbound_frame(&out.body, false, true, false).is_ok(),
            "0.177.4 持久模式 + 音频出站报文必须通过严格白名单守卫: {:?}",
            validate_outbound_frame(&out.body, false, true, false)
        );
        let parsed: Value = serde_json::from_str(&out.body).unwrap();
        // 对齐官方 0.178.0 `reasoning_effort.rs:36-37`：本地 `"persistent"` 线协议发 `"disabled"`
        assert_eq!(parsed["reasoning"]["effort"], "disabled");
        assert_eq!(parsed["prompt_cache_options"]["ttl"], "30m");
        assert!(parsed["prompt_cache_options"].get("evil_pco").is_none());
        let items = parsed["input"].as_array().unwrap();
        assert_eq!(items[0]["content"][1]["type"], "input_audio");
        assert_eq!(items[0]["content"][1]["audio_url"], "data:audio/mp3;base64,SUQz");
        assert!(items[0]["content"][1].get("evil_a").is_none());
        assert_eq!(
            items[0]["internal_chat_message_metadata_passthrough"]["cell_id"],
            "cell_1"
        );
        assert_eq!(
            items[0]["internal_chat_message_metadata_passthrough"]["executed_tool_calls"],
            json!([{"name": "exec", "arguments": {"cmd": "ls"}, "tool_result_sources": []}])
        );
        assert_eq!(
            items[0]["internal_chat_message_metadata_passthrough"]["tool_calls_complete"],
            true
        );
        // 对齐官方 `protocol/src/models.rs:1090-1096`：`content_token_count` 为 skip_serializing，出站必须剥离
        assert!(items[0]["internal_chat_message_metadata_passthrough"]
            .get("content_token_count")
            .is_none());
        assert!(items[0]["internal_chat_message_metadata_passthrough"]
            .get("evil_pt")
            .is_none());
        assert_eq!(items[1]["type"], "configuration_update");
        assert_eq!(items[1]["reasoning"]["effort"], "disabled");
        assert!(items[1].get("extra_cu").is_none());
        assert_eq!(items[2]["phase"], "partial_answer");
        assert_eq!(items[3]["encrypted_function_args"], json!(["enc_args_payload"]));
        assert_eq!(items[4]["output"][0]["file_id"], "file_audio_123");
        assert_eq!(items[4]["output"][1]["type"], "encrypted_content");
        assert_eq!(items[5]["type"], "agent_message");
        assert_eq!(items[5]["content"].as_array().unwrap().len(), 3);
        assert_eq!(items[6]["type"], "image_generation_call");
        assert_eq!(items[7]["type"], "compaction_trigger");
        assert_eq!(items[8]["type"], "context_compaction");

        // 2) B 线客户端（如 OpenCode）显式请求 persistent 与 input_audio 时，绝不降级或丢弃
        let b_line = json!({
            "model": "gpt-6.3-astra",
            "stream": true,
            "reasoning": {"effort": "persistent"},
            "prompt_cache_options": {"ttl": "12h"},
            "input": [{
                "role": "user",
                "content": [
                    {"type": "input_text", "text": "分析音频并持久执行"},
                    {"type": "input_audio", "audio_url": "data:audio/wav;base64,UklG"}
                ]
            }]
        });
        let b_ids = tracker.resolve_with_mode(
            "scope-b-persist",
            "acct-win",
            "ses_b_persist",
            CodexClientMode::Cli,
        );
        let b_out = translate_request(
            &b_line.to_string(),
            &[("user-agent".into(), "opencode/2.5".into())],
            "gpt-6.3-astra",
            "019c7777-aaaa-7bbb-8ccc-222222222222",
            &identity,
            &b_ids,
            &TranslateOptions::default(),
        )
        .unwrap();
        assert!(validate_outbound_frame(&b_out.body, false, true, false).is_ok());
        let b_parsed: Value = serde_json::from_str(&b_out.body).unwrap();
        assert_eq!(b_parsed["reasoning"]["effort"], "disabled");
        let b_tm: Value = serde_json::from_str(
            b_parsed["client_metadata"]["x-codex-turn-metadata"]
                .as_str()
                .unwrap(),
        )
        .unwrap();
        assert_eq!(b_tm["reasoning_effort"], "persistent");
        assert_eq!(b_parsed["prompt_cache_options"]["ttl"], "12h");

        // 3) 守卫 fail-closed 验证：普通 message 不允许 encrypted_content；input_audio 缺源拒收；非法 ttl / configuration_update 拒收
        let bad_msg_enc = json!({
            "model": "gpt-6.3-astra",
            "stream": true,
            "store": false,
            "input": [{
                "type": "message",
                "role": "user",
                "content": [{"type": "encrypted_content", "encrypted_content": "abc"}]
            }]
        });
        assert!(validate_outbound_frame(&bad_msg_enc.to_string(), false, true, false).is_err());

        let bad_audio = json!({
            "model": "gpt-6.3-astra",
            "stream": true,
            "store": false,
            "input": [{
                "type": "message",
                "role": "user",
                "content": [{"type": "input_audio"}]
            }]
        });
        assert!(validate_outbound_frame(&bad_audio.to_string(), false, true, false).is_err());

        let bad_ttl = json!({
            "model": "gpt-6.3-astra",
            "stream": true,
            "store": false,
            "prompt_cache_options": {"ttl": "999h"},
            "input": []
        });
        assert!(validate_outbound_frame(&bad_ttl.to_string(), false, true, false).is_err());

        let bad_cu = json!({
            "model": "gpt-6.3-astra",
            "stream": true,
            "store": false,
            "input": [{"type": "configuration_update", "reasoning": {"effort": "bogus"}}]
        });
        assert!(validate_outbound_frame(&bad_cu.to_string(), false, true, false).is_err());

        // 4) 对齐真机抓包（real_codex_01774_persistent_audio.jsonl）：
        // codex.exe 0.177.4 持久模式顶层发 reasoning.effort="disabled"，而 turn_metadata.reasoning_effort="persistent"；
        // 续轮切回 high 时顶层仍保持 "disabled"，turn_metadata.reasoning_effort="high" 且 input 末尾带 configuration_update。
        let captured_turn1 = json!({
            "model": "gpt-6.3-astra",
            "stream": true,
            "reasoning": {"effort": "disabled", "context": "all_turns"},
            "input": [{
                "type": "message",
                "role": "user",
                "content": [
                    {"type": "input_text", "text": "听一下这段音频并在持久模式下完成分析"},
                    {"type": "input_audio", "audio_url": "data:audio/wav;base64,UklGRqQM"}
                ]
            }],
            "client_metadata": {
                "x-codex-installation-id": "8dc7c717-de99-4513-b51c-2cadf1eecf05",
                "x-codex-turn-metadata": json!({
                    "installation_id": "8dc7c717-de99-4513-b51c-2cadf1eecf05",
                    "session_id": "01a27fc2-6ec8-7020-97f0-8987cfab9ccf",
                    "thread_id": "01a27fc2-6ec8-7020-97f0-8987cfab9ccf",
                    "turn_id": UUID_TURN_1,
                    "request_kind": "turn",
                    "sandbox": "windows_mxc",
                    "sandbox_mode": "read-only",
                    "analytics_enabled": false,
                    "model": "gpt-6.3-astra",
                    "reasoning_effort": "persistent"
                }).to_string()
            }
        });
        let cap_out = translate_request(
            &captured_turn1.to_string(),
            &[("originator".into(), "codex_desktop".into())],
            "gpt-6.3-astra",
            UUID_TURN_1,
            &desktop_id,
            &ids,
            &TranslateOptions::default(),
        )
        .unwrap();
        assert!(validate_outbound_frame(&cap_out.body, false, true, false).is_ok());
        let cap_parsed: Value = serde_json::from_str(&cap_out.body).unwrap();
        assert_eq!(cap_parsed["reasoning"]["effort"], "disabled");
        let cap_tm: Value = serde_json::from_str(
            cap_parsed["client_metadata"]["x-codex-turn-metadata"]
                .as_str()
                .unwrap(),
        )
        .unwrap();
        assert_eq!(cap_tm["reasoning_effort"], "persistent");
    }

    #[test]
    fn codex_01780_compaction_v2_audio_passthrough_and_beta_features() {
        let mut identity = CodexIdentity::generate("win-desktop-01780");
        identity.os_type = "Windows".to_owned();
        identity.os_version = "10.0.26300".to_owned();
        identity.arch = "x86_64".to_owned();
        identity.home_dir = "C:\\Users\\alex".to_owned();
        let desktop_id = identity.for_client_mode(CodexClientMode::Desktop);
        let tracker = SessionAccountTracker::new();
        let ids = tracker.resolve_with_mode(
            "scope-01780",
            "acct-win",
            "01a27fe5-e0d0-7fb2-9d1e-8b94cf251413",
            CodexClientMode::Desktop,
        );

        // 1) 回放 0.178.0 Desktop Frame #58（remote_compaction_v2 独立压缩帧）+ 注入脏未知嵌套键
        let compaction_tm = json!({
            "installation_id": "eca31a66-fe72-437f-ad73-fdec69b12640",
            "session_id": "01a27fe5-e0d0-7fb2-9d1e-8b94cf251413",
            "thread_id": "01a27fe5-e0d0-7fb2-9d1e-8b94cf251413",
            "agent_name": "/root",
            "turn_id": "01a27fe5-e2c2-7192-a6cf-93e1c7ec53fb",
            "window_id": "01a27fe5-e0d0-7fb2-9d1e-8b94cf251413:0",
            "window_number": 0,
            "context_window_id": "01a27fe5-e0d9-79d2-891f-8f819fb89a99",
            "request_kind": "compaction",
            "history_initialization": "new",
            "root_turn_id": "01a27fe5-e2c2-7192-a6cf-93e1c7ec53fb",
            "sandbox": "windows_mxc",
            "sandbox_mode": "read-only",
            "auto_review_enabled": false,
            "node_repl_auto_review_required": true,
            "node_repl_disabled": false,
            "turn_started_at_unix_ms": 1797442101955_u64,
            "analytics_enabled": true,
            "compaction": {
                "trigger": "manual",
                "reason": "user_requested",
                "implementation": "responses_compaction_v2",
                "phase": "standalone_turn",
                "strategy": "memento",
                "evil_nested_key": "must_be_stripped"
            }
        })
        .to_string();
        let compaction_frame = json!({
            "type": "response.create",
            "model": "gpt-6.3-astra",
            "stream": true,
            "input": [{"type": "compaction_trigger"}],
            "tool_choice": "auto",
            "parallel_tool_calls": false,
            "reasoning": {"effort": "disabled", "context": "all_turns"},
            "store": false,
            "include": ["reasoning.encrypted_content"],
            "prompt_cache_key": "01a27fe5-e0d0-7fb2-9d1e-8b94cf251413",
            "text": {"verbosity": "low"},
            "client_metadata": {
                "x-codex-installation-id": "eca31a66-fe72-437f-ad73-fdec69b12640",
                "x-codex-window-id": "01a27fe5-e0d0-7fb2-9d1e-8b94cf251413:0",
                "session_id": "01a27fe5-e0d0-7fb2-9d1e-8b94cf251413",
                "thread_id": "01a27fe5-e0d0-7fb2-9d1e-8b94cf251413",
                "turn_id": "01a27fe5-e2c2-7192-a6cf-93e1c7ec53fb",
                "root_turn_id": "01a27fe5-e2c2-7192-a6cf-93e1c7ec53fb",
                "guardian_credits_requested": "true",
                "x-codex-turn-metadata": compaction_tm
            }
        });
        let out = translate_request(
            &compaction_frame.to_string(),
            &[
                ("originator".into(), "codex_desktop".into()),
                (
                    "x-codex-beta-features".into(),
                    "remote_compaction_v2,prevent_idle_sleep,async_compaction,idle_sleep,guardian_credits,bogus_flag".into(),
                ),
            ],
            "gpt-6.3-astra",
            "01a27fe5-e2c2-7192-a6cf-93e1c7ec53fb",
            &desktop_id,
            &ids,
            &TranslateOptions::default(),
        )
        .unwrap();
        assert!(validate_outbound_frame(&out.body, false, true, false).is_ok());
        assert_eq!(
            header_value(&out.headers, "x-codex-beta-features"),
            Some("remote_compaction_v2,prevent_idle_sleep")
        );
        let parsed: Value = serde_json::from_str(&out.body).unwrap();
        assert_eq!(parsed["input"], json!([{"type": "compaction_trigger"}]));
        let tm_raw = parsed["client_metadata"]["x-codex-turn-metadata"]
            .as_str()
            .unwrap();
        let tm: Value = serde_json::from_str(tm_raw).unwrap();
        assert_eq!(tm["request_kind"], "compaction");
        assert!(tm.get("model").is_none(), "压缩帧原包无 model 不应强塞");
        assert!(
            tm.get("reasoning_effort").is_none(),
            "压缩帧原包无 reasoning_effort 不应强塞"
        );
        assert_eq!(
            tm["compaction"],
            json!({
                "trigger": "manual",
                "reason": "user_requested",
                "implementation": "responses_compaction_v2",
                "phase": "standalone_turn",
                "strategy": "memento"
            })
        );
        // 守卫 fail-closed：拒绝未知 compaction 子键、空对象或非法值
        let bad_comp_key = json!({
            "type": "response.create",
            "model": "gpt-6.3-astra",
            "stream": true,
            "store": false,
            "input": [{"type": "compaction_trigger"}],
            "client_metadata": {
                "guardian_credits_requested": "true",
                "x-codex-turn-metadata": json!({
                    "request_kind": "compaction",
                    "compaction": {"trigger": "manual", "evil": "boom"}
                }).to_string()
            }
        });
        assert!(validate_outbound_frame(&bad_comp_key.to_string(), false, true, false).is_err());
        let bad_comp_empty = json!({
            "type": "response.create",
            "model": "gpt-6.3-astra",
            "stream": true,
            "store": false,
            "input": [{"type": "compaction_trigger"}],
            "client_metadata": {
                "guardian_credits_requested": "true",
                "x-codex-turn-metadata": json!({
                    "request_kind": "compaction",
                    "compaction": {}
                }).to_string()
            }
        });
        assert!(validate_outbound_frame(&bad_comp_empty.to_string(), false, true, false).is_err());

        // 2) B 线 Lite 音频内容块在 passthrough 中应标记为 user.audio（与 0.178.0 Frame #37 对齐）
        let b_audio = json!({
            "model": "gpt-6.3-astra",
            "stream": true,
            "input": [{
                "role": "user",
                "content": [
                    {"type": "input_text", "text": "听一下音频并看图"},
                    {"type": "input_audio", "audio_url": "data:audio/wav;base64,UklGRqQM"},
                    {"type": "input_image", "image_url": "data:image/png;base64,iVBORw0K"}
                ]
            }]
        });
        let b_ids = tracker.resolve_with_mode(
            "scope-01780-b",
            "acct-win",
            "ses_b_audio_01780",
            CodexClientMode::Cli,
        );
        let b_out = translate_request(
            &b_audio.to_string(),
            &[("user-agent".into(), "opencode/2.5".into())],
            "gpt-6.3-astra",
            "019c8888-aaaa-7bbb-8ccc-333333333333",
            &identity,
            &b_ids,
            &TranslateOptions::default(),
        )
        .unwrap();
        assert!(validate_outbound_frame(&b_out.body, false, true, false).is_ok());
        let b_parsed: Value = serde_json::from_str(&b_out.body).unwrap();
        let user_msg = b_parsed["input"]
            .as_array()
            .unwrap()
            .iter()
            .find(|it| it["role"] == "user")
            .unwrap();
        assert_eq!(
            user_msg["internal_chat_message_metadata_passthrough"]["content_item_kinds"],
            json!(["user.text", "user.audio", "user.image"])
        );
    }

    #[test]
    fn live_01780_access_programs_object_request_country_and_logprobs_parity() {
        let mut identity = CodexIdentity::generate("live-01780-parity");
        identity.os_type = "Ubuntu".to_owned();
        let tracker = SessionAccountTracker::new();
        let ids = tracker.resolve(
            "scope-live-01780",
            "acct-live",
            "01a280a8-cdc9-7733-b523-a5d1fdd99b6e",
        );

        // 1) A 线实包：access_programs 对象 {"cyber":"standard"}、request_country "JP"、output_text.logprobs []
        let live_frame = json!({
            "type": "response.create",
            "model": "gpt-6.3-astra",
            "stream": true,
            "input": [
                {
                    "type": "additional_tools",
                    "id": "at_01a280a8-d60b-77e0-9e4f-7a730b35ee56",
                    "role": "developer",
                    "tools": [{
                        "type": "namespace",
                        "name": "functions",
                        "description": "",
                        "tools": [{
                            "type": "function",
                            "name": "wait",
                            "description": "wait",
                            "strict": false,
                            "parameters": {"type": "object", "properties": {}}
                        }]
                    }]
                },
                {
                    "type": "message",
                    "status": "completed",
                    "id": "msg_0e4b6dca7604ce0d016b22fc20436c87d0ac62d722efd115b1",
                    "role": "assistant",
                    "phase": "commentary",
                    "content": [{
                        "type": "output_text",
                        "text": "checking retry.py",
                        "annotations": [],
                        "logprobs": []
                    }],
                    "internal_chat_message_metadata_passthrough": {
                        "turn_id": "01a280a8-d3e3-7cd2-9f68-3b607290447a",
                        "create_time": 1797454880.5515273,
                        "content_item_kinds": ["unknown"]
                    }
                },
                {
                    "type": "configuration_update",
                    "reasoning": {"effort": "medium"}
                }
            ],
            "tool_choice": "auto",
            "parallel_tool_calls": false,
            "reasoning": {"effort": "medium", "context": "all_turns"},
            "store": false,
            "include": ["reasoning.encrypted_content"],
            "prompt_cache_key": "01a280a8-cdc9-7733-b523-a5d1fdd99b6e",
            "text": {"verbosity": "low"},
            "client_metadata": {
                "x-codex-installation-id": "574490c0-4bd8-47c7-a690-d8b4d7a3df44",
                "session_id": "01a280a8-cdc9-7733-b523-a5d1fdd99b6e",
                "thread_id": "01a280a8-cdc9-7733-b523-a5d1fdd99b6e",
                "turn_id": "01a280a8-d3e3-7cd2-9f68-3b607290447a",
                "root_turn_id": "01a280a8-d3e3-7cd2-9f68-3b607290447a",
                "x-codex-window-id": "01a280a8-cdc9-7733-b523-a5d1fdd99b6e:0",
                "guardian_credits_requested": "true"
            },
            "access_programs": {"cyber": "standard", "unknown_injected": "drop"},
            "request_country": "JP"
        });
        let a_out = translate_request(
            &live_frame.to_string(),
            &[
                ("originator".into(), "codex_exec".into()),
                ("user-agent".into(), "codex_exec/0.178.0 (Ubuntu 26.4.0; x86_64) xterm-256color (codex_exec; 0.178.0)".into()),
            ],
            "gpt-6.3-astra",
            "01a280a8-d3e3-7cd2-9f68-3b607290447a",
            &identity,
            &ids,
            &TranslateOptions::default(),
        )
        .unwrap();
        assert!(validate_outbound_frame(&a_out.body, false, true, false).is_ok());
        let a_parsed: Value = serde_json::from_str(&a_out.body).unwrap();
        assert_eq!(a_parsed["access_programs"], json!({"cyber": "standard"}));
        assert_eq!(a_parsed["request_country"], json!("JP"));
        assert_eq!(a_parsed["input"][1]["content"][0]["logprobs"], json!([]));
        assert_eq!(
            a_parsed["input"][1]["internal_chat_message_metadata_passthrough"]["create_time"],
            json!(1797454880.5515273)
        );

        // 2) B 线对 gpt-6.3-astra 自动补齐 access_programs: {"cyber":"standard"}，且绝不伪造 request_country
        let b_out = translate_request(
            &json!({
                "model": "gpt-6.3-astra",
                "stream": true,
                "input": [{"role": "user", "content": "hi"}],
                "request_country": "JP",
                "access_programs": ["legacy_array"]
            })
            .to_string(),
            &[("user-agent".into(), "opencode/2.5".into())],
            "gpt-6.3-astra",
            "01a280a8-d3e3-7cd2-9f68-3b607290447b",
            &identity,
            &ids,
            &TranslateOptions::default(),
        )
        .unwrap();
        assert!(validate_outbound_frame(&b_out.body, false, true, false).is_ok());
        let b_parsed: Value = serde_json::from_str(&b_out.body).unwrap();
        assert_eq!(b_parsed["access_programs"], json!({"cyber": "standard"}));
        assert!(b_parsed.get("request_country").is_none());

        // 3) 脏输入守卫拒绝：旧版数组、非法键、非法枚举、空对象、非法 request_country、非数组 logprobs
        for bad in [
            json!({"model":"gpt-6.3-astra","stream":true,"store":false,"access_programs":["cyber"],"input":[]}),
            json!({"model":"gpt-6.3-astra","stream":true,"store":false,"access_programs":{},"input":[]}),
            json!({"model":"gpt-6.3-astra","stream":true,"store":false,"access_programs":{"cyber":"root"},"input":[]}),
            json!({"model":"gpt-6.3-astra","stream":true,"store":false,"access_programs":{"evil":1},"input":[]}),
            json!({"model":"gpt-6.3-astra","stream":true,"store":false,"request_country":"jp","input":[]}),
            json!({"model":"gpt-6.3-astra","stream":true,"store":false,"request_country":"USA","input":[]}),
            json!({"model":"gpt-6.3-astra","stream":true,"store":false,"input":[{"type":"message","role":"assistant","content":[{"type":"output_text","text":"x","logprobs":"bad"}]}]}),
        ] {
            assert!(
                validate_outbound_frame(&bad.to_string(), false, true, false).is_err(),
                "脏输入必须被守卫拒单: {bad}"
            );
        }
    }

    #[test]
    fn slice2_uuidv7_logical_turn_invariance_and_b_line_turn_grouped_passthrough() {
        let assert_uuidv7 = |id: &str, label: &str| {
            let parsed = Uuid::parse_str(id).unwrap_or_else(|e| panic!("{label} 不是合法 UUID ({id}): {e}"));
            assert_eq!(
                parsed.get_version_num(),
                7,
                "{label} 必须是 RFC 9562 UUIDv7: {id}"
            );
            assert_eq!(
                parsed.get_variant(),
                uuid::Variant::RFC4122,
                "{label} 必须是 RFC 4122 变体: {id}"
            );
        };

        // 1) installation_id 保持 UUIDv4，其余会话/轮次/条目 ID 全为 UUIDv7
        let identity = CodexIdentity::generate("slice2-uuidv7");
        assert_eq!(Uuid::parse_str(&identity.installation_id).unwrap().get_version_num(), 4);
        assert_uuidv7(&generate_uuid_v7(), "generate_uuid_v7");

        let tracker = SessionAccountTracker::new();
        let mut ids = tracker.resolve("scope-v7", "acct-v7", "ses_nonuuid_opencode");
        assert_uuidv7(&ids.session_id, "session_id");
        assert_uuidv7(&ids.thread_id, "thread_id");
        assert_uuidv7(&ids.context_window_id, "context_window_id");

        // 2) 同逻辑轮内工具续轮复用同一 turn_id 与 turn_started_at_unix_ms；新用户轮次切换新 UUIDv7
        let turn1_body = json!({
            "model": "gpt-6.3-astra",
            "stream": true,
            "tools": [{"type": "function", "name": "read_file", "description": "read", "parameters": {"type": "object", "properties": {}}}],
            "input": [
                {"role": "developer", "content": "sys"},
                {"role": "user", "content": "read retry.py"}
            ]
        })
        .to_string();
        let (t1_id, t1_started) = tracker.resolve_turn("scope-v7", "ses_nonuuid_opencode", "acct-v7", &turn1_body);
        assert_uuidv7(&t1_id, "turn1_id");
        ids.active_turn_started_at_ms = Some(t1_started);

        let tool_followup_body = json!({
            "model": "gpt-6.3-astra",
            "stream": true,
            "tools": [{"type": "function", "name": "read_file", "description": "read", "parameters": {"type": "object", "properties": {}}}],
            "input": [
                {"role": "developer", "content": "sys"},
                {"role": "user", "content": "read retry.py"},
                {"type": "function_call", "call_id": "call_1", "name": "read_file", "arguments": "{}"},
                {"type": "function_call_output", "call_id": "call_1", "output": "ok"}
            ]
        })
        .to_string();
        let (t1_followup_id, t1_followup_started) =
            tracker.resolve_turn("scope-v7", "ses_nonuuid_opencode", "acct-v7", &tool_followup_body);
        assert_eq!(t1_followup_id, t1_id, "工具续轮必须保持同一 turn_id");
        assert_eq!(t1_followup_started, t1_started, "工具续轮必须保持同一 turn_started_at_unix_ms");

        let turn2_body = json!({
            "model": "gpt-6.3-astra",
            "stream": true,
            "input": [
                {"role": "developer", "content": "sys"},
                {"role": "user", "content": "read retry.py"},
                {"role": "assistant", "id": "msg_srv_t1", "content": [{"type": "output_text", "text": "done"}]},
                {"role": "user", "content": "next question"}
            ]
        })
        .to_string();
        let (t2_id, _) = tracker.resolve_turn("scope-v7", "ses_nonuuid_opencode", "acct-v7", &turn2_body);
        assert_uuidv7(&t2_id, "turn2_id");
        assert_ne!(t2_id, t1_id, "新用户轮次必须切换新 UUIDv7 turn_id");

        // 3) B 线同轮条目共享同一 UUIDv7 turn_id，微秒级递增，且 at_/msg_/fco_ 均为 UUIDv7
        let out = translate_request(
            &tool_followup_body,
            &[("user-agent".into(), "opencode/2.5".into())],
            "gpt-6.3-astra",
            &t1_followup_id,
            &identity,
            &ids,
            &TranslateOptions::default(),
        )
        .unwrap();
        let parsed: Value = serde_json::from_str(&out.body).unwrap();
        let items = parsed["input"].as_array().unwrap();
        let at_uuid = items[0]["id"].as_str().unwrap().strip_prefix("at_").unwrap();
        let dev_uuid = items[1]["id"].as_str().unwrap().strip_prefix("msg_").unwrap();
        let usr_uuid = items[2]["id"].as_str().unwrap().strip_prefix("msg_").unwrap();
        let fco_uuid = items[4]["id"].as_str().unwrap().strip_prefix("fco_").unwrap();
        assert_uuidv7(at_uuid, "at_id");
        assert_uuidv7(dev_uuid, "dev_msg_id");
        assert_uuidv7(usr_uuid, "usr_msg_id");
        assert_uuidv7(fco_uuid, "fco_id");

        let dev_tid = items[1]["internal_chat_message_metadata_passthrough"]["turn_id"]
            .as_str()
            .unwrap();
        let usr_tid = items[2]["internal_chat_message_metadata_passthrough"]["turn_id"]
            .as_str()
            .unwrap();
        let fco_tid = items[4]["internal_chat_message_metadata_passthrough"]["turn_id"]
            .as_str()
            .unwrap();
        assert_uuidv7(dev_tid, "passthrough turn_id");
        assert_eq!(dev_tid, usr_tid, "同轮 developer 与 user 必须共享同一 turn_id");
        assert_eq!(usr_tid, fco_tid, "同轮工具结果必须共享同一 turn_id");
    }

    #[test]
    fn reasoning_summary_and_desktop_synthesized_turn_metadata_match_01780_captures() {
        let mut win_identity = CodexIdentity::generate("win-desktop-01780");
        win_identity.os_type = "Windows".to_owned();
        win_identity.os_version = "10.0.26100".to_owned();
        win_identity.arch = "x86_64".to_owned();
        win_identity.terminal = "windows_terminal".to_owned();
        let tracker = SessionAccountTracker::new();
        let ids = tracker.resolve("scope-summary", "acct-win", "01a280a8-cdc9-7733-b523-a5d1fdd99b6e");

        // 1) 官方 0.178.0 `codex-tui` 全部模型均声明 `supports_reasoning_summary_parameter = true`（缺省为 true）；
        //    `default_reasoning_summary = "none"` 仅表示未传时的默认行为，不禁止显式请求 summary。
        assert!(model_supports_reasoning_summaries("gpt-6.3-astra"));
        assert!(model_supports_reasoning_summaries("gpt-6.2-sol"));
        assert!(model_supports_reasoning_summaries("gpt-5.6-sol"));
        assert!(model_supports_reasoning_summaries("gpt-5.4"));
        assert!(model_supports_reasoning_summaries("gpt-5.5"));
        assert!(!parse_supports_reasoning_summaries(&json!({
            "supports_reasoning_summary_parameter": false,
            "default_reasoning_summary": "auto"
        })));
        assert!(!parse_supports_reasoning_summaries(&json!({
            "supports_reasoning_summaries": false
        })));
        assert!(parse_supports_reasoning_summaries(&json!({
            "default_reasoning_summary": "none"
        })));

        // 2) gpt-6.3-astra 必须保留顶层与 configuration_update 中的合法 reasoning.summary，
        //    同时保持 effort -> summary -> context 键序；"none" 与脏值仍被省略/剥离。
        let lite_body = json!({
            "model": "gpt-6.3-astra",
            "stream": true,
            "reasoning": {"effort": "medium", "summary": "auto"},
            "input": [
                {"role": "user", "content": "hi"},
                {"type": "configuration_update", "reasoning": {"effort": "high", "summary": "concise"}}
            ]
        });
        let lite_out = translate_request(
            &lite_body.to_string(),
            &[("user-agent".into(), "opencode/2.5".into())],
            "gpt-6.3-astra",
            "01a280a8-d3e3-7cd2-9f68-3b607290447a",
            &win_identity,
            &ids,
            &TranslateOptions::default(),
        )
        .unwrap();
        assert!(
            lite_out
                .body
                .contains(r#""reasoning":{"effort":"medium","summary":"auto","context":"all_turns"}"#),
            "gpt-6.3-astra 必须按 effort->summary->context 保留合法 reasoning.summary: {}",
            lite_out.body
        );
        let lite_parsed: Value = serde_json::from_str(&lite_out.body).unwrap();
        assert_eq!(
            lite_parsed["reasoning"],
            json!({"effort": "medium", "summary": "auto", "context": "all_turns"})
        );
        let cu = lite_parsed["input"]
            .as_array()
            .unwrap()
            .iter()
            .find(|i| i["type"] == "configuration_update")
            .unwrap();
        // 对齐官方 `protocol/src/models/configuration_update.rs:11-13`：configuration_update.reasoning 仅保留 effort，剥离 summary
        assert_eq!(cu["reasoning"], json!({"effort": "high"}));

        // 2b) gpt-6.3-astra 传入 summary="none"、未传 summary、或传入非白名单脏值时，必须省略 summary
        for (label, reasoning_val) in [
            ("none", json!({"effort": "medium", "summary": "none"})),
            ("omitted", json!({"effort": "medium"})),
            ("dirty", json!({"effort": "medium", "summary": "evil_mode", "extra_junk": true})),
        ] {
            let body = json!({
                "model": "gpt-6.3-astra",
                "stream": true,
                "reasoning": reasoning_val,
                "input": [{"role": "user", "content": "hi"}]
            });
            let out = translate_request(
                &body.to_string(),
                &[("user-agent".into(), "opencode/2.5".into())],
                "gpt-6.3-astra",
                "01a280a8-d3e3-7cd2-9f68-3b607290447d",
                &win_identity,
                &ids,
                &TranslateOptions::default(),
            )
            .unwrap();
            let parsed: Value = serde_json::from_str(&out.body).unwrap();
            assert_eq!(
                parsed["reasoning"],
                json!({"effort": "medium", "context": "all_turns"}),
                "gpt-6.3-astra ({label}) 必须省略 summary"
            );
        }

        // 3) 支持摘要的模型（gpt-5.4）保留合法 summary，但按官方口径省略 "none"
        let full_body = json!({
            "model": "gpt-5.4",
            "stream": true,
            "reasoning": {"effort": "high", "summary": "detailed"},
            "input": [{"role": "user", "content": "hi"}]
        });
        let full_out = translate_request(
            &full_body.to_string(),
            &[("user-agent".into(), "opencode/2.5".into())],
            "gpt-5.4",
            "01a280a8-d3e3-7cd2-9f68-3b607290447b",
            &win_identity,
            &ids,
            &TranslateOptions::default(),
        )
        .unwrap();
        let full_parsed: Value = serde_json::from_str(&full_out.body).unwrap();
        assert_eq!(
            full_parsed["reasoning"],
            json!({"effort": "high", "summary": "detailed"})
        );

        let none_summary_body = json!({
            "model": "gpt-5.4",
            "stream": true,
            "reasoning": {"effort": "high", "summary": "none"},
            "input": [{"role": "user", "content": "hi"}]
        });
        let none_out = translate_request(
            &none_summary_body.to_string(),
            &[("user-agent".into(), "opencode/2.5".into())],
            "gpt-5.4",
            "01a280a8-d3e3-7cd2-9f68-3b607290447c",
            &win_identity,
            &ids,
            &TranslateOptions::default(),
        )
        .unwrap();
        let none_parsed: Value = serde_json::from_str(&none_out.body).unwrap();
        assert_eq!(none_parsed["reasoning"], json!({"effort": "high"}));

        // 4) Desktop 合成 turn_metadata 精确对齐官方 0.178.0 Desktop 实包（20 键，不含 thread_source / turn_trigger）
        let desktop_ids = tracker.resolve_with_mode(
            "scope-desktop-synth",
            "acct-win",
            "01a280a8-cdc9-7733-b523-a5d1fdd99b6f",
            CodexClientMode::Desktop,
        );
        let desktop_out = translate_request(
            &json!({
                "model": "gpt-6.3-astra",
                "stream": true,
                "input": [{"type": "message", "role": "user", "content": [{"type": "input_text", "text": "hi"}]}]
            })
            .to_string(),
            &[("originator".into(), "codex_desktop".into())],
            "gpt-6.3-astra",
            "01a280a8-d3e3-7cd2-9f68-3b607290447d",
            &win_identity,
            &desktop_ids,
            &TranslateOptions::default(),
        )
        .unwrap();
        let desktop_parsed: Value = serde_json::from_str(&desktop_out.body).unwrap();
        let desktop_tm_raw = desktop_parsed["client_metadata"]["x-codex-turn-metadata"]
            .as_str()
            .unwrap();
        let desktop_tm_obj = RawObject::parse(desktop_tm_raw).unwrap();
        let desktop_tm_keys: Vec<&str> = desktop_tm_obj.keys().collect();
        assert_eq!(
            desktop_tm_keys,
            vec![
                "installation_id",
                "session_id",
                "thread_id",
                "agent_name",
                "turn_id",
                "window_id",
                "window_number",
                "context_window_id",
                "request_kind",
                "history_initialization",
                "root_turn_id",
                "sandbox",
                "sandbox_mode",
                "auto_review_enabled",
                "node_repl_auto_review_required",
                "node_repl_disabled",
                "turn_started_at_unix_ms",
                "analytics_enabled",
                "model",
            ]
        );
        let desktop_tm_val: Value = serde_json::from_str(desktop_tm_raw).unwrap();
        assert_eq!(desktop_tm_val["node_repl_auto_review_required"], false);
    }

    #[test]
    fn fast_tier_wire_alignment_toggle_normalization_and_dirty_inputs() {
        let identity = CodexIdentity::generate("fast-tier-test");
        let tracker = SessionAccountTracker::new();
        let ids = tracker.resolve("scope-fast", "acct-fast", "thread-fast");
        let cli_headers = vec![
            ("originator".to_owned(), "codex_exec".to_owned()),
            (
                "user-agent".to_owned(),
                "codex_exec/0.178.0 (Ubuntu 26.4.0; x86_64) xterm-256color (codex_exec; 0.178.0)"
                    .to_owned(),
            ),
            (
                "x-codex-routing-hint".to_owned(),
                "model=evil;tier=priority".to_owned(),
            ),
        ];
        let generic_headers = vec![("user-agent".to_owned(), "opencode/2.5".to_owned())];
        let opts_off = TranslateOptions::default();
        assert!(!opts_off.allow_fast_tier);
        let opts_on = TranslateOptions {
            allow_fast_tier: true,
            ..TranslateOptions::default()
        };

        // 1) 开关关闭（默认）：fast / priority 均被剥离，伪造的 routing-hint 也被覆写为 model=<m>
        for raw_tier in ["fast", "priority", "FAST", " Priority "] {
            let body = json!({
                "model": "gpt-6.3-astra",
                "stream": true,
                "service_tier": raw_tier,
                "input": [{"role": "user", "content": "hi"}]
            })
            .to_string();
            for hdrs in [&cli_headers, &generic_headers] {
                let out = translate_request(
                    &body,
                    hdrs,
                    "gpt-6.3-astra",
                    "01a280a8-d3e3-7cd2-9f68-3b6072904490",
                    &identity,
                    &ids,
                    &opts_off,
                )
                .unwrap();
                let parsed: Value = serde_json::from_str(&out.body).unwrap();
                assert!(
                    parsed.get("service_tier").is_none(),
                    "allow_fast_tier=false 必须剥离 {raw_tier}"
                );
                assert_eq!(
                    header_value(&out.headers, "x-codex-routing-hint"),
                    Some("model=gpt-6.3-astra")
                );
            }
        }

        // 2) 开关开启：精确小写 fast 与 priority 统一规范为线协议 "priority" 且头带 ;tier=priority（A/B 线均生效）
        for raw_tier in ["fast", "priority"] {
            let body = json!({
                "model": "gpt-6.3-astra",
                "stream": true,
                "service_tier": raw_tier,
                "input": [{"role": "user", "content": "hi"}]
            })
            .to_string();
            for hdrs in [&cli_headers, &generic_headers] {
                let out = translate_request(
                    &body,
                    hdrs,
                    "gpt-6.3-astra",
                    "01a280a8-d3e3-7cd2-9f68-3b6072904491",
                    &identity,
                    &ids,
                    &opts_on,
                )
                .unwrap();
                let parsed: Value = serde_json::from_str(&out.body).unwrap();
                assert_eq!(parsed["service_tier"], json!("priority"));
                assert_eq!(
                    header_value(&out.headers, "x-codex-routing-hint"),
                    Some("model=gpt-6.3-astra;tier=priority")
                );
                assert!(validate_outbound_frame_with_options(&out.body, false, true, false, true).is_ok());
                assert!(
                    validate_outbound_frame_with_options(&out.body, false, true, false, false).is_err(),
                    "传输守卫在 allow_fast_tier=false 时必须 fail-closed 拦截 priority"
                );
            }
        }

        // 3) default / auto 及非精确小写/带空白/未知脏值一律省略（防止大写或空白绕过上游 2x 计费表达式）
        for omitted in [
            "default",
            "auto",
            "DEFAULT",
            "FAST",
            "PRIORITY",
            "  fast  ",
            " Priority ",
            "FLEX",
            "turbo",
            "priority;evil=1",
        ] {
            let body = json!({
                "model": "gpt-6.3-astra",
                "stream": true,
                "service_tier": omitted,
                "input": [{"role": "user", "content": "hi"}]
            })
            .to_string();
            let out = translate_request(
                &body,
                &cli_headers,
                "gpt-6.3-astra",
                "01a280a8-d3e3-7cd2-9f68-3b6072904492",
                &identity,
                &ids,
                &opts_on,
            )
            .unwrap();
            let parsed: Value = serde_json::from_str(&out.body).unwrap();
            assert!(parsed.get("service_tier").is_none(), "{omitted} 不得上行");
            assert_eq!(
                header_value(&out.headers, "x-codex-routing-hint"),
                Some("model=gpt-6.3-astra")
            );
        }

        // 4) flex 档不受 fast 开关限制，按官方口径透传并带 ;tier=flex
        let flex_out = translate_request(
            &json!({
                "model": "gpt-6.3-astra",
                "stream": true,
                "service_tier": "flex",
                "input": [{"role": "user", "content": "hi"}]
            })
            .to_string(),
            &generic_headers,
            "gpt-6.3-astra",
            "01a280a8-d3e3-7cd2-9f68-3b6072904493",
            &identity,
            &ids,
            &opts_off,
        )
        .unwrap();
        let flex_parsed: Value = serde_json::from_str(&flex_out.body).unwrap();
        assert_eq!(flex_parsed["service_tier"], json!("flex"));
        assert_eq!(
            header_value(&flex_out.headers, "x-codex-routing-hint"),
            Some("model=gpt-6.3-astra;tier=flex")
        );

        // 5) 线协议守卫拒绝非规范值（fast / default / auto / 脏类型）
        for bad_tier in [json!("fast"), json!("default"), json!("auto"), json!("scale"), json!(42), json!({"k":1})] {
            let frame = json!({
                "model": "gpt-6.3-astra",
                "stream": true,
                "store": false,
                "service_tier": bad_tier,
                "input": []
            })
            .to_string();
            assert!(
                validate_outbound_frame_with_options(&frame, false, true, false, true).is_err(),
                "非线协议规范 service_tier 必须被守卫拒绝: {bad_tier}"
            );
        }
    }

    #[test]
    fn slice1_p0_dirty_input_contracts_b1_b4_b6_b7_b8_b13() {
        let mut win_id = CodexIdentity::generate("slice1-p0-win");
        win_id.os_type = "Windows".to_owned();
        win_id.os_version = "10.0.26100".to_owned();
        win_id.arch = "x86_64".to_owned();
        win_id.terminal = "WindowsTerminal".to_owned();
        win_id.home_dir = "C:\\Users\\alex".to_owned();
        let ids = DerivedSessionIds {
            session_id: UUID_A.to_owned(),
            thread_id: UUID_A.to_owned(),
            window_id: format!("{UUID_A}:0"),
            context_window_id: "01a280a8-d3e3-7cd2-9f68-3b6072904499".to_owned(),
            prompt_cache_key: UUID_A.to_owned(),
            session_created_at_ms: 1_797_454_880_000,
            active_turn_started_at_ms: Some(1_797_454_880_500),
            switched_account: false,
            remapped: false,
            account_switched: false,
            cold_session: false,
            generation: 1,
            client_mode: None,
        };

        // B1: CodexDesktop 回退非 Lite 请求（无 additional_tools，顶层混有 function/custom/namespace/tool_search(server)/web_search）
        // 必须全量按 0.178.0 封装进 input[0] additional_tools、零残留顶层 tools，保留 namespace 与 server tool_search，仅剥离 hosted web_search！
        let desktop_fallback_body = json!({
            "model": "gpt-6.3-astra",
            "instructions": "You are Claude Code.\nDesktop real instruction.",
            "truncation": "auto",
            "max_output_tokens": 2048,
            "stream": true,
            "reasoning": {"effort": "medium", "summary": "auto"},
            "stream_options": {
                "reasoning_summary_delivery": "sequential_cutoff",
                "include_obfuscation": true
            },
            "include": ["reasoning.encrypted_content", "output.encrypted_content"],
            "tools": [
                {
                    "type": "function",
                    "name": "exec_cmd",
                    "description": "run",
                    "strict": true,
                    "defer_loading": false,
                    "parameters": {"type": "object", "properties": {}}
                },
                {
                    "type": "custom",
                    "name": "apply_patch",
                    "description": "patch",
                    "defer_loading": true,
                    "format": {"type": "text"}
                },
                {
                    "type": "namespace",
                    "name": "mcp__github__",
                    "description": "GitHub tools",
                    "tools": [{
                        "type": "function",
                        "name": "list_prs",
                        "description": "prs",
                        "strict": false,
                        "defer_loading": true,
                        "parameters": {"type": "object", "properties": {}}
                    }]
                },
                {
                    "type": "tool_search",
                    "execution": "server",
                    "description": "search deferred tools",
                    "parameters": {"type": "object", "properties": {}}
                },
                {
                    "type": "web_search",
                    "external_web_access": true,
                    "indexed_web_access": true,
                    "filters": {"allowed_domains": ["openai.com"]}
                }
            ],
            "input": [
                {
                    "type": "message",
                    "encrypted_content": "enc_msg_1",
                    "role": "user",
                    "content": [
                        {"type": "input_text", "text": "inspect"},
                        {"type": "input_image", "file_id": "file_img_999", "detail": "high"}
                    ],
                    "internal_chat_message_metadata_passthrough": {
                        "turn_id": UUID_TURN_1,
                        "create_time": 1_797_454_880.5,
                        "content_item_metadata": [{
                            "provenance": {
                                "type": "developer_instructions",
                                "from_additional_requirements": true
                            }
                        }],
                        "executed_tool_calls": [{
                            "name": "exec_cmd",
                            "arguments": {"cmd": "pwd"},
                            "tool_result_sources": [{"type": "url", "url": "https://example.com"}],
                            "tool_result_metadata": {"ok": true}
                        }]
                    }
                },
                {
                    "type": "function_call",
                    "encrypted_content": "enc_fc_1",
                    "call_id": "call_1",
                    "name": "exec_cmd",
                    "arguments": "{}",
                    "encrypted_function_args": []
                },
                {
                    "type": "custom_tool_call",
                    "encrypted_content": "enc_ctc_1",
                    "call_id": "call_2",
                    "name": "apply_patch",
                    "namespace": "functions",
                    "input": "*** Begin Patch"
                },
                {
                    "type": "custom_tool_call_output",
                    "call_id": "call_2",
                    "name": "apply_patch",
                    "output": "ok"
                }
            ],
            "client_metadata": {
                "x-codex-turn-metadata": json!({
                    "installation_id": "client-inst",
                    "session_id": UUID_A,
                    "thread_id": UUID_A,
                    "turn_id": UUID_TURN_1,
                    "turn_trigger": "edit_user_message",
                    "sandbox": "windows_mxc"
                }).to_string()
            }
        });
        let out = translate_request(
            &desktop_fallback_body.to_string(),
            &[("originator".into(), "Codex Desktop".into())],
            "gpt-6.3-astra",
            UUID_TURN_1,
            &win_id,
            &ids,
            &TranslateOptions::default(),
        )
        .unwrap();
        assert_eq!(out.flavor, ClientFlavor::CodexDesktop);
        assert_eq!(out.wrapped_lite_function_names, vec!["exec_cmd", "apply_patch"]);
        // B7: A 线即使未发 x-codex-beta-features 也必须保底发出 remote_compaction_v2
        assert_eq!(
            header_value(&out.headers, "x-codex-beta-features"),
            Some("remote_compaction_v2")
        );
        assert_eq!(header_value(&out.headers, "originator"), Some("Codex Desktop"));

        let parsed: Value = serde_json::from_str(&out.body).unwrap();
        // B1: 顶层 tools 必须完全消失，全部客户端工具进 input[0] additional_tools
        assert!(parsed.get("tools").is_none(), "Lite 必须彻底移除顶层 tools");
        assert!(parsed.get("instructions").is_none());
        assert!(parsed.get("truncation").is_none());
        assert!(parsed.get("max_output_tokens").is_none());
        // B8: stream_options 仅保留 reasoning_summary_delivery，剥离伪造 include_obfuscation
        assert_eq!(
            parsed["stream_options"],
            json!({"reasoning_summary_delivery": "sequential_cutoff"})
        );
        assert_eq!(
            parsed["include"],
            json!(["reasoning.encrypted_content", "output.encrypted_content"])
        );
        let at_tools = parsed["input"][0]["tools"].as_array().unwrap();
        assert_eq!(parsed["input"][0]["type"], "additional_tools");
        assert_eq!(at_tools.len(), 3, "functions + mcp__github__ + tool_search(server)");
        assert_eq!(at_tools[0]["type"], "namespace");
        assert_eq!(at_tools[0]["name"], "functions");
        assert_eq!(at_tools[0]["tools"][0]["name"], "exec_cmd");
        assert_eq!(at_tools[0]["tools"][0]["defer_loading"], false);
        assert_eq!(at_tools[0]["tools"][1]["type"], "custom");
        assert_eq!(at_tools[0]["tools"][1]["name"], "apply_patch");
        assert_eq!(at_tools[0]["tools"][1]["defer_loading"], true);
        assert_eq!(at_tools[1]["type"], "namespace");
        assert_eq!(at_tools[1]["name"], "mcp__github__");
        assert_eq!(at_tools[2]["type"], "tool_search");
        assert_eq!(at_tools[2]["execution"], "server");
        // B13: A 线 instructions 清洗第三方身份行并下沉为 input[1] developer 消息
        assert_eq!(parsed["input"][1]["role"], "developer");
        assert_eq!(parsed["input"][1]["content"][0]["text"], "Desktop real instruction.");
        // B8: input_image.file_id、encrypted_content、encrypted_function_args: []、custom namespace/name、provenance、executed_tool_calls 全部保留
        assert_eq!(parsed["input"][2]["encrypted_content"], "enc_msg_1");
        assert_eq!(parsed["input"][2]["content"][1]["file_id"], "file_img_999");
        assert_eq!(
            parsed["input"][2]["internal_chat_message_metadata_passthrough"]["content_item_metadata"][0]["provenance"]["from_additional_requirements"],
            true
        );
        assert_eq!(
            parsed["input"][2]["internal_chat_message_metadata_passthrough"]["executed_tool_calls"][0]["name"],
            "exec_cmd"
        );
        assert_eq!(parsed["input"][3]["encrypted_content"], "enc_fc_1");
        assert_eq!(parsed["input"][3]["encrypted_function_args"], json!([]));
        assert_eq!(parsed["input"][4]["encrypted_content"], "enc_ctc_1");
        assert_eq!(parsed["input"][4]["namespace"], "functions");
        assert_eq!(parsed["input"][5]["name"], "apply_patch");
        // B4: Desktop 合法 turn_trigger 保留不被覆写
        let tm: Value = serde_json::from_str(
            parsed["client_metadata"]["x-codex-turn-metadata"]
                .as_str()
                .unwrap(),
        )
        .unwrap();
        assert_eq!(tm["turn_trigger"], "edit_user_message");

        // B1 fail-closed: Lite 顶层非 Guardian function 工具必须被守卫拒绝，而 Guardian deferred namespace 必须放行
        let bad_lite_top_tools = json!({
            "model": "gpt-6.3-astra",
            "stream": true,
            "store": false,
            "input": [],
            "tools": [{"type": "function", "name": "bash", "strict": false, "parameters": {"type": "object"}}]
        });
        assert!(validate_outbound_frame(&bad_lite_top_tools.to_string(), false, true, false).is_err());
        let good_guardian_replay = json!({
            "model": "gpt-6.3-astra",
            "stream": true,
            "store": false,
            "input": [],
            "tools": [{
                "type": "namespace",
                "name": "mcp__github__",
                "description": "",
                "tools": [{"type": "function", "name": "list_prs", "strict": false, "defer_loading": true, "parameters": {"type": "object"}}]
            }]
        });
        assert!(validate_outbound_frame(&good_guardian_replay.to_string(), false, true, false).is_ok());

        // B8 non-Lite web_search 保留 indexed_web_access + filters.allowed_domains
        let non_lite_ws = json!({
            "model": "gpt-5.5",
            "stream": true,
            "tools": [{
                "type": "web_search",
                "external_web_access": true,
                "indexed_web_access": true,
                "filters": {"allowed_domains": ["docs.rs", "openai.com"]}
            }],
            "input": [{"type": "message", "role": "user", "content": [{"type": "input_text", "text": "search"}]}]
        });
        let ws_out = translate_request(
            &non_lite_ws.to_string(),
            &[("originator".into(), "codex-tui".into())],
            "gpt-5.5",
            UUID_TURN_1,
            &win_id,
            &ids,
            &TranslateOptions::default(),
        )
        .unwrap();
        let ws_parsed: Value = serde_json::from_str(&ws_out.body).unwrap();
        assert_eq!(ws_parsed["tools"][0]["indexed_web_access"], true);
        assert_eq!(
            ws_parsed["tools"][0]["filters"]["allowed_domains"],
            json!(["docs.rs", "openai.com"])
        );

        // B6 + B13 fail-closed: HTTP 最终线缆校验必须拒绝 previous_response_id 和 client_metadata.x-codex-turn-state
        let bad_http_ts = json!({
            "model": "gpt-6.3-astra",
            "stream": true,
            "store": false,
            "input": [],
            "client_metadata": {"x-codex-turn-state": "leaked"}
        });
        assert!(validate_outbound_http_frame_with_options(&bad_http_ts.to_string(), true, false, true).is_err());
        let bad_http_prev = json!({
            "model": "gpt-6.3-astra",
            "stream": true,
            "store": false,
            "previous_response_id": "resp_1",
            "input": []
        });
        assert!(validate_outbound_http_frame_with_options(&bad_http_prev.to_string(), true, false, true).is_err());

        // B4 fail-closed: 虚构 turn_trigger="tui" 必须被外发守卫拒绝
        let bad_tui_trigger = json!({
            "model": "gpt-6.3-astra",
            "stream": true,
            "store": false,
            "input": [],
            "client_metadata": {
                "x-codex-turn-metadata": json!({"turn_trigger": "tui"}).to_string()
            }
        });
        assert!(validate_outbound_frame(&bad_tui_trigger.to_string(), false, true, false).is_err());
    }

    #[test]
    fn slice3_b16_b17_a3_metadata_models_and_body_contract_parity() {
        let mut win_id = CodexIdentity::generate("slice3-win");
        win_id.os_type = "Windows".to_owned();
        win_id.os_version = "10.0.26300".to_owned();
        win_id.arch = "x86_64".to_owned();
        win_id.originator = "codex-tui".to_owned();
        let tracker = SessionAccountTracker::new();
        let ids = tracker.resolve("s3-scope", "acct-s3", UUID_A);

        // 1) A3: 合并后的官方 0.178.0 models.json 包含 16 个模型（含 daybreak、5.6-*、codex-auto-review 与实包保留 gpt-reserve）
        for (slug, expect_lite, expect_verb) in [
            ("gpt-6.3-astra", true, "low"),
            ("gpt-daybreak-blue-latest", true, "low"),
            ("gpt-daybreak-red-latest", true, "high"),
            ("gpt-5.6-sol", true, "low"),
            ("gpt-5.5", false, "low"),
            ("codex-auto-review", true, "low"),
            ("gpt-reserve", true, "low"),
        ] {
            assert_eq!(model_uses_responses_lite(slug), expect_lite, "lite mismatch for {slug}");
            assert_eq!(model_default_verbosity(slug), expect_verb, "verbosity mismatch for {slug}");
        }

        // 2) B16 + B17 (Lite + 脏输入):
        // - mcp_attribution 即使是非空合法对象也彻底剥离
        // - 0.178.0 新 client_metadata 键（parent_turn_id/parent_response_id/ws_request_header_traceparent）保留
        // - turn_metadata 精确键序：compaction 严格位于 model / reasoning_effort / workspace_kind 之前
        // - request_kind: "memory"、sandbox: "windows_elevated"、tool_namespaces_info、workspace_kind 保留
        // - HTTP/WS 握手头 rewrite 剥离 tool_namespaces_info，但正文保留
        // - access_programs.cyber 接受 daybreak_blue；compaction_trigger 剥离多余字段；request_country "XX" 归一为 null
        // - Lite 剥离 input_image.detail 并强制 reasoning.context = "all_turns"
        let dirty_turn = json!({
            "reasoning_effort": "high",
            "model": "gpt-6.3-astra",
            "workspace_kind": "project",
            "compaction": {"trigger": "auto", "strategy": "remote", "evil": "drop"},
            "tool_namespaces_info": {
                "functions": {
                    "name": "functions",
                    "functions": {
                        "exec_command": {
                            "name": "exec_command",
                            "direct": true,
                            "code_mode_name": null,
                            "deferred": false,
                            "source": {"kind": "harness"},
                            "evil_fn_key": "drop"
                        }
                    },
                    "evil_ns_key": "drop"
                },
                "malformed_legacy": {"server_count": 1}
            },
            "installation_id": "client-inst",
            "session_id": UUID_A,
            "thread_id": UUID_A,
            "turn_id": UUID_TURN_1,
            "request_kind": "memory",
            "sandbox": "windows_elevated",
            "sandbox_mode": "workspace-write",
            "guardian_recorded_items": true,
            "history_ingest_requested": true,
            "evil_turn_key": "drop"
        });
        let lite_body = json!({
            "model": "gpt-6.3-astra",
            "stream": true,
            "reasoning": {"effort": "high", "context": "auto"},
            "access_programs": {"cyber": "daybreak_blue"},
            "request_country": "XX",
            "input": [
                {
                    "type": "message",
                    "role": "user",
                    "content": [
                        {"type": "input_text", "text": "hello"},
                        {"type": "input_image", "image_url": "data:image/png;base64,AA==", "detail": "original"}
                    ],
                    "internal_chat_message_metadata_passthrough": {
                        "turn_id": UUID_TURN_1,
                        "content_item_metadata": [{"provenance": {"type": "user"}}, {"provenance": {"type": "user"}}]
                    }
                },
                {"type": "compaction_trigger", "id": "ct_extra", "evil_ct": 1}
            ],
            "client_metadata": {
                "x-codex-installation-id": "client-inst",
                "mcp_attribution": "{\"status\":\"active\",\"count\":1}",
                "parent_turn_id": UUID_TURN_1,
                "parent_response_id": "resp_parent_1",
                "ws_request_header_traceparent": "00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01",
                "x-codex-turn-metadata": dirty_turn.to_string(),
                "evil_cm": "drop"
            }
        });
        let out_lite = translate_request(
            &lite_body.to_string(),
            &[("originator".into(), "codex-tui".into())],
            "gpt-6.3-astra",
            UUID_TURN_1,
            &win_id,
            &ids,
            &TranslateOptions::default(),
        )
        .unwrap();
        assert!(validate_outbound_frame(&out_lite.body, false, true, false).is_ok());
        let parsed_lite: Value = serde_json::from_str(&out_lite.body).unwrap();
        assert!(parsed_lite["client_metadata"].get("mcp_attribution").is_none());
        assert!(parsed_lite["client_metadata"].get("evil_cm").is_none());
        assert_eq!(parsed_lite["client_metadata"]["parent_turn_id"], UUID_TURN_1);
        assert_eq!(parsed_lite["client_metadata"]["parent_response_id"], "resp_parent_1");
        assert!(parsed_lite["client_metadata"].get("ws_request_header_traceparent").is_some());
        assert_eq!(parsed_lite["access_programs"]["cyber"], "daybreak_blue");
        assert_eq!(parsed_lite["request_country"], Value::Null);
        assert_eq!(parsed_lite["reasoning"]["context"], "all_turns");
        assert!(parsed_lite["input"][0]["content"][1].get("detail").is_none());
        assert!(parsed_lite["input"][0]["internal_chat_message_metadata_passthrough"]
            .get("content_item_metadata")
            .is_some());
        assert_eq!(parsed_lite["input"][1], json!({"type": "compaction_trigger"}));

        let body_tm_raw = parsed_lite["client_metadata"]["x-codex-turn-metadata"]
            .as_str()
            .unwrap();
        let body_tm: Value = serde_json::from_str(body_tm_raw).unwrap();
        assert_eq!(body_tm["request_kind"], "memory");
        assert_eq!(body_tm["sandbox"], "windows_elevated");
        assert_eq!(body_tm["workspace_kind"], "project");
        assert_eq!(body_tm["guardian_recorded_items"], true);
        assert_eq!(body_tm["history_ingest_requested"], true);
        assert!(body_tm["tool_namespaces_info"].get("functions").is_some());
        assert!(
            body_tm["tool_namespaces_info"].get("malformed_legacy").is_none(),
            "非官方 schema 的 tool_namespaces_info 条目必须被剥离"
        );
        assert!(!body_tm_raw.contains("evil_fn_key") && !body_tm_raw.contains("evil_ns_key"));
        assert!(body_tm.get("evil_turn_key").is_none());
        // TranslatedRequest.headers 本身即应剥离 tool_namespaces_info（不等到 transport rewrite）
        let translated_hdr_tm: Value = serde_json::from_str(
            header_value(&out_lite.headers, "x-codex-turn-metadata").unwrap(),
        )
        .unwrap();
        assert!(translated_hdr_tm.get("tool_namespaces_info").is_none());
        // 精确字节顺序：compaction 严格早于 model / reasoning_effort / workspace_kind
        let p_comp = body_tm_raw.find("\"compaction\":").unwrap();
        let p_model = body_tm_raw.find("\"model\":").unwrap();
        let p_effort = body_tm_raw.find("\"reasoning_effort\":").unwrap();
        let p_ws_kind = body_tm_raw.find("\"workspace_kind\":").unwrap();
        assert!(p_comp < p_model && p_model < p_effort && p_effort < p_ws_kind, "{body_tm_raw}");

        // HTTP 头部中的 x-codex-turn-metadata 必须剥离 tool_namespaces_info（正文保留）
        let rw_http = crate::rewrite::rewrite(
            &out_lite.body,
            &out_lite.headers,
            crate::rewrite::TargetTransport::Http,
            &win_id,
            "acct-s3",
            "tok-s3",
        )
        .unwrap();
        let hdr_tm: Value = serde_json::from_str(
            header_value(&rw_http.headers, "x-codex-turn-metadata").unwrap(),
        )
        .unwrap();
        assert!(
            hdr_tm.get("tool_namespaces_info").is_none(),
            "B16: HTTP 头部 x-codex-turn-metadata 必须剥离 tool_namespaces_info: {hdr_tm}"
        );
        let rw_body_val: Value = serde_json::from_str(&rw_http.body).unwrap();
        let rw_body_tm: Value = serde_json::from_str(
            rw_body_val["client_metadata"]["x-codex-turn-metadata"]
                .as_str()
                .unwrap(),
        )
        .unwrap();
        assert!(rw_body_tm.get("tool_namespaces_info").is_some());

        // 3) B17 (非 Lite gpt-5.5 + 脏输入):
        // - 保留 input_image.detail: "original"（gpt-5.5 supports_image_detail_original = true）
        // - 剥离所有条目（message + function_call）上的 content_item_metadata
        // - 接受数字 u64 effort（按 JSON 整数序列化）与 reasoning.context = "auto"
        // - 拒绝非法 access_programs.cyber = "trusted_access"（剥离）
        // - sandbox: "external" 保留
        let non_lite_turn = json!({
            "installation_id": "client-inst",
            "session_id": UUID_A,
            "thread_id": UUID_A,
            "turn_id": UUID_TURN_1,
            "sandbox": "external",
            "sandbox_mode": "external-sandbox"
        });
        let non_lite_body = json!({
            "model": "gpt-5.5",
            "stream": true,
            "reasoning": {"effort": 2048, "context": "auto"},
            "access_programs": {"cyber": "trusted_access"},
            "request_country": "US",
            "input": [
                {
                    "type": "message",
                    "role": "user",
                    "content": [
                        {"type": "input_text", "text": "inspect"},
                        {"type": "input_image", "image_url": "data:image/png;base64,AA==", "detail": "original"}
                    ],
                    "internal_chat_message_metadata_passthrough": {
                        "turn_id": UUID_TURN_1,
                        "content_item_metadata": [{"provenance": {"type": "user"}}]
                    }
                },
                {
                    "type": "function_call",
                    "call_id": "call_1",
                    "name": "exec_command",
                    "arguments": "{}",
                    "internal_chat_message_metadata_passthrough": {
                        "content_item_metadata": [{"provenance": {"type": "harness"}}]
                    }
                }
            ],
            "client_metadata": {
                "x-codex-installation-id": "client-inst",
                "x-codex-turn-metadata": non_lite_turn.to_string()
            }
        });
        let out_nl = translate_request(
            &non_lite_body.to_string(),
            &[("originator".into(), "codex-tui".into())],
            "gpt-5.5",
            UUID_TURN_1,
            &win_id,
            &ids,
            &TranslateOptions::default(),
        )
        .unwrap();
        assert!(validate_outbound_frame(&out_nl.body, false, false, false).is_ok());
        let parsed_nl: Value = serde_json::from_str(&out_nl.body).unwrap();
        assert_eq!(parsed_nl["reasoning"]["effort"], json!(2048));
        assert_eq!(parsed_nl["reasoning"]["context"], "auto");
        assert!(parsed_nl.get("access_programs").is_none());
        assert_eq!(parsed_nl["request_country"], "US");
        assert_eq!(parsed_nl["input"][0]["content"][1]["detail"], "original");
        assert!(parsed_nl["input"][0]["internal_chat_message_metadata_passthrough"]
            .get("content_item_metadata")
            .is_none());
        assert!(
            parsed_nl["input"][1]
                .get("internal_chat_message_metadata_passthrough")
                .is_none(),
            "非 Lite 清空 content_item_metadata 后若 passthrough 为空，必须整键省略"
        );
        let nl_tm: Value = serde_json::from_str(
            parsed_nl["client_metadata"]["x-codex-turn-metadata"]
                .as_str()
                .unwrap(),
        )
        .unwrap();
        assert_eq!(nl_tm["sandbox"], "external");
    }

    #[test]
    fn round1_slice_b_dirty_inputs_and_01780_alignment() {
        let mut win_cli = CodexIdentity::generate("acct-r1-slice-b");
        win_cli.os_type = "Windows".to_owned();
        win_cli.os_version = "10.0.26100".to_owned();
        win_cli.arch = "x86_64".to_owned();
        win_cli.terminal = "WindowsTerminal".to_owned();
        let tracker = SessionAccountTracker::new();
        let ids = tracker.resolve_with_mode("scope-r1b", "acct-r1b", UUID_A, CodexClientMode::Cli);

        // 1) A 线 gpt-5.4 省略 reasoning.effort 且仅传 summary:"auto" -> turn_metadata 不伪造 reasoning_effort，
        //    非目录模型保留 input_image.detail="original"，Windows sandbox:"none" 在 read-only 下保留；
        //    Desktop 专属 workspace_kind / thread_source / turn_trigger 在 SingleCli 下被清洗。
        let mut huge_remotes = serde_json::Map::new();
        huge_remotes.insert(
            "origin".to_owned(),
            json!("https://github.com/user/short.git"),
        );
        for i in 0..80 {
            huge_remotes.insert(
                format!("mirror_{i:02}"),
                json!(format!("https://git.example.com/org/very-long-mirror-repository-name-{i:02}-padding-0123456789abcdef.git")),
            );
        }
        let desktop_turn = json!({
            "installation_id": "client-inst",
            "session_id": UUID_A,
            "thread_id": UUID_A,
            "turn_id": UUID_TURN_1,
            "thread_source": "desktop_inbox_feature",
            "turn_trigger": "automation",
            "sandbox": "none",
            "sandbox_mode": "read-only",
            "workspace_kind": "desktop_canvas",
            "workspaces": {
                "C:\\Users\\alice\\repo": {
                    "associated_remote_urls": huge_remotes
                }
            }
        });
        let req_54 = json!({
            "model": "gpt-5.4",
            "stream": true,
            "reasoning": {"summary": "auto"},
            "input": [
                {
                    "type": "message",
                    "role": "user",
                    "content": [
                        {"type": "input_text", "text": "inspect image"},
                        {"type": "input_image", "image_url": "data:image/png;base64,AA==", "detail": "original"}
                    ]
                },
                {
                    "type": "reasoning",
                    "id": "rs_1",
                    "summary": [],
                    "status": "completed",
                    "internal_chat_message_metadata_passthrough": {
                        "turn_id": UUID_TURN_1,
                        "content_token_count": 99
                    }
                },
                {"type": "configuration_update", "reasoning": {"effort": "low", "summary": "auto"}},
                {"type": "configuration_update", "reasoning": {"effort": "high"}},
                {
                    "type": "function_call",
                    "call_id": "call_1",
                    "name": "exec_command",
                    "arguments": "{\"cmd\":\"ls\"}",
                    "id": "fc_1",
                    "status": "completed"
                }
            ],
            "text": {
                "format": {
                    "type": "json_schema",
                    "name": "out_schema",
                    "description": "must be stripped",
                    "schema": {"type": "object", "properties": {}},
                    "strict": true
                }
            },
            "client_metadata": {
                "x-codex-turn-metadata": desktop_turn.to_string()
            }
        });
        let out_54 = translate_request(
            &req_54.to_string(),
            &[("originator".into(), "Codex Desktop".into())],
            "gpt-5.4",
            UUID_TURN_1,
            &win_cli,
            &ids,
            &TranslateOptions::default(),
        )
        .unwrap();
        let parsed: Value = serde_json::from_str(&out_54.body).unwrap();
        let tm_raw = parsed["client_metadata"]["x-codex-turn-metadata"]
            .as_str()
            .unwrap();
        assert!(
            tm_raw.len() <= 8096,
            "超长 x-codex-turn-metadata 必须裁剪至 <= 8096 字节，实际={}",
            tm_raw.len()
        );
        let tm: Value = serde_json::from_str(tm_raw).unwrap();
        assert!(tm.get("reasoning_effort").is_none(), "A 线未传 effort 时不得伪造 reasoning_effort: {tm}");
        assert!(tm.get("workspace_kind").is_none(), "CLI 模式下必须剥离 Desktop workspace_kind: {tm}");
        assert_eq!(tm["thread_source"], "user", "CLI 模式下未知 Desktop thread_source 归一为 user");
        assert_eq!(tm["turn_trigger"], "user", "CLI 模式下 Desktop automation 归一为 user");
        assert_eq!(tm["sandbox"], "none", "Windows 目标下 read-only + sandbox:none 合法保留");
        assert_eq!(parsed["input"][0]["content"][1]["detail"], "original", "A 线非 Lite gpt-5.4 保留 detail:original");
        // reasoning 保留 passthrough 且剥离 status 与 content_token_count
        assert!(parsed["input"][1].get("status").is_none());
        assert_eq!(
            parsed["input"][1]["internal_chat_message_metadata_passthrough"]["turn_id"],
            UUID_TURN_1
        );
        assert!(parsed["input"][1]["internal_chat_message_metadata_passthrough"]
            .get("content_token_count")
            .is_none());
        // 连续两条 configuration_update 去重为最新一条（effort=high）
        let cu_items: Vec<&Value> = parsed["input"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|i| i["type"] == "configuration_update")
            .collect();
        assert_eq!(cu_items.len(), 1);
        assert_eq!(cu_items[0]["reasoning"], json!({"effort": "high"}));
        // text.format 剥离 description 且按 type->strict->schema->name 排布
        let fmt_pos_strict = out_54.body.find("\"strict\":true").unwrap();
        let fmt_pos_schema = out_54.body.find("\"schema\":{").unwrap();
        let fmt_pos_name = out_54.body.find("\"name\":\"out_schema\"").unwrap();
        assert!(fmt_pos_strict < fmt_pos_schema && fmt_pos_schema < fmt_pos_name);
        assert!(!out_54.body.contains("must be stripped"));
        // function_call 字段序：status -> id -> name -> arguments -> call_id
        let fc_start = out_54.body.find("\"type\":\"function_call\"").unwrap();
        let fc_slice = &out_54.body[fc_start..];
        let p_st = fc_slice.find("\"status\":").unwrap();
        let p_id = fc_slice.find("\"id\":\"fc_1\"").unwrap();
        let p_nm = fc_slice.find("\"name\":\"exec_command\"").unwrap();
        let p_ar = fc_slice.find("\"arguments\":").unwrap();
        let p_ci = fc_slice.find("\"call_id\":\"call_1\"").unwrap();
        assert!(p_st < p_id && p_id < p_nm && p_nm < p_ar && p_ar < p_ci);

        // 2) A 线 gpt-6.3-astra 未携带 access_programs 时绝不伪造
        let a_no_ap = translate_request(
            &json!({
                "model": "gpt-6.3-astra",
                "stream": true,
                "input": [{"type": "message", "role": "user", "content": [{"type": "input_text", "text": "hi"}]}]
            })
            .to_string(),
            &[("originator".into(), "codex-tui".into())],
            "gpt-6.3-astra",
            UUID_TURN_1,
            &win_cli,
            &ids,
            &TranslateOptions::default(),
        )
        .unwrap();
        let a_no_ap_val: Value = serde_json::from_str(&a_no_ap.body).unwrap();
        assert!(
            a_no_ap_val.get("access_programs").is_none(),
            "A 线真实客户端省略 access_programs 时不得伪造"
        );
    }

    #[test]
    fn round2_slice1_ascii_metadata_guardian_content_provenance_and_lite_detection() {
        let mut win_cli = CodexIdentity::generate("round2-win-cli");
        win_cli.os_type = "Windows".to_owned();
        win_cli.os_version = "10.0.26100".to_owned();
        win_cli.arch = "x86_64".to_owned();
        win_cli.terminal = "WindowsTerminal".to_owned();
        win_cli.home_dir = r"C:\Users\dev".to_owned();
        win_cli.originator = "codex-tui".to_owned();
        let tracker = SessionAccountTracker::new();
        let ids = tracker.resolve_with_mode("scope-r2s1", "acct-r2s1", UUID_A, CodexClientMode::Cli);

        // 1) 非 ASCII 工作区 + >8096B 裁剪：头值与 client_metadata 必须 100% 纯 ASCII，且 TurnMetadataWorkspace 字段序保真
        let mut big_remotes = serde_json::Map::new();
        big_remotes.insert(
            "origin".to_owned(),
            Value::String("https://github.com/org/中文项目".to_owned()),
        );
        for i in 0..80 {
            big_remotes.insert(
                format!("远程_{i:02}"),
                Value::String(format!("https://git.example.com/group/超长仓库名称_{i:02}_{}", "x".repeat(80))),
            );
        }
        let big_turn = json!({
            "session_id": UUID_A,
            "turn_id": UUID_TURN_1,
            "workspaces": {
                "C:\\Users\\alice\\中文工作区": {
                    "has_changes": true,
                    "latest_git_commit_hash": "0123456789abcdef0123456789abcdef01234567",
                    "associated_remote_urls": big_remotes,
                }
            },
            "sandbox": "windows_mxc",
            "sandbox_mode": "workspace-write"
        })
        .to_string();
        let out_ascii = translate_request(
            &json!({
                "model": "gpt-5.4",
                "stream": true,
                "input": [
                    {"type": "additional_tools", "id": "at_1", "role": "developer", "tools": []},
                    {"type": "message", "role": "user", "content": [{"type": "input_text", "text": "hi"}]}
                ],
                "client_metadata": {
                    "x-codex-turn-metadata": big_turn
                }
            })
            .to_string(),
            &[("originator".into(), "codex-tui".into())],
            "gpt-5.4",
            UUID_TURN_1,
            &win_cli,
            &ids,
            &TranslateOptions::default(),
        )
        .unwrap();
        let hdr_turn = out_ascii
            .headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case("x-codex-turn-metadata"))
            .map(|(_, v)| v.as_str())
            .unwrap();
        assert!(hdr_turn.is_ascii(), "x-codex-turn-metadata 头必须纯 ASCII: {hdr_turn}");
        assert!(hdr_turn.len() <= 8096, "裁剪后必须 <= 8096B: {}", hdr_turn.len());
        // 字段序：associated_remote_urls -> latest_git_commit_hash -> has_changes
        let p_rem = hdr_turn.find("associated_remote_urls").unwrap();
        let p_sha = hdr_turn.find("latest_git_commit_hash").unwrap();
        let p_chg = hdr_turn.find("has_changes").unwrap();
        assert!(p_rem < p_sha && p_sha < p_chg, "workspace 字段序必须对齐官方: {hdr_turn}");
        // CLI 锁模式下将 Desktop 专属 windows_mxc 归位为 windows_sandbox；Desktop 模式下保留 windows_mxc
        let hdr_turn_val: Value = serde_json::from_str(hdr_turn).unwrap();
        assert_eq!(hdr_turn_val["sandbox"], "windows_sandbox");
        // 非 Lite 模型 gpt-5.4 即使带 additional_tools 也不得误打上 Lite 头
        assert!(
            !out_ascii
                .headers
                .iter()
                .any(|(k, _)| k.eq_ignore_ascii_case("x-openai-internal-codex-responses-lite")),
            "已知非 Lite 模型 gpt-5.4 带 additional_tools 不得误判为 Lite"
        );

        // 2) Guardian Reviewer 保留 guardian:<uuid> 且省略 guardian_credits_requested / x-codex-routing-hint / service_tier
        let guardian_out = translate_request(
            &json!({
                "model": "gpt-5.4",
                "stream": true,
                "service_tier": "priority",
                "prompt_cache_key": format!("guardian:{UUID_A}"),
                "input": [{"type": "message", "role": "user", "content": [{"type": "input_text", "text": "review"}]}]
            })
            .to_string(),
            &[
                ("originator".into(), "codex-tui".into()),
                ("x-openai-subagent".into(), "guardian_reviewer".into()),
            ],
            "gpt-5.4",
            UUID_TURN_1,
            &win_cli,
            &ids,
            &TranslateOptions {
                allow_fast_tier: true,
                ..TranslateOptions::default()
            },
        )
        .unwrap();
        let guardian_val: Value = serde_json::from_str(&guardian_out.body).unwrap();
        assert_eq!(guardian_val["prompt_cache_key"], format!("guardian:{UUID_A}"));
        assert!(guardian_val.get("service_tier").is_none());
        assert!(guardian_val["client_metadata"].get("guardian_credits_requested").is_none());
        assert!(
            !guardian_out
                .headers
                .iter()
                .any(|(k, _)| k.eq_ignore_ascii_case("x-codex-routing-hint"))
        );

        // 3) B 线：reasoning.summary 存在时自动补齐 stream_options；default_reasoning_effort="persistent" 提升下限且 wire="disabled"/metadata="persistent"；Lite additional_tools.id 随工具内容变化
        let b_opts = TranslateOptions {
            default_reasoning_effort: "persistent".to_owned(),
            ..TranslateOptions::default()
        };
        let b1 = translate_request(
            &json!({
                "model": "gpt-6.3-astra",
                "stream": true,
                "reasoning": {"effort": "low", "summary": "auto"},
                "tools": [{"type": "function", "name": "alpha", "description": "a", "parameters": {"type": "object"}}],
                "input": [{"type": "message", "role": "user", "content": [{"type": "input_text", "text": "hi"}]}]
            })
            .to_string(),
            &[],
            "gpt-6.3-astra",
            UUID_TURN_1,
            &win_cli,
            &ids,
            &b_opts,
        )
        .unwrap();
        let b2 = translate_request(
            &json!({
                "model": "gpt-6.3-astra",
                "stream": true,
                "reasoning": {"effort": "low", "summary": "auto"},
                "tools": [{"type": "function", "name": "beta", "description": "b", "parameters": {"type": "object"}}],
                "input": [{"type": "message", "role": "user", "content": [{"type": "input_text", "text": "hi"}]}]
            })
            .to_string(),
            &[],
            "gpt-6.3-astra",
            UUID_TURN_1,
            &win_cli,
            &ids,
            &b_opts,
        )
        .unwrap();
        let b1_val: Value = serde_json::from_str(&b1.body).unwrap();
        let b2_val: Value = serde_json::from_str(&b2.body).unwrap();
        assert_eq!(
            b1_val["stream_options"],
            json!({"reasoning_summary_delivery": "sequential_cutoff"})
        );
        assert_eq!(b1_val["reasoning"]["effort"], "disabled");
        let b1_meta: Value = serde_json::from_str(
            b1_val["client_metadata"]["x-codex-turn-metadata"]
                .as_str()
                .unwrap(),
        )
        .unwrap();
        assert_eq!(b1_meta["reasoning_effort"], "persistent");
        assert_ne!(
            b1_val["input"][0]["id"], b2_val["input"][0]["id"],
            "Lite additional_tools.id 必须随工具内容哈希变化"
        );

        // 4) content_item_metadata 缺 provenance 不错位 + 非法 type 归位 unknown；Desktop 带空格 UA 识别
        assert_eq!(
            detect_client_flavor(
                "{}",
                &[(
                    "user-agent".into(),
                    "Codex Desktop/0.179.0-alpha.5.1 (Windows 10.0.26100; x86_64) unknown (Codex Desktop; 26.1215.2850.0)".into()
                )]
            ),
            ClientFlavor::CodexDesktop
        );
        let cm_out = translate_request(
            &json!({
                "model": "gpt-6.3-astra",
                "stream": true,
                "input": [{
                    "type": "message",
                    "role": "user",
                    "content": [
                        {"type": "input_text", "text": "one"},
                        {"type": "input_text", "text": "two"}
                    ],
                    "internal_chat_message_metadata_passthrough": {
                        "content_item_metadata": [
                            {"invalid": true},
                            {"provenance": {"type": "bogus_enum"}}
                        ]
                    }
                }]
            })
            .to_string(),
            &[("originator".into(), "codex-tui".into())],
            "gpt-6.3-astra",
            UUID_TURN_1,
            &win_cli,
            &ids,
            &TranslateOptions::default(),
        )
        .unwrap();
        let cm_val: Value = serde_json::from_str(&cm_out.body).unwrap();
        let metas = cm_val["input"][0]["internal_chat_message_metadata_passthrough"]
            ["content_item_metadata"]
            .as_array()
            .unwrap();
        assert_eq!(metas.len(), 2, "缺失 provenance 不得 continue 造成下标错位");
        assert_eq!(metas[0]["provenance"]["type"], "unknown");
        assert_eq!(metas[1]["provenance"]["type"], "unknown");
    }

    #[test]
    fn round3_slice1_guardian_ws_guard_ultra_provenance_web_search_and_memgen() {
        let cli_id = CodexIdentity::generate("r3-slice1-cli");
        let tracker = SessionAccountTracker::new();
        let ids = tracker.resolve("r3-s1", "acct-r3", UUID_A);

        // 1) P0-1 & P0-2: 官方 0.178.0 Guardian Reviewer（x-codex-guardian: reviewer + x-openai-subagent: guardian + 普通 UUID cache key）
        let guardian_body = json!({
            "model": "gpt-5.4",
            "stream": true,
            "service_tier": "priority",
            "prompt_cache_key": UUID_A,
            "input": [
                {"type": "message", "role": "developer", "content": [{"type": "input_text", "text": "policy"}]},
                {"type": "message", "role": "user", "content": [{"type": "input_text", "text": "review tool call"}]}
            ],
            "client_metadata": {
                "x-openai-subagent": "guardian",
                "parent_response_id": "resp_parent_123"
            }
        });
        let guardian_headers = vec![
            ("originator".to_owned(), "codex-tui".to_owned()),
            ("x-codex-guardian".to_owned(), "reviewer".to_owned()),
            ("x-openai-subagent".to_owned(), "guardian".to_owned()),
        ];
        let g_out = translate_request(
            &guardian_body.to_string(),
            &guardian_headers,
            "gpt-5.4",
            UUID_TURN_1,
            &cli_id,
            &ids,
            &TranslateOptions {
                allow_fast_tier: true,
                ..TranslateOptions::default()
            },
        )
        .expect("Guardian Reviewer translate_request 必须放行");
        let g_val: Value = serde_json::from_str(&g_out.body).unwrap();
        assert!(g_val.get("service_tier").is_none(), "Guardian Reviewer 必须剥离 service_tier");
        assert!(
            g_val["client_metadata"]
                .get("guardian_credits_requested")
                .is_none(),
            "Guardian Reviewer 不得注入 guardian_credits_requested"
        );
        assert!(
            g_out
                .headers
                .iter()
                .any(|(k, v)| k == "x-codex-guardian" && v == "reviewer"),
            "必须保留 x-codex-guardian: reviewer"
        );
        assert!(
            !g_out
                .headers
                .iter()
                .any(|(k, _)| k.eq_ignore_ascii_case("x-codex-routing-hint")),
            "Guardian Reviewer 不得发送 x-codex-routing-hint"
        );
        // 完整走 preflight（build_prewarm + build_ws_request + guard_outbound_frame）绝不自锁！
        let session_req = crate::transport::session::SessionRequest {
            account_id: "ws-r3".to_owned(),
            thread_id: g_out.thread_id.clone(),
            turn_id: g_out.turn_id.clone(),
            identity: cli_id.clone(),
            access_token: "tok".to_owned(),
            client_headers: g_out.headers.clone(),
            body: g_out.body.clone(),
            wrapped_lite_function_names: Vec::new(),
            rendered_payload: None,
        };
        crate::transport::session::preflight_validate_session_request_with_options(
            &session_req,
            false,
            true,
        )
        .expect("P0-1: Guardian Reviewer WS prewarm 与 formal 帧必须通过 preflight 出站守卫");

        // rewrite_with_options 在 WS 握手与 HTTP 下同样不得重新注入 x-codex-routing-hint 且保留 x-codex-guardian
        for transport in [
            crate::rewrite::TargetTransport::WsHandshake,
            crate::rewrite::TargetTransport::Http,
        ] {
            let rw = crate::rewrite::rewrite_with_options(
                &g_out.body,
                &g_out.headers,
                transport,
                &cli_id,
                "ws-r3",
                "tok",
                &crate::rewrite::RewriteOptions::default(),
            )
            .unwrap();
            assert!(
                !rw.headers
                    .iter()
                    .any(|(k, _)| k.eq_ignore_ascii_case("x-codex-routing-hint")),
                "P0-2: rewrite({transport:?}) 绝不得对 Guardian Reviewer 重新注入 x-codex-routing-hint"
            );
            assert!(
                rw.headers
                    .iter()
                    .any(|(k, v)| k == "x-codex-guardian" && v == "reviewer"),
                "P0-2: rewrite({transport:?}) 必须保留 x-codex-guardian: reviewer"
            );
        }

        // 篡改 Guardian WS 帧加入 guardian_credits_requested 必须被出站守卫拦截
        let mut tampered_ws = g_val.clone();
        tampered_ws["type"] = json!("response.create");
        tampered_ws["client_metadata"]["guardian_credits_requested"] = json!("true");
        let err = validate_outbound_frame_with_options_and_guardian(
            &tampered_ws.to_string(),
            false,
            false,
            false,
            true,
            true,
        )
        .unwrap_err();
        assert!(err.contains("guardian_credits_requested"), "{err}");

        // 2) P1-4: ultra 解析（顶层 reasoning 与 configuration_update）+ 守卫拒收未解析的 ultra
        let ultra_body = json!({
            "model": "gpt-6.3-astra",
            "stream": true,
            "reasoning": {"effort": "ultra"},
            "input": [
                {"type": "message", "role": "user", "content": [{"type": "input_text", "text": "hi"}]},
                {"type": "configuration_update", "reasoning": {"effort": "ultra"}}
            ]
        });
        let u_out = translate_request(
            &ultra_body.to_string(),
            &[("originator".to_owned(), "codex-tui".to_owned())],
            "gpt-6.3-astra",
            UUID_TURN_1,
            &cli_id,
            &ids,
            &TranslateOptions::default(),
        )
        .unwrap();
        let u_val: Value = serde_json::from_str(&u_out.body).unwrap();
        assert_eq!(u_val["reasoning"]["effort"], "xhigh");
        let cu = u_val["input"]
            .as_array()
            .unwrap()
            .iter()
            .find(|i| i["type"] == "configuration_update")
            .unwrap();
        assert_eq!(cu["reasoning"]["effort"], "xhigh");
        assert!(
            validate_outbound_frame(
                &json!({
                    "model": "gpt-6.3-astra",
                    "stream": true,
                    "store": false,
                    "reasoning": {"effort": "ultra"},
                    "input": []
                })
                .to_string(),
                false,
                true,
                false
            )
            .is_err(),
            "线协议出站守卫必须拒绝未解析的 ultra"
        );

        // 3) P2-2: content_item_metadata.provenance 按变体隔离专属字段
        let prov_body = json!({
            "model": "gpt-6.3-astra",
            "stream": true,
            "input": [{
                "type": "message",
                "role": "user",
                "content": [
                    {"type": "input_text", "text": "a"},
                    {"type": "input_text", "text": "b"},
                    {"type": "input_text", "text": "c"},
                    {"type": "input_text", "text": "d"}
                ],
                "internal_chat_message_metadata_passthrough": {
                    "content_item_metadata": [
                        {"provenance": {"type": "bogus", "hook": true, "namespace": "ns", "from_additional_requirements": true}},
                        {"provenance": {"type": "developer_instructions", "hook": true, "namespace": "ns"}},
                        {"provenance": {"type": "harness", "hook": true, "namespace": "ns"}},
                        {"provenance": {"type": "tool", "hook": true, "namespace": "mcp_ns"}}
                    ]
                }
            }]
        });
        let p_out = translate_request(
            &prov_body.to_string(),
            &[("originator".to_owned(), "codex-tui".to_owned())],
            "gpt-6.3-astra",
            UUID_TURN_1,
            &cli_id,
            &ids,
            &TranslateOptions::default(),
        )
        .unwrap();
        let p_val: Value = serde_json::from_str(&p_out.body).unwrap();
        let p_metas = p_val["input"][0]["internal_chat_message_metadata_passthrough"]
            ["content_item_metadata"]
            .as_array()
            .unwrap();
        assert_eq!(p_metas[0]["provenance"], json!({"type": "unknown"}));
        assert_eq!(
            p_metas[1]["provenance"],
            json!({"type": "developer_instructions", "from_additional_requirements": false})
        );
        assert_eq!(
            p_metas[2]["provenance"],
            json!({"type": "harness", "hook": true})
        );
        assert_eq!(
            p_metas[3]["provenance"],
            json!({"type": "tool", "namespace": "mcp_ns"})
        );

        // 4) P2-3: validate_web_search_action 同步收口拒绝 sources 与旧别名 find
        assert!(validate_web_search_action(
            &json!({"type": "search", "query": "q", "sources": [{"type": "url", "url": "https://a"}]}),
            "action"
        )
        .is_err());
        assert!(validate_web_search_action(
            &json!({"type": "find", "url": "https://a", "pattern": "x"}),
            "action"
        )
        .is_err());
        assert!(validate_web_search_action(
            &json!({"type": "find_in_page", "url": "https://a", "pattern": "x"}),
            "action"
        )
        .is_ok());

        // 5) P2-7: MemoryConsolidation 内部会话（memory_consolidation:<uuid> + x-openai-memgen-request: true）
        let mem_key = format!("memory_consolidation:{UUID_A}");
        let mem_body = json!({
            "model": "gpt-5.4",
            "stream": true,
            "prompt_cache_key": mem_key,
            "input": [{"type": "message", "role": "user", "content": [{"type": "input_text", "text": "consolidate"}]}]
        });
        let m_out = translate_request(
            &mem_body.to_string(),
            &[
                ("originator".to_owned(), "codex-tui".to_owned()),
                ("x-openai-memgen-request".to_owned(), "true".to_owned()),
            ],
            "gpt-5.4",
            UUID_TURN_1,
            &cli_id,
            &ids,
            &TranslateOptions::default(),
        )
        .unwrap();
        let m_val: Value = serde_json::from_str(&m_out.body).unwrap();
        assert_eq!(m_val["prompt_cache_key"], mem_key);
        assert!(
            m_out
                .headers
                .iter()
                .any(|(k, v)| k == "x-openai-memgen-request" && v == "true")
        );
    }

    #[test]
    fn round4_slice1_b_line_guardian_classifier_provenance_and_service_tier_guard() {
        let cli_id = CodexIdentity::generate("r4-s1-cli");
        let tracker = SessionAccountTracker::new();
        let ids = tracker.resolve("r4-s1", "acct-r4", UUID_A);

        // 1) P1-1: B 线（GenericResponses，无 Codex originator/UA）携带 4 类 Guardian 信号绝不自锁
        let b_line_cases: Vec<(&str, Value, Vec<(String, String)>)> = vec![
            (
                "header x-codex-guardian: reviewer",
                json!({
                    "model": "gpt-5.4",
                    "stream": true,
                    "service_tier": "priority",
                    "input": [{"type": "message", "role": "user", "content": [{"type": "input_text", "text": "review"}]}]
                }),
                vec![("x-codex-guardian".to_owned(), "reviewer".to_owned())],
            ),
            (
                "header x-openai-subagent: guardian",
                json!({
                    "model": "gpt-5.4",
                    "stream": true,
                    "service_tier": "priority",
                    "input": [{"type": "message", "role": "user", "content": [{"type": "input_text", "text": "review"}]}]
                }),
                vec![("x-openai-subagent".to_owned(), "guardian".to_owned())],
            ),
            (
                "prompt_cache_key guardian:<uuid>",
                json!({
                    "model": "gpt-5.4",
                    "stream": true,
                    "service_tier": "priority",
                    "prompt_cache_key": format!("guardian:{UUID_A}"),
                    "input": [{"type": "message", "role": "user", "content": [{"type": "input_text", "text": "review"}]}]
                }),
                vec![],
            ),
            (
                "client_metadata.parent_response_id",
                json!({
                    "model": "gpt-5.4",
                    "stream": true,
                    "service_tier": "priority",
                    "client_metadata": {"parent_response_id": "resp_parent_b1"},
                    "input": [{"type": "message", "role": "user", "content": [{"type": "input_text", "text": "review"}]}]
                }),
                vec![],
            ),
            (
                "header-only x-codex-guardian: classifier",
                json!({
                    "model": "gpt-5.6-luna",
                    "stream": true,
                    "service_tier": "priority",
                    "input": [{"type": "message", "role": "user", "content": [{"type": "input_text", "text": "score"}]}]
                }),
                vec![("x-codex-guardian".to_owned(), "classifier".to_owned())],
            ),
        ];

        for (label, body, hdrs) in b_line_cases {
            let out = translate_request(
                &body.to_string(),
                &hdrs,
                body["model"].as_str().unwrap(),
                UUID_TURN_1,
                &cli_id,
                &ids,
                &TranslateOptions {
                    allow_fast_tier: true,
                    ..TranslateOptions::default()
                },
            )
            .unwrap_or_else(|e| panic!("P1-1 ({label}) 不得自锁: {e}"));
            assert_eq!(out.flavor, ClientFlavor::GenericResponses, "{label}");
            let v: Value = serde_json::from_str(&out.body).unwrap();
            assert!(v.get("service_tier").is_none(), "{label}: 必须剥离 service_tier");
            assert!(
                v["client_metadata"].get("guardian_credits_requested").is_none(),
                "{label}: 不得注入 guardian_credits_requested"
            );
            assert!(
                !out.headers
                    .iter()
                    .any(|(k, _)| k.eq_ignore_ascii_case("x-codex-routing-hint")),
                "{label}: 不得注入 x-codex-routing-hint"
            );
            let sr = crate::transport::session::SessionRequest {
                account_id: "acct-r4".to_owned(),
                thread_id: out.thread_id.clone(),
                turn_id: out.turn_id.clone(),
                identity: cli_id.clone(),
                access_token: "tok".to_owned(),
                client_headers: out.headers.clone(),
                body: out.body.clone(),
                wrapped_lite_function_names: Vec::new(),
                rendered_payload: None,
            };
            crate::transport::session::preflight_validate_session_request_with_options(
                &sr,
                false,
                true,
            )
            .unwrap_or_else(|e| panic!("P1-1 ({label}) preflight 必须放行: {e}"));
        }

        // 2) P1-2: 官方 0.178.0 Guardian v2 Classifier 完整报文保真
        let src_thread = "019a0000-0000-7000-8000-00000000c100";
        let classifier_key = format!("guardian-v2:{src_thread}");
        let classifier_turn = json!({
            "session_id": UUID_A,
            "thread_id": UUID_A,
            "guardian_classifier_source_thread_id": src_thread,
            "turn_id": UUID_TURN_1,
            "parent_turn_id": UUID_TURN_1,
            "thread_source": "guardian_classifier",
            "turn_trigger": "guardian_classifier"
        });
        let classifier_body = json!({
            "model": "gpt-5.6-luna",
            "stream": true,
            "store": false,
            "service_tier": "priority",
            "parallel_tool_calls": false,
            "reasoning": {"effort": "low", "context": "all_turns"},
            "prompt_cache_key": classifier_key,
            "input": [{"type": "message", "role": "user", "content": [{"type": "input_text", "text": "classify"}]}],
            "client_metadata": {
                "session_id": UUID_A,
                "thread_id": UUID_A,
                "turn_id": UUID_TURN_1,
                "parent_turn_id": UUID_TURN_1,
                "x-openai-subagent": "guardian",
                "x-codex-window-id": format!("{UUID_A}:0"),
                "ws_request_header_x_openai_internal_codex_responses_lite": "true",
                "x-codex-turn-metadata": classifier_turn.to_string(),
                "parent_response_id": "resp_parent_cls_1"
            }
        });
        let classifier_headers = vec![
            ("originator".to_owned(), "codex-tui".to_owned()),
            ("x-codex-guardian".to_owned(), "classifier".to_owned()),
            ("x-openai-subagent".to_owned(), "guardian".to_owned()),
            (
                "x-openai-internal-codex-responses-lite".to_owned(),
                "true".to_owned(),
            ),
        ];
        let c_out = translate_request(
            &classifier_body.to_string(),
            &classifier_headers,
            "gpt-5.6-luna",
            UUID_TURN_1,
            &cli_id,
            &ids,
            &TranslateOptions {
                allow_fast_tier: true,
                ..TranslateOptions::default()
            },
        )
        .expect("P1-2: Guardian v2 Classifier 必须完整放行");
        let c_val: Value = serde_json::from_str(&c_out.body).unwrap();
        assert_eq!(
            c_val["prompt_cache_key"], classifier_key,
            "P1-2: 不得将 guardian-v2:<uuid> 改写为 guardian:<uuid>"
        );
        assert!(c_val.get("service_tier").is_none());
        assert!(c_val["client_metadata"].get("guardian_credits_requested").is_none());
        assert_eq!(
            c_val["client_metadata"]["ws_request_header_x_openai_internal_codex_responses_lite"],
            "true"
        );
        let c_tm: Value = serde_json::from_str(
            c_val["client_metadata"]["x-codex-turn-metadata"]
                .as_str()
                .unwrap(),
        )
        .unwrap();
        assert_eq!(c_tm["guardian_classifier_source_thread_id"], src_thread);
        assert_eq!(c_tm["thread_source"], "guardian_classifier");
        assert_eq!(c_tm["turn_trigger"], "guardian_classifier");
        assert!(c_out
            .headers
            .iter()
            .any(|(k, v)| k == "x-codex-guardian" && v == "classifier"));
        assert!(!c_out
            .headers
            .iter()
            .any(|(k, _)| k.eq_ignore_ascii_case("x-codex-routing-hint")));
        let c_ws = crate::rewrite::rewrite_with_options(
            &c_out.body,
            &c_out.headers,
            crate::rewrite::TargetTransport::WsHandshake,
            &cli_id,
            "acct-r4",
            "tok",
            &crate::rewrite::RewriteOptions::default(),
        )
        .unwrap();
        assert!(c_ws
            .headers
            .iter()
            .any(|(k, v)| k == "x-codex-guardian" && v == "classifier"));
        assert!(c_ws
            .headers
            .iter()
            .any(|(k, v)| k == "x-openai-internal-codex-responses-lite" && v == "true"));
        assert!(!c_ws
            .headers
            .iter()
            .any(|(k, _)| k.eq_ignore_ascii_case("x-codex-routing-hint")));

        // 3) P2-3: Guardian 出站帧若夹带 service_tier，必须被 validate_outbound_frame 拒绝
        let mut tampered_tier = c_val.clone();
        tampered_tier["service_tier"] = json!("priority");
        let tier_err = validate_outbound_frame_with_options_and_guardian(
            &tampered_tier.to_string(),
            false,
            true,
            false,
            true,
            true,
        )
        .unwrap_err();
        assert!(tier_err.contains("service_tier"), "{tier_err}");

        // 4) P2-2: provenance.type 必填、按变体严格隔离键、bare harness 补齐 hook: false
        let bare_harness_body = json!({
            "model": "gpt-6.3-astra",
            "stream": true,
            "input": [{
                "type": "message",
                "role": "user",
                "content": [{"type": "input_text", "text": "x"}],
                "internal_chat_message_metadata_passthrough": {
                    "content_item_metadata": [{"provenance": {"type": "harness"}}]
                }
            }]
        });
        let bh_out = translate_request(
            &bare_harness_body.to_string(),
            &[("originator".to_owned(), "codex-tui".to_owned())],
            "gpt-6.3-astra",
            UUID_TURN_1,
            &cli_id,
            &ids,
            &TranslateOptions::default(),
        )
        .unwrap();
        let bh_val: Value = serde_json::from_str(&bh_out.body).unwrap();
        assert_eq!(
            bh_val["input"][0]["internal_chat_message_metadata_passthrough"]["content_item_metadata"]
                [0]["provenance"],
            json!({"type": "harness", "hook": false})
        );
        for bad_prov in [
            json!({}),
            json!({"type": "user", "hook": true}),
            json!({"type": "harness"}),
            json!({"type": "harness", "hook": false, "namespace": "x"}),
            json!({"type": "developer_instructions"}),
            json!({"type": "tool", "hook": false}),
        ] {
            let bad_frame = json!({
                "model": "gpt-6.3-astra",
                "stream": true,
                "store": false,
                "input": [{
                    "type": "message",
                    "role": "user",
                    "content": [{"type": "input_text", "text": "x"}],
                    "internal_chat_message_metadata_passthrough": {
                        "content_item_metadata": [{"provenance": bad_prov}]
                    }
                }]
            })
            .to_string();
            assert!(
                validate_outbound_frame(&bad_frame, false, true, false).is_err(),
                "P2-2: 非法 provenance {bad_prov} 必须被拒"
            );
        }
    }

    #[test]
    fn round5_guardian_header_follows_authoritative_kind_and_ensures_subagent() {
        let cli_id = CodexIdentity::generate("r5-guardian-a");
        let tracker = SessionAccountTracker::new();
        let ids = tracker.resolve(
            "scope-r5-g",
            "019a0000-0000-7000-8000-000000009001",
            "acct-r5",
        );

        // 1) A 线冲突头（x-codex-guardian: reviewer）+ guardian-v2 Classifier body -> 强制产出 classifier + subagent=guardian
        let conflict_body = json!({
            "model": "gpt-5.6-luna",
            "stream": true,
            "prompt_cache_key": "guardian-v2:019a0000-0000-7000-8000-000000009001",
            "input": [{"type": "message", "role": "user", "content": [{"type": "input_text", "text": "score"}]}],
            "client_metadata": {
                "x-codex-turn-metadata": json!({
                    "guardian_classifier_source_thread_id": "019a0000-0000-7000-8000-000000009000",
                    "thread_source": "guardian_classifier",
                    "turn_trigger": "guardian_classifier"
                }).to_string()
            }
        });
        let a_out = translate_request(
            &conflict_body.to_string(),
            &[
                ("originator".to_owned(), "codex-tui".to_owned()),
                ("x-codex-guardian".to_owned(), "reviewer".to_owned()),
            ],
            "gpt-5.6-luna",
            UUID_TURN_1,
            &cli_id,
            &ids,
            &TranslateOptions::default(),
        )
        .unwrap();
        assert!(
            a_out.headers.iter().any(|(k, v)| k == "x-codex-guardian" && v == "classifier"),
            "冲突入站 reviewer 头必须被 Classifier 权威覆盖: {:?}",
            a_out.headers
        );
        assert!(
            !a_out.headers.iter().any(|(k, v)| k == "x-codex-guardian" && v == "reviewer"),
            "不得同时输出 reviewer"
        );
        assert!(
            a_out.headers.iter().any(|(k, v)| k == "x-openai-subagent" && v == "guardian"),
            "Classifier 缺 subagent 时必须补齐 guardian"
        );
        let a_val: Value = serde_json::from_str(&a_out.body).unwrap();
        assert_eq!(a_val["client_metadata"]["x-openai-subagent"], "guardian");

        // 2) A 线 Classifier 缺失入站 x-codex-guardian 头 -> 仍必须输出 x-codex-guardian: classifier
        let a_no_hdr = translate_request(
            &conflict_body.to_string(),
            &[("originator".to_owned(), "codex-tui".to_owned())],
            "gpt-5.6-luna",
            UUID_TURN_1,
            &cli_id,
            &ids,
            &TranslateOptions::default(),
        )
        .unwrap();
        assert!(
            a_no_hdr.headers.iter().any(|(k, v)| k == "x-codex-guardian" && v == "classifier"),
            "A 线缺失入站头时也必须按 guardian_kind 输出 classifier"
        );

        // 3) B 线冲突头（x-codex-guardian: reviewer）+ guardian-v2 Classifier -> 同样强制产出 classifier + subagent=guardian
        let b_out = translate_request(
            &conflict_body.to_string(),
            &[("x-codex-guardian".to_owned(), "reviewer".to_owned())],
            "gpt-5.6-luna",
            UUID_TURN_1,
            &cli_id,
            &ids,
            &TranslateOptions::default(),
        )
        .unwrap();
        assert!(
            b_out.headers.iter().any(|(k, v)| k == "x-codex-guardian" && v == "classifier"),
            "B 线冲突 reviewer 头必须被 Classifier 覆盖: {:?}",
            b_out.headers
        );
        assert!(
            b_out.headers.iter().any(|(k, v)| k == "x-openai-subagent" && v == "guardian"),
            "B 线 Classifier 缺 subagent 时必须补齐 guardian"
        );
        let b_val: Value = serde_json::from_str(&b_out.body).unwrap();
        assert_eq!(b_val["client_metadata"]["x-openai-subagent"], "guardian");
    }
}
