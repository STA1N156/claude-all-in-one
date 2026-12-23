//! `KiloProvider` —— Kilo Gateway (ChatGPT SIWC) 完整 `gw_core::provider::Provider` 实现。
//!
//! 审计加固要点（C1 / C3 / C4 / C5 / H3 / H4 / H5 / M5）：
//! - `chat_native()` 发包前强校验按账号 TTL 内的实测 `/api/v1/models` BYOK 目录（单飞懒刷新，防未校验/解绑号误烧余额）；
//! - `account_quota()` 严格零网络 I/O（与 `quota_is_local() == true` 契约一致）；
//! - `refresh_auth()` / `model_catalog()` / `chat_native()` 全链路携带 `GuardEpochs` 代际快照，阻断在途旧请求污染新态；
//! - `AuthExchangeError::ContractDrift` 经滑窗多号确认（单号漂移仅隔离单号，双号确认才锁整池）；
//! - `rendered_payloads` 与 `diagnostics` 改用 `parking_lot::Mutex` 并强制条目数与单条字节硬上限；
//! - `WorkerEgress` 自定义脱敏 `Debug`，`chat()` 对外文案零 `"Kilo"` 厂商指纹。

use std::collections::{HashMap, HashSet};
use std::net::IpAddr;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use gw_core::account::{Account, FieldSpec, FieldType};
use gw_core::error::{RequestDelivery, UpstreamError, UpstreamErrorKind};
use gw_core::model::ModelInfo;
use gw_core::provider::{
    AccountQuota, CallCtx, ChatRequest, ChatStream, NativeDiagnostics, NativeRequest, NativeStream,
    Provider, QuotaWindow,
};
use parking_lot::Mutex;
use ring::rand::{SecureRandom, SystemRandom};
use rustls_aws::RootCertStore;
use serde_json::{Map, Value};

use crate::auth::{
    jittered_refresh_lead_secs, now_unix, refresh_gateway_account, AuthExchangeError,
    DEFAULT_PROFILE_URL, DEFAULT_UTS_BASE_URL, REFRESH_TOKEN_LIFETIME_SECS,
};
use crate::dpop::DpopKey;
use crate::guard::{
    is_enkrypt_guardrail_rejection, logical_request_key, DriftInspection, GuardEpochs,
    ProtocolGuard,
};
use crate::identity::{
    build_responses_headers, KiloIdentity, KiloSessionIdCache, ResponsesHeaderContext,
    UA_RESPONSES_INFERENCE,
};
use crate::models::{
    AccountModelRegistry, ModelResolveStatus, DEFAULT_MODELS_URL,
    DEFAULT_RESPONSES_URL,
};
use crate::rewrite::KiloPromptRewriter;
use crate::stream::{
    open_native_stream_with_bridge, DiagnosticsStore, SUBSCRIPTION_SHARING_LIMIT_FALLBACK_COOLDOWN_SECS,
};
use crate::transport::{
    self, redact_proxy_url, validate_proxy_url, AccountTransportPool, TransportConfig,
    TransportError,
};
use crate::wire::{build_kilo_responses_request, DEFAULT_MAX_OUTPUT_TOKENS};

const MAX_RENDERED_PAYLOAD_ENTRIES: usize = 512;
const MAX_RENDERED_PAYLOAD_BYTES: usize = 256 * 1024;

static ACCOUNT_SCHEMA: &[FieldSpec] = &[
    FieldSpec::new(
        "refresh_token",
        "Kilo Refresh Token",
        FieldType::Password,
        true,
    )
    .with_help("30 天有效（kilo_rt_*，不轮换），推荐通过 /admin 一键 Device Code 上号"),
    FieldSpec::new(
        "dpop_key",
        "ES256 DPoP 私钥 (PKCS#8 base64)",
        FieldType::Password,
        true,
    )
    .with_help("与该账号 refresh_token 绑定的持久化 P-256 私钥"),
    FieldSpec::new("machine_id", "Kilo Machine ID (UUIDv4)", FieldType::String, false)
        .with_help("留空则按 account_id 确定性派生固定 UUIDv4，跨重启恒定"),
    FieldSpec::new(
        "access_token",
        "Gateway Access Token (kilo-gateway)",
        FieldType::Password,
        false,
    ),
    FieldSpec::new(
        "expires_at",
        "Access Token 过期时间 (RFC3339)",
        FieldType::String,
        false,
    ),
    FieldSpec::new(
        "auth_issued_at",
        "最近授权时间 (RFC3339)",
        FieldType::String,
        false,
    ),
    FieldSpec::new(
        "organization_id",
        "Kilo Organization ID（个人号留空）",
        FieldType::String,
        false,
    ),
    FieldSpec::new("proxy", "账号专属出口代理 URL", FieldType::String, false)
        .with_help("支持 http / https / socks5 / socks5h，与刷新/查目录/推理严格绑定同一出口"),
    FieldSpec::new(
        "linked_codex_account_id",
        "关联的池内 Codex(GPT) 账号 ID",
        FieldType::String,
        false,
    )
    .with_help("可选：关联已入池的 codex 账号以在管理面板实时展示 GPT 邮箱、套餐与剩余额度"),
    FieldSpec::new("linked_gpt_email", "关联 GPT 邮箱（池外登记）", FieldType::String, false),
    FieldSpec::new(
        "linked_gpt_plan",
        "关联 GPT 套餐（pro / plus / go / team）",
        FieldType::String,
        false,
    ),
    FieldSpec::new("linked_gpt_note", "关联 GPT 备注", FieldType::String, false),
];

#[derive(Clone)]
pub struct KiloEndpoints {
    pub uts_base_url: String,
    pub profile_url: String,
    pub models_url: String,
    pub responses_url: String,
}

impl Default for KiloEndpoints {
    fn default() -> Self {
        Self {
            uts_base_url: DEFAULT_UTS_BASE_URL.to_owned(),
            profile_url: DEFAULT_PROFILE_URL.to_owned(),
            models_url: DEFAULT_MODELS_URL.to_owned(),
            responses_url: DEFAULT_RESPONSES_URL.to_owned(),
        }
    }
}

#[derive(Clone, Default)]
pub enum WorkerEgress {
    #[default]
    Direct,
    LocalIp(IpAddr),
    Proxy(String),
}

impl std::fmt::Debug for WorkerEgress {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Direct => f.write_str("Direct"),
            Self::LocalIp(ip) => f.debug_tuple("LocalIp").field(ip).finish(),
            Self::Proxy(p) => f.debug_tuple("Proxy").field(&redact_proxy_url(p)).finish(),
        }
    }
}

pub struct KiloProvider {
    endpoints: KiloEndpoints,
    worker_egress: WorkerEgress,
    default_proxy: parking_lot::RwLock<Option<String>>,
    ca_certificate: Option<PathBuf>,
    tls_roots_override: Option<RootCertStore>,
    upstream_timeout_secs: AtomicU64,
    max_output_tokens_cap: AtomicU32,
    transport_pool: Arc<AccountTransportPool>,
    models: Arc<AccountModelRegistry>,
    /// 按账号单飞锁：防止并发冷启请求同时轰炸 `GET /api/v1/models`。
    catalog_locks: Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
    rewriter: Arc<KiloPromptRewriter>,
    guard: Arc<ProtocolGuard>,
    diagnostics: DiagnosticsStore,
    rendered_payloads: Mutex<HashMap<(String, String), (String, Instant)>>,
    session_ids: KiloSessionIdCache,
    refresh_jitter_salt: [u8; 16],
}

