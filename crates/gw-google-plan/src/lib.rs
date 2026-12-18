//! `gw-google-plan` —— Google AI Ultra 3P 试点通道（Interactions API + DPoP OAuth）。
//!
//! 架构要点：
//! - 纯 Rust HTTP Provider（零 sidecar），直连 `generativelanguage.googleapis.com/v1beta/interactions:createPerUserQuota`；
//! - 复用 CAIO Worker 内置单飞刷新（`refresh_exempt() == false`），并通过 `refresh_lead_secs_for`
//!   为每个账号每轮 AT 提供 `120..=900s` 确定性抖动提前量（消除 50m00s 节拍器）；
//! - 复用 `EgressResolver` 保证单号换码 / 刷新 / 推理全程同一出口代理 IP 且按账号隔离连接池；
//! - 换码阶段使用一次性不缓存 client 并将服务端 `dpop_nonce` 预写进 `NonceCache`（支持 SQLite 持久化水合）；
//! - 7 天 Refresh Token 过期只记单号 `TokenInvalid`（不触发整池熔断），`cached_account_quota` 返回 7 天剩余授权窗口供 `/admin` 可视化。

pub mod auth;
pub mod compression;
pub mod dpop;
pub mod error;
pub mod guard;
pub mod models;
pub mod profile;
pub mod resolver;
pub mod sig;
pub mod stream;
pub mod translate;

use std::collections::HashMap;
use std::net::IpAddr;
use std::sync::Arc;

use async_trait::async_trait;
use gw_core::account::{Account, FieldSpec, FieldType};
use gw_core::error::{RequestDelivery, UpstreamError, UpstreamErrorKind};
use gw_core::model::ModelInfo;
use gw_core::provider::{AccountQuota, CallCtx, ChatRequest, ChatStream, Provider, QuotaWindow};
use parking_lot::Mutex;
use ring::rand::{SecureRandom, SystemRandom};
use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::auth::{
    auth_expires_at_unix, dpop_key_fingerprint, exchange_code_with_guard, now_unix,
    refresh_account_with_guard, ExchangeParams, NonceCache, NoncePersistence, DEFAULT_REDIRECT_URI,
    DEFAULT_TOKEN_URL, REFRESH_TOKEN_LIFETIME_SECS,
};
use crate::guard::ProtocolGuard;
use crate::models::{catalog_models, resolve_model};
use crate::profile::ClientProfile;
use crate::resolver::{EgressResolver, WorkerEgress};
use crate::sig::{CallSigCache, CallSigScope, SigSecret};
use crate::stream::{open_interactions_stream, StreamParams};
use crate::translate::anthropic_to_interactions_with_scope_and_legacy;

pub const DEFAULT_INTERACTIONS_ENDPOINT: &str =
    "https://generativelanguage.googleapis.com/v1beta/interactions:createPerUserQuota";

/// Phase 3.3: 3P 账号 access_token 主动刷新提前量抖动范围（120s..=900s，对应 45m..58m 刷新窗口）。
pub const MIN_REFRESH_LEAD_SECS: u64 = 120;
pub const MAX_REFRESH_LEAD_SECS: u64 = 900;

static ACCOUNT_SCHEMA: &[FieldSpec] = &[
    FieldSpec::new("refresh_token", "Google Refresh Token", FieldType::Password, true)
        .with_help("7 天有效，推荐通过 /admin 一键 OAuth 上号或原位续签"),
    FieldSpec::new("dpop_key", "ES256 DPoP 私钥 (PKCS#8 base64)", FieldType::Password, true)
        .with_help("与该账号 refresh_token 绑定的 P-256 DPoP 密钥"),
    FieldSpec::new("access_token", "Access Token", FieldType::Password, false),
    FieldSpec::new("expires_at", "Access Token 过期时间 (RFC3339)", FieldType::String, false),
    FieldSpec::new("auth_issued_at", "最近授权时间 (RFC3339)", FieldType::String, false),
    FieldSpec::new("client_profile", "客户端身份 (默认 opencode)", FieldType::String, false),
    FieldSpec::new("proxy", "账号专属代理 URL", FieldType::String, false),
];

pub struct GooglePlanProvider {
    egress: Arc<EgressResolver>,
    nonces: NonceCache,
    call_sigs: Arc<CallSigCache>,
    /// `account_id -> 7d 授权到期 unix 秒`（供 `cached_account_quota(&str)` 无锁查缓存）
    auth_expiries: Mutex<HashMap<String, i64>>,
    guard: Arc<ProtocolGuard>,
    interactions_endpoint: String,
    token_url: String,
    refresh_jitter_salt: [u8; 16],
    /// 实例级 256-bit 思考签名根密钥（支持跨重启持久化，Debug 脱敏）。
    sig_secret: SigSecret,
}

impl std::fmt::Debug for GooglePlanProvider {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GooglePlanProvider")
            .field("interactions_endpoint", &self.interactions_endpoint)
            .field("token_url", &self.token_url)
            .field("sig_secret", &self.sig_secret)
            .finish_non_exhaustive()
    }
}

fn gen_jitter_salt() -> [u8; 16] {
    let mut salt = [0u8; 16];
    let _ = SystemRandom::new().fill(&mut salt);
    salt
}

/// 校验被覆写的上游端点 URL：生产环境强制 `https://` 白名单（`#[cfg(test)]` 额外放行 loopback `http://`）。
pub(crate) fn validate_endpoint_url(name: &str, raw: &str) -> anyhow::Result<String> {
    let trimmed = raw.trim();
    let parsed = reqwest::Url::parse(trimmed)
        .map_err(|e| anyhow::anyhow!("google-plan {name} URL 无效: {e}"))?;
    let host = parsed
        .host_str()
        .filter(|h| !h.is_empty())
        .ok_or_else(|| anyhow::anyhow!("google-plan {name} URL 缺少主机名"))?;
    let scheme = parsed.scheme().to_ascii_lowercase();
    let allowed = if scheme == "https" {
        true
    } else if cfg!(test) && scheme == "http" {
        matches!(host, "127.0.0.1" | "localhost" | "::1" | "[::1]")
    } else {
        false
    };
    if !allowed {
        return Err(anyhow::anyhow!(
            "google-plan {name} 必须使用 https:// 协议（收到 scheme={scheme}）"
        ));
    }
    Ok(trimmed.to_string())
}

fn parse_worker_egress(cfg: &Value) -> anyhow::Result<WorkerEgress> {
    if let Some(proxy) = cfg
        .get("worker_proxy")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        resolver::validate_proxy_url(proxy).map_err(|e| anyhow::anyhow!("worker_proxy 无效: {e}"))?;
        return Ok(WorkerEgress::Proxy(proxy.to_string()));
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
    if cfg
        .get("worker_egress")
        .and_then(Value::as_str)
        .is_some_and(|s| s.trim().eq_ignore_ascii_case("direct"))
    {
        return Ok(WorkerEgress::Direct);
    }
    Ok(WorkerEgress::OpaqueClient)
}

impl GooglePlanProvider {
    /// 构造具象 `Arc<GooglePlanProvider>`（方便 `gw-app` 启动期挂载 `NoncePersistence` 与导入持久化 nonces）。
    pub fn from_config_concrete(
        cfg: &Value,
        egress_client: reqwest::Client,
    ) -> anyhow::Result<Arc<Self>> {
        let env_secret = std::env::var("GOOGLE_PLAN_SIG_SECRET").ok();
        Self::from_config_concrete_with_env_secret(cfg, egress_client, env_secret.as_deref())
    }

