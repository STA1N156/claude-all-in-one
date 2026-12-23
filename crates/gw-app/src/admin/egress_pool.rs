//! 外部独立代理池 (`gw-egress`) 控制面集成客户端与管理面代理端点。
//!
//! 职责边界：
//! - 仅服务控制面（节点列表、手动选定签发 `direct + permanent` 租约、存量账号补登记、手动标污点、释放租约）；
//! - 数据面完全不依赖 `gw-egress` 在线：账号落库时写入真实直连 `extra.proxy`，`gw-egress` 重启或短时离线不影响在线转发；
//! - 所有发往 `gw-egress` 的令牌与返回的 `proxy_url` 严格脱敏，绝不进日志或对外 GET 响应；
//! - 手动指定 `proxy_id` 时一律传 `strict_preferred: true` + `permanent: true` + `mode: "direct"`，
//!   不可用时 fail-closed 返回明确错误，绝不静默切换其他节点或回退直连。

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::response::IntoResponse;
use axum::routing::{get, post};
use axum::{Json, Router};
use gw_core::config::EgressServiceConfig;
use serde::{Deserialize, Serialize};

use super::accounts::{account_google_plan_proxy, account_proxy};
use super::{internal_error, validate_proxy_url, AdminState};

/// 将 `socks5://`（不区分大小写）规范化为 `socks5h://`，确保 `gw-egress` 签发的 SOCKS5 租约
/// 在代理端解析 DNS，不改写全局 `egress.rs` 行为。
pub(crate) fn normalize_proxy_url(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed
        .get(..9)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case("socks5://"))
    {
        format!("socks5h://{}", &trimmed[9..])
    } else {
        trimmed.to_string()
    }
}

/// 剥离代理 URL 中的 `user:pass@` / token-only `token@` 凭据段、脱敏查询参数值并剥离 `#fragment`。
pub(crate) fn redact_proxy_url(raw: &str) -> String {
    let trimmed = raw.trim();
    let no_frag = trimmed.split('#').next().unwrap_or(trimmed);
    let (base, query_opt) = match no_frag.find('?') {
        Some(q) => (&no_frag[..q], Some(&no_frag[q + 1..])),
        None => (no_frag, None),
    };
    let redacted_base = if let Some(scheme_end) = base.find("://") {
        let after_scheme = &base[scheme_end + 3..];
        let authority_end = after_scheme.find('/').unwrap_or(after_scheme.len());
        let authority = &after_scheme[..authority_end];
        if let Some(at_pos) = authority.rfind('@') {
            format!(
                "{}://{}{}",
                &base[..scheme_end],
                &authority[at_pos + 1..],
                &after_scheme[authority_end..]
            )
        } else {
            base.to_string()
        }
    } else if let Some(at_pos) = base.rfind('@') {
        base[at_pos + 1..].to_string()
    } else {
        base.to_string()
    };
    match query_opt {
        Some(query) if !query.is_empty() => {
            let masked = query
                .split('&')
                .map(|part| match part.split_once('=') {
                    Some((k, _)) if !k.is_empty() => format!("{k}=***"),
                    _ => "***".to_string(),
                })
                .collect::<Vec<_>>()
                .join("&");
            format!("{redacted_base}?{masked}")
        }
        _ => redacted_base,
    }
}

/// 清理错误消息中可能携带的代理 URL 凭据与独立传入的凭据字面量。
pub(crate) fn scrub_error_message(
    raw_err: &str,
    sensitive_urls: &[&str],
    extra_secrets: &[&str],
) -> String {
    let mut out = raw_err.to_string();
    let mut extracted_secrets: Vec<String> = Vec::new();
    for raw in sensitive_urls {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            continue;
        }
        let redacted = redact_proxy_url(trimmed);
        if redacted != trimmed {
            out = out.replace(trimmed, &redacted);
        }
        if let Some(scheme_end) = trimmed.find("://") {
            let after = &trimmed[scheme_end + 3..];
            let auth_end = after.find(['/', '?', '#']).unwrap_or(after.len());
            let authority = &after[..auth_end];
            if let Some(at_pos) = authority.rfind('@') {
                let userinfo = &authority[..at_pos];
                if !userinfo.is_empty() {
                    extracted_secrets.push(format!("{userinfo}@"));
                    if let Some((u, p)) = userinfo.split_once(':') {
                        if !u.is_empty() {
                            extracted_secrets.push(format!("{u}:"));
                        }
                        if p.len() >= 3 {
                            extracted_secrets.push(p.to_string());
                        }
                    } else if userinfo.len() >= 3 {
                        extracted_secrets.push(userinfo.to_string());
                    }
                }
            }
        }
    }
    let mut scrubbed = String::with_capacity(out.len());
    let mut rest = out.as_str();
    while let Some(scheme_pos) = rest.find("://") {
        let prefix = &rest[..scheme_pos];
        let scheme_start = prefix
            .rmatch_indices(|c: char| !(c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.')))
            .next()
            .map(|(i, m)| i + m.len())
            .unwrap_or(0);
        scrubbed.push_str(&rest[..scheme_start]);
        let url_tail = &rest[scheme_start..];
        let url_end = url_tail
            .find(|c: char| {
                c.is_whitespace() || matches!(c, '\'' | '"' | ')' | ']' | '}' | '>' | ',')
            })
            .unwrap_or(url_tail.len());
        let candidate = &url_tail[..url_end];
        if candidate.contains('@') || candidate.contains('?') || candidate.contains('#') {
            scrubbed.push_str(&redact_proxy_url(candidate));
        } else {
            scrubbed.push_str(candidate);
        }
        rest = &url_tail[url_end..];
    }
    scrubbed.push_str(rest);
    out = scrubbed;
    for secret in extra_secrets {
        if !secret.is_empty() {
            out = out.replace(secret, "***");
        }
    }
    for secret in &extracted_secrets {
        out = out.replace(secret, "***");
    }
    out
}

/// `account.extra` 中存放 `gw-egress` 租约与地理快照的键名。
pub(crate) const EXTRA_EGRESS_LEASE_ID: &str = "egress_lease_id";
pub(crate) const EXTRA_EGRESS_PROXY_ID: &str = "egress_proxy_id";
pub(crate) const EXTRA_EGRESS_GEO: &str = "egress_geo";

pub(crate) const EXTRA_GP_EGRESS_LEASE_ID: &str = "google_plan_egress_lease_id";
pub(crate) const EXTRA_GP_EGRESS_PROXY_ID: &str = "google_plan_egress_proxy_id";
pub(crate) const EXTRA_GP_EGRESS_GEO: &str = "google_plan_egress_geo";

/// `egress` 选择器前缀：`"pool:<proxy_id>"` 表示手动指定 `gw-egress` 中的特定节点；
/// `"pool:auto"` 表示显式请求从 `gw-egress` 自动挑选。
pub(crate) const POOL_EGRESS_PREFIX: &str = "pool:";

// ---------------------------------------------------------------------------
// 强类型白名单 DTO（与 gw-egress/API_CONTRACT.md 严格对齐）
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PoolHealth {
    pub status: String,
    pub version: String,
    pub uptime_secs: u64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct PoolStats {
    pub total_proxies: u64,
    #[serde(default)]
    pub by_status: BTreeMap<String, u64>,
    #[serde(default)]
    pub by_ip_type: BTreeMap<String, u64>,
    #[serde(default)]
    pub by_country: BTreeMap<String, u64>,
    #[serde(default)]
    pub by_protocol: BTreeMap<String, u64>,
    #[serde(default)]
    pub by_stability: BTreeMap<String, u64>,
    #[serde(default)]
    pub active_leases: u64,
    #[serde(default)]
    pub active_leases_by_provider: BTreeMap<String, u64>,
    #[serde(default)]
    pub active_taints: u64,
    #[serde(default)]
    pub needs_review_count: u64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct PoolGeoFacts {
    #[serde(default)]
    pub country_code: Option<String>,
    #[serde(default)]
    pub region: Option<String>,
    #[serde(default)]
    pub city: Option<String>,
    #[serde(default)]
    pub postal: Option<String>,
    #[serde(default)]
    pub latitude: Option<f64>,
    #[serde(default)]
    pub longitude: Option<f64>,
    #[serde(default)]
    pub iana_timezone: Option<String>,
    #[serde(default)]
    pub asn: Option<u32>,
    #[serde(default)]
    pub asn_org: Option<String>,
    #[serde(default)]
    pub isp: Option<String>,
    #[serde(default)]
    pub is_native_ip: Option<bool>,
    #[serde(default)]
    pub suggested_locales: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PoolTaintRecord {
    pub id: String,
    pub proxy_id: String,
    #[serde(default)]
    pub provider: Option<String>,
    pub severity: String,
    pub reason: String,
    #[serde(default)]
    pub source: Option<String>,
    pub created_at: String,
    #[serde(default)]
    pub expires_at: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PoolProxyView {
    pub id: String,
    #[serde(default)]
    pub label: Option<String>,
    #[serde(default)]
    pub tags: Vec<String>,
    #[serde(default)]
    pub notes: Option<String>,
    pub host: String,
    pub port: u16,
    #[serde(default)]
    pub has_auth: bool,
    pub redacted_url: String,
    #[serde(default)]
    pub declared_protocol: Option<String>,
    #[serde(default)]
    pub supported_protocols: Vec<String>,
    #[serde(default)]
    pub preferred_protocol: Option<String>,
    pub status: String,
    #[serde(default)]
    pub exit_ip: Option<String>,
    #[serde(default)]
    pub exit_ipv6: Option<String>,
    pub ip_type: String,
    pub stability: String,
    pub anonymity: String,
    #[serde(default)]
    pub risk_score: Option<u8>,
    pub confidence: String,
    #[serde(default)]
    pub needs_review: bool,
    #[serde(default)]
    pub geo: PoolGeoFacts,
    #[serde(default)]
    pub latency_ms: Option<u32>,
    pub max_leases: u32,
    #[serde(default)]
    pub active_leases_count: u32,
    #[serde(default)]
    pub active_taints: Vec<PoolTaintRecord>,
    #[serde(default)]
    pub last_probed_at: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct PoolProxyListResponse {
    #[serde(default)]
    pub items: Vec<PoolProxyView>,
    #[serde(default)]
    pub total: Option<u64>,
    #[serde(default)]
    pub limit: u32,
    #[serde(default)]
    pub offset: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PoolLeaseRecord {
    pub id: String,
    pub proxy_id: String,
    pub consumer: String,
    pub provider: String,
    #[serde(default)]
    pub account_id: Option<String>,
    pub exclusivity: String,
    pub status: String,
    #[serde(default)]
    pub ttl_secs: Option<u64>,
    pub created_at: String,
    pub renewed_at: String,
    #[serde(default)]
    pub expires_at: Option<String>,
    #[serde(default)]
    pub released_at: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct PoolLeaseListResponse {
    #[serde(default)]
    pub items: Vec<PoolLeaseRecord>,
    #[serde(default)]
    pub total: Option<u64>,
}

#[derive(Clone, Deserialize)]
pub struct PoolAcquireResponse {
    pub lease: PoolLeaseRecord,
    pub proxy: PoolProxyView,
    pub mode: String,
    pub proxy_url: String,
    #[serde(default)]
    pub geo: PoolGeoFacts,
}

impl std::fmt::Debug for PoolAcquireResponse {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PoolAcquireResponse")
            .field("lease", &self.lease)
            .field("proxy_id", &self.proxy.id)
            .field("mode", &self.mode)
            .field("proxy_url", &"[REDACTED]")
            .finish()
    }
}

/// 落入 `account.extra.egress_geo` 的紧凑客观地理快照（严格无凭据）。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AccountEgressGeo {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub exit_ip: Option<String>,
    pub ip_type: String,
    pub stability: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub risk_score: Option<u8>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub country_code: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub region: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub city: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub iana_timezone: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub isp: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub asn: Option<u32>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub suggested_locales: Vec<String>,
}

impl AccountEgressGeo {
    pub fn from_proxy_and_geo(proxy: &PoolProxyView, geo: &PoolGeoFacts) -> Self {
        Self {
            exit_ip: proxy.exit_ip.clone(),
            ip_type: proxy.ip_type.clone(),
            stability: proxy.stability.clone(),
            risk_score: proxy.risk_score,
            country_code: geo.country_code.clone(),
            region: geo.region.clone(),
            city: geo.city.clone(),
            iana_timezone: geo.iana_timezone.clone(),
            isp: geo.isp.clone().or_else(|| geo.asn_org.clone()),
            asn: geo.asn,
            suggested_locales: geo.suggested_locales.clone(),
        }
    }
}

/// 成功签发并准备好写入 `account.extra` 的永久直连租约。
#[derive(Clone)]
pub struct AcquiredLease {
    pub proxy_url: String,
    pub lease_id: String,
    pub proxy_id: String,
    pub account_id: Option<String>,
    pub geo: AccountEgressGeo,
}

impl std::fmt::Debug for AcquiredLease {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AcquiredLease")
            .field("lease_id", &self.lease_id)
            .field("proxy_id", &self.proxy_id)
            .field("account_id", &self.account_id)
            .field("proxy_url", &"[REDACTED]")
            .field("geo", &self.geo)
            .finish()
    }
}

impl AcquiredLease {
    /// 将签发出的代理地址、租约元数据、地理快照与有效时区写入 `extra`。
    /// `overwrite_timezone == true` 时（建号/换代理）同步覆盖 `extra.timezone`；
    /// `overwrite_timezone == false` 时（存量补登记）仅在原 `extra.timezone` 为空时补填。
    pub fn apply_to_extra(
        &self,
        extra: &mut serde_json::Map<String, serde_json::Value>,
        for_google_plan: bool,
        overwrite_timezone: bool,
    ) {
        if for_google_plan {
            extra.insert("google_plan_proxy".into(), serde_json::json!(self.proxy_url));
            extra.insert(EXTRA_GP_EGRESS_LEASE_ID.into(), serde_json::json!(self.lease_id));
            extra.insert(EXTRA_GP_EGRESS_PROXY_ID.into(), serde_json::json!(self.proxy_id));
            if let Ok(geo_val) = serde_json::to_value(&self.geo) {
                extra.insert(EXTRA_GP_EGRESS_GEO.into(), geo_val);
            }
            return;
        }
        extra.insert("proxy".into(), serde_json::json!(self.proxy_url));
        extra.insert(EXTRA_EGRESS_LEASE_ID.into(), serde_json::json!(self.lease_id));
        extra.insert(EXTRA_EGRESS_PROXY_ID.into(), serde_json::json!(self.proxy_id));
        if let Ok(geo_val) = serde_json::to_value(&self.geo) {
            extra.insert(EXTRA_EGRESS_GEO.into(), geo_val);
        }
        if let Some(tz) = self
            .geo
            .iana_timezone
            .as_deref()
            .map(str::trim)
            .filter(|t| gw_core::envnorm::valid_timezone(t))
        {
            let has_tz = extra
                .get("timezone")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .is_some_and(|s| !s.is_empty());
            if overwrite_timezone || !has_tz {
                extra.insert("timezone".into(), serde_json::json!(tz));
            }
        }
    }
}

/// 从 `extra` JSON 串读指定租约 ID（空串/缺失 → None）。
pub(crate) fn extract_extra_str(extra_json: &str, key: &str) -> Option<String> {
    let extra: serde_json::Map<String, serde_json::Value> = serde_json::from_str(extra_json).ok()?;
    extra
        .get(key)
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(String::from)
}

fn normalize_host(raw: &str) -> String {
    let trimmed = raw.trim();
    trimmed
        .strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .unwrap_or(trimmed)
        .to_ascii_lowercase()
}

fn exclusivity_rank(raw: &str) -> Option<u8> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "shared" => Some(0),
        "exclusive_per_provider" => Some(1),
        "exclusive_global" => Some(2),
        _ => None,
    }
}

fn exclusivity_satisfies(actual: &str, required: &str) -> bool {
    match (exclusivity_rank(actual), exclusivity_rank(required)) {
        (Some(a), Some(r)) => a >= r,
        _ => false,
    }
}

/// 从代理 URL 提取归一化的 `(host_lower, port)`（用于存量代理匹配与签发地址核对）。
pub(crate) fn proxy_url_host_port(raw: &str) -> Option<(String, u16)> {
    let normalized = normalize_proxy_url(raw);
    let parsed = reqwest::Url::parse(&normalized).ok()?;
    let host = parsed.host_str()?.trim();
    if host.is_empty() {
        return None;
    }
    let clean_host = normalize_host(host);
    let port = parsed.port_or_known_default()?;
    Some((clean_host, port))
}

/// 强类型校验 `proxy_id` / `lease_id` 路径段：仅允许 1–128 字符的 URL-safe `[A-Za-z0-9._~-]`，
/// 严禁 `.` / `..` / `/` / `?` / `#` / `%` / 空白，彻底阻断路径拼接与目录穿越（P1-10）。
pub(crate) fn validate_egress_id<'a>(raw: &'a str, kind: &str) -> Result<&'a str, EgressPoolError> {
    let s = raw.trim();
    if s.is_empty() || s.len() > 128 {
        return Err(EgressPoolError::BadRequest(format!(
            "{kind} 长度须在 1–128 字符之间"
        )));
    }
    if s == "." || s == ".." {
        return Err(EgressPoolError::BadRequest(format!("{kind} 非法")));
    }
    if !s
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~'))
    {
        return Err(EgressPoolError::BadRequest(format!(
            "{kind} 包含非法字符（仅允许字母、数字及 - _ . ~）"
        )));
    }
    Ok(s)
}

/// provider 代理协议能力表（单源真相，P1-13）：
/// - `codex` / `claude-dario` / `quick` 数据面仅支持 HTTP(S) 代理；
/// - `agy` / `kiro` / `cursor` 同时支持 HTTP(S) 与 SOCKS5(h)。
pub(crate) fn required_proxy_protocol(provider: &str) -> Option<&'static str> {
    match provider.trim().to_ascii_lowercase().as_str() {
        "codex" | "claude-dario" | "quick" => Some("http"),
        _ => None,
    }
}

