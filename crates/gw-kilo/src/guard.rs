//! Kilo (`gw-kilo`) 运行时三层 fail-closed 协议守卫。
//!
//! 严格对齐 `gw-codex` 与 `gw-google-plan` 的三层隔离与多号滑动窗口防误锁架构：
//! 1. `scope=account`（单号隔离，绝不连坐全池）：
//!    - 观测到 `response.completed.usage.is_byok == Some(false)` 或 `cost > 0.0`（BYOK 订阅漏退费护栏！）；
//!    - `/api/v1/models` 确认该号无任何 `hasUserByokAvailable == true` 模型（ChatGPT BYOK 解绑）；
//!    - `/introspect` 返回 `active == false`；
//! 2. `scope=model`（模型级隔离）：
//!    - `/api/v1/models` 观测到某已路由模型 `ai_sdk_provider != "openai"` 或 `hasUserByokAvailable` 漂移：
//!      单号立即隔离 `(account, model)`，10 分钟滑窗内 `>= 2` 不同账号确认（或 `KILO_STRICT_CONTROL_PLANE=1`）升级为全池模型封锁；
//! 3. `scope=kilo`（全通道 fail-closed）：
//!    - HTTP `405` / `410` / `426` / 显式路由移除 `404` / 严格结构化 `400` 客户端版本拒绝码（绝不对 400 自由文本做子串匹配！）/
//!      排除 Enkrypt 护栏后的 `403` 客户端版本或 DPoP 协议拒绝，在 10 分钟滑窗内由 `>= 2` 不同账号且 `>= 2` 不同逻辑请求交叉确认后原子锁池；
//!    - OAuth 强契约破坏（`token_type != Bearer`、下游 AT 突然出现 `cnf` 声明、`invalid_client`/`unsupported_grant_type`）；
//!    - 已产出正文/工具输出但 `response.completed` `usage` 缺失或空 `{}`；
//! - **明确排除**：Enkrypt 输入护栏拒答与模型内容安全拒答只走 `ContentFiltered` / `refusal_guard`，绝不触发协议锁。

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::time::{SystemTime, UNIX_EPOCH};

use gw_core::error::{RequestDelivery, UpstreamError, UpstreamErrorKind};
use parking_lot::Mutex;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

pub const GUARD_SCOPE: &str = "kilo";
pub const ACCOUNT_GUARD_SCOPE: &str = "account";
pub const MODEL_GUARD_SCOPE: &str = "model";

pub const DRIFT_OBSERVATION_WINDOW_SECS: i64 = 600;
pub const MULTI_ACCOUNT_DRIFT_THRESHOLD: usize = 2;

const MAX_DRIFT_OBS_PER_SIGNAL: usize = 256;
const MAX_SIGNAL_KEYS: usize = 256;
const MAX_RECORDED_UNKNOWN_SSE: usize = 64;

/// 发起上游 I/O 前捕获的守卫代际快照（用于阻断在途旧请求在 `clear_account` / `reset_if_seq` 后反写，H4 修复）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GuardEpochs {
    pub global_epoch: u64,
    pub account_epoch: u64,
}

/// 仅对 HTTP 400 认可的结构化错误码白名单（严禁对 400 自由文本做子串匹配，防客户端输入注入锁池）。
const HTTP_400_STRUCTURED_DRIFT_CODES: &[&str] = &[
    "unsupported_client_version",
    "client_version_unsupported",
    "outdated_client",
    "upgrade_required",
    "deprecated_client",
    "invalid_client_version",
];

/// HTTP 403（已排除 Enkrypt 内容拒答与账号级权限问题后）认可的协议/客户端漂移关键词。
const HTTP_403_DRIFT_NEEDLES: &[&str] = &[
    "unsupported_client_version",
    "client_version_unsupported",
    "outdated_client",
    "upgrade_required",
    "minimum client version",
    "client version is no longer supported",
    "upgrade your client",
    "dpop required",
    "dpop_required",
    "proof-of-possession",
];

const HTTP_404_ROUTE_REMOVAL_NEEDLES: &[&str] = &[
    "route not found",
    "endpoint not found",
    "endpoint removed",
    "cannot post /api/v1/responses",
    "cannot get /api/v1/models",
    "404 page not found",
];

