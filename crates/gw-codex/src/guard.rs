//! Codex (`gw-codex`) 运行时 fail-closed 协议守卫。
//!
//! 结合 `agy-wire` 的三层作用域隔离（account / model / lane）与 `gw-google-plan` 的多号+多独立请求
//! 滑动窗口防误锁设计：
//! - **零额外上游探测流量**：直接审视每次真实 `wham/accounts/check`、`codex/models`、OAuth 刷新、
//!   WS/HTTP 推理响应头、错误码与终态 `response.completed` 用量结构；
//! - **三层 fail-closed 作用域**：
//!   1. `scope=account`：`wham/accounts/check` 返回 `is_deactivated=true` 或非空 `account_routing_override`
//!      时仅隔离该单个账号（`RequestDelivery::NotSubmitted`），允许 worker 切换其他健康账号；
//!   2. `scope=model`：`codex/models` 发现某模型 `minimal_client_version > client_version` 或
//!      `use_responses_lite` / `available_access_programs` / `tool_mode`
//!      相对 vendored 基线发生破坏性漂移时，立即隔离该账号下的该模型（单号灰度也立刻生效），并在
//!      `>= 2` 个不同账号同时观测（或 `CODEX_STRICT_CONTROL_PLANE=1`）时升级为全池模型级封锁；
//!   3. `scope=codex`（lane-wide）：所有可见 vendored 模型集体超过 `minimal_client_version`（多号确认
//!      或严格模式）、逃逸到推理/控制面层的 HTTP `405`/`410`/`426`/显式路由移除 `404`/结构化 `400`/`403`
//!      客户端版本拒绝（10 分钟滑窗内 `>= 2` 不同账号且 `>= 2` 不同逻辑请求交叉确认）、OAuth 强契约
//!      违例（`www-authenticate: DPoP`、`token_type != Bearer`、`invalid_client`/`unsupported_grant_type`）、
//!      或已产出正文但 `response.completed` `usage` 畸形/空 `{}` 时原子锁存全通道 fail-closed；
//! - **严格脱敏**：所有 `GuardBlocked` 错误仅返回 `guard_blocked: scope=... code=... field=... seq=...`，
//!   绝不回显原始上游报文、token、Cookie、邮箱或代理凭据。

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::time::{SystemTime, UNIX_EPOCH};

use gw_core::error::{RequestDelivery, UpstreamError, UpstreamErrorKind};
use parking_lot::Mutex;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use crate::translator::{vendored_model_baseline, ALLOWED_CYBER_ACCESS_PROGRAMS};

pub const GUARD_SCOPE: &str = "codex";
pub const ACCOUNT_GUARD_SCOPE: &str = "account";
pub const MODEL_GUARD_SCOPE: &str = "model";

/// 多号漂移确认滑动窗口（10 分钟）与不同账号/独立逻辑请求数门槛（>= 2）。
pub const DRIFT_OBSERVATION_WINDOW_SECS: i64 = 600;
pub const MULTI_ACCOUNT_DRIFT_THRESHOLD: usize = 2;

const MAX_DRIFT_OBS_PER_SIGNAL: usize = 256;
const MAX_RECORDED_UNKNOWN_SSE: usize = 64;

/// 仅对 HTTP 400 接受的结构化错误码/错误类型白名单（严禁在 400 上做自由文本子串匹配，防客户端输入注入锁池）。
const HTTP_400_STRUCTURED_DRIFT_CODES: &[&str] = &[
    "unsupported_client_version",
    "client_version_unsupported",
    "outdated_client",
    "upgrade_required",
    "deprecated_client",
    "unsupported_beta",
];

/// HTTP 403（已排除 Cloudflare 挑战与永久账号/工作区封禁码后）认可的客户端/协议漂移关键词。
const HTTP_403_DRIFT_NEEDLES: &[&str] = &[
    "unsupported_client_version",
    "client_version_unsupported",
    "outdated_client",
    "upgrade_required",
    "minimum client version",
    "client version is no longer supported",
    "client version is deprecated",
    "upgrade your client",
    "attestation",
    "integrity check",
    "proof-of-possession",
    "proof of possession",
    "dpop required",
    "dpop_required",
];

const EXPLICIT_DPOP_HEADER_NEEDLES: &[&str] = &[
    "proof-of-possession",
    "proof of possession",
    "dpop required",
    "dpop is required",
    "dpop proof required",
    "dpop proof is required",
    "requires dpop",
    "require dpop",
    "must use dpop",
    "dpop_required",
    "use_dpop_nonce",
    "invalid_dpop_proof",
];

const HTTP_404_EXPLICIT_ROUTE_REMOVAL_NEEDLES: &[&str] = &[
    "requested url",
    "was not found on this server",
    "route not found",
    "endpoint not found",
    "endpoint removed",
    "endpoint has been removed",
    "cannot post",
    "cannot get",
    "404 page not found",
    "/backend-api/codex/responses",
    "/backend-api/wham/accounts/check",
    "/backend-api/codex/models",
];

const KNOWN_SSE_EVENT_TYPES: &[&str] = &[
    "",
    "response.created",
    "response.in_progress",
    "response.completed",
    "response.incomplete",
    "response.failed",
    "response.metadata",
    "codex.response.metadata",
    "codex.rate_limits",
    "responsesapi.websocket_timing",
    "response.output_item.added",
    "response.output_item.done",
    "response.content_part.added",
    "response.content_part.done",
    "response.output_text.delta",
    "response.output_text.done",
    "response.refusal.delta",
    "response.refusal.done",
    "response.function_call_arguments.delta",
    "response.function_call_arguments.done",
    "response.custom_tool_call_input.delta",
    "response.custom_tool_call_input.done",
    "response.reasoning_summary_part.added",
    "response.reasoning_summary_part.done",
    "response.reasoning_summary_text.delta",
    "response.reasoning_summary_text.done",
    "response.reasoning_text.delta",
    "response.reasoning_text.done",
    "response.web_search_call.in_progress",
    "response.web_search_call.searching",
    "response.web_search_call.completed",
    "response.image_generation_call.in_progress",
    "response.image_generation_call.generating",
    "response.image_generation_call.partial_image",
    "response.image_generation_call.completed",
    "response.code_interpreter_call.in_progress",
    "response.code_interpreter_call.interpreting",
    "response.code_interpreter_call.completed",
    "response.code_interpreter_call_code.delta",
    "response.code_interpreter_call_code.done",
    "response.mcp_call.in_progress",
    "response.mcp_call.completed",
    "response.mcp_call.failed",
    "response.mcp_call_arguments.delta",
    "response.mcp_call_arguments.done",
    "response.mcp_list_tools.in_progress",
    "response.mcp_list_tools.completed",
    "response.mcp_list_tools.failed",
    "error",
    "keepalive",
    "ping",
];

/// 单次 HTTP 错误漂移检测结果。
#[derive(Debug)]
pub enum DriftInspection {
    /// 未命中任何协议/客户端版本漂移信号。
    None,
    /// 命中漂移信号但尚未达到多号+多独立请求门槛（调用方应返回不可切号错误以防单请求跨号自触门槛）。
    BelowThreshold,
    /// 已达到门槛或命中确定性契约破坏，已原子锁存全局协议守卫。
    Tripped(UpstreamError),
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct BlockEntry {
    code: String,
    field: String,
    tripped_at: i64,
    seq: u64,
}

/// `wham/accounts/check` 带代际守卫的记录结果。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum AccountsCheckOutcome {
    Healthy,
    Unhealthy,
    StaleEpoch,
}

#[derive(Debug, Clone)]
struct GuardState {
    tripped: bool,
    code: String,
    field: String,
    tripped_at: i64,
    seq: u64,
    obs_seq: u64,
    /// 全局重置代际（`reset` / `reset_if_seq` 递增）与单号代际（`clear_account` 递增），
    /// 在 `self.state` 同一把互斥锁内隔离旧代际在途伴随/分析任务回写。
    global_reset_epoch: u64,
    account_epochs: HashMap<String, u64>,
    pinned_client: String,
    strict_control_plane: bool,
    /// 单账号级隔离（`wham/accounts/check` `is_deactivated` / `account_routing_override`）。
    account_blocks: BTreeMap<String, BlockEntry>,
    /// 单账号×单模型隔离（单号灰度立即生效，且不让单代理污染其他账号）。
    account_model_blocks: BTreeMap<(String, String), BlockEntry>,
    /// 全池模型级隔离（`>= 2` 不同账号确认或 `strict_control_plane` 升级）。
    model_blocks: BTreeMap<String, BlockEntry>,
    /// 推理/控制面 HTTP 漂移多号+多独立请求滑窗：`signal_key -> ((account_id, request_key) -> last_seen)`。
    drift_observations: HashMap<String, HashMap<(String, String), i64>>,
    /// 模型目录/控制面按账号滑窗：`signal_key -> (account_id -> last_seen)`。
    account_signal_observations: HashMap<String, HashMap<String, i64>>,
    highest_minimal_client_version: Option<String>,
    last_models_etag: Option<String>,
    deprecation_notice: Option<String>,
    seen_unknown_sse: BTreeSet<String>,
}

/// 线程安全的 Codex fail-closed 运行时协议守卫。
pub struct ProtocolGuard {
    state: Mutex<GuardState>,
}

impl ProtocolGuard {
    pub fn new(pinned_client: impl Into<String>, strict_control_plane: bool) -> Self {
        Self {
            state: Mutex::new(GuardState {
                tripped: false,
                code: String::new(),
                field: String::new(),
                tripped_at: 0,
                seq: 0,
                obs_seq: 0,
                global_reset_epoch: 0,
                account_epochs: HashMap::new(),
                pinned_client: pinned_client.into(),
                strict_control_plane,
                account_blocks: BTreeMap::new(),
                account_model_blocks: BTreeMap::new(),
                model_blocks: BTreeMap::new(),
                drift_observations: HashMap::new(),
                account_signal_observations: HashMap::new(),
                highest_minimal_client_version: None,
                last_models_etag: None,
                deprecation_notice: None,
                seen_unknown_sse: BTreeSet::new(),
            }),
        }
    }

    pub fn from_env(pinned_client: impl Into<String>) -> Self {
        let strict = std::env::var("CODEX_STRICT_CONTROL_PLANE")
            .ok()
            .is_some_and(|v| {
                let s = v.trim();
                s == "1" || s.eq_ignore_ascii_case("true")
            });
        Self::new(pinned_client, strict)
    }

    pub fn is_tripped(&self) -> bool {
        self.state.lock().tripped
    }

    fn account_epoch_locked(st: &GuardState, account_id: &str) -> u64 {
        st.global_reset_epoch
            .saturating_add(st.account_epochs.get(account_id).copied().unwrap_or(0))
    }

    /// 读取该账号当前的守卫代际号（单调递增；`clear_account` 与全局 `reset` 均推进）。
    pub fn account_epoch(&self, account_id: &str) -> u64 {
        let st = self.state.lock();
        Self::account_epoch_locked(&st, account_id)
    }

    /// 检查全通道（lane-wide）守卫是否已锁存；供 `wham/accounts/check` 等需要允许探测恢复的路径调用。
    pub fn check_lane_before_send(&self) -> Result<(), UpstreamError> {
        let st = self.state.lock();
        if st.tripped {
            return Err(format_guard_error(
                GUARD_SCOPE,
                &st.code,
                &st.field,
                st.seq,
                RequestDelivery::NotSubmitted,
            ));
        }
        Ok(())
    }