impl std::fmt::Debug for KiloProvider {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("KiloProvider")
            .field("responses_url", &self.endpoints.responses_url)
            .field("models_url", &self.endpoints.models_url)
            .field("worker_egress", &self.worker_egress)
            .field("prompt_rewrite_rev", &self.rewriter.rev())
            .finish_non_exhaustive()
    }
}

fn gen_salt() -> [u8; 16] {
    let mut s = [0u8; 16];
    let _ = SystemRandom::new().fill(&mut s);
    s
}

fn validate_endpoint_url(name: &str, raw: &str) -> anyhow::Result<String> {
    let trimmed = raw.trim();
    let parsed = url::Url::parse(trimmed)
        .map_err(|e| anyhow::anyhow!("kilo {name} URL 无效: {e}"))?;
    let host = parsed
        .host_str()
        .filter(|h| !h.is_empty())
        .ok_or_else(|| anyhow::anyhow!("kilo {name} URL 缺少主机名"))?;
    let scheme = parsed.scheme().to_ascii_lowercase();
    let allowed = scheme == "https"
        || (cfg!(test)
            && scheme == "http"
            && matches!(host, "127.0.0.1" | "localhost" | "::1" | "[::1]"));
    if !allowed {
        anyhow::bail!("kilo {name} 必须使用 https://（收到 scheme={scheme}）");
    }
    Ok(trimmed.to_owned())
}

fn parse_worker_egress(cfg: &Value) -> anyhow::Result<WorkerEgress> {
    if let Some(proxy) = cfg
        .get("worker_proxy")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        validate_proxy_url(proxy).map_err(|e| anyhow::anyhow!("worker_proxy 无效: {e}"))?;
        return Ok(WorkerEgress::Proxy(proxy.to_owned()));
    }
    if let Some(ip_str) = cfg
        .get("worker_local_ip")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        let ip: IpAddr = ip_str
            .parse()
            .map_err(|e| anyhow::anyhow!("worker_local_ip 无效: {e}"))?;
        return Ok(WorkerEgress::LocalIp(ip));
    }
    Ok(WorkerEgress::Direct)
}

impl KiloProvider {
    pub fn from_config_concrete(cfg: &Value) -> anyhow::Result<Arc<Self>> {
        let default_proxy = cfg
            .get("default_proxy")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned);
        if let Some(ref p) = default_proxy {
            validate_proxy_url(p).map_err(|e| anyhow::anyhow!("default_proxy 无效: {e}"))?;
        }
        let worker_egress = parse_worker_egress(cfg)?;
        let upstream_timeout_secs = cfg
            .get("upstream_timeout_secs")
            .and_then(Value::as_u64)
            .filter(|&s| s > 0)
            .unwrap_or(gw_core::config::DEFAULT_UPSTREAM_TIMEOUT_SECS);
        let max_output_tokens_cap = cfg
            .get("kilo_max_output_tokens")
            .and_then(Value::as_u64)
            .filter(|&v| v > 0 && v <= 128_000)
            .map(|v| v as u32)
            .unwrap_or(DEFAULT_MAX_OUTPUT_TOKENS);

        let resolve_ep = |key: &str, env_key: &str, default_val: &str| -> anyhow::Result<String> {
            let raw = cfg
                .get(key)
                .and_then(Value::as_str)
                .map(ToOwned::to_owned)
                .or_else(|| std::env::var(env_key).ok())
                .filter(|s| !s.trim().is_empty())
                .unwrap_or_else(|| default_val.to_owned());
            validate_endpoint_url(key, &raw)
        };

        let endpoints = KiloEndpoints {
            uts_base_url: resolve_ep(
                "kilo_uts_base_url",
                "KILO_UTS_BASE_URL",
                DEFAULT_UTS_BASE_URL,
            )?,
            profile_url: resolve_ep(
                "kilo_profile_url",
                "KILO_PROFILE_URL",
                DEFAULT_PROFILE_URL,
            )?,
            models_url: resolve_ep("kilo_models_url", "KILO_MODELS_URL", DEFAULT_MODELS_URL)?,
            responses_url: resolve_ep(
                "kilo_responses_url",
                "KILO_RESPONSES_URL",
                DEFAULT_RESPONSES_URL,
            )?,
        };

        let ca_certificate = cfg
            .get("ca_certificate")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(PathBuf::from);

        let rewriter = Arc::new(KiloPromptRewriter::new());
        if let Some(raw_rules) = cfg.get("kilo_prompt_rewrites").and_then(Value::as_str) {
            rewriter
                .apply_setting(raw_rules)
                .map_err(|e| anyhow::anyhow!("kilo_prompt_rewrites 配置无效: {e}"))?;
        }

        let guard = Arc::new(ProtocolGuard::from_env(UA_RESPONSES_INFERENCE));