pub(crate) fn is_http_or_https_proxy(url: &str) -> bool {
    let lower = url.trim().to_ascii_lowercase();
    lower.starts_with("http://") || lower.starts_with("https://")
}

/// 剥离自由文本中所有类似 `scheme://userinfo@host` 的凭据段并限制长度，防止远端上游异常响应泄漏代理密码（P1-15）。
pub(crate) fn scrub_userinfo_in_text(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut rest = raw;
    while let Some(idx) = rest.find("://") {
        let split_at = idx + 3;
        out.push_str(&rest[..split_at]);
        rest = &rest[split_at..];
        let seg_end = rest
            .find(|c: char| c.is_whitespace() || matches!(c, '"' | '\'' | ',' | ')' | ']' | '}'))
            .unwrap_or(rest.len());
        let seg = &rest[..seg_end];
        let auth_end = seg.find(['/', '?', '#']).unwrap_or(seg.len());
        let auth_part = &seg[..auth_end];
        if let Some(at_pos) = auth_part.rfind('@') {
            out.push_str("[REDACTED]@");
            out.push_str(&seg[at_pos + 1..]);
        } else {
            out.push_str(seg);
        }
        rest = &rest[seg_end..];
    }
    out.push_str(rest);
    out
}

/// 在 CAIO 管理面边界重新生成脱敏代理摘要并脱敏自由文本，不直接信任上游 `redacted_url`（P1-15）。
pub(crate) fn sanitize_proxy_view(p: &mut PoolProxyView) {
    let scheme = p
        .preferred_protocol
        .as_deref()
        .or(p.declared_protocol.as_deref())
        .or_else(|| p.supported_protocols.first().map(String::as_str))
        .unwrap_or("http")
        .trim()
        .to_ascii_lowercase();
    let host_fmt = if p.host.contains(':') && !p.host.starts_with('[') {
        format!("[{}]", p.host)
    } else {
        p.host.clone()
    };
    p.redacted_url = if p.has_auth {
        format!("{scheme}://***@{host_fmt}:{}", p.port)
    } else {
        format!("{scheme}://{host_fmt}:{}", p.port)
    };
    if let Some(notes) = p.notes.as_mut() {
        *notes = scrub_userinfo_in_text(notes);
    }
    for taint in &mut p.active_taints {
        taint.reason = scrub_userinfo_in_text(&taint.reason);
    }
}

/// 解析 `egress` 选择器是否指向 `gw-egress`（`"pool:auto"` 或 `"pool:<proxy_id>"`）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum PoolSelection {
    Auto,
    Specific(String),
}

pub(crate) fn parse_pool_selection(raw: Option<&str>) -> Option<Result<PoolSelection, String>> {
    let s = raw?.trim();
    let rest = s.strip_prefix(POOL_EGRESS_PREFIX)?;
    let target = rest.trim();
    if target.is_empty() {
        return Some(Err("pool: 出口选择器缺少节点 ID".to_string()));
    }
    if target.eq_ignore_ascii_case("auto") {
        Some(Ok(PoolSelection::Auto))
    } else {
        match validate_egress_id(target, "proxy_id") {
            Ok(valid) => Some(Ok(PoolSelection::Specific(valid.to_string()))),
            Err(e) => Some(Err(e.message())),
        }
    }
}

// ---------------------------------------------------------------------------
// EgressPoolClient
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub enum EgressPoolError {
    NotConfigured,
    MissingToken,
    BadRequest(String),
    Conflict(String),
    Unauthorized(String),
    Unavailable(String),
}

impl EgressPoolError {
    pub fn status_code(&self) -> StatusCode {
        match self {
            Self::NotConfigured | Self::BadRequest(_) => StatusCode::BAD_REQUEST,
            Self::Conflict(_) => StatusCode::CONFLICT,
            Self::MissingToken => StatusCode::SERVICE_UNAVAILABLE,
            Self::Unauthorized(_) | Self::Unavailable(_) => StatusCode::BAD_GATEWAY,
        }
    }

    pub fn message(&self) -> String {
        match self {
            Self::NotConfigured => "未配置外部代理池 (egress_service)".to_string(),
            Self::MissingToken => {
                "外部代理池 (egress_service) 已配 URL 但缺少访问令牌，请配置 egress_service.token 或 CAIO_EGRESS_TOKEN".to_string()
            }
            Self::BadRequest(m) | Self::Conflict(m) | Self::Unauthorized(m) | Self::Unavailable(m) => {
                m.clone()
            }
        }
    }

    pub fn into_api_response(self) -> axum::response::Response {
        (
            self.status_code(),
            Json(serde_json::json!({
                "type": "error",
                "error": { "message": self.message() }
            })),
        )
            .into_response()
    }
}

#[derive(Clone)]
pub struct EgressPoolClient {
    base_url: Option<reqwest::Url>,
    config_error: Option<String>,
    token: Option<String>,
    consumer: Option<String>,
    config: EgressServiceConfig,
    http: reqwest::Client,
}

impl std::fmt::Debug for EgressPoolClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("EgressPoolClient")
            .field("configured_ok", &self.config_error.is_none())
            .field("token_set", &self.token.is_some())
            .field("consumer", &self.consumer)
            .field("config", &self.config)
            .finish()
    }
}

impl EgressPoolClient {
    /// 从 `SystemConfig.egress_service` 构造客户端；`url` 为空时返回 `None`（未启用）。
    /// 若已配置 `url` 但校验失败（如拼错 exclusivity 或非法 URL），保留客户端并置 `config_error`，
    /// 使 `/status` 与签发接口 fail-closed 报错，绝不静默降级为未配置或 `shared`（P2-03）。
    pub fn from_config(cfg: &EgressServiceConfig) -> Option<Self> {
        let raw_url = cfg.effective_url()?;
        let token = cfg.effective_token();
        let consumer = cfg.effective_consumer();
        let http = reqwest::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(Duration::from_secs(5))
            .timeout(Duration::from_secs(10))
            .build()
            .expect("egress_pool reqwest client 构造失败");

        match cfg.validate().and_then(|()| {
            reqwest::Url::parse(&raw_url).map_err(|e| format!("egress_service.url 解析失败: {e}"))
        }) {
            Ok(parsed_url) => Some(Self {
                base_url: Some(parsed_url),
                config_error: None,
                token,
                consumer,
                config: cfg.clone(),
                http,
            }),
            Err(err_msg) => {
                let safe = scrub_userinfo_in_text(&err_msg);
                tracing::error!(error = %safe, "egress_service 配置校验失败（已 fail-closed 拒绝降级）");
                Some(Self {
                    base_url: None,
                    config_error: Some(safe),
                    token,
                    consumer,
                    config: cfg.clone(),
                    http,
                })
            }
        }
    }

    pub fn consumer(&self) -> Option<&str> {
        self.consumer.as_deref()
    }

    fn require_ready(&self) -> Result<&reqwest::Url, EgressPoolError> {
        if let Some(err) = &self.config_error {
            return Err(EgressPoolError::Unavailable(format!(
                "egress_service 配置无效: {err}"
            )));
        }
        self.base_url.as_ref().ok_or(EgressPoolError::NotConfigured)
    }

    /// 通过 `reqwest::Url::path_segments_mut` 安全拼接单段路径，杜绝字符串插值注入（P1-10）。
    fn endpoint_url(&self, segments: &[&str]) -> Result<reqwest::Url, EgressPoolError> {
        let mut url = self.require_ready()?.clone();
        {
            let mut segs = url.path_segments_mut().map_err(|_| {
                EgressPoolError::BadRequest("egress_service.url 不支持路径拼接".to_string())
            })?;
            segs.pop_if_empty();
            for s in segments {
                segs.push(s);
            }
        }
        Ok(url)
    }