    /// 检查全通道守卫与单号隔离（`account_blocks`）；供 `refresh_auth` / `account_quota` /
    /// `consume_reset_credit` / `analytics` 调用，避免继续对已停用/路由异常账号发起出站请求。
    pub fn check_account_before_send(&self, account_id: &str) -> Result<(), UpstreamError> {
        let st = self.state.lock();
        if st.tripped {
            return Err(format_guard_error(
                GUARD_SCOPE,
                &st.code,
                &st.field,
                st.seq,
                RequestDelivery::NotSubmitted,
            ));
        }
        if let Some(entry) = st.account_blocks.get(account_id) {
            return Err(format_guard_error(
                ACCOUNT_GUARD_SCOPE,
                &entry.code,
                &entry.field,
                entry.seq,
                RequestDelivery::NotSubmitted,
            ));
        }
        Ok(())
    }

    /// 每次推理发包前调用（建连前与 `begin_request_gated` 后各一次）：
    /// 按 lane -> account -> pool-model -> account-model 顺序 fail-closed 拦截，零网络请求。
    pub fn check_before_send(&self, account_id: &str, model: &str) -> Result<(), UpstreamError> {
        let model_key = model.trim().to_ascii_lowercase();
        let st = self.state.lock();
        if st.tripped {
            return Err(format_guard_error(
                GUARD_SCOPE,
                &st.code,
                &st.field,
                st.seq,
                RequestDelivery::NotSubmitted,
            ));
        }
        if let Some(entry) = st.account_blocks.get(account_id) {
            return Err(format_guard_error(
                ACCOUNT_GUARD_SCOPE,
                &entry.code,
                &entry.field,
                entry.seq,
                RequestDelivery::NotSubmitted,
            ));
        }
        if !model_key.is_empty() {
            if let Some(entry) = st.model_blocks.get(&model_key) {
                return Err(format_guard_error(
                    MODEL_GUARD_SCOPE,
                    &entry.code,
                    &entry.field,
                    entry.seq,
                    RequestDelivery::NotSubmitted,
                ));
            }
            if let Some(entry) = st
                .account_model_blocks
                .get(&(account_id.to_owned(), model_key))
            {
                return Err(format_guard_error(
                    MODEL_GUARD_SCOPE,
                    &entry.code,
                    &entry.field,
                    entry.seq,
                    RequestDelivery::NotSubmitted,
                ));
            }
        }
        Ok(())
    }

    fn trip_lane_locked(
        st: &mut GuardState,
        code: &str,
        field: &str,
        delivery: RequestDelivery,
    ) -> (u64, String, String, UpstreamError) {
        let safe_code = sanitize_token(code);
        let safe_field = sanitize_token(field);
        st.seq = st.seq.saturating_add(1);
        st.tripped = true;
        st.code = safe_code.clone();
        st.field = safe_field.clone();
        st.tripped_at = now_unix();
        let seq = st.seq;
        let err = format_guard_error(GUARD_SCOPE, &safe_code, &safe_field, seq, delivery);
        (seq, safe_code, safe_field, err)
    }

    /// 立即锁存全通道守卫并返回脱敏 `UpstreamErrorKind::GuardBlocked`。
    pub fn trip(&self, code: &str, field: &str, delivery: RequestDelivery) -> UpstreamError {
        let (seq, safe_code, safe_field, err) = {
            let mut st = self.state.lock();
            Self::trip_lane_locked(&mut st, code, field, delivery)
        };
        tracing::error!(
            scope = GUARD_SCOPE,
            code = %safe_code,
            field = %safe_field,
            seq,
            "codex protocol guard tripped; fail-closed until reset"
        );
        err
    }

    /// 隔离单个账号（`scope=account`），不锁全池。
    pub fn block_account(&self, account_id: &str, code: &str, field: &str) {
        let _ = self.block_account_if_epoch(account_id, code, field, None);
    }

    /// 带代际校验的原子单号隔离：在 `self.state` 锁内先验证代际一致再落盘，彻底消除 TOCTOU。
    fn block_account_if_epoch(
        &self,
        account_id: &str,
        code: &str,
        field: &str,
        expected_epoch: Option<u64>,
    ) -> bool {
        let safe_code = sanitize_token(code);
        let safe_field = sanitize_token(field);
        let seq = {
            let mut st = self.state.lock();
            if expected_epoch.is_some_and(|exp| Self::account_epoch_locked(&st, account_id) != exp)
            {
                return false;
            }
            st.seq = st.seq.saturating_add(1);
            let seq = st.seq;
            st.account_blocks.insert(
                account_id.to_owned(),
                BlockEntry {
                    code: safe_code.clone(),
                    field: safe_field.clone(),
                    tripped_at: now_unix(),
                    seq,
                },
            );
            seq
        };
        tracing::error!(
            scope = ACCOUNT_GUARD_SCOPE,
            account = %account_id,
            code = %safe_code,
            field = %safe_field,
            seq,
            "codex account protocol guard tripped; account isolated fail-closed"
        );
        true
    }

    /// 清除单个账号的账号级与单账号×模型级隔离并递增该账号守卫代际（换绑凭据、账号移除或恢复健康时调用）。
    pub fn clear_account(&self, account_id: &str) {
        let mut st = self.state.lock();
        let ep = st.account_epochs.entry(account_id.to_owned()).or_insert(0);
        *ep = ep.saturating_add(1);
        st.account_blocks.remove(account_id);
        st.account_model_blocks
            .retain(|(acct, _), _| acct != account_id);
    }

    /// 清除全通道、模型级、账号级隔离与多号滑窗历史（保留单调递增 `seq`）。
    pub fn reset(&self) {
        let _ = self.reset_if_seq(None);
    }

    /// CAS 条件解锁（匹配 `gw-google-plan` P1-12 语义）：当 `expected_seq == Some(exp)` 且 `st.seq != exp` 时拒绝。
    pub fn reset_if_seq(&self, expected_seq: Option<u64>) -> Result<u64, u64> {
        let res = {
            let mut st = self.state.lock();
            if let Some(exp) = expected_seq {
                if st.seq != exp {
                    Err(st.seq)
                } else {
                    Self::clear_all_blocks_locked(&mut st);
                    Ok(st.seq)
                }
            } else {
                Self::clear_all_blocks_locked(&mut st);
                Ok(st.seq)
            }
        };
        match res {
            Ok(seq) => tracing::info!(
                scope = GUARD_SCOPE,
                seq,
                expected_seq = ?expected_seq,
                "codex protocol guard reset"
            ),
            Err(actual_seq) => tracing::warn!(
                scope = GUARD_SCOPE,
                expected_seq = ?expected_seq,
                actual_seq,
                "codex protocol guard CAS reset rejected: seq advanced"
            ),
        }
        res
    }

    fn clear_all_blocks_locked(st: &mut GuardState) {
        st.global_reset_epoch = st.global_reset_epoch.saturating_add(1);
        st.tripped = false;
        st.code.clear();
        st.field.clear();
        st.tripped_at = 0;
        st.account_blocks.clear();
        st.account_model_blocks.clear();
        st.model_blocks.clear();
        st.drift_observations.clear();
        st.account_signal_observations.clear();
    }

    /// 脱敏健康快照（通过 `Provider::feature_config_health` 暴露给 worker `/health`、`/settings-sync` 与 admin）。
    pub fn snapshot(&self) -> Value {
        let st = self.state.lock();
        let blocked_accounts: Vec<Value> = st
            .account_blocks
            .iter()
            .map(|(account_id, entry)| {
                json!({
                    "account_id": account_id,
                    "code": entry.code,
                    "field": entry.field,
                    "tripped_at": entry.tripped_at,
                    "seq": entry.seq,
                })
            })
            .collect();
        let blocked_models: Vec<Value> = st
            .model_blocks
            .iter()
            .map(|(model, entry)| {
                json!({
                    "model": model,
                    "code": entry.code,
                    "field": entry.field,
                    "tripped_at": entry.tripped_at,
                    "seq": entry.seq,
                })
            })
            .collect();
        let blocked_account_models: Vec<Value> = st
            .account_model_blocks
            .iter()
            .map(|((account_id, model), entry)| {
                json!({
                    "account_id": account_id,
                    "model": model,
                    "code": entry.code,
                    "field": entry.field,
                    "tripped_at": entry.tripped_at,
                    "seq": entry.seq,
                })
            })
            .collect();
        json!({
            "scope": GUARD_SCOPE,
            "tripped": st.tripped,
            "code": st.code,
            "field": st.field,
            "tripped_at": st.tripped_at,
            "seq": st.seq,
            "pinned_client": st.pinned_client,
            "strict_control_plane": st.strict_control_plane,
            "blocked_accounts": blocked_accounts,
            "blocked_models": blocked_models,
            "blocked_account_models": blocked_account_models,
            "highest_minimal_client_version": st.highest_minimal_client_version,
            "last_models_etag": st.last_models_etag,
            "deprecation_notice": st.deprecation_notice,
            "unknown_sse_observed": st.seen_unknown_sse.iter().collect::<Vec<_>>(),
        })
    }

    /// 审视响应头中的 DPoP 升级要求（确定性 fail-closed）与 Deprecation/Sunset 预告（warn-once 遥测）。
    pub fn inspect_headers(
        &self,
        status: u16,
        headers: &[(String, String)],
        delivery: RequestDelivery,
    ) -> Result<(), UpstreamError> {
        self.inspect_headers_if_epoch(status, headers, delivery, "", None)
    }

    /// 带账号守卫代际校验的响应头审视：代际过期时忽略（防止换绑前的延迟响应触发旧代际锁存）。
    pub(crate) fn inspect_headers_if_epoch(
        &self,
        status: u16,
        headers: &[(String, String)],
        delivery: RequestDelivery,
        account_id: &str,
        expected_epoch: Option<u64>,
    ) -> Result<(), UpstreamError> {
        if let Some(notice) = extract_deprecation_notice(headers) {
            let should_warn = {
                let mut st = self.state.lock();
                if expected_epoch
                    .is_some_and(|exp| Self::account_epoch_locked(&st, account_id) != exp)
                {
                    return Ok(());
                }
                if st.deprecation_notice.as_deref() == Some(notice.as_str()) {
                    false
                } else {
                    st.deprecation_notice = Some(notice.clone());
                    true
                }
            };
            if should_warn {
                tracing::warn!(
                    scope = GUARD_SCOPE,
                    status,
                    deprecation = %notice,
                    "codex upstream returned deprecation/sunset response header"
                );
            }
        }
        if has_dpop_only_www_authenticate(headers) {
            let tripped = {
                let mut st = self.state.lock();
                if expected_epoch
                    .is_some_and(|exp| Self::account_epoch_locked(&st, account_id) != exp)
                {
                    return Ok(());
                }
                Self::trip_lane_locked(&mut st, "dpop_required", "www-authenticate", delivery)
            };
            let (seq, safe_code, safe_field, err) = tripped;
            tracing::error!(
                scope = GUARD_SCOPE,
                code = %safe_code,
                field = %safe_field,
                seq,
                "codex protocol guard tripped; fail-closed until reset"
            );
            return Err(err);
        }
        Ok(())
    }

    /// 审视 `wham/accounts/check` 控制面响应：
    /// - 2xx：`is_deactivated=true` / 非空 `account_routing_override` 立即隔离该账号（`scope=account`）；
    ///   健康 2xx 清除该账号旧隔离；缺失/非法 `accounts` 字段或畸形 JSON 记入多号滑窗且绝不清除已有隔离。
    /// - 非 2xx：检查 DPoP 头与 403/404/405/410/426 协议漂移（排除 Cloudflare 与账号自身 401/402/429）。
    /// 返回 `true` 表示账号健康可继续后续 `codex/models`；返回 `false` 表示已触发隔离或阻断，应立即停止后续伴随请求。
    pub fn record_accounts_check(
        &self,
        local_account_id: &str,
        chatgpt_account_id: &str,
        status: u16,
        headers: &[(String, String)],
        body: &[u8],
    ) -> bool {
        self.record_accounts_check_if_epoch(
            local_account_id,
            chatgpt_account_id,
            status,
            headers,
            body,
            None,
        ) == AccountsCheckOutcome::Healthy
    }

