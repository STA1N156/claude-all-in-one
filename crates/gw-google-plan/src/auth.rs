//! Google AI Ultra 3P OAuth2 + PKCE + OIDC nonce + RFC 9449 DPoP 认证流。
//!
//! 生命周期：
//! 1. `build_authorize_url()` 生成随机临时端口 loopback 回调授权链接（用户浏览器同意后复制最终跳转 URL 回填）；
//! 2. `exchange_code()` 使用该号专属出口代理向 `oauth2.googleapis.com/token` 换取 token：
//!    - 生成（或原位续签时复用）一把独立 ES256 DPoP 密钥对，首跳用 `jti = base64url(SHA256(code))`；
//!    - 校验 `id_token`（`iss`/`aud`/`nonce`/`exp`）与 `scope`（必须含 `generative-language.peruserquota`）；
//!    - 换码成功后立刻执行 1 次 `refresh_token` 验证 DPoP 绑定并拿取初始 `dpop_nonce`（遇瞬时故障重试或保底保留步骤 1 有效 RT）；
//! 3. `refresh_account()` 由 CAIO Worker 单飞调用，处理最多 2 次 `use_dpop_nonce` / `invalid_dpop_proof` 重试。

use std::collections::{HashMap, VecDeque};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use gw_core::account::Account;
use gw_core::error::{RequestDelivery, UpstreamError, UpstreamErrorKind};
use parking_lot::Mutex;
use ring::rand::{SecureRandom, SystemRandom};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use crate::dpop::DpopKey;
use crate::error::parse_http_date_unix;
use crate::guard::ProtocolGuard;
use crate::profile::ClientProfile;

pub const DEFAULT_AUTHORIZE_URL: &str = "https://accounts.google.com/o/oauth2/v2/auth";
pub const DEFAULT_TOKEN_URL: &str = "https://oauth2.googleapis.com/token";
pub const REQUIRED_SCOPE: &str =
    "https://www.googleapis.com/auth/generative-language.peruserquota";
pub const OAUTH_SCOPES: &str =
    "openid email profile https://www.googleapis.com/auth/generative-language.peruserquota";
/// 回退用固定回调地址（兼容旧调用方与单测；生产 `oauth_start` 应调用 [`gen_random_redirect_uri`] 随机临时端口）。
pub const DEFAULT_REDIRECT_URI: &str = "http://127.0.0.1:18472/oauth2callback";
/// Google 3P 试点 Refresh Token 固定 7 天有效期（604,800 秒）。
pub const REFRESH_TOKEN_LIFETIME_SECS: i64 = 7 * 86_400;

const OAUTH_HTTP_TIMEOUT: Duration = Duration::from_secs(12);
/// OAuth 完整换码（步骤 1 换码 + 步骤 4 验活与瞬时重试）总时限，严格低于 admin 80s 交付超时（M4）。
const OAUTH_EXCHANGE_DEADLINE: Duration = Duration::from_secs(65);
const MIN_REQUEST_BUDGET: Duration = Duration::from_millis(50);
const MAX_OAUTH_BODY_BYTES: usize = 256 * 1024;
const MAX_NONCE_CACHE_ENTRIES: usize = 2048;

/// 计算 `dpop_key` 的短指纹（SHA-256 前 12 字节 base64url），用于隔离同账号原位续签后的 DPoP nonce。
pub fn dpop_key_fingerprint(dpop_key_b64: &str) -> String {
    let digest = Sha256::digest(dpop_key_b64.trim().as_bytes());
    URL_SAFE_NO_PAD.encode(&digest[..12])
}

/// 可选的 DPoP Nonce 持久化回调（由 `gw-app` 桥接到 `gw-store::AccountStore` 的 SQLite 表），
/// 用于避免重启/发版后全池同步撞 400 `use_dpop_nonce`。
pub trait NoncePersistence: Send + Sync {
    fn upsert(&self, account_id: &str, key_fp: &str, nonce: &str);
    fn delete(&self, account_id: &str, key_fp: &str);
}

struct NonceCacheInner {
    map: HashMap<(String, String), String>,
    /// LRU 序：队首最久未用，队尾最近使用。
    order: VecDeque<(String, String)>,
    max_entries: usize,
    persistence: Option<Arc<dyn NoncePersistence>>,
}

impl Default for NonceCacheInner {
    fn default() -> Self {
        Self {
            map: HashMap::new(),
            order: VecDeque::new(),
            max_entries: MAX_NONCE_CACHE_ENTRIES,
            persistence: None,
        }
    }
}

/// 有界 LRU `DPoP-Nonce` 缓存（按 `(account_id, dpop_key_fingerprint)` 隔离，
/// 支持换码阶段按 `("", key_fp)` 待定命名空间预写并在首次刷新自动晋升绑定，
/// 持久化写回按缓存变更顺序串行化，且支持按时间戳升序水合）。
#[derive(Default)]
pub struct NonceCache {
    /// 严格串行化缓存变更与持久化回调（加锁顺序恒为 `persist_lock -> inner -> unlock inner -> hook -> unlock persist_lock`），
    /// 彻底杜绝并发 `set`/`remove` 乱序回写导致已删除/过期 nonce 复活（M6）。
    persist_lock: Mutex<()>,
    inner: Mutex<NonceCacheInner>,
}

impl NonceCache {
    pub fn with_capacity(max_entries: usize) -> Self {
        Self {
            persist_lock: Mutex::new(()),
            inner: Mutex::new(NonceCacheInner {
                max_entries: max_entries.max(1),
                ..Default::default()
            }),
        }
    }

    pub fn set_persistence(&self, hook: Arc<dyn NoncePersistence>) {
        let _p = self.persist_lock.lock();
        self.inner.lock().persistence = Some(hook);
    }

    pub fn get(&self, account_id: &str, key_fp: &str) -> Option<String> {
        // 快路径：若无待晋升的 ("", key_fp) 预热条目，仅持 inner 锁读取并更新 LRU，零持久化锁竞争。
        {
            let mut inner = self.inner.lock();
            let has_pending_prewarm = !account_id.is_empty()
                && inner
                    .map
                    .contains_key(&(String::new(), key_fp.to_string()));
            if !has_pending_prewarm {
                let exact = (account_id.to_string(), key_fp.to_string());
                if let Some(val) = inner.map.get(&exact).cloned() {
                    touch_lru(&mut inner.order, &exact);
                    return Some(val);
                }
                return None;
            }
        }

        // 慢路径：检测到待晋升预热条目 ("", key_fp)，在 persist_lock 保护下原子晋升并串行落库。
        let _persist_guard = self.persist_lock.lock();
        let mut persist_promote: Option<(Arc<dyn NoncePersistence>, String)> = None;
        let result = {
            let mut inner = self.inner.lock();
            let prewarm_key = (String::new(), key_fp.to_string());
            if let Some(val) = inner.map.remove(&prewarm_key) {
                remove_from_lru(&mut inner.order, &prewarm_key);
                Self::insert_locked(&mut inner, account_id, key_fp, val.clone());
                if let Some(hook) = &inner.persistence {
                    persist_promote = Some((Arc::clone(hook), val.clone()));
                }
                Some(val)
            } else {
                let exact = (account_id.to_string(), key_fp.to_string());
                if let Some(val) = inner.map.get(&exact).cloned() {
                    touch_lru(&mut inner.order, &exact);
                    Some(val)
                } else {
                    None
                }
            }
        };
        if let Some((hook, nonce)) = persist_promote {
            hook.delete("", key_fp);
            hook.upsert(account_id, key_fp, &nonce);
        }
        result
    }

    /// 换码后仅在待定指纹命名空间 `("", key_fp)` 预写 nonce（M7）：
    /// - 绝不在 admin 绑定/续签 CAS 事务提交前提前改写或删除线上既有 `account_id` 的 DB nonce 行；
    /// - 绑定/续签成功后的首次 `get(account_id, key_fp)` 会优先晋升并覆盖旧 nonce（包括 7 天原位续签复用同 `key_fp`）。
    pub fn set_for_key_fp(&self, key_fp: &str, nonce: String) {
        self.set("", key_fp, nonce);
    }

    pub fn set(&self, account_id: &str, key_fp: &str, nonce: String) {
        let trimmed = nonce.trim();
        let fp_trimmed = key_fp.trim();
        if trimmed.is_empty() || fp_trimmed.is_empty() {
            return;
        }
        let clean_nonce = trimmed.to_string();
        let _persist_guard = self.persist_lock.lock();
        let (hook, removed_prewarm) = {
            let mut inner = self.inner.lock();
            let had_prewarm = !account_id.is_empty()
                && inner
                    .map
                    .contains_key(&(String::new(), fp_trimmed.to_string()));
            Self::insert_locked(&mut inner, account_id, fp_trimmed, clean_nonce.clone());
            (inner.persistence.clone(), had_prewarm)
        };
        if let Some(h) = hook {
            if removed_prewarm {
                h.delete("", fp_trimmed);
            }
            h.upsert(account_id, fp_trimmed, &clean_nonce);
        }
    }

    pub fn remove(&self, account_id: &str, key_fp: &str) {
        let _persist_guard = self.persist_lock.lock();
        let hook = {
            let mut inner = self.inner.lock();
            let exact = (account_id.to_string(), key_fp.to_string());
            inner.map.remove(&exact);
            remove_from_lru(&mut inner.order, &exact);
            if !account_id.is_empty() {
                let prewarm = (String::new(), key_fp.to_string());
                inner.map.remove(&prewarm);
                remove_from_lru(&mut inner.order, &prewarm);
            }
            inner.persistence.clone()
        };
        if let Some(h) = hook {
            h.delete(account_id, key_fp);
            // M6: 同步清理 DB 中可能残留的 ("", key_fp) 预热行，防重启后复活已淘汰 nonce
            if !account_id.is_empty() {
                h.delete("", key_fp);
            }
        }
    }

    /// 导出当前缓存全部 `(account_id, key_fp, nonce)` 快照（供持久化或诊断）。
    pub fn export_nonces(&self) -> Vec<(String, String, String)> {
        let inner = self.inner.lock();
        inner
            .order
            .iter()
            .filter_map(|k| {
                inner
                    .map
                    .get(k)
                    .map(|n| (k.0.clone(), k.1.clone(), n.clone()))
            })
            .collect()
    }

    /// 启动期批量水合持久化 nonce（受 LRU 容量上限约束，按输入顺序插入，最晚插入者位于 MRU 端，不回写 persistence hook）。
    pub fn import_nonces(&self, entries: impl IntoIterator<Item = (String, String, String)>) {
        let mut inner = self.inner.lock();
        for (aid, fp, nonce) in entries {
            let n = nonce.trim();
            if n.is_empty() || fp.trim().is_empty() {
                continue;
            }
            Self::insert_locked(&mut inner, &aid, &fp, n.to_string());
        }
    }