    fn from_config_concrete_with_env_secret(
        cfg: &Value,
        egress_client: reqwest::Client,
        env_sig_secret: Option<&str>,
    ) -> anyhow::Result<Arc<Self>> {
        let default_proxy = cfg
            .get("default_proxy")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        if let Some(ref p) = default_proxy {
            resolver::validate_proxy_url(p).map_err(|e| anyhow::anyhow!("default_proxy 无效: {e}"))?;
        }
        let worker_egress = parse_worker_egress(cfg)?;
        let upstream_timeout_secs = cfg
            .get("upstream_timeout_secs")
            .and_then(Value::as_u64)
            .filter(|&s| s > 0)
            .unwrap_or(gw_core::config::DEFAULT_UPSTREAM_TIMEOUT_SECS);
        let raw_interactions = cfg
            .get("interactions_endpoint")
            .and_then(Value::as_str)
            .map(str::to_string)
            .or_else(|| std::env::var("GOOGLE_PLAN_INTERACTIONS_ENDPOINT").ok())
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| DEFAULT_INTERACTIONS_ENDPOINT.to_string());
        let interactions_endpoint =
            validate_endpoint_url("interactions_endpoint", &raw_interactions)?;
        let raw_token = cfg
            .get("token_url")
            .and_then(Value::as_str)
            .map(str::to_string)
            .or_else(|| std::env::var("GOOGLE_PLAN_TOKEN_URL").ok())
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| DEFAULT_TOKEN_URL.to_string());
        let token_url = validate_endpoint_url("token_url", &raw_token)?;

        let cfg_sig_secret = match cfg.get("sig_secret") {
            None | Some(Value::Null) => None,
            Some(Value::String(s)) => Some(s.as_str()),
            Some(_) => return Err(anyhow::anyhow!("google-plan sig_secret 必须为字符串")),
        };
        let sig_secret = SigSecret::new(sig::resolve_sig_secret_with_env(
            env_sig_secret,
            cfg_sig_secret,
        ));

        // M6.6: 启动期即校验客户端环境变量完整性，半配置冲突 fail-closed
        let pinned_client = ClientProfile::try_default_profile()
            .map_err(|e| anyhow::anyhow!("{e}"))?
            .user_agent;
        let guard = Arc::new(ProtocolGuard::from_env(pinned_client));
        if let (Ok(handle), Some(watch_url)) = (
            tokio::runtime::Handle::try_current(),
            guard::resolve_watch_url(cfg),
        ) {
            if let Some(watch_client) = build_watch_http_client() {
                guard::spawn_release_watcher(&handle, watch_client, watch_url, &guard);
            }
        }

        Ok(Arc::new(Self {
            egress: EgressResolver::with_egress(
                egress_client,
                worker_egress,
                default_proxy,
                upstream_timeout_secs,
            ),
            nonces: NonceCache::default(),
            call_sigs: Arc::new(CallSigCache::default()),
            auth_expiries: Mutex::new(HashMap::new()),
            guard,
            interactions_endpoint,
            token_url,
            refresh_jitter_salt: gen_jitter_salt(),
            sig_secret,
        }))
    }

    pub fn from_config(cfg: &Value, egress_client: reqwest::Client) -> anyhow::Result<Arc<dyn Provider>> {
        Self::from_config_concrete(cfg, egress_client).map(|p| p as Arc<dyn Provider>)
    }

    /// 测试或定制构造入口（可指定本地 mock 的 `interactions_endpoint` 与 `token_url`；不启动后台观测任务）。
    pub fn with_endpoints(
        egress_client: reqwest::Client,
        interactions_endpoint: impl Into<String>,
        token_url: impl Into<String>,
    ) -> Self {
        Self {
            egress: EgressResolver::new(egress_client, None),
            nonces: NonceCache::default(),
            call_sigs: Arc::new(CallSigCache::default()),
            auth_expiries: Mutex::new(HashMap::new()),
            guard: Arc::new(ProtocolGuard::new(
                ClientProfile::builtin_opencode().user_agent,
                false,
            )),
            interactions_endpoint: interactions_endpoint.into(),
            token_url: token_url.into(),
            refresh_jitter_salt: gen_jitter_salt(),
            sig_secret: SigSecret::new(sig::resolve_sig_secret(None)),
        }
    }

    /// 使用本实例持有的持久化根密钥为指定账号与模型派生 256-bit 思考签名密钥（不暴露根密钥本身）。
    pub fn sig_key_for_account(&self, account: &Account, upstream_model: &str) -> Option<[u8; 32]> {
        sig::key_for_account_with_secret(self.sig_secret.as_bytes(), account, upstream_model)
    }

    pub fn protocol_guard(&self) -> &Arc<ProtocolGuard> {
        &self.guard
    }

    pub fn nonce_cache(&self) -> &NonceCache {
        &self.nonces
    }

    /// 挂载 SQLite 等持久化回调（用于将刷新/预热获得的 DPoP nonce 跨重启保留，Phase 3.3）。
    pub fn set_nonce_persistence(&self, hook: Arc<dyn NoncePersistence>) {
        self.nonces.set_persistence(hook);
    }

    pub fn import_dpop_nonces(&self, entries: impl IntoIterator<Item = (String, String, String)>) {
        self.nonces.import_nonces(entries);
    }

    pub fn import_dpop_nonce_rows(
        &self,
        rows: impl IntoIterator<Item = gw_core::store::DpopNonceRow>,
    ) {
        self.nonces.import_nonce_rows(rows);
    }

    pub fn export_dpop_nonces(&self) -> Vec<(String, String, String)> {
        self.nonces.export_nonces()
    }

    /// Phase 3.3: 为指定账号的当前 token 周期计算确定性抖动刷新提前量（`120..=900s`）。
    /// 同一 `(account_id, expires_at)` 在整轮 AT 寿命内返回一致的阈值（防止高 QPS 坍缩至 900s），
    /// 换号或换新 AT 后自动分布到新的随机时间点，彻底消除精确 `50m00s` 节拍器刷新特征。
    pub fn refresh_lead_secs_for_account(&self, account: &Account) -> u64 {
        let exp_key = account
            .extra
            .get("expires_at")
            .map(|v| match v {
                Value::String(s) => s.clone(),
                other => other.to_string(),
            })
            .unwrap_or_default();
        let mut h = Sha256::new();
        h.update(b"gp-refresh-lead-v1\0");
        h.update(self.refresh_jitter_salt);
        h.update(account.account_id.as_bytes());
        h.update(b"\0");
        h.update(exp_key.as_bytes());
        let digest = h.finalize();
        let raw = u64::from_le_bytes(digest[..8].try_into().expect("8 bytes"));
        let span = MAX_REFRESH_LEAD_SECS - MIN_REFRESH_LEAD_SECS + 1;
        MIN_REFRESH_LEAD_SECS + (raw % span)
    }

    fn build_7d_quota(exp: i64) -> AccountQuota {
        let now = now_unix();
        let elapsed = (now - (exp - REFRESH_TOKEN_LIFETIME_SECS)).clamp(0, REFRESH_TOKEN_LIFETIME_SECS);
        let pct = (elapsed as f64 / REFRESH_TOKEN_LIFETIME_SECS as f64) * 100.0;
        let remaining_hours = ((exp - now).max(0) as f64) / 3600.0;

        AccountQuota {
            used: (elapsed as f64) / 3600.0,
            limit: (REFRESH_TOKEN_LIFETIME_SECS as f64) / 3600.0,
            remaining: remaining_hours,
            percent_used: pct,
            currency: None,
            windows: vec![QuotaWindow {
                label: "7d 授权寿命".to_string(),
                percent_used: pct,
                reset_at: Some(exp),
                window_secs: Some(REFRESH_TOKEN_LIFETIME_SECS),
                model_prefixes: Vec::new(),
                exclude_prefixes: Vec::new(),
                observed_at: None,
            }],
            reset_cards: None,
            on_demand: None,
            plan_tier: Some("Ultra 3P".to_string()),
            reset_credits: None,
        }
    }
}

/// 为公开 OpenCode Release 观测构造独立的轻量 HTTP client，避免复用 Google API `egress_client`。
fn build_watch_http_client() -> Option<reqwest::Client> {
    let explicit = std::env::var("GOOGLE_PLAN_WATCH_PROXY")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    match build_watch_http_client_with_proxy(explicit.as_deref()) {
        Ok(client) => Some(client),
        Err(e) => {
            let safe = explicit
                .as_deref()
                .map(resolver::redact_proxy_url)
                .unwrap_or_else(|| "<system-env>".to_string());
            let raw_proxy = explicit.as_deref();
            let raw_proxies: &[&str] = match raw_proxy {
                Some(ref p) => std::slice::from_ref(p),
                None => &[],
            };
            let safe_err = resolver::scrub_error_message(&e.to_string(), raw_proxies);
            tracing::warn!(
                proxy = %safe,
                error = %safe_err,
                "google-plan 构建 release watcher HTTP client 失败，跳过后台版本观测"
            );
            None
        }
    }
}

fn build_watch_http_client_with_proxy(
    explicit_proxy: Option<&str>,
) -> anyhow::Result<reqwest::Client> {
    let mut builder = reqwest::Client::builder()
        .connect_timeout(std::time::Duration::from_secs(10))
        .timeout(std::time::Duration::from_secs(10))
        .pool_idle_timeout(std::time::Duration::from_secs(30));
    if let Some(proxy_url) = explicit_proxy.map(str::trim).filter(|s| !s.is_empty()) {
        let normalized = resolver::normalize_proxy_url(proxy_url);
        resolver::validate_proxy_url(&normalized).map_err(|e| anyhow::anyhow!("{e}"))?;
        let proxy = reqwest::Proxy::all(&normalized).map_err(|e| {
            anyhow::anyhow!(
                "{}",
                resolver::scrub_error_message(&e.to_string(), &[proxy_url, &normalized])
            )
        })?;
        builder = builder.proxy(proxy);
    }
    Ok(builder.build()?)
}

struct ExchangeMeta {
    nonce: Option<String>,
    redirect_uri: String,
    profile: Option<String>,
    existing_dpop_key: Option<String>,
}