        Ok(Arc::new(Self {
            endpoints,
            worker_egress,
            default_proxy: parking_lot::RwLock::new(default_proxy),
            ca_certificate,
            tls_roots_override: None,
            upstream_timeout_secs: AtomicU64::new(upstream_timeout_secs),
            max_output_tokens_cap: AtomicU32::new(max_output_tokens_cap),
            transport_pool: Arc::new(AccountTransportPool::new()),
            models: Arc::new(AccountModelRegistry::new()),
            catalog_locks: Mutex::new(HashMap::new()),
            rewriter,
            guard,
            diagnostics: Arc::new(Mutex::new(HashMap::new())),
            rendered_payloads: Mutex::new(HashMap::new()),
            session_ids: KiloSessionIdCache::default(),
            refresh_jitter_salt: gen_salt(),
        }))
    }

    pub fn from_config(cfg: &Value) -> anyhow::Result<Arc<dyn Provider>> {
        Self::from_config_concrete(cfg).map(|p| p as Arc<dyn Provider>)
    }

    pub fn with_endpoints(
        endpoints: KiloEndpoints,
        tls_roots_override: Option<RootCertStore>,
    ) -> Arc<Self> {
        Arc::new(Self {
            endpoints,
            worker_egress: WorkerEgress::Direct,
            default_proxy: parking_lot::RwLock::new(None),
            ca_certificate: None,
            tls_roots_override,
            upstream_timeout_secs: AtomicU64::new(300),
            max_output_tokens_cap: AtomicU32::new(DEFAULT_MAX_OUTPUT_TOKENS),
            transport_pool: Arc::new(AccountTransportPool::new()),
            models: Arc::new(AccountModelRegistry::new()),
            catalog_locks: Mutex::new(HashMap::new()),
            rewriter: Arc::new(KiloPromptRewriter::new()),
            guard: Arc::new(ProtocolGuard::new(UA_RESPONSES_INFERENCE, false)),
            diagnostics: Arc::new(Mutex::new(HashMap::new())),
            rendered_payloads: Mutex::new(HashMap::new()),
            session_ids: KiloSessionIdCache::default(),
            refresh_jitter_salt: gen_salt(),
        })
    }

    pub fn protocol_guard(&self) -> &Arc<ProtocolGuard> {
        &self.guard
    }

    pub fn model_registry(&self) -> &Arc<AccountModelRegistry> {
        &self.models
    }

    pub fn endpoints(&self) -> &KiloEndpoints {
        &self.endpoints
    }

    fn effective_default_proxy(&self) -> Option<String> {
        self.default_proxy.read().clone().or_else(|| match &self.worker_egress {
            WorkerEgress::Proxy(p) => Some(p.clone()),
            _ => None,
        })
    }

    pub fn transport_config_for_account(&self, account: &Account) -> TransportConfig {
        let acct_proxy = account
            .extra_str("proxy")
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned);
        let default_proxy = self.default_proxy.read().clone();
        let (proxy_url, local_ip) = if let Some(p) = acct_proxy.or(default_proxy) {
            (Some(p), None)
        } else {
            match &self.worker_egress {
                WorkerEgress::Proxy(p) => (Some(p.clone()), None),
                WorkerEgress::LocalIp(ip) => (None, Some(*ip)),
                WorkerEgress::Direct => (None, None),
            }
        };
        let idle_secs = self
            .upstream_timeout_secs
            .load(Ordering::Relaxed)
            .clamp(30, 3600);
        // 对齐官方 kilo v7.9.0 `REQUEST_TIMEOUT_MS = 300_000` 并避免 xhigh/max 长思考期间 60s 误超时
        let io_secs = idle_secs.max(300);
        let rev = self.transport_pool.current_revision();
        TransportConfig {
            proxy_url,
            local_ip,
            ca_certificate: self.ca_certificate.clone(),
            tls_roots_override: self.tls_roots_override.clone(),
            connect_timeout: Duration::from_secs(15),
            ttfb_timeout: Duration::from_secs(io_secs),
            body_read_timeout: Duration::from_secs(io_secs),
            idle_timeout: Duration::from_secs(io_secs),
            account_id: Some(account.account_id.clone()),
            pool: Some(Arc::clone(&self.transport_pool)),
            proxy_generation: (rev > 0).then_some(rev),
        }
    }

    pub fn ephemeral_transport_config(&self, proxy_url: Option<&str>) -> TransportConfig {
        let explicit = proxy_url
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned);
        let (resolved_proxy, local_ip) = if let Some(p) = explicit {
            (Some(p), None)
        } else if let Some(dp) = self.default_proxy.read().clone() {
            (Some(dp), None)
        } else {
            match &self.worker_egress {
                WorkerEgress::Proxy(p) => (Some(p.clone()), None),
                WorkerEgress::LocalIp(ip) => (None, Some(*ip)),
                WorkerEgress::Direct => (None, None),
            }
        };
        TransportConfig {
            proxy_url: resolved_proxy,
            local_ip,
            ca_certificate: self.ca_certificate.clone(),
            tls_roots_override: self.tls_roots_override.clone(),
            connect_timeout: Duration::from_secs(15),
            ttfb_timeout: Duration::from_secs(60),
            body_read_timeout: Duration::from_secs(60),
            idle_timeout: Duration::from_secs(60),
            account_id: None,
            pool: None,
            proxy_generation: None,
        }
    }

    fn catalog_lock_for(&self, account_id: &str) -> Arc<tokio::sync::Mutex<()>> {
        let mut map = self.catalog_locks.lock();
        Arc::clone(
            map.entry(account_id.to_owned())
                .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(()))),
        )
    }

    /// 推理前单飞确保该账号持有未过期的实测 BYOK 模型目录（杜绝未校验或解绑号烧付费余额，C4 修复）。
    async fn ensure_verified_model(
        &self,
        account: &Account,
        requested_model: &str,
    ) -> Result<crate::models::KiloModelEntry, UpstreamError> {
        match self
            .models
            .resolve_verified_for_account(&account.account_id, requested_model)
        {
            ModelResolveStatus::Verified(entry) => return Ok(entry),
            ModelResolveStatus::Unsupported => {
                return Err(UpstreamError::new(
                    UpstreamErrorKind::ModelNotAvailable,
                    format!(
                        "Kilo 账号 {} 未启用模型 {} 的 BYOK 路由",
                        account.account_id, requested_model
                    ),
                )
                .with_delivery(RequestDelivery::NotSubmitted));
            }
            ModelResolveStatus::NeedsRefresh => {}
        }

        // 先对已确认非 BYOK 变体（如 -fast、gpt-6*-pro、gpt-audio*，无论是否带 openai/ 前缀）快速拦截，
        // 同时不误杀实测 BYOK 可用的 gpt-5.5-pro / gpt-5.4-pro / gpt-5.2-pro。
        if crate::models::is_known_non_byok_openai_variant(requested_model) {
            return Err(UpstreamError::new(
                UpstreamErrorKind::ModelNotAvailable,
                format!("模型 {} 非 BYOK 订阅变体，已拒绝", requested_model),
            )
            .with_delivery(RequestDelivery::NotSubmitted));
        }

        let lock = self.catalog_lock_for(&account.account_id);
        let _guard = lock.lock().await;
        // 二次检查：等待单飞锁期间可能已由同伴刷新完成
        match self
            .models
            .resolve_verified_for_account(&account.account_id, requested_model)
        {
            ModelResolveStatus::Verified(entry) => return Ok(entry),
            ModelResolveStatus::Unsupported => {
                return Err(UpstreamError::new(
                    UpstreamErrorKind::ModelNotAvailable,
                    format!(
                        "Kilo 账号 {} 未启用模型 {} 的 BYOK 路由",
                        account.account_id, requested_model
                    ),
                )
                .with_delivery(RequestDelivery::NotSubmitted));
            }
            ModelResolveStatus::NeedsRefresh => {}
        }

        let _ = self.model_catalog(account).await?;
        match self
            .models
            .resolve_verified_for_account(&account.account_id, requested_model)
        {
            ModelResolveStatus::Verified(entry) => Ok(entry),
            ModelResolveStatus::Unsupported | ModelResolveStatus::NeedsRefresh => {
                Err(UpstreamError::new(
                    UpstreamErrorKind::ModelNotAvailable,
                    format!(
                        "Kilo 账号 {} 实测 /api/v1/models 确认未启用模型 {} 的 BYOK 路由",
                        account.account_id, requested_model
                    ),
                )
                .with_delivery(RequestDelivery::NotSubmitted))
            }
        }
    }

    fn store_rendered_payload(&self, request_id: &str, account_id: &str, json: String) {
        // 截断超长报文（如含多张 base64 截图），防日志缓存 OOM（H3 修复）
        let bounded = if json.len() > MAX_RENDERED_PAYLOAD_BYTES {
            let mut end = MAX_RENDERED_PAYLOAD_BYTES;
            while end > 0 && !json.is_char_boundary(end) {
                end -= 1;
            }
            format!("{}...[truncated {}B]", &json[..end], json.len() - end)
        } else {
            json
        };
        let mut map = self.rendered_payloads.lock();
        if map.len() >= MAX_RENDERED_PAYLOAD_ENTRIES {
            let cutoff = Instant::now()
                .checked_sub(Duration::from_secs(180))
                .unwrap_or_else(Instant::now);
            map.retain(|_, (_, ts)| *ts >= cutoff);
            while map.len() >= MAX_RENDERED_PAYLOAD_ENTRIES {
                let Some(oldest) = map
                    .iter()
                    .min_by_key(|(_, (_, ts))| *ts)
                    .map(|(k, _)| k.clone())
                else {
                    break;
                };
                map.remove(&oldest);
            }
        }
        map.insert(
            (request_id.to_owned(), account_id.to_owned()),
            (bounded, Instant::now()),
        );
    }
}