    /// 启动期直接从 `gw_core::store::DpopNonceRow` 批量水合持久化 nonce（M5）：
    /// 始终按 `updated_at` 升序（最旧先插、最新留在 MRU 端）水合，无论调用方传入 ASC 还是 DESC 都优先保留最新记录。
    pub fn import_nonce_rows(&self, rows: impl IntoIterator<Item = gw_core::store::DpopNonceRow>) {
        let mut sorted: Vec<gw_core::store::DpopNonceRow> = rows.into_iter().collect();
        sorted.sort_by_key(|r| r.updated_at);
        self.import_nonces(
            sorted
                .into_iter()
                .map(|r| (r.account_id, r.key_fp, r.nonce)),
        );
    }

    fn insert_locked(inner: &mut NonceCacheInner, account_id: &str, key_fp: &str, nonce: String) {
        if !account_id.is_empty() {
            // 同账号换钥后自动清理旧 key_fp 的过期 nonce
            let stale_keys: Vec<(String, String)> = inner
                .map
                .keys()
                .filter(|(aid, fp)| {
                    (aid == account_id && fp != key_fp) || (aid.is_empty() && fp == key_fp)
                })
                .cloned()
                .collect();
            for stale in stale_keys {
                inner.map.remove(&stale);
                remove_from_lru(&mut inner.order, &stale);
            }
        }
        let key = (account_id.to_string(), key_fp.to_string());
        if inner.map.contains_key(&key) {
            inner.map.insert(key.clone(), nonce);
            touch_lru(&mut inner.order, &key);
            return;
        }
        while inner.map.len() >= inner.max_entries {
            let Some(oldest) = inner.order.pop_front() else {
                break;
            };
            inner.map.remove(&oldest);
        }
        inner.order.push_back(key.clone());
        inner.map.insert(key, nonce);
    }

    #[cfg(test)]
    pub(crate) fn len(&self) -> usize {
        self.inner.lock().map.len()
    }
}

fn touch_lru(order: &mut VecDeque<(String, String)>, key: &(String, String)) {
    if let Some(pos) = order.iter().position(|k| k == key) {
        if pos + 1 < order.len() {
            if let Some(k) = order.remove(pos) {
                order.push_back(k);
            }
        }
    }
}

fn remove_from_lru(order: &mut VecDeque<(String, String)>, key: &(String, String)) {
    if let Some(pos) = order.iter().position(|k| k == key) {
        order.remove(pos);
    }
}

/// 生成 32 字节真 CSPRNG base64url 随机串（零 RFC 4122 UUIDv4 位掩码水印）。
fn random_b64url_32() -> String {
    let mut bytes = [0u8; 32];
    SystemRandom::new()
        .fill(&mut bytes)
        .expect("OS CSPRNG unavailable");
    URL_SAFE_NO_PAD.encode(bytes)
}

/// 生成随机临时 loopback 回调地址（RFC 8252 §7.3，端口区间 `49152..=65535`，零静态端口 `18472` 聚类特征）。
pub fn gen_random_redirect_uri() -> String {
    let mut buf = [0u8; 2];
    SystemRandom::new()
        .fill(&mut buf)
        .expect("OS CSPRNG unavailable");
    let span: u16 = 65535 - 49152 + 1; // 16384，整除 65536 无取模偏差
    let port = 49152 + (u16::from_be_bytes(buf) % span);
    format!("http://127.0.0.1:{port}/oauth2callback")
}

/// 生成 PKCE `(verifier, challenge)`。
pub fn gen_pkce() -> (String, String) {
    let verifier = random_b64url_32();
    let challenge = URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()));
    (verifier, challenge)
}

pub fn gen_state() -> String {
    random_b64url_32()
}

pub fn gen_nonce() -> String {
    random_b64url_32()
}

/// 构造 Google AI Ultra OAuth 授权链接。
pub fn build_authorize_url(
    profile: &ClientProfile,
    challenge: &str,
    state: &str,
    nonce: &str,
    redirect_uri: &str,
    force_consent: bool,
) -> String {
    let mut url = reqwest::Url::parse(DEFAULT_AUTHORIZE_URL).expect("const URL valid");
    {
        let mut q = url.query_pairs_mut();
        q.append_pair("client_id", &profile.client_id)
            .append_pair("redirect_uri", redirect_uri)
            .append_pair("response_type", "code")
            .append_pair("scope", OAUTH_SCOPES)
            .append_pair("access_type", "offline")
            .append_pair("code_challenge", challenge)
            .append_pair("code_challenge_method", "S256")
            .append_pair("state", state)
            .append_pair("nonce", nonce);
        if force_consent {
            q.append_pair("prompt", "consent");
        }
    }
    url.to_string()
}

/// 解析用户粘贴的回调内容：支持完整回调 URL（`http://127.0.0.1:.../oauth2callback?code=...&state=...`）
/// 或纯 `code` / `code#state`。
///
/// 对 `http://` / `https://` URL 执行严格解析：若含 `error` 或缺少 `code` 立即返回 `Err`，
/// 绝不回落把整条 URL 当作 `code`。
pub fn parse_pasted_callback(pasted: &str) -> Result<(String, Option<String>), String> {
    let s = pasted.trim();
    if s.is_empty() {
        return Err("code 为空".to_string());
    }
    let has_http_scheme = s
        .get(..7)
        .is_some_and(|p| p.eq_ignore_ascii_case("http://"))
        || s.get(..8)
            .is_some_and(|p| p.eq_ignore_ascii_case("https://"));
    if has_http_scheme {
        let url = reqwest::Url::parse(s).map_err(|_| "回调 URL 格式无效".to_string())?;
        let mut code: Option<String> = None;
        let mut state: Option<String> = None;
        let mut err = None;
        let mut err_desc = None;
        for (k, v) in url.query_pairs() {
            let trimmed = v.trim();
            match k.as_ref() {
                "code" if !trimmed.is_empty() => {
                    if code.is_some() {
                        return Err("回调 URL 包含重复的 code 参数".to_string());
                    }
                    code = Some(trimmed.to_string());
                }
                "state" if !trimmed.is_empty() => {
                    if state.is_some() {
                        return Err("回调 URL 包含重复的 state 参数".to_string());
                    }
                    state = Some(trimmed.to_string());
                }
                "error" if !trimmed.is_empty() => err = Some(trimmed.to_string()),
                "error_description" if !trimmed.is_empty() => {
                    err_desc = Some(trimmed.to_string());
                }
                _ => {}
            }
        }
        if let Some(e) = err {
            return match err_desc {
                Some(desc) => Err(format!("OAuth 授权失败: {e} ({desc})")),
                None => Err(format!("OAuth 授权失败: {e}")),
            };
        }
        let Some(code) = code else {
            return Err("回调 URL 缺少 code 参数".to_string());
        };
        if code.chars().any(|c| c.is_control()) {
            return Err("回调 code 包含非法控制字符".to_string());
        }
        if state
            .as_deref()
            .is_some_and(|st| st.chars().any(|c| c.is_control()))
        {
            return Err("回调 state 包含非法控制字符".to_string());
        }
        return Ok((code, state));
    }
    let (code, state) = match s.split_once('#') {
        Some((code, state)) => {
            let code = code.trim();
            if code.is_empty() {
                return Err("code 为空".to_string());
            }
            let state = Some(state.trim().to_string()).filter(|x| !x.is_empty());
            (code.to_string(), state)
        }
        None => (s.to_string(), None),
    };
    if code.chars().any(|c| c.is_control()) {
        return Err("回调 code 包含非法控制字符".to_string());
    }
    if state
        .as_deref()
        .is_some_and(|st| st.chars().any(|c| c.is_control()))
    {
        return Err("回调 state 包含非法控制字符".to_string());
    }
    Ok((code, state))
}

/// 有界读取 OAuth HTTP 响应体（上限 [`MAX_OAUTH_BODY_BYTES`] = 256 KiB），
/// 严格区分「网络流读取失败」与「JSON 解析失败」。
async fn read_bounded_oauth_body(
    mut resp: reqwest::Response,
    is_success: bool,
    delivery: RequestDelivery,
) -> Result<String, UpstreamError> {
    let decode_err = |msg: String| {
        UpstreamError::new(UpstreamErrorKind::ServerError, msg).with_delivery(delivery)
    };
    // 按 content-encoding 增量解压(M1:reqwest 不再自动解压);上限按**解压后**字节计,防压缩炸弹。
    let mut decoder = crate::compression::BodyDecoder::from_headers(resp.headers())
        .map_err(|e| decode_err(format!("OAuth 响应 {e}")))?;
    let mut buf = Vec::new();
    let mut truncated = false;
    while let Some(chunk) = resp.chunk().await.map_err(|e| {
        UpstreamError::new(
            UpstreamErrorKind::Network,
            format!("OAuth 响应体读取失败: {e}"),
        )
        .with_delivery(delivery)
    })? {
        let plain = decoder
            .push(&chunk)
            .map_err(|e| decode_err(format!("OAuth 响应体解压失败: {e}")))?;
        if append_bounded(&mut buf, &plain, is_success, delivery)? {
            truncated = true;
            break;
        }
    }
    if !truncated {
        let rest = decoder
            .finish()
            .map_err(|e| decode_err(format!("OAuth 响应体解压失败: {e}")))?;
        append_bounded(&mut buf, &rest, is_success, delivery)?;
    }
    Ok(String::from_utf8_lossy(&buf).into_owned())
}

/// 追加明文并守 [`MAX_OAUTH_BODY_BYTES`]:成功响应超限报错,错误响应截断保留前缀。返回是否已截断。
fn append_bounded(
    buf: &mut Vec<u8>,
    plain: &[u8],
    is_success: bool,
    delivery: RequestDelivery,
) -> Result<bool, UpstreamError> {
    if buf.len().saturating_add(plain.len()) > MAX_OAUTH_BODY_BYTES {
        if is_success {
            return Err(UpstreamError::new(
                UpstreamErrorKind::ServerError,
                format!("OAuth 响应体超过 {MAX_OAUTH_BODY_BYTES} 字节上限"),
            )
            .with_delivery(delivery));
        }
        let remain = MAX_OAUTH_BODY_BYTES.saturating_sub(buf.len());
        buf.extend_from_slice(&plain[..remain]);
        return Ok(true);
    }
    buf.extend_from_slice(plain);
    Ok(false)
}

/// `exchange_code` 成功后返回给 admin 落库的完整凭据 JSON 对象。
pub struct ExchangeParams<'a> {
    pub token_url: &'a str,
    pub profile: &'a ClientProfile,
    pub redirect_uri: &'a str,
    pub code: &'a str,
    pub verifier: &'a str,
    pub expected_nonce: Option<&'a str>,
    /// 可选复用既有 ES256 DPoP 私钥（PKCS#8 base64），供 7 天原位续签保留设备密钥指纹。
    pub existing_dpop_key: Option<&'a str>,
}

/// 用 authorization code 换取 token set + DPoP 密钥对，并立即补跑一次 refresh 验证 DPoP 绑定。
pub async fn exchange_code(
    http: &reqwest::Client,
    params: ExchangeParams<'_>,
) -> Result<(Value, Option<String>), UpstreamError> {
    exchange_code_with_guard(http, params, None).await
}