/// 将 `state` 中可能由 admin 拼接的元数据拆解出来：
/// `{"nonce":"...","redirect_uri":"...","profile":"...","existing_dpop_key":"..."}`（若是纯文本则退回默认值）。
fn decode_exchange_meta(state_arg: &str) -> ExchangeMeta {
    if let Ok(v) = serde_json::from_str::<Value>(state_arg) {
        if let Some(obj) = v.as_object() {
            let nonce = obj
                .get("nonce")
                .and_then(Value::as_str)
                .map(str::to_string);
            let redirect_uri = obj
                .get("redirect_uri")
                .and_then(Value::as_str)
                .filter(|s| !s.trim().is_empty())
                .unwrap_or(DEFAULT_REDIRECT_URI)
                .to_string();
            let profile = obj
                .get("profile")
                .and_then(Value::as_str)
                .map(str::to_string);
            let existing_dpop_key = obj
                .get("existing_dpop_key")
                .or_else(|| obj.get("dpop_key"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string);
            return ExchangeMeta {
                nonce,
                redirect_uri,
                profile,
                existing_dpop_key,
            };
        }
    }
    ExchangeMeta {
        nonce: None,
        redirect_uri: DEFAULT_REDIRECT_URI.to_string(),
        profile: None,
        existing_dpop_key: None,
    }
}

/// 流式哈希亲和键内容（L1 + S2）：
/// - 剔除 `cache_control` 避免缓存断点漂移；
/// - 在 `system` 段剥离 `x-anthropic-billing-header` 滚动指纹，避免每轮 `cch=` 破坏会话亲和；
/// - 绝不把大体积 base64 图像/文档序列化为整段 JSON 字符串（改为流式直接送入 SHA-256，零大内存分配）。
fn hash_affinity_value(h: &mut Sha256, v: &Value, strip_billing: bool) {
    match v {
        Value::Null => h.update(b"N;"),
        Value::Bool(b) => h.update(if *b { b"B1;" } else { b"B0;" }),
        Value::Number(n) => {
            h.update(b"U");
            let s = n.to_string();
            h.update((s.len() as u64).to_le_bytes());
            h.update(s.as_bytes());
        }
        Value::String(s) => {
            h.update(b"S");
            if strip_billing {
                let cleaned = gw_core::normalize::strip_rolling_fingerprints(s);
                let trimmed = cleaned.trim();
                h.update((trimmed.len() as u64).to_le_bytes());
                h.update(trimmed.as_bytes());
            } else {
                h.update((s.len() as u64).to_le_bytes());
                h.update(s.as_bytes());
            }
        }
        Value::Array(items) => {
            h.update(b"A");
            h.update((items.len() as u64).to_le_bytes());
            for item in items {
                hash_affinity_value(h, item, strip_billing);
            }
        }
        Value::Object(map) => {
            h.update(b"O");
            for (k, val) in map {
                if k == "cache_control" {
                    continue;
                }
                h.update(b"K");
                h.update((k.len() as u64).to_le_bytes());
                h.update(k.as_bytes());
                let field_strip = strip_billing && k == "text";
                hash_affinity_value(h, val, field_strip);
            }
            h.update(b"E");
        }
    }
}

fn value_has_content(v: &Value) -> bool {
    match v {
        Value::String(s) => !s.trim().is_empty(),
        Value::Array(arr) => !arr.is_empty(),
        Value::Object(map) => !map.is_empty(),
        _ => false,
    }
}

fn affinity_key_from_body(body: &Value) -> Option<String> {
    if let Some(sid) = body
        .get("metadata")
        .and_then(|m| m.get("user_id"))
        .and_then(Value::as_str)
        .and_then(gw_core::routing::extract_session_from_metadata)
    {
        return Some(format!("gplan-sid-{sid}"));
    }

    let sys = body.get("system").filter(|v| value_has_content(v));
    let first_user = body
        .get("messages")
        .and_then(Value::as_array)
        .and_then(|msgs| {
            msgs.iter()
                .find(|m| m.get("role").and_then(Value::as_str) == Some("user"))
                .and_then(|m| m.get("content"))
        })
        .filter(|v| value_has_content(v));

    if sys.is_none() && first_user.is_none() {
        return None;
    }

    let mut h = Sha256::new();
    h.update(b"gplan-affinity-v2\0");
    if let Some(s) = sys {
        h.update(b"SYS\0");
        hash_affinity_value(&mut h, s, true);
    }
    if let Some(u) = first_user {
        h.update(b"USR\0");
        hash_affinity_value(&mut h, u, false);
    }
    let digest = h.finalize();
    let mut hex = String::with_capacity(16);
    for b in &digest[..8] {
        use std::fmt::Write as _;
        let _ = write!(&mut hex, "{b:02x}");
    }
    Some(format!("gplan-content-{hex}"))
}

/// 为单次逻辑入站请求计算稳定摘要键（须在 `envnorm` 按账号改写报文之前计算，H6），
/// 确保同一逻辑请求跨号重试产生相同的 `request_key`，避免单请求满足 `ProtocolGuard` 多号阈值。
fn logical_request_key(req: &ChatRequest) -> String {
    let mut h = Sha256::new();
    h.update(b"gplan-req-key-v1\0");
    h.update((req.client_scope.len() as u64).to_le_bytes());
    h.update(req.client_scope.as_bytes());
    h.update(b"\0");
    h.update((req.end_user.len() as u64).to_le_bytes());
    h.update(req.end_user.as_bytes());
    h.update(b"\0");
    h.update((req.model.len() as u64).to_le_bytes());
    h.update(req.model.as_bytes());
    h.update(b"\0");
    hash_affinity_value(&mut h, &req.body, true);
    let digest = h.finalize();
    let mut hex = String::with_capacity(24);
    for b in &digest[..12] {
        use std::fmt::Write as _;
        let _ = write!(&mut hex, "{b:02x}");
    }
    hex
}

#[async_trait]
impl Provider for GooglePlanProvider {
    fn family(&self) -> &'static str {
        "google-plan"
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
            .unwrap_or("");
        if rt.is_empty() {
            return Err(UpstreamError::bad_request(format!(
                "google-plan 账号 {} 缺少 refresh_token",
                account.account_id
            )));
        }
        let dpop_key = account
            .extra_str("dpop_key")
            .map(str::trim)
            .unwrap_or("");
        if dpop_key.is_empty() {
            return Err(UpstreamError::bad_request(format!(
                "google-plan 账号 {} 缺少 dpop_key",
                account.account_id
            )));
        }
        dpop::DpopKey::from_pkcs8_b64(dpop_key).map_err(|e| {
            UpstreamError::bad_request(format!(
                "google-plan 账号 {} 的 dpop_key 无效: {e}",
                account.account_id
            ))
        })?;
        ClientProfile::try_for_account(account).map_err(|e| {
            UpstreamError::bad_request(format!(
                "google-plan 账号 {} 的 client_profile 配置无效: {e}",
                account.account_id
            ))
        })?;
        if let Some(proxy) = account
            .extra_str("proxy")
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            resolver::validate_proxy_url(proxy).map_err(|e| {
                UpstreamError::bad_request(format!(
                    "google-plan 账号 {} 的出口代理 URL 格式非法: {e}",
                    account.account_id
                ))
            })?;
        }
        Ok(())
    }

    fn feature_config_health(&self) -> Option<Value> {
        Some(self.guard.snapshot())
    }

    fn reset_protocol_guard(&self) {
        self.guard.reset();
    }

    fn reset_protocol_guard_if_seq(&self, expected_seq: Option<u64>) -> Result<u64, u64> {
        self.guard.reset_if_seq(expected_seq)
    }

    fn affinity_key(&self, req: &ChatRequest) -> Option<String> {
        affinity_key_from_body(&req.body)
    }

    fn affinity_scoped_by_client(&self) -> bool {
        true
    }

    fn refresh_lead_secs(&self) -> u64 {
        600
    }

    fn refresh_lead_secs_for(&self, account: &Account) -> u64 {
        self.refresh_lead_secs_for_account(account)
    }

    /// L1: 先映射为上游模型家族名再校验 `model_allowlist`（同时兼容精确指定某档位后缀的白名单条目）。
    fn account_supports_model(&self, account: &Account, model: &str) -> bool {
        let norm = models::normalize_model_id(model);
        let Some(upstream_family) = models::upstream_model_family(&norm) else {
            return false;
        };
        gw_core::account::model_allowlist_allows(account, upstream_family)
            || gw_core::account::model_allowlist_allows(account, &norm)
    }

    async fn list_models(&self) -> Result<Vec<ModelInfo>, UpstreamError> {
        Ok(catalog_models())
    }

    async fn chat(&self, mut req: ChatRequest, ctx: &CallCtx) -> Result<ChatStream, UpstreamError> {
        if ctx.account.disabled {
            return Err(
                UpstreamError::new(UpstreamErrorKind::Other, "账号已停用")
                    .with_delivery(RequestDelivery::NotSubmitted),
            );
        }
        self.guard.check_before_send()?;

        // H6 / M8: 在 envnorm 按账号改写报文之前提取逻辑请求键与会话隔离域，
        // 保证同一逻辑请求跨号重试的 request_key 一致，且同会话跨轮次 CallSigScope 一致。
        let request_key = logical_request_key(&req);
        let conv_scope = affinity_key_from_body(&req.body).unwrap_or_default();

        // S2 / P0-2: 接入报文环境信息标准化（按账号固定人设/时区/locale）
        gw_core::envnorm::apply_for("google-plan", &mut req.body, &ctx.account);

        let resolved = resolve_model(&req.body).ok_or_else(|| {
            UpstreamError::new(
                UpstreamErrorKind::ModelNotAvailable,
                format!("google-plan 不支持模型 {}", req.model),
            )
        })?;

        let access_token = ctx
            .account
            .extra_str("access_token")
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| {
                UpstreamError::new(
                    UpstreamErrorKind::TokenInvalid,
                    "账号缺少有效 access_token",
                )
            })?
            .to_string();

        // M4.1: sig_key 由实例级持久化根密钥 + account_id (+ sub) + upstream_model 派生，脱离 refresh_token 且跨重启稳定
        let sig_key = self
            .sig_key_for_account(&ctx.account, resolved.upstream_model)
            .ok_or_else(|| {
                UpstreamError::new(
                    UpstreamErrorKind::Other,
                    "账号缺少稳定标识，无法派生思考签名密钥",
                )
                .with_delivery(RequestDelivery::NotSubmitted)
            })?;

        let legacy_sig_key =
            sig::legacy_gplan1_key_for_account(&ctx.account, resolved.upstream_model);

        let call_sig_scope = CallSigScope {
            account_id: ctx.account.account_id.clone(),
            subject_scope: sig::subject_scope_for_account(&ctx.account),
            client_scope: req.client_scope.clone(),
            conv_scope,
            upstream_model: resolved.upstream_model.to_string(),
        };

        let translated = anthropic_to_interactions_with_scope_and_legacy(
            &req.body,
            &resolved,
            &sig_key,
            legacy_sig_key.as_ref(),
            Some(&call_sig_scope),
            Some(&self.call_sigs),
        )?;
        let profile = ClientProfile::try_for_account(&ctx.account).map_err(|e| {
            UpstreamError::new(UpstreamErrorKind::Other, e)
                .with_delivery(RequestDelivery::NotSubmitted)
        })?;
        let http = self.egress.client_for(&ctx.account)?;
        let request_timeout =
            Some(std::time::Duration::from_secs(self.egress.upstream_timeout_secs()));

        open_interactions_stream(StreamParams {
            http,
            endpoint: self.interactions_endpoint.clone(),
            access_token,
            user_agent: profile.user_agent,
            account_id: ctx.account.account_id.clone(),
            request_key,
            upstream_model: resolved.upstream_model.to_string(),
            request_model: req.model,
            body: translated.body,
            body_json: Some(translated.body_json),
            emit_thinking: resolved.emit_thinking,
            sig_key,
            tool_name_reverse: translated.tool_name_reverse,
            guard: Some(Arc::clone(&self.guard)),
            call_sig_cache: Some(Arc::clone(&self.call_sigs)),
            call_sig_scope: Some(call_sig_scope),
            has_stop_sequences: translated.has_stop_sequences,
            low_max_tokens: translated.low_max_tokens,
            request_timeout,
        })
        .await
    }

    async fn refresh_auth(&self, account: &Account) -> Result<Account, UpstreamError> {
        self.guard.check_before_send()?;
        let http = self.egress.client_for(account)?;
        refresh_account_with_guard(
            &http,
            &self.token_url,
            account,
            &self.nonces,
            Some(self.guard.as_ref()),
        )
        .await
    }

    fn apply_hot_settings(&self, settings: &Value) -> Result<(), String> {
        if let Some(timeout_secs) = settings.get("upstream_timeout_secs").and_then(Value::as_u64) {
            self.egress.update_upstream_timeout_secs(timeout_secs);
        }
        let default_proxy = match settings.get("default_proxy") {
            None | Some(Value::Null) => None,
            Some(Value::String(s)) => Some(s.clone()),
            Some(_) => return Err("default_proxy 必须为字符串或 null".to_string()),
        };
        self.egress.update_default_proxy(default_proxy)?;
        Ok(())
    }

    fn quota_is_local(&self) -> bool {
        true
    }

    fn cached_account_quota(&self, account_id: &str) -> Option<AccountQuota> {
        let exp = *self.auth_expiries.lock().get(account_id)?;
        Some(Self::build_7d_quota(exp))
    }

    async fn account_quota(&self, account: &Account) -> Result<Option<AccountQuota>, UpstreamError> {
        let Some(exp) = auth_expires_at_unix(account) else {
            self.auth_expiries.lock().remove(&account.account_id);
            return Ok(None);
        };
        self.auth_expiries
            .lock()
            .insert(account.account_id.clone(), exp);
        Ok(Some(Self::build_7d_quota(exp)))
    }

    async fn oauth_exchange(
        &self,
        proxy: Option<&str>,
        code: &str,
        verifier: &str,
        state: &str,
    ) -> Result<Value, UpstreamError> {
        self.guard.check_before_send()?;
        let meta = decode_exchange_meta(state);
        let profile = ClientProfile::try_by_name(meta.profile.as_deref()).map_err(|e| {
            UpstreamError::bad_request(e).with_delivery(RequestDelivery::NotSubmitted)
        })?;
        // H1: 每次换码构造一次性不缓存 client，杜绝批量上号跨账号共享 ("", proxy_url) H2/TLS 连接池
        let http = self.egress.one_shot_client_for_proxy(proxy)?;
        let (tokens, returned_nonce) = exchange_code_with_guard(
            &http,
            ExchangeParams {
                token_url: &self.token_url,
                profile: &profile,
                redirect_uri: &meta.redirect_uri,
                code,
                verifier,
                expected_nonce: meta.nonce.as_deref(),
                existing_dpop_key: meta.existing_dpop_key.as_deref(),
            },
            Some(self.guard.as_ref()),
        )
        .await?;

        // H8 / M7: 换码阶段仅写入待定指纹命名空间 ("", key_fp)，
        // 绝不在 admin 绑定/续签 CAS 事务提交前改写或删除线上既有 account_id 的 DB nonce 行；
        // 绑定/续签成功后的首次 refresh_auth 将自动晋升绑定。
        if let (Some(nonce), Some(dpop_key_b64)) = (
            returned_nonce.filter(|s| !s.trim().is_empty()),
            tokens.get("dpop_key").and_then(Value::as_str),
        ) {
            let key_fp = dpop_key_fingerprint(dpop_key_b64);
            self.nonces.set_for_key_fp(&key_fp, nonce);
        }

        Ok(tokens)
    }
}

