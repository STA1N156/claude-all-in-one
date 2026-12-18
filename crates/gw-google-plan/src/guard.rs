//! Google AI Ultra 3P (`google-plan`) 运行时协议守卫与上游客户端版本观测。
//!
//! 职责与防误锁加固（C1 / M5）：
//! - 零额外 Google 流量：直接检视每一次真实推理 / OAuth 响应头、错误码、SSE 事件结构与用量字段；
//! - **防单请求/单代理锁池**：
//!   - HTTP 400 禁止仅凭正文子串锁存全局守卫，仅认可结构化 `HTTP_DRIFT_REASONS` + 多号滑动窗口阈值；
//!   - HTTP 403 / 404 路由移除 / 405 / 410 / 426 与静默空回复漂移全部要求滑动窗口内达到
//!     `>= 2` 个不同账号同时观测，彻底杜绝单条恶意客户端请求或单个故障住宅代理一键锁死全池；
//!   - `inspect_silent_empty_output` 显式忽略携带 `stop_sequences`、极小 `max_tokens (<= 16)` 或纯思考输出的回合；
//!   - `inspect_completed_usage` 拦截有产出内容却返回空 `{}` usage 的计费漂移。

use std::collections::{BTreeSet, HashMap};
use std::sync::{Arc, Weak};
use std::time::Duration;

use gw_core::error::{RequestDelivery, UpstreamError, UpstreamErrorKind};
use parking_lot::Mutex;
use reqwest::header::HeaderMap;
use serde_json::{json, Value};

use crate::auth::now_unix;

pub const GUARD_SCOPE: &str = "google_plan";
pub const DEFAULT_UPSTREAM_WATCH_URL: &str =
    "https://api.github.com/repos/anomalyco/opencode/releases/latest";
pub const UPSTREAM_WATCH_INTERVAL: Duration = Duration::from_secs(6 * 3600);
const WATCH_HTTP_TIMEOUT: Duration = Duration::from_secs(10);
const WATCH_ERROR_WARN_INTERVAL_SECS: i64 = 3600;

/// 多号漂移确认滑动窗口（10 分钟）与不同账号数阈值（>= 2 个不同账号）。
pub const DRIFT_OBSERVATION_WINDOW_SECS: i64 = 600;
pub const MULTI_ACCOUNT_DRIFT_THRESHOLD: usize = 2;

const KNOWN_SSE_EVENT_TYPES: &[&str] = &[
    "",
    "interaction.created",
    "interaction.status_update",
    "interaction.completed",
    "step.start",
    "step.delta",
    "step.stop",
    "error",
    "ping",
    "keepalive",
];

const KNOWN_STEP_TYPES: &[&str] = &[
    "",
    "thought",
    "model_output",
    "function_call",
    "function_result",
];

const KNOWN_DELTA_TYPES: &[&str] = &[
    "",
    "thought_summary",
    "thought_signature",
    "text",
    "arguments_delta",
];

const KNOWN_INTERACTION_STATUSES: &[&str] = &[
    "",
    "in_progress",
    "completed",
    "requires_action",
    "requires_continuation",
    "failed",
    "cancelled",
    "incomplete",
];

const MAX_RECORDED_UNKNOWN_SSE: usize = 64;

const KNOWN_USAGE_KEYS: &[&str] = &[
    "total_input_tokens",
    "total_cached_tokens",
    "total_output_tokens",
    "total_thought_tokens",
];

const HTTP_DRIFT_NEEDLES: &[&str] = &[
    "upgrade required",
    "outdated client",
    "minimum client version",
    "unsupported client",
    "unsupported client version",
    "client version is no longer supported",
    "client version is deprecated",
    "upgrade your client",
    "proof-of-possession",
    "proof of possession",
    "dpop required",
    "pilot ended",
    "pilot has ended",
    "experiment has ended",
];

const HTTP_DRIFT_REASONS: &[&str] = &[
    "unsupported_client",
    "unsupported_client_version",
    "client_version_unsupported",
    "client_deprecated",
    "outdated_client",
    "upgrade_required",
    "pilot_ended",
];

const HTTP_403_ONLY_DRIFT_NEEDLES: &[&str] = &["attestation", "integrity check"];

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
    "method not found",
    "unknown method",
    "unimplemented",
    "no route",
    "route not found",
    "endpoint not found",
    "endpoint removed",
    "endpoint has been removed",
    "cannot post",
    "<html",
    "<!doctype",
    "404 page not found",
];

const HTTP_404_ENDPOINT_PATH_NEEDLES: &[&str] = &[
    "createperuserquota",
    "/v1beta/interactions",
];

/// `inspect_silent_empty_output` 的上下文（用于排除客户端 `stop_sequences` / 极小 `max_tokens` / 纯思考输出，
/// 并按多号+多独立逻辑请求滑动阈值判定全局协议漂移）。
#[derive(Debug, Clone, Copy, Default)]
pub struct SilentEmptyContext<'a> {
    pub account_id: &'a str,
    pub request_key: &'a str,
    pub status: Option<&'a str>,
    pub total_output_tokens: u64,
    pub emitted_answer_content: bool,
    pub thinking_only_output: bool,
    pub has_stop_sequences: bool,
    pub low_max_tokens: bool,
}

/// 单次 HTTP 响应漂移检测结果（用于告知调用方是否命中低于阈值的漂移信号，从而避免同请求换号重放）。
#[derive(Debug)]
pub enum DriftInspection {
    /// 未命中任何协议/端点漂移信号。
    None,
    /// 命中漂移信号但尚未达到多号+多独立逻辑请求阈值（调用方应返回不可切号错误以防单请求跨号自触阈值）。
    BelowThreshold,
    /// 已达到阈值并原子锁存全局协议守卫。
    Tripped(UpstreamError),
}

const MAX_DRIFT_OBS_PER_SIGNAL: usize = 256;

#[derive(Debug, Clone)]
struct GuardState {
    tripped: bool,
    code: String,
    field: String,
    tripped_at: i64,
    seq: u64,
    obs_seq: u64,
    pinned_client: String,
    upstream_latest_release: Option<String>,
    release_drift: bool,
    release_checked_at: Option<i64>,
    strict_client_version: bool,
    last_warned_release: Option<String>,
    last_tripped_release: Option<String>,
    last_watch_err_warn_at: Option<i64>,
    deprecation_notice: Option<String>,
    seen_unknown_sse: BTreeSet<String>,
    /// `signal_key -> ((account_key, request_key) -> last_seen_unix)`，
    /// 滑动窗口内同时要求不同账号且不同逻辑请求交叉确认，防单请求重试或单代理误锁全池。
    drift_observations: HashMap<String, HashMap<(String, String), i64>>,
}

/// 线程安全的 `google-plan` 协议守卫（锁存态 + 多号滑动阈值 + 上游版本漂移观测）。
pub struct ProtocolGuard {
    state: Mutex<GuardState>,
}