fn remaining_request_timeout(
    deadline: Option<Instant>,
    per_req_cap: Duration,
    delivery: RequestDelivery,
) -> Result<Duration, UpstreamError> {
    let Some(dl) = deadline else {
        return Ok(per_req_cap);
    };
    let rem = dl.saturating_duration_since(Instant::now());
    if rem < MIN_REQUEST_BUDGET {
        return Err(
            UpstreamError::new(UpstreamErrorKind::Network, "OAuth 换码超出总时限预算")
                .with_delivery(delivery),
        );
    }
    Ok(rem.min(per_req_cap))
}

/// 判定步骤 4 验活失败是否属于可安全降级保留步骤 1 RT 的纯瞬时上游/传输故障（H7）：
/// 仅限网络故障、429 限流、Overloaded 及真正的 5xx（绝不把 400 `invalid_request` / `use_dpop_nonce` 当成瞬时成功！）。
fn is_step4_transient_error(e: &UpstreamError) -> bool {
    match e.kind {
        UpstreamErrorKind::Network
        | UpstreamErrorKind::Overloaded
        | UpstreamErrorKind::RateLimited => true,
        UpstreamErrorKind::ServerError => e.status_code.is_some_and(|s| s >= 500),
        _ => false,
    }
}

/// 同 [`exchange_code`]，但在提供 [`ProtocolGuard`] 时同步检查 OAuth 漂移信号。
pub async fn exchange_code_with_guard(
    http: &reqwest::Client,
    params: ExchangeParams<'_>,
    guard: Option<&ProtocolGuard>,
) -> Result<(Value, Option<String>), UpstreamError> {
    exchange_code_with_guard_and_deadline(http, params, guard, OAUTH_EXCHANGE_DEADLINE).await
}

async fn exchange_code_with_guard_and_deadline(
    http: &reqwest::Client,
    params: ExchangeParams<'_>,
    guard: Option<&ProtocolGuard>,
    overall_deadline: Duration,
) -> Result<(Value, Option<String>), UpstreamError> {
    if let Some(g) = guard {
        g.check_before_send()?;
    }
    let deadline = Instant::now() + overall_deadline;
    let (dpop_key_b64, dpop_key) = match params
        .existing_dpop_key
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        Some(existing) => {
            let key = DpopKey::from_pkcs8_b64(existing).map_err(|e| {
                UpstreamError::bad_request(format!("复用既有 dpop_key 无效: {e}"))
                    .with_delivery(RequestDelivery::NotSubmitted)
            })?;
            (existing.to_string(), key)
        }
        None => DpopKey::generate().map_err(|e| {
            UpstreamError::new(UpstreamErrorKind::Other, format!("生成 DPoP 密钥失败: {e}"))
                .with_delivery(RequestDelivery::NotSubmitted)
        })?,
    };

    // 1. authorization_code 交换（首跳严禁带 nonce，jti 必须为 base64url(SHA256(code))）
    let mut iat_override: Option<i64> = None;
    let mut exchange_nonce: Option<String> = None;
    let mut exchange_body = Value::Null;
    let mut code_sent = false;
    for attempt in 0..3u8 {
        let req_timeout = remaining_request_timeout(
            Some(deadline),
            OAUTH_HTTP_TIMEOUT,
            if code_sent {
                RequestDelivery::Submitted
            } else {
                RequestDelivery::NotSubmitted
            },
        )?;
        let iat = iat_override.unwrap_or_else(now_unix);
        let jti = DpopKey::code_jti(params.code);
        let dpop = dpop_key
            .sign_proof("POST", params.token_url, &jti, iat, exchange_nonce.as_deref())
            .map_err(|e| {
                UpstreamError::new(UpstreamErrorKind::Other, e.to_string()).with_delivery(
                    if code_sent {
                        RequestDelivery::Submitted
                    } else {
                        RequestDelivery::NotSubmitted
                    },
                )
            })?;

        let form = [
            ("grant_type", "authorization_code"),
            ("code", params.code),
            ("code_verifier", params.verifier),
            ("redirect_uri", params.redirect_uri),
            ("client_id", params.profile.client_id.as_str()),
            ("client_secret", params.profile.client_secret.as_str()),
        ];
        code_sent = true;
        let resp = http
            .post(params.token_url)
            .timeout(req_timeout)
            .header("Accept", "application/json")
            .header("User-Agent", params.profile.user_agent.as_str())
            .header("DPoP", dpop)
            .form(&form)
            .header(
                reqwest::header::ACCEPT_ENCODING,
                crate::compression::ACCEPT_ENCODING_VALUE,
            )
            .send()
            .await
            .map_err(|e| {
                UpstreamError::new(UpstreamErrorKind::Network, format!("OAuth 换码网络失败: {e}"))
                    .with_delivery(RequestDelivery::Unknown)
            })?;

        let status = resp.status().as_u16();
        let is_success = (200..300).contains(&status);
        let hdr_nonce = header_str(resp.headers(), "dpop-nonce");
        let hdr_date = header_str(resp.headers(), "date");
        let text = read_bounded_oauth_body(resp, is_success, RequestDelivery::Submitted).await?;

        if is_success {
            let json_val: Value = serde_json::from_str(&text).map_err(|e| {
                UpstreamError::new(
                    UpstreamErrorKind::ServerError,
                    format!("OAuth 换码响应 JSON 解析失败: {e}"),
                )
                .with_status(status)
                .with_delivery(RequestDelivery::Submitted)
            })?;
            if let Some(g) = guard {
                g.inspect_oauth_token_type(json_val.get("token_type").and_then(Value::as_str))
                    .map_err(|e| e.with_delivery(RequestDelivery::Submitted))?;
            }
            if let Some(n) = hdr_nonce {
                exchange_nonce = Some(n);
            }
            exchange_body = json_val;
            break;
        }
        let json_val: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
        let err_code = json_val.get("error").and_then(Value::as_str).unwrap_or("");
        if attempt < 2 && err_code == "use_dpop_nonce" {
            if let Some(n) = hdr_nonce {
                exchange_nonce = Some(n);
                continue;
            }
        }
        if attempt < 2 && err_code == "invalid_dpop_proof" && iat_override.is_none() {
            if let Some(ts) = hdr_date.as_deref().and_then(parse_http_date_unix) {
                if let Some(n) = hdr_nonce {
                    exchange_nonce = Some(n);
                }
                iat_override = Some(ts);
                continue;
            }
        }
        if let Some(g) = guard {
            if let Some(guard_err) =
                g.inspect_oauth_refresh_error(status, err_code, params.profile.is_default_client())
            {
                return Err(guard_err.with_delivery(RequestDelivery::Submitted));
            }
        }
        return Err(
            oauth_failure_error(status, &json_val, &text, false)
                .with_delivery(RequestDelivery::Submitted),
        );
    }

    let refresh_token = exchange_body
        .get("refresh_token")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            UpstreamError::bad_request(
                "Google 未返回 refresh_token（请使用强制同意重新授权）",
            )
            .with_delivery(RequestDelivery::Submitted)
        })?
        .to_string();
    let step1_access = exchange_body
        .get("access_token")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let step1_expires_in = exchange_body
        .get("expires_in")
        .and_then(Value::as_i64)
        .unwrap_or(3600);

    // 2. 校验 scope 必须包含 generative-language.peruserquota
    let granted_scope = exchange_body
        .get("scope")
        .and_then(Value::as_str)
        .unwrap_or("");
    if !granted_scope
        .split_whitespace()
        .any(|s| s == REQUIRED_SCOPE)
    {
        return Err(UpstreamError::bad_request(
            "授权范围缺少 generative-language.peruserquota，请重新勾选权限",
        )
        .with_delivery(RequestDelivery::Submitted));
    }

    // 3. 校验 id_token（iss / aud / nonce / exp）并提取 email / sub
    let id_token = exchange_body
        .get("id_token")
        .and_then(Value::as_str)
        .ok_or_else(|| {
            UpstreamError::bad_request("OAuth 响应缺少 id_token")
                .with_delivery(RequestDelivery::Submitted)
        })?;
    let (email, sub) = verify_id_token_claims(
        id_token,
        &params.profile.client_id,
        params.expected_nonce,
    )
    .map_err(|e| e.with_delivery(RequestDelivery::Submitted))?;

    // 4. 立刻补跑一次 refresh_token（对齐 OpenCode v2.5.1）：校验 DPoP 绑定并复用第 1 步返回的 dpop_nonce。
    // 注意（H8 / H7 / M4）：
    // - 步骤 1 已消耗一次性 authorization code 并铸造有效 RT；
    // - 全流程受 `deadline`（默认 65s < admin 80s 超时）约束，避免超时导致步骤 1 RT 丢失；
    // - 仅当步骤 4 遇纯瞬时故障（Network / Overloaded / 429 / 真正 5xx）时才重试或降级保留步骤 1 凭据，
    //   确定性 4xx（如 400 invalid_request / use_dpop_nonce 耗尽）、GuardBlocked、TokenInvalid 必须原样返回 Err。
    let step4_res = match refresh_with_dpop_with_guard_and_deadline(
        http,
        params.token_url,
        params.profile,
        &refresh_token,
        &dpop_key,
        exchange_nonce.clone(),
        guard,
        Some(deadline),
    )
    .await
    {
        Ok(r) => Ok(r),
        Err(first_err) if is_step4_transient_error(&first_err) => {
            let delay = if cfg!(test) {
                Duration::from_millis(30)
            } else {
                Duration::from_millis(500)
            };
            let rem = deadline.saturating_duration_since(Instant::now());
            if rem > delay + MIN_REQUEST_BUDGET {
                tracing::warn!(
                    kind = ?first_err.kind,
                    error = %first_err,
                    "google-plan OAuth step-4 验活遇瞬时错误，短暂退避后重试 1 次"
                );
                tokio::time::sleep(delay).await;
                refresh_with_dpop_with_guard_and_deadline(
                    http,
                    params.token_url,
                    params.profile,
                    &refresh_token,
                    &dpop_key,
                    exchange_nonce.clone(),
                    guard,
                    Some(deadline),
                )
                .await
            } else {
                Err(first_err)
            }
        }
        Err(e) => Err(e),
    };

    let (final_access, final_refresh, final_expires_in, final_nonce) = match step4_res {
        Ok(refreshed) => (
            refreshed.access_token,
            refreshed.refresh_token.unwrap_or(refresh_token),
            refreshed.expires_in,
            refreshed.dpop_nonce,
        ),
        Err(e) if is_step4_transient_error(&e) => {
            tracing::warn!(
                kind = ?e.kind,
                error = %e,
                "google-plan OAuth step-4 验活遇瞬时故障或超出预算，保留 step-1 已铸造的有效 refresh_token 与 dpop_key"
            );
            (
                step1_access.unwrap_or_default(),
                refresh_token,
                step1_expires_in,
                exchange_nonce,
            )
        }
        Err(e) => return Err(e.with_delivery(RequestDelivery::Submitted)),
    };

    let now = now_unix();
    let expires_at = format_rfc3339_z(now.saturating_add(final_expires_in.max(60)));
    let auth_issued_at = format_rfc3339_z(now);

    let mut map = serde_json::Map::new();
    if !final_access.is_empty() {
        map.insert("access_token".into(), json!(final_access));
        map.insert("expires_at".into(), json!(expires_at));
    }
    map.insert("refresh_token".into(), json!(final_refresh));
    map.insert("dpop_key".into(), json!(dpop_key_b64));
    map.insert("client_profile".into(), json!(params.profile.id));
    map.insert("auth_issued_at".into(), json!(auth_issued_at));
    if let Some(e) = email {
        map.insert("email".into(), json!(e));
    }
    map.insert("sub".into(), json!(sub));

    Ok((Value::Object(map), final_nonce))
}