    pub fn default_exclusivity(&self) -> &'static str {
        EgressServiceConfig::normalize_exclusivity(&self.config.default_exclusivity)
    }

    pub fn exclusivity_for(&self, provider: &str) -> Result<&'static str, EgressPoolError> {
        if let Some(err) = &self.config_error {
            return Err(EgressPoolError::Unavailable(format!(
                "egress_service 配置无效: {err}"
            )));
        }
        let target = provider.trim().to_ascii_lowercase();
        if !target.is_empty() {
            for (k, v) in &self.config.provider_exclusivity {
                if k.trim().eq_ignore_ascii_case(&target) {
                    return EgressServiceConfig::validate_exclusivity(v)
                        .map_err(EgressPoolError::BadRequest);
                }
            }
        }
        EgressServiceConfig::validate_exclusivity(&self.config.default_exclusivity)
            .map_err(EgressPoolError::BadRequest)
    }

    fn require_token(&self) -> Result<&str, EgressPoolError> {
        let _ = self.require_ready()?;
        self.token.as_deref().ok_or(EgressPoolError::MissingToken)
    }

    fn scrub_err(&self, raw: &str) -> String {
        let secrets: Vec<&str> = self.token.as_deref().into_iter().collect();
        let cleaned = scrub_userinfo_in_text(&scrub_error_message(raw, &[], &secrets));
        if cleaned.chars().count() > 240 {
            let truncated: String = cleaned.chars().take(240).collect();
            format!("{truncated}…")
        } else {
            cleaned
        }
    }

    async fn parse_error_response(&self, resp: reqwest::Response) -> EgressPoolError {
        let status = resp.status();
        let raw_text = resp.text().await.unwrap_or_default();
        let parsed_msg = serde_json::from_str::<serde_json::Value>(&raw_text)
            .ok()
            .and_then(|v| {
                v.pointer("/error/message")
                    .and_then(|m| m.as_str())
                    .map(str::to_string)
            })
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| format!("gw-egress 返回 HTTP {}", status.as_u16()));
        let safe_msg = self.scrub_err(&parsed_msg);

        match status {
            StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN => EgressPoolError::Unauthorized(
                format!("外部代理池鉴权或权限不足 ({}): {safe_msg}", status.as_u16()),
            ),
            StatusCode::CONFLICT => EgressPoolError::Conflict(safe_msg),
            StatusCode::BAD_REQUEST | StatusCode::NOT_FOUND => EgressPoolError::BadRequest(safe_msg),
            _ => EgressPoolError::Unavailable(format!(
                "外部代理池不可用 (HTTP {}): {safe_msg}",
                status.as_u16()
            )),
        }
    }

    pub async fn health(&self) -> Result<PoolHealth, EgressPoolError> {
        let url = self.endpoint_url(&["health"])?;
        let resp = self
            .http
            .get(url)
            .send()
            .await
            .map_err(|e| EgressPoolError::Unavailable(format!("连接 gw-egress 失败: {}", self.scrub_err(&e.to_string()))))?;
        if !resp.status().is_success() {
            return Err(self.parse_error_response(resp).await);
        }
        resp.json::<PoolHealth>()
            .await
            .map_err(|e| EgressPoolError::Unavailable(format!("解析 gw-egress /health 响应失败: {e}")))
    }

    pub async fn stats(&self) -> Result<PoolStats, EgressPoolError> {
        let token = self.require_token()?;
        let url = self.endpoint_url(&["api", "v1", "stats"])?;
        let resp = self
            .http
            .get(url)
            .bearer_auth(token)
            .send()
            .await
            .map_err(|e| EgressPoolError::Unavailable(format!("请求 gw-egress /stats 失败: {}", self.scrub_err(&e.to_string()))))?;
        if !resp.status().is_success() {
            return Err(self.parse_error_response(resp).await);
        }
        resp.json::<PoolStats>()
            .await
            .map_err(|e| EgressPoolError::Unavailable(format!("解析 gw-egress /stats 响应失败: {e}")))
    }

    pub async fn list_proxies(
        &self,
        q: &PoolProxyListQuery,
    ) -> Result<PoolProxyListResponse, EgressPoolError> {
        let token = self.require_token()?;
        let url = self.endpoint_url(&["api", "v1", "proxies"])?;
        let mut req = self.http.get(url).bearer_auth(token);

        let mut pairs: Vec<(&str, String)> = Vec::new();
        if let Some(v) = q.status.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            pairs.push(("status", v.to_string()));
        }
        if let Some(v) = q.country.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            pairs.push(("country", v.to_string()));
        }
        if let Some(v) = q.ip_type.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            pairs.push(("ip_type", v.to_string()));
        }
        if let Some(v) = q.protocol.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            pairs.push(("protocol", v.to_string()));
        }
        if let Some(v) = q
            .available_for_provider
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            pairs.push(("available_for_provider", v.to_string()));
        }
        if let Some(v) = q.search.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            pairs.push(("search", v.to_string()));
        }
        pairs.push(("limit", q.limit.unwrap_or(500).clamp(1, 500).to_string()));
        if let Some(off) = q.offset {
            pairs.push(("offset", off.to_string()));
        }
        req = req.query(&pairs);

        let resp = req.send().await.map_err(|e| {
            EgressPoolError::Unavailable(format!(
                "请求 gw-egress 代理列表失败: {}",
                self.scrub_err(&e.to_string())
            ))
        })?;
        if !resp.status().is_success() {
            return Err(self.parse_error_response(resp).await);
        }
        let mut parsed = resp.json::<PoolProxyListResponse>().await.map_err(|e| {
            EgressPoolError::Unavailable(format!("解析 gw-egress 代理列表失败: {e}"))
        })?;
        if parsed.total.is_none() {
            return Err(EgressPoolError::Unavailable(
                "gw-egress 代理列表响应缺少必填 total 字段，已拒绝使用残缺快照".to_string(),
            ));
        }
        for item in &mut parsed.items {
            sanitize_proxy_view(item);
        }
        Ok(parsed)
    }

    /// 完整分页拉取全部代理节点并校验快照完整性、总数漂移与分页推进（P1-07 / M4）。
    pub async fn list_all_proxies(
        &self,
        base_query: &PoolProxyListQuery,
    ) -> Result<Vec<PoolProxyView>, EgressPoolError> {
        const PAGE_SIZE: u32 = 500;
        const MAX_PAGES: usize = 100;
        let mut all = Vec::new();
        let mut seen_ids: HashSet<String> = HashSet::new();
        let mut offset: u32 = 0;
        let mut expected_total: Option<u64> = None;

        for _ in 0..MAX_PAGES {
            let page_q = PoolProxyListQuery {
                status: base_query.status.clone(),
                country: base_query.country.clone(),
                ip_type: base_query.ip_type.clone(),
                protocol: base_query.protocol.clone(),
                available_for_provider: base_query.available_for_provider.clone(),
                search: base_query.search.clone(),
                limit: Some(PAGE_SIZE),
                offset: Some(offset),
            };
            let page = self.list_proxies(&page_q).await?;
            let page_total = page.total.ok_or_else(|| {
                EgressPoolError::Unavailable(
                    "gw-egress 代理分页响应缺少必填 total 字段，已拒绝使用残缺快照".to_string(),
                )
            })?;
            let total = match expected_total {
                Some(prev) if prev != page_total => {
                    return Err(EgressPoolError::Unavailable(format!(
                        "gw-egress 代理分页期间总数发生漂移（{prev} -> {page_total}），请重试"
                    )));
                }
                Some(prev) => prev,
                None => {
                    expected_total = Some(page_total);
                    page_total
                }
            };
            if page.items.is_empty() {
                if (all.len() as u64) != total {
                    return Err(EgressPoolError::Unavailable(format!(
                        "gw-egress 代理分页快照不完整（已读 {} / 声明总计 {}）",
                        all.len(),
                        total
                    )));
                }
                return Ok(all);
            }
            let page_len = page.items.len();
            let mut added = 0usize;
            for item in page.items {
                if seen_ids.insert(item.id.clone()) {
                    all.push(item);
                    added += 1;
                }
            }
            if added == 0 {
                return Err(EgressPoolError::Unavailable(
                    "gw-egress 代理分页未推进（返回重复节点），已拒绝使用残缺快照".to_string(),
                ));
            }
            offset = offset.saturating_add(page_len as u32);
            if (all.len() as u64) > total {
                return Err(EgressPoolError::Unavailable(format!(
                    "gw-egress 代理分页返回条数 ({}) 超过声明总计 ({total})，请重试",
                    all.len()
                )));
            }
            if (all.len() as u64) == total {
                return Ok(all);
            }
        }
        Err(EgressPoolError::Unavailable(
            "gw-egress 代理列表超过最大分页上限（50000 条），已中止操作".to_string(),
        ))
    }

    pub async fn list_active_leases_page(
        &self,
        limit: u32,
        offset: u32,
    ) -> Result<PoolLeaseListResponse, EgressPoolError> {
        let token = self.require_token()?;
        let url = self.endpoint_url(&["api", "v1", "leases"])?;
        let resp = self
            .http
            .get(url)
            .bearer_auth(token)
            .query(&[
                ("active_only", "true".to_string()),
                ("limit", limit.clamp(1, 500).to_string()),
                ("offset", offset.to_string()),
            ])
            .send()
            .await
            .map_err(|e| {
                EgressPoolError::Unavailable(format!(
                    "请求 gw-egress 租约列表失败: {}",
                    self.scrub_err(&e.to_string())
                ))
            })?;
        if !resp.status().is_success() {
            return Err(self.parse_error_response(resp).await);
        }
        let parsed = resp
            .json::<PoolLeaseListResponse>()
            .await
            .map_err(|e| EgressPoolError::Unavailable(format!("解析 gw-egress 租约列表失败: {e}")))?;
        if parsed.total.is_none() {
            return Err(EgressPoolError::Unavailable(
                "gw-egress 租约列表响应缺少必填 total 字段，已拒绝使用残缺快照".to_string(),
            ));
        }
        Ok(parsed)
    }

    /// 完整分页拉取全部活跃租约并校验完整性与总数漂移（P1-07 / M4）。
    pub async fn list_all_active_leases(&self) -> Result<Vec<PoolLeaseRecord>, EgressPoolError> {
        const PAGE_SIZE: u32 = 500;
        const MAX_PAGES: usize = 100;
        let mut all = Vec::new();
        let mut seen_ids: HashSet<String> = HashSet::new();
        let mut offset: u32 = 0;
        let mut expected_total: Option<u64> = None;

        for _ in 0..MAX_PAGES {
            let page = self.list_active_leases_page(PAGE_SIZE, offset).await?;
            let page_total = page.total.ok_or_else(|| {
                EgressPoolError::Unavailable(
                    "gw-egress 租约分页响应缺少必填 total 字段，已拒绝使用残缺快照".to_string(),
                )
            })?;
            let total = match expected_total {
                Some(prev) if prev != page_total => {
                    return Err(EgressPoolError::Unavailable(format!(
                        "gw-egress 租约分页期间总数发生漂移（{prev} -> {page_total}），请重试"
                    )));
                }
                Some(prev) => prev,
                None => {
                    expected_total = Some(page_total);
                    page_total
                }
            };
            if page.items.is_empty() {
                if (all.len() as u64) != total {
                    return Err(EgressPoolError::Unavailable(format!(
                        "gw-egress 活跃租约分页不完整（已读 {} / 声明总计 {}）",
                        all.len(),
                        total
                    )));
                }
                return Ok(all);
            }
            let page_len = page.items.len();
            let mut added = 0usize;
            for item in page.items {
                if seen_ids.insert(item.id.clone()) {
                    all.push(item);
                    added += 1;
                }
            }
            if added == 0 {
                return Err(EgressPoolError::Unavailable(
                    "gw-egress 租约分页未推进（返回重复租约），已拒绝使用残缺快照".to_string(),
                ));
            }
            offset = offset.saturating_add(page_len as u32);
            if (all.len() as u64) > total {
                return Err(EgressPoolError::Unavailable(format!(
                    "gw-egress 活跃租约分页返回条数 ({}) 超过声明总计 ({total})，请重试",
                    all.len()
                )));
            }
            if (all.len() as u64) == total {
                return Ok(all);
            }
        }
        Err(EgressPoolError::Unavailable(
            "gw-egress 活跃租约超过最大分页上限（50000 条），已中止操作".to_string(),
        ))
    }

    /// 申请永久直连租约（`mode: "direct"` + `permanent: true`），并在返回前严格校验响应不变量；
    /// 任一校验或解析失败时立即释放远端已签发租约（并在释放失败时写入 `store` 持久化补偿队列，P1-09 / P1-13）。
    pub async fn acquire_permanent_direct(
        &self,
        provider: &str,
        account_id: Option<&str>,
        preferred_proxy_id: Option<&str>,
        protocol: Option<&str>,
        store_for_outbox: Option<&gw_store::SqliteStore>,
    ) -> Result<AcquiredLease, EgressPoolError> {
        let token = self.require_token()?;
        let normalized_provider = provider.trim().to_ascii_lowercase();
        let exclusivity = self.exclusivity_for(&normalized_provider)?;
        let effective_protocol = protocol
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .or_else(|| required_proxy_protocol(&normalized_provider));

        let requested_account_id = account_id.map(str::trim).filter(|s| !s.is_empty());
        let mut payload = serde_json::json!({
            "provider": normalized_provider,
            "exclusivity": exclusivity,
            "permanent": true,
            "mode": "direct",
        });
        if let Some(aid) = requested_account_id {
            payload["account_id"] = serde_json::json!(aid);
        }
        let validated_preferred = if let Some(pid) =
            preferred_proxy_id.map(str::trim).filter(|s| !s.is_empty())
        {
            let valid_pid = validate_egress_id(pid, "proxy_id")?;
            payload["preferred_proxy_id"] = serde_json::json!(valid_pid);
            payload["strict_preferred"] = serde_json::json!(true);
            // 手动点选特定节点时，除 claude-dario 等要求静态 IP 渠道外允许操作员明确选择轮换节点。
            if !normalized_provider.eq_ignore_ascii_case("claude-dario") {
                payload["allow_rotating"] = serde_json::json!(true);
            }
            Some(valid_pid)
        } else {
            None
        };
        if let Some(proto) = effective_protocol {
            payload["protocol"] = serde_json::json!(proto);
        }

        let url = self.endpoint_url(&["api", "v1", "leases", "acquire"])?;
        let resp = self
            .http
            .post(url)
            .bearer_auth(token)
            .json(&payload)
            .send()
            .await
            .map_err(|e| {
                EgressPoolError::Unavailable(format!(
                    "向 gw-egress 申请代理租约失败: {}",
                    self.scrub_err(&e.to_string())
                ))
            })?;
        if !resp.status().is_success() {
            return Err(self.parse_error_response(resp).await);
        }
        let raw_text = resp.text().await.map_err(|e| {
            EgressPoolError::Unavailable(format!(
                "读取 gw-egress 签发响应失败: {}",
                self.scrub_err(&e.to_string())
            ))
        })?;
        let raw_val: serde_json::Value = serde_json::from_str(&raw_text).map_err(|e| {
            EgressPoolError::Unavailable(format!(
                "解析 gw-egress 签发响应 JSON 失败: {}",
                self.scrub_err(&e.to_string())
            ))
        })?;
        let fallback_lease_id = raw_val
            .pointer("/lease/id")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);

        let body: PoolAcquireResponse = match serde_json::from_value(raw_val) {
            Ok(b) => b,
            Err(e) => {
                if let Some(ref lid) = fallback_lease_id {
                    self.release_with_outbox(lid, "acquire_deserialize_rollback", store_for_outbox)
                        .await;
                }
                return Err(EgressPoolError::Unavailable(format!(
                    "解析 gw-egress 签发响应结构失败: {}",
                    self.scrub_err(&e.to_string())
                )));
            }
        };

        let validation: Result<String, (String, bool)> = (|| {
            validate_egress_id(&body.lease.id, "lease_id").map_err(|e| (e.message(), false))?;
            if let Some(expected_consumer) = self.consumer() {
                let actual_consumer = body.lease.consumer.trim();
                if !actual_consumer.is_empty()
                    && !actual_consumer.eq_ignore_ascii_case(expected_consumer)
                {
                    return Err((
                        format!(
                            "gw-egress 返回的租约 consumer ({actual_consumer}) 与当前实例 ({expected_consumer}) 不一致"
                        ),
                        false,
                    ));
                }
            }
            if let Some(expected_aid) = requested_account_id {
                match body
                    .lease
                    .account_id
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    Some(actual_aid) if actual_aid == expected_aid => {}
                    other => {
                        return Err((
                            format!(
                                "gw-egress 返回的租约归属账号 ({other:?}) 与请求账号 ({expected_aid}) 不一致"
                            ),
                            false,
                        ));
                    }
                }
            }
            if !body.mode.eq_ignore_ascii_case("direct") {
                return Err((
                    format!(
                        "gw-egress 返回了非直连模式 mode={:?}（已拒绝数据面耦合）",
                        body.mode
                    ),
                    true,
                ));
            }
            validate_egress_id(&body.proxy.id, "proxy_id").map_err(|e| (e.message(), true))?;
            if !body.lease.status.eq_ignore_ascii_case("active") {
                return Err((
                    format!("gw-egress 返回了非活跃租约 status={:?}", body.lease.status),
                    true,
                ));
            }
            if body.lease.expires_at.is_some() {
                return Err((
                    "gw-egress 未按要求签发永久租约（expires_at 非空）".to_string(),
                    true,
                ));
            }
            if body.lease.proxy_id != body.proxy.id {
                return Err((
                    "gw-egress 响应中 lease.proxy_id 与 proxy.id 不一致".to_string(),
                    true,
                ));
            }
            if let Some(expected_pid) = validated_preferred {
                if body.proxy.id != expected_pid {
                    return Err((
                        format!(
                            "gw-egress 未按 strict_preferred 返回指定节点 {expected_pid}（实际返回 {}）",
                            body.proxy.id
                        ),
                        true,
                    ));
                }
            }
            if !body.lease.provider.eq_ignore_ascii_case(&normalized_provider) {
                return Err((
                    format!(
                        "gw-egress 返回的租约渠道 ({}) 与请求渠道 ({}) 不一致",
                        body.lease.provider, normalized_provider
                    ),
                    true,
                ));
            }
            if !exclusivity_satisfies(&body.lease.exclusivity, exclusivity) {
                return Err((
                    format!(
                        "gw-egress 返回的租约独占策略 ({}) 低于请求策略 ({exclusivity})",
                        body.lease.exclusivity
                    ),
                    true,
                ));
            }
            // M6: 先将 socks5:// 规范化为 socks5h://，确保代理端 DNS 解析再校验与落库。
            let normalized_url = normalize_proxy_url(&body.proxy_url);
            let valid_url = validate_proxy_url(&normalized_url)
                .map_err(|msg| (msg.to_string(), true))?;
            if effective_protocol == Some("http") && !is_http_or_https_proxy(&valid_url) {
                return Err((
                    format!(
                        "渠道 {normalized_provider} 仅支持 HTTP(S) 代理，但 gw-egress 返回了不兼容协议"
                    ),
                    true,
                ));
            }
            // H3: 核对 proxy_url 的归一化 host:port 与 proxy.host:proxy.port 一致。
            let expected_host = normalize_host(&body.proxy.host);
            if !expected_host.is_empty() && body.proxy.port > 0 {
                match proxy_url_host_port(&valid_url) {
                    Some((url_host, url_port))
                        if url_host == expected_host && url_port == body.proxy.port => {}
                    Some((url_host, url_port)) => {
                        return Err((
                            format!(
                                "gw-egress 返回的代理地址 ({url_host}:{url_port}) 与节点声明 ({expected_host}:{}) 不一致",
                                body.proxy.port
                            ),
                            true,
                        ));
                    }
                    None => {
                        return Err((
                            "gw-egress 返回的代理地址无法解析出有效 host:port".to_string(),
                            true,
                        ));
                    }
                }
            }
            Ok(valid_url)
        })();

        let valid_url = match validation {
            Ok(u) => u,
            Err((reason, should_release)) => {
                if should_release {
                    self.release_with_outbox(
                        &body.lease.id,
                        "acquire_response_invalid_rollback",
                        store_for_outbox,
                    )
                    .await;
                }
                return Err(EgressPoolError::Unavailable(reason));
            }
        };

        let geo = AccountEgressGeo::from_proxy_and_geo(&body.proxy, &body.geo);
        let bound_account_id = body
            .lease
            .account_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        Ok(AcquiredLease {
            proxy_url: valid_url,
            lease_id: body.lease.id,
            proxy_id: body.proxy.id,
            account_id: bound_account_id,
            geo,
        })
    }

    async fn release_with_outbox(
        &self,
        lease_id: &str,
        context: &str,
        store: Option<&gw_store::SqliteStore>,
    ) {
        let lid = lease_id.trim();
        if lid.is_empty() {
            return;
        }
        match self.release_lease(lid).await {
            Ok(()) => {
                if let Some(s) = store {
                    if let Err(db_err) = s.remove_egress_pending_release(lid) {
                        tracing::error!(
                            lease_id = %lid,
                            context,
                            error = %db_err,
                            "gw-egress 租约已远端释放，但从持久化补偿队列移除失败"
                        );
                    }
                }
            }
            Err(err) => {
                let msg = err.message();
                if let Some(s) = store {
                    match s.enqueue_egress_pending_release_failed(lid, context, &msg) {
                        Ok(()) => {
                            tracing::warn!(
                                lease_id = %lid,
                                context,
                                error = %msg,
                                "释放 gw-egress 租约失败，已写入持久化补偿队列等待后台重试"
                            );
                        }
                        Err(db_err) => {
                            tracing::error!(
                                lease_id = %lid,
                                context,
                                release_error = %msg,
                                db_error = %db_err,
                                "释放 gw-egress 租约失败，且写入持久化补偿队列也失败（租约可能泄漏）"
                            );
                        }
                    }
                } else {
                    tracing::warn!(
                        lease_id = %lid,
                        context,
                        error = %msg,
                        "释放 gw-egress 租约失败（未提供持久化补偿队列）"
                    );
                }
            }
        }
    }

    /// 释放租约（404 视为已释放的幂等成功）。
    pub async fn release_lease(&self, lease_id: &str) -> Result<(), EgressPoolError> {
        let lid = lease_id.trim();
        if lid.is_empty() {
            return Ok(());
        }
        let valid_lid = validate_egress_id(lid, "lease_id")?;
        let token = self.require_token()?;
        let url = self.endpoint_url(&["api", "v1", "leases", valid_lid])?;
        let resp = self
            .http
            .delete(url)
            .bearer_auth(token)
            .send()
            .await
            .map_err(|e| {
                EgressPoolError::Unavailable(format!(
                    "释放 gw-egress 租约失败: {}",
                    self.scrub_err(&e.to_string())
                ))
            })?;
        if resp.status().is_success() || resp.status() == StatusCode::NOT_FOUND {
            return Ok(());
        }
        Err(self.parse_error_response(resp).await)
    }

    /// best-effort 释放租约（兼容无 store 场景），失败仅告警不泄漏凭据。
    #[allow(dead_code)]
    pub async fn release_lease_best_effort(&self, lease_id: &str, context: &str) {
        self.release_with_outbox(lease_id, context, None).await;
    }

    /// 上报按 provider 隔离（或全局）的代理污点。
    pub async fn create_taint(
        &self,
        proxy_id: &str,
        req: &CreatePoolTaintBody,
    ) -> Result<PoolTaintRecord, EgressPoolError> {
        let token = self.require_token()?;
        let pid = validate_egress_id(proxy_id, "proxy_id")?;
        let reason = req.reason.trim();
        if reason.is_empty() {
            return Err(EgressPoolError::BadRequest("污点原因 reason 不能为空".to_string()));
        }
        let mut payload = serde_json::json!({
            "reason": reason,
        });
        if let Some(p) = req.provider.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            payload["provider"] = serde_json::json!(p.to_ascii_lowercase());
        }
        if let Some(sev) = req.severity.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            payload["severity"] = serde_json::json!(sev);
        }
        if let Some(ttl) = req.ttl_secs {
            payload["ttl_secs"] = serde_json::json!(ttl);
        }

        let url = self.endpoint_url(&["api", "v1", "proxies", pid, "taints"])?;
        let resp = self
            .http
            .post(url)
            .bearer_auth(token)
            .json(&payload)
            .send()
            .await
            .map_err(|e| {
                EgressPoolError::Unavailable(format!(
                    "向 gw-egress 上报污点失败: {}",
                    self.scrub_err(&e.to_string())
                ))
            })?;
        if !resp.status().is_success() {
            return Err(self.parse_error_response(resp).await);
        }
        resp.json::<PoolTaintRecord>()
            .await
            .map_err(|e| EgressPoolError::Unavailable(format!("解析 gw-egress 污点响应失败: {e}")))
    }
}