impl ProtocolGuard {
    pub fn new(pinned_client: impl Into<String>, strict_client_version: bool) -> Self {
        Self {
            state: Mutex::new(GuardState {
                tripped: false,
                code: String::new(),
                field: String::new(),
                tripped_at: 0,
                seq: 0,
                obs_seq: 0,
                pinned_client: pinned_client.into(),
                upstream_latest_release: None,
                release_drift: false,
                release_checked_at: None,
                strict_client_version,
                last_warned_release: None,
                last_tripped_release: None,
                last_watch_err_warn_at: None,
                deprecation_notice: None,
                seen_unknown_sse: BTreeSet::new(),
                drift_observations: HashMap::new(),
            }),
        }
    }

    pub fn from_env(pinned_client: impl Into<String>) -> Self {
        let strict = std::env::var("GOOGLE_PLAN_STRICT_CLIENT_VERSION")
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

    /// 每次向 Google 发包前调用：若守卫已锁存，零网络请求立即拒绝。
    pub fn check_before_send(&self) -> Result<(), UpstreamError> {
        let st = self.state.lock();
        if st.tripped {
            return Err(format_guard_error(
                &st.code,
                &st.field,
                st.seq,
                RequestDelivery::NotSubmitted,
            ));
        }
        Ok(())
    }

    fn trip_locked(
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
        let err = format_guard_error(&safe_code, &safe_field, seq, delivery);
        (seq, safe_code, safe_field, err)
    }

    /// 锁存守卫并返回结构化 `UpstreamErrorKind::GuardBlocked`（仅含安全枚举与脱敏字段名）。
    pub fn trip(&self, code: &str, field: &str, delivery: RequestDelivery) -> UpstreamError {
        let (seq, safe_code, safe_field, err) = {
            let mut st = self.state.lock();
            Self::trip_locked(&mut st, code, field, delivery)
        };
        tracing::error!(
            scope = GUARD_SCOPE,
            code = %safe_code,
            field = %safe_field,
            seq,
            "google-plan protocol guard tripped; fail-closed until reset"
        );
        err
    }

    /// 清除锁存状态及多号滑窗历史观察（保留单调递增 `seq` 与版本观测快照）。
    pub fn reset(&self) {
        let _ = self.reset_if_seq(None);
    }

    /// 按预期世代条件清除锁存状态及多号滑窗历史观察（P1-12）。
    /// 当 `expected_seq == Some(exp)` 且当前 `st.seq != exp` 时拒绝解锁并返回 `Err(actual_seq)`，
    /// 防止预检与重置之间新触发的协议守卫异常被旧恢复请求静默抹除。
    pub fn reset_if_seq(&self, expected_seq: Option<u64>) -> Result<u64, u64> {
        let res = {
            let mut st = self.state.lock();
            if let Some(exp) = expected_seq {
                if st.seq != exp {
                    Err(st.seq)
                } else {
                    st.tripped = false;
                    st.code.clear();
                    st.field.clear();
                    st.tripped_at = 0;
                    st.drift_observations.clear();
                    Ok(st.seq)
                }
            } else {
                st.tripped = false;
                st.code.clear();
                st.field.clear();
                st.tripped_at = 0;
                st.drift_observations.clear();
                Ok(st.seq)
            }
        };
        match res {
            Ok(seq) => tracing::info!(
                scope = GUARD_SCOPE,
                seq,
                expected_seq = ?expected_seq,
                "google-plan protocol guard reset"
            ),
            Err(actual_seq) => tracing::warn!(
                scope = GUARD_SCOPE,
                expected_seq = ?expected_seq,
                actual_seq,
                "google-plan protocol guard CAS reset rejected: seq advanced"
            ),
        }
        res
    }

    /// 在单次互斥锁临界区内原子完成滑动窗口裁剪、记录、多号+多独立请求阈值判断与锁存（防与 `reset()` 竞态，M14 / H6）。
    fn record_multi_account_signal(
        &self,
        signal_key: &str,
        account_id: &str,
        request_key: &str,
        trip_code: &str,
        trip_field: &str,
        delivery: RequestDelivery,
    ) -> DriftInspection {
        let now = now_unix();
        let acct_key = {
            let trimmed = account_id.trim();
            if trimmed.is_empty() {
                "__anon__".to_string()
            } else {
                trimmed.to_string()
            }
        };
        let mut tripped_log: Option<(u64, String, String, UpstreamError)> = None;
        let mut distinct_accounts = 0usize;
        let mut distinct_requests = 0usize;
        {
            let mut st = self.state.lock();
            let req_key = {
                let trimmed = request_key.trim();
                if trimmed.is_empty() {
                    st.obs_seq = st.obs_seq.saturating_add(1);
                    format!("__call_{}__", st.obs_seq)
                } else {
                    trimmed.to_string()
                }
            };
            let bucket = st
                .drift_observations
                .entry(signal_key.to_string())
                .or_default();
            bucket.retain(|_, ts| now.saturating_sub(*ts) <= DRIFT_OBSERVATION_WINDOW_SECS);
            if bucket.len() >= MAX_DRIFT_OBS_PER_SIGNAL && !bucket.contains_key(&(acct_key.clone(), req_key.clone())) {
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
                tripped_log = Some(Self::trip_locked(&mut st, trip_code, trip_field, delivery));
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
                "google-plan protocol guard tripped; fail-closed until reset"
            );
            return DriftInspection::Tripped(err);
        }
        tracing::warn!(
            scope = GUARD_SCOPE,
            signal = signal_key,
            distinct_accounts,
            distinct_requests,
            threshold = MULTI_ACCOUNT_DRIFT_THRESHOLD,
            "google-plan observed drift signal below multi-account/multi-request latch threshold (non-blocking)"
        );
        DriftInspection::BelowThreshold
    }

    /// 脱敏健康快照（通过 `Provider::feature_config_health` 暴露给 worker / admin）。
    pub fn snapshot(&self) -> Value {
        let st = self.state.lock();
        json!({
            "scope": GUARD_SCOPE,
            "tripped": st.tripped,
            "code": st.code,
            "field": st.field,
            "tripped_at": st.tripped_at,
            "seq": st.seq,
            "pinned_client": st.pinned_client,
            "upstream_latest_release": st.upstream_latest_release,
            "release_drift": st.release_drift,
            "release_checked_at": st.release_checked_at,
            "strict_client_version": st.strict_client_version,
            "deprecation_notice": st.deprecation_notice,
            "unknown_sse_observed": st.seen_unknown_sse.iter().collect::<Vec<_>>(),
        })
    }

    /// 检测 `:createPerUserQuota` 响应头是否出现 DPoP 升级要求（fail-closed）或端点弃用信号（仅 warn-once 遥测）。
    pub fn inspect_inference_headers(
        &self,
        status: u16,
        headers: &HeaderMap,
        delivery: RequestDelivery,
    ) -> Result<(), UpstreamError> {
        let err_delivery = if (200..300).contains(&status) {
            RequestDelivery::Submitted
        } else {
            delivery
        };

        if www_authenticate_requires_dpop(headers) {
            return Err(self.trip(
                "inference_dpop_required",
                "www-authenticate",
                err_delivery,
            ));
        }

        let sunset_val = headers
            .get_all("sunset")
            .iter()
            .filter_map(|v| v.to_str().ok())
            .map(str::trim)
            .find(|s| !s.is_empty());
        let deprecation_val = headers
            .get_all("deprecation")
            .iter()
            .filter_map(|v| v.to_str().ok())
            .map(str::trim)
            .find(|s| is_active_deprecation_header(s));

        if sunset_val.is_some() || deprecation_val.is_some() {
            let mut parts = Vec::new();
            if let Some(s) = sunset_val {
                parts.push(format!("sunset={}", truncate_notice(s, 80)));
            }
            if let Some(d) = deprecation_val {
                parts.push(format!("deprecation={}", truncate_notice(d, 80)));
            }
            let notice = parts.join("; ");
            let should_warn = {
                let mut st = self.state.lock();
                if st.deprecation_notice.as_deref() != Some(notice.as_str()) {
                    st.deprecation_notice = Some(notice.clone());
                    true
                } else {
                    false
                }
            };
            if should_warn {
                tracing::warn!(
                    scope = GUARD_SCOPE,
                    deprecation_notice = %notice,
                    "google-plan upstream deprecation/sunset header observed (non-blocking)"
                );
            }
        }

        Ok(())
    }

    /// 兼容入口：无 `account_id` 上下文时按单一匿名桶计次（单次绝不误锁全池）。
    pub fn inspect_http_error(
        &self,
        status: u16,
        reason: Option<&str>,
        message: &str,
        delivery: RequestDelivery,
    ) -> Option<UpstreamError> {
        self.inspect_http_error_for_account("", status, reason, message, delivery)
    }

    /// 兼容入口：按 `account_id` 检测 HTTP 漂移，仅在锁存时返回 `Some(GuardBlocked)`。
    pub fn inspect_http_error_for_account(
        &self,
        account_id: &str,
        status: u16,
        reason: Option<&str>,
        message: &str,
        delivery: RequestDelivery,
    ) -> Option<UpstreamError> {
        match self.inspect_http_error_for_request(
            account_id, "", status, reason, message, delivery,
        ) {
            DriftInspection::Tripped(err) => Some(err),
            DriftInspection::None | DriftInspection::BelowThreshold => None,
        }
    }

    /// 检测非 2xx HTTP 错误是否指示客户端版本 / 协议 / 端点漂移（C1 / M5 / H6：多号+多独立请求滑动阈值）。
    pub fn inspect_http_error_for_request(
        &self,
        account_id: &str,
        request_key: &str,
        status: u16,
        reason: Option<&str>,
        message: &str,
        delivery: RequestDelivery,
    ) -> DriftInspection {
        if status == 426 {
            return self.record_multi_account_signal(
                "http_426",
                account_id,
                request_key,
                "protocol_or_client_drift",
                "http_426",
                delivery,
            );
        }
        if status == 405 {
            return self.record_multi_account_signal(
                "http_405",
                account_id,
                request_key,
                "endpoint_drift",
                "http_405",
                delivery,
            );
        }
        if status == 410 {
            return self.record_multi_account_signal(
                "http_410",
                account_id,
                request_key,
                "endpoint_drift",
                "http_410",
                delivery,
            );
        }

        let reason_lower = reason.map(|r| r.trim().to_ascii_lowercase());
        let mut combined = String::with_capacity(
            reason_lower.as_ref().map_or(0, String::len) + message.len() + 1,
        );
        if let Some(r) = &reason_lower {
            combined.push_str(r);
            combined.push(' ');
        }
        combined.push_str(&message.to_ascii_lowercase());

        if status == 404 {
            if is_404_endpoint_removal(&combined, message.trim()) {
                return self.record_multi_account_signal(
                    "http_404",
                    account_id,
                    request_key,
                    "endpoint_drift",
                    "http_404",
                    delivery,
                );
            }
            return DriftInspection::None;
        }

        // C1: HTTP 400 严禁凭正文子串锁存全局守卫（防用户请求参数回显注入一键锁池）；
        // 仅允许 Google 结构化 ErrorInfo.reason 命中白名单且跨多号+多独立请求确认。
        if status == 400 {
            let reason_matched = reason_lower
                .as_deref()
                .is_some_and(|r| HTTP_DRIFT_REASONS.contains(&r));
            if reason_matched {
                return self.record_multi_account_signal(
                    "http_400_reason",
                    account_id,
                    request_key,
                    "protocol_or_client_drift",
                    "http_400",
                    delivery,
                );
            }
            return DriftInspection::None;
        }

        if status == 403 {
            let reason_matched = reason_lower
                .as_deref()
                .is_some_and(|r| HTTP_DRIFT_REASONS.contains(&r));
            let matched = reason_matched
                || HTTP_DRIFT_NEEDLES
                    .iter()
                    .any(|needle| combined.contains(needle))
                || HTTP_403_ONLY_DRIFT_NEEDLES
                    .iter()
                    .any(|needle| combined.contains(needle));
            if matched {
                return self.record_multi_account_signal(
                    "http_403_drift",
                    account_id,
                    request_key,
                    "protocol_or_client_drift",
                    "http_403",
                    delivery,
                );
            }
        }
        DriftInspection::None
    }

    fn record_unknown_sse(&self, kind: &str, value: &str) {
        let safe_val = sanitize_token(value);
        let key = format!("{kind}:{safe_val}");
        let should_warn = {
            let mut st = self.state.lock();
            if st.seen_unknown_sse.contains(&key) {
                false
            } else if st.seen_unknown_sse.len() < MAX_RECORDED_UNKNOWN_SSE {
                st.seen_unknown_sse.insert(key);
                true
            } else {
                false
            }
        };
        if should_warn {
            tracing::warn!(
                scope = GUARD_SCOPE,
                kind,
                value = %safe_val,
                "google-plan observed unknown additive SSE enum value (non-blocking)"
            );
        }
    }

    pub fn inspect_sse_event_type(&self, event_type: &str) -> Result<(), UpstreamError> {
        if !KNOWN_SSE_EVENT_TYPES.contains(&event_type) {
            self.record_unknown_sse("event_type", event_type);
        }
        Ok(())
    }

    pub fn inspect_step_type(&self, step_type: &str) -> Result<(), UpstreamError> {
        if !KNOWN_STEP_TYPES.contains(&step_type) {
            self.record_unknown_sse("step_type", step_type);
        }
        Ok(())
    }

    pub fn inspect_delta_type(&self, delta_type: &str) -> Result<(), UpstreamError> {
        if !KNOWN_DELTA_TYPES.contains(&delta_type) {
            self.record_unknown_sse("delta_type", delta_type);
        }
        Ok(())
    }

    pub fn inspect_interaction_status(&self, status: &str) -> Result<(), UpstreamError> {
        if !KNOWN_INTERACTION_STATUSES.contains(&status) {
            self.record_unknown_sse("interaction_status", status);
        }
        Ok(())
    }

    /// 检测有实际内容输出的完成响应中 `interaction.usage` 是否整套字段名被替换或退化为空 `{}`（M5）。
    pub fn inspect_completed_usage(
        &self,
        interaction: &Value,
        hop_input: u64,
        hop_cached: u64,
        hop_output: u64,
        hop_thought: u64,
        has_prior_usage: bool,
        hop_emitted_content: bool,
    ) -> Result<(), UpstreamError> {
        if !hop_emitted_content {
            return Ok(());
        }
        let has_hop_usage = hop_input > 0 || hop_cached > 0 || hop_output > 0 || hop_thought > 0;
        match interaction.get("usage") {
            None | Some(Value::Null) => {
                if !has_hop_usage && !has_prior_usage {
                    self.record_unknown_sse("usage_missing", "interaction.usage");
                }
                Ok(())
            }
            Some(Value::Object(map)) => {
                // M13: 已知计数字段必须为有效无符号整数（与 HopUsage::from_value 保持一致）；
                // 若出现字符串/负数/浮点等非 u64 类型，视为线缆协议类型漂移而非静默归零计费！
                let has_invalid_known_type = KNOWN_USAGE_KEYS.iter().any(|k| {
                    map.get(*k)
                        .is_some_and(|v| !v.is_null() && v.as_u64().is_none())
                });
                if has_invalid_known_type {
                    return Err(self.trip(
                        "usage_schema_drift",
                        "interaction.usage",
                        RequestDelivery::Submitted,
                    ));
                }
                let has_valid_known_key = KNOWN_USAGE_KEYS
                    .iter()
                    .any(|k| map.get(*k).and_then(Value::as_u64).is_some());
                if has_valid_known_key {
                    return Ok(());
                }
                // 本跳已在 status_update 拿到有效用量时允许 completed 省略/空对象；
                // 否则有内容产出却显式返回空 `{}` 视为计费 schema 漂移（M5）！
                if map.is_empty() && has_hop_usage {
                    return Ok(());
                }
                Err(self.trip(
                    "usage_schema_drift",
                    "interaction.usage",
                    RequestDelivery::Submitted,
                ))
            }
            Some(_) => Err(self.trip(
                "usage_schema_drift",
                "interaction.usage",
                RequestDelivery::Submitted,
            )),
        }
    }

    /// 检测 `interaction.completed` (`status == "completed"`) 报告 `total_output_tokens > 0`
    /// 但流内未产出任何实际回答内容（`model_output` 非空文本或 `function_call`）的静默空回复漂移。
    ///
    /// C1 防误锁加固：
    /// - 显式忽略携带 `stop_sequences`、极小 `max_tokens (<= 16)` 或纯思考输出的合法回合；
    /// - 未达多号阈值前仅对当前请求返回 `EmptyResponse`（绝不锁死全池），达到 `>= 2` 不同账号才锁存全局守卫。
    pub fn inspect_silent_empty_output(&self, ctx: SilentEmptyContext<'_>) -> Result<(), UpstreamError> {
        if ctx.status != Some("completed")
            || ctx.total_output_tokens == 0
            || ctx.emitted_answer_content
        {
            return Ok(());
        }
        if ctx.has_stop_sequences || ctx.low_max_tokens || ctx.thinking_only_output {
            return Ok(());
        }
        if let DriftInspection::Tripped(guard_err) = self.record_multi_account_signal(
            "empty_output",
            ctx.account_id,
            ctx.request_key,
            "empty_output_schema_drift",
            "interaction.completed",
            RequestDelivery::Submitted,
        ) {
            return Err(guard_err);
        }
        Err(UpstreamError::new(
            UpstreamErrorKind::EmptyResponse,
            "google-plan interaction.completed 报告 total_output_tokens > 0 但未解析出任何输出内容块",
        )
        .with_delivery(RequestDelivery::Submitted))
    }

    /// 检测 OAuth 200 OK 返回的 `token_type` 是否从 `Bearer` 切换（如切为 `DPoP`）。
    pub fn inspect_oauth_token_type(&self, token_type: Option<&str>) -> Result<(), UpstreamError> {
        if let Some(tt) = token_type.map(str::trim).filter(|s| !s.is_empty()) {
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

    /// 检测 OAuth token 端点 400/401 `invalid_client` / `unsupported_grant_type` 漂移。
    pub fn inspect_oauth_refresh_error(
        &self,
        status: u16,
        error_code: &str,
        is_default_client: bool,
    ) -> Option<UpstreamError> {
        if status == 400 || status == 401 {
            if error_code == "invalid_client" && is_default_client {
                return Some(self.trip(
                    "oauth_client_drift",
                    "invalid_client",
                    RequestDelivery::NotSubmitted,
                ));
            }
            if error_code == "unsupported_grant_type" {
                return Some(self.trip(
                    "oauth_grant_type_drift",
                    "unsupported_grant_type",
                    RequestDelivery::NotSubmitted,
                ));
            }
        }
        None
    }

    /// 记录一次上游公开 OpenCode release 检查结果；`strict_client_version=true` 且发现尚未触发过的新版时原子触发守卫（M14）。
    pub fn record_release_check(&self, tag_name: &str, checked_at: i64) {
        let clean = strip_v_prefix(tag_name);
        if clean.is_empty() {
            return;
        }
        let (tripped_log, should_warn, pinned_copy) = {
            let mut st = self.state.lock();
            let pinned_ver = extract_client_version(&st.pinned_client);
            let drift = is_newer_semver(&clean, &pinned_ver);
            st.upstream_latest_release = Some(clean.clone());
            st.release_drift = drift;
            st.release_checked_at = Some(checked_at);
            st.last_watch_err_warn_at = None;

            let warn = drift && st.last_warned_release.as_deref() != Some(clean.as_str());
            if warn {
                st.last_warned_release = Some(clean.clone());
            }
            let trip = drift
                && st.strict_client_version
                && !st.tripped
                && st.last_tripped_release.as_deref() != Some(clean.as_str());
            let tripped_log = if trip {
                st.last_tripped_release = Some(clean.clone());
                Some(Self::trip_locked(
                    &mut st,
                    "client_version_drift",
                    "opencode_release",
                    RequestDelivery::NotSubmitted,
                ))
            } else {
                None
            };
            (tripped_log, warn, st.pinned_client.clone())
        };

        if should_warn {
            tracing::warn!(
                scope = GUARD_SCOPE,
                pinned_client = %pinned_copy,
                upstream_latest_release = %clean,
                "google-plan upstream client release drift detected"
            );
        }
        if let Some((seq, safe_code, safe_field, _)) = tripped_log {
            tracing::error!(
                scope = GUARD_SCOPE,
                code = %safe_code,
                field = %safe_field,
                seq,
                "google-plan protocol guard tripped; fail-closed until reset"
            );
        }
    }

    fn should_warn_watch_error(&self, now: i64) -> bool {
        let mut st = self.state.lock();
        let should = st
            .last_watch_err_warn_at
            .is_none_or(|prev| now.saturating_sub(prev) >= WATCH_ERROR_WARN_INTERVAL_SECS);
        if should {
            st.last_watch_err_warn_at = Some(now);
        }
        should
    }
}

/// 检查滑动窗口内是否存在至少 `MULTI_ACCOUNT_DRIFT_THRESHOLD` (=2) 条既跨不同账号又跨不同逻辑请求的独立观察。
fn has_independent_multi_account_pair(bucket: &HashMap<(String, String), i64>) -> bool {
    if bucket.len() < MULTI_ACCOUNT_DRIFT_THRESHOLD {
        return false;
    }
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

fn www_authenticate_requires_dpop(headers: &HeaderMap) -> bool {
    let mut has_bearer = false;
    let mut has_dpop = false;

    for val in headers.get_all("www-authenticate") {
        let Ok(s) = val.to_str() else {
            continue;
        };
        let lower = s.to_ascii_lowercase();
        if EXPLICIT_DPOP_HEADER_NEEDLES
            .iter()
            .any(|needle| lower.contains(needle))
        {
            return true;
        }
        scan_www_auth_schemes(s, &mut has_bearer, &mut has_dpop);
    }

    has_dpop && !has_bearer
}

fn scan_www_auth_schemes(raw: &str, has_bearer: &mut bool, has_dpop: &mut bool) {
    let bytes = raw.as_bytes();
    let len = bytes.len();
    let mut i = 0;
    let mut at_item_start = true;
    let mut in_quotes = false;
    let mut escaped = false;

    while i < len {
        if in_quotes {
            let b = bytes[i];
            if escaped {
                escaped = false;
            } else if b == b'\\' {
                escaped = true;
            } else if b == b'"' {
                in_quotes = false;
            }
            i += 1;
            continue;
        }

        if at_item_start {
            while i < len && (bytes[i].is_ascii_whitespace() || bytes[i] == b',') {
                i += 1;
            }
            let start = i;
            while i < len
                && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'-' || bytes[i] == b'_')
            {
                i += 1;
            }
            let tok = &raw[start..i];
            let mut lookahead = i;
            while lookahead < len && bytes[lookahead].is_ascii_whitespace() {
                lookahead += 1;
            }
            let is_param = lookahead < len && bytes[lookahead] == b'=';
            if !tok.is_empty() && !is_param {
                if tok.eq_ignore_ascii_case("bearer") {
                    *has_bearer = true;
                } else if tok.eq_ignore_ascii_case("dpop") {
                    *has_dpop = true;
                }
            }
            at_item_start = false;
            continue;
        }

        match bytes[i] {
            b'"' => in_quotes = true,
            b',' => at_item_start = true,
            _ => {}
        }
        i += 1;
    }
}

fn is_404_endpoint_removal(combined_lower: &str, raw_message_trimmed: &str) -> bool {
    if HTTP_404_EXPLICIT_ROUTE_REMOVAL_NEEDLES
        .iter()
        .any(|needle| combined_lower.contains(needle))
    {
        return true;
    }
    let is_entity_or_model = combined_lower.contains("model")
        || combined_lower.contains("requested entity was not found")
        || combined_lower.contains("interaction ")
        || combined_lower.contains("interaction_id")
        || combined_lower.contains("continuation");
    if is_entity_or_model {
        return false;
    }
    if HTTP_404_ENDPOINT_PATH_NEEDLES
        .iter()
        .any(|needle| combined_lower.contains(needle))
    {
        return true;
    }
    let msg_lower = raw_message_trimmed.to_ascii_lowercase();
    msg_lower.is_empty()
        || matches!(
            msg_lower.as_str(),
            "not found" | "404" | "404 not found" | "page not found"
        )
}

fn format_guard_error(
    code: &str,
    field: &str,
    seq: u64,
    delivery: RequestDelivery,
) -> UpstreamError {
    let msg = format!(
        "guard_blocked: scope={GUARD_SCOPE} code={code} field={field} seq={seq}"
    );
    UpstreamError::new(UpstreamErrorKind::GuardBlocked, msg)
        .with_status(503)
        .with_delivery(delivery)
}

fn is_active_deprecation_header(raw: &str) -> bool {
    let trimmed = raw.trim().trim_matches('"').trim();
    if trimmed.is_empty() {
        return false;
    }
    !trimmed.eq_ignore_ascii_case("false") && trimmed != "0"
}

fn truncate_notice(raw: &str, max_chars: usize) -> String {
    let clean: String = raw
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .take(max_chars)
        .collect();
    clean.trim().to_string()
}

fn sanitize_token(raw: &str) -> String {
    let mut out = String::new();
    for ch in raw.trim().chars() {
        if out.len() >= 64 {
            break;
        }
        if ch.is_ascii_alphanumeric() || matches!(ch, '.' | '_' | '-' | ':') {
            out.push(ch);
        } else {
            out.push('_');
        }
    }
    let trimmed = out.trim_matches('_');
    if trimmed.is_empty() {
        "unknown".to_string()
    } else {
        trimmed.to_string()
    }
}

fn strip_v_prefix(raw: &str) -> String {
    let s = raw.trim();
    s.strip_prefix('v')
        .or_else(|| s.strip_prefix('V'))
        .unwrap_or(s)
        .trim()
        .to_string()
}

fn extract_client_version(pinned_client: &str) -> String {
    let part = pinned_client
        .trim()
        .rsplit_once('/')
        .map(|(_, ver)| ver)
        .unwrap_or(pinned_client);
    strip_v_prefix(part)
}

#[derive(Debug, PartialEq, Eq)]
struct Semver {
    major: u64,
    minor: u64,
    patch: u64,
    prerelease: Option<String>,
}

fn parse_semver(raw: &str) -> Option<Semver> {
    let clean = strip_v_prefix(raw);
    let without_build = clean.split_once('+').map(|(a, _)| a).unwrap_or(&clean);
    let (core, pre) = match without_build.split_once('-') {
        Some((c, p)) => (c, (!p.is_empty()).then(|| p.to_string())),
        None => (without_build, None),
    };
    let mut parts = core.split('.');
    let major: u64 = parts.next()?.parse().ok()?;
    let minor: u64 = parts.next()?.parse().ok()?;
    let patch: u64 = parts.next().unwrap_or("0").parse().ok()?;
    if parts.next().is_some() {
        return None;
    }
    Some(Semver {
        major,
        minor,
        patch,
        prerelease: pre,
    })
}

pub fn is_newer_semver(latest: &str, pinned: &str) -> bool {
    let (Some(l), Some(p)) = (parse_semver(latest), parse_semver(pinned)) else {
        return false;
    };
    match (l.major, l.minor, l.patch).cmp(&(p.major, p.minor, p.patch)) {
        std::cmp::Ordering::Greater => true,
        std::cmp::Ordering::Less => false,
        std::cmp::Ordering::Equal => match (&l.prerelease, &p.prerelease) {
            (None, Some(_)) => true,
            (Some(_), None) | (None, None) => false,
            (Some(lp), Some(pp)) => lp > pp,
        },
    }
}

pub fn resolve_watch_url(cfg: &Value) -> Option<String> {
    if let Some(v) = cfg.get("upstream_watch_url").and_then(Value::as_str) {
        return normalize_watch_url(v);
    }
    if let Ok(v) = std::env::var("GOOGLE_PLAN_UPSTREAM_WATCH_URL") {
        return normalize_watch_url(&v);
    }
    // 默认关闭 GitHub release 外联检测，避免在未显式开启时静默发起不经 worker 出口的外联请求。
    None
}

fn normalize_watch_url(raw: &str) -> Option<String> {
    let s = raw.trim();
    if s.is_empty() || s.eq_ignore_ascii_case("off") || s.eq_ignore_ascii_case("false") {
        None
    } else if s.eq_ignore_ascii_case("default") {
        Some(DEFAULT_UPSTREAM_WATCH_URL.to_string())
    } else {
        Some(s.to_string())
    }
}

pub async fn check_upstream_release_once(
    http: &reqwest::Client,
    watch_url: &str,
    guard: &ProtocolGuard,
) {
    let resp = match http
        .get(watch_url)
        .timeout(WATCH_HTTP_TIMEOUT)
        .header("User-Agent", "caio-google-plan-watcher/1.0")
        .header("Accept", "application/vnd.github+json")
        .send()
        .await
    {
        Ok(r) => r,
        Err(e) => {
            if guard.should_warn_watch_error(now_unix()) {
                tracing::warn!(
                    scope = GUARD_SCOPE,
                    error = %e,
                    "google-plan upstream release check failed (non-fatal)"
                );
            } else {
                tracing::debug!(error = %e, "google-plan upstream release check failed (non-fatal, rate-limited)");
            }
            return;
        }
    };
    if !resp.status().is_success() {
        let status = resp.status().as_u16();
        if guard.should_warn_watch_error(now_unix()) {
            tracing::warn!(
                scope = GUARD_SCOPE,
                status,
                "google-plan upstream release check returned non-2xx (non-fatal)"
            );
        } else {
            tracing::debug!(
                status,
                "google-plan upstream release check returned non-2xx (non-fatal, rate-limited)"
            );
        }
        return;
    }
    let val = match resp.json::<Value>().await {
        Ok(v) => v,
        Err(e) => {
            if guard.should_warn_watch_error(now_unix()) {
                tracing::warn!(
                    scope = GUARD_SCOPE,
                    error = %e,
                    "google-plan upstream release check returned invalid JSON (non-fatal)"
                );
            } else {
                tracing::debug!(error = %e, "google-plan upstream release check returned invalid JSON (non-fatal, rate-limited)");
            }
            return;
        }
    };
    if let Some(tag) = val.get("tag_name").and_then(Value::as_str) {
        guard.record_release_check(tag, now_unix());
    }
}

pub fn spawn_release_watcher(
    handle: &tokio::runtime::Handle,
    http: reqwest::Client,
    watch_url: String,
    guard: &Arc<ProtocolGuard>,
) {
    let weak: Weak<ProtocolGuard> = Arc::downgrade(guard);
    handle.spawn(async move {
        let mut ticker = tokio::time::interval(UPSTREAM_WATCH_INTERVAL);
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            ticker.tick().await;
            let Some(g) = weak.upgrade() else {
                break;
            };
            check_upstream_release_once(&http, &watch_url, &g).await;
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::StatusCode;
    use axum::routing::get;
    use axum::{Json, Router};

    #[test]
    fn semver_comparison_and_prefix_handling() {
        assert!(is_newer_semver("v2.5.2", "2.5.1"));
        assert!(is_newer_semver("2.6.0", "2.5.1"));
        assert!(!is_newer_semver("v2.5.1", "2.5.1"));
        assert!(!is_newer_semver("v2.5.0", "2.5.1"));
        assert!(is_newer_semver("2.5.1", "2.5.1-rc.1"));
        assert!(!is_newer_semver("2.5.1-rc.1", "2.5.1"));
        assert!(!is_newer_semver("not-a-version", "2.5.1"));
    }

    #[test]
    fn sanitize_token_strips_secrets_and_whitespace() {
        assert_eq!(sanitize_token("interaction.new_event"), "interaction.new_event");
        assert_eq!(sanitize_token("bad field with spaces\nsecret"), "bad_field_with_spaces_secret");
        assert_eq!(sanitize_token("   "), "unknown");
    }

    #[test]
    fn watch_url_resolution() {
        // 默认关闭，不发起隐式 GitHub release 外联
        if std::env::var_os("GOOGLE_PLAN_UPSTREAM_WATCH_URL").is_none() {
            assert_eq!(resolve_watch_url(&json!({})), None);
        }
        assert_eq!(resolve_watch_url(&json!({"upstream_watch_url": "off"})), None);
        assert_eq!(resolve_watch_url(&json!({"upstream_watch_url": ""})), None);
        assert_eq!(
            resolve_watch_url(&json!({"upstream_watch_url": "default"})).as_deref(),
            Some(DEFAULT_UPSTREAM_WATCH_URL)
        );
        assert_eq!(
            resolve_watch_url(&json!({"upstream_watch_url": "http://127.0.0.1/rel"})).as_deref(),
            Some("http://127.0.0.1/rel")
        );
    }

    #[tokio::test]
    async fn release_watcher_observes_drift_and_trips_only_in_strict_mode() {
        let app = Router::new()
            .route("/newer", get(|| async { Json(json!({"tag_name": "v2.6.0"})) }))
            .route("/same", get(|| async { Json(json!({"tag_name": "v2.5.1"})) }))
            .route("/outage", get(|| async { StatusCode::INTERNAL_SERVER_ERROR }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        let http = reqwest::Client::builder().no_proxy().build().unwrap();

        let g_warn = ProtocolGuard::new("opencode/2.5.1", false);
        check_upstream_release_once(&http, &format!("http://{addr}/same"), &g_warn).await;
        assert_eq!(g_warn.snapshot()["release_drift"], false);
        assert!(!g_warn.is_tripped());

        check_upstream_release_once(&http, &format!("http://{addr}/newer"), &g_warn).await;
        assert_eq!(g_warn.snapshot()["release_drift"], true);
        assert!(!g_warn.is_tripped());

        let g_strict = ProtocolGuard::new("opencode/2.5.1", true);
        check_upstream_release_once(&http, &format!("http://{addr}/outage"), &g_strict).await;
        assert!(!g_strict.is_tripped());

        check_upstream_release_once(&http, &format!("http://{addr}/newer"), &g_strict).await;
        assert!(g_strict.is_tripped());
        let err = g_strict.check_before_send().unwrap_err();
        assert_eq!(err.kind, UpstreamErrorKind::GuardBlocked);
        assert!(err.message.contains("code=client_version_drift"));
    }

    #[test]
    fn http_400_body_substrings_never_trip_guard_even_across_many_accounts() {
        let g = ProtocolGuard::new("opencode/2.5.1", false);
        // C1 Vector A: HTTP 400 echoing user strings ("unsupported client", "pilot ended", "dpop required")
        // MUST NEVER latch global guard even across multiple accounts!
        for (i, msg) in [
            "Unsupported MIME type: unsupported client",
            "Bad request: pilot ended",
            "Invalid field: dpop required",
            "This client version is no longer supported.",
            "Hardware attestation failed on parameter",
        ]
        .iter()
        .enumerate()
        {
            assert!(
                g.inspect_http_error_for_account(
                    &format!("acc-{i}"),
                    400,
                    None,
                    msg,
                    RequestDelivery::NotSubmitted,
                )
                .is_none(),
                "HTTP 400 body substring must NEVER latch global guard: {msg}"
            );
        }
        assert!(!g.is_tripped());

        // Structured HTTP_DRIFT_REASONS on HTTP 400 requires 2 distinct accounts
        assert!(g
            .inspect_http_error_for_account(
                "acc-1",
                400,
                Some("UPGRADE_REQUIRED"),
                "Bad Request",
                RequestDelivery::NotSubmitted,
            )
            .is_none());
        assert!(!g.is_tripped());
        // Same account again does NOT reach threshold 2
        assert!(g
            .inspect_http_error_for_account(
                "acc-1",
                400,
                Some("UPGRADE_REQUIRED"),
                "Bad Request",
                RequestDelivery::NotSubmitted,
            )
            .is_none());
        assert!(!g.is_tripped());
        // Second distinct account latches!
        let err = g
            .inspect_http_error_for_account(
                "acc-2",
                400,
                Some("UPGRADE_REQUIRED"),
                "Bad Request",
                RequestDelivery::NotSubmitted,
            )
            .expect("2 distinct accounts with structured reason must latch");
        assert_eq!(err.kind, UpstreamErrorKind::GuardBlocked);
        assert!(g.is_tripped());
    }

    #[test]
    fn http_403_426_404_405_410_require_multi_account_threshold() {
        let cases = [
            (426u16, None, "Upgrade Required"),
            (403, None, "Unsupported client version; please upgrade your client."),
            (403, None, "Minimum client version 3.0.0 is required."),
            (403, None, "Client version is deprecated."),
            (403, None, "Hardware attestation check failed."),
            (403, None, "The 3P pilot has ended."),
            (403, Some("UNSUPPORTED_CLIENT_VERSION"), "Forbidden"),
            (404, None, "<html><title>Error 404 (Not Found)</title></html>"),
            (404, None, "The requested URL /v1beta/interactions:createPerUserQuota was not found on this server."),
            (405, None, "Method Not Allowed"),
            (410, None, "Endpoint has been retired"),
        ];
        for (status, reason, msg) in cases {
            let g = ProtocolGuard::new("opencode/2.5.1", false);
            // Single broken proxy / single account hitting repeatedly MUST NOT latch global guard!
            for _ in 0..5 {
                assert!(
                    g.inspect_http_error_for_account(
                        "broken-proxy-acc",
                        status,
                        reason,
                        msg,
                        RequestDelivery::NotSubmitted,
                    )
                    .is_none(),
                    "single account must not brick pool for status={status} msg={msg}"
                );
            }
            assert!(!g.is_tripped());

            // Second distinct account latches global guard!
            let err = g
                .inspect_http_error_for_account(
                    "second-acc",
                    status,
                    reason,
                    msg,
                    RequestDelivery::NotSubmitted,
                )
                .unwrap_or_else(|| panic!("expected multi-account latch for status={status} msg={msg}"));
            assert_eq!(err.kind, UpstreamErrorKind::GuardBlocked);
            assert!(g.is_tripped());
        }
    }

    #[test]
    fn silent_empty_output_ignores_stop_sequences_low_max_tokens_thinking_only_and_uses_multi_account() {
        let g = ProtocolGuard::new("opencode/2.5.1", false);

        // Ignored legitimate cases (even across many accounts)
        for (i, ctx) in [
            SilentEmptyContext {
                account_id: "acc-1",
                request_key: "req-1",
                status: Some("completed"),
                total_output_tokens: 5,
                emitted_answer_content: false,
                thinking_only_output: false,
                has_stop_sequences: true,
                low_max_tokens: false,
            },
            SilentEmptyContext {
                account_id: "acc-2",
                request_key: "req-2",
                status: Some("completed"),
                total_output_tokens: 5,
                emitted_answer_content: false,
                thinking_only_output: false,
                has_stop_sequences: false,
                low_max_tokens: true,
            },
            SilentEmptyContext {
                account_id: "acc-3",
                request_key: "req-3",
                status: Some("completed"),
                total_output_tokens: 5,
                emitted_answer_content: false,
                thinking_only_output: true,
                has_stop_sequences: false,
                low_max_tokens: false,
            },
        ]
        .into_iter()
        .enumerate()
        {
            assert!(
                g.inspect_silent_empty_output(ctx).is_ok(),
                "case {i} must be ignored without error or trip"
            );
            assert!(!g.is_tripped());
        }

        // Genuine suspect silent empty output: 1st account returns EmptyResponse without latching
        let e1 = g
            .inspect_silent_empty_output(SilentEmptyContext {
                account_id: "acc-a",
                request_key: "req-a",
                status: Some("completed"),
                total_output_tokens: 42,
                emitted_answer_content: false,
                thinking_only_output: false,
                has_stop_sequences: false,
                low_max_tokens: false,
            })
            .expect_err("1st account must return EmptyResponse");
        assert_eq!(e1.kind, UpstreamErrorKind::EmptyResponse);
        assert!(!g.is_tripped());

        // Same account repeating still returns EmptyResponse without latching
        let e1_again = g
            .inspect_silent_empty_output(SilentEmptyContext {
                account_id: "acc-a",
                request_key: "req-a2",
                status: Some("completed"),
                total_output_tokens: 42,
                emitted_answer_content: false,
                thinking_only_output: false,
                has_stop_sequences: false,
                low_max_tokens: false,
            })
            .expect_err("same account repeat must not latch");
        assert_eq!(e1_again.kind, UpstreamErrorKind::EmptyResponse);
        assert!(!g.is_tripped());

        // H6: Same logical request_key retried on 2nd account must NOT latch!
        let g_retry = ProtocolGuard::new("opencode/2.5.1", false);
        assert_eq!(
            g_retry
                .inspect_silent_empty_output(SilentEmptyContext {
                    account_id: "acc-a",
                    request_key: "same-req",
                    status: Some("completed"),
                    total_output_tokens: 42,
                    emitted_answer_content: false,
                    thinking_only_output: false,
                    has_stop_sequences: false,
                    low_max_tokens: false,
                })
                .unwrap_err()
                .kind,
            UpstreamErrorKind::EmptyResponse
        );
        assert_eq!(
            g_retry
                .inspect_silent_empty_output(SilentEmptyContext {
                    account_id: "acc-b",
                    request_key: "same-req",
                    status: Some("completed"),
                    total_output_tokens: 42,
                    emitted_answer_content: false,
                    thinking_only_output: false,
                    has_stop_sequences: false,
                    low_max_tokens: false,
                })
                .unwrap_err()
                .kind,
            UpstreamErrorKind::EmptyResponse
        );
        assert!(!g_retry.is_tripped());

        // 2nd distinct account AND distinct request latches global guard!
        let e2 = g
            .inspect_silent_empty_output(SilentEmptyContext {
                account_id: "acc-b",
                request_key: "req-b",
                status: Some("completed"),
                total_output_tokens: 42,
                emitted_answer_content: false,
                thinking_only_output: false,
                has_stop_sequences: false,
                low_max_tokens: false,
            })
            .expect_err("2nd distinct account must latch GuardBlocked");
        assert_eq!(e2.kind, UpstreamErrorKind::GuardBlocked);
        assert!(e2.message.contains("code=empty_output_schema_drift"));
        assert!(g.is_tripped());

        // Reset clears drift observations too
        g.reset();
        assert!(!g.is_tripped());
        let after_reset = g
            .inspect_silent_empty_output(SilentEmptyContext {
                account_id: "acc-c",
                request_key: "req-c",
                status: Some("completed"),
                total_output_tokens: 10,
                emitted_answer_content: false,
                thinking_only_output: false,
                has_stop_sequences: false,
                low_max_tokens: false,
            })
            .expect_err("1st account after reset must return EmptyResponse");
        assert_eq!(after_reset.kind, UpstreamErrorKind::EmptyResponse);
        assert!(!g.is_tripped());
    }

    #[test]
    fn completed_usage_rejects_empty_object_and_catches_rename() {
        let g = ProtocolGuard::new("opencode/2.5.1", false);

        // No emitted content -> allowed
        assert!(g
            .inspect_completed_usage(&json!({"usage": {}}), 0, 0, 0, 0, false, false)
            .is_ok());

        // Emitted content + status_update already supplied hop usage -> empty {} on completed allowed
        assert!(g
            .inspect_completed_usage(&json!({"usage": {}}), 100, 0, 10, 0, false, true)
            .is_ok());

        // M13: Non-integer / stringified usage counters MUST trip usage_schema_drift instead of silent zero billing
        for bad_usage in [
            json!({"usage": {"total_output_tokens": "42"}}),
            json!({"usage": {"total_input_tokens": -5}}),
            json!({"usage": {"total_output_tokens": 12.5}}),
            json!({"usage": {"total_output_tokens": null}}),
        ] {
            let g_bad = ProtocolGuard::new("opencode/2.5.1", false);
            let err = g_bad
                .inspect_completed_usage(&bad_usage, 0, 0, 0, 0, false, true)
                .expect_err("non-u64 usage must trip usage_schema_drift");
            assert_eq!(err.kind, UpstreamErrorKind::GuardBlocked);
            assert!(g_bad.is_tripped());
        }

        // M5: Emitted content + empty {} usage with ZERO hop usage MUST trip usage_schema_drift!
        let err_empty = g
            .inspect_completed_usage(&json!({"usage": {}}), 0, 0, 0, 0, false, true)
            .expect_err("empty usage {} with emitted content must trip usage_schema_drift");
        assert_eq!(err_empty.kind, UpstreamErrorKind::GuardBlocked);
        assert!(err_empty.message.contains("code=usage_schema_drift"));
        assert!(g.is_tripped());

        // Complete rename trips guard
        let g2 = ProtocolGuard::new("opencode/2.5.1", false);
        let err_ren = g2
            .inspect_completed_usage(
                &json!({"usage": {"prompt_token_count": 42, "candidates_token_count": 10}}),
                0,
                0,
                0,
                0,
                false,
                true,
            )
            .expect_err("renamed usage must trip");
        assert_eq!(err_ren.kind, UpstreamErrorKind::GuardBlocked);
        assert!(g2.is_tripped());
    }

    #[test]
    fn www_authenticate_optional_bearer_plus_dpop_does_not_trip_but_dpop_only_or_explicit_does() {
        use reqwest::header::HeaderValue;

        let g_opt1 = ProtocolGuard::new("opencode/2.5.1", false);
        let mut h_opt1 = HeaderMap::new();
        h_opt1.insert(
            "www-authenticate",
            HeaderValue::from_static(r#"Bearer realm="api", error="invalid_token", DPoP algs="ES256""#),
        );
        g_opt1
            .inspect_inference_headers(401, &h_opt1, RequestDelivery::NotSubmitted)
            .expect("Bearer + optional DPoP in one header must NOT trip");
        assert!(!g_opt1.is_tripped());

        let g_dpop_only = ProtocolGuard::new("opencode/2.5.1", false);
        let mut h_dpop_only = HeaderMap::new();
        h_dpop_only.insert(
            "www-authenticate",
            HeaderValue::from_static(r#"DPoP realm="api", algs="ES256""#),
        );
        let err = g_dpop_only
            .inspect_inference_headers(401, &h_dpop_only, RequestDelivery::NotSubmitted)
            .expect_err("DPoP-only challenge must trip");
        assert_eq!(err.kind, UpstreamErrorKind::GuardBlocked);
        assert!(g_dpop_only.is_tripped());
    }

    #[test]
    fn strict_release_watcher_does_not_retrip_same_release_after_reset_and_rate_limits_err_warn() {
        let g = ProtocolGuard::new("opencode/2.5.1", true);
        g.record_release_check("v2.6.0", 1_000);
        assert!(g.is_tripped());
        g.reset();
        assert!(!g.is_tripped());
        g.record_release_check("v2.6.0", 1_000 + 6 * 3600);
        assert!(!g.is_tripped());
        g.record_release_check("v2.7.0", 1_000 + 12 * 3600);
        assert!(g.is_tripped());
        assert!(g.should_warn_watch_error(10_000));
        assert!(!g.should_warn_watch_error(10_100));
        assert!(g.should_warn_watch_error(10_000 + WATCH_ERROR_WARN_INTERVAL_SECS));
    }

    #[test]
    fn oauth_invalid_client_scoped_to_default() {
        let g = ProtocolGuard::new("opencode/2.5.1", false);
        assert!(g.inspect_oauth_refresh_error(401, "invalid_client", false).is_none());
        assert!(!g.is_tripped());
        let err = g
            .inspect_oauth_refresh_error(401, "invalid_client", true)
            .expect("default client invalid_client must trip guard");
        assert_eq!(err.kind, UpstreamErrorKind::GuardBlocked);
        assert!(g.is_tripped());
    }

    #[test]
    fn reset_if_seq_rejects_stale_seq_and_preserves_newer_trip() {
        let g = ProtocolGuard::new("opencode/2.5.1", false);
        let _ = g.trip("old_drift", "field_a", RequestDelivery::NotSubmitted);
        assert_eq!(g.snapshot()["seq"].as_u64(), Some(1));
        assert!(g.is_tripped());

        // Simulating a second trip advancing seq from 1 -> 2 before stale reset arrives.
        let _ = g.trip("new_drift", "field_b", RequestDelivery::NotSubmitted);
        assert_eq!(g.snapshot()["seq"].as_u64(), Some(2));

        // Stale expected_seq=1 must fail with Err(2) and leave seq=2 tripped intact!
        assert_eq!(g.reset_if_seq(Some(1)), Err(2));
        assert!(g.is_tripped());
        assert_eq!(g.snapshot()["code"].as_str(), Some("new_drift"));

        // Matching expected_seq=2 succeeds and clears the latch while preserving monotonic seq=2.
        assert_eq!(g.reset_if_seq(Some(2)), Ok(2));
        assert!(!g.is_tripped());
        assert_eq!(g.snapshot()["seq"].as_u64(), Some(2));
    }
}