pub struct RefreshResult {
    pub access_token: String,
    pub refresh_token: Option<String>,
    pub expires_in: i64,
    pub dpop_nonce: Option<String>,
}

/// 刷新已有账号的 access_token（由 Worker 单飞锁调用）。
pub async fn refresh_account(
    http: &reqwest::Client,
    token_url: &str,
    account: &Account,
    nonces: &NonceCache,
) -> Result<Account, UpstreamError> {
    refresh_account_with_guard(http, token_url, account, nonces, None).await
}

/// 同 [`refresh_account`]，但在提供 [`ProtocolGuard`] 时执行发包前守卫与 OAuth 漂移检测。
pub async fn refresh_account_with_guard(
    http: &reqwest::Client,
    token_url: &str,
    account: &Account,
    nonces: &NonceCache,
    guard: Option<&ProtocolGuard>,
) -> Result<Account, UpstreamError> {
    if let Some(g) = guard {
        g.check_before_send()?;
    }
    let refresh_token = account
        .extra_str("refresh_token")
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            UpstreamError::new(
                UpstreamErrorKind::TokenInvalid,
                "账号缺少 refresh_token，请在 /admin 重新授权",
            )
        })?;
    let dpop_key_b64 = account
        .extra_str("dpop_key")
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            UpstreamError::new(
                UpstreamErrorKind::TokenInvalid,
                "账号缺少 dpop_key，请在 /admin 重新授权",
            )
        })?;
    let dpop_key = DpopKey::from_pkcs8_b64(dpop_key_b64).map_err(|e| {
        UpstreamError::new(
            UpstreamErrorKind::TokenInvalid,
            format!("解析 dpop_key 失败: {e}"),
        )
    })?;

    let profile = ClientProfile::try_for_account(account).map_err(|e| {
        UpstreamError::new(UpstreamErrorKind::Other, e)
            .with_delivery(RequestDelivery::NotSubmitted)
    })?;
    let key_fp = dpop_key_fingerprint(dpop_key_b64);
    let initial_nonce = nonces.get(&account.account_id, &key_fp);
    let res = match refresh_with_dpop_with_guard(
        http,
        token_url,
        &profile,
        refresh_token,
        &dpop_key,
        initial_nonce,
        guard,
    )
    .await
    {
        Ok(r) => r,
        Err(e) => {
            if e.message.contains("invalid_dpop_proof")
                || e.message.contains("use_dpop_nonce")
                || e.message.contains("DPoP 刷新重试耗尽")
            {
                nonces.remove(&account.account_id, &key_fp);
            }
            return Err(e);
        }
    };

    if let Some(n) = res.dpop_nonce {
        nonces.set(&account.account_id, &key_fp, n);
    }

    let now = now_unix();
    let mut updated = account.clone();
    updated
        .extra
        .insert("access_token".into(), json!(res.access_token));
    if let Some(rt) = res.refresh_token {
        updated.extra.insert("refresh_token".into(), json!(rt));
    }
    updated.extra.insert(
        "expires_at".into(),
        json!(format_rfc3339_z(now.saturating_add(res.expires_in.max(60)))),
    );
    Ok(updated)
}

/// DPoP 刷新核心（最多 2 次重试：`use_dpop_nonce` 更新 nonce，`invalid_dpop_proof` 同步 HTTP `Date`）。
pub async fn refresh_with_dpop(
    http: &reqwest::Client,
    token_url: &str,
    profile: &ClientProfile,
    refresh_token: &str,
    dpop_key: &DpopKey,
    initial_nonce: Option<String>,
) -> Result<RefreshResult, UpstreamError> {
    refresh_with_dpop_with_guard(
        http,
        token_url,
        profile,
        refresh_token,
        dpop_key,
        initial_nonce,
        None,
    )
    .await
}

/// 同 [`refresh_with_dpop`]，但在提供 [`ProtocolGuard`] 时检测 `token_type` 与 `invalid_client` 漂移。
pub async fn refresh_with_dpop_with_guard(
    http: &reqwest::Client,
    token_url: &str,
    profile: &ClientProfile,
    refresh_token: &str,
    dpop_key: &DpopKey,
    initial_nonce: Option<String>,
    guard: Option<&ProtocolGuard>,
) -> Result<RefreshResult, UpstreamError> {
    refresh_with_dpop_with_guard_and_deadline(
        http,
        token_url,
        profile,
        refresh_token,
        dpop_key,
        initial_nonce,
        guard,
        None,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn refresh_with_dpop_with_guard_and_deadline(
    http: &reqwest::Client,
    token_url: &str,
    profile: &ClientProfile,
    refresh_token: &str,
    dpop_key: &DpopKey,
    initial_nonce: Option<String>,
    guard: Option<&ProtocolGuard>,
    deadline: Option<Instant>,
) -> Result<RefreshResult, UpstreamError> {
    if let Some(g) = guard {
        g.check_before_send()?;
    }
    let mut nonce = initial_nonce;
    let mut iat_override: Option<i64> = None;

    for attempt in 0..3u8 {
        let req_timeout =
            remaining_request_timeout(deadline, OAUTH_HTTP_TIMEOUT, RequestDelivery::Unknown)?;
        let iat = iat_override.unwrap_or_else(now_unix);
        let jti = DpopKey::random_jti();
        let dpop = dpop_key
            .sign_proof("POST", token_url, &jti, iat, nonce.as_deref())
            .map_err(|e| UpstreamError::new(UpstreamErrorKind::Other, e.to_string()))?;

        let form = [
            ("grant_type", "refresh_token"),
            ("refresh_token", refresh_token),
            ("client_id", profile.client_id.as_str()),
            ("client_secret", profile.client_secret.as_str()),
        ];

        let resp = http
            .post(token_url)
            .timeout(req_timeout)
            .header("Accept", "application/json")
            .header("User-Agent", profile.user_agent.as_str())
            .header("DPoP", dpop)
            .form(&form)
            .header(
                reqwest::header::ACCEPT_ENCODING,
                crate::compression::ACCEPT_ENCODING_VALUE,
            )
            .send()
            .await
            .map_err(|e| {
                UpstreamError::new(UpstreamErrorKind::Network, format!("OAuth 刷新网络失败: {e}"))
            })?;

        let status = resp.status().as_u16();
        let is_success = (200..300).contains(&status);
        let hdr_nonce = header_str(resp.headers(), "dpop-nonce");
        let hdr_date = header_str(resp.headers(), "date");
        let text = read_bounded_oauth_body(resp, is_success, RequestDelivery::Unknown).await?;

        if is_success {
            let json_val: Value = serde_json::from_str(&text).map_err(|e| {
                UpstreamError::new(
                    UpstreamErrorKind::ServerError,
                    format!("OAuth 刷新响应 JSON 解析失败: {e}"),
                )
                .with_status(status)
            })?;
            if let Some(g) = guard {
                g.inspect_oauth_token_type(json_val.get("token_type").and_then(Value::as_str))?;
            }
            let access_token = json_val
                .get("access_token")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| {
                    UpstreamError::new(
                        UpstreamErrorKind::ServerError,
                        "OAuth 刷新成功但缺少 access_token",
                    )
                    .with_status(status)
                })?
                .to_string();
            let new_rt = json_val
                .get("refresh_token")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string);
            let expires_in = json_val
                .get("expires_in")
                .and_then(Value::as_i64)
                .unwrap_or(3600);
            return Ok(RefreshResult {
                access_token,
                refresh_token: new_rt,
                expires_in,
                dpop_nonce: hdr_nonce.or(nonce),
            });
        }

        let json_val: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
        let err_code = json_val.get("error").and_then(Value::as_str).unwrap_or("");
        if attempt < 2 && err_code == "use_dpop_nonce" {
            if let Some(n) = hdr_nonce {
                nonce = Some(n);
                continue;
            }
        }
        if attempt < 2 && err_code == "invalid_dpop_proof" && iat_override.is_none() {
            if let Some(ts) = hdr_date.as_deref().and_then(parse_http_date_unix) {
                // 仅当响应明确返回新 DPoP-Nonce 时覆盖；绝不因 400 缺头而清空既有有效缓存 nonce（M4.2）
                if let Some(n) = hdr_nonce {
                    nonce = Some(n);
                }
                iat_override = Some(ts);
                continue;
            }
        }
        if let Some(g) = guard {
            if let Some(guard_err) =
                g.inspect_oauth_refresh_error(status, err_code, profile.is_default_client())
            {
                return Err(guard_err);
            }
        }
        return Err(oauth_failure_error(status, &json_val, &text, true));
    }

    Err(UpstreamError::new(
        UpstreamErrorKind::ServerError,
        "OAuth DPoP 刷新重试耗尽",
    ))
}

fn oauth_failure_error(
    status: u16,
    json_val: &Value,
    raw: &str,
    is_refresh: bool,
) -> UpstreamError {
    let err = json_val.get("error").and_then(Value::as_str).unwrap_or("");
    let desc = json_val
        .get("error_description")
        .and_then(Value::as_str)
        .unwrap_or("");
    let detail = if !err.is_empty() && !desc.is_empty() {
        format!("{err} ({desc})")
    } else if !err.is_empty() {
        err.to_string()
    } else {
        raw.chars().take(200).collect()
    };

    // 7 天常规过期或撤销只报单号 TokenInvalid，绝不附带 AccountIssue（不触发整池熔断）
    // 刷新路径绝不返回 400 BadRequest 给终端用户：invalid_dpop_proof/invalid_client 映射 TokenInvalid，
    // use_dpop_nonce 及其他异常映射 ServerError 以便调度层安全切号。
    let kind = match err {
        "invalid_grant" | "unauthorized_client" => UpstreamErrorKind::TokenInvalid,
        "invalid_dpop_proof" | "invalid_client" if is_refresh => UpstreamErrorKind::TokenInvalid,
        "use_dpop_nonce" if is_refresh => UpstreamErrorKind::ServerError,
        _ if status == 429 => UpstreamErrorKind::RateLimited,
        _ if status >= 500 => UpstreamErrorKind::ServerError,
        _ if is_refresh => UpstreamErrorKind::ServerError,
        _ => UpstreamErrorKind::BadRequest,
    };
    UpstreamError::new(kind, format!("Google OAuth HTTP {status}: {detail}")).with_status(status)
}