fn parse_rfc3339_unix(raw: &str) -> Option<i64> {
    let s = raw.trim();
    if s.len() < 20 || !s.ends_with('Z') {
        return None;
    }
    let year: i64 = s.get(0..4)?.parse().ok()?;
    let month: i64 = s.get(5..7)?.parse().ok()?;
    let day: i64 = s.get(8..10)?.parse().ok()?;
    let hour: i64 = s.get(11..13)?.parse().ok()?;
    let minute: i64 = s.get(14..16)?.parse().ok()?;
    let second: i64 = s.get(17..19)?.parse().ok()?;
    if !(1..=12).contains(&month) || !(1..=31).contains(&day) {
        return None;
    }
    let y = if month <= 2 { year - 1 } else { year };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = (y - era * 400) as u64;
    let m_adj = if month > 2 { month - 3 } else { month + 9 } as u64;
    let doy = (153 * m_adj + 2) / 5 + (day as u64) - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + (doe as i64) - 719_468;
    Some(days * 86_400 + hour * 3600 + minute * 60 + second)
}

fn build_auth_expiry_quota(account: &Account) -> Option<AccountQuota> {
    let issued_str = account.extra_str("auth_issued_at")?;
    let issued_at = parse_rfc3339_unix(issued_str)?;
    let expires_at = issued_at.saturating_add(REFRESH_TOKEN_LIFETIME_SECS);
    let now = now_unix();
    let elapsed = (now - issued_at).clamp(0, REFRESH_TOKEN_LIFETIME_SECS) as f64;
    let pct = (elapsed / (REFRESH_TOKEN_LIFETIME_SECS as f64)) * 100.0;
    let window = QuotaWindow {
        label: "30d_auth".to_owned(),
        percent_used: pct,
        reset_at: Some(expires_at),
        window_secs: Some(REFRESH_TOKEN_LIFETIME_SECS),
        model_prefixes: Vec::new(),
        exclude_prefixes: Vec::new(),
        observed_at: Some(now),
    };
    let mut quota = AccountQuota::from_windows(vec![window], Some("SIWC BYOK".to_owned()));
    quota.plan_tier = Some("SIWC_BYOK".to_owned());
    Some(quota)
}

pub(crate) fn parse_retry_after_header(headers: &[(String, String)]) -> Option<Duration> {
    if let Some(ms_str) = headers
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case("retry-after-ms"))
        .map(|(_, v)| v.trim())
    {
        if let Ok(ms) = ms_str.parse::<f64>() {
            if ms.is_finite() && ms >= 0.0 {
                let clamped = ms.ceil().clamp(0.0, 3_600_000.0) as u64;
                return Some(Duration::from_millis(clamped));
            }
        }
    }
    if let Some(raw) = headers
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case("retry-after"))
        .map(|(_, v)| v.trim())
    {
        if let Ok(secs) = raw.parse::<f64>() {
            if secs.is_finite() && secs >= 0.0 {
                let clamped_ms = (secs.min(3600.0) * 1000.0).ceil().clamp(0.0, 3_600_000.0) as u64;
                return Some(Duration::from_millis(clamped_ms));
            }
        }
        if let Some(target_unix) = parse_imf_fixdate_unix(raw) {
            let delta = target_unix.saturating_sub(now_unix());
            if delta > 0 {
                return Some(Duration::from_secs((delta as u64).min(3600)));
            }
        }
    }
    None
}

fn parse_exact_ascii_digits(raw: &str, expected_len: usize) -> Option<i64> {
    if raw.len() != expected_len || !raw.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    raw.parse::<i64>().ok()
}

fn is_leap_year(year: i64) -> bool {
    (year % 4 == 0 && year % 100 != 0) || (year % 400 == 0)
}

fn days_in_month(year: i64, month: i64) -> i64 {
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 => {
            if is_leap_year(year) {
                29
            } else {
                28
            }
        }
        _ => 0,
    }
}

/// 解析 RFC 9110 IMF-fixdate（例如 `Mon, 21 Dec 2026 11:34:18 GMT`），对齐官方 `retry.ts:67`。
/// 严格校验星期格式、纯 ASCII 位宽、闰年与每月最大天数，且全链路使用 checked 算术防溢出。
fn parse_imf_fixdate_unix(raw: &str) -> Option<i64> {
    let parts: Vec<&str> = raw.split_whitespace().collect();
    if parts.len() != 6 || parts[5] != "GMT" {
        return None;
    }
    if !matches!(
        parts[0],
        "Mon," | "Tue," | "Wed," | "Thu," | "Fri," | "Sat," | "Sun,"
    ) {
        return None;
    }
    let day = parse_exact_ascii_digits(parts[1], 2)?;
    let month: i64 = match parts[2] {
        "Jan" => 1,
        "Feb" => 2,
        "Mar" => 3,
        "Apr" => 4,
        "May" => 5,
        "Jun" => 6,
        "Jul" => 7,
        "Aug" => 8,
        "Sep" => 9,
        "Oct" => 10,
        "Nov" => 11,
        "Dec" => 12,
        _ => return None,
    };
    let year = parse_exact_ascii_digits(parts[3], 4)?;
    if !(1970..=9999).contains(&year) {
        return None;
    }
    let max_day = days_in_month(year, month);
    if !(1..=max_day).contains(&day) {
        return None;
    }
    let mut hms = parts[4].split(':');
    let hour = parse_exact_ascii_digits(hms.next()?, 2)?;
    let minute = parse_exact_ascii_digits(hms.next()?, 2)?;
    let second = parse_exact_ascii_digits(hms.next()?, 2)?;
    if hms.next().is_some()
        || !(0..=23).contains(&hour)
        || !(0..=59).contains(&minute)
        || !(0..=60).contains(&second)
    {
        return None;
    }
    let y = if month <= 2 { year - 1 } else { year };
    let era = y.div_euclid(400);
    let yoe = (y - era * 400) as u64;
    let m_adj = if month > 2 { month - 3 } else { month + 9 } as u64;
    let doy = (153 * m_adj + 2) / 5 + (day as u64) - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era.checked_mul(146_097)?.checked_add(doe as i64)?.checked_sub(719_468)?;
    days.checked_mul(86_400)?
        .checked_add(hour * 3600)?
        .checked_add(minute * 60)?
        .checked_add(second)
}