const KNOWN_SSE_EVENT_TYPES: &[&str] = &[
    "",
    "response.created",
    "response.queued",
    "response.in_progress",
    "response.completed",
    "response.incomplete",
    "response.failed",
    "response.output_item.added",
    "response.output_item.done",
    "response.content_part.added",
    "response.content_part.done",
    "response.output_text.delta",
    "response.output_text.done",
    "response.output_text.annotation.added",
    "response.refusal.delta",
    "response.refusal.done",
    "response.function_call_arguments.delta",
    "response.function_call_arguments.done",
    "response.reasoning_summary_part.added",
    "response.reasoning_summary_part.done",
    "response.reasoning_summary_text.delta",
    "response.reasoning_summary_text.done",
    "response.reasoning_summary.delta",
    "response.reasoning_summary.done",
    "response.reasoning_text.delta",
    "response.reasoning_text.done",
    "error",
    "keepalive",
    "ping",
];

#[derive(Debug)]
pub enum DriftInspection {
    None,
    BelowThreshold,
    Tripped(Box<UpstreamError>),
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct BlockEntry {
    code: String,
    field: String,
    tripped_at: i64,
    seq: u64,
}

#[derive(Debug, Clone)]
struct GuardState {
    tripped: bool,
    code: String,
    field: String,
    tripped_at: i64,
    seq: u64,
    global_reset_epoch: u64,
    account_epochs: HashMap<String, u64>,
    pinned_client: String,
    strict_control_plane: bool,
    account_blocks: BTreeMap<String, BlockEntry>,
    account_model_blocks: BTreeMap<(String, String), BlockEntry>,
    model_blocks: BTreeMap<String, BlockEntry>,
    drift_observations: HashMap<String, HashMap<(String, String), i64>>,
    account_signal_observations: HashMap<String, HashMap<String, i64>>,
    seen_unknown_sse: BTreeSet<String>,
    pending_block_notifications: Vec<(String, UpstreamError)>,
}

const MAX_PENDING_BLOCK_NOTIFICATIONS: usize = 256;

/// 线程安全的 Kilo 三层 fail-closed 协议守卫。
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
                global_reset_epoch: 0,
                account_epochs: HashMap::new(),
                pinned_client: pinned_client.into(),
                strict_control_plane,
                account_blocks: BTreeMap::new(),
                account_model_blocks: BTreeMap::new(),
                model_blocks: BTreeMap::new(),
                drift_observations: HashMap::new(),
                account_signal_observations: HashMap::new(),
                seen_unknown_sse: BTreeSet::new(),
                pending_block_notifications: Vec::new(),
            }),
        }
    }

    pub fn from_env(pinned_client: impl Into<String>) -> Self {
        let strict = std::env::var("KILO_STRICT_CONTROL_PLANE")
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

    pub fn is_account_blocked(&self, account_id: &str) -> bool {
        self.state.lock().account_blocks.contains_key(account_id)
    }

    /// 发起上游 I/O 前捕获全局与账号守卫代际（H4 修复）。
    pub fn capture_epochs(&self, account_id: &str) -> GuardEpochs {
        let st = self.state.lock();
        GuardEpochs {
            global_epoch: st.global_reset_epoch,
            account_epoch: st.account_epochs.get(account_id).copied().unwrap_or(0),
        }
    }

    pub fn account_epochs_match(&self, account_id: &str, expected: GuardEpochs) -> bool {
        let st = self.state.lock();
        st.global_reset_epoch == expected.global_epoch
            && st.account_epochs.get(account_id).copied().unwrap_or(0) == expected.account_epoch
    }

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

    pub fn check_before_send(&self, account_id: &str, model: &str) -> Result<(), UpstreamError> {
        let model_key = crate::models::canonical_public_model_id(model);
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

    /// 立即锁存全通道守卫。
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
            "kilo protocol guard tripped; fail-closed until reset"
        );
        err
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

    /// 立即单号隔离（如 `is_byok != true` / `cost > 0` / BYOK 解绑 / `/introspect active=false`），绝不锁全池。
    pub fn block_account(
        &self,
        account_id: &str,
        code: &str,
        field: &str,
        delivery: RequestDelivery,
    ) -> UpstreamError {
        self.block_account_if_epoch(account_id, code, field, delivery, None)
            .unwrap_or_else(|| format_guard_error(ACCOUNT_GUARD_SCOPE, code, field, 0, delivery))
    }

    /// 带代际校验的原子单号隔离（H4 修复）：若请求在途期间管理员已执行 `clear_account` / `reset_if_seq`，
    /// 则忽略迟到结论并返回 `None`。
    pub fn block_account_if_epoch(
        &self,
        account_id: &str,
        code: &str,
        field: &str,
        delivery: RequestDelivery,
        expected: Option<GuardEpochs>,
    ) -> Option<UpstreamError> {
        let safe_code = sanitize_token(code);
        let safe_field = sanitize_token(field);
        let (seq, err) = {
            let mut st = self.state.lock();
            if let Some(exp) = expected {
                let cur_acct = st.account_epochs.get(account_id).copied().unwrap_or(0);
                if st.global_reset_epoch != exp.global_epoch || cur_acct != exp.account_epoch {
                    return None;
                }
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
            let err = format_guard_error(
                ACCOUNT_GUARD_SCOPE,
                &safe_code,
                &safe_field,
                seq,
                delivery,
            );
            if st.pending_block_notifications.len() >= MAX_PENDING_BLOCK_NOTIFICATIONS {
                st.pending_block_notifications.remove(0);
            }
            st.pending_block_notifications
                .push((account_id.to_owned(), err.clone()));
            (seq, err)
        };
        tracing::error!(
            scope = ACCOUNT_GUARD_SCOPE,
            account = %account_id,
            code = %safe_code,
            field = %safe_field,
            seq,
            "kilo account protocol guard tripped; account isolated fail-closed"
        );
        Some(err)
    }

    /// 取出待上报至 worker 告警管线（邮件/Qmsg/Webhook）的静默单号隔离事件（清空语义）。
    pub fn drain_block_notifications(&self) -> Vec<(String, UpstreamError)> {
        let mut st = self.state.lock();
        std::mem::take(&mut st.pending_block_notifications)
    }

    /// 模型级漂移隔离：单号立即隔离 `(account, model)`，10 分钟内 `>=2` 不同账号确认（或严格模式）升级为全池模型封锁。
    pub fn record_model_drift(&self, account_id: &str, model: &str, code: &str, field: &str) {
        self.record_model_drift_if_epoch(account_id, model, code, field, None);
    }

    pub fn record_model_drift_if_epoch(
        &self,
        account_id: &str,
        model: &str,
        code: &str,
        field: &str,
        expected: Option<GuardEpochs>,
    ) {
        let model_key = crate::models::canonical_public_model_id(model);
        let safe_code = sanitize_token(code);
        let safe_field = sanitize_token(field);
        let now = now_unix();

        let mut st = self.state.lock();
        if let Some(exp) = expected {
            let cur_acct = st.account_epochs.get(account_id).copied().unwrap_or(0);
            if st.global_reset_epoch != exp.global_epoch || cur_acct != exp.account_epoch {
                return;
            }
        }
        st.seq = st.seq.saturating_add(1);
        let seq = st.seq;
        let entry = BlockEntry {
            code: safe_code.clone(),
            field: safe_field.clone(),
            tripped_at: now,
            seq,
        };
        st.account_model_blocks
            .insert((account_id.to_owned(), model_key.clone()), entry.clone());

        let sig_key = format!("model:{model_key}:{safe_code}");
        let strict = st.strict_control_plane;
        if st.account_signal_observations.len() >= MAX_SIGNAL_KEYS
            && !st.account_signal_observations.contains_key(&sig_key)
        {
            st.account_signal_observations.retain(|_, m| {
                m.retain(|_, ts| now.saturating_sub(*ts) <= DRIFT_OBSERVATION_WINDOW_SECS);
                !m.is_empty()
            });
        }
        let obs = st.account_signal_observations.entry(sig_key).or_default();
        obs.retain(|_, ts| now.saturating_sub(*ts) <= DRIFT_OBSERVATION_WINDOW_SECS);
        if obs.len() >= MAX_DRIFT_OBS_PER_SIGNAL {
            if let Some(oldest) = obs.iter().min_by_key(|(_, ts)| *ts).map(|(k, _)| k.clone()) {
                obs.remove(&oldest);
            }
        }
        obs.insert(account_id.to_owned(), now);
        let obs_count = obs.len();
        if strict || obs_count >= MULTI_ACCOUNT_DRIFT_THRESHOLD {
            st.model_blocks.insert(model_key, entry);
        }
    }

    /// 审查推理或控制面 HTTP 非 200 响应是否命中协议/客户端漂移信号。
    ///
    /// - 严格排除 Enkrypt 输入护栏拒答与普通 401/429/5xx；
    /// - 400 仅看结构化 `error.code` / `error.type` 白名单，绝不扫自由文本；
    /// - 命中漂移时在 10 分钟滑窗内要求 `>= 2` 不同账号且 `>= 2` 不同逻辑请求交叉确认后才锁全池。
    pub fn inspect_http_error(
        &self,
        account_id: &str,
        request_key: &str,
        status: u16,
        headers: &[(String, String)],
        body: &[u8],
        delivery: RequestDelivery,
    ) -> DriftInspection {
        self.inspect_http_error_if_epoch(account_id, request_key, status, headers, body, delivery, None)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn inspect_http_error_if_epoch(
        &self,
        account_id: &str,
        request_key: &str,
        status: u16,
        headers: &[(String, String)],
        body: &[u8],
        delivery: RequestDelivery,
        expected: Option<GuardEpochs>,
    ) -> DriftInspection {
        let body_str = std::str::from_utf8(body).unwrap_or("");
        if is_enkrypt_guardrail_rejection(status, body_str) {
            return DriftInspection::None;
        }
        let signal: Option<(&str, &str)> = match status {
            405 | 410 | 426 => Some(("http_protocol_deprecated", "status")),
            404 => {
                let lower = body_str.to_ascii_lowercase();
                if HTTP_404_ROUTE_REMOVAL_NEEDLES
                    .iter()
                    .any(|n| lower.contains(n))
                {
                    Some(("http_404_route_removed", "endpoint"))
                } else {
                    None
                }
            }
            400 => {
                let structured = extract_structured_error_codes(body_str);
                if structured
                    .iter()
                    .any(|c| HTTP_400_STRUCTURED_DRIFT_CODES.contains(&c.as_str()))
                {
                    Some(("http_400_client_version_drift", "error_code"))
                } else {
                    None
                }
            }
            403 => {
                let www_auth_has_dpop = headers
                    .iter()
                    .filter(|(k, _)| k.eq_ignore_ascii_case("www-authenticate"))
                    .any(|(_, v)| v.to_ascii_lowercase().contains("dpop"));
                let lower = body_str.to_ascii_lowercase();
                if www_auth_has_dpop
                    || HTTP_403_DRIFT_NEEDLES.iter().any(|n| lower.contains(n))
                {
                    Some(("http_403_protocol_drift", "body_or_header"))
                } else {
                    None
                }
            }
            _ => None,
        };

        let Some((code, field)) = signal else {
            return DriftInspection::None;
        };

        self.observe_lane_drift_if_epoch(account_id, request_key, code, field, delivery, expected)
    }

    /// 记录一次全通道级漂移观测；满足 10 分钟内 `>=2` 不同账号且 `>=2` 不同逻辑请求（或严格模式）时锁池。
    pub fn observe_lane_drift(
        &self,
        account_id: &str,
        request_key: &str,
        code: &str,
        field: &str,
        delivery: RequestDelivery,
    ) -> DriftInspection {
        self.observe_lane_drift_if_epoch(account_id, request_key, code, field, delivery, None)
    }

    /// 带代际校验的滑窗观测（H4 修复）：若请求发起后管理员已重置全局守卫，忽略迟到观测。
    pub fn observe_lane_drift_if_epoch(
        &self,
        account_id: &str,
        request_key: &str,
        code: &str,
        field: &str,
        delivery: RequestDelivery,
        expected: Option<GuardEpochs>,
    ) -> DriftInspection {
        let now = now_unix();
        let safe_code = sanitize_token(code);
        let sig_key = format!("lane:{safe_code}");

        let tripped = {
            let mut st = self.state.lock();
            if let Some(exp) = expected {
                if st.global_reset_epoch != exp.global_epoch {
                    return DriftInspection::None;
                }
            }
            if st.tripped {
                return DriftInspection::Tripped(Box::new(format_guard_error(
                    GUARD_SCOPE,
                    &st.code,
                    &st.field,
                    st.seq,
                    delivery,
                )));
            }
            let strict = st.strict_control_plane;
            if st.drift_observations.len() >= MAX_SIGNAL_KEYS
                && !st.drift_observations.contains_key(&sig_key)
            {
                st.drift_observations.retain(|_, m| {
                    m.retain(|_, ts| now.saturating_sub(*ts) <= DRIFT_OBSERVATION_WINDOW_SECS);
                    !m.is_empty()
                });
            }
            let (distinct_accounts_len, distinct_requests_len) = {
                let obs = st.drift_observations.entry(sig_key).or_default();
                obs.retain(|_, ts| now.saturating_sub(*ts) <= DRIFT_OBSERVATION_WINDOW_SECS);
                if obs.len() >= MAX_DRIFT_OBS_PER_SIGNAL {
                    if let Some(oldest_key) = obs
                        .iter()
                        .min_by_key(|(_, ts)| *ts)
                        .map(|(k, _)| k.clone())
                    {
                        obs.remove(&oldest_key);
                    }
                }
                obs.insert((account_id.to_owned(), request_key.to_owned()), now);

                let distinct_accounts: BTreeSet<&str> =
                    obs.keys().map(|(acct, _)| acct.as_str()).collect();
                let distinct_requests: BTreeSet<&str> =
                    obs.keys().map(|(_, req)| req.as_str()).collect();
                (distinct_accounts.len(), distinct_requests.len())
            };

            if strict
                || (distinct_accounts_len >= MULTI_ACCOUNT_DRIFT_THRESHOLD
                    && distinct_requests_len >= MULTI_ACCOUNT_DRIFT_THRESHOLD)
            {
                let (_, _, _, err) = Self::trip_lane_locked(&mut st, code, field, delivery);
                Some(err)
            } else {
                None
            }
        };

        match tripped {
            Some(err) => {
                tracing::error!(
                    scope = GUARD_SCOPE,
                    code = %safe_code,
                    field,
                    "kilo multi-account drift threshold reached; fail-closed lane locked"
                );
                DriftInspection::Tripped(Box::new(err))
            }
            None => DriftInspection::BelowThreshold,
        }
    }

    /// 采集未见过的 SSE 事件类型（上限 64 条，仅告警观测不锁池）。
    pub fn record_unknown_sse(&self, event_type: &str) {
        let t = event_type.trim();
        if KNOWN_SSE_EVENT_TYPES.contains(&t) {
            return;
        }
        let mut st = self.state.lock();
        if st.seen_unknown_sse.len() < MAX_RECORDED_UNKNOWN_SSE && st.seen_unknown_sse.insert(t.to_owned()) {
            tracing::warn!(event_type = %t, "kilo observed unknown SSE event type");
        }
    }

    pub fn clear_account(&self, account_id: &str) {
        let mut st = self.state.lock();
        let ep = st.account_epochs.entry(account_id.to_owned()).or_insert(0);
        *ep = ep.saturating_add(1);
        st.account_blocks.remove(account_id);
        st.account_model_blocks
            .retain(|(acct, _), _| acct != account_id);
    }

    /// 清理已从号池移除账号的残留条目（防内存随账号周转无限增长，H3 修复）。
    pub fn prune_removed_accounts(&self, active: &std::collections::HashSet<&str>) {
        let mut st = self.state.lock();
        st.account_blocks.retain(|acct, _| active.contains(acct.as_str()));
        st.account_model_blocks
            .retain(|(acct, _), _| active.contains(acct.as_str()));
        st.account_epochs.retain(|acct, _| active.contains(acct.as_str()));
        st.account_signal_observations.retain(|_, map| {
            map.retain(|acct, _| active.contains(acct.as_str()));
            !map.is_empty()
        });
    }

    pub fn reset(&self) {
        let _ = self.reset_if_seq(None);
    }

    pub fn reset_if_seq(&self, expected_seq: Option<u64>) -> Result<u64, u64> {
        let mut st = self.state.lock();
        if let Some(exp) = expected_seq {
            if st.seq != exp {
                return Err(st.seq);
            }
        }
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
        Ok(st.seq)
    }

    /// 脱敏健康快照（绝不含任何账号 ID / token / 原始报文）。
    pub fn snapshot(&self) -> Value {
        let st = self.state.lock();
        json!({
            "scope": GUARD_SCOPE,
            "pinned_client": st.pinned_client,
            "tripped": st.tripped,
            "code": st.code,
            "field": st.field,
            "tripped_at": st.tripped_at,
            "seq": st.seq,
            "blocked_accounts": st.account_blocks.len(),
            "blocked_models": st.model_blocks.keys().cloned().collect::<Vec<_>>(),
            "unknown_sse_types": st.seen_unknown_sse.iter().cloned().collect::<Vec<_>>(),
        })
    }
}

/// 识别 Kilo 服务端 Enkrypt 内容安全护栏拒绝（归类 `ContentFiltered`，绝不触发协议锁）。
pub fn is_enkrypt_guardrail_rejection(status: u16, body_str: &str) -> bool {
    if !matches!(status, 400 | 403 | 422) {
        return false;
    }
    let lower = body_str.to_ascii_lowercase();
    lower.contains("enkrypt")
        || lower.contains("guardrail")
        || lower.contains("content_policy_violation")
        || lower.contains("safety_violation")
        || lower.contains("policy_violation")
}

/// 为每次逻辑请求计算稳定的匿名去重键（防同一请求切号自触多号阈值）。
pub fn logical_request_key(request_id: &str, raw_body: &str) -> String {
    let mut h = Sha256::new();
    h.update(request_id.as_bytes());
    h.update(b"\0");
    h.update(&raw_body.as_bytes()[..raw_body.len().min(2048)]);
    let d = h.finalize();
    format!(
        "{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
        d[0], d[1], d[2], d[3], d[4], d[5], d[6], d[7]
    )
}

fn extract_structured_error_codes(body_str: &str) -> Vec<String> {
    let Ok(val) = serde_json::from_str::<Value>(body_str) else {
        return Vec::new();
    };
    let mut codes = Vec::new();
    for path in [
        val.get("code"),
        val.get("type"),
        val.get("error").and_then(|e| e.get("code")),
        val.get("error").and_then(|e| e.get("type")),
    ] {
        if let Some(s) = path.and_then(Value::as_str) {
            let clean = s.trim().to_ascii_lowercase();
            if !clean.is_empty() {
                codes.push(clean);
            }
        }
    }
    codes
}

fn sanitize_token(raw: &str) -> String {
    let s: String = raw
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.'))
        .take(64)
        .collect();
    if s.is_empty() {
        "unknown".to_owned()
    } else {
        s
    }
}

fn format_guard_error(
    scope: &str,
    code: &str,
    field: &str,
    seq: u64,
    delivery: RequestDelivery,
) -> UpstreamError {
    UpstreamError::new(
        UpstreamErrorKind::GuardBlocked,
        format!("guard_blocked: scope={scope} code={code} field={field} seq={seq}"),
    )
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
    fn account_guard_isolates_single_account_without_locking_lane() {
        let guard = ProtocolGuard::new("Kilo-Code/7.9.0", false);
        let err = guard.block_account(
            "acct-bad",
            "byok_billing_leak",
            "is_byok",
            RequestDelivery::Submitted,
        );
        assert_eq!(err.kind, UpstreamErrorKind::GuardBlocked);
        assert!(!guard.is_tripped(), "单号 BYOK 泄漏绝不能误锁整池");
        assert!(guard.check_before_send("acct-bad", "gpt-6.3-astra").is_err());
        assert!(guard.check_before_send("acct-good", "gpt-6.3-astra").is_ok());

        guard.clear_account("acct-bad");
        assert!(guard.check_before_send("acct-bad", "gpt-6.3-astra").is_ok());
    }

    #[test]
    fn lane_drift_requires_two_distinct_accounts_and_two_distinct_requests() {
        let guard = ProtocolGuard::new("Kilo-Code/7.9.0", false);
        // 同一逻辑请求切号到 2 个账号 -> 仍只有 1 个 distinct_request，绝不误锁整池！
        assert!(matches!(
            guard.inspect_http_error("acct-1", "req-A", 426, &[], b"upgrade", RequestDelivery::NotSubmitted),
            DriftInspection::BelowThreshold
        ));
        assert!(matches!(
            guard.inspect_http_error("acct-2", "req-A", 426, &[], b"upgrade", RequestDelivery::NotSubmitted),
            DriftInspection::BelowThreshold
        ));
        assert!(!guard.is_tripped());

        // 第二个不同账号 + 第二个不同逻辑请求 -> 交叉确认，锁池！
        assert!(matches!(
            guard.inspect_http_error("acct-2", "req-B", 426, &[], b"upgrade", RequestDelivery::NotSubmitted),
            DriftInspection::Tripped(_)
        ));
        assert!(guard.is_tripped());

        // CAS reset with wrong seq fails; correct seq succeeds
        let cur_seq = guard.snapshot()["seq"].as_u64().unwrap();
        assert!(guard.reset_if_seq(Some(cur_seq + 99)).is_err());
        assert!(guard.reset_if_seq(Some(cur_seq)).is_ok());
        assert!(!guard.is_tripped());
    }

    #[test]
    fn http_400_free_text_and_enkrypt_guardrail_never_trip_protocol_guard() {
        let guard = ProtocolGuard::new("Kilo-Code/7.9.0", true);
        // 400 自由文本带 upgrade_required 字样但 error.code 是普通 invalid_request_error -> 绝不锁池
        let injected_400 = br#"{"error":{"code":"invalid_request_error","message":"unsupported_client_version in user prompt"}}"#;
        assert!(matches!(
            guard.inspect_http_error("acct-1", "req-1", 400, &[], injected_400, RequestDelivery::NotSubmitted),
            DriftInspection::None
        ));
        // Enkrypt 护栏 403 -> 绝不锁池
        let enkrypt_403 = br#"{"error":{"message":"Blocked by Enkrypt guardrail policy_violation"}}"#;
        assert!(matches!(
            guard.inspect_http_error("acct-1", "req-2", 403, &[], enkrypt_403, RequestDelivery::NotSubmitted),
            DriftInspection::None
        ));
        assert!(!guard.is_tripped());
    }

    #[test]
    fn model_guard_normalizes_openai_prefix_and_drains_block_notifications() {
        let guard = ProtocolGuard::new("Kilo-Code/7.9.0", true);
        guard.record_model_drift("acct-1", "gpt-6.3-astra", "model_provider_drift", "ai_sdk_provider=anthropic");
        assert!(
            guard.check_before_send("acct-2", "gpt-6.3-astra").is_err(),
            "全池模型封锁应拦截短名"
        );
        assert!(
            guard.check_before_send("acct-2", "openai/gpt-6.3-astra").is_err(),
            "带 openai/ 前缀的线缆名绝不得绕过 Layer-2 模型守卫"
        );
        assert!(
            guard.check_before_send("acct-2", "OPENAI/GPT-6.3-ASTRA").is_err(),
            "大写 openai/ 前缀同样不得绕过 Layer-2 模型守卫"
        );

        let _ = guard.block_account("acct-leak", "byok_not_active", "usage.is_byok", RequestDelivery::Submitted);
        let drained = guard.drain_block_notifications();
        assert_eq!(drained.len(), 1);
        assert_eq!(drained[0].0, "acct-leak");
        assert_eq!(drained[0].1.kind, UpstreamErrorKind::GuardBlocked);
        assert!(drained[0].1.message.contains("byok_not_active"));
        assert!(guard.drain_block_notifications().is_empty(), "drain 必须具有清空语义");
    }
}