fn verify_id_token_claims(
    id_token: &str,
    expected_aud: &str,
    expected_nonce: Option<&str>,
) -> Result<(Option<String>, String), UpstreamError> {
    let parts: Vec<&str> = id_token.split('.').collect();
    if parts.len() != 3 || parts.iter().any(|p| p.is_empty()) {
        return Err(UpstreamError::bad_request("id_token 格式无效"));
    }
    let payload_b64 = parts[1];
    let bytes = URL_SAFE_NO_PAD
        .decode(payload_b64)
        .map_err(|_| UpstreamError::bad_request("id_token payload 解码失败"))?;
    let claims: Value = serde_json::from_slice(&bytes)
        .map_err(|_| UpstreamError::bad_request("id_token payload 非法 JSON"))?;

    let iss = claims.get("iss").and_then(Value::as_str).unwrap_or("");
    if iss != "https://accounts.google.com" && iss != "accounts.google.com" {
        return Err(UpstreamError::bad_request(format!(
            "id_token iss 不匹配: {iss}"
        )));
    }
    let aud = claims.get("aud").and_then(Value::as_str).unwrap_or("");
    if aud != expected_aud {
        return Err(UpstreamError::bad_request("id_token aud 与 client_id 不匹配"));
    }
    if let Some(want_nonce) = expected_nonce.filter(|s| !s.is_empty()) {
        let got_nonce = claims.get("nonce").and_then(Value::as_str).unwrap_or("");
        if got_nonce != want_nonce {
            return Err(UpstreamError::bad_request("id_token nonce 不匹配"));
        }
    }
    let exp = claims.get("exp").and_then(Value::as_i64).unwrap_or(0);
    if exp < now_unix() - 60 {
        return Err(UpstreamError::bad_request("id_token 已过期"));
    }

    let email = claims
        .get("email")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    // M2: 强制要求非空 sub，杜绝缺失 subject 的换码在原位续签时绕过身份一致性校验
    let sub = claims
        .get("sub")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| UpstreamError::bad_request("id_token 缺少有效的 sub 声明"))?
        .to_string();
    Ok((email, sub))
}