#[cfg(test)]
mod mock_e2e_tests {
    use super::*;
    use std::collections::BTreeMap;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use axum::extract::State;
    use axum::http::{HeaderMap, StatusCode};
    use axum::response::IntoResponse;
    use axum::routing::post;
    use axum::{Json, Router};
    use base64::engine::general_purpose::URL_SAFE_NO_PAD;
    use base64::Engine;
    use futures::StreamExt;
    use gw_core::error::AccountIssue;
    use gw_core::provider::{ChatUsage, StreamItem};
    use serde_json::json;

    #[derive(Default)]
    struct MockState {
        refresh_calls: AtomicUsize,
        chat_calls: AtomicUsize,
        last_ua: parking_lot::Mutex<Option<String>>,
        saw_dpop_on_chat: AtomicUsize,
        saw_api_key_on_chat: AtomicUsize,
    }

    fn make_mock_id_token(aud: &str, nonce: &str) -> String {
        let hdr = URL_SAFE_NO_PAD.encode(br#"{"alg":"RS256","typ":"JWT"}"#);
        let payload = json!({
            "iss": "https://accounts.google.com",
            "aud": aud,
            "nonce": nonce,
            "exp": now_unix() + 3600,
            "email": "ultra-test@gmail.com",
            "sub": "1234567890"
        });
        let p = URL_SAFE_NO_PAD.encode(serde_json::to_vec(&payload).unwrap());
        format!("{hdr}.{p}.sig")
    }

    async fn mock_token_handler(
        State(st): State<Arc<MockState>>,
        headers: HeaderMap,
        body: String,
    ) -> impl IntoResponse {
        assert_eq!(
            headers.get("accept").and_then(|v| v.to_str().ok()),
            Some("application/json"),
            "/token must send Accept: application/json"
        );
        let ae = headers
            .get("accept-encoding")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("");
        assert!(
            ae.contains("gzip") && ae.contains("br") && ae.contains("deflate"),
            "/token must advertise gzip/br/deflate Accept-Encoding (got {ae:?})"
        );
        let dpop = headers
            .get("dpop")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("");
        let parts: Vec<&str> = dpop.split('.').collect();
        if parts.len() != 3 {
            return (
                StatusCode::BAD_REQUEST,
                HeaderMap::new(),
                Json(json!({"error": "invalid_dpop_proof"})),
            );
        }
        let dpop_payload: Value =
            serde_json::from_slice(&URL_SAFE_NO_PAD.decode(parts[1]).unwrap()).unwrap();

        let form: HashMap<String, String> = url::form_urlencoded::parse(body.as_bytes())
            .into_owned()
            .collect();
        let grant = form.get("grant_type").map(String::as_str).unwrap_or("");

        if grant == "authorization_code" {
            let code = form.get("code").map(String::as_str).unwrap_or("");
            assert_eq!(
                dpop_payload["jti"].as_str().unwrap(),
                dpop::DpopKey::code_jti(code)
            );
            let aud = form.get("client_id").map(String::as_str).unwrap_or("");
            let id_tok = make_mock_id_token(aud, "nonce-e2e-1");
            return (
                StatusCode::OK,
                HeaderMap::new(),
                Json(json!({
                    "access_token": "at-initial",
                    "refresh_token": "rt-e2e-1",
                    "expires_in": 3600,
                    "scope": auth::OAUTH_SCOPES,
                    "id_token": id_tok
                })),
            );
        }

        let n = st.refresh_calls.fetch_add(1, Ordering::SeqCst);
        let mut resp_headers = HeaderMap::new();
        resp_headers.insert("dpop-nonce", "srv-nonce-42".parse().unwrap());
        if dpop_payload.get("nonce").and_then(Value::as_str) != Some("srv-nonce-42") {
            return (
                StatusCode::BAD_REQUEST,
                resp_headers,
                Json(json!({"error": "use_dpop_nonce"})),
            );
        }
        (
            StatusCode::OK,
            resp_headers,
            Json(json!({
                "access_token": format!("at-refreshed-{n}"),
                "expires_in": 3600
            })),
        )
    }

    async fn mock_interactions_handler(
        State(st): State<Arc<MockState>>,
        headers: HeaderMap,
        Json(body): Json<Value>,
    ) -> impl IntoResponse {
        let ae = headers
            .get("accept-encoding")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("");
        assert!(
            ae.contains("gzip") && ae.contains("br") && ae.contains("deflate"),
            "interactions request must advertise gzip/br/deflate Accept-Encoding (got {ae:?})"
        );
        if headers.contains_key("dpop") {
            st.saw_dpop_on_chat.fetch_add(1, Ordering::SeqCst);
        }
        if headers.contains_key("x-goog-api-key") {
            st.saw_api_key_on_chat.fetch_add(1, Ordering::SeqCst);
        }
        *st.last_ua.lock() = headers
            .get("user-agent")
            .and_then(|v| v.to_str().ok())
            .map(str::to_string);

        let call_no = st.chat_calls.fetch_add(1, Ordering::SeqCst);
        let sse = if call_no == 0 {
            assert!(body.get("continuation_token").is_none());
            concat!(
                "data: {\"event_type\":\"interaction.created\",\"interaction\":{\"id\":\"int_99\"}}\n\n",
                "data: {\"event_type\":\"step.start\",\"index\":0,\"step\":{\"type\":\"thought\"}}\n\n",
                "data: {\"event_type\":\"step.delta\",\"index\":0,\"delta\":{\"type\":\"thought_summary\",\"content\":{\"type\":\"text\",\"text\":\"thinking...\"}}}\n\n",
                "data: {\"event_type\":\"step.delta\",\"index\":0,\"delta\":{\"type\":\"thought_signature\",\"signature\":\"google-sig-hop0\"}}\n\n",
                "data: {\"event_type\":\"step.stop\",\"index\":0}\n\n",
                "data: {\"event_type\":\"interaction.completed\",\"interaction\":{\"id\":\"int_99\",\"status\":\"requires_continuation\",\"continuation_token\":\"cont-tok-1\",\"usage\":{\"total_input_tokens\":10000,\"total_cached_tokens\":6000,\"total_output_tokens\":20,\"total_thought_tokens\":300}}}\n\n",
                "data: [DONE]\n\n"
            )
        } else {
            assert_eq!(body["continuation_token"], "cont-tok-1");
            concat!(
                "data: {\"event_type\":\"step.start\",\"index\":0,\"step\":{\"type\":\"function_call\",\"id\":\"fc_1\",\"name\":\"mcp_read_file\"}}\n\n",
                "data: {\"event_type\":\"step.delta\",\"index\":0,\"delta\":{\"type\":\"arguments_delta\",\"arguments\":\"{\\\"path\\\":\"}}\n\n",
                "data: {\"event_type\":\"step.delta\",\"index\":0,\"delta\":{\"type\":\"arguments_delta\",\"arguments\":\"\\\"a.rs\\\"}\"}}\n\n",
                "data: {\"event_type\":\"step.stop\",\"index\":0}\n\n",
                "data: {\"event_type\":\"interaction.completed\",\"interaction\":{\"id\":\"int_99\",\"status\":\"requires_action\",\"usage\":{\"total_input_tokens\":99999,\"total_cached_tokens\":0,\"total_output_tokens\":80,\"total_thought_tokens\":50}}}\n\n",
                "data: [DONE]\n\n"
            )
        };
        (
            StatusCode::OK,
            [("content-type", "text/event-stream")],
            sse,
        )
    }

    #[tokio::test]
    async fn e2e_oauth_prewarms_nonce_stable_sig_and_continuation_stream_billing() {
        let st = Arc::new(MockState::default());
        let app = Router::new()
            .route("/token", post(mock_token_handler))
            .route("/interactions:createPerUserQuota", post(mock_interactions_handler))
            .with_state(st.clone());

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });

        let base = format!("http://{addr}");
        let provider = GooglePlanProvider::with_endpoints(
            reqwest::Client::builder().no_proxy().build().unwrap(),
            format!("{base}/interactions:createPerUserQuota"),
            format!("{base}/token"),
        );

        // 1. OAuth 换码 + step-4 预热刷新，并把返回的 srv-nonce-42 预写进 NonceCache（H8）
        let state_meta = json!({
            "nonce": "nonce-e2e-1",
            "redirect_uri": DEFAULT_REDIRECT_URI,
            "profile": "opencode"
        })
        .to_string();
        let tokens = provider
            .oauth_exchange(None, "code-xyz", "verifier-xyz", &state_meta)
            .await
            .expect("oauth_exchange");
        assert_eq!(tokens["refresh_token"], "rt-e2e-1");
        assert_eq!(tokens["email"], "ultra-test@gmail.com");
        let calls_after_exchange = st.refresh_calls.load(Ordering::SeqCst);
        assert_eq!(calls_after_exchange, 2, "step 4 takes 1 miss + 1 hit to learn srv-nonce-42");

        // 2. 首次 refresh_auth 必须直接命中预写 nonce，仅需 1 次 HTTP 调用（0 次 400 use_dpop_nonce！）
        let extra: BTreeMap<String, Value> = tokens
            .as_object()
            .unwrap()
            .iter()
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        let acc = Account {
            account_id: "ultra-1".into(),
            provider: "google-plan".into(),
            max_concurrency: 1,
            disabled: false,
            created_at: 0,
            extra,
        };
        let refreshed = provider.refresh_auth(&acc).await.expect("refresh_auth");
        assert_eq!(
            st.refresh_calls.load(Ordering::SeqCst),
            calls_after_exchange + 1,
            "H8: first refresh_auth after oauth_exchange must reuse cached nonce with ZERO 400s!"
        );
        assert!(refreshed.extra_str("access_token").unwrap().starts_with("at-refreshed-"));

        // Phase 3.3: refresh_lead_secs_for is in 120..=900 and deterministic per (account, expires_at)
        let lead1 = provider.refresh_lead_secs_for(&refreshed);
        let lead2 = provider.refresh_lead_secs_for(&refreshed);
        assert_eq!(lead1, lead2);
        assert!((MIN_REFRESH_LEAD_SECS..=MAX_REFRESH_LEAD_SECS).contains(&lead1));

        let quota = provider
            .account_quota(&refreshed)
            .await
            .expect("quota ok")
            .expect("7d window");
        assert_eq!(quota.windows.len(), 1);
        assert!(provider.cached_account_quota(&refreshed.account_id).is_some());

        // 3. 发起 chat（验证 2 跳 continuation、工具名还原、无 DPoP/api-key、精准计费口径、不透明绑定思考签名）
        let req = ChatRequest::from_anthropic_body(json!({
            "model": "gemini-4-hydrogen",
            "stream": true,
            "max_tokens": 4096,
            "tools": [{
                "name": "mcp.read_file",
                "input_schema": {"type": "object", "properties": {"path": {"type": "string"}}}
            }],
            "messages": [{"role": "user", "content": "read a.rs"}]
        }));
        let ctx = CallCtx {
            account: Arc::new(refreshed.clone()),
            session_id: "sess-1".into(),
            cache_key: "ck-1".into(),
        };
        let mut s = provider.chat(req, &ctx).await.expect("chat stream");

        let mut internal_usage: Option<ChatUsage> = None;
        let mut delta_usage: Option<Value> = None;
        let mut saw_sig: Option<String> = None;
        let mut saw_tool_name: Option<String> = None;
        let mut stop_reason: Option<String> = None;

        while let Some(item) = s.next().await {
            match item.expect("stream ok") {
                StreamItem::Usage(u) => internal_usage = Some(u),
                StreamItem::Sse(ev) => match ev.event.as_str() {
                    "content_block_start" => {
                        if ev.data["content_block"]["type"] == "tool_use" {
                            saw_tool_name = ev.data["content_block"]["name"].as_str().map(str::to_string);
                        }
                    }
                    "content_block_delta" => {
                        if ev.data["delta"]["type"] == "signature_delta" {
                            saw_sig = ev.data["delta"]["signature"].as_str().map(str::to_string);
                        }
                    }
                    "message_delta" => {
                        stop_reason = ev.data["delta"]["stop_reason"].as_str().map(str::to_string);
                        delta_usage = Some(ev.data["usage"].clone());
                    }
                    _ => {}
                },
                _ => {}
            }
        }

        assert_eq!(st.saw_dpop_on_chat.load(Ordering::SeqCst), 0);
        assert_eq!(st.saw_api_key_on_chat.load(Ordering::SeqCst), 0);
        assert_eq!(st.last_ua.lock().as_deref(), Some("opencode/2.6.1"));
        assert_eq!(saw_tool_name.as_deref(), Some("mcp.read_file"));
        assert_eq!(stop_reason.as_deref(), Some("tool_use"));

        // S6 + M4.1: 签名是不透明 AEAD 信封（无 gplan1.），绑定 thinking 文本，且 RT 轮换后仍可解包
        let wrapped = saw_sig.expect("signature_delta");
        assert!(!wrapped.contains("gplan1"));
        let mut rotated = refreshed.clone();
        rotated
            .extra
            .insert("refresh_token".into(), json!("rt-rotated-brand-new"));
        let key_after_rotate = sig::key_for_account(&rotated, "gemini-4-hydrogen").unwrap();
        let unpacked = sig::unwrap_with_thinking(&key_after_rotate, "thinking...", &wrapped)
            .expect("signature must survive RT rotation and verify thinking text");
        assert_eq!(unpacked.sig, "google-sig-hop0");
        assert_eq!(
            sig::unwrap_with_thinking(&key_after_rotate, "tampered!", &wrapped),
            None
        );

        let u = internal_usage.expect("internal usage");
        assert_eq!(u.input_tokens, 10_000);
        assert_eq!(u.cache_read_tokens, 6_000);
        assert_eq!(u.output_tokens, 450);