fn classify_subscription_sharing_limit_json(
    status: u16,
    body_str: &str,
    retry_after: Option<Duration>,
) -> Option<UpstreamError> {
    let val = serde_json::from_str::<Value>(body_str).ok()?;
    let err_obj = val
        .get("error")
        .filter(|v| v.is_object())
        .or_else(|| val.get("response").and_then(|r| r.get("error")).filter(|v| v.is_object()))
        .unwrap_or(&val);
    let code = err_obj
        .get("code")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .or_else(|| {
            err_obj
                .get("type")
                .and_then(Value::as_str)
                .filter(|s| !s.trim().is_empty() && *s != "error")
        })?
        .trim()
        .to_ascii_lowercase();
    if !matches!(
        code.as_str(),
        "subscription_sharing_usage_limit_exceeded" | "usage_limit_reached"
    ) {
        return None;
    }
    let msg = err_obj
        .get("message")
        .and_then(Value::as_str)
        .unwrap_or("The ChatGPT user has reached their Subscription Sharing usage limit.");
    let explicit_resets_at = err_obj
        .get("resets_at")
        .or_else(|| err_obj.get("reset_at"))
        .and_then(Value::as_i64)
        .filter(|&ts| ts > 0);
    let explicit_retry_secs = err_obj
        .get("retry_after")
        .or_else(|| err_obj.get("resets_in_seconds"))
        .and_then(Value::as_f64)
        .filter(|s| s.is_finite() && *s > 0.0);
    let reset_ts = explicit_resets_at
        .or_else(|| explicit_retry_secs.map(|s| now_unix() + (s.ceil() as i64).min(86_400)))
        .or_else(|| retry_after.map(|d| now_unix() + (d.as_secs() as i64).clamp(1, 86_400)))
        .unwrap_or_else(|| now_unix() + SUBSCRIPTION_SHARING_LIMIT_FALLBACK_COOLDOWN_SECS);
    let mut err = UpstreamError::new(
        UpstreamErrorKind::QuotaExhausted,
        format!("Kilo Subscription Sharing 额度已达上限 (status={status} code={code}): {msg}"),
    )
    .with_status(status)
    .with_delivery(RequestDelivery::NotSubmitted)
    .with_quota_resets_at(reset_ts);
    err.quota_retry_after = retry_after
        .or_else(|| explicit_retry_secs.map(|s| Duration::from_secs((s.ceil() as u64).min(3600))));
    Some(err)
}

#[allow(clippy::too_many_arguments)]
fn map_responses_http_error(
    status: u16,
    headers: &[(String, String)],
    body: &[u8],
    account_id: &str,
    request_key: &str,
    epochs: GuardEpochs,
    guard: &ProtocolGuard,
) -> UpstreamError {
    let body_str = std::str::from_utf8(body).unwrap_or("");

    if is_enkrypt_guardrail_rejection(status, body_str) {
        let msg = serde_json::from_str::<Value>(body_str)
            .ok()
            .and_then(|v| {
                v.get("error")
                    .and_then(|e| e.get("message"))
                    .and_then(Value::as_str)
                    .map(ToOwned::to_owned)
            })
            .unwrap_or_else(|| "Request rejected by content safety policy".to_owned());
        return UpstreamError::content_filtered("USAGE_POLICY", &msg)
            .with_status(status)
            .with_delivery(RequestDelivery::NotSubmitted);
    }

    match guard.inspect_http_error_if_epoch(
        account_id,
        request_key,
        status,
        headers,
        body,
        RequestDelivery::NotSubmitted,
        Some(epochs),
    ) {
        DriftInspection::Tripped(err) => return (*err).with_status(status),
        DriftInspection::BelowThreshold => {
            return UpstreamError::new(
                if status == 400 {
                    UpstreamErrorKind::BadRequest
                } else {
                    UpstreamErrorKind::ServerError
                },
                format!("Kilo 疑似单次协议异常 (未达锁池阈值): status={status}"),
            )
            .with_status(status)
            .with_delivery(RequestDelivery::NotSubmitted);
        }
        DriftInspection::None => {}
    }

    let retry_after = parse_retry_after_header(headers);
    let snippet: String = body_str.chars().take(300).collect();

    // 若非流式/异常 HTTP 响应 JSON 体同样携带 R5 实测的 `subscription_sharing_usage_limit_exceeded` /
    // `usage_limit_reached`，按 QuotaWindow（附带重置时刻或 15m 回退窗口）+ NotSubmitted 分类，允许透明切号。
    if let Some(limit_err) =
        classify_subscription_sharing_limit_json(status, body_str, retry_after)
    {
        return limit_err;
    }

    match status {
        401 => UpstreamError::new(
            UpstreamErrorKind::TokenInvalid,
            format!("Kilo Gateway 401 鉴权失败: {snippet}"),
        )
        .with_status(401)
        .with_delivery(RequestDelivery::NotSubmitted),
        402 => {
            let _ = guard.block_account_if_epoch(
                account_id,
                "http_402_payment_required",
                "status",
                RequestDelivery::NotSubmitted,
                Some(epochs),
            );
            UpstreamError::new(
                UpstreamErrorKind::QuotaExhausted,
                format!("Kilo Gateway 402 账单/BYOK 额度拒绝: {snippet}"),
            )
            .with_status(402)
            .with_delivery(RequestDelivery::NotSubmitted)
            .as_non_refreshable()
        }
        403 => UpstreamError::new(
            UpstreamErrorKind::TemporarilyBlocked,
            format!("Kilo Gateway 403 拒绝访问: {snippet}"),
        )
        .with_status(403)
        .with_delivery(RequestDelivery::NotSubmitted)
        .as_non_refreshable(),
        429 => {
            let mut err = UpstreamError::new(
                UpstreamErrorKind::RateLimited,
                format!("Kilo Gateway 429 限流: {snippet}"),
            )
            .with_status(429)
            .with_delivery(RequestDelivery::NotSubmitted);
            err.quota_retry_after = retry_after;
            err
        }
        400 | 422 => UpstreamError::bad_request(format!("Kilo Gateway {status} 请求被拒: {snippet}"))
            .with_status(status)
            .with_delivery(RequestDelivery::NotSubmitted),
        404 => {
            let lower = body_str.to_ascii_lowercase();
            let kind = if lower.contains("model") {
                UpstreamErrorKind::ModelNotAvailable
            } else {
                UpstreamErrorKind::BadRequest
            };
            UpstreamError::new(kind, format!("Kilo Gateway 404 未找到: {snippet}"))
                .with_status(404)
                .with_delivery(RequestDelivery::NotSubmitted)
        }
        529 | 503 => {
            let mut err = UpstreamError::new(
                UpstreamErrorKind::Overloaded,
                format!("Kilo Gateway {status} 过载/不可用: {snippet}"),
            )
            .with_status(status)
            .with_delivery(RequestDelivery::NotSubmitted);
            err.quota_retry_after = retry_after;
            err
        }
        500..=599 => UpstreamError::new(
            UpstreamErrorKind::ServerError,
            format!("Kilo Gateway {status} 服务端错误: {snippet}"),
        )
        .with_status(status)
        .with_delivery(RequestDelivery::Unknown),
        other => UpstreamError::new(
            UpstreamErrorKind::Other,
            format!("Kilo Gateway 未分类状态 {other}: {snippet}"),
        )
        .with_status(other)
        .with_delivery(RequestDelivery::NotSubmitted),
    }
}

fn map_request_transport_error(err: TransportError) -> UpstreamError {
    let delivery = if err.is_pre_submit() {
        RequestDelivery::NotSubmitted
    } else {
        RequestDelivery::Unknown
    };
    UpstreamError::network(format!("Kilo 请求传输失败: {err}")).with_delivery(delivery)
}