    /// 带原子守卫代际校验的 `wham/accounts/check` 审视：所有锁内状态变更先校验 `expected_epoch`。
    pub(crate) fn record_accounts_check_if_epoch(
        &self,
        local_account_id: &str,
        chatgpt_account_id: &str,
        status: u16,
        headers: &[(String, String)],
        body: &[u8],
        expected_epoch: Option<u64>,
    ) -> AccountsCheckOutcome {
        if expected_epoch.is_some_and(|exp| self.account_epoch(local_account_id) != exp) {
            return AccountsCheckOutcome::StaleEpoch;
        }
        if self
            .inspect_headers_if_epoch(
                status,
                headers,
                RequestDelivery::NotSubmitted,
                local_account_id,
                expected_epoch,
            )
            .is_err()
        {
            return AccountsCheckOutcome::Unhealthy;
        }
        if !(200..300).contains(&status) {
            let req_key = format!("companion:accounts_check:{local_account_id}");
            let _ = self.inspect_http_error_for_request_if_epoch(
                status,
                body,
                RequestDelivery::NotSubmitted,
                local_account_id,
                &req_key,
                expected_epoch,
            );
            return if expected_epoch.is_some_and(|exp| self.account_epoch(local_account_id) != exp)
            {
                AccountsCheckOutcome::StaleEpoch
            } else {
                AccountsCheckOutcome::Unhealthy
            };
        }
        let Ok(val) = serde_json::from_slice::<Value>(body) else {
            let req_key = format!("companion:accounts_check_json:{local_account_id}");
            let _ = self.record_multi_account_signal_if_epoch(
                "accounts_check_invalid_json",
                local_account_id,
                &req_key,
                "accounts_check_schema_drift",
                "wham.accounts.check",
                RequestDelivery::NotSubmitted,
                expected_epoch,
            );
            return if expected_epoch.is_some_and(|exp| self.account_epoch(local_account_id) != exp)
            {
                AccountsCheckOutcome::StaleEpoch
            } else {
                AccountsCheckOutcome::Unhealthy
            };
        };
        let drift = parse_accounts_check_value(chatgpt_account_id, &val);
        if drift.is_deactivated {
            return if self.block_account_if_epoch(
                local_account_id,
                "account_deactivated",
                "is_deactivated",
                expected_epoch,
            ) {
                AccountsCheckOutcome::Unhealthy
            } else {
                AccountsCheckOutcome::StaleEpoch
            };
        }
        if drift.has_routing_override {
            return if self.block_account_if_epoch(
                local_account_id,
                "account_routing_override",
                "account_routing_override",
                expected_epoch,
            ) {
                AccountsCheckOutcome::Unhealthy
            } else {
                AccountsCheckOutcome::StaleEpoch
            };
        }
        if drift.is_government_workspace {
            return if self.block_account_if_epoch(
                local_account_id,
                "account_workspace_restricted",
                "workspace_backend_origin",
                expected_epoch,
            ) {
                AccountsCheckOutcome::Unhealthy
            } else {
                AccountsCheckOutcome::StaleEpoch
            };
        }
        if drift.target_missing {
            let inventory_incomplete = !drift.inventory_complete;
            tracing::warn!(
                account = %local_account_id,
                chatgpt_account_id = %chatgpt_account_id,
                inventory_incomplete,
                "codex wham/accounts/check 响应中缺失目标工作区"
            );
            if drift.inventory_complete {
                let mut st = self.state.lock();
                if expected_epoch
                    .is_some_and(|exp| Self::account_epoch_locked(&st, local_account_id) != exp)
                {
                    return AccountsCheckOutcome::StaleEpoch;
                }
                if !st.account_blocks.contains_key(local_account_id) {
                    st.seq = st.seq.saturating_add(1);
                    let seq = st.seq;
                    st.account_blocks.insert(
                        local_account_id.to_owned(),
                        BlockEntry {
                            code: "account_workspace_missing".to_owned(),
                            field: "accounts".to_owned(),
                            tripped_at: now_unix(),
                            seq,
                        },
                    );
                    drop(st);
                    tracing::error!(
                        scope = ACCOUNT_GUARD_SCOPE,
                        account = %local_account_id,
                        code = "account_workspace_missing",
                        field = "accounts",
                        seq,
                        "codex account protocol guard tripped; account isolated fail-closed"
                    );
                }
            }
            return if expected_epoch.is_some_and(|exp| self.account_epoch(local_account_id) != exp)
            {
                AccountsCheckOutcome::StaleEpoch
            } else {
                AccountsCheckOutcome::Unhealthy
            };
        }
        if !drift.has_accounts_collection {
            let req_key = format!("companion:accounts_check_missing_accounts:{local_account_id}");
            let _ = self.record_multi_account_signal_if_epoch(
                "accounts_check_missing_accounts",
                local_account_id,
                &req_key,
                "accounts_check_schema_drift",
                "accounts",
                RequestDelivery::NotSubmitted,
                expected_epoch,
            );
            return if expected_epoch.is_some_and(|exp| self.account_epoch(local_account_id) != exp)
            {
                AccountsCheckOutcome::StaleEpoch
            } else {
                AccountsCheckOutcome::Unhealthy
            };
        }
        let mut st = self.state.lock();
        if expected_epoch.is_some_and(|exp| Self::account_epoch_locked(&st, local_account_id) != exp)
        {
            return AccountsCheckOutcome::StaleEpoch;
        }
        st.account_blocks.remove(local_account_id);
        AccountsCheckOutcome::Healthy
    }