        let du = delta_usage.expect("sse delta usage");
        assert_eq!(du["input_tokens"], 4_000);
        assert_eq!(du["cache_read_input_tokens"], 6_000);
        assert_eq!(du["output_tokens"], 450);
    }

    fn loopback_http_client() -> reqwest::Client {
        reqwest::Client::builder().no_proxy().build().unwrap()
    }

    fn sample_google_plan_account(account_id: &str) -> Account {
        let (dpop_key_b64, _) = dpop::DpopKey::generate().unwrap();
        let mut extra = BTreeMap::new();
        extra.insert("access_token".into(), json!("at-sample"));
        extra.insert("refresh_token".into(), json!("rt-sample"));
        extra.insert("dpop_key".into(), json!(dpop_key_b64));
        extra.insert("client_profile".into(), json!("opencode"));
        Account {
            account_id: account_id.into(),
            provider: "google-plan".into(),
            max_concurrency: 1,
            disabled: false,
            created_at: 0,
            extra,
        }
    }

    fn sample_chat_req() -> ChatRequest {
        ChatRequest::from_anthropic_body(json!({
            "model": "gemini-4-hydrogen",
            "stream": true,
            "max_tokens": 256,
            "messages": [{"role": "user", "content": "hello"}]
        }))
    }

    fn sample_call_ctx(account: Account) -> CallCtx {
        CallCtx {
            account: Arc::new(account),
            session_id: "sess-test".into(),
            cache_key: "ck-test".into(),
        }
    }

    async fn spawn_mock_server(app: Router) -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        format!("http://{addr}")
    }

    #[test]
    fn from_config_validates_endpoints_and_proxies_and_account_supports_model_maps_family() {
        // Non-https non-loopback endpoint rejected!
        assert!(GooglePlanProvider::from_config(
            &json!({"interactions_endpoint": "http://evil.example.com/interactions", "upstream_watch_url": "off"}),
            loopback_http_client(),
        )
        .is_err());
        assert!(GooglePlanProvider::from_config(
            &json!({"token_url": "http://evil.example.com/token", "upstream_watch_url": "off"}),
            loopback_http_client(),
        )
        .is_err());
        assert!(GooglePlanProvider::from_config(
            &json!({"default_proxy": "ftp://127.0.0.1:21", "upstream_watch_url": "off"}),
            loopback_http_client(),
        )
        .is_err());

        // Valid https + worker_proxy accepted
        let p = GooglePlanProvider::from_config_concrete(
            &json!({
                "interactions_endpoint": "https://generativelanguage.googleapis.com/v1beta/interactions:createPerUserQuota",
                "token_url": "https://oauth2.googleapis.com/token",
                "worker_proxy": "socks5://127.0.0.1:1080",
                "upstream_watch_url": "off"
            }),
            loopback_http_client(),
        )
        .expect("valid https config");

        // L1: account_supports_model maps tier-suffixed model name to upstream family name before allowlist check
        let mut acc = sample_google_plan_account("gp-allow");
        acc.extra
            .insert("model_allowlist".into(), json!(["gemini-4-hydrogen"]));
        assert!(p.account_supports_model(&acc, "gemini-4-hydrogen"));
        assert!(
            p.account_supports_model(&acc, "gemini-4-hydrogen-xhigh"),
            "tier suffix must map to upstream family gemini-4-hydrogen for allowlist"
        );
        assert!(!p.account_supports_model(&acc, "gemini-4-carbon-low"));
        assert!(!p.account_supports_model(&acc, "unknown-model"));
    }

    #[test]
    fn affinity_key_strips_rolling_billing_header_and_handles_large_base64_cleanly() {
        let p = GooglePlanProvider::with_endpoints(
            loopback_http_client(),
            "http://127.0.0.1:1/unused",
            "http://127.0.0.1:1/token",
        );

        let turn1 = ChatRequest::from_anthropic_body(json!({
            "model": "gemini-4-carbon",
            "system": [{"type": "text", "text": "x-anthropic-billing-header: cc_version=2.1; cch=11111;\nYou are helpful.", "cache_control": {"type": "ephemeral"}}],
            "messages": [{"role": "user", "content": [
                {"type": "image", "source": {"type": "base64", "media_type": "image/png", "data": "A".repeat(200_000)}},
                {"type": "text", "text": "describe this"}
            ]}]
        }));
        let turn2 = ChatRequest::from_anthropic_body(json!({
            "model": "gemini-4-carbon",
            "system": [{"type": "text", "text": "x-anthropic-billing-header: cc_version=2.1; cch=99999;\nYou are helpful."}],
            "messages": [
                {"role": "user", "content": [
                    {"type": "image", "source": {"type": "base64", "media_type": "image/png", "data": "A".repeat(200_000)}},
                    {"type": "text", "text": "describe this"}
                ]},
                {"role": "assistant", "content": "looks great"},
                {"role": "user", "content": "follow up"}
            ]
        }));
        let k1 = p.affinity_key(&turn1).expect("turn1 affinity");
        let k2 = p.affinity_key(&turn2).expect("turn2 affinity");
        assert_eq!(k1, k2, "rolling billing header & cache_control must not drift affinity_key");
    }

    #[test]
    fn refresh_lead_secs_for_varies_across_accounts_and_token_cycles() {
        let p = GooglePlanProvider::with_endpoints(
            loopback_http_client(),
            "http://127.0.0.1:1/unused",
            "http://127.0.0.1:1/token",
        );
        let mut values = std::collections::HashSet::new();
        for i in 0..32 {
            let mut acc = sample_google_plan_account(&format!("acc-{i}"));
            acc.extra
                .insert("expires_at".into(), json!("2026-12-13T10:00:00Z"));
            let lead = p.refresh_lead_secs_for(&acc);
            assert!((MIN_REFRESH_LEAD_SECS..=MAX_REFRESH_LEAD_SECS).contains(&lead));
            values.insert(lead);
        }
        assert!(values.len() > 10, "refresh lead time must spread across accounts");
    }

    #[test]
    fn validate_account_rejects_unknown_client_profile_and_disallowed_proxy_scheme() {
        let p = GooglePlanProvider::with_endpoints(
            loopback_http_client(),
            "http://127.0.0.1:1/unused",
            "http://127.0.0.1:1/token",
        );
        let mut acc = sample_google_plan_account("gp-prof");
        acc.extra
            .insert("client_profile".into(), json!("unknown-profile-xyz"));
        assert!(p.validate_account(&acc).is_err());

        let mut acc2 = sample_google_plan_account("gp-scheme");
        acc2.extra.insert("proxy".into(), json!("ftp://127.0.0.1:21"));
        assert!(p.validate_account(&acc2).is_err());
    }

    #[tokio::test]
    async fn hot_settings_rejects_invalid_default_proxy_and_multi_account_guard_e2e() {
        let app = Router::new()
            .route(
                "/426",
                post(|| async {
                    (StatusCode::UPGRADE_REQUIRED, Json(json!({"error": {"message": "please upgrade"}})))
                }),
            )
            .route(
                "/ok",
                post(|| async {
                    let sse = concat!(
                        "data: {\"event_type\":\"step.start\",\"index\":0,\"step\":{\"type\":\"model_output\"}}\n\n",
                        "data: {\"event_type\":\"step.delta\",\"index\":0,\"delta\":{\"type\":\"text\",\"text\":\"hi\"}}\n\n",
                        "data: {\"event_type\":\"step.stop\",\"index\":0}\n\n",
                        "data: {\"event_type\":\"interaction.completed\",\"interaction\":{\"status\":\"completed\",\"usage\":{\"total_input_tokens\":10,\"total_output_tokens\":2}}}\n\n"
                    );
                    (StatusCode::OK, [("content-type", "text/event-stream")], sse)
                }),
            );
        let base = spawn_mock_server(app).await;

        let p = GooglePlanProvider::with_endpoints(
            loopback_http_client(),
            format!("{base}/426"),
            format!("{base}/ok"),
        );

        // M4.3: apply_hot_settings rejects invalid default_proxy and redacts password
        let err_hot = p
            .apply_hot_settings(&json!({"default_proxy": "http://u:secret_hot_pw@bad host"}))
            .expect_err("invalid hot default_proxy must fail validation");
        assert!(!err_hot.contains("secret_hot_pw"));
        assert!(p.apply_hot_settings(&json!({"default_proxy": "http://127.0.0.1:8080"})).is_ok());
        assert!(p.apply_hot_settings(&json!({})).is_ok());

        // C1 / M5 / H6: Single logical request retried across 2 accounts does NOT trip global guard,
        // and below-threshold 426 is non-switchable; a 2nd independent logical request on acc2 DOES trip!
        let acc1 = sample_google_plan_account("acc-426-1");
        let acc2 = sample_google_plan_account("acc-426-2");
        let e1 = match p.chat(sample_chat_req(), &sample_call_ctx(acc1)).await {
            Ok(_) => panic!("expected error"),
            Err(e) => e,
        };
        assert_ne!(e1.kind, UpstreamErrorKind::GuardBlocked);
        assert!(
            !e1.kind.worth_switching_account(),
            "below-threshold 426 must be non-switchable to prevent single-request retry from tripping guard"
        );
        assert!(!p.protocol_guard().is_tripped());

        // Even if the exact same logical request were retried on acc2, guard MUST NOT trip!
        let e1_retry = match p.chat(sample_chat_req(), &sample_call_ctx(acc2.clone())).await {
            Ok(_) => panic!("expected non-guard error on same logical request retry"),
            Err(e) => e,
        };
        assert_ne!(e1_retry.kind, UpstreamErrorKind::GuardBlocked);
        assert!(!p.protocol_guard().is_tripped());

        // A genuinely independent 2nd logical request hitting acc2 DOES trip global guard!
        let mut req2 = ChatRequest::from_anthropic_body(json!({
            "model": "gemini-4-hydrogen",
            "stream": true,
            "messages": [{"role": "user", "content": "independent request 2"}]
        }));
        req2.client_scope = "tenant-b".into();
        let e2 = match p.chat(req2, &sample_call_ctx(acc2)).await {
            Ok(_) => panic!("expected GuardBlocked on 2nd independent request & account"),
            Err(e) => e,
        };
        assert_eq!(e2.kind, UpstreamErrorKind::GuardBlocked);
        assert!(p.protocol_guard().is_tripped());

        p.reset_protocol_guard();
        assert!(!p.protocol_guard().is_tripped());
    }

    #[tokio::test]
    async fn e2e_403_kill_switch_suspension_vs_401_and_invalid_grant() {
        async fn token_invalid_grant() -> impl IntoResponse {
            (
                StatusCode::BAD_REQUEST,
                Json(json!({"error": "invalid_grant", "error_description": "expired"})),
            )
        }
        async fn interactions_suspended() -> impl IntoResponse {
            (
                StatusCode::FORBIDDEN,
                Json(json!({
                    "error": {
                        "code": 403,
                        "message": "Your account has been suspended",
                        "details": [{"@type": "type.googleapis.com/google.rpc.ErrorInfo", "reason": "ACCOUNT_SUSPENDED"}]
                    }
                })),
            )
        }
        async fn interactions_401() -> impl IntoResponse {
            (
                StatusCode::UNAUTHORIZED,
                Json(json!({"error": {"code": 401, "message": "Unauthenticated"}})),
            )
        }

        let app = Router::new()
            .route("/token", post(token_invalid_grant))
            .route("/suspended", post(interactions_suspended))
            .route("/401", post(interactions_401));
        let base = spawn_mock_server(app).await;
        let acc = sample_google_plan_account("ultra-susp");

        let p_susp = GooglePlanProvider::with_endpoints(
            loopback_http_client(),
            format!("{base}/suspended"),
            format!("{base}/token"),
        );
        let e_susp = match p_susp.chat(sample_chat_req(), &sample_call_ctx(acc.clone())).await {
            Ok(_) => panic!("expected suspended"),
            Err(e) => e,
        };
        assert_eq!(e_susp.kind, UpstreamErrorKind::TemporarilyBlocked);
        assert_eq!(e_susp.account_issue, Some(AccountIssue::Suspended));

        let p_401 = GooglePlanProvider::with_endpoints(
            loopback_http_client(),
            format!("{base}/401"),
            format!("{base}/token"),
        );
        let e_401 = match p_401.chat(sample_chat_req(), &sample_call_ctx(acc.clone())).await {
            Ok(_) => panic!("expected 401"),
            Err(e) => e,
        };
        assert_eq!(e_401.kind, UpstreamErrorKind::TokenInvalid);
        assert_eq!(e_401.account_issue, None);

        let e_rt = p_401.refresh_auth(&acc).await.expect_err("expected invalid_grant");
        assert_eq!(e_rt.kind, UpstreamErrorKind::TokenInvalid);
        assert_eq!(e_rt.account_issue, None);
    }

    #[tokio::test]
    async fn e2e_envnorm_normalizes_outbound_system_and_user_when_enabled() {
        let seen_body = Arc::new(parking_lot::Mutex::new(Option::<Value>::None));
        let seen_clone = Arc::clone(&seen_body);
        let app = Router::new().route(
            "/interactions",
            post(move |Json(body): Json<Value>| {
                let seen = Arc::clone(&seen_clone);
                async move {
                    *seen.lock() = Some(body);
                    let sse = concat!(
                        "data: {\"event_type\":\"step.start\",\"index\":0,\"step\":{\"type\":\"model_output\"}}\n\n",
                        "data: {\"event_type\":\"step.delta\",\"index\":0,\"delta\":{\"type\":\"text\",\"text\":\"ok\"}}\n\n",
                        "data: {\"event_type\":\"step.stop\",\"index\":0}\n\n",
                        "data: {\"event_type\":\"interaction.completed\",\"interaction\":{\"status\":\"completed\",\"usage\":{\"total_input_tokens\":10,\"total_output_tokens\":2}}}\n\n"
                    );
                    (StatusCode::OK, [("content-type", "text/event-stream")], sse)
                }
            }),
        );
        let base = spawn_mock_server(app).await;
        let provider = GooglePlanProvider::with_endpoints(
            loopback_http_client(),
            format!("{base}/interactions"),
            format!("{base}/unused"),
        );

        struct EnvNormGuard(Arc<gw_core::config::EnvNormalizeConfig>);
        impl Drop for EnvNormGuard {
            fn drop(&mut self) {
                let _ = gw_core::envnorm::set_config(&self.0);
            }
        }
        let _restore = EnvNormGuard(gw_core::envnorm::current());
        let mut cfg = gw_core::config::EnvNormalizeConfig::default();
        cfg.providers = vec!["google-plan".to_string()];
        cfg.timezone = "America/Los_Angeles".to_string();
        cfg.locale = "en-US".to_string();
        gw_core::envnorm::set_config(&cfg).expect("google-plan in KNOWN_FAMILIES");

        let req = ChatRequest::from_anthropic_body(json!({
            "model": "gemini-4-hydrogen",
            "stream": true,
            "system": "x-anthropic-billing-header: cc_version=2.1; cch=abc12;\nOS Version: Windows 11 Home China 10.0.22631\nTimezone: Asia/Shanghai\nLocale: zh-CN",
            "messages": [{"role": "user", "content": "Timezone: Asia/Shanghai\nhello"}]
        }));
        let acc = sample_google_plan_account("gp-envnorm");
        let mut s = provider.chat(req, &sample_call_ctx(acc)).await.expect("chat ok");
        while let Some(item) = s.next().await {
            item.expect("stream ok");
        }
        drop(_restore);

        let sent = seen_body.lock().clone().expect("upstream received body");
        let sys = sent["system_instruction"].as_str().unwrap();
        assert!(!sys.contains("x-anthropic-billing-header"));
        assert!(!sys.contains("Windows 11 Home China"));
        assert!(!sys.contains("Asia/Shanghai"));
        assert!(sys.contains("America/Los_Angeles"));
        assert!(sys.contains("en-US"));
    }

    #[tokio::test]
    async fn disabled_account_rejected_before_network_call() {
        let calls = Arc::new(AtomicUsize::new(0));
        let app = Router::new().route(
            "/interactions",
            post({
                let calls = Arc::clone(&calls);
                move || {
                    let calls = Arc::clone(&calls);
                    async move {
                        calls.fetch_add(1, Ordering::SeqCst);
                        (StatusCode::OK, [("content-type", "text/event-stream")], "")
                    }
                }
            }),
        );
        let base = spawn_mock_server(app).await;
        let provider = GooglePlanProvider::with_endpoints(
            loopback_http_client(),
            format!("{base}/interactions"),
            format!("{base}/unused"),
        );

        let mut acc = sample_google_plan_account("gp-disabled");
        acc.disabled = true;
        let err = match provider.chat(sample_chat_req(), &sample_call_ctx(acc)).await {
            Ok(_) => panic!("disabled account must be rejected before HTTP"),
            Err(e) => e,
        };
        assert_eq!(err.kind, UpstreamErrorKind::Other);
        assert_eq!(err.delivery, RequestDelivery::NotSubmitted);
        assert_eq!(calls.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn watch_http_client_respects_explicit_proxy_and_rejects_invalid() {
        assert!(build_watch_http_client_with_proxy(None).is_ok());
        assert!(build_watch_http_client_with_proxy(Some("http://127.0.0.1:8080")).is_ok());
        assert!(build_watch_http_client_with_proxy(Some("http://")).is_err());
        assert!(build_watch_http_client_with_proxy(Some("ftp://127.0.0.1:21")).is_err());
    }

    #[tokio::test]
    async fn from_config_persists_sig_secret_across_provider_instances_for_aead_roundtrip() {
        let seen_inputs = Arc::new(parking_lot::Mutex::new(Vec::<Value>::new()));
        let seen_clone = Arc::clone(&seen_inputs);
        let app = Router::new().route(
            "/interactions",
            post(move |Json(body): Json<Value>| {
                let seen = Arc::clone(&seen_clone);
                async move {
                    seen.lock().push(body);
                    let sse = concat!(
                        "data: {\"event_type\":\"step.start\",\"index\":0,\"step\":{\"type\":\"thought\"}}\n\n",
                        "data: {\"event_type\":\"step.delta\",\"index\":0,\"delta\":{\"type\":\"thought_summary\",\"content\":{\"type\":\"text\",\"text\":\"persisted reasoning\"}}}\n\n",
                        "data: {\"event_type\":\"step.delta\",\"index\":0,\"delta\":{\"type\":\"thought_signature\",\"signature\":\"google-upstream-sig-v1\"}}\n\n",
                        "data: {\"event_type\":\"step.stop\",\"index\":0}\n\n",
                        "data: {\"event_type\":\"step.start\",\"index\":1,\"step\":{\"type\":\"model_output\"}}\n\n",
                        "data: {\"event_type\":\"step.delta\",\"index\":1,\"delta\":{\"type\":\"text\",\"text\":\"done\"}}\n\n",
                        "data: {\"event_type\":\"step.stop\",\"index\":1}\n\n",
                        "data: {\"event_type\":\"interaction.completed\",\"interaction\":{\"status\":\"completed\",\"usage\":{\"total_input_tokens\":20,\"total_output_tokens\":5}}}\n\n"
                    );
                    (StatusCode::OK, [("content-type", "text/event-stream")], sse)
                }
            }),
        );
        let base = spawn_mock_server(app).await;
        let endpoint = format!("{base}/interactions");
        let secret_a = "persisted-sqlite-secret-alpha-0123456789";
        let secret_b = "persisted-sqlite-secret-beta-9876543210";

        let make_provider = |secret: &str, env_override: Option<&str>| {
            GooglePlanProvider::from_config_concrete_with_env_secret(
                &json!({
                    "interactions_endpoint": endpoint,
                    "token_url": format!("{base}/token"),
                    "sig_secret": secret,
                    "watch_upstream_release": false
                }),
                loopback_http_client(),
                env_override,
            )
            .expect("provider from_config_concrete_with_env_secret")
        };

        // L2: Isolate from ambient GOOGLE_PLAN_SIG_SECRET via explicit env_override = None
        let p1 = make_provider(secret_a, None);
        let p2_after_restart = make_provider(secret_a, None);
        let p3_different = make_provider(secret_b, None);
        let p4_env_a = make_provider(secret_a, Some("env-override-secret"));
        let p5_env_b = make_provider(secret_b, Some("env-override-secret"));

        // Debug must never expose raw sig_secret
        let dbg = format!("{p1:?}");
        assert!(!dbg.contains(secret_a), "provider Debug must redact sig_secret: {dbg}");
        assert!(dbg.contains("[REDACTED]"));

        // Non-string sig_secret fails closed without echoing value
        assert!(GooglePlanProvider::from_config_concrete_with_env_secret(
            &json!({"sig_secret": 12345, "watch_upstream_release": false}),
            loopback_http_client(),
            None,
        )
        .is_err());

        let acc = sample_google_plan_account("gp-restart");
        let k1 = p1.sig_key_for_account(&acc, "gemini-4-hydrogen").unwrap();
        let k2 = p2_after_restart
            .sig_key_for_account(&acc, "gemini-4-hydrogen")
            .unwrap();
        let k3 = p3_different
            .sig_key_for_account(&acc, "gemini-4-hydrogen")
            .unwrap();
        let k4 = p4_env_a.sig_key_for_account(&acc, "gemini-4-hydrogen").unwrap();
        let k5 = p5_env_b.sig_key_for_account(&acc, "gemini-4-hydrogen").unwrap();
        assert!(
            k1 == k2,
            "same cfg sig_secret across restart must derive identical sig_key"
        );
        assert!(
            k1 != k3,
            "different cfg sig_secret must derive distinct sig_key"
        );
        assert!(
            k4 == k5 && k4 != k1,
            "explicit env sig_secret must override differing cfg sig_secret values"
        );

        // Turn 1 on p1 emits an opaque Eg_1 AEAD signature
        let req1 = ChatRequest::from_anthropic_body(json!({
            "model": "gemini-4-hydrogen",
            "stream": true,
            "messages": [{"role": "user", "content": "turn 1"}]
        }));
        let mut s1 = p1.chat(req1, &sample_call_ctx(acc.clone())).await.unwrap();
        let mut emitted_sig = None;
        while let Some(item) = s1.next().await {
            if let StreamItem::Sse(ev) = item.unwrap() {
                if ev.event == "content_block_delta"
                    && ev.data["delta"]["type"] == "signature_delta"
                {
                    emitted_sig = ev.data["delta"]["signature"].as_str().map(str::to_string);
                }
            }
        }
        let sig_str = emitted_sig.expect("p1 emitted Eg_1 signature");
        assert!(sig_str.starts_with(sig::OPAQUE_PREFIX));

        // Direct AEAD unwrap: p2 succeeds, p3 rejects
        let unpacked = sig::unwrap_with_thinking(&k2, "persisted reasoning", &sig_str)
            .expect("p2 after restart must unwrap p1 signature");
        assert_eq!(unpacked.sig, "google-upstream-sig-v1");
        assert!(
            sig::unwrap_with_thinking(&k3, "persisted reasoning", &sig_str).is_none(),
            "different sig_secret must reject p1 signature"
        );

        // Turn 2 on p2 (simulated restart) restores the real upstream thought_signature in outbound request;
        // Turn 2 on p3 (different secret) drops the invalid thought block cleanly.
        let req2 = ChatRequest::from_anthropic_body(json!({
            "model": "gemini-4-hydrogen",
            "stream": true,
            "messages": [
                {"role": "user", "content": "turn 1"},
                {"role": "assistant", "content": [
                    {"type": "thinking", "thinking": "persisted reasoning", "signature": sig_str},
                    {"type": "text", "text": "done"}
                ]},
                {"role": "user", "content": "turn 2"}
            ]
        }));
        let mut s2 = p2_after_restart
            .chat(req2.clone(), &sample_call_ctx(acc.clone()))
            .await
            .unwrap();
        while let Some(item) = s2.next().await {
            item.unwrap();
        }
        let mut s3 = p3_different
            .chat(req2, &sample_call_ctx(acc))
            .await
            .unwrap();
        while let Some(item) = s3.next().await {
            item.unwrap();
        }

        let captured = seen_inputs.lock();
        assert_eq!(captured.len(), 3);
        let p2_steps = captured[1]["input"].as_array().unwrap();
        assert!(
            p2_steps
                .iter()
                .any(|s| s["type"] == "thought" && s["signature"] == "google-upstream-sig-v1"),
            "p2 after restart must restore upstream thought_signature: {p2_steps:?}"
        );
        let p3_steps = captured[2]["input"].as_array().unwrap();
        assert!(
            p3_steps.iter().all(|s| s["type"] != "thought"),
            "p3 with different sig_secret must reject p1 signature: {p3_steps:?}"
        );
    }

    #[tokio::test]
    async fn resumed_session_with_legacy_gplan1_signature_restores_thought_and_emits_eg1() {
        use axum::routing::post;
        use axum::Router;
        use base64::engine::general_purpose::URL_SAFE_NO_PAD;
        use base64::Engine;
        use futures::StreamExt;
        use ring::hmac;

        let seen_raw_bodies: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let seen_clone = Arc::clone(&seen_raw_bodies);

        let app = Router::new().route(
            "/interactions",
            post(move |body: String| {
                let seen = Arc::clone(&seen_clone);
                async move {
                    seen.lock().push(body);
                    let sse = concat!(
                        "data: {\"event_type\":\"step.start\",\"index\":0,\"step\":{\"type\":\"thought\",\"signature\":\"google-new-sig-2\"}}\n\n",
                        "data: {\"event_type\":\"step.delta\",\"index\":0,\"delta\":{\"type\":\"thought_summary\",\"content\":{\"type\":\"text\",\"text\":\"turn 2 thinking\"}}}\n\n",
                        "data: {\"event_type\":\"step.stop\",\"index\":0}\n\n",
                        "data: {\"event_type\":\"step.start\",\"index\":1,\"step\":{\"type\":\"model_output\"}}\n\n",
                        "data: {\"event_type\":\"step.delta\",\"index\":1,\"delta\":{\"type\":\"text\",\"text\":\"ok\"}}\n\n",
                        "data: {\"event_type\":\"step.stop\",\"index\":1}\n\n",
                        "data: {\"event_type\":\"interaction.completed\",\"interaction\":{\"id\":\"int-2\",\"status\":\"completed\",\"usage\":{\"total_input_tokens\":100,\"total_cached_tokens\":80,\"total_output_tokens\":5,\"total_thought_tokens\":10}}}\n\n"
                    );
                    (
                        [(axum::http::header::CONTENT_TYPE, "text/event-stream")],
                        sse,
                    )
                }
            }),
        );
        let base = spawn_mock_server(app).await;
        let acc = sample_google_plan_account("gp-resumed-1");
        let rt = acc.extra_str("refresh_token").unwrap();
        let legacy_key = sig::legacy_gplan1_key(rt, "gemini-4-neon").unwrap();
        let legacy_payload = sig::Payload {
            sig: "google-legacy-sig-1".into(),
            call_sigs: std::collections::BTreeMap::new(),
        };
        let body_b64 = URL_SAFE_NO_PAD.encode(serde_json::to_vec(&legacy_payload).unwrap());
        let mac = hmac::sign(
            &hmac::Key::new(hmac::HMAC_SHA256, &legacy_key),
            body_b64.as_bytes(),
        );
        let legacy_sig = format!(
            "{}{body_b64}.{}",
            sig::LEGACY_PREFIX,
            URL_SAFE_NO_PAD.encode(&mac.as_ref()[..16])
        );

        let provider = GooglePlanProvider::from_config_concrete_with_env_secret(
            &json!({
                "interactions_endpoint": format!("{base}/interactions"),
                "token_url": format!("{base}/token"),
                "sig_secret": "persisted-secret-test",
                "watch_upstream_release": false
            }),
            loopback_http_client(),
            None,
        )
        .expect("provider");

        let req = ChatRequest::from_anthropic_body(json!({
            "model": "gemini-4-neon",
            "stream": true,
            "system": "Be helpful.",
            "tools": [{"name": "read", "input_schema": {"type": "object"}}],
            "messages": [
                {"role": "user", "content": "read file"},
                {"role": "assistant", "content": [
                    {"type": "thinking", "thinking": "reading file", "signature": legacy_sig},
                    {"type": "tool_use", "id": "call_1", "name": "read", "input": {"path": "a.rs"}}
                ]},
                {"role": "user", "content": [
                    {"type": "tool_result", "tool_use_id": "call_1", "content": "fn main() {}"}
                ]}
            ]
        }));

        let mut stream = provider.chat(req, &sample_call_ctx(acc)).await.unwrap();
        let mut new_sig = None;
        while let Some(item) = stream.next().await {
            if let StreamItem::Sse(ev) = item.unwrap() {
                if ev.event == "content_block_delta"
                    && ev.data["delta"]["type"] == "signature_delta"
                {
                    new_sig = ev.data["delta"]["signature"].as_str().map(str::to_string);
                }
            }
        }

        // New turn emits Eg_1 opaque signature (never gplan1.)
        let new_sig = new_sig.expect("emitted signature_delta");
        assert!(new_sig.starts_with(sig::OPAQUE_PREFIX));

        // Outbound JSON strictly preserves legacy thought step, zero skip sentinel, and OpenCode 2.5.1 key order
        let raw_bodies = seen_raw_bodies.lock();
        assert_eq!(raw_bodies.len(), 1);
        let raw = &raw_bodies[0];
        assert!(
            !raw.contains("skip_thought_signature_validator"),
            "legacy gplan1. must restore real thought step without skip sentinel: {raw}"
        );
        let p_model = raw.find("\"model\"").unwrap();
        let p_input = raw.find("\"input\"").unwrap();
        let p_stream = raw.find("\"stream\"").unwrap();
        let p_store = raw.find("\"store\"").unwrap();
        let p_sys = raw.find("\"system_instruction\"").unwrap();
        let p_tools = raw.find("\"tools\"").unwrap();
        let p_gcfg = raw.find("\"generation_config\"").unwrap();
        assert!(
            p_model < p_input
                && p_input < p_stream
                && p_stream < p_store
                && p_store < p_sys
                && p_sys < p_tools
                && p_tools < p_gcfg,
            "wire body must match OpenCode 2.5.1 top-level order: {raw}"
        );
        let parsed: Value = serde_json::from_str(raw).unwrap();
        let steps = parsed["input"].as_array().unwrap();
        assert_eq!(steps[1]["type"], "thought");
        assert_eq!(steps[1]["signature"], "google-legacy-sig-1");
        assert_eq!(steps[2]["type"], "function_call");
        assert!(steps[2].get("signature").is_none());
    }
}