/// 持久化补偿释放入口：立即尝试远端释放；成功则清理 outbox，失败则入队等待后台 30s 定时重试（P1-05）。
pub(crate) async fn release_lease_durable(st: &AdminState, lease_id: &str, context: &str) {
    let lid = lease_id.trim();
    if lid.is_empty() {
        return;
    }
    if let Some(client) = &st.egress_pool {
        client.release_with_outbox(lid, context, Some(&st.store)).await;
    } else if let Err(db_err) = st
        .store
        .enqueue_egress_pending_release_failed(lid, context, "egress_pool_unconfigured")
    {
        tracing::error!(
            lease_id = %lid,
            context,
            error = %db_err,
            "外部代理池未配置且写入持久化补偿队列失败"
        );
    }
}

/// 单轮后台维护：清扫过期 OAuth/Cursor 待完成会话暂持的租约 + 重试持久化待释放队列（P1-05 / P1-06）。
pub(crate) async fn run_maintenance_tick(st: &AdminState) {
    let mut expired_leases = super::accounts::sweep_all_expired_pending_leases();
    expired_leases.extend(super::kilo::sweep_expired_pending_leases(st));
    for lid in expired_leases {
        release_lease_durable(st, &lid, "pending_session_expired_sweep").await;
    }
    let Some(client) = &st.egress_pool else {
        return;
    };
    let pending = match st.store.list_egress_pending_releases(64) {
        Ok(rows) => rows,
        Err(e) => {
            tracing::warn!(error = %e, "读取 egress_pending_releases 失败");
            return;
        }
    };
    for item in pending {
        match client.release_lease(&item.lease_id).await {
            Ok(()) => {
                if let Err(db_err) = st.store.remove_egress_pending_release(&item.lease_id) {
                    tracing::error!(
                        lease_id = %item.lease_id,
                        context = %item.context,
                        error = %db_err,
                        "后台补偿释放成功，但从持久化补偿队列移除失败"
                    );
                }
                tracing::info!(
                    lease_id = %item.lease_id,
                    context = %item.context,
                    attempts = item.attempts + 1,
                    "后台补偿释放 gw-egress 租约成功"
                );
            }
            Err(err) => {
                let msg = err.message();
                if let Err(db_err) = st
                    .store
                    .record_egress_pending_release_failure(&item.lease_id, &msg)
                {
                    tracing::error!(
                        lease_id = %item.lease_id,
                        context = %item.context,
                        error = %db_err,
                        "记录后台补偿释放失败状态到数据库失败"
                    );
                }
                tracing::debug!(
                    lease_id = %item.lease_id,
                    context = %item.context,
                    attempts = item.attempts + 1,
                    error = %msg,
                    "后台补偿释放 gw-egress 租约暂未成功，稍后重试"
                );
            }
        }
    }
}

/// 启动后台 30 秒周期租约清扫与补偿释放协程（在 router 装配 AdminState 时启动一次）。
pub(crate) fn spawn_background_maintenance(st: AdminState) {
    tokio::spawn(async move {
        let mut ticker = tokio::time::interval(Duration::from_secs(30));
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        // 首次启动先稍等 5s 再开始首轮补偿，避免与同机服务冷启动抢端口。
        tokio::time::sleep(Duration::from_secs(5)).await;
        loop {
            run_maintenance_tick(&st).await;
            ticker.tick().await;
        }
    });
}

// ---------------------------------------------------------------------------
// Admin API 路由与处理函数（/admin/api/egress-pool/*）
// ---------------------------------------------------------------------------

pub fn router() -> Router<AdminState> {
    Router::new()
        .route("/egress-pool/status", get(get_status))
        .route("/egress-pool/proxies", get(list_proxies))
        .route("/egress-pool/sync-existing", post(sync_existing))
        .route("/egress-pool/proxies/{proxy_id}/taint", post(report_taint))
}

#[derive(Debug, Default, Deserialize)]
pub struct PoolProxyListQuery {
    pub status: Option<String>,
    pub country: Option<String>,
    pub ip_type: Option<String>,
    pub protocol: Option<String>,
    pub available_for_provider: Option<String>,
    pub search: Option<String>,
    pub limit: Option<u32>,
    pub offset: Option<u32>,
}

#[derive(Debug, Deserialize)]
pub struct CreatePoolTaintBody {
    /// 目标业务（如 `agy` / `codex` / `claude-dario`）；缺省/null = 全局污点。
    #[serde(default)]
    pub provider: Option<String>,
    /// `"hard"`（默认）或 `"soft"`。
    #[serde(default)]
    pub severity: Option<String>,
    pub reason: String,
    #[serde(default)]
    pub ttl_secs: Option<u64>,
}

#[derive(Debug, Clone, Serialize)]
struct BoundAccountSummary {
    account_id: String,
    provider: String,
    disabled: bool,
    lane: &'static str,
}

#[derive(Debug, Clone, Serialize)]
struct EnrichedPoolProxy {
    #[serde(flatten)]
    proxy: PoolProxyView,
    bound_accounts: Vec<BoundAccountSummary>,
    active_lease_providers: BTreeMap<String, u32>,
}

async fn get_status(State(st): State<AdminState>) -> axum::response::Response {
    let Some(client) = &st.egress_pool else {
        return Json(serde_json::json!({
            "configured": false,
            "online": false,
        }))
        .into_response();
    };
    let (health_res, stats_res) = tokio::join!(client.health(), client.stats());
    match (health_res, stats_res) {
        (Ok(health), Ok(stats)) => Json(serde_json::json!({
            "configured": true,
            "online": true,
            "default_exclusivity": client.default_exclusivity(),
            "health": health,
            "stats": stats,
        }))
        .into_response(),
        (Err(e), _) | (_, Err(e)) => Json(serde_json::json!({
            "configured": true,
            "online": false,
            "default_exclusivity": client.default_exclusivity(),
            "error": e.message(),
        }))
        .into_response(),
    }
}

async fn list_proxies(
    State(st): State<AdminState>,
    Query(query): Query<PoolProxyListQuery>,
) -> axum::response::Response {
    let Some(client) = &st.egress_pool else {
        return EgressPoolError::NotConfigured.into_api_response();
    };
    let explicit_page = query.offset.is_some() || query.limit.is_some_and(|l| l < 500);
    let (proxies_items_res, total_val, limit_val, offset_val, leases_res) = if explicit_page {
        let (p_res, l_res) = tokio::join!(
            client.list_proxies(&query),
            client.list_all_active_leases(),
        );
        match p_res {
            Ok(v) => (Ok(v.items), v.total.unwrap_or(0), v.limit, v.offset, l_res),
            Err(e) => (Err(e), 0, 0, 0, l_res),
        }
    } else {
        let (p_res, l_res) = tokio::join!(
            client.list_all_proxies(&query),
            client.list_all_active_leases(),
        );
        match p_res {
            Ok(items) => {
                let len = items.len() as u64;
                (Ok(items), len, len as u32, 0, l_res)
            }
            Err(e) => (Err(e), 0, 0, 0, l_res),
        }
    };
    let proxy_items = match proxies_items_res {
        Ok(v) => v,
        Err(e) => return e.into_api_response(),
    };
    // M5: 租约列表或本地账号表读取失败直接返回错误，绝不用空集合冒充“无占用”。
    let leases = match leases_res {
        Ok(v) => v,
        Err(e) => return e.into_api_response(),
    };

    let mut leases_by_proxy: HashMap<String, BTreeMap<String, u32>> = HashMap::new();
    for l in leases {
        *leases_by_proxy
            .entry(l.proxy_id)
            .or_default()
            .entry(l.provider)
            .or_insert(0) += 1;
    }

    // 结合 CAIO 本地账号表展示每个节点上已绑定的本地账号（方便操作员手动选节点时一眼避让）。
    let accounts = match st.store.list_accounts() {
        Ok(rows) => rows,
        Err(e) => return internal_error(e),
    };
    let mut host_port_counts: HashMap<(String, u16), usize> = HashMap::new();
    for p in &proxy_items {
        *host_port_counts
            .entry((p.host.to_ascii_lowercase(), p.port))
            .or_insert(0) += 1;
    }
    let mut bound_by_proxy_id: HashMap<String, Vec<BoundAccountSummary>> = HashMap::new();
    let mut bound_by_host_port: HashMap<(String, u16), Vec<BoundAccountSummary>> = HashMap::new();

    for row in &accounts {
        if let Some(pid) = extract_extra_str(&row.extra, EXTRA_EGRESS_PROXY_ID) {
            bound_by_proxy_id
                .entry(pid)
                .or_default()
                .push(BoundAccountSummary {
                    account_id: row.account_id.clone(),
                    provider: row.provider.clone(),
                    disabled: row.disabled,
                    lane: "primary",
                });
        } else if let Some(hp) = account_proxy(&row.extra).and_then(|u| proxy_url_host_port(&u)) {
            if host_port_counts.get(&hp).copied().unwrap_or(0) == 1 {
                bound_by_host_port
                    .entry(hp)
                    .or_default()
                    .push(BoundAccountSummary {
                        account_id: row.account_id.clone(),
                        provider: row.provider.clone(),
                        disabled: row.disabled,
                        lane: "primary",
                    });
            }
        }
        if row.provider == "agy" {
            if let Some(gp_pid) = extract_extra_str(&row.extra, EXTRA_GP_EGRESS_PROXY_ID) {
                bound_by_proxy_id
                    .entry(gp_pid)
                    .or_default()
                    .push(BoundAccountSummary {
                        account_id: row.account_id.clone(),
                        provider: "google-plan".to_string(),
                        disabled: row.disabled,
                        lane: "google_plan",
                    });
            } else if let Some(gp_u) = account_google_plan_proxy(&row.extra) {
                if account_proxy(&row.extra).as_deref() != Some(gp_u.as_str()) {
                    if let Some(hp) = proxy_url_host_port(&gp_u) {
                        if host_port_counts.get(&hp).copied().unwrap_or(0) == 1 {
                            bound_by_host_port
                                .entry(hp)
                                .or_default()
                                .push(BoundAccountSummary {
                                    account_id: row.account_id.clone(),
                                    provider: "google-plan".to_string(),
                                    disabled: row.disabled,
                                    lane: "google_plan",
                                });
                        }
                    }
                }
            }
        }
    }

    let items: Vec<EnrichedPoolProxy> = proxy_items
        .into_iter()
        .map(|proxy| {
            let hp = (proxy.host.to_ascii_lowercase(), proxy.port);
            let mut bound = bound_by_proxy_id.remove(&proxy.id).unwrap_or_default();
            if let Some(extra_bound) = bound_by_host_port.get(&hp) {
                for b in extra_bound {
                    if !bound
                        .iter()
                        .any(|x| x.account_id == b.account_id && x.lane == b.lane)
                    {
                        bound.push(b.clone());
                    }
                }
            }
            let active_lease_providers = leases_by_proxy.remove(&proxy.id).unwrap_or_default();
            EnrichedPoolProxy {
                proxy,
                bound_accounts: bound,
                active_lease_providers,
            }
        })
        .collect();

    Json(serde_json::json!({
        "items": items,
        "total": total_val,
        "limit": limit_val,
        "offset": offset_val,
    }))
    .into_response()
}

#[derive(Debug, Serialize)]
struct SyncAccountDetail {
    account_id: String,
    provider: String,
    lane: &'static str,
    outcome: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    proxy_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    lease_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    reason: Option<String>,
}

struct SyncFlightGuard(Arc<AtomicBool>);
impl Drop for SyncFlightGuard {
    fn drop(&mut self) {
        self.0.store(false, Ordering::SeqCst);
    }
}