#[async_trait]
impl Provider for KiloProvider {
    fn family(&self) -> &'static str {
        "kilo"
    }

    fn account_schema(&self) -> &'static [FieldSpec] {
        ACCOUNT_SCHEMA
    }

    fn validate_on_load(&self) -> bool {
        true
    }

    fn validate_account(&self, account: &Account) -> Result<(), UpstreamError> {
        let rt = account
            .extra_str("refresh_token")
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| UpstreamError::bad_request("Kilo 账号缺少 refresh_token"))?;
        if rt.len() < 16 {
            return Err(UpstreamError::bad_request("Kilo refresh_token 长度异常"));
        }
        let dpop = account
            .extra_str("dpop_key")
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| UpstreamError::bad_request("Kilo 账号缺少 dpop_key"))?;
        DpopKey::from_pkcs8_b64(dpop)
            .map_err(|e| UpstreamError::bad_request(format!("Kilo dpop_key 无效: {e}")))?;
        if let Some(proxy) = account
            .extra_str("proxy")
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            validate_proxy_url(proxy)
                .map_err(|e| UpstreamError::bad_request(format!("Kilo proxy 无效: {e}")))?;
        }
        Ok(())
    }

    async fn list_models(&self) -> Result<Vec<ModelInfo>, UpstreamError> {
        Ok(self.models.list_public_models())
    }

    fn messages_wire(&self) -> bool {
        false
    }

    fn native_responses(&self) -> bool {
        true
    }

    fn openai_wire(&self) -> bool {
        true
    }

    fn responses_wire(&self) -> bool {
        true
    }

    fn chat_completions_wire(&self) -> bool {
        false
    }

    fn rejection_refresh_cooldown(&self) -> Duration {
        // Kilo AT 生命周期仅 600s；使用 30s 冷却避免同一生命周期内二次 401 跳过刷新误杀健康号
        Duration::from_secs(30)
    }

    fn drain_guard_block_notifications(&self) -> Vec<(String, UpstreamError)> {
        self.guard.drain_block_notifications()
    }

    fn account_supports_model(&self, account: &Account, model: &str) -> bool {
        if self.guard.check_before_send(&account.account_id, model).is_err() {
            return false;
        }
        let pub_id = crate::models::canonical_public_model_id(model);
        if !gw_core::account::model_allowlist_allows(account, &pub_id)
            && !gw_core::account::model_allowlist_allows(account, model)
        {
            return false;
        }
        self.models.account_supports_model(&account.account_id, model)
    }

    fn account_routable(&self, account: &Account) -> bool {
        if self.guard.check_account_before_send(&account.account_id).is_err() {
            return false;
        }
        if self.models.has_any_byok(&account.account_id) == Some(false) {
            return false;
        }
        true
    }

    fn refresh_lead_secs(&self) -> u64 {
        crate::auth::MIN_REFRESH_LEAD_SECS
    }

    fn refresh_lead_secs_for(&self, account: &Account) -> u64 {
        jittered_refresh_lead_secs(&self.refresh_jitter_salt, account)
    }

    async fn chat(&self, _req: ChatRequest, _ctx: &CallCtx) -> Result<ChatStream, UpstreamError> {
        // 对外文案严禁暴露上游厂商名（H5 修复）
        Err(UpstreamError::bad_request_visible(
            "当前通道仅开放原生 /v1/responses 入口",
        ))
    }

    async fn chat_native(
        &self,
        req: NativeRequest,
        ctx: &CallCtx,
    ) -> Result<NativeStream, UpstreamError> {
        let account = &ctx.account;
        let account_id = &account.account_id;

        // 1. 协议守卫前置 fail-closed 拦截（零网络请求）+ 捕获代际（H4 修复）
        self.guard.check_before_send(account_id, &req.model)?;
        let epochs = self.guard.capture_epochs(account_id);

        // 2. 强校验该账号在 TTL 内的实测 BYOK 目录（缺失/过期时单飞先查 `/api/v1/models`，C4 修复）
        let model_entry = self.ensure_verified_model(account, &req.model).await?;
        // 目录刷新期间可能刚触发单号/模型隔离，二次零开销校验
        self.guard.check_before_send(account_id, &req.model)?;

        // 3. 取出当前有效的 kilo-gateway Access Token
        let access_token = account
            .extra_str("access_token")
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| {
                UpstreamError::new(
                    UpstreamErrorKind::TokenInvalid,
                    "Kilo 账号缺少有效 access_token",
                )
                .with_delivery(RequestDelivery::NotSubmitted)
            })?;

        // 4. 强类型白名单出站请求体构建 + 17 类竞品提示词规整 + envnorm
        let max_cap = self.max_output_tokens_cap.load(Ordering::Relaxed);
        let built = build_kilo_responses_request(
            &req.body,
            &model_entry,
            account,
            &self.rewriter,
            max_cap,
        )?;

        if !built.stripped_fields.is_empty() {
            tracing::debug!(
                account = %account_id,
                model = %model_entry.wire_id,
                stripped = ?built.stripped_fields,
                "kilo outbound whitelist stripped non-baseline fields"
            );
        }
        if !built.rewrite_hits.is_empty() {
            tracing::debug!(
                account = %account_id,
                rewrite_hits = ?built.rewrite_hits,
                "kilo prompt rewriter neutralized client harness markers"
            );
        }

        self.store_rendered_payload(&req.request_id, account_id, built.json.clone());

        // 5. 生成/复用官方递减时间戳形态会话 ID（`ses_<12hex><14b62>`）并组装精确多子系统混合大小写头。
        //    缓存键必须包含 `account_id`，杜绝故障转移/切号后两个独立 Kilo 账号发送同一 `ses_*` 触发跨号连坐；
        //    无会话键（stateless）请求走 `create_ephemeral()`，严禁把一次性 request_id 写入缓存驱逐多轮会话。
        let identity = KiloIdentity::from_account(account);
        let task_id = if !ctx.session_id.is_empty() {
            let session_seed = format!(
                "acct={};scope={};sess={}",
                account_id,
                req.session_scope.as_deref().unwrap_or(""),
                ctx.session_id
            );
            self.session_ids.get_or_create(&session_seed)
        } else {
            self.session_ids.create_ephemeral()
        };
        let headers = build_responses_headers(
            access_token,
            &identity,
            &ResponsesHeaderContext {
                mode: "code",
                task_id: &task_id,
                parent_task_id: None,
                project_id: None,
            },
        );

        // 6. 走该账号专属出口 + Bun 1.4.4 TLS 指纹发送 HTTP/1.1 POST
        let transport_cfg = self.transport_config_for_account(account);
        let req_key = logical_request_key(&req.request_id, &req.body);
        let resp = transport::post(
            &self.endpoints.responses_url,
            headers,
            built.json.into_bytes(),
            &transport_cfg,
        )
        .await
        .map_err(map_request_transport_error)?;

        if resp.status != 200 {
            let status = resp.status;
            let resp_headers = resp.headers.clone();
            let err_bytes = resp.into_bytes().await.unwrap_or_default();
            return Err(map_responses_http_error(
                status,
                &resp_headers,
                &err_bytes,
                account_id,
                &req_key,
                epochs,
                &self.guard,
            ));
        }

        // 防御性校验：若网关异常返回 HTTP 200 + application/json 错误体，立即提取实际错误而非送入 SSE 解码器报 UpstreamCut
        let is_json_200 = resp
            .headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case("content-type"))
            .is_some_and(|(_, v)| v.to_ascii_lowercase().starts_with("application/json"));
        if is_json_200 {
            let resp_headers = resp.headers.clone();
            let body_bytes = resp.into_bytes().await.unwrap_or_default();
            let body_str = std::str::from_utf8(&body_bytes).unwrap_or("");
            if let Some(limit_err) = classify_subscription_sharing_limit_json(
                200,
                body_str,
                parse_retry_after_header(&resp_headers),
            ) {
                return Err(limit_err);
            }
            let snippet: String = body_str.chars().take(300).collect();
            return Err(UpstreamError::new(
                UpstreamErrorKind::ServerError,
                format!("Kilo Gateway 返回 200 JSON 而非 SSE 流: {snippet}"),
            )
            .with_status(200)
            .with_delivery(RequestDelivery::Unknown));
        }

        open_native_stream_with_bridge(
            resp,
            account_id.clone(),
            req.request_id,
            req_key,
            built.effort_req,
            true,
            epochs,
            Arc::clone(&self.guard),
            Arc::clone(&self.diagnostics),
            built.codex_bridge,
        )
        .await
    }

    async fn refresh_auth(&self, account: &Account) -> Result<Account, UpstreamError> {
        self.guard.check_account_before_send(&account.account_id)?;
        let epochs = self.guard.capture_epochs(&account.account_id);
        let cfg = self.transport_config_for_account(account);
        match refresh_gateway_account(&self.endpoints.uts_base_url, account, &cfg).await {
            Ok(updated) => Ok(updated),
            Err(AuthExchangeError::ContractDrift { code, field }) => {
                // OAuth 契约漂移经多号滑窗确认：单号首次命中仅隔离该单号（防单号/单代理锁全池），
                // 第二账号再次命中时原子锁全池（C3 修复）。
                let refresh_req_key = format!("refresh:{}:{}", account.account_id, now_unix());
                match self.guard.observe_lane_drift_if_epoch(
                    &account.account_id,
                    &refresh_req_key,
                    &code,
                    &field,
                    RequestDelivery::NotSubmitted,
                    Some(epochs),
                ) {
                    DriftInspection::Tripped(err) => Err(*err),
                    DriftInspection::BelowThreshold | DriftInspection::None => {
                        let acct_err = self
                            .guard
                            .block_account_if_epoch(
                                &account.account_id,
                                &code,
                                &field,
                                RequestDelivery::NotSubmitted,
                                Some(epochs),
                            )
                            .unwrap_or_else(|| {
                                UpstreamError::new(
                                    UpstreamErrorKind::GuardBlocked,
                                    format!("guard_blocked: scope=account code={code} field={field} seq=0"),
                                )
                                .with_delivery(RequestDelivery::NotSubmitted)
                            });
                        Err(acct_err)
                    }
                }
            }
            Err(AuthExchangeError::Upstream(err)) => Err(err),
        }
    }

    async fn model_catalog(&self, account: &Account) -> Result<Option<Value>, UpstreamError> {
        self.guard.check_account_before_send(&account.account_id)?;
        let epochs = self.guard.capture_epochs(&account.account_id);
        let access_token = account
            .extra_str("access_token")
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| {
                UpstreamError::new(
                    UpstreamErrorKind::TokenInvalid,
                    "拉取 Kilo /api/v1/models 缺少 access_token",
                )
                .with_delivery(RequestDelivery::NotSubmitted)
            })?;
        let identity = KiloIdentity::from_account(account);
        let cfg = self.transport_config_for_account(account);
        let models_req_key = format!("models:{}:{}", account.account_id, now_unix());
        let (parsed, summary) = crate::models::fetch_account_models_catalog_checked(
            &self.endpoints.models_url,
            access_token,
            identity.organization_id.as_deref(),
            &cfg,
            Some((&account.account_id, &models_req_key, epochs, &self.guard)),
        )
        .await?;

        // 若拉取期间管理员刚救号/重置，丢弃旧目录结果防反写（H4 修复）
        if !self.guard.account_epochs_match(&account.account_id, epochs) {
            return Ok(Some(summary));
        }

        // Layer-2 模型级漂移接入（C4 修复）
        for (model_id, drift_field) in &parsed.drifted_models {
            self.guard.record_model_drift_if_epoch(
                &account.account_id,
                model_id,
                "model_provider_drift",
                drift_field,
                Some(epochs),
            );
        }

        if parsed.byok_models.is_empty() {
            let _ = self.guard.block_account_if_epoch(
                &account.account_id,
                "byok_models_empty",
                "hasUserByokAvailable",
                RequestDelivery::NotSubmitted,
                Some(epochs),
            );
        }
        self.models
            .update_account(&account.account_id, parsed.byok_models);
        Ok(Some(summary))
    }

    fn cached_account_quota(&self, _account_id: &str) -> Option<AccountQuota> {
        None
    }

    /// 严格本地廉价读（零网络 I/O，与 `quota_is_local() == true` 契约完全一致，C4 修复）。
    async fn account_quota(&self, account: &Account) -> Result<Option<AccountQuota>, UpstreamError> {
        Ok(build_auth_expiry_quota(account))
    }

    fn quota_is_local(&self) -> bool {
        true
    }

    fn render_native_upstream_payload(
        &self,
        req: &NativeRequest,
        account: &Account,
    ) -> Option<String> {
        self.rendered_payloads
            .lock()
            .remove(&(req.request_id.clone(), account.account_id.clone()))
            .map(|(json, _)| json)
    }

    fn take_native_diagnostics(
        &self,
        req: &NativeRequest,
        account: &Account,
    ) -> Option<NativeDiagnostics> {
        self.diagnostics
            .lock()
            .remove(&(req.request_id.clone(), account.account_id.clone()))
            .map(|(diag, _)| diag)
    }

    fn feature_config_health(&self) -> Option<Value> {
        Some(self.guard.snapshot())
    }

    fn reset_protocol_guard(&self) {
        self.guard.reset();
        self.models.clear_all();
    }

    fn reset_protocol_guard_if_seq(&self, expected_seq: Option<u64>) -> Result<u64, u64> {
        let seq = self.guard.reset_if_seq(expected_seq)?;
        self.models.clear_all();
        Ok(seq)
    }

    fn clear_account_protocol_guard(&self, account_id: &str) {
        self.guard.clear_account(account_id);
        self.models.clear_account(account_id);
    }

    fn hot_settings_supported(&self) -> bool {
        true
    }

    fn apply_hot_settings(&self, settings: &Value) -> Result<(), String> {
        if let Some(secs) = settings.get("upstream_timeout_secs").and_then(Value::as_u64) {
            if secs > 0 {
                self.upstream_timeout_secs.store(secs, Ordering::Relaxed);
            }
        }
        if let Some(cap) = settings.get("kilo_max_output_tokens").and_then(Value::as_u64) {
            if cap > 0 && cap <= 128_000 {
                self.max_output_tokens_cap
                    .store(cap as u32, Ordering::Relaxed);
            }
        }
        // `SystemSettings.default_proxy` 序列化带 `skip_serializing_if = "Option::is_none"`：
        // 当管理员清空默认代理时 JSON 省略该键，必须将 `None` 与 `Some(Value::Null)` 同等视为清空。
        let next_proxy = match settings.get("default_proxy") {
            None | Some(Value::Null) => None,
            Some(Value::String(s)) => {
                let t = s.trim();
                if t.is_empty() {
                    None
                } else {
                    validate_proxy_url(t)?;
                    Some(t.to_owned())
                }
            }
            Some(_) => return Err("default_proxy 必须是字符串或 null".to_owned()),
        };
        *self.default_proxy.write() = next_proxy;
        // 同步推进权威连接池代际并驱逐所有继承默认代理的旧连接（C1 修复）
        let eff_default = self.effective_default_proxy();
        let _ = self.transport_pool.update_default_proxy(eff_default);
        if let Some(raw_rules) = settings.get("kilo_prompt_rewrites") {
            let raw_str = match raw_rules {
                Value::Null => "",
                Value::String(s) => s.as_str(),
                _ => return Err("kilo_prompt_rewrites 必须是字符串或 null".to_owned()),
            };
            self.rewriter.apply_setting(raw_str)?;
        }
        Ok(())
    }

    fn settings_fingerprints(&self) -> Map<String, Value> {
        let mut m = Map::new();
        m.insert(
            "kilo_prompt_rewrite_rev".to_owned(),
            Value::String(self.rewriter.rev()),
        );
        m.insert(
            "kilo_max_output_tokens".to_owned(),
            Value::from(self.max_output_tokens_cap.load(Ordering::Relaxed)),
        );
        m
    }

    fn sync_accounts(&self, accounts: &[Arc<Account>]) {
        let default_proxy = self.effective_default_proxy();
        let active: Vec<(String, bool, Option<String>)> = accounts
            .iter()
            .map(|a| {
                let explicit = a
                    .extra_str("proxy")
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(ToOwned::to_owned);
                let has_explicit = explicit.is_some();
                let eff = explicit.or_else(|| default_proxy.clone());
                (a.account_id.clone(), has_explicit, eff)
            })
            .collect();
        let _ = self.transport_pool.sync_accounts(&active);

        // 同步回收已移除账号的目录缓存、单飞锁与守卫状态（H3 修复）
        let active_set: HashSet<&str> = accounts.iter().map(|a| a.account_id.as_str()).collect();
        self.models.retain_accounts(&active_set);
        self.guard.prune_removed_accounts(&active_set);
        self.catalog_locks
            .lock()
            .retain(|acct, _| active_set.contains(acct.as_str()));
    }

    fn sweep_idle_transports(&self) {
        let _ = self.transport_pool.sweep_idle();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn retry_after_supports_ms_float_seconds_and_rejects_malformed_values() {
        assert_eq!(
            parse_retry_after_header(&[("Retry-After-Ms".into(), "1250.4".into())]),
            Some(Duration::from_millis(1251))
        );
        assert_eq!(
            parse_retry_after_header(&[("retry-after".into(), "2.5".into())]),
            Some(Duration::from_millis(2500))
        );
        assert_eq!(
            parse_retry_after_header(&[("retry-after".into(), "1e308".into())]),
            Some(Duration::from_secs(3600))
        );
        for bad in ["NaN", "inf", "-5", "abc"] {
            assert_eq!(
                parse_retry_after_header(&[("retry-after".into(), bad.into())]),
                None,
                "非法 Retry-After 不得解析出时间: {bad}"
            );
        }
    }

    #[test]
    fn imf_fixdate_validates_calendar_leap_years_and_prevents_overflow() {
        assert_eq!(
            parse_imf_fixdate_unix("Mon, 21 Dec 2026 11:34:18 GMT"),
            Some(1_797_852_858)
        );
        // 闰年校验：2000 与 2024 有 2/29，2025 与 2100 无 2/29
        assert!(parse_imf_fixdate_unix("Tue, 29 Feb 2000 00:00:00 GMT").is_some());
        assert!(parse_imf_fixdate_unix("Thu, 29 Feb 2024 12:00:00 GMT").is_some());
        assert_eq!(parse_imf_fixdate_unix("Sat, 29 Feb 2025 00:00:00 GMT"), None);
        assert_eq!(parse_imf_fixdate_unix("Mon, 29 Feb 2100 00:00:00 GMT"), None);
        // 绝不接受跨月非法日期、前导符号、错星期或溢出年份
        for bad in [
            "Mon, 31 Feb 2026 00:00:00 GMT",
            "Thu, 31 Apr 2026 00:00:00 GMT",
            "Foo, 21 Dec 2026 11:34:18 GMT",
            "Mon, +21 Dec 2026 11:34:18 GMT",
            "Mon, 21 Dec 1000000000000 11:34:18 GMT",
            "Mon, 21 Jan -9223372036854775808 00:00:00 GMT",
            "Mon, 21 Jan 1969 00:00:00 GMT",
        ] {
            assert_eq!(
                parse_imf_fixdate_unix(bad),
                None,
                "非法/溢出 IMF-fixdate 必须拒绝而非 panic 或静默回绕: {bad}"
            );
        }
    }

    #[test]
    fn hot_settings_omitted_default_proxy_clears_previous_proxy_and_allowlist_and_session_isolation_hold() {
        let provider = KiloProvider::with_endpoints(KiloEndpoints::default(), None);

        // 1. 热更新设置 default_proxy，再传入省略 default_proxy 键的 settings JSON -> 必须清空！
        provider
            .apply_hot_settings(&serde_json::json!({"default_proxy": "http://127.0.0.1:8888"}))
            .unwrap();
        assert_eq!(
            provider.effective_default_proxy().as_deref(),
            Some("http://127.0.0.1:8888")
        );
        provider
            .apply_hot_settings(&serde_json::json!({"upstream_timeout_secs": 360}))
            .unwrap();
        assert_eq!(
            provider.effective_default_proxy(),
            None,
            "省略 default_proxy 键必须清空旧代理而非永久滞留"
        );

        // 2. account_supports_model 必须遵守 extra.model_allowlist
        let mut acct = Account {
            account_id: "kilo-a".into(),
            provider: "kilo".into(),
            max_concurrency: 2,
            disabled: false,
            created_at: 0,
            extra: Default::default(),
        };
        acct.extra.insert(
            "model_allowlist".into(),
            serde_json::json!(["gpt-6.3-astra"]),
        );
        assert!(provider.account_supports_model(&acct, "gpt-6.3-astra"));
        assert!(provider.account_supports_model(&acct, "openai/gpt-6.3-astra"));
        assert!(!provider.account_supports_model(&acct, "gpt-6.2-astra"));

        // 3. 相同 session_id 在不同 account_id 间必产出不同 ses_*（防故障转移跨号关联）
        let s1 = provider
            .session_ids
            .get_or_create("acct=kilo-1;scope=k;sess=conv-42");
        let s2 = provider
            .session_ids
            .get_or_create("acct=kilo-2;scope=k;sess=conv-42");
        let s1_again = provider
            .session_ids
            .get_or_create("acct=kilo-1;scope=k;sess=conv-42");
        assert_eq!(s1, s1_again);
        assert_ne!(s1, s2);

        // 4. 校验 cooldown=30s 与 messages_wire=false
        assert_eq!(provider.rejection_refresh_cooldown(), Duration::from_secs(30));
        assert!(!provider.messages_wire());

        // 5. 非流式 HTTP 400/429 JSON 携带 subscription_sharing_usage_limit_exceeded -> QuotaExhausted + NotSubmitted
        let guard = ProtocolGuard::new("kilo/7.9.0", true);
        let body = br#"{"error":{"message":"The ChatGPT user has reached their Subscription Sharing usage limit.","type":"invalid_request_error","param":null,"code":"subscription_sharing_usage_limit_exceeded"}}"#;
        let err = map_responses_http_error(
            400,
            &[],
            body,
            "kilo-plus",
            "req-http-limit",
            guard.capture_epochs("kilo-plus"),
            &guard,
        );
        assert_eq!(err.kind, UpstreamErrorKind::QuotaExhausted);
        assert_eq!(err.delivery, RequestDelivery::NotSubmitted);
        assert!(err.quota_resets_at.is_some());
    }
}