fn header_str(headers: &reqwest::header::HeaderMap, name: &str) -> Option<String> {
    headers
        .get(name)
        .and_then(|v| v.to_str().ok())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

pub fn now_unix() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// 解析账号 `extra.auth_issued_at`（RFC3339 UTC）计算 7 天授权到期时间戳（Unix 秒）。
pub fn auth_expires_at_unix(account: &Account) -> Option<i64> {
    let raw = account.extra_str("auth_issued_at")?;
    let issued = parse_rfc3339_z(raw)?;
    Some(issued + REFRESH_TOKEN_LIFETIME_SECS)
}

/// 格式化 Unix 秒为 UTC RFC3339（`"YYYY-MM-DDTHH:MM:SSZ"`），与 CAIO `parse_rfc3339_unix` 对齐。
pub fn format_rfc3339_z(ts: i64) -> String {
    let secs = ts.max(0);
    let days = secs / 86_400;
    let rem = secs % 86_400;
    let hour = rem / 3600;
    let min = (rem % 3600) / 60;
    let sec = rem % 60;
    let (year, month, day) = civil_from_days(days);
    format!("{year:04}-{month:02}-{day:02}T{hour:02}:{min:02}:{sec:02}Z")
}

/// 解析 UTC RFC3339 时间（支持 `Z` / `z` / `+00:00` / `-00:00` 及可选小数秒）为 Unix 秒。
pub fn parse_rfc3339_z(s: &str) -> Option<i64> {
    let s = s.trim();
    let (date, time) = s.split_once('T').or_else(|| s.split_once('t'))?;
    let time = time
        .strip_suffix('Z')
        .or_else(|| time.strip_suffix('z'))
        .or_else(|| time.strip_suffix("+00:00"))
        .or_else(|| time.strip_suffix("-00:00"))?;
    let dp: Vec<&str> = date.split('-').collect();
    let tp: Vec<&str> = time.split(':').collect();
    if dp.len() != 3 || tp.len() != 3 {
        return None;
    }
    let y: i64 = dp[0].parse().ok()?;
    let m: i64 = dp[1].parse().ok()?;
    let d: i64 = dp[2].parse().ok()?;
    let hh: i64 = tp[0].parse().ok()?;
    let mm: i64 = tp[1].parse().ok()?;
    let ss: i64 = match tp[2].split_once('.') {
        Some((whole, frac)) => {
            if frac.is_empty() || !frac.bytes().all(|b| b.is_ascii_digit()) {
                return None;
            }
            whole.parse().ok()?
        }
        None => tp[2].parse().ok()?,
    };
    if !(1..=9999).contains(&y)
        || !(1..=12).contains(&m)
        || !(1..=days_in_month(y, m)).contains(&d)
        || !(0..=23).contains(&hh)
        || !(0..=59).contains(&mm)
        || !(0..=59).contains(&ss)
    {
        return None;
    }
    let days = days_from_civil(y, m, d);
    Some(days * 86_400 + hh * 3600 + mm * 60 + ss)
}

fn days_in_month(y: i64, m: i64) -> i64 {
    match m {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 => {
            if (y % 4 == 0 && y % 100 != 0) || (y % 400 == 0) {
                29
            } else {
                28
            }
        }
        _ => 0,
    }
}

fn civil_from_days(z: i64) -> (i64, i64, i64) {
    let z = z + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = mp + if mp < 10 { 3 } else { -9 };
    (y + if m <= 2 { 1 } else { 0 }, m, d)
}

fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let doy = (153 * (m + if m > 2 { -3 } else { 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn random_params_have_no_uuidv4_watermark_and_random_redirect_uri_is_ephemeral() {
        let mut saw_non_v4_6 = false;
        let mut saw_non_v4_22 = false;
        let mut ports = std::collections::HashSet::new();
        for _ in 0..128 {
            let s = gen_state();
            let raw = URL_SAFE_NO_PAD.decode(&s).expect("valid b64url");
            assert_eq!(raw.len(), 32);
            if (raw[6] & 0xF0) != 0x40 {
                saw_non_v4_6 = true;
            }
            if (raw[22] & 0xF0) != 0x40 {
                saw_non_v4_22 = true;
            }

            let uri = gen_random_redirect_uri();
            let parsed = reqwest::Url::parse(&uri).expect("valid redirect uri");
            assert_eq!(parsed.scheme(), "http");
            assert_eq!(parsed.host_str(), Some("127.0.0.1"));
            assert_eq!(parsed.path(), "/oauth2callback");
            let port = parsed.port().expect("explicit port");
            assert!((49152..=65535).contains(&port), "port out of ephemeral range: {port}");
            ports.insert(port);
        }
        assert!(saw_non_v4_6 && saw_non_v4_22, "must not embed RFC 4122 UUIDv4 version bits");
        assert!(ports.len() > 20, "redirect_uri port must be randomized across ephemeral range");
    }

    #[test]
    fn parse_callback_url_errors_and_raw_code() {
        let (c, s) = parse_pasted_callback(
            "http://127.0.0.1:51234/oauth2callback?state=st-1&code=4%2F0abc_def&scope=openid",
        )
        .expect("valid callback url");
        assert_eq!(c, "4/0abc_def");
        assert_eq!(s.as_deref(), Some("st-1"));

        let (c2, s2) = parse_pasted_callback("raw-code#st-2").expect("code#state");
        assert_eq!(c2, "raw-code");
        assert_eq!(s2.as_deref(), Some("st-2"));

        let (c3, s3) = parse_pasted_callback("bare-code").expect("bare code");
        assert_eq!(c3, "bare-code");
        assert_eq!(s3, None);

        let err = parse_pasted_callback(
            "http://127.0.0.1:18472/oauth2callback?error=access_denied&error_description=User+denied",
        )
        .expect_err("error query must fail");
        assert!(err.contains("access_denied"));
        assert!(err.contains("User denied"));

        let err_missing = parse_pasted_callback(
            "http://127.0.0.1:18472/oauth2callback?state=st-1",
        )
        .expect_err("missing code must fail");
        assert_eq!(err_missing, "回调 URL 缺少 code 参数");

        assert!(parse_pasted_callback("http://[::1").is_err());
        assert_eq!(parse_pasted_callback("   ").unwrap_err(), "code 为空");
        assert_eq!(parse_pasted_callback("#st-only").unwrap_err(), "code 为空");

        // 大写 scheme 兼容 + 重复参数 / 控制字符拒绝
        let (cu, su) = parse_pasted_callback(
            "HTTP://127.0.0.1:51234/oauth2callback?code=4%2F0upper&state=st-up",
        )
        .expect("uppercase scheme");
        assert_eq!(cu, "4/0upper");
        assert_eq!(su.as_deref(), Some("st-up"));
        assert!(
            parse_pasted_callback("http://127.0.0.1:51234/oauth2callback?code=a&code=b&state=s")
                .is_err()
        );
        assert!(
            parse_pasted_callback("http://127.0.0.1:51234/oauth2callback?code=a&state=s1&state=s2")
                .is_err()
        );
        assert!(parse_pasted_callback("bad\ncode#st").is_err());
        assert!(parse_pasted_callback("ok-code#bad\rst").is_err());
    }

    #[test]
    fn nonce_cache_isolated_bounded_lru_prewarm_promotion_and_export_import() {
        #[derive(Default)]
        struct MemHook {
            upserts: Mutex<Vec<(String, String, String)>>,
            deletes: Mutex<Vec<(String, String)>>,
        }
        impl NoncePersistence for MemHook {
            fn upsert(&self, account_id: &str, key_fp: &str, nonce: &str) {
                self.upserts
                    .lock()
                    .push((account_id.into(), key_fp.into(), nonce.into()));
            }
            fn delete(&self, account_id: &str, key_fp: &str) {
                self.deletes.lock().push((account_id.into(), key_fp.into()));
            }
        }

        let cache = NonceCache::with_capacity(2);
        let hook = Arc::new(MemHook::default());
        cache.set_persistence(hook.clone());

        let fp1 = dpop_key_fingerprint("key-a");
        let fp2 = dpop_key_fingerprint("key-b");
        let fp3 = dpop_key_fingerprint("key-c");
        assert_ne!(fp1, fp2);

        // Pre-warm by key_fp (from oauth_exchange before account_id is known), then promote on first get
        cache.set_for_key_fp(&fp1, "prewarm-nonce".into());
        assert_eq!(cache.get("acc-1", &fp1).as_deref(), Some("prewarm-nonce"));
        assert_eq!(cache.len(), 1);
        assert!(hook
            .upserts
            .lock()
            .iter()
            .any(|(a, f, n)| a == "acc-1" && f == &fp1 && n == "prewarm-nonce"));

        // Key rotation on same account evicts old fp1
        cache.set("acc-1", &fp2, "nonce-2".into());
        assert_eq!(cache.get("acc-1", &fp1), None, "old key nonce should be evicted");
        assert_eq!(cache.get("acc-1", &fp2).as_deref(), Some("nonce-2"));

        // LRU cap=2: add acc-2, touch acc-1, add acc-3 -> acc-2 evicted, acc-1 survives
        cache.set("acc-2", &fp1, "nonce-a2".into());
        assert_eq!(cache.get("acc-1", &fp2).as_deref(), Some("nonce-2"));
        cache.set("acc-3", &fp3, "nonce-a3".into());
        assert_eq!(cache.len(), 2);
        assert_eq!(cache.get("acc-1", &fp2).as_deref(), Some("nonce-2"));
        assert_eq!(cache.get("acc-2", &fp1), None);

        // Export & import into fresh cache (does not fire persistence hook)
        let exported = cache.export_nonces();
        assert_eq!(exported.len(), 2);
        let restored = NonceCache::default();
        let hook2 = Arc::new(MemHook::default());
        restored.set_persistence(hook2.clone());
        restored.import_nonces(exported);
        assert_eq!(restored.get("acc-1", &fp2).as_deref(), Some("nonce-2"));
        assert_eq!(restored.get("acc-3", &fp3).as_deref(), Some("nonce-a3"));
        assert!(hook2.upserts.lock().is_empty(), "import_nonces must not trigger write-back");
    }

    #[test]
    fn oauth_failure_error_refresh_vs_exchange_mapping() {
        assert_eq!(
            oauth_failure_error(400, &json!({"error": "invalid_dpop_proof"}), "", true).kind,
            UpstreamErrorKind::TokenInvalid
        );
        assert_eq!(
            oauth_failure_error(400, &json!({"error": "invalid_client"}), "", true).kind,
            UpstreamErrorKind::TokenInvalid
        );
        assert_eq!(
            oauth_failure_error(400, &json!({"error": "use_dpop_nonce"}), "", true).kind,
            UpstreamErrorKind::ServerError
        );
        assert_eq!(
            oauth_failure_error(400, &json!({"error": "invalid_request"}), "", true).kind,
            UpstreamErrorKind::ServerError
        );
        assert_eq!(
            oauth_failure_error(400, &json!({"error": "invalid_request"}), "", false).kind,
            UpstreamErrorKind::BadRequest
        );
    }

    #[test]
    fn verify_id_token_requires_strict_three_part_jwt() {
        let hdr = URL_SAFE_NO_PAD.encode(br#"{"alg":"RS256"}"#);
        let payload = URL_SAFE_NO_PAD.encode(
            serde_json::to_vec(&json!({
                "iss": "https://accounts.google.com",
                "aud": "cid-1",
                "nonce": "n-1",
                "exp": now_unix() + 3600,
                "email": "a@b.com",
                "sub": "sub-123"
            }))
            .unwrap(),
        );
        assert!(verify_id_token_claims(&format!("{hdr}.{payload}"), "cid-1", Some("n-1")).is_err());
        assert!(verify_id_token_claims(&format!("{hdr}.{payload}."), "cid-1", Some("n-1")).is_err());
        assert!(
            verify_id_token_claims(&format!("{hdr}.{payload}.sig.extra"), "cid-1", Some("n-1"))
                .is_err()
        );
        let (email, sub) =
            verify_id_token_claims(&format!("{hdr}.{payload}.sig"), "cid-1", Some("n-1"))
                .expect("valid 3-part jwt");
        assert_eq!(email.as_deref(), Some("a@b.com"));
        assert_eq!(sub, "sub-123");

        // M2: missing or empty sub must be rejected
        for bad_claims in [
            json!({"iss": "https://accounts.google.com", "aud": "cid-1", "nonce": "n-1", "exp": now_unix() + 3600, "email": "a@b.com"}),
            json!({"iss": "https://accounts.google.com", "aud": "cid-1", "nonce": "n-1", "exp": now_unix() + 3600, "sub": "   "}),
        ] {
            let bad_p = URL_SAFE_NO_PAD.encode(serde_json::to_vec(&bad_claims).unwrap());
            assert!(
                verify_id_token_claims(&format!("{hdr}.{bad_p}.sig"), "cid-1", Some("n-1")).is_err(),
                "missing/blank sub must fail: {bad_claims}"
            );
        }
    }

    #[test]
    fn rfc3339_roundtrip_and_variants_and_bounds() {
        let ts = 1_796_994_253;
        let formatted = format_rfc3339_z(ts);
        assert_eq!(formatted, "2026-12-11T13:04:13Z");
        assert_eq!(parse_rfc3339_z(&formatted), Some(ts));
        assert_eq!(parse_rfc3339_z("2026-12-11T13:04:13z"), Some(ts));
        assert_eq!(parse_rfc3339_z("2026-12-11T13:04:13+00:00"), Some(ts));
        assert_eq!(parse_rfc3339_z("2026-12-11t13:04:13.123456-00:00"), Some(ts));

        assert!(parse_rfc3339_z("2024-02-29T00:00:00Z").is_some());
        assert_eq!(parse_rfc3339_z("2025-02-29T00:00:00Z"), None);
        assert_eq!(parse_rfc3339_z("2026-13-01T00:00:00Z"), None);
        assert_eq!(parse_rfc3339_z("2026-04-31T00:00:00Z"), None);
        assert_eq!(parse_rfc3339_z("2026-12-11T24:00:00Z"), None);
        assert_eq!(parse_rfc3339_z("2026-12-11T13:60:00Z"), None);
        assert_eq!(parse_rfc3339_z("2026-12-11T13:04:60Z"), None);
        assert_eq!(parse_rfc3339_z("2026-12-11T13:04:13.abcZ"), None);
    }

    #[tokio::test]
    async fn exchange_code_with_guard_delivery_semantics_pre_send_vs_post_step1() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::Arc;
        use axum::extract::State;
        use axum::http::StatusCode;
        use axum::response::IntoResponse;
        use axum::routing::post;
        use axum::{Json, Router};

        let profile = ClientProfile::builtin_opencode();
        let make_id_tok = |aud: &str| {
            let hdr = URL_SAFE_NO_PAD.encode(br#"{"alg":"RS256"}"#);
            let payload = URL_SAFE_NO_PAD.encode(
                serde_json::to_vec(&json!({
                    "iss": "https://accounts.google.com",
                    "aud": aud,
                    "exp": now_unix() + 3600,
                    "email": "u@example.com",
                    "sub": "sub-1"
                }))
                .unwrap(),
            );
            format!("{hdr}.{payload}.sig")
        };

        let calls = Arc::new(AtomicUsize::new(0));
        let guard_for_mid_trip = Arc::new(ProtocolGuard::new("opencode/2.5.1", false));
        let guard_mid_srv = Arc::clone(&guard_for_mid_trip);

        let app = Router::new()
            .route(
                "/step4-dpop-drift",
                post({
                    let aud = profile.client_id.clone();
                    let calls = Arc::clone(&calls);
                    move |body: String| {
                        let aud = aud.clone();
                        let calls = Arc::clone(&calls);
                        let id_tok = make_id_tok(&aud);
                        async move {
                            calls.fetch_add(1, Ordering::SeqCst);
                            let form: HashMap<String, String> =
                                url::form_urlencoded::parse(body.as_bytes())
                                    .into_owned()
                                    .collect();
                            if form.get("grant_type").map(String::as_str) == Some("authorization_code") {
                                (
                                    StatusCode::OK,
                                    Json(json!({
                                        "access_token": "at-1",
                                        "refresh_token": "rt-1",
                                        "token_type": "Bearer",
                                        "expires_in": 3600,
                                        "scope": OAUTH_SCOPES,
                                        "id_token": id_tok
                                    })),
                                )
                                    .into_response()
                            } else {
                                (
                                    StatusCode::OK,
                                    Json(json!({
                                        "access_token": "at-2",
                                        "token_type": "DPoP",
                                        "expires_in": 3600
                                    })),
                                )
                                    .into_response()
                            }
                        }
                    }
                }),
            )
            .route(
                "/step4-pre-tripped",
                post({
                    let aud = profile.client_id.clone();
                    move |State(g): State<Arc<ProtocolGuard>>, body: String| {
                        let aud = aud.clone();
                        let id_tok = make_id_tok(&aud);
                        async move {
                            let form: HashMap<String, String> =
                                url::form_urlencoded::parse(body.as_bytes())
                                    .into_owned()
                                    .collect();
                            assert_eq!(
                                form.get("grant_type").map(String::as_str),
                                Some("authorization_code"),
                                "step 4 must be blocked by guard before second HTTP call"
                            );
                            let _ = g.trip("concurrent_drift", "test", RequestDelivery::Submitted);
                            (
                                StatusCode::OK,
                                Json(json!({
                                    "access_token": "at-1",
                                    "refresh_token": "rt-1",
                                    "token_type": "Bearer",
                                    "expires_in": 3600,
                                    "scope": OAUTH_SCOPES,
                                    "id_token": id_tok
                                })),
                            )
                        }
                    }
                })
                .with_state(guard_mid_srv),
            );

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        let http = reqwest::Client::builder().no_proxy().build().unwrap();

        let g_pre = ProtocolGuard::new("opencode/2.5.1", false);
        let _ = g_pre.trip("manual_block", "test", RequestDelivery::NotSubmitted);
        let err_pre = exchange_code_with_guard(
            &http,
            ExchangeParams {
                token_url: &format!("http://{addr}/step4-dpop-drift"),
                profile: &profile,
                redirect_uri: DEFAULT_REDIRECT_URI,
                code: "code-pre",
                verifier: "ver",
                expected_nonce: None,
                existing_dpop_key: None,
            },
            Some(&g_pre),
        )
        .await
        .expect_err("pre-send guard must block");
        assert_eq!(err_pre.kind, UpstreamErrorKind::GuardBlocked);
        assert_eq!(err_pre.delivery, RequestDelivery::NotSubmitted);
        assert_eq!(calls.load(Ordering::SeqCst), 0);

        let g_step4 = ProtocolGuard::new("opencode/2.5.1", false);
        let err_step4 = exchange_code_with_guard(
            &http,
            ExchangeParams {
                token_url: &format!("http://{addr}/step4-dpop-drift"),
                profile: &profile,
                redirect_uri: DEFAULT_REDIRECT_URI,
                code: "code-step4",
                verifier: "ver",
                expected_nonce: None,
                existing_dpop_key: None,
            },
            Some(&g_step4),
        )
        .await
        .expect_err("step 4 DPoP drift must fail with GuardBlocked");
        assert_eq!(err_step4.kind, UpstreamErrorKind::GuardBlocked);
        assert_eq!(err_step4.delivery, RequestDelivery::Submitted);
        assert_eq!(calls.load(Ordering::SeqCst), 2);

        let err_mid = exchange_code_with_guard(
            &http,
            ExchangeParams {
                token_url: &format!("http://{addr}/step4-pre-tripped"),
                profile: &profile,
                redirect_uri: DEFAULT_REDIRECT_URI,
                code: "code-mid",
                verifier: "ver",
                expected_nonce: None,
                existing_dpop_key: None,
            },
            Some(&guard_for_mid_trip),
        )
        .await
        .expect_err("step 4 check_before_send must fail with GuardBlocked");
        assert_eq!(err_mid.kind, UpstreamErrorKind::GuardBlocked);
        assert_eq!(err_mid.delivery, RequestDelivery::Submitted);
    }

    #[tokio::test]
    async fn exchange_code_preserves_step1_rt_on_step4_transient_5xx_and_reuses_existing_dpop_key() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use axum::http::{HeaderMap, StatusCode};
        use axum::response::IntoResponse;
        use axum::routing::post;
        use axum::{Json, Router};

        let profile = ClientProfile::builtin_opencode();
        let make_id_tok = |aud: &str| {
            let hdr = URL_SAFE_NO_PAD.encode(br#"{"alg":"RS256"}"#);
            let payload = URL_SAFE_NO_PAD.encode(
                serde_json::to_vec(&json!({
                    "iss": "https://accounts.google.com",
                    "aud": aud,
                    "exp": now_unix() + 3600,
                    "email": "u@example.com",
                    "sub": "sub-reuse"
                }))
                .unwrap(),
            );
            format!("{hdr}.{payload}.sig")
        };

        let step4_calls = Arc::new(AtomicUsize::new(0));
        let seen_accepts = Arc::new(Mutex::new(Vec::<String>::new()));
        let app = Router::new().route(
            "/token-step4-503",
            post({
                let aud = profile.client_id.clone();
                let step4_calls = Arc::clone(&step4_calls);
                let seen_accepts = Arc::clone(&seen_accepts);
                move |headers: HeaderMap, body: String| {
                    let aud = aud.clone();
                    let step4_calls = Arc::clone(&step4_calls);
                    let seen_accepts = Arc::clone(&seen_accepts);
                    let id_tok = make_id_tok(&aud);
                    async move {
                        if let Some(a) = headers.get("accept").and_then(|v| v.to_str().ok()) {
                            seen_accepts.lock().push(a.to_string());
                        }
                        let form: HashMap<String, String> =
                            url::form_urlencoded::parse(body.as_bytes())
                                .into_owned()
                                .collect();
                        if form.get("grant_type").map(String::as_str) == Some("authorization_code") {
                            let mut h = HeaderMap::new();
                            h.insert("dpop-nonce", "step1-kept-nonce".parse().unwrap());
                            (
                                StatusCode::OK,
                                h,
                                Json(json!({
                                    "access_token": "at-from-step1",
                                    "refresh_token": "rt-precious-from-step1",
                                    "token_type": "Bearer",
                                    "expires_in": 3600,
                                    "scope": OAUTH_SCOPES,
                                    "id_token": id_tok
                                })),
                            )
                                .into_response()
                        } else {
                            step4_calls.fetch_add(1, Ordering::SeqCst);
                            (
                                StatusCode::SERVICE_UNAVAILABLE,
                                Json(json!({"error": "temporarily_unavailable"})),
                            )
                                .into_response()
                        }
                    }
                }
            }),
        );

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        let http = reqwest::Client::builder().no_proxy().build().unwrap();

        let (existing_b64, _) = DpopKey::generate().unwrap();
        let (tokens, nonce) = exchange_code_with_guard(
            &http,
            ExchangeParams {
                token_url: &format!("http://{addr}/token-step4-503"),
                profile: &profile,
                redirect_uri: DEFAULT_REDIRECT_URI,
                code: "code-once",
                verifier: "ver",
                expected_nonce: None,
                existing_dpop_key: Some(&existing_b64),
            },
            None,
        )
        .await
        .expect("transient step-4 503 must preserve step-1 valid refresh_token");

        assert_eq!(step4_calls.load(Ordering::SeqCst), 2, "must retry step-4 once before fallback");
        assert_eq!(tokens["refresh_token"], "rt-precious-from-step1");
        assert_eq!(tokens["access_token"], "at-from-step1");
        assert_eq!(tokens["dpop_key"], existing_b64, "in-place reauth must reuse existing dpop_key");
        assert_eq!(nonce.as_deref(), Some("step1-kept-nonce"));
        let accepts = seen_accepts.lock();
        assert!(!accepts.is_empty());
        assert!(accepts.iter().all(|a| a == "application/json"));
    }

    #[tokio::test]
    async fn clock_skew_without_dpop_nonce_preserves_cached_nonce_and_use_dpop_nonce_exhaustion_evicts() {
        use std::collections::BTreeMap;
        use std::sync::atomic::{AtomicUsize, Ordering};
        use axum::http::{HeaderMap, StatusCode};
        use axum::routing::post;
        use axum::{Json, Router};

        let skew_calls = Arc::new(AtomicUsize::new(0));
        let app = Router::new()
            .route(
                "/skew-no-nonce-hdr",
                post({
                    let calls = Arc::clone(&skew_calls);
                    move |headers: HeaderMap| {
                        let calls = Arc::clone(&calls);
                        async move {
                            let dpop = headers.get("dpop").and_then(|v| v.to_str().ok()).unwrap_or("");
                            let parts: Vec<&str> = dpop.split('.').collect();
                            let payload: Value =
                                serde_json::from_slice(&URL_SAFE_NO_PAD.decode(parts[1]).unwrap())
                                    .unwrap();
                            let n = calls.fetch_add(1, Ordering::SeqCst);
                            let mut h = HeaderMap::new();
                            h.insert("date", "Wed, 01 Jan 2025 00:00:00 GMT".parse().unwrap());
                            if n == 0 {
                                // Intentionally OMIT dpop-nonce header on 400 invalid_dpop_proof!
                                return (
                                    StatusCode::BAD_REQUEST,
                                    h,
                                    Json(json!({"error": "invalid_dpop_proof"})),
                                );
                            }
                            // Retry MUST preserve cached nonce "cached-good-nonce" instead of wiping it!
                            assert_eq!(payload["nonce"].as_str(), Some("cached-good-nonce"));
                            (
                                StatusCode::OK,
                                h,
                                Json(json!({"access_token": "at-preserved", "expires_in": 3600})),
                            )
                        }
                    }
                }),
            )
            .route(
                "/always-use-dpop-nonce",
                post(|| async {
                    let mut h = HeaderMap::new();
                    h.insert("dpop-nonce", "bad-loop-nonce".parse().unwrap());
                    (
                        StatusCode::BAD_REQUEST,
                        h,
                        Json(json!({"error": "use_dpop_nonce"})),
                    )
                }),
            )
            .route(
                "/invalid-json-200",
                post(|| async { (StatusCode::OK, "not-json-at-all") }),
            );

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        let http = reqwest::Client::builder().no_proxy().build().unwrap();

        let (dpop_key_b64, _) = DpopKey::generate().unwrap();
        let key_fp = dpop_key_fingerprint(&dpop_key_b64);
        let mut extra = BTreeMap::new();
        extra.insert("refresh_token".into(), json!("rt-1"));
        extra.insert("dpop_key".into(), json!(dpop_key_b64));
        let acc = Account {
            account_id: "acc-nonce-test".into(),
            provider: "google-plan".into(),
            max_concurrency: 1,
            disabled: false,
            created_at: 0,
            extra,
        };

        let nonces = NonceCache::default();
        nonces.set(&acc.account_id, &key_fp, "cached-good-nonce".into());

        // 1) Clock skew retry without DPoP-Nonce header preserves cached nonce
        let ok = refresh_account_with_guard(
            &http,
            &format!("http://{addr}/skew-no-nonce-hdr"),
            &acc,
            &nonces,
            None,
        )
        .await
        .expect("clock skew retry must keep cached nonce");
        assert_eq!(ok.extra_str("access_token"), Some("at-preserved"));

        // 2) use_dpop_nonce exhaustion evicts stale cached nonce
        let err = refresh_account_with_guard(
            &http,
            &format!("http://{addr}/always-use-dpop-nonce"),
            &acc,
            &nonces,
            None,
        )
        .await
        .expect_err("exhausted use_dpop_nonce must error");
        assert_eq!(err.kind, UpstreamErrorKind::ServerError);
        assert_eq!(
            nonces.get(&acc.account_id, &key_fp),
            None,
            "use_dpop_nonce exhaustion must evict cached nonce"
        );

        // 3) Invalid JSON on 200 reports explicit JSON parse error
        let err_json = refresh_account_with_guard(
            &http,
            &format!("http://{addr}/invalid-json-200"),
            &acc,
            &nonces,
            None,
        )
        .await
        .expect_err("invalid JSON 200 must error");
        assert_eq!(err_json.kind, UpstreamErrorKind::ServerError);
        assert!(err_json.message.contains("JSON 解析失败"));
    }

    #[tokio::test]
    async fn oauth_sends_profile_user_agent_evicts_nonce_on_invalid_dpop_and_scopes_invalid_client() {
        use std::collections::BTreeMap;
        use std::sync::Arc;
        use axum::http::{HeaderMap, StatusCode};
        use axum::routing::post;
        use axum::{Json, Router};

        let seen_uas = Arc::new(Mutex::new(Vec::<String>::new()));
        let uas_clone = Arc::clone(&seen_uas);
        let app = Router::new()
            .route(
                "/token-invalid-dpop",
                post({
                    let seen_uas = Arc::clone(&uas_clone);
                    move |headers: HeaderMap| {
                        let seen_uas = Arc::clone(&seen_uas);
                        async move {
                            if let Some(ua) =
                                headers.get("user-agent").and_then(|v| v.to_str().ok())
                            {
                                seen_uas.lock().push(ua.to_string());
                            }
                            (
                                StatusCode::BAD_REQUEST,
                                Json(json!({
                                    "error": "invalid_dpop_proof",
                                    "error_description": "Bad DPoP nonce"
                                })),
                            )
                        }
                    }
                }),
            )
            .route(
                "/token-invalid-client",
                post({
                    let seen_uas = Arc::clone(&uas_clone);
                    move |headers: HeaderMap| {
                        let seen_uas = Arc::clone(&seen_uas);
                        async move {
                            if let Some(ua) =
                                headers.get("user-agent").and_then(|v| v.to_str().ok())
                            {
                                seen_uas.lock().push(ua.to_string());
                            }
                            (
                                StatusCode::UNAUTHORIZED,
                                Json(json!({
                                    "error": "invalid_client",
                                    "error_description": "Client not found"
                                })),
                            )
                        }
                    }
                }),
            );

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        let http = reqwest::Client::builder().no_proxy().build().unwrap();

        let (dpop_key_b64, _) = DpopKey::generate().unwrap();
        let key_fp = dpop_key_fingerprint(&dpop_key_b64);
        let mut extra = BTreeMap::new();
        extra.insert("refresh_token".into(), json!("rt-1"));
        extra.insert("dpop_key".into(), json!(dpop_key_b64));
        extra.insert("user_agent".into(), json!("custom-agent/9.9.9"));
        let acc = Account {
            account_id: "acc-dpop-evict".into(),
            provider: "google-plan".into(),
            max_concurrency: 1,
            disabled: false,
            created_at: 0,
            extra,
        };

        let nonces = NonceCache::default();
        nonces.set(&acc.account_id, &key_fp, "stale-nonce-1".into());
        assert_eq!(nonces.get(&acc.account_id, &key_fp).as_deref(), Some("stale-nonce-1"));
        let err = refresh_account_with_guard(
            &http,
            &format!("http://{addr}/token-invalid-dpop"),
            &acc,
            &nonces,
            None,
        )
        .await
        .expect_err("invalid_dpop_proof must fail");
        assert_eq!(err.kind, UpstreamErrorKind::TokenInvalid);
        assert_eq!(nonces.get(&acc.account_id, &key_fp), None);
        {
            let uas = seen_uas.lock();
            assert!(!uas.is_empty());
            assert!(uas.iter().all(|ua| ua == "custom-agent/9.9.9"));
        }

        seen_uas.lock().clear();
        let mut custom_profile = ClientProfile::builtin_opencode();
        custom_profile.user_agent = "custom-exchange-agent/1.2.3".into();
        let _ = exchange_code_with_guard(
            &http,
            ExchangeParams {
                token_url: &format!("http://{addr}/token-invalid-dpop"),
                profile: &custom_profile,
                redirect_uri: DEFAULT_REDIRECT_URI,
                code: "code-ua",
                verifier: "ver-ua",
                expected_nonce: None,
                existing_dpop_key: None,
            },
            None,
        )
        .await;
        {
            let uas = seen_uas.lock();
            assert!(!uas.is_empty());
            assert!(uas.iter().all(|ua| ua == "custom-exchange-agent/1.2.3"));
        }

        let mut custom_acc = acc.clone();
        custom_acc
            .extra
            .insert("client_id".into(), json!("typo-custom-client-id"));
        let guard = ProtocolGuard::new("opencode/2.5.1", false);
        let err_custom = refresh_account_with_guard(
            &http,
            &format!("http://{addr}/token-invalid-client"),
            &custom_acc,
            &nonces,
            Some(&guard),
        )
        .await
        .expect_err("custom client_id invalid_client must fail with TokenInvalid");
        assert_eq!(err_custom.kind, UpstreamErrorKind::TokenInvalid);
        assert!(!guard.is_tripped());

        let mut custom_secret_acc = acc.clone();
        custom_secret_acc
            .extra
            .insert("client_secret".into(), json!("GOCSPX-typo-secret"));
        let err_custom_secret = refresh_account_with_guard(
            &http,
            &format!("http://{addr}/token-invalid-client"),
            &custom_secret_acc,
            &nonces,
            Some(&guard),
        )
        .await
        .expect_err("custom client_secret invalid_client must fail with TokenInvalid");
        assert_eq!(err_custom_secret.kind, UpstreamErrorKind::TokenInvalid);
        assert!(!guard.is_tripped());

        let err_def = refresh_account_with_guard(
            &http,
            &format!("http://{addr}/token-invalid-client"),
            &acc,
            &nonces,
            Some(&guard),
        )
        .await
        .expect_err("default client_id invalid_client must trip guard");
        assert_eq!(err_def.kind, UpstreamErrorKind::GuardBlocked);
        assert!(guard.is_tripped());
    }

    #[test]
    fn set_for_key_fp_overwrites_existing_account_nonce_on_in_place_reauth() {
        let cache = NonceCache::with_capacity(8);
        cache.set("acc-reauth", "fp-same", "stale-7d-nonce".into());
        assert_eq!(
            cache.get("acc-reauth", "fp-same").as_deref(),
            Some("stale-7d-nonce")
        );

        // 7-day in-place reauth reuses existing_dpop_key (same fp-same) without mutating live account row before CAS
        cache.set_for_key_fp("fp-same", "fresh-reauth-nonce".into());
        assert_eq!(
            cache.get("acc-reauth", "fp-same").as_deref(),
            Some("fresh-reauth-nonce")
        );
        // Promotion consumes ("", "fp-same") and leaves only ("acc-reauth", "fp-same")
        assert_eq!(cache.len(), 1);
    }

    #[test]
    fn nonce_cache_m5_m6_m7_oldest_first_hydration_prewarm_isolation_and_delete() {
        #[derive(Default)]
        struct RecordingHook {
            ops: Mutex<Vec<String>>,
        }
        impl NoncePersistence for RecordingHook {
            fn upsert(&self, account_id: &str, key_fp: &str, nonce: &str) {
                self.ops
                    .lock()
                    .push(format!("upsert:{account_id}:{key_fp}:{nonce}"));
            }
            fn delete(&self, account_id: &str, key_fp: &str) {
                self.ops.lock().push(format!("delete:{account_id}:{key_fp}"));
            }
        }

        // M5: DESC-ordered rows exceeding capacity must retain the NEWEST rows (evicting oldest)
        let cache_m5 = NonceCache::with_capacity(2);
        cache_m5.import_nonce_rows(vec![
            gw_core::store::DpopNonceRow {
                account_id: "acc-newest".into(),
                key_fp: "fp-3".into(),
                nonce: "n-3".into(),
                updated_at: 300,
            },
            gw_core::store::DpopNonceRow {
                account_id: "acc-mid".into(),
                key_fp: "fp-2".into(),
                nonce: "n-2".into(),
                updated_at: 200,
            },
            gw_core::store::DpopNonceRow {
                account_id: "acc-oldest".into(),
                key_fp: "fp-1".into(),
                nonce: "n-1".into(),
                updated_at: 100,
            },
        ]);
        assert_eq!(cache_m5.len(), 2);
        assert_eq!(cache_m5.get("acc-newest", "fp-3").as_deref(), Some("n-3"));
        assert_eq!(cache_m5.get("acc-mid", "fp-2").as_deref(), Some("n-2"));
        assert_eq!(cache_m5.get("acc-oldest", "fp-1"), None);

        // M7: set_for_key_fp writes ONLY to ("", fp) pending namespace — never mutates live acc-1 row before CAS
        let cache = NonceCache::with_capacity(8);
        let hook = Arc::new(RecordingHook::default());
        cache.set_persistence(Arc::clone(&hook) as Arc<dyn NoncePersistence>);
        cache.set("acc-1", "fp-live", "live-nonce".into());
        hook.ops.lock().clear();

        cache.set_for_key_fp("fp-new", "pending-nonce".into());
        assert_eq!(
            hook.ops.lock().as_slice(),
            &["upsert::fp-new:pending-nonce".to_string()],
            "set_for_key_fp must not touch live account rows before CAS"
        );
        // Live acc-1 nonce remains intact if OAuth bind/reauth CAS fails with 409
        assert_eq!(cache.get("acc-1", "fp-live").as_deref(), Some("live-nonce"));

        // M6: remove(acc-1, fp) deletes BOTH (acc-1, fp) and ("", fp) on persistence hook
        hook.ops.lock().clear();
        cache.remove("acc-1", "fp-live");
        assert_eq!(
            hook.ops.lock().as_slice(),
            &[
                "delete:acc-1:fp-live".to_string(),
                "delete::fp-live".to_string()
            ]
        );
    }

    #[tokio::test]
    async fn exchange_step4_deterministic_400_fails_and_overall_deadline_bounds_slow_step4() {
        use axum::http::StatusCode;
        use axum::response::IntoResponse;
        use axum::routing::post;
        use axum::{Json, Router};

        let profile = ClientProfile::builtin_opencode();
        let make_id_tok = |aud: &str| {
            let hdr = URL_SAFE_NO_PAD.encode(br#"{"alg":"RS256"}"#);
            let payload = URL_SAFE_NO_PAD.encode(
                serde_json::to_vec(&json!({
                    "iss": "https://accounts.google.com",
                    "aud": aud,
                    "exp": now_unix() + 3600,
                    "email": "u@example.com",
                    "sub": "sub-step4"
                }))
                .unwrap(),
            );
            format!("{hdr}.{payload}.sig")
        };

        let app = Router::new()
            .route(
                "/step4-400",
                post({
                    let aud = profile.client_id.clone();
                    move |body: String| {
                        let id_tok = make_id_tok(&aud);
                        async move {
                            let form: HashMap<String, String> =
                                url::form_urlencoded::parse(body.as_bytes())
                                    .into_owned()
                                    .collect();
                            if form.get("grant_type").map(String::as_str) == Some("authorization_code") {
                                (
                                    StatusCode::OK,
                                    Json(json!({
                                        "access_token": "at-s1",
                                        "refresh_token": "rt-s1",
                                        "token_type": "Bearer",
                                        "expires_in": 3600,
                                        "scope": OAUTH_SCOPES,
                                        "id_token": id_tok
                                    })),
                                )
                                    .into_response()
                            } else {
                                // H7: Deterministic HTTP 400 invalid_request must NOT be treated as transient fallback!
                                (
                                    StatusCode::BAD_REQUEST,
                                    Json(json!({"error": "invalid_request", "error_description": "bad param"})),
                                )
                                    .into_response()
                            }
                        }
                    }
                }),
            )
            .route(
                "/step4-slow",
                post({
                    let aud = profile.client_id.clone();
                    move |body: String| {
                        let id_tok = make_id_tok(&aud);
                        async move {
                            let form: HashMap<String, String> =
                                url::form_urlencoded::parse(body.as_bytes())
                                    .into_owned()
                                    .collect();
                            if form.get("grant_type").map(String::as_str) == Some("authorization_code") {
                                (
                                    StatusCode::OK,
                                    Json(json!({
                                        "access_token": "at-s1-slow",
                                        "refresh_token": "rt-s1-slow",
                                        "token_type": "Bearer",
                                        "expires_in": 3600,
                                        "scope": OAUTH_SCOPES,
                                        "id_token": id_tok
                                    })),
                                )
                                    .into_response()
                            } else {
                                tokio::time::sleep(Duration::from_secs(3)).await;
                                (StatusCode::SERVICE_UNAVAILABLE, Json(json!({"error": "slow"})))
                                    .into_response()
                            }
                        }
                    }
                }),
            );

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        let http = reqwest::Client::builder().no_proxy().build().unwrap();

        // H7: Deterministic 400 invalid_request must return Err (NOT step-1 fallback!)
        let err_400 = exchange_code_with_guard(
            &http,
            ExchangeParams {
                token_url: &format!("http://{addr}/step4-400"),
                profile: &profile,
                redirect_uri: DEFAULT_REDIRECT_URI,
                code: "code-400",
                verifier: "ver-400",
                expected_nonce: None,
                existing_dpop_key: None,
            },
            None,
        )
        .await
        .expect_err("deterministic 400 on step 4 must fail");
        assert_eq!(err_400.status_code, Some(400));
        assert_eq!(err_400.delivery, RequestDelivery::Submitted);

        // M4: Overall deadline bounds slow step-4 and returns preserved step-1 RT cleanly
        let started = Instant::now();
        let (tokens, _) = exchange_code_with_guard_and_deadline(
            &http,
            ExchangeParams {
                token_url: &format!("http://{addr}/step4-slow"),
                profile: &profile,
                redirect_uri: DEFAULT_REDIRECT_URI,
                code: "code-slow",
                verifier: "ver-slow",
                expected_nonce: None,
                existing_dpop_key: None,
            },
            None,
            Duration::from_millis(250),
        )
        .await
        .expect("deadline exhaustion on step 4 must preserve step-1 RT");
        let elapsed = started.elapsed();
        assert!(
            elapsed < Duration::from_secs(1),
            "overall exchange deadline must prevent hanging until 3s upstream timeout, took {elapsed:?}"
        );
        assert_eq!(tokens["refresh_token"], "rt-s1-slow");
        assert_eq!(tokens["access_token"], "at-s1-slow");
        assert_eq!(tokens["sub"], "sub-step4");
    }
}