/// `POST /admin/api/egress-pool/sync-existing` —— 幂等把存量**启用中**账号已绑定的代理补登记为
/// `gw-egress` 永久粘性租约，并条件回填 `egress_lease_id` / `egress_proxy_id` / `egress_geo` / 缺省 `timezone`。
///
/// 严格保证：完整分页、实例级单任务互斥（L5）、过滤待释放 outbox 租约（H2）、核对既有租约 consumer/所有权/永久性/策略兼容性（H3）、
/// CAS 条件回填（绝不改写 `extra.proxy` 与凭据）。
async fn sync_existing(State(st): State<AdminState>) -> axum::response::Response {
    let Some(client) = &st.egress_pool else {
        return EgressPoolError::NotConfigured.into_api_response();
    };
    if st
        .egress_sync_in_flight
        .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
        .is_err()
    {
        return EgressPoolError::Conflict(
            "已有存量租约同步任务正在执行，请等待其完成后重试".to_string(),
        )
        .into_api_response();
    }
    let _guard = SyncFlightGuard(st.egress_sync_in_flight.clone());

    let base_query = PoolProxyListQuery::default();
    let (proxies_res, leases_res) = tokio::join!(
        client.list_all_proxies(&base_query),
        client.list_all_active_leases(),
    );
    let pool_proxies = match proxies_res {
        Ok(v) => v,
        Err(e) => return e.into_api_response(),
    };
    let active_leases = match leases_res {
        Ok(v) => v,
        Err(e) => return e.into_api_response(),
    };

    let accounts = match st.store.list_accounts() {
        Ok(rows) => rows,
        Err(e) => return internal_error(e),
    };
    let pending_release_ids = match st.store.list_egress_pending_release_ids() {
        Ok(ids) => ids,
        Err(e) => return internal_error(e),
    };
    let expected_consumer = client.consumer();

    let mut proxies_by_host_port: HashMap<(String, u16), Vec<&PoolProxyView>> = HashMap::new();
    for p in &pool_proxies {
        proxies_by_host_port
            .entry((normalize_host(&p.host), p.port))
            .or_default()
            .push(p);
    }

    let mut active_leases_by_id: HashMap<String, PoolLeaseRecord> = HashMap::new();
    // (provider_lower, account_id, proxy_id) -> 候选永久活跃租约（已排除 outbox 待释放租约与非本 consumer 租约）
    let mut active_leases_by_key: HashMap<(String, String, String), Vec<PoolLeaseRecord>> =
        HashMap::new();
    for l in active_leases {
        // H2: 已经在持久化待释放队列中的租约严禁被再次认领或视为已同步。
        if pending_release_ids.contains(&l.id) {
            continue;
        }
        let is_perm_active = l.status.eq_ignore_ascii_case("active") && l.expires_at.is_none();
        let consumer_ok = expected_consumer.is_none_or(|expected| {
            let actual = l.consumer.trim();
            !actual.is_empty() && actual.eq_ignore_ascii_case(expected)
        });
        if is_perm_active && consumer_ok {
            if let Some(ref aid) = l.account_id {
                let trimmed_aid = aid.trim();
                if !trimmed_aid.is_empty() {
                    active_leases_by_key
                        .entry((
                            l.provider.to_ascii_lowercase(),
                            trimmed_aid.to_string(),
                            l.proxy_id.clone(),
                        ))
                        .or_default()
                        .push(l.clone());
                }
            }
        }
        active_leases_by_id.insert(l.id.clone(), l);
    }

    let mut synced = 0u32;
    let mut adopted = 0u32;
    let mut already_synced = 0u32;
    let mut unmatched = 0u32;
    let mut ambiguous = 0u32;
    let mut failed = 0u32;
    let mut details: Vec<SyncAccountDetail> = Vec::new();

    for row in accounts {
        if row.disabled {
            continue;
        }
        // 处理主通道 `extra.proxy`（以及 AGY 独立且不同于宿主的 `extra.google_plan_proxy`）。
        let mut lanes: Vec<(&'static str, String, String, bool)> = Vec::new();
        let primary_proxy = account_proxy(&row.extra);
        if let Some(ref u) = primary_proxy {
            lanes.push(("primary", row.provider.clone(), u.clone(), false));
        }
        if row.provider == "agy" {
            if let Some(gp_u) = account_google_plan_proxy(&row.extra) {
                if primary_proxy.as_deref() != Some(gp_u.as_str()) {
                    lanes.push(("google_plan", "google-plan".to_string(), gp_u, true));
                }
            }
        }

        for (lane, lane_provider, proxy_url, is_gp) in lanes {
            let proxy_key = if is_gp { "google_plan_proxy" } else { "proxy" };
            let lease_key = if is_gp {
                EXTRA_GP_EGRESS_LEASE_ID
            } else {
                EXTRA_EGRESS_LEASE_ID
            };
            let proxy_id_key = if is_gp {
                EXTRA_GP_EGRESS_PROXY_ID
            } else {
                EXTRA_EGRESS_PROXY_ID
            };

            let Some(hp) = proxy_url_host_port(&proxy_url) else {
                unmatched += 1;
                details.push(SyncAccountDetail {
                    account_id: row.account_id.clone(),
                    provider: lane_provider,
                    lane,
                    outcome: "unmatched",
                    proxy_id: None,
                    lease_id: None,
                    reason: Some("账号代理 URL 无法解析出 host:port".to_string()),
                });
                continue;
            };

            let matched_proxy = match proxies_by_host_port.get(&hp).map(Vec::as_slice) {
                None | Some([]) => {
                    unmatched += 1;
                    details.push(SyncAccountDetail {
                        account_id: row.account_id.clone(),
                        provider: lane_provider,
                        lane,
                        outcome: "unmatched",
                        proxy_id: None,
                        lease_id: None,
                        reason: Some(format!("gw-egress 中未找到匹配 {}:{} 的代理", hp.0, hp.1)),
                    });
                    continue;
                }
                Some(many @ [_, _, ..]) => {
                    // 若账号已记住精确 proxy_id 且仍在匹配集合中，直接复用；否则报 ambiguous 不盲猜。
                    let pinned = extract_extra_str(&row.extra, proxy_id_key)
                        .and_then(|pid| many.iter().copied().find(|p| p.id == pid));
                    match pinned {
                        Some(p) => p,
                        None => {
                            ambiguous += 1;
                            details.push(SyncAccountDetail {
                                account_id: row.account_id.clone(),
                                provider: lane_provider,
                                lane,
                                outcome: "ambiguous",
                                proxy_id: None,
                                lease_id: None,
                                reason: Some(format!(
                                    "gw-egress 中存在 {} 条共享 {}:{} 的代理，跳过自动匹配以防误绑",
                                    many.len(),
                                    hp.0,
                                    hp.1
                                )),
                            });
                            continue;
                        }
                    }
                }
                Some([single]) => *single,
            };

            let required_exclusivity = match client.exclusivity_for(&lane_provider) {
                Ok(excl) => excl,
                Err(err) => {
                    failed += 1;
                    details.push(SyncAccountDetail {
                        account_id: row.account_id.clone(),
                        provider: lane_provider,
                        lane,
                        outcome: "failed",
                        proxy_id: Some(matched_proxy.id.clone()),
                        lease_id: None,
                        reason: Some(err.message()),
                    });
                    continue;
                }
            };

            // 严格校验账号当前记录的租约 ID 是否真的属于本 consumer、本账号、本渠道、本节点、
            // 满足独占策略、非待释放 outbox 且为永久活跃租约（P1-08 / H2 / H3）。
            let existing_local_lid = extract_extra_str(&row.extra, lease_key);
            if let Some(ref existing_lid) = existing_local_lid {
                if let Some(rec) = active_leases_by_id.get(existing_lid) {
                    let consumer_ok = expected_consumer.is_none_or(|expected| {
                        let actual = rec.consumer.trim();
                        !actual.is_empty() && actual.eq_ignore_ascii_case(expected)
                    });
                    let owner_matches = rec.status.eq_ignore_ascii_case("active")
                        && rec.expires_at.is_none()
                        && rec.proxy_id == matched_proxy.id
                        && rec.provider.eq_ignore_ascii_case(&lane_provider)
                        && rec.account_id.as_deref().map(str::trim) == Some(row.account_id.as_str())
                        && consumer_ok
                        && exclusivity_satisfies(&rec.exclusivity, required_exclusivity);
                    if owner_matches {
                        already_synced += 1;
                        details.push(SyncAccountDetail {
                            account_id: row.account_id.clone(),
                            provider: lane_provider,
                            lane,
                            outcome: "already_synced",
                            proxy_id: Some(matched_proxy.id.clone()),
                            lease_id: Some(existing_lid.clone()),
                            reason: None,
                        });
                        continue;
                    }
                }
            }

            let lookup_key = (
                lane_provider.to_ascii_lowercase(),
                row.account_id.clone(),
                matched_proxy.id.clone(),
            );
            let compatible_existing: Vec<&PoolLeaseRecord> = active_leases_by_key
                .get(&lookup_key)
                .map(|list| {
                    list.iter()
                        .filter(|l| exclusivity_satisfies(&l.exclusivity, required_exclusivity))
                        .collect()
                })
                .unwrap_or_default();

            if expected_consumer.is_none() {
                let distinct_consumers: HashSet<String> = compatible_existing
                    .iter()
                    .map(|l| l.consumer.trim().to_ascii_lowercase())
                    .collect();
                if distinct_consumers.len() > 1 {
                    ambiguous += 1;
                    details.push(SyncAccountDetail {
                        account_id: row.account_id.clone(),
                        provider: lane_provider,
                        lane,
                        outcome: "ambiguous",
                        proxy_id: Some(matched_proxy.id.clone()),
                        lease_id: None,
                        reason: Some(
                            "gw-egress 中存在多个不同 consumer 的同账号活跃租约，请配置 egress_service.consumer 后重试"
                                .to_string(),
                        ),
                    });
                    continue;
                }
            }

            let (lease_id, geo, was_adopted) = if let Some(existing_rec) =
                compatible_existing.first()
            {
                (
                    existing_rec.id.clone(),
                    AccountEgressGeo::from_proxy_and_geo(matched_proxy, &matched_proxy.geo),
                    true,
                )
            } else {
                let proto_opt = required_proxy_protocol(&lane_provider);
                match client
                    .acquire_permanent_direct(
                        &lane_provider,
                        Some(&row.account_id),
                        Some(&matched_proxy.id),
                        proto_opt,
                        Some(&st.store),
                    )
                    .await
                {
                    Ok(acq) => (acq.lease_id, acq.geo, false),
                    Err(err) => {
                        failed += 1;
                        details.push(SyncAccountDetail {
                            account_id: row.account_id.clone(),
                            provider: lane_provider,
                            lane,
                            outcome: "failed",
                            proxy_id: Some(matched_proxy.id.clone()),
                            lease_id: None,
                            reason: Some(err.message()),
                        });
                        continue;
                    }
                }
            };

            // 只补写元数据（绝不覆盖原有 extra.proxy 与任何凭据）；
            // 使用 CAS 事务核对账号在同步期间未被修改/停用/换代理。
            let mut patch = serde_json::Map::new();
            if is_gp {
                patch.insert(EXTRA_GP_EGRESS_LEASE_ID.into(), serde_json::json!(lease_id));
                patch.insert(
                    EXTRA_GP_EGRESS_PROXY_ID.into(),
                    serde_json::json!(matched_proxy.id),
                );
                if let Ok(geo_val) = serde_json::to_value(&geo) {
                    patch.insert(EXTRA_GP_EGRESS_GEO.into(), geo_val);
                }
            } else {
                patch.insert(EXTRA_EGRESS_LEASE_ID.into(), serde_json::json!(lease_id));
                patch.insert(
                    EXTRA_EGRESS_PROXY_ID.into(),
                    serde_json::json!(matched_proxy.id),
                );
                if let Ok(geo_val) = serde_json::to_value(&geo) {
                    patch.insert(EXTRA_EGRESS_GEO.into(), geo_val);
                }
            }
            // 补登记只记租约元数据,**不**补写 `extra.timezone` / `codex_timezone`:这两个字段会上线
            // (Cursor 的 x-cursor-timezone 头、envnorm 改写 prompt 时区),批量补写等于静默改客户端画像
            // (审查 PR #4 F1)。对齐时区留给操作员显式换节点时处理。

            match st.store.merge_account_egress_metadata_cas(
                &row.account_id,
                row.created_at,
                proxy_key,
                &proxy_url,
                lease_key,
                existing_local_lid.as_deref(),
                &patch,
            ) {
                Ok(true) => {
                    if was_adopted {
                        adopted += 1;
                    } else {
                        synced += 1;
                    }
                    details.push(SyncAccountDetail {
                        account_id: row.account_id.clone(),
                        provider: lane_provider,
                        lane,
                        outcome: if was_adopted { "adopted" } else { "synced" },
                        proxy_id: Some(matched_proxy.id.clone()),
                        lease_id: Some(lease_id),
                        reason: None,
                    });
                }
                Ok(false) => {
                    if !was_adopted {
                        release_lease_durable(&st, &lease_id, "sync_existing_cas_conflict").await;
                    }
                    failed += 1;
                    details.push(SyncAccountDetail {
                        account_id: row.account_id.clone(),
                        provider: lane_provider,
                        lane,
                        outcome: "failed",
                        proxy_id: Some(matched_proxy.id.clone()),
                        lease_id: None,
                        reason: Some(
                            "账号在同步期间已被修改、停用、删除，或目标租约已进入待释放队列，已跳过并回滚新租约"
                                .to_string(),
                        ),
                    });
                }
                Err(_) => {
                    if !was_adopted {
                        release_lease_durable(&st, &lease_id, "sync_existing_db_write_failed").await;
                    }
                    failed += 1;
                    details.push(SyncAccountDetail {
                        account_id: row.account_id.clone(),
                        provider: lane_provider,
                        lane,
                        outcome: "failed",
                        proxy_id: Some(matched_proxy.id.clone()),
                        lease_id: None,
                        reason: Some("写入账号 extra 租约元数据失败".to_string()),
                    });
                }
            }
        }
    }

    Json(serde_json::json!({
        "synced": synced,
        "adopted": adopted,
        "already_synced": already_synced,
        "unmatched": unmatched,
        "ambiguous": ambiguous,
        "failed": failed,
        "details": details,
    }))
    .into_response()
}

async fn report_taint(
    State(st): State<AdminState>,
    Path(proxy_id): Path<String>,
    Json(body): Json<CreatePoolTaintBody>,
) -> axum::response::Response {
    let Some(client) = &st.egress_pool else {
        return EgressPoolError::NotConfigured.into_api_response();
    };
    match client.create_taint(&proxy_id, &body).await {
        Ok(record) => (StatusCode::CREATED, Json(record)).into_response(),
        Err(err) => err.into_api_response(),
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::sync::{Arc, Mutex};

    use axum::extract::{Path as AxumPath, Query as AxumQuery, State as AxumState};
    use axum::http::StatusCode;
    use axum::routing::{delete, get, post};
    use axum::{Json, Router};
    use gw_core::config::{EgressServiceConfig, SystemConfig};
    use gw_store::SqliteStore;
    use http_body_util::BodyExt;
    use serde_json::{json, Value};
    use tower::ServiceExt;

    use super::*;
    use crate::admin::tests_support::{req, TOKEN};
    use crate::admin::{admin_api_router, AdminState};

    #[derive(Clone, Default)]
    struct MockEgressState {
        proxies: Vec<(PoolProxyView, String)>, // (view, direct_proxy_url)
        leases: Vec<PoolLeaseRecord>,
        acquire_requests: Vec<Value>,
        released_lease_ids: Vec<String>,
        taint_requests: Vec<(String, Value)>,
        next_lease_seq: u64,
        page_size: Option<usize>,
        fail_delete_status: Option<StatusCode>,
        fail_leases_status: Option<StatusCode>,
        omit_proxies_total: bool,
        omit_leases_total: bool,
        drift_proxies_total_after_first_page: Option<usize>,
        override_acquire_mode: Option<String>,
        override_acquire_proxy_id: Option<String>,
        override_acquire_proxy_url: Option<String>,
        override_acquire_account_id: Option<Option<String>>,
        override_acquire_exclusivity: Option<String>,
        override_acquire_consumer: Option<String>,
        event_log: Option<Arc<Mutex<Vec<String>>>>,
    }

    fn sample_proxy(id: &str, host: &str, port: u16, country: &str, tz: &str, ip_type: &str) -> (PoolProxyView, String) {
        let view = PoolProxyView {
            id: id.to_string(),
            label: Some(format!("node-{id}")),
            tags: vec!["tdt".to_string()],
            notes: None,
            host: host.to_string(),
            port,
            has_auth: true,
            redacted_url: format!("socks5h://u:***@{}", format!("{host}:{port}")),
            declared_protocol: Some("socks5h".to_string()),
            supported_protocols: vec!["http".to_string(), "socks5h".to_string()],
            preferred_protocol: Some("socks5h".to_string()),
            status: "active".to_string(),
            exit_ip: Some(host.to_string()),
            exit_ipv6: None,
            ip_type: ip_type.to_string(),
            stability: "static".to_string(),
            anonymity: "elite".to_string(),
            risk_score: Some(0),
            confidence: "high".to_string(),
            needs_review: false,
            geo: PoolGeoFacts {
                country_code: Some(country.to_string()),
                region: Some("Tokyo".to_string()),
                city: Some("Tokyo".to_string()),
                postal: None,
                latitude: None,
                longitude: None,
                iana_timezone: Some(tz.to_string()),
                asn: Some(2516),
                asn_org: Some("KDDI".to_string()),
                isp: Some("KDDI".to_string()),
                is_native_ip: Some(true),
                suggested_locales: vec!["ja-JP".to_string()],
            },
            latency_ms: Some(32),
            max_leases: 5,
            active_leases_count: 0,
            active_taints: vec![],
            last_probed_at: Some("2026-12-14T00:00:00Z".to_string()),
        };
        let secret_url = format!("socks5h://secret-user:super-pass-999@{host}:{port}");
        (view, secret_url)
    }

    async fn spawn_mock_egress(initial: MockEgressState) -> (String, Arc<Mutex<MockEgressState>>) {
        let state = Arc::new(Mutex::new(initial));
        let app = Router::new()
            .route(
                "/health",
                get(|| async {
                    Json(json!({ "status": "ok", "version": "0.1.0-mock", "uptime_secs": 42 }))
                }),
            )
            .route(
                "/api/v1/stats",
                get(|AxumState(st): AxumState<Arc<Mutex<MockEgressState>>>| async move {
                    let guard = st.lock().unwrap();
                    Json(json!({
                        "total_proxies": guard.proxies.len(),
                        "by_status": { "active": guard.proxies.len() },
                        "active_leases": guard.leases.len(),
                        "active_taints": 0,
                        "needs_review_count": 0
                    }))
                }),
            )
            .route(
                "/api/v1/proxies",
                get(
                    |AxumState(st): AxumState<Arc<Mutex<MockEgressState>>>,
                     AxumQuery(q): AxumQuery<HashMap<String, String>>| async move {
                        let guard = st.lock().unwrap();
                        let all_items: Vec<PoolProxyView> = guard
                            .proxies
                            .iter()
                            .map(|(p, _)| {
                                let mut v = p.clone();
                                v.active_leases_count = guard
                                    .leases
                                    .iter()
                                    .filter(|l| l.proxy_id == p.id)
                                    .count() as u32;
                                v
                            })
                            .collect();
                        let offset = q
                            .get("offset")
                            .and_then(|s| s.parse::<usize>().ok())
                            .unwrap_or(0);
                        let total = if offset > 0 {
                            guard
                                .drift_proxies_total_after_first_page
                                .unwrap_or(all_items.len())
                        } else {
                            all_items.len()
                        };
                        let req_limit = q
                            .get("limit")
                            .and_then(|s| s.parse::<usize>().ok())
                            .unwrap_or(500);
                        let eff_limit = guard.page_size.map_or(req_limit, |ps| ps.min(req_limit));
                        let page: Vec<PoolProxyView> = all_items
                            .into_iter()
                            .skip(offset)
                            .take(eff_limit)
                            .collect();
                        if guard.omit_proxies_total {
                            return Json(json!({
                                "items": page,
                                "limit": eff_limit,
                                "offset": offset
                            }))
                            .into_response();
                        }
                        Json(json!({
                            "items": page,
                            "total": total,
                            "limit": eff_limit,
                            "offset": offset
                        }))
                        .into_response()
                    },
                ),
            )
            .route(
                "/api/v1/leases",
                get(
                    |AxumState(st): AxumState<Arc<Mutex<MockEgressState>>>,
                     AxumQuery(q): AxumQuery<HashMap<String, String>>| async move {
                        let guard = st.lock().unwrap();
                        if let Some(status) = guard.fail_leases_status {
                            return (
                                status,
                                Json(json!({ "error": { "message": "mock leases list failure" } })),
                            )
                                .into_response();
                        }
                        let total = guard.leases.len();
                        let offset = q
                            .get("offset")
                            .and_then(|s| s.parse::<usize>().ok())
                            .unwrap_or(0);
                        let req_limit = q
                            .get("limit")
                            .and_then(|s| s.parse::<usize>().ok())
                            .unwrap_or(500);
                        let eff_limit = guard.page_size.map_or(req_limit, |ps| ps.min(req_limit));
                        let page: Vec<PoolLeaseRecord> = guard
                            .leases
                            .iter()
                            .skip(offset)
                            .take(eff_limit)
                            .cloned()
                            .collect();
                        if guard.omit_leases_total {
                            return Json(json!({
                                "items": page,
                                "limit": eff_limit,
                                "offset": offset
                            }))
                            .into_response();
                        }
                        Json(json!({
                            "items": page,
                            "total": total,
                            "limit": eff_limit,
                            "offset": offset
                        }))
                        .into_response()
                    },
                ),
            )
            .route(
                "/api/v1/leases/acquire",
                post(
                    |AxumState(st): AxumState<Arc<Mutex<MockEgressState>>>,
                     Json(body): Json<Value>| async move {
                        let mut guard = st.lock().unwrap();
                        guard.acquire_requests.push(body.clone());
                        let preferred = body
                            .get("preferred_proxy_id")
                            .and_then(|v| v.as_str())
                            .map(str::to_string);
                        let chosen = if let Some(pid) = preferred {
                            guard.proxies.iter().find(|(p, _)| p.id == pid).cloned()
                        } else {
                            guard.proxies.first().cloned()
                        };
                        let Some((mut proxy, mut direct_url)) = chosen else {
                            return (
                                StatusCode::NOT_FOUND,
                                Json(json!({ "error": { "message": "preferred proxy not found" } })),
                            )
                                .into_response();
                        };
                        if let Some(pid_override) = guard.override_acquire_proxy_id.clone() {
                            proxy.id = pid_override;
                        }
                        if let Some(url_override) = guard.override_acquire_proxy_url.clone() {
                            direct_url = url_override;
                        }
                        let mode = guard
                            .override_acquire_mode
                            .clone()
                            .unwrap_or_else(|| "direct".to_string());
                        guard.next_lease_seq += 1;
                        let lease_id = format!("lease-{}", guard.next_lease_seq);
                        let lease_account_id = match &guard.override_acquire_account_id {
                            Some(overridden) => overridden.clone(),
                            None => body
                                .get("account_id")
                                .and_then(|v| v.as_str())
                                .map(str::to_string),
                        };
                        let lease_exclusivity = guard
                            .override_acquire_exclusivity
                            .clone()
                            .unwrap_or_else(|| {
                                body.get("exclusivity")
                                    .and_then(|v| v.as_str())
                                    .unwrap_or("shared")
                                    .to_string()
                            });
                        let lease_consumer = guard
                            .override_acquire_consumer
                            .clone()
                            .unwrap_or_else(|| "caio".to_string());
                        let lease = PoolLeaseRecord {
                            id: lease_id,
                            proxy_id: proxy.id.clone(),
                            consumer: lease_consumer,
                            provider: body
                                .get("provider")
                                .and_then(|v| v.as_str())
                                .unwrap_or("agy")
                                .to_string(),
                            account_id: lease_account_id,
                            exclusivity: lease_exclusivity,
                            status: "active".to_string(),
                            ttl_secs: None,
                            created_at: "2026-12-14T00:00:00Z".to_string(),
                            renewed_at: "2026-12-14T00:00:00Z".to_string(),
                            expires_at: None,
                            released_at: None,
                        };
                        guard.leases.push(lease.clone());
                        let geo = proxy.geo.clone();
                        (
                            StatusCode::CREATED,
                            Json(json!({
                                "lease": lease,
                                "proxy": proxy,
                                "mode": mode,
                                "proxy_url": direct_url,
                                "geo": geo
                            })),
                        )
                            .into_response()
                    },
                ),
            )
            .route(
                "/api/v1/leases/{id}",
                delete(
                    |AxumState(st): AxumState<Arc<Mutex<MockEgressState>>>,
                     AxumPath(id): AxumPath<String>| async move {
                        let mut guard = st.lock().unwrap();
                        if let Some(status) = guard.fail_delete_status {
                            return (
                                status,
                                Json(json!({ "error": { "message": "mock delete failure" } })),
                            )
                                .into_response();
                        }
                        if let Some(log) = &guard.event_log {
                            log.lock().unwrap().push(format!("delete:{id}"));
                        }
                        guard.released_lease_ids.push(id.clone());
                        guard.leases.retain(|l| l.id != id);
                        StatusCode::NO_CONTENT.into_response()
                    },
                ),
            )
            .route(
                "/api/v1/proxies/{id}/taints",
                post(
                    |AxumState(st): AxumState<Arc<Mutex<MockEgressState>>>,
                     AxumPath(id): AxumPath<String>,
                     Json(body): Json<Value>| async move {
                        let mut guard = st.lock().unwrap();
                        guard.taint_requests.push((id.clone(), body.clone()));
                        (
                            StatusCode::CREATED,
                            Json(PoolTaintRecord {
                                id: "taint-1".to_string(),
                                proxy_id: id,
                                provider: body
                                    .get("provider")
                                    .and_then(|v| v.as_str())
                                    .map(str::to_string),
                                severity: body
                                    .get("severity")
                                    .and_then(|v| v.as_str())
                                    .unwrap_or("soft")
                                    .to_string(),
                                reason: body
                                    .get("reason")
                                    .and_then(|v| v.as_str())
                                    .unwrap_or("")
                                    .to_string(),
                                source: Some("caio".to_string()),
                                created_at: "2026-12-14T00:00:00Z".to_string(),
                                expires_at: None,
                            }),
                        )
                            .into_response()
                    },
                ),
            )
            .with_state(state.clone());

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        (format!("http://{addr}"), state)
    }

    fn app_and_state_with_config(cfg: Option<EgressServiceConfig>) -> (Router, AdminState, Arc<SqliteStore>) {
        let store = Arc::new(SqliteStore::open_in_memory().unwrap());
        let mut sys = SystemConfig::default();
        let has_cfg = cfg.is_some();
        if let Some(c) = cfg {
            sys.egress_service = c;
        }
        let mut st = AdminState::new(Arc::new(TOKEN.to_string()), store.clone(), vec![], sys);
        if has_cfg {
            let client = EgressPoolClient::from_config(&st.yaml_config.egress_service);
            st = st.with_egress_pool(client);
        } else {
            // 显式注入 None，彻底隔离宿主环境变量 CAIO_EGRESS_URL（P3-01）。
            st = st.with_egress_pool(None);
        }
        let app = admin_api_router(st.clone());
        (app, st, store)
    }

    fn app_with_mock_egress(base_url: Option<&str>) -> (Router, Arc<SqliteStore>) {
        let cfg = base_url.map(|u| EgressServiceConfig {
            url: u.to_string(),
            token: "mock-caio-token".to_string(),
            consumer: "caio".to_string(),
            ..Default::default()
        });
        let (app, _, store) = app_and_state_with_config(cfg);
        (app, store)
    }

    async fn read_json(resp: axum::response::Response) -> (StatusCode, Value) {
        let status = resp.status();
        let bytes = resp.into_body().collect().await.unwrap().to_bytes();
        let val = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
        (status, val)
    }

    #[test]
    fn parse_pool_selection_cases() {
        assert_eq!(parse_pool_selection(None), None);
        assert_eq!(parse_pool_selection(Some("direct")), None);
        assert_eq!(parse_pool_selection(Some("0")), None);
        assert_eq!(parse_pool_selection(Some("pool:auto")), Some(Ok(PoolSelection::Auto)));
        assert_eq!(
            parse_pool_selection(Some("pool:prx_jp_1")),
            Some(Ok(PoolSelection::Specific("prx_jp_1".to_string())))
        );
        assert!(matches!(parse_pool_selection(Some("pool:   ")), Some(Err(_))));
        assert!(matches!(parse_pool_selection(Some("pool:../p1")), Some(Err(_))));
        assert!(matches!(parse_pool_selection(Some("pool:a/b")), Some(Err(_))));
        assert!(matches!(parse_pool_selection(Some("pool:a?x=1")), Some(Err(_))));
        assert!(matches!(parse_pool_selection(Some("pool:a#frag")), Some(Err(_))));
        assert!(validate_egress_id("prx_jp-1.v2~a", "proxy_id").is_ok());
        assert!(validate_egress_id("..", "proxy_id").is_err());
        assert!(validate_egress_id(&"a".repeat(129), "proxy_id").is_err());
    }

    #[tokio::test]
    async fn invalid_egress_config_fails_closed_instead_of_silent_downgrade() {
        let bad_cfg = EgressServiceConfig {
            url: "http://user:pass@127.0.0.1:18090".to_string(),
            token: "tok".to_string(),
            default_exclusivity: "shared".to_string(),
            ..Default::default()
        };
        let (app, _, _) = app_and_state_with_config(Some(bad_cfg));
        let (s, b) = read_json(
            app.clone()
                .oneshot(req("GET", "/egress-pool/status", None))
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(s, StatusCode::OK);
        assert_eq!(b["configured"], json!(true));
        assert_eq!(b["online"], json!(false));
        assert!(b["error"].as_str().is_some_and(|m| !m.contains("pass")));

        let (s, _) = read_json(
            app.oneshot(req("GET", "/egress-pool/proxies", None))
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(s, StatusCode::BAD_GATEWAY);
    }

    #[tokio::test]
    async fn proxies_endpoint_re_redacts_upstream_secrets_at_boundary() {
        let (mut p, secret_url) = sample_proxy("p-leak", "198.51.100.11", 1080, "JP", "Asia/Tokyo", "isp");
        p.redacted_url = "socks5h://leak-user:leak-pass-xyz@198.51.100.11:1080".to_string();
        p.notes = Some("backup http://note-u:note-pw-999@1.2.3.4:8080".to_string());
        p.active_taints.push(PoolTaintRecord {
            id: "t-1".to_string(),
            proxy_id: "p-leak".to_string(),
            provider: Some("agy".to_string()),
            severity: "soft".to_string(),
            reason: "failed via socks5://taint-u:taint-pw-888@9.9.9.9:1080".to_string(),
            source: Some("gw-egress".to_string()),
            created_at: "2026-12-14T00:00:00Z".to_string(),
            expires_at: None,
        });
        let (url, _) = spawn_mock_egress(MockEgressState {
            proxies: vec![(p, secret_url)],
            ..Default::default()
        })
        .await;
        let (app, _) = app_with_mock_egress(Some(&url));
        let (s, b) = read_json(
            app.oneshot(req("GET", "/egress-pool/proxies", None))
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(s, StatusCode::OK);
        let serialized = b.to_string();
        for secret in ["leak-user", "leak-pass-xyz", "note-pw-999", "taint-pw-888"] {
            assert!(!serialized.contains(secret), "边界脱敏泄漏 {secret}: {serialized}");
        }
        assert_eq!(b["items"][0]["redacted_url"], json!("socks5h://***@198.51.100.11:1080"));
    }

    #[tokio::test]
    async fn server_managed_keys_and_invalid_inputs_rejected() {
        let (url, mock) = spawn_mock_egress(MockEgressState {
            proxies: vec![sample_proxy("p-jp", "198.51.100.10", 1080, "JP", "Asia/Tokyo", "isp")],
            ..Default::default()
        })
        .await;
        let (app, store) = app_with_mock_egress(Some(&url));
        store.create_group("AGY", "", "").unwrap();

        // 1. POST /accounts 禁止伪造 egress_lease_id
        let bad_create = json!({
            "account_id": "forged-1",
            "group": "AGY",
            "provider": "agy",
            "extra": { "refresh_token": "1//rt", "egress_lease_id": "lease-victim" }
        })
        .to_string();
        let (s, _) = read_json(
            app.clone()
                .oneshot(req("POST", "/accounts", Some(&bad_create)))
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(s, StatusCode::BAD_REQUEST);

        // 2. POST /accounts 禁止 extra.proxy 与 pool: 同时使用
        let conflict_proxy = json!({
            "account_id": "conflict-1",
            "group": "AGY",
            "provider": "agy",
            "egress": "pool:p-jp",
            "extra": { "refresh_token": "1//rt", "proxy": "http://1.2.3.4:8080" }
        })
        .to_string();
        let (s, _) = read_json(
            app.clone()
                .oneshot(req("POST", "/accounts", Some(&conflict_proxy)))
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(s, StatusCode::BAD_REQUEST);

        // 3. POST /accounts 禁止 node 与 pool: 同时使用
        let conflict_node = json!({
            "account_id": "conflict-node",
            "group": "AGY",
            "provider": "claude-dario",
            "node": "sub-node-1",
            "egress": "pool:p-jp",
            "extra": {}
        })
        .to_string();
        let (s, _) = read_json(
            app.clone()
                .oneshot(req("POST", "/accounts", Some(&conflict_node)))
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(s, StatusCode::BAD_REQUEST);

        // 4. PATCH 禁止伪造租约字段与非法路径穿越 proxy_id
        store
            .create_account("agy-guard", "AGY", "agy", 2, r#"{"refresh_token":"1//rt"}"#)
            .unwrap();
        let (s, _) = read_json(
            app.clone()
                .oneshot(req(
                    "PATCH",
                    "/accounts/agy-guard",
                    Some(r#"{"extra":{"egress_lease_id":"lease-other"},"extra_merge":true}"#),
                ))
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(s, StatusCode::BAD_REQUEST);

        let (s, _) = read_json(
            app.clone()
                .oneshot(req(
                    "PATCH",
                    "/accounts/agy-guard",
                    Some(r#"{"egress_proxy_id":"../p-jp"}"#),
                ))
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(s, StatusCode::BAD_REQUEST);

        assert!(
            mock.lock().unwrap().acquire_requests.is_empty(),
            "前置拦截不应向 gw-egress 发出任何 acquire 请求"
        );
    }

    #[tokio::test]
    async fn dario_http_protocol_and_bad_acquire_response_rollback() {
        let (mut p_http, _) = sample_proxy("p-http", "198.51.100.30", 8080, "JP", "Asia/Tokyo", "isp");
        p_http.declared_protocol = Some("http".to_string());
        p_http.preferred_protocol = Some("http".to_string());
        let http_url = "http://u:p@198.51.100.30:8080".to_string();

        let (url, mock) = spawn_mock_egress(MockEgressState {
            proxies: vec![(p_http, http_url)],
            ..Default::default()
        })
        .await;
        let (app, store) = app_with_mock_egress(Some(&url));
        store.create_group("DARIO", "", "").unwrap();

        // 1. claude-dario 必须带 protocol="http" 且不带 allow_rotating=true
        let create_dario = json!({
            "account_id": "dario-ok",
            "group": "DARIO",
            "provider": "claude-dario",
            "egress": "pool:p-http",
            "extra": {}
        })
        .to_string();
        let (s, b) = read_json(
            app.clone()
                .oneshot(req("POST", "/accounts", Some(&create_dario)))
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(s, StatusCode::CREATED, "dario create failed: {b}");
        {
            let g = mock.lock().unwrap();
            assert_eq!(g.acquire_requests[0]["protocol"], json!("http"));
            assert_eq!(g.acquire_requests[0]["allow_rotating"], Value::Null);
        }

        // 2. 若 gw-egress 违规返回 socks5h URL 给 claude-dario，必须拒绝并回滚释放该租约
        mock.lock().unwrap().override_acquire_proxy_url =
            Some("socks5h://u:p@198.51.100.30:1080".to_string());
        let create_dario_bad_proto = json!({
            "account_id": "dario-bad-proto",
            "group": "DARIO",
            "provider": "claude-dario",
            "egress": "pool:p-http",
            "extra": {}
        })
        .to_string();
        let (s, _) = read_json(
            app.clone()
                .oneshot(req("POST", "/accounts", Some(&create_dario_bad_proto)))
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(s, StatusCode::BAD_GATEWAY);
        assert!(store.get_account("dario-bad-proto").unwrap().is_none());
        assert!(mock.lock().unwrap().released_lease_ids.contains(&"lease-2".to_string()));

        // 3. 若 gw-egress 违规返回 mode="bridge"，必须拒绝并回滚释放该租约
        mock.lock().unwrap().override_acquire_proxy_url = None;
        mock.lock().unwrap().override_acquire_mode = Some("bridge".to_string());
        let create_bad_mode = json!({
            "account_id": "dario-bad-mode",
            "group": "DARIO",
            "provider": "claude-dario",
            "egress": "pool:p-http",
            "extra": {}
        })
        .to_string();
        let (s, _) = read_json(
            app.clone()
                .oneshot(req("POST", "/accounts", Some(&create_bad_mode)))
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(s, StatusCode::BAD_GATEWAY);
        assert!(mock.lock().unwrap().released_lease_ids.contains(&"lease-3".to_string()));
    }

    #[tokio::test]
    async fn replace_masked_proxy_preserves_lease_and_atomic_unbind_releases_both() {
        let (url, mock) = spawn_mock_egress(MockEgressState {
            proxies: vec![
                sample_proxy("p-jp", "198.51.100.10", 1080, "JP", "Asia/Tokyo", "isp"),
                sample_proxy("p-us", "203.0.113.20", 1080, "US", "America/Los_Angeles", "residential"),
            ],
            ..Default::default()
        })
        .await;
        let (app, store) = app_with_mock_egress(Some(&url));
        store.create_group("AGY", "", "").unwrap();

        // 预置同时持有主租约与 3P 租约的 AGY 账号（agy_disabled=true 以便独立 3P 代理合法）
        store
            .create_account(
                "agy-dual",
                "AGY",
                "agy",
                2,
                &json!({
                    "refresh_token": "1//rt-dual",
                    "proxy": "socks5h://secret-user:super-pass-999@198.51.100.10:1080",
                    "egress_lease_id": "lease-orig-primary",
                    "egress_proxy_id": "p-jp",
                    "agy_disabled": true,
                    "google_plan_refresh_token": "1//gp-rt",
                    "google_plan_dpop_key": "{\"kty\":\"EC\",\"crv\":\"P-256\",\"x\":\"a\",\"y\":\"b\",\"d\":\"c\"}",
                    "google_plan_proxy": "socks5h://secret-user:super-pass-999@198.51.100.10:1080",
                    "google_plan_egress_lease_id": "lease-orig-gp",
                    "google_plan_egress_proxy_id": "p-jp"
                })
                .to_string(),
            )
            .unwrap();

        // 1. Replace + 掩码代理：必须保留主租约与 3P 租约，零释放
        let replace_body = json!({
            "extra_merge": false,
            "extra": {
                "refresh_token": "***",
                "proxy": "socks5h://secret-user:***@198.51.100.10:1080",
                "agy_disabled": true,
                "google_plan_refresh_token": "***",
                "google_plan_dpop_key": "***",
                "google_plan_proxy": "socks5h://secret-user:***@198.51.100.10:1080",
                "note": "edited"
            }
        })
        .to_string();
        let (s, b) = read_json(
            app.clone()
                .oneshot(req("PATCH", "/accounts/agy-dual", Some(&replace_body)))
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(s, StatusCode::OK, "replace masked failed: {b}");
        assert_eq!(b["egress_lease_id"], json!("lease-orig-primary"));
        assert_eq!(b["google_plan_egress_lease_id"], json!("lease-orig-gp"));
        assert!(mock.lock().unwrap().released_lease_ids.is_empty());

        // 2. 传入完全相同的明文 proxy_url：不应误释放主租约
        let same_proxy_body = json!({
            "proxy_url": "socks5h://secret-user:super-pass-999@198.51.100.10:1080"
        })
        .to_string();
        let (s, b) = read_json(
            app.clone()
                .oneshot(req("PATCH", "/accounts/agy-dual", Some(&same_proxy_body)))
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(s, StatusCode::OK, "same proxy failed: {b}");
        assert_eq!(b["egress_lease_id"], json!("lease-orig-primary"));
        assert!(mock.lock().unwrap().released_lease_ids.is_empty());

        // 3. 单请求同时换主代理 + unbind_google_plan: true：单事务成功并释放两个旧租约
        let switch_and_unbind = json!({
            "egress_proxy_id": "p-us",
            "unbind_google_plan": true
        })
        .to_string();
        let (s, b) = read_json(
            app.clone()
                .oneshot(req("PATCH", "/accounts/agy-dual", Some(&switch_and_unbind)))
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(s, StatusCode::OK, "switch+unbind failed: {b}");
        assert_eq!(b["egress_proxy_id"], json!("p-us"));
        assert!(b["google_plan_egress_lease_id"].is_null());
        {
            let g = mock.lock().unwrap();
            assert!(g.released_lease_ids.contains(&"lease-orig-primary".to_string()));
            assert!(g.released_lease_ids.contains(&"lease-orig-gp".to_string()));
        }
    }

    #[tokio::test]
    async fn delete_enqueues_outbox_on_release_failure_and_maintenance_tick_retries() {
        let (url, mock) = spawn_mock_egress(MockEgressState {
            proxies: vec![sample_proxy("p-jp", "198.51.100.10", 1080, "JP", "Asia/Tokyo", "isp")],
            ..Default::default()
        })
        .await;
        let cfg = EgressServiceConfig {
            url,
            token: "mock-caio-token".to_string(),
            consumer: "caio".to_string(),
            ..Default::default()
        };
        let (app, st, store) = app_and_state_with_config(Some(cfg));
        store.create_group("AGY", "", "").unwrap();

        let create_body = json!({
            "account_id": "agy-outbox",
            "group": "AGY",
            "provider": "agy",
            "egress": "pool:p-jp",
            "extra": { "refresh_token": "1//rt-ob" }
        })
        .to_string();
        let (s, _) = read_json(
            app.clone()
                .oneshot(req("POST", "/accounts", Some(&create_body)))
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(s, StatusCode::CREATED);

        // 模拟 gw-egress 短暂故障（DELETE 返回 500）
        mock.lock().unwrap().fail_delete_status = Some(StatusCode::INTERNAL_SERVER_ERROR);
        let (s, _) = read_json(
            app.clone()
                .oneshot(req("DELETE", "/accounts/agy-outbox", None))
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(s, StatusCode::NO_CONTENT);
        assert!(store.get_account("agy-outbox").unwrap().is_none());

        let pending = store.list_egress_pending_releases(10).unwrap();
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].lease_id, "lease-1");
        assert!(pending[0].attempts >= 1);

        // gw-egress 恢复后执行一次维护 tick，自动补偿释放并清出 outbox
        mock.lock().unwrap().fail_delete_status = None;
        run_maintenance_tick(&st).await;

        assert!(store.list_egress_pending_releases(10).unwrap().is_empty());
        assert!(mock.lock().unwrap().released_lease_ids.contains(&"lease-1".to_string()));
    }

    #[tokio::test]
    async fn sync_existing_paginates_all_pages_and_verifies_lease_ownership() {
        let mut init = MockEgressState {
            proxies: vec![
                sample_proxy("p-1", "198.51.100.1", 1080, "JP", "Asia/Tokyo", "isp"),
                sample_proxy("p-2", "198.51.100.2", 1080, "US", "America/Los_Angeles", "isp"),
                sample_proxy("p-3", "198.51.100.3", 1080, "SG", "Asia/Singapore", "isp"),
            ],
            page_size: Some(1),
            ..Default::default()
        };
        // 租约 lease-other 属于其他账号，不应被 acc-p3 误判为已同步
        init.leases.push(PoolLeaseRecord {
            id: "lease-other".to_string(),
            proxy_id: "p-3".to_string(),
            consumer: "caio".to_string(),
            provider: "agy".to_string(),
            account_id: Some("different-account".to_string()),
            exclusivity: "shared".to_string(),
            status: "active".to_string(),
            ttl_secs: None,
            created_at: "2026-12-14T00:00:00Z".to_string(),
            renewed_at: "2026-12-14T00:00:00Z".to_string(),
            expires_at: None,
            released_at: None,
        });
        let (url, mock) = spawn_mock_egress(init).await;
        let (app, store) = app_with_mock_egress(Some(&url));
        store.create_group("AGY", "", "").unwrap();

        // acc-p3 指向第 3 页的 p-3，且带着一个属于别人账号的 lease-other
        store
            .create_account(
                "acc-p3",
                "AGY",
                "agy",
                2,
                &json!({
                    "refresh_token": "1//rt-3",
                    "proxy": "http://u:p@198.51.100.3:1080",
                    "egress_lease_id": "lease-other"
                })
                .to_string(),
            )
            .unwrap();

        let (s, r) = read_json(
            app.oneshot(req("POST", "/egress-pool/sync-existing", Some("{}")))
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(s, StatusCode::OK, "paginated sync failed: {r}");
        assert_eq!(r["synced"], json!(1), "应翻页命中 p-3 且因属主不符重签新租约: {r}");
        assert_eq!(r["already_synced"], json!(0));
        let row = store.get_account("acc-p3").unwrap().unwrap();
        let ex: Value = serde_json::from_str(&row.extra).unwrap();
        assert_eq!(ex["egress_proxy_id"], json!("p-3"));
        assert_eq!(ex["egress_lease_id"], json!("lease-1"));
        assert_eq!(mock.lock().unwrap().acquire_requests.len(), 1);
    }

    #[tokio::test]
    async fn egress_pool_status_unconfigured_and_online() {
        let (app_off, _) = app_with_mock_egress(None);
        let (s, b) = read_json(app_off.oneshot(req("GET", "/egress-pool/status", None)).await.unwrap()).await;
        assert_eq!(s, StatusCode::OK);
        assert_eq!(b["configured"], json!(false));
        assert_eq!(b["online"], json!(false));

        let mock_init = MockEgressState {
            proxies: vec![sample_proxy("p1", "198.51.100.10", 1080, "JP", "Asia/Tokyo", "isp")],
            ..Default::default()
        };
        let (url, _) = spawn_mock_egress(mock_init).await;
        let (app_on, _) = app_with_mock_egress(Some(&url));
        let (s, b) = read_json(app_on.oneshot(req("GET", "/egress-pool/status", None)).await.unwrap()).await;
        assert_eq!(s, StatusCode::OK);
        assert_eq!(b["configured"], json!(true));
        assert_eq!(b["online"], json!(true));
        assert_eq!(b["default_exclusivity"], json!("shared"));
        assert_eq!(b["stats"]["total_proxies"], json!(1));
    }

    #[tokio::test]
    async fn account_lifecycle_acquire_switch_disable_clear_delete_and_rollback() {
        let mock_init = MockEgressState {
            proxies: vec![
                sample_proxy("p-jp", "198.51.100.10", 1080, "JP", "Asia/Tokyo", "isp"),
                sample_proxy("p-us", "203.0.113.20", 1080, "US", "America/Los_Angeles", "residential"),
            ],
            ..Default::default()
        };
        let (url, mock) = spawn_mock_egress(mock_init).await;
        let (app, store) = app_with_mock_egress(Some(&url));
        store.create_group("AGY", "", "").unwrap();

        // 1. 创建账号并手动指定 pool:p-jp
        let create_body = json!({
            "account_id": "agy-1",
            "group": "AGY",
            "provider": "agy",
            "egress": "pool:p-jp",
            "extra": { "refresh_token": "1//rt-1" }
        })
        .to_string();
        let (s, b) = read_json(
            app.clone()
                .oneshot(req("POST", "/accounts", Some(&create_body)))
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(s, StatusCode::CREATED, "create failed: {b}");
        assert_eq!(b["egress_lease_id"], json!("lease-1"));
        assert_eq!(b["egress_proxy_id"], json!("p-jp"));
        assert_eq!(b["egress_geo"]["country_code"], json!("JP"));
        assert!(!b.to_string().contains("super-pass-999"), "响应不得泄漏明文代理密码");

        // 校验发往 gw-egress 的请求严格为 permanent + direct + strict_preferred + shared
        {
            let g = mock.lock().unwrap();
            assert_eq!(g.acquire_requests.len(), 1);
            assert_eq!(g.acquire_requests[0]["preferred_proxy_id"], json!("p-jp"));
            assert_eq!(g.acquire_requests[0]["strict_preferred"], json!(true));
            assert_eq!(g.acquire_requests[0]["permanent"], json!(true));
            assert_eq!(g.acquire_requests[0]["mode"], json!("direct"));
            assert_eq!(g.acquire_requests[0]["exclusivity"], json!("shared"));
        }
        // 库内写入真实直连 proxy 与 timezone
        let row = store.get_account("agy-1").unwrap().unwrap();
        let raw_extra: Value = serde_json::from_str(&row.extra).unwrap();
        assert_eq!(
            raw_extra["proxy"],
            json!("socks5h://secret-user:super-pass-999@198.51.100.10:1080")
        );
        assert_eq!(raw_extra["timezone"], json!("Asia/Tokyo"));

        // 2. 重名 409 时必须自动回滚刚签发的 lease-2
        let (s, _) = read_json(
            app.clone()
                .oneshot(req("POST", "/accounts", Some(&create_body)))
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(s, StatusCode::CONFLICT);
        {
            let g = mock.lock().unwrap();
            assert_eq!(g.released_lease_ids, vec!["lease-2".to_string()]);
        }

        // 3. GET /egress-pool/proxies 应聚合 bound_accounts 且无明文密码
        let (s, proxies_resp) = read_json(
            app.clone()
                .oneshot(req("GET", "/egress-pool/proxies", None))
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(s, StatusCode::OK);
        assert!(!proxies_resp.to_string().contains("super-pass-999"));
        assert_eq!(proxies_resp["items"][0]["bound_accounts"][0]["account_id"], json!("agy-1"));

        // 4. 停用/恢复账号不得释放租约
        let (s, _) = read_json(
            app.clone()
                .oneshot(req("PATCH", "/accounts/agy-1", Some(r#"{"disabled":true}"#)))
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(s, StatusCode::OK);
        let (s, _) = read_json(
            app.clone()
                .oneshot(req("PATCH", "/accounts/agy-1", Some(r#"{"disabled":false}"#)))
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(s, StatusCode::OK);
        {
            let g = mock.lock().unwrap();
            assert_eq!(g.released_lease_ids, vec!["lease-2".to_string()], "停用/恢复不应释放 lease-1");
        }

        // 5. 脏输入：同时传 proxy_url 与 egress_proxy_id 必须 400 且不调用 gw-egress
        let (s, _) = read_json(
            app.clone()
                .oneshot(req(
                    "PATCH",
                    "/accounts/agy-1",
                    Some(r#"{"proxy_url":"http://1.2.3.4:8080","egress_proxy_id":"p-us"}"#),
                ))
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(s, StatusCode::BAD_REQUEST);

        // 6. 换节点到 p-us：签发 lease-3、更新 timezone、释放旧 lease-1
        let (s, b) = read_json(
            app.clone()
                .oneshot(req("PATCH", "/accounts/agy-1", Some(r#"{"egress_proxy_id":"p-us"}"#)))
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(s, StatusCode::OK, "switch proxy failed: {b}");
        assert_eq!(b["egress_lease_id"], json!("lease-3"));
        assert_eq!(b["egress_proxy_id"], json!("p-us"));
        let row = store.get_account("agy-1").unwrap().unwrap();
        let raw_extra: Value = serde_json::from_str(&row.extra).unwrap();
        assert_eq!(raw_extra["timezone"], json!("America/Los_Angeles"));
        {
            let g = mock.lock().unwrap();
            assert!(g.released_lease_ids.contains(&"lease-1".to_string()));
        }

        // 7. 清空代理 proxy_url: "" 清除 egress_* 元数据并释放 lease-3
        let (s, b) = read_json(
            app.clone()
                .oneshot(req("PATCH", "/accounts/agy-1", Some(r#"{"proxy_url":""}"#)))
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(s, StatusCode::OK);
        assert!(b["egress_lease_id"].is_null());
        assert!(b["egress_proxy_id"].is_null());
        {
            let g = mock.lock().unwrap();
            assert!(g.released_lease_ids.contains(&"lease-3".to_string()));
        }

        // 8. 再次绑定 p-jp 后删除账号 -> 释放新租约 lease-4
        let (s, _) = read_json(
            app.clone()
                .oneshot(req("PATCH", "/accounts/agy-1", Some(r#"{"egress_proxy_id":"p-jp"}"#)))
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(s, StatusCode::OK);
        let (s, _) = read_json(
            app.clone()
                .oneshot(req("DELETE", "/accounts/agy-1", None))
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(s, StatusCode::NO_CONTENT);
        {
            let g = mock.lock().unwrap();
            assert!(g.released_lease_ids.contains(&"lease-4".to_string()));
        }
    }

    #[tokio::test]
    async fn sync_existing_is_idempotent_preserves_proxy_and_handles_edge_cases() {
        let mock_init = MockEgressState {
            proxies: vec![
                sample_proxy("p-jp", "198.51.100.10", 1080, "JP", "Asia/Tokyo", "isp"),
                sample_proxy("p-dup-1", "198.51.100.77", 1080, "JP", "Asia/Tokyo", "isp"),
                sample_proxy("p-dup-2", "198.51.100.77", 1080, "JP", "Asia/Tokyo", "isp"),
            ],
            ..Default::default()
        };
        let (url, mock) = spawn_mock_egress(mock_init).await;
        let (app, store) = app_with_mock_egress(Some(&url));
        store.create_group("AGY", "", "").unwrap();

        let original_proxy = "http://orig-user:orig-pass@198.51.100.10:1080";
        store
            .create_account(
                "acc-ok",
                "AGY",
                "agy",
                2,
                &json!({"refresh_token": "rt-ok", "proxy": original_proxy}).to_string(),
            )
            .unwrap();
        store
            .create_account(
                "acc-disabled",
                "AGY",
                "agy",
                2,
                &json!({"refresh_token": "rt-dis", "proxy": original_proxy}).to_string(),
            )
            .unwrap();
        store
            .update_account(
                "acc-disabled",
                &gw_core::store::AccountPatch {
                    group_name: None,
                    max_concurrency: None,
                    disabled: Some(true),
                    extra: None,
                },
            )
            .unwrap();
        store
            .create_account(
                "acc-unmatched",
                "AGY",
                "agy",
                2,
                &json!({"refresh_token": "rt-un", "proxy": "http://u:p@192.0.2.99:9999"}).to_string(),
            )
            .unwrap();
        store
            .create_account(
                "acc-ambig",
                "AGY",
                "agy",
                2,
                &json!({"refresh_token": "rt-am", "proxy": "http://u:p@198.51.100.77:1080"}).to_string(),
            )
            .unwrap();

        // 第一次同步：acc-ok 签发登记（但不改 extra.proxy），acc-disabled 被跳过，unmatched=1，ambiguous=1
        let (s, r1) = read_json(
            app.clone()
                .oneshot(req("POST", "/egress-pool/sync-existing", Some("{}")))
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(s, StatusCode::OK, "sync failed: {r1}");
        assert_eq!(r1["synced"], json!(1));
        assert_eq!(r1["already_synced"], json!(0));
        assert_eq!(r1["unmatched"], json!(1));
        assert_eq!(r1["ambiguous"], json!(1));

        let row = store.get_account("acc-ok").unwrap().unwrap();
        let ex: Value = serde_json::from_str(&row.extra).unwrap();
        assert_eq!(ex["proxy"], json!(original_proxy), "sync-existing 不得改写原 extra.proxy");
        assert_eq!(ex["refresh_token"], json!("rt-ok"), "sync-existing 不得损坏凭据");
        assert_eq!(ex["egress_proxy_id"], json!("p-jp"));
        assert_eq!(ex["egress_lease_id"], json!("lease-1"));
        // F1:补登记不得给存量号补写会上线的时区字段。
        assert!(ex.get("timezone").is_none(), "sync-existing 不得补写 extra.timezone: {ex}");
        assert!(ex.get("codex_timezone").is_none(), "sync-existing 不得补写 codex_timezone: {ex}");

        // 第二次同步必须幂等（already_synced=1，不再新增租约）
        let (s, r2) = read_json(
            app.clone()
                .oneshot(req("POST", "/egress-pool/sync-existing", Some("{}")))
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(s, StatusCode::OK);
        assert_eq!(r2["synced"], json!(0));
        assert_eq!(r2["already_synced"], json!(1));
        assert_eq!(mock.lock().unwrap().acquire_requests.len(), 1);

        // 手动标污点代理透传
        let (s, taint_resp) = read_json(
            app.clone()
                .oneshot(req(
                    "POST",
                    "/egress-pool/proxies/p-jp/taint",
                    Some(r#"{"provider":"agy","severity":"soft","reason":"403_manual"}"#),
                ))
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(s, StatusCode::CREATED);
        assert_eq!(taint_resp["proxy_id"], json!("p-jp"));
        assert_eq!(mock.lock().unwrap().taint_requests.len(), 1);
    }

    #[tokio::test]
    async fn acquire_verifies_account_exclusivity_host_port_and_normalizes_socks5() {
        let (p_jp, _) = sample_proxy("p-jp", "198.51.100.10", 1080, "JP", "Asia/Tokyo", "isp");
        // M6: mock 返回 socks5://，签发落库必须自动规范化为 socks5h://
        let socks5_plain = "socks5://secret-user:super-pass-999@198.51.100.10:1080".to_string();
        let (url, mock) = spawn_mock_egress(MockEgressState {
            proxies: vec![(p_jp, socks5_plain)],
            ..Default::default()
        })
        .await;
        let cfg = EgressServiceConfig {
            url,
            token: "mock-caio-token".to_string(),
            consumer: "caio".to_string(),
            default_exclusivity: "exclusive_per_provider".to_string(),
            ..Default::default()
        };
        let (app, _, store) = app_and_state_with_config(Some(cfg));
        store.create_group("AGY", "", "").unwrap();

        // 1. M6: socks5:// -> socks5h:// 落库规范化
        let ok_body = json!({
            "account_id": "agy-socks5h",
            "group": "AGY",
            "provider": "agy",
            "egress": "pool:p-jp",
            "extra": { "refresh_token": "1//rt-s5" }
        })
        .to_string();
        let (s, b) = read_json(
            app.clone()
                .oneshot(req("POST", "/accounts", Some(&ok_body)))
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(s, StatusCode::CREATED, "socks5 normalize create failed: {b}");
        let row = store.get_account("agy-socks5h").unwrap().unwrap();
        let extra: Value = serde_json::from_str(&row.extra).unwrap();
        assert_eq!(
            extra["proxy"],
            json!("socks5h://secret-user:super-pass-999@198.51.100.10:1080")
        );

        // 2. H3: 返回错误 account_id 时拒绝认领，且不得盲目释放归属不明的远端租约
        mock.lock().unwrap().override_acquire_account_id = Some(Some("victim-other".to_string()));
        let wrong_acc = json!({
            "account_id": "agy-wrong-acc",
            "group": "AGY",
            "provider": "agy",
            "egress": "pool:p-jp",
            "extra": { "refresh_token": "1//rt-wa" }
        })
        .to_string();
        let (s, _) = read_json(
            app.clone()
                .oneshot(req("POST", "/accounts", Some(&wrong_acc)))
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(s, StatusCode::BAD_GATEWAY);
        assert!(store.get_account("agy-wrong-acc").unwrap().is_none());
        assert!(
            !mock
                .lock()
                .unwrap()
                .released_lease_ids
                .contains(&"lease-2".to_string()),
            "归属其他账号的租约不得被盲目 DELETE"
        );
        mock.lock().unwrap().override_acquire_account_id = None;

        // 3. H3: 返回代理地址 host:port 与 proxy.host:proxy.port 不一致时拒绝并回滚释放
        mock.lock().unwrap().override_acquire_proxy_url =
            Some("socks5h://u:p@192.0.2.99:9999".to_string());
        let wrong_hp = json!({
            "account_id": "agy-wrong-hp",
            "group": "AGY",
            "provider": "agy",
            "egress": "pool:p-jp",
            "extra": { "refresh_token": "1//rt-hp" }
        })
        .to_string();
        let (s, _) = read_json(
            app.clone()
                .oneshot(req("POST", "/accounts", Some(&wrong_hp)))
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(s, StatusCode::BAD_GATEWAY);
        assert!(mock
            .lock()
            .unwrap()
            .released_lease_ids
            .contains(&"lease-3".to_string()));
        mock.lock().unwrap().override_acquire_proxy_url = None;

        // 4. H3: 请求 exclusive_per_provider 但上游降级返回 shared 时拒绝并回滚释放
        mock.lock().unwrap().override_acquire_exclusivity = Some("shared".to_string());
        let downgraded = json!({
            "account_id": "agy-downgraded",
            "group": "AGY",
            "provider": "agy",
            "egress": "pool:p-jp",
            "extra": { "refresh_token": "1//rt-dg" }
        })
        .to_string();
        let (s, _) = read_json(
            app.clone()
                .oneshot(req("POST", "/accounts", Some(&downgraded)))
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(s, StatusCode::BAD_GATEWAY);
        assert!(mock
            .lock()
            .unwrap()
            .released_lease_ids
            .contains(&"lease-4".to_string()));
    }

    #[tokio::test]
    async fn sync_existing_skips_outbox_leases_and_checks_consumer_and_exclusivity() {
        let mut init = MockEgressState {
            proxies: vec![sample_proxy(
                "p-jp",
                "198.51.100.10",
                1080,
                "JP",
                "Asia/Tokyo",
                "isp",
            )],
            ..Default::default()
        };
        let make_lease = |id: &str, consumer: &str, account_id: &str, exclusivity: &str| PoolLeaseRecord {
            id: id.to_string(),
            proxy_id: "p-jp".to_string(),
            consumer: consumer.to_string(),
            provider: "agy".to_string(),
            account_id: Some(account_id.to_string()),
            exclusivity: exclusivity.to_string(),
            status: "active".to_string(),
            ttl_secs: None,
            created_at: "2026-12-14T00:00:00Z".to_string(),
            renewed_at: "2026-12-14T00:00:00Z".to_string(),
            expires_at: None,
            released_at: None,
        };
        init.leases.push(make_lease(
            "lease-in-outbox",
            "caio",
            "acc-outbox",
            "exclusive_per_provider",
        ));
        init.leases.push(make_lease(
            "lease-foreign",
            "other-service",
            "acc-foreign",
            "exclusive_per_provider",
        ));
        init.leases
            .push(make_lease("lease-weak", "caio", "acc-weak", "shared"));
        init.leases.push(make_lease(
            "lease-strong-ok",
            "caio",
            "acc-adopt",
            "exclusive_global",
        ));

        let (url, mock) = spawn_mock_egress(init).await;
        let cfg = EgressServiceConfig {
            url,
            token: "mock-caio-token".to_string(),
            consumer: "caio".to_string(),
            default_exclusivity: "exclusive_per_provider".to_string(),
            ..Default::default()
        };
        let (app, _, store) = app_and_state_with_config(Some(cfg));
        store.create_group("AGY", "", "").unwrap();

        // 将 lease-in-outbox 放进 SQLite 待释放队列（模拟先前换代理释放失败）
        store
            .enqueue_egress_pending_release_failed("lease-in-outbox", "prev_rebind", "500")
            .unwrap();

        let p_url = "http://u:p@198.51.100.10:1080";
        for acc in ["acc-outbox", "acc-foreign", "acc-weak", "acc-adopt"] {
            store
                .create_account(
                    acc,
                    "AGY",
                    "agy",
                    2,
                    &json!({ "refresh_token": format!("rt-{acc}"), "proxy": p_url }).to_string(),
                )
                .unwrap();
        }

        let (s, r) = read_json(
            app.oneshot(req("POST", "/egress-pool/sync-existing", Some("{}")))
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(s, StatusCode::OK, "sync failed: {r}");
        assert_eq!(r["adopted"], json!(1), "仅 acc-adopt 应认领兼容且非 outbox 租约: {r}");
        assert_eq!(r["synced"], json!(3), "outbox/跨 consumer/降级独占三者应重新签发: {r}");

        let get_lid = |acc: &str| {
            let row = store.get_account(acc).unwrap().unwrap();
            let ex: Value = serde_json::from_str(&row.extra).unwrap();
            ex["egress_lease_id"].as_str().unwrap().to_string()
        };
        assert_ne!(get_lid("acc-outbox"), "lease-in-outbox");
        assert_ne!(get_lid("acc-foreign"), "lease-foreign");
        assert_ne!(get_lid("acc-weak"), "lease-weak");
        assert_eq!(get_lid("acc-adopt"), "lease-strong-ok");
        assert_eq!(mock.lock().unwrap().acquire_requests.len(), 3);
    }

    #[tokio::test]
    async fn pagination_rejects_missing_total_and_drift_and_list_proxies_propagates_lease_error() {
        let (url, mock) = spawn_mock_egress(MockEgressState {
            proxies: vec![
                sample_proxy("p-1", "198.51.100.1", 1080, "JP", "Asia/Tokyo", "isp"),
                sample_proxy("p-2", "198.51.100.2", 1080, "US", "America/Los_Angeles", "isp"),
                sample_proxy("p-3", "198.51.100.3", 1080, "SG", "Asia/Singapore", "isp"),
            ],
            page_size: Some(1),
            ..Default::default()
        })
        .await;
        let (app, _) = app_with_mock_egress(Some(&url));

        // 1. M4: 代理分页缺少 total -> 502 fail-closed
        mock.lock().unwrap().omit_proxies_total = true;
        let (s, _) = read_json(
            app.clone()
                .oneshot(req("GET", "/egress-pool/proxies", None))
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(s, StatusCode::BAD_GATEWAY);
        mock.lock().unwrap().omit_proxies_total = false;

        // 2. M4: 分页中途 total 漂移（第 1 页 total=3，第 2 页 total=4）-> 502 fail-closed
        mock.lock().unwrap().drift_proxies_total_after_first_page = Some(4);
        let (s, _) = read_json(
            app.clone()
                .oneshot(req("GET", "/egress-pool/proxies", None))
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(s, StatusCode::BAD_GATEWAY);
        mock.lock().unwrap().drift_proxies_total_after_first_page = None;

        // 3. M4: 租约列表缺少 total -> 502 fail-closed
        mock.lock().unwrap().omit_leases_total = true;
        let (s, _) = read_json(
            app.clone()
                .oneshot(req("GET", "/egress-pool/proxies", None))
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(s, StatusCode::BAD_GATEWAY);
        mock.lock().unwrap().omit_leases_total = false;

        // 4. M5: /api/v1/leases 返回 500 -> GET /egress-pool/proxies 必须透传报错（502），绝不静默返回空占用
        mock.lock().unwrap().fail_leases_status = Some(StatusCode::INTERNAL_SERVER_ERROR);
        let (s, _) = read_json(
            app.clone()
                .oneshot(req("GET", "/egress-pool/proxies", None))
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(s, StatusCode::BAD_GATEWAY);
    }

    #[tokio::test]
    async fn patch_rebind_pokes_worker_sync_before_releasing_old_lease_and_rotates_token_via_merge() {
        let events = Arc::new(Mutex::new(Vec::<String>::new()));

        // 假 worker 记录 /sync 到达顺序
        let worker_events = events.clone();
        let worker_app = Router::new().route(
            "/sync",
            post(move || {
                let worker_events = worker_events.clone();
                async move {
                    worker_events.lock().unwrap().push("worker_sync".to_string());
                    Json(json!({ "ok": true }))
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let worker_addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, worker_app).await.unwrap();
        });
        let worker_cfg = gw_core::config::WorkerConfig {
            instance: 0,
            listen: worker_addr.to_string(),
            egress: gw_core::config::EgressConfig::Direct,
            account_group: "AGY".to_string(),
        };

        let (url, _mock) = spawn_mock_egress(MockEgressState {
            proxies: vec![
                sample_proxy("p-jp", "198.51.100.10", 1080, "JP", "Asia/Tokyo", "isp"),
                sample_proxy(
                    "p-us",
                    "203.0.113.20",
                    1080,
                    "US",
                    "America/Los_Angeles",
                    "residential",
                ),
            ],
            event_log: Some(events.clone()),
            ..Default::default()
        })
        .await;

        let store = Arc::new(SqliteStore::open_in_memory().unwrap());
        let mut sys = SystemConfig::default();
        sys.egress_service = EgressServiceConfig {
            url,
            token: "mock-caio-token".to_string(),
            consumer: "caio".to_string(),
            ..Default::default()
        };
        let client = EgressPoolClient::from_config(&sys.egress_service);
        let st = AdminState::new(
            Arc::new(TOKEN.to_string()),
            store.clone(),
            vec![worker_cfg],
            sys,
        )
        .with_egress_pool(client);
        let app = admin_api_router(st);
        store.create_group("AGY", "", "").unwrap();

        // 创建绑定 p-jp（lease-1）的账号
        let create_body = json!({
            "account_id": "agy-order",
            "group": "AGY",
            "provider": "agy",
            "egress": "pool:p-jp",
            "extra": { "refresh_token": "1//rt-initial" }
        })
        .to_string();
        let (s, _) = read_json(
            app.clone()
                .oneshot(req("POST", "/accounts", Some(&create_body)))
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(s, StatusCode::CREATED);

        // H7 后端验证：已绑定代理池的账号通过 extra_merge=true 仅轮换 refresh_token -> 200 OK 且保留租约
        let rotate_only = json!({
            "extra": { "refresh_token": "1//rt-rotated" },
            "extra_merge": true
        })
        .to_string();
        let (s, b) = read_json(
            app.clone()
                .oneshot(req("PATCH", "/accounts/agy-order", Some(&rotate_only)))
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(s, StatusCode::OK, "rotate via extra_merge failed: {b}");
        assert_eq!(b["egress_lease_id"], json!("lease-1"));

        // 清空事件日志，执行“同时轮换凭据 + 换绑到 p-us”
        events.lock().unwrap().clear();
        let rotate_and_rebind = json!({
            "extra": { "refresh_token": "1//rt-rotated-2" },
            "extra_merge": true,
            "egress_proxy_id": "p-us"
        })
        .to_string();
        let (s, b) = read_json(
            app.clone()
                .oneshot(req("PATCH", "/accounts/agy-order", Some(&rotate_and_rebind)))
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(s, StatusCode::OK, "rotate + rebind failed: {b}");
        assert_eq!(b["egress_proxy_id"], json!("p-us"));

        // H5 验证：worker /sync 必须严格先于旧租约 DELETE 到达
        let recorded = events.lock().unwrap().clone();
        let sync_idx = recorded
            .iter()
            .position(|e| e == "worker_sync")
            .expect("应触发 worker_sync");
        let del_idx = recorded
            .iter()
            .position(|e| e == "delete:lease-1")
            .expect("应释放旧租约 lease-1");
        assert!(
            sync_idx < del_idx,
            "必须先 poke_workers_sync 再释放旧租约，实际顺序: {recorded:?}"
        );
    }
}