    /// 审视 `codex/models` 控制面响应：
    /// - 2xx：逐模型比对 `minimal_client_version` 与 vendored 强契约基线（`use_responses_lite`、
    ///   `available_access_programs.cyber`、`tool_mode`）。单号命中立即隔离 `(account_id, model)`，
    ///   多号确认（或 `strict_control_plane`）升级为全池 `scope=model` 隔离；所有可见 vendored 模型
    ///   集体超版且多号确认时升级为 `scope=codex` 锁池。
    ///   注：`supports_reasoning_summaries` / `default_reasoning_summary` 会随 `originator`
    ///   （交互式 `codex-tui` 为 `true` vs 非交互式 `codex_exec` 省略）合法变化，不作为阻断条件。
    /// - 非 2xx：检查 DPoP 头与 403/404/405/410/426 协议漂移。
    pub fn record_models_catalog(
        &self,
        local_account_id: &str,
        client_version: &str,
        status: u16,
        headers: &[(String, String)],
        etag: Option<&str>,
        body: &[u8],
    ) {
        self.record_models_catalog_if_epoch(
            local_account_id,
            client_version,
            status,
            headers,
            etag,
            body,
            None,
        );
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn record_models_catalog_if_epoch(
        &self,
        local_account_id: &str,
        client_version: &str,
        status: u16,
        headers: &[(String, String)],
        etag: Option<&str>,
        body: &[u8],
        expected_epoch: Option<u64>,
    ) -> bool {
        if expected_epoch.is_some_and(|exp| self.account_epoch(local_account_id) != exp) {
            return false;
        }
        let _ = self.inspect_headers_if_epoch(
            status,
            headers,
            RequestDelivery::NotSubmitted,
            local_account_id,
            expected_epoch,
        );
        if !(200..300).contains(&status) {
            let req_key = format!("companion:models:{local_account_id}");
            let _ = self.inspect_http_error_for_request_if_epoch(
                status,
                body,
                RequestDelivery::NotSubmitted,
                local_account_id,
                &req_key,
                expected_epoch,
            );
            return !expected_epoch.is_some_and(|exp| self.account_epoch(local_account_id) != exp);
        }
        let Ok(val) = serde_json::from_slice::<Value>(body) else {
            let req_key = format!("companion:models_json:{local_account_id}");
            let _ = self.record_multi_account_signal_if_epoch(
                "models_catalog_invalid_json",
                local_account_id,
                &req_key,
                "models_catalog_schema_drift",
                "codex.models",
                RequestDelivery::NotSubmitted,
                expected_epoch,
            );
            return !expected_epoch.is_some_and(|exp| self.account_epoch(local_account_id) != exp);
        };
        let Some(models) = val.get("models").and_then(Value::as_array) else {
            let req_key = format!("companion:models_missing_array:{local_account_id}");
            let _ = self.record_multi_account_signal_if_epoch(
                "models_catalog_missing_models",
                local_account_id,
                &req_key,
                "models_catalog_schema_drift",
                "models",
                RequestDelivery::NotSubmitted,
                expected_epoch,
            );
            return !expected_epoch.is_some_and(|exp| self.account_epoch(local_account_id) != exp);
        };
        if models.is_empty() {
            let req_key = format!("companion:models_empty:{local_account_id}");
            let _ = self.record_multi_account_signal_if_epoch(
                "models_catalog_empty",
                local_account_id,
                &req_key,
                "models_catalog_schema_drift",
                "models",
                RequestDelivery::NotSubmitted,
                expected_epoch,
            );
            return !expected_epoch.is_some_and(|exp| self.account_epoch(local_account_id) != exp);
        }

        let cur_ver = parse_semver_triple(client_version);
        let mut highest_min: Option<((u64, u64, u64), String)> = None;
        let mut vendored_listed_seen = 0usize;
        let mut vendored_listed_outdated = 0usize;
        let mut model_drifts: Vec<(String, &'static str, String)> = Vec::new();
        let mut clean_slugs: Vec<String> = Vec::new();

        for m in models {
            let Some(raw_slug) = m.get("slug").and_then(Value::as_str).map(str::trim) else {
                continue;
            };
            if raw_slug.is_empty() {
                continue;
            }
            let slug = raw_slug.to_ascii_lowercase();
            let baseline = vendored_model_baseline(&slug);
            let mut slug_drift: Option<(&'static str, String)> = None;

            if let Some((req, min_v)) = m
                .get("minimal_client_version")
                .and_then(parse_minimal_client_version)
            {
                if let Some(c) = cur_ver {
                    if req > c {
                        if highest_min.as_ref().is_none_or(|(best, _)| req > *best) {
                            highest_min = Some((req, min_v));
                        }
                        slug_drift = Some(("minimal_client_version_drift", slug.clone()));
                        if baseline.as_ref().is_some_and(|b| b.listed) {
                            vendored_listed_outdated += 1;
                        }
                    }
                }
            }
            if let Some(base) = baseline.as_ref() {
                if base.listed {
                    vendored_listed_seen += 1;
                }
                // 1) use_responses_lite 契约漂移（官方 `#[serde(default)]`：省略即 false，若基线要求 true 同样视为漂移）
                if slug_drift.is_none() {
                    let live_lite = m.get("use_responses_lite").and_then(Value::as_bool);
                    let drifted = match (m.get("use_responses_lite"), live_lite) {
                        (Some(_), Some(b)) => b != base.use_responses_lite,
                        (Some(_), None) => true,
                        (None, _) => base.use_responses_lite,
                    };
                    if drifted {
                        slug_drift = Some((
                            "responses_lite_drift",
                            format!("{slug}.use_responses_lite"),
                        ));
                    }
                }
                // 2) available_access_programs.cyber 契约漂移（校验我们自动注入的默认 cyber 档位仍在）
                if slug_drift.is_none() {
                    if let Some(expected_cyber) = base.default_cyber_access_program.as_deref() {
                        if let Some(programs) = m.get("available_access_programs") {
                            if let Some(cyber_val) = programs.get("cyber") {
                                let valid = cyber_val.as_array().is_some_and(|arr| {
                                    arr.iter().any(|v| v.as_str() == Some(expected_cyber))
                                        && arr.iter().all(|v| {
                                            v.as_str().is_some_and(|s| {
                                                !s.trim().is_empty()
                                                    && (ALLOWED_CYBER_ACCESS_PROGRAMS.contains(&s)
                                                        || s.chars().all(|c| {
                                                            c.is_ascii_alphanumeric()
                                                                || c == '_'
                                                                || c == '-'
                                                        }))
                                            })
                                        })
                                });
                                if !valid {
                                    slug_drift = Some((
                                        "access_program_drift",
                                        format!("{slug}.available_access_programs"),
                                    ));
                                }
                            }
                        }
                    }
                }
                // 3) tool_mode 契约漂移（基线显式规定 tool_mode 时，若线上返回缺失或不同值均视为漂移）
                if slug_drift.is_none() {
                    if let Some(expected_tm) = base.tool_mode.as_deref() {
                        let live_tm = m.get("tool_mode").and_then(Value::as_str);
                        if live_tm != Some(expected_tm) {
                            slug_drift = Some(("tool_mode_drift", format!("{slug}.tool_mode")));
                        }
                    }
                }
            }

            if let Some((code, field)) = slug_drift {
                model_drifts.push((slug, code, field));
            } else {
                clean_slugs.push(slug);
            }
        }

        let all_listed_outdated =
            vendored_listed_seen > 0 && vendored_listed_outdated == vendored_listed_seen;

        let now = now_unix();
        let mut promoted_models: Vec<(String, String, String, u64)> = Vec::new();
        let mut isolated_account_models: Vec<(String, String, String, u64)> = Vec::new();
        let mut lane_tripped: Option<(u64, String, String)> = None;

        {
            let mut st = self.state.lock();
            if expected_epoch
                .is_some_and(|exp| Self::account_epoch_locked(&st, local_account_id) != exp)
            {
                return false;
            }
            if let Some(et) = etag.map(str::trim).filter(|s| !s.is_empty()) {
                st.last_models_etag = Some(sanitize_token(et));
            }
            if let Some((_, ref ver)) = highest_min {
                st.highest_minimal_client_version = Some(sanitize_token(ver));
            }
            for slug in clean_slugs {
                st.account_model_blocks
                    .remove(&(local_account_id.to_owned(), slug));
            }
            for (slug, code, field) in model_drifts {
                let safe_code = sanitize_token(code);
                let safe_field = sanitize_token(&field);
                st.seq = st.seq.saturating_add(1);
                let entry_seq = st.seq;
                st.account_model_blocks.insert(
                    (local_account_id.to_owned(), slug.clone()),
                    BlockEntry {
                        code: safe_code.clone(),
                        field: safe_field.clone(),
                        tripped_at: now,
                        seq: entry_seq,
                    },
                );
                isolated_account_models.push((
                    slug.clone(),
                    safe_code.clone(),
                    safe_field.clone(),
                    entry_seq,
                ));

                let sig = format!("model_drift:{slug}:{safe_code}");
                let distinct = record_account_signal_locked(&mut st, &sig, local_account_id, now);
                if st.strict_control_plane || distinct >= MULTI_ACCOUNT_DRIFT_THRESHOLD {
                    st.seq = st.seq.saturating_add(1);
                    let pool_seq = st.seq;
                    st.model_blocks.insert(
                        slug.clone(),
                        BlockEntry {
                            code: safe_code.clone(),
                            field: safe_field.clone(),
                            tripped_at: now,
                            seq: pool_seq,
                        },
                    );
                    promoted_models.push((slug, safe_code, safe_field, pool_seq));
                }
            }
            if all_listed_outdated {
                let distinct = record_account_signal_locked(
                    &mut st,
                    "all_listed_models_minimal_client_version",
                    local_account_id,
                    now,
                );
                if st.strict_control_plane || distinct >= MULTI_ACCOUNT_DRIFT_THRESHOLD {
                    let (seq, c, f, _) = Self::trip_lane_locked(
                        &mut st,
                        "minimal_client_version_lane_drift",
                        "minimal_client_version",
                        RequestDelivery::NotSubmitted,
                    );
                    lane_tripped = Some((seq, c, f));
                }
            }
        }

        for (slug, code, field, seq) in isolated_account_models {
            tracing::warn!(
                scope = MODEL_GUARD_SCOPE,
                account = %local_account_id,
                model = %slug,
                code = %code,
                field = %field,
                seq,
                "codex/models detected model contract drift; isolated account+model fail-closed"
            );
        }
        for (slug, code, field, seq) in promoted_models {
            tracing::error!(
                scope = MODEL_GUARD_SCOPE,
                model = %slug,
                code = %code,
                field = %field,
                seq,
                "codex/models confirmed model contract drift across accounts; pool-wide model blocked"
            );
        }
        if let Some((seq, code, field)) = lane_tripped {
            tracing::error!(
                scope = GUARD_SCOPE,
                code = %code,
                field = %field,
                seq,
                "codex/models confirmed all listed models exceed client_version; lane tripped fail-closed"
            );
        }
        true
    }

    /// 审视推理/控制面 HTTP 错误响应，结合多号+多独立请求滑动窗口判断是否锁存全局守卫。
    ///
    /// 严格保留既有 401/402/429/CF-403/永久账号封禁 403/model_not_found-404/普通 400 语义（返回 `None`）。
    pub fn inspect_http_error_for_request(
        &self,
        status: u16,
        body: &[u8],
        delivery: RequestDelivery,
        account_id: &str,
        request_key: &str,
    ) -> DriftInspection {
        self.inspect_http_error_for_request_if_epoch(
            status,
            body,
            delivery,
            account_id,
            request_key,
            None,
        )
    }

    pub(crate) fn inspect_http_error_for_request_if_epoch(
        &self,
        status: u16,
        body: &[u8],
        delivery: RequestDelivery,
        account_id: &str,
        request_key: &str,
        expected_epoch: Option<u64>,
    ) -> DriftInspection {
        if matches!(status, 402 | 429) || status >= 500 {
            return DriftInspection::None;
        }
        let payload: Value = serde_json::from_slice(body).unwrap_or(Value::Null);
        let err_code_owned = extract_error_code(&payload).to_ascii_lowercase();
        let err_type_owned = extract_error_type(&payload).to_ascii_lowercase();
        let err_code = err_code_owned.as_str();
        let err_type = err_type_owned.as_str();
        let lower_body = String::from_utf8_lossy(body).to_ascii_lowercase();

        // B12：401 普通 token_expired 不触发守卫，但多号在滑窗内集中遭遇 `token_revoked` /
        // `refresh_token_invalidated` 属于风控吊销波，达阈值时立即锁存全 Codex 通道防止连环送号。
        if status == 401 {
            if matches!(err_code, "token_revoked" | "refresh_token_invalidated")
                || matches!(err_type, "token_revoked" | "refresh_token_invalidated")
            {
                let field = if matches!(err_code, "token_revoked" | "refresh_token_invalidated") {
                    err_code
                } else {
                    err_type
                };
                return self.record_multi_account_signal_if_epoch(
                    "auth_revocation_wave",
                    account_id,
                    request_key,
                    "auth_revocation_wave",
                    field,
                    delivery,
                    expected_epoch,
                );
            }
            return DriftInspection::None;
        }

        // 400：严禁自由文本子串匹配，仅认可精确结构化错误码/错误类型白名单 + 多号多请求滑窗
        if status == 400 {
            let matched = [err_code, err_type]
                .into_iter()
                .find(|tok| !tok.is_empty() && HTTP_400_STRUCTURED_DRIFT_CODES.contains(tok));
            let Some(code_tok) = matched else {
                return DriftInspection::None;
            };
            let sig = format!("http_400:{code_tok}");
            return self.record_multi_account_signal_if_epoch(
                &sig,
                account_id,
                request_key,
                "client_version_drift",
                code_tok,
                delivery,
                expected_epoch,
            );
        }

        // 403：排除 Cloudflare 挑战与账号/工作区永久停用码，仅匹配显式客户端版本/attestation/DPoP 拒绝
        if status == 403 {
            if is_cloudflare_body(&lower_body)
                || is_permanent_account_code(err_code)
                || is_permanent_account_code(err_type)
            {
                return DriftInspection::None;
            }
            let structured = [err_code, err_type]
                .into_iter()
                .find(|tok| !tok.is_empty() && HTTP_400_STRUCTURED_DRIFT_CODES.contains(tok));
            let matched_needle = structured.or_else(|| {
                HTTP_403_DRIFT_NEEDLES
                    .iter()
                    .copied()
                    .find(|n| lower_body.contains(n))
            });
            let Some(field) = matched_needle else {
                return DriftInspection::None;
            };
            let sig = format!("http_403:{}", sanitize_token(field));
            return self.record_multi_account_signal_if_epoch(
                &sig,
                account_id,
                request_key,
                "client_protocol_rejected",
                field,
                delivery,
                expected_epoch,
            );
        }

        // 404：排除 model_not_found / response_not_found，仅匹配显式路由移除
        if status == 404 {
            if matches!(
                err_code,
                "model_not_found" | "previous_response_not_found" | "response_not_found"
            ) {
                return DriftInspection::None;
            }
            let is_route_removal = HTTP_404_EXPLICIT_ROUTE_REMOVAL_NEEDLES
                .iter()
                .any(|n| lower_body.contains(n))
                || (lower_body.contains("<html") && lower_body.contains("404"));
            if !is_route_removal {
                return DriftInspection::None;
            }
            return self.record_multi_account_signal_if_epoch(
                "http_404_route_removed",
                account_id,
                request_key,
                "endpoint_removed",
                "http_404",
                delivery,
                expected_epoch,
            );
        }

        // 405 / 410 / 逃逸的 HTTP 426：协议/方法弃用或客户端强制升级
        if matches!(status, 405 | 410 | 426) {
            let (code, field) = match status {
                405 => ("method_not_allowed_drift", "http_405"),
                410 => ("endpoint_gone_drift", "http_410"),
                _ => ("upgrade_required_drift", "http_426"),
            };
            let sig = format!("http_{status}");
            return self.record_multi_account_signal_if_epoch(
                &sig,
                account_id,
                request_key,
                code,
                field,
                delivery,
                expected_epoch,
            );
        }

        DriftInspection::None
    }

    /// 审视 OAuth `/oauth/token` 刷新非 2xx 响应：
    /// - `www-authenticate` 要求 DPoP → 立即锁存全通道；
    /// - Cloudflare 挑战 / `refresh_token_*` / `invalid_grant` → 保持原分类（返回 `None`）；
    /// - `400 | 401` + `invalid_client` / `unsupported_grant_type` → 硬编码 `CODEX_CLIENT_ID` 契约失效，立即锁存；
    /// - `405 | 410 | 426` → 多号滑窗确认。
    pub fn inspect_oauth_refresh_error(
        &self,
        status: u16,
        headers: &[(String, String)],
        body: &[u8],
        account_id: &str,
    ) -> DriftInspection {
        if has_dpop_only_www_authenticate(headers) {
            return DriftInspection::Tripped(self.trip(
                "oauth_dpop_required",
                "www-authenticate",
                RequestDelivery::NotSubmitted,
            ));
        }
        let has_cf_header = headers.iter().any(|(k, v)| {
            k.eq_ignore_ascii_case("cf-mitigated") && v.to_ascii_lowercase().contains("challenge")
        });
        if has_cf_header || (status == 403 && crate::auth::is_cloudflare_challenge(body)) {
            return DriftInspection::None;
        }
        let payload: Value = serde_json::from_slice(body).unwrap_or(Value::Null);
        let code_lower = extract_error_code(&payload).trim().to_ascii_lowercase();
        let code = code_lower.as_str();
        if matches!(code, "refresh_token_invalidated" | "token_revoked") {
            let req_key = format!("oauth_revoked:{account_id}:{code}");
            return match self.record_multi_account_signal(
                "auth_revocation_wave",
                account_id,
                &req_key,
                "auth_revocation_wave",
                code,
                RequestDelivery::NotSubmitted,
            ) {
                DriftInspection::Tripped(err) => DriftInspection::Tripped(err),
                // 单号吊销维持普通 TokenInvalid（不误判 TemporarilyBlocked），多号命中立即锁池。
                DriftInspection::BelowThreshold | DriftInspection::None => DriftInspection::None,
            };
        }
        if matches!(
            code,
            "refresh_token_expired" | "refresh_token_reused" | "invalid_grant"
        ) {
            return DriftInspection::None;
        }
        if matches!(status, 400 | 401)
            && matches!(code, "invalid_client" | "unsupported_grant_type")
        {
            return DriftInspection::Tripped(self.trip(
                "oauth_client_drift",
                code,
                RequestDelivery::NotSubmitted,
            ));
        }
        if matches!(status, 405 | 410 | 426) {
            let req_key = format!("oauth_refresh:{account_id}:{status}");
            let sig = format!("oauth_http_{status}");
            return self.record_multi_account_signal(
                &sig,
                account_id,
                &req_key,
                "oauth_endpoint_drift",
                &format!("http_{status}"),
                RequestDelivery::NotSubmitted,
            );
        }
        DriftInspection::None
    }

    /// 审视 OAuth 刷新成功响应中的 `token_type`：若非空且不为 `Bearer`，说明上游切换认证方案（如 DPoP），立即锁存。
    pub fn inspect_oauth_token_type(&self, payload: &Value) -> Result<(), UpstreamError> {
        if let Some(tt) = payload
            .get("token_type")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            if !tt.eq_ignore_ascii_case("bearer") {
                return Err(self.trip(
                    "oauth_token_type_drift",
                    "token_type",
                    RequestDelivery::NotSubmitted,
                ));
            }
        }
        Ok(())
    }

    /// 审视终态 `response.completed` 的 `usage` 结构：
    /// 若本轮已产出正文或工具调用（流式 `emitted_content == true` 或 `response.output` 含非推理产出条目），
    /// 但 `response.usage` 缺失、非对象、为空 `{}`，或 `input_tokens`/`output_tokens` 类型非整数，
    /// 立即锁存防止计费与诊断静默失明（`RequestDelivery::Submitted`）。
    pub fn inspect_completed_usage(
        &self,
        emitted_content: bool,
        completed_json: &str,
    ) -> Result<(), UpstreamError> {
        let Ok(val) = serde_json::from_str::<Value>(completed_json) else {
            return Ok(());
        };
        let has_output_items = val
            .pointer("/response/output")
            .or_else(|| val.get("output"))
            .and_then(Value::as_array)
            .is_some_and(|items| {
                items.iter().any(|item| {
                    matches!(
                        item.get("type").and_then(Value::as_str),
                        Some(
                            "message"
                                | "function_call"
                                | "custom_tool_call"
                                | "local_shell_call"
                                | "computer_call"
                                | "tool_search_call"
                                | "web_search_call"
                                | "image_generation_call"
                        )
                    )
                })
            });
        if !emitted_content && !has_output_items {
            return Ok(());
        }
        let usage = val
            .pointer("/response/usage")
            .or_else(|| val.get("usage"));
        let Some(obj) = usage.and_then(Value::as_object) else {
            return Err(self.trip(
                "usage_schema_drift",
                "response.usage",
                RequestDelivery::Submitted,
            ));
        };
        if obj.is_empty() {
            return Err(self.trip(
                "usage_schema_drift",
                "response.usage",
                RequestDelivery::Submitted,
            ));
        }
        for key in ["input_tokens", "output_tokens"] {
            if let Some(v) = obj.get(key) {
                if v.as_u64().is_none() {
                    return Err(self.trip(
                        "usage_schema_drift",
                        &format!("response.usage.{key}"),
                        RequestDelivery::Submitted,
                    ));
                }
            }
        }
        if obj.get("input_tokens").is_none() && obj.get("output_tokens").is_none() {
            return Err(self.trip(
                "usage_schema_drift",
                "response.usage",
                RequestDelivery::Submitted,
            ));
        }
        Ok(())
    }

    /// 记录未知的增量 SSE 事件类型（非阻断，仅 warn-once 遥测，容量受限防 OOM）。
    pub fn observe_sse_event_type(&self, event_type: &str) {
        let trimmed = event_type.trim();
        if trimmed.is_empty() || KNOWN_SSE_EVENT_TYPES.contains(&trimmed) {
            return;
        }
        let safe = sanitize_token(trimmed);
        let inserted = {
            let mut st = self.state.lock();
            if st.seen_unknown_sse.len() >= MAX_RECORDED_UNKNOWN_SSE
                || st.seen_unknown_sse.contains(&safe)
            {
                false
            } else {
                st.seen_unknown_sse.insert(safe.clone());
                true
            }
        };
        if inserted {
            tracing::warn!(
                scope = GUARD_SCOPE,
                event_type = %safe,
                "codex observed unknown additive SSE event type (non-blocking telemetry)"
            );
        }
    }

    /// 在单把锁内原子完成滑动窗口裁剪、记录、多号+多独立请求交叉确认与锁存（无与 `reset_if_seq` 竞态）。
    fn record_multi_account_signal(
        &self,
        signal_key: &str,
        account_id: &str,
        request_key: &str,
        trip_code: &str,
        trip_field: &str,
        delivery: RequestDelivery,
    ) -> DriftInspection {
        self.record_multi_account_signal_if_epoch(
            signal_key,
            account_id,
            request_key,
            trip_code,
            trip_field,
            delivery,
            None,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn record_multi_account_signal_if_epoch(
        &self,
        signal_key: &str,
        account_id: &str,
        request_key: &str,
        trip_code: &str,
        trip_field: &str,
        delivery: RequestDelivery,
        expected_epoch: Option<u64>,
    ) -> DriftInspection {
        let now = now_unix();
        let acct_key = {
            let trimmed = account_id.trim();
            if trimmed.is_empty() {
                "__anon__".to_owned()
            } else {
                trimmed.to_owned()
            }
        };
        let mut tripped_log: Option<(u64, String, String, UpstreamError)> = None;
        let mut distinct_accounts = 0usize;
        let mut distinct_requests = 0usize;
        {
            let mut st = self.state.lock();
            if expected_epoch.is_some_and(|exp| Self::account_epoch_locked(&st, account_id) != exp)
            {
                return DriftInspection::None;
            }
            let req_key = {
                let trimmed = request_key.trim();
                if trimmed.is_empty() {
                    st.obs_seq = st.obs_seq.saturating_add(1);
                    format!("__call_{}__", st.obs_seq)
                } else {
                    trimmed.to_owned()
                }
            };
            let bucket = st
                .drift_observations
                .entry(signal_key.to_owned())
                .or_default();
            bucket.retain(|_, ts| now.saturating_sub(*ts) <= DRIFT_OBSERVATION_WINDOW_SECS);
            if bucket.len() >= MAX_DRIFT_OBS_PER_SIGNAL
                && !bucket.contains_key(&(acct_key.clone(), req_key.clone()))
            {
                if let Some(oldest_k) = bucket
                    .iter()
                    .min_by_key(|(_, ts)| **ts)
                    .map(|(k, _)| k.clone())
                {
                    bucket.remove(&oldest_k);
                }
            }
            bucket.insert((acct_key, req_key), now);
            let independent = has_independent_multi_account_pair(bucket);
            if independent {
                tripped_log = Some(Self::trip_lane_locked(&mut st, trip_code, trip_field, delivery));
            } else {
                distinct_accounts = bucket
                    .keys()
                    .map(|(a, _)| a.as_str())
                    .collect::<BTreeSet<_>>()
                    .len();
                distinct_requests = bucket
                    .keys()
                    .map(|(_, r)| r.as_str())
                    .collect::<BTreeSet<_>>()
                    .len();
            }
        }
        if let Some((seq, safe_code, safe_field, err)) = tripped_log {
            tracing::error!(
                scope = GUARD_SCOPE,
                code = %safe_code,
                field = %safe_field,
                seq,
                "codex protocol guard tripped via multi-account confirmation; fail-closed until reset"
            );
            return DriftInspection::Tripped(err);
        }
        tracing::warn!(
            scope = GUARD_SCOPE,
            signal = signal_key,
            distinct_accounts,
            distinct_requests,
            threshold = MULTI_ACCOUNT_DRIFT_THRESHOLD,
            "codex observed drift signal below multi-account/multi-request latch threshold"
        );
        DriftInspection::BelowThreshold
    }
}

/// 为同一逻辑请求生成稳定去重键，使客户端重发同一请求体无法伪造“多独立逻辑请求”跨号锁池。
pub fn logical_request_key(session_scope: &str, model: &str, body: &str) -> String {
    let mut h = Sha256::new();
    h.update(session_scope.as_bytes());
    h.update(b"\0");
    h.update(model.as_bytes());
    h.update(b"\0");
    h.update(body.as_bytes());
    let digest = h.finalize();
    let mut hex = String::with_capacity(32);
    for b in &digest[..16] {
        use std::fmt::Write as _;
        let _ = write!(&mut hex, "{b:02x}");
    }
    hex
}

fn record_account_signal_locked(
    st: &mut GuardState,
    signal_key: &str,
    account_id: &str,
    now: i64,
) -> usize {
    let acct = if account_id.trim().is_empty() {
        "__anon__".to_owned()
    } else {
        account_id.trim().to_owned()
    };
    let bucket = st
        .account_signal_observations
        .entry(signal_key.to_owned())
        .or_default();
    bucket.retain(|_, ts| now.saturating_sub(*ts) <= DRIFT_OBSERVATION_WINDOW_SECS);
    if bucket.len() >= MAX_DRIFT_OBS_PER_SIGNAL && !bucket.contains_key(&acct) {
        if let Some(oldest) = bucket
            .iter()
            .min_by_key(|(_, ts)| **ts)
            .map(|(k, _)| k.clone())
        {
            bucket.remove(&oldest);
        }
    }
    bucket.insert(acct, now);
    bucket.len()
}

fn has_independent_multi_account_pair(bucket: &HashMap<(String, String), i64>) -> bool {
    let keys: Vec<(&str, &str)> = bucket
        .keys()
        .map(|(a, r)| (a.as_str(), r.as_str()))
        .collect();
    for i in 0..keys.len() {
        for j in (i + 1)..keys.len() {
            if keys[i].0 != keys[j].0 && keys[i].1 != keys[j].1 {
                return true;
            }
        }
    }
    false
}

#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct AccountsCheckResult {
    pub is_deactivated: bool,
    pub has_routing_override: bool,
    pub is_government_workspace: bool,
    pub target_missing: bool,
    pub inventory_complete: bool,
    pub has_accounts_collection: bool,
}

fn is_non_empty_routing_override(v: &Value) -> bool {
    match v {
        Value::Null => false,
        Value::String(s) => {
            let trimmed = s.trim();
            !trimmed.is_empty() && !trimmed.eq_ignore_ascii_case("NO_CONSTRAINT")
        }
        _ => true,
    }
}

/// 对齐官方 `backend-client/src/types.rs:188-191` 与 `workspace_routing.rs`：
/// 识别 `is_fedramp_compliant_workspace == true` 或非默认 `workspace_backend_origin`（如 `https://gov.chatgpt.com`
/// 或独立数据驻留域名；`null` / 空串 / `NO_CONSTRAINT` / `https://chatgpt.com` / `https://chat.openai.com` 为常规工作区）。
fn is_non_default_backend_origin(v: &Value) -> bool {
    let Some(raw) = v.as_str() else {
        return false;
    };
    let trimmed = raw.trim().trim_end_matches('/');
    if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("NO_CONSTRAINT") {
        return false;
    }
    !trimmed.eq_ignore_ascii_case("https://chatgpt.com")
        && !trimmed.eq_ignore_ascii_case("https://chat.openai.com")
}

/// 对齐官方 `0.178.0` `codex-rs/backend-client/src/types.rs:259-278`：
/// 线协议 JSON 不包含 `inventory_complete` 字段，需按 `accounts`（List / Map）与 `account_ordering`
/// 在客户端动态计算清点完整性：
/// - `List` 形态恒为 `true`；
/// - `Map` 形态要求 `account_ordering` 无重复、每条 Map 项具备非 `"default"` 的 `account_id` 且
///   `(key == "default" || key == id) && map.contains_key(id) && ordered.contains(id)`，且
///   `account_ordering` 每项均非 `"default"` 且存在于 `map`；
/// - 若显式出现 `"inventory_complete": false` 也尊重其为不完整。
fn compute_accounts_inventory_complete(val: &Value) -> bool {
    if val.get("inventory_complete").and_then(Value::as_bool) == Some(false) {
        return false;
    }
    let Some(accounts) = val.get("accounts") else {
        return false;
    };
    if accounts.is_array() {
        return true;
    }
    let Some(map) = accounts.as_object() else {
        return false;
    };
    let ordering: Vec<&str> = match val.get("account_ordering") {
        None | Some(Value::Null) => Vec::new(),
        Some(Value::Array(arr)) => {
            let mut out = Vec::with_capacity(arr.len());
            for item in arr {
                let Some(s) = item.as_str() else {
                    return false;
                };
                out.push(s);
            }
            out
        }
        Some(_) => return false,
    };
    let ordered: std::collections::HashSet<&str> = ordering.iter().copied().collect();
    if ordered.len() != ordering.len() {
        return false;
    }
    let map_ok = map.iter().all(|(key, entry)| {
        let id = entry
            .pointer("/account/account_id")
            .or_else(|| entry.get("account_id"))
            .or_else(|| entry.get("id"))
            .and_then(Value::as_str);
        let Some(id) = id else {
            return false;
        };
        (key == "default" || key == id)
            && id != "default"
            && map.contains_key(id)
            && ordered.contains(id)
    });
    let ordering_ok = ordering
        .iter()
        .all(|id| *id != "default" && map.contains_key(*id));
    map_ok && ordering_ok
}

/// 严格按 `chatgpt_account_id` 定位目标工作区（支持 map 键直接命中或 `"default"` 等键下的
/// `/account/account_id` 精确匹配；若 `target_id` 非空且在 `accounts`（含空 `{}`/`[]`）中未命中，
/// 标记 `target_missing`，绝不静默清除已有账号隔离）。
pub(crate) fn parse_accounts_check_value(
    chatgpt_account_id: &str,
    val: &Value,
) -> AccountsCheckResult {
    let mut out = AccountsCheckResult {
        inventory_complete: compute_accounts_inventory_complete(val),
        ..AccountsCheckResult::default()
    };
    if val.get("is_deactivated").and_then(Value::as_bool) == Some(true) {
        out.is_deactivated = true;
    }
    if val
        .get("account_routing_override")
        .is_some_and(is_non_empty_routing_override)
    {
        out.has_routing_override = true;
    }
    if val
        .get("is_fedramp_compliant_workspace")
        .and_then(Value::as_bool)
        == Some(true)
        || val
            .get("workspace_backend_origin")
            .is_some_and(is_non_default_backend_origin)
    {
        out.is_government_workspace = true;
    }
    let mut inspect_entry = |entry: &Value| {
        if entry
            .pointer("/account/is_deactivated")
            .and_then(Value::as_bool)
            == Some(true)
            || entry.get("is_deactivated").and_then(Value::as_bool) == Some(true)
        {
            out.is_deactivated = true;
        }
        if entry
            .pointer("/account/account_routing_override")
            .or_else(|| entry.get("account_routing_override"))
            .is_some_and(is_non_empty_routing_override)
        {
            out.has_routing_override = true;
        }
        if entry
            .pointer("/account/is_fedramp_compliant_workspace")
            .or_else(|| entry.get("is_fedramp_compliant_workspace"))
            .and_then(Value::as_bool)
            == Some(true)
            || entry
                .pointer("/account/workspace_backend_origin")
                .or_else(|| entry.get("workspace_backend_origin"))
                .is_some_and(is_non_default_backend_origin)
        {
            out.is_government_workspace = true;
        }
    };
    let target_id = chatgpt_account_id.trim();
    if let Some(accounts) = val.get("accounts") {
        if let Some(map) = accounts.as_object() {
            out.has_accounts_collection = true;
            if !target_id.is_empty() {
                if let Some(entry) = map.get(target_id) {
                    inspect_entry(entry);
                } else {
                    let mut matched_any = false;
                    for entry in map.values() {
                        let matched = entry.get("id").and_then(Value::as_str) == Some(target_id)
                            || entry.get("account_id").and_then(Value::as_str) == Some(target_id)
                            || entry.pointer("/account/account_id").and_then(Value::as_str)
                                == Some(target_id);
                        if matched {
                            matched_any = true;
                            inspect_entry(entry);
                        }
                    }
                    if !matched_any {
                        out.target_missing = true;
                    }
                }
            } else {
                for entry in map.values() {
                    inspect_entry(entry);
                }
            }
        } else if let Some(list) = accounts.as_array() {
            out.has_accounts_collection = true;
            if !target_id.is_empty() {
                let mut matched_any = false;
                for entry in list {
                    let matched = entry.get("id").and_then(Value::as_str) == Some(target_id)
                        || entry.get("account_id").and_then(Value::as_str) == Some(target_id)
                        || entry.pointer("/account/account_id").and_then(Value::as_str)
                            == Some(target_id);
                    if matched {
                        matched_any = true;
                        inspect_entry(entry);
                    }
                }
                if !matched_any {
                    out.target_missing = true;
                }
            } else {
                for entry in list {
                    inspect_entry(entry);
                }
            }
        }
    }
    out
}

/// 兼容官方 `codex/models` 的两种 `minimal_client_version` 形态：`"0.178.0"` 字符串与 `[0, 178, 0]` 三元数组。
pub(crate) fn parse_minimal_client_version(v: &Value) -> Option<((u64, u64, u64), String)> {
    if let Some(s) = v.as_str() {
        let triple = parse_semver_triple(s)?;
        return Some((triple, s.trim().to_owned()));
    }
    if let Some(arr) = v.as_array() {
        if arr.len() >= 2 && arr.len() <= 3 {
            let major = arr.first()?.as_u64()?;
            let minor = arr.get(1)?.as_u64()?;
            let patch = arr.get(2).and_then(Value::as_u64).unwrap_or(0);
            return Some(((major, minor, patch), format!("{major}.{minor}.{patch}")));
        }
    }
    None
}

pub(crate) fn parse_semver_triple(v: &str) -> Option<(u64, u64, u64)> {
    let core = v.trim().trim_start_matches('v').split(['-', '+']).next()?;
    let mut parts = core.split('.');
    Some((
        parts.next()?.parse().ok()?,
        parts.next()?.parse().ok()?,
        parts.next().unwrap_or("0").parse().ok()?,
    ))
}

fn extract_error_code(value: &Value) -> &str {
    fn nonempty_str(v: Option<&Value>) -> Option<&str> {
        v.and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
    }
    nonempty_str(value.get("error"))
        .or_else(|| nonempty_str(value.pointer("/error/code")))
        .or_else(|| nonempty_str(value.pointer("/response/error/code")))
        .or_else(|| nonempty_str(value.get("code")))
        .unwrap_or("")
}

fn extract_error_type(value: &Value) -> &str {
    fn nonempty_str(v: Option<&Value>) -> Option<&str> {
        v.and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
    }
    nonempty_str(value.pointer("/error/type"))
        .or_else(|| nonempty_str(value.pointer("/response/error/type")))
        .or_else(|| nonempty_str(value.get("type")))
        .unwrap_or("")
}

fn is_cloudflare_body(lower_body: &str) -> bool {
    lower_body.contains("cf-mitigated")
        || lower_body.contains("cf-ray")
        || lower_body.contains("just a moment")
        || lower_body.contains("cloudflare")
        || (lower_body.contains("<html") && lower_body.contains("challenge"))
}

fn is_permanent_account_code(code: &str) -> bool {
    matches!(
        code,
        "deactivated_workspace"
            | "account_deactivated"
            | "account_suspended"
            | "account_banned"
            | "organization_deactivated"
            | "workspace_deactivated"
            | "user_deactivated"
            | "subscription_inactive"
            | "billing_hard_limit_reached"
            | "insufficient_balance"
    )
}

fn has_dpop_only_www_authenticate(headers: &[(String, String)]) -> bool {
    for (k, v) in headers {
        if !k.eq_ignore_ascii_case("www-authenticate") {
            continue;
        }
        let low = v.to_ascii_lowercase();
        let has_bearer = low
            .split(|c: char| !c.is_ascii_alphanumeric())
            .any(|tok| tok == "bearer");
        let has_dpop = low
            .split(|c: char| !c.is_ascii_alphanumeric())
            .any(|tok| tok == "dpop")
            || EXPLICIT_DPOP_HEADER_NEEDLES
                .iter()
                .any(|needle| low.contains(needle));
        if has_dpop && !has_bearer {
            return true;
        }
    }
    false
}

fn extract_deprecation_notice(headers: &[(String, String)]) -> Option<String> {
    let mut parts = Vec::new();
    for (k, v) in headers {
        if k.eq_ignore_ascii_case("deprecation") || k.eq_ignore_ascii_case("sunset") {
            let trimmed = v.trim();
            if !trimmed.is_empty() {
                parts.push(format!("{}:{}", k.to_ascii_lowercase(), sanitize_token(trimmed)));
            }
        }
    }
    if parts.is_empty() {
        None
    } else {
        Some(parts.join(","))
    }
}

fn sanitize_token(raw: &str) -> String {
    let cleaned: String = raw
        .trim()
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | ':' | '-') {
                c
            } else {
                '_'
            }
        })
        .take(64)
        .collect();
    if cleaned.is_empty() {
        "unknown".to_owned()
    } else {
        cleaned
    }
}

fn format_guard_error(
    scope: &str,
    code: &str,
    field: &str,
    seq: u64,
    delivery: RequestDelivery,
) -> UpstreamError {
    let msg = format!(
        "guard_blocked: scope={} code={} field={} seq={}",
        sanitize_token(scope),
        sanitize_token(code),
        sanitize_token(field),
        seq
    );
    UpstreamError::new(UpstreamErrorKind::GuardBlocked, msg)
        .with_status(503)
        .with_delivery(delivery)
}

fn now_unix() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accounts_check_deactivated_and_routing_override_isolate_single_account_only() {
        let g = ProtocolGuard::new("0.178.0", false);
        let body = serde_json::json!({
            "accounts": {
                "ws-active": {"account": {"is_deactivated": false, "account_routing_override": null}},
                "ws-old": {"account": {"is_deactivated": true}}
            }
        })
        .to_string();
        // 关键回归：账号 A 关联的是 ws-active，其他旧工作区 ws-old 停用绝不能误封账号 A
        g.record_accounts_check("acct-a", "ws-active", 200, &[], body.as_bytes());
        assert!(g.check_before_send("acct-a", "gpt-6.3-astra").is_ok());

        // 账号 B 关联的是 ws-old -> 仅隔离账号 B，不影响账号 A，也不锁全局 lane
        g.record_accounts_check("acct-b", "ws-old", 200, &[], body.as_bytes());
        assert!(!g.is_tripped());
        assert!(g.check_before_send("acct-a", "gpt-6.3-astra").is_ok());
        let err = g
            .check_before_send("acct-b", "gpt-6.3-astra")
            .unwrap_err();
        assert_eq!(err.kind, UpstreamErrorKind::GuardBlocked);
        assert_eq!(err.status_code, Some(503));
        assert_eq!(err.delivery, RequestDelivery::NotSubmitted);
        assert!(err.message.contains("scope=account"));
        assert!(err.message.contains("code=account_deactivated"));

        // routing_override 隔离
        let body_ro = serde_json::json!({
            "accounts": {
                "ws-c": {"account": {"is_deactivated": false, "account_routing_override": "restricted_pool"}}
            }
        })
        .to_string();
        g.record_accounts_check("acct-c", "ws-c", 200, &[], body_ro.as_bytes());
        let err_c = g.check_before_send("acct-c", "gpt-6.3-astra").unwrap_err();
        assert!(err_c.message.contains("code=account_routing_override"));

        // 健康回包或换绑凭据清除隔离
        let body_ok = serde_json::json!({
            "accounts": {
                "ws-c": {"account": {"is_deactivated": false, "account_routing_override": null}}
            }
        })
        .to_string();
        g.record_accounts_check("acct-c", "ws-c", 200, &[], body_ok.as_bytes());
        assert!(g.check_before_send("acct-c", "gpt-6.3-astra").is_ok());
        g.clear_account("acct-b");
        assert!(g.check_before_send("acct-b", "gpt-6.3-astra").is_ok());
    }

    #[test]
    fn models_catalog_drift_isolates_account_model_immediately_and_promotes_on_two_accounts() {
        let g = ProtocolGuard::new("0.178.0", false);
        let body = serde_json::json!({
            "models": [
                {
                    "slug": "gpt-6.3-astra",
                    "minimal_client_version": "0.180.0",
                    "use_responses_lite": true,
                    "default_reasoning_summary": "none",
                    "tool_mode": "code_mode_only"
                },
                {
                    "slug": "gpt-6.2-sol",
                    "minimal_client_version": "0.178.0",
                    "use_responses_lite": true,
                    "default_reasoning_summary": "none",
                    "tool_mode": "code_mode_only"
                }
            ]
        })
        .to_string();

        // 单号命中：acct-1 的 gpt-6.3-astra 立即被拦截（单号灰度直接保护），但不影响 acct-2 或 gpt-6.2-sol
        g.record_models_catalog("acct-1", "0.178.0", 200, &[], Some("W/\"e1\""), body.as_bytes());
        let err1 = g.check_before_send("acct-1", "gpt-6.3-astra").unwrap_err();
        assert_eq!(err1.kind, UpstreamErrorKind::GuardBlocked);
        assert!(err1.message.contains("scope=model"));
        assert!(err1.message.contains("code=minimal_client_version_drift"));
        assert!(g.check_before_send("acct-1", "gpt-6.2-sol").is_ok());
        assert!(g.check_before_send("acct-2", "gpt-6.3-astra").is_ok());

        // 第 2 个独立账号确认同一模型漂移 -> 升级为全池模型级封锁（连 acct-3 也被拦截）
        g.record_models_catalog("acct-2", "0.178.0", 200, &[], Some("W/\"e1\""), body.as_bytes());
        let err3 = g.check_before_send("acct-3", "gpt-6.3-astra").unwrap_err();
        assert_eq!(err3.kind, UpstreamErrorKind::GuardBlocked);
        assert!(err3.message.contains("scope=model"));
        assert!(g.check_before_send("acct-3", "gpt-6.2-sol").is_ok());
        assert!(!g.is_tripped());
    }

    #[test]
    fn models_catalog_detects_responses_lite_access_program_and_tool_mode_flips_without_summary_false_positive() {
        let g = ProtocolGuard::new("0.178.0", true);
        let body = serde_json::json!({
            "models": [
                {
                    "slug": "gpt-6.3-astra",
                    "use_responses_lite": false
                },
                {
                    "slug": "gpt-6.2-sol",
                    "use_responses_lite": true,
                    "available_access_programs": {"cyber": ["trusted_access"]}
                },
                {
                    "slug": "gpt-6.1-sol",
                    "use_responses_lite": true,
                    "tool_mode": "legacy_function_only"
                },
                {
                    // 线上 codex-tui 实包常见形态：supports_reasoning_summaries=true + default_reasoning_summary="none"
                    // 绝不能误触发 reasoning_summary_drift
                    "slug": "gpt-6.2-astra",
                    "use_responses_lite": true,
                    "supports_reasoning_summaries": true,
                    "default_reasoning_summary": "none",
                    "tool_mode": "code_mode_only"
                }
            ]
        })
        .to_string();
        g.record_models_catalog("acct-1", "0.178.0", 200, &[], None, body.as_bytes());
        assert!(g
            .check_before_send("acct-any", "gpt-6.3-astra")
            .unwrap_err()
            .message
            .contains("code=responses_lite_drift"));
        assert!(g
            .check_before_send("acct-any", "gpt-6.2-sol")
            .unwrap_err()
            .message
            .contains("code=access_program_drift"));
        assert!(g
            .check_before_send("acct-any", "gpt-6.1-sol")
            .unwrap_err()
            .message
            .contains("code=tool_mode_drift"));
        assert!(
            g.check_before_send("acct-1", "gpt-6.2-astra").is_ok(),
            "codex-tui supports_reasoning_summaries=true 不得误报漂移"
        );
        // responsesapi.websocket_timing 为官方正常事件，不得记为 unknown SSE
        g.observe_sse_event_type("responsesapi.websocket_timing");
        assert!(g.snapshot()["unknown_sse_observed"].as_array().unwrap().is_empty());
    }

    #[test]
    fn multi_account_multi_request_window_blocks_single_request_poisoning() {
        let g = ProtocolGuard::new("0.178.0", false);
        let body = br#"{"error":{"code":"unsupported_client_version","message":"Please upgrade"}}"#;
        let same_req = logical_request_key("scope1", "gpt-6.3-astra", r#"{"input":[]}"#);

        // 同一逻辑请求换号重试绝不能触发全局锁存
        assert!(matches!(
            g.inspect_http_error_for_request(400, body, RequestDelivery::NotSubmitted, "acct-1", &same_req),
            DriftInspection::BelowThreshold
        ));
        assert!(matches!(
            g.inspect_http_error_for_request(400, body, RequestDelivery::NotSubmitted, "acct-2", &same_req),
            DriftInspection::BelowThreshold
        ));
        assert!(!g.is_tripped());

        // 自由文本 400（无结构化白名单 code）绝不命中守卫
        let dirty_400 = br#"{"error":{"code":"invalid_request_error","message":"client version is no longer supported"}}"#;
        assert!(matches!(
            g.inspect_http_error_for_request(400, dirty_400, RequestDelivery::NotSubmitted, "acct-3", "req-x"),
            DriftInspection::None
        ));

        // 独立账号 + 独立逻辑请求 -> 原子锁存全通道
        let req2 = logical_request_key("scope2", "gpt-6.3-astra", r#"{"input":[{"text":"hi"}]}"#);
        let res = g.inspect_http_error_for_request(
            400,
            body,
            RequestDelivery::NotSubmitted,
            "acct-2",
            &req2,
        );
        let DriftInspection::Tripped(err) = res else {
            panic!("expected Tripped");
        };
        assert_eq!(err.kind, UpstreamErrorKind::GuardBlocked);
        assert_eq!(err.delivery, RequestDelivery::NotSubmitted);
        assert!(err.message.contains("scope=codex"));
        assert!(g.is_tripped());
    }

    #[test]
    fn oauth_dpop_token_type_usage_drift_and_cas_reset() {
        let g = ProtocolGuard::new("0.178.0", false);
        // 1. OAuth DPoP header 立即锁存
        let res = g.inspect_oauth_refresh_error(
            401,
            &[("www-authenticate".to_owned(), "DPoP error=\"use_dpop_nonce\"".to_owned())],
            b"{}",
            "acct-1",
        );
        assert!(matches!(res, DriftInspection::Tripped(_)));
        let seq1 = g.snapshot()["seq"].as_u64().unwrap();
        assert_eq!(g.reset_if_seq(Some(seq1 + 1)), Err(seq1));
        assert!(g.is_tripped());
        assert_eq!(g.reset_if_seq(Some(seq1)), Ok(seq1));
        assert!(!g.is_tripped());

        // 2. OAuth token_type != Bearer 立即锁存
        let err = g
            .inspect_oauth_token_type(&serde_json::json!({"token_type": "DPoP"}))
            .unwrap_err();
        assert_eq!(err.kind, UpstreamErrorKind::GuardBlocked);
        assert_eq!(err.delivery, RequestDelivery::NotSubmitted);
        g.reset();

        // 3. response.completed 有输出但空 usage={} -> Submitted 锁存
        let err_u = g
            .inspect_completed_usage(true, r#"{"type":"response.completed","response":{"usage":{}}}"#)
            .unwrap_err();
        assert_eq!(err_u.kind, UpstreamErrorKind::GuardBlocked);
        assert_eq!(err_u.delivery, RequestDelivery::Submitted);
        assert!(err_u.message.contains("code=usage_schema_drift"));
    }

    #[test]
    fn preserves_cloudflare_403_permanent_account_403_and_model_not_found_404() {
        let g = ProtocolGuard::new("0.178.0", false);
        assert!(matches!(
            g.inspect_http_error_for_request(
                403,
                b"<html>Just a moment... cloudflare attestation</html>",
                RequestDelivery::NotSubmitted,
                "a1",
                "r1"
            ),
            DriftInspection::None
        ));
        assert!(matches!(
            g.inspect_http_error_for_request(
                403,
                br#"{"error":{"code":"deactivated_workspace","message":"attestation"}}"#,
                RequestDelivery::NotSubmitted,
                "a1",
                "r1"
            ),
            DriftInspection::None
        ));
        assert!(matches!(
            g.inspect_http_error_for_request(
                404,
                br#"{"error":{"code":"model_not_found","message":"route not found"}}"#,
                RequestDelivery::NotSubmitted,
                "a1",
                "r1"
            ),
            DriftInspection::None
        ));
    }

    #[test]
    fn slice2_b12_revocation_wave_and_accounts_check_list_shape() {
        let g = ProtocolGuard::new("0.178.0", false);
        let revoked_body = br#"{"error":{"type":"authentication_error","code":"token_revoked","message":"session revoked"}}"#;
        let invalidated_body = br#"{"error":{"code":"refresh_token_invalidated","message":"invalidated"}}"#;

        // 单号（即便重复触发 2 次）绝不触发多号熔断，保留单号 TokenInvalid 语义
        assert!(matches!(
            g.inspect_http_error_for_request(
                401,
                revoked_body,
                RequestDelivery::NotSubmitted,
                "acct-a",
                "req-1"
            ),
            DriftInspection::BelowThreshold
        ));
        assert!(!g.is_tripped());
        assert!(matches!(
            g.inspect_oauth_refresh_error(401, &[], invalidated_body, "acct-a"),
            DriftInspection::None
        ));
        assert!(!g.is_tripped(), "同一账号两次吊销不得误锁整池");

        // 第 2 个不同账号在窗口内命中 token_revoked / refresh_token_invalidated -> 触发 auth_revocation_wave 锁池
        let tripped = g.inspect_oauth_refresh_error(401, &[], invalidated_body, "acct-b");
        match tripped {
            DriftInspection::Tripped(err) => {
                assert_eq!(err.kind, UpstreamErrorKind::GuardBlocked);
                assert!(err.message.contains("code=auth_revocation_wave"), "{err:?}");
            }
            other => panic!("两个不同账号触发吊销波必须熔断 Codex 通道，实际={other:?}"),
        }
        assert!(g.is_tripped());

        // B12：`wham/accounts/check` 的 `accounts` 数组（RawAccounts::List）形态同样能精准识别停用与路由覆写
        let list_payload = serde_json::json!({
            "accounts": [
                {
                    "id": "ws-other",
                    "plan_type": "plus",
                    "is_deactivated": false
                },
                {
                    "id": "ws-target",
                    "plan_type": "plus",
                    "is_deactivated": true,
                    "account_routing_override": {"tier": "restricted"}
                }
            ]
        });
        let target_res = parse_accounts_check_value("ws-target", &list_payload);
        assert!(target_res.is_deactivated);
        assert!(target_res.has_routing_override);

        let other_res = parse_accounts_check_value("ws-other", &list_payload);
        assert!(!other_res.is_deactivated);
        assert!(!other_res.has_routing_override);
    }

    #[test]
    fn round1_accounts_check_default_key_no_constraint_and_array_minimal_client_version() {
        // 1) map 下 "default" 键内嵌 /account/account_id 必须精准命中，且空串 / NO_CONSTRAINT 不得误报路由覆写
        let map_payload = serde_json::json!({
            "accounts": {
                "default": {
                    "account": {
                        "account_id": "ws-default-1",
                        "is_deactivated": true,
                        "account_routing_override": "NO_CONSTRAINT"
                    }
                }
            }
        });
        let hit = parse_accounts_check_value("ws-default-1", &map_payload);
        assert!(hit.is_deactivated);
        assert!(!hit.has_routing_override);
        assert!(!hit.target_missing);

        // 目标不在非空 accounts 集合中 -> target_missing = true，绝不静默清除已有隔离
        let miss = parse_accounts_check_value("ws-deleted-2", &map_payload);
        assert!(miss.target_missing);
        let g = ProtocolGuard::new("0.178.0", false);
        g.block_account("acct-del", "account_deactivated", "is_deactivated");
        assert!(!g.record_accounts_check(
            "acct-del",
            "ws-deleted-2",
            200,
            &[],
            map_payload.to_string().as_bytes()
        ));
        assert!(g.check_before_send("acct-del", "gpt-5.4").is_err());

        // 空串 account_routing_override 不得误报
        let empty_override = serde_json::json!({
            "accounts": [{"id": "ws-ok", "is_deactivated": false, "account_routing_override": "   "}]
        });
        let ok_res = parse_accounts_check_value("ws-ok", &empty_override);
        assert!(!ok_res.has_routing_override);

        // 2) minimal_client_version 数组形态 [0, 179, 0] 与缺失 use_responses_lite 均须触发漂移隔离
        let g2 = ProtocolGuard::new("0.178.0", false);
        let models_body = serde_json::json!({
            "models": [
                {"slug": "gpt-5.4", "minimal_client_version": [0, 179, 0]},
                {"slug": "gpt-5.6-sol", "minimal_client_version": "0.178.0"}
            ]
        })
        .to_string();
        g2.record_models_catalog("acct-arr", "0.178.0", 200, &[], None, models_body.as_bytes());
        assert!(
            g2.check_before_send("acct-arr", "gpt-5.4").is_err(),
            "数组形态 [0, 179, 0] 必须触发 minimal_client_version 隔离"
        );
        assert!(
            g2.check_before_send("acct-arr", "gpt-5.6-sol").is_err(),
            "gpt-5.6-sol 省略 use_responses_lite（即 false）与基线 true 冲突，必须触发隔离"
        );

        // 3) Round 2/3: 按官方 types.rs:259-278 动态计算 inventory_complete：
        //    - 完整清点（含完整 Map+ordering / List / 空 {} / 空 []）下目标工作区缺失必须隔离账号并拦截控制面；
        //    - 不完整清点（缺 account_ordering 的 legacy Map）下返回 false 但不误隔离健康新号；
        //    - FedRAMP / 非默认 workspace_backend_origin 触发单号隔离，而 NO_CONSTRAINT / https://chatgpt.com 放行。
        let complete_map = serde_json::json!({
            "accounts": {
                "ws-default-1": {
                    "account": {
                        "account_id": "ws-default-1",
                        "is_deactivated": false
                    }
                }
            },
            "account_ordering": ["ws-default-1"]
        });
        let g3 = ProtocolGuard::new("0.178.0", false);
        assert!(!g3.record_accounts_check(
            "acct-missing-new",
            "ws-gone",
            200,
            &[],
            complete_map.to_string().as_bytes()
        ));
        assert!(
            g3.check_account_before_send("acct-missing-new").is_err(),
            "完整清点下目标工作区缺失必须隔离该账号并拦截控制面出站"
        );
        // 空 accounts: {} 与 [] 在目标 ID 非空时同样判定 target_missing + inventory_complete = true，绝不静默放行/清除旧隔离
        let g_empty = ProtocolGuard::new("0.178.0", false);
        g_empty.block_account("acct-was-blocked", "account_deactivated", "is_deactivated");
        assert!(!g_empty.record_accounts_check(
            "acct-was-blocked",
            "ws-target",
            200,
            &[],
            br#"{"accounts":{}}"#
        ));
        assert!(g_empty.check_account_before_send("acct-was-blocked").is_err());
        assert!(!g_empty.record_accounts_check(
            "acct-empty-list",
            "ws-target",
            200,
            &[],
            br#"{"accounts":[]}"#
        ));
        assert!(g_empty.check_account_before_send("acct-empty-list").is_err());

        // 不完整清点（仅 default 键且缺少 account_ordering）不误隔离原本未隔离的新账号
        let g_inc = ProtocolGuard::new("0.178.0", false);
        assert!(!g_inc.record_accounts_check(
            "acct-incomplete",
            "ws-missing",
            200,
            &[],
            map_payload.to_string().as_bytes()
        ));
        assert!(
            g_inc.check_account_before_send("acct-incomplete").is_ok(),
            "legacy Map 缺少 account_ordering 时 inventory_complete=false，不得误隔离新账号"
        );

        // FedRAMP / 非默认 workspace_backend_origin 触发单号隔离；NO_CONSTRAINT 与 https://chatgpt.com 不误杀
        let gov_payload = serde_json::json!({
            "accounts": [
                {"id": "ws-gov", "workspace_backend_origin": "https://gov.chatgpt.com", "account_routing_override": "NO_CONSTRAINT"},
                {"id": "ws-fedramp", "is_fedramp_compliant_workspace": true},
                {"id": "ws-std", "workspace_backend_origin": "https://chatgpt.com", "account_routing_override": "NO_CONSTRAINT"},
                {"id": "ws-noc", "workspace_backend_origin": "NO_CONSTRAINT", "account_routing_override": "NO_CONSTRAINT"}
            ]
        });
        assert!(parse_accounts_check_value("ws-gov", &gov_payload).is_government_workspace);
        assert!(parse_accounts_check_value("ws-fedramp", &gov_payload).is_government_workspace);
        assert!(!parse_accounts_check_value("ws-std", &gov_payload).is_government_workspace);
        assert!(!parse_accounts_check_value("ws-noc", &gov_payload).is_government_workspace);
        let g_gov = ProtocolGuard::new("0.178.0", false);
        assert!(!g_gov.record_accounts_check(
            "acct-gov",
            "ws-gov",
            200,
            &[],
            gov_payload.to_string().as_bytes()
        ));
        assert!(g_gov.check_account_before_send("acct-gov").is_err());

        // 空白 error/type 字段不短路，且大小写不敏感匹配结构化错误码
        assert_eq!(
            extract_error_code(&serde_json::json!({"error": "  ", "code": "token_revoked"})),
            "token_revoked"
        );
        assert_eq!(
            extract_error_type(&serde_json::json!({"error": {"type": "   "}, "type": "TOKEN_REVOKED"})),
            "TOKEN_REVOKED"
        );
    }

    #[test]
    fn round4_slice2_guard_atomic_epoch_and_missing_accounts_or_dirty_ordering() {
        // 1) P1-2: clear_account 递增单号代际，旧代际 record_accounts_check_if_epoch / record_models_catalog_if_epoch 原子拒写
        let g = ProtocolGuard::new("0.178.0", false);
        let ep0 = g.account_epoch("acct-ep");
        g.clear_account("acct-ep");
        let ep1 = g.account_epoch("acct-ep");
        assert!(ep1 > ep0);

        let deact = br#"{"accounts":{"ws":{"account":{"account_id":"ws","is_deactivated":true}}},"account_ordering":["ws"]}"#;
        assert_eq!(
            g.record_accounts_check_if_epoch("acct-ep", "ws", 200, &[], deact, Some(ep0)),
            AccountsCheckOutcome::StaleEpoch
        );
        assert!(
            g.check_account_before_send("acct-ep").is_ok(),
            "旧代际 is_deactivated 绝不得锁住 clear_account 后的新账号"
        );

        let bad_models = br#"{"models":[{"slug":"gpt-6.3-astra","minimal_client_version":"0.199.0","use_responses_lite":true}]}"#;
        g.record_models_catalog_if_epoch(
            "acct-ep",
            "0.178.0",
            200,
            &[],
            Some("W/\"old\""),
            bad_models,
            Some(ep0),
        );
        assert!(
            g.check_before_send("acct-ep", "gpt-6.3-astra").is_ok(),
            "旧代际 codex/models 漂移绝不得锁住 clear_account 后的新账号"
        );

        // 2) P2-1: 缺失/null/非集合 accounts（如 200 {}）不得视为健康，也不得清除既有账号隔离
        let g2 = ProtocolGuard::new("0.178.0", false);
        g2.block_account("acct-bad", "account_deactivated", "is_deactivated");
        for bad_body in [
            b"{}".as_slice(),
            br#"{"accounts":null}"#.as_slice(),
            br#"{"accounts":"not-a-collection"}"#.as_slice(),
        ] {
            assert!(
                !g2.record_accounts_check("acct-bad", "ws-1", 200, &[], bad_body),
                "缺失或非法 accounts 响应不得判定健康"
            );
            assert!(
                g2.check_account_before_send("acct-bad").is_err(),
                "缺失或非法 accounts 响应不得清除已有单号隔离"
            );
        }

        // 3) P2-1: account_ordering 含非字符串元素或非数组时 inventory_complete 必须为 false
        let dirty_order_elem = serde_json::json!({
            "accounts": {
                "ws-1": {"account": {"account_id": "ws-1"}}
            },
            "account_ordering": ["ws-1", 123]
        });
        assert!(!compute_accounts_inventory_complete(&dirty_order_elem));
        let dirty_order_type = serde_json::json!({
            "accounts": {
                "ws-1": {"account": {"account_id": "ws-1"}}
            },
            "account_ordering": "ws-1"
        });
        assert!(!compute_accounts_inventory_complete(&dirty_order_type));
    }
}
