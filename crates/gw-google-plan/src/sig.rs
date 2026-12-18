//! Google Interactions API 思考签名往返封装与服务端短 TTL 签名缓存。
//!
//! 设计要点（S5 / S6 / M4.1）：
//! - **不透明 AEAD 信封**：使用 `CHACHA20-POLY1305` + 12 字节 CSPRNG nonce 加密负载 JSON，
//!   对外仅暴露中性的 URL-safe base64 前缀 [`OPAQUE_PREFIX`]（`"Eg_1"`），绝不暴露 `gplan1.` 或明文 JSON；
//! - **AAD 绑定 `sha256(thinking)`**：AEAD 附加认证数据涵盖 `thinking` 摘要文本哈希，客户端若篡改思考内容
//!   则验签失败自动丢弃，防 prompt/reasoning 注入；
//! - **稳定密钥派生**：密钥由进程级稳定密钥（`GOOGLE_PLAN_SIG_SECRET` 或进程 CSPRNG 随机密钥）+
//!   不变的 `account_id`（及 OIDC `sub`）+ `upstream_model` 派生，彻底脱离会轮换的 `refresh_token`，
//!   避免 RT 轮换或 7 天续签导致活跃会话断签；
//! - **短 TTL `CallSigCache`**：在 `emit_thinking == false` 或 `function_call` 携带独立签名时，
//!   按 `(account_id, upstream_model, call_id)` 缓存真实签名，下一轮直接还原，
//!   既消除每轮必发 `skip_thought_signature_validator` 的代理特征，又避免在 `tool_use` 后注入空 `thinking` 块。

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use gw_core::account::Account;
use parking_lot::Mutex;
use ring::aead::{Aad, LessSafeKey, Nonce, UnboundKey, CHACHA20_POLY1305};
use ring::hmac;
use ring::rand::{SecureRandom, SystemRandom};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::auth::dpop_key_fingerprint;

/// 不透明签名信封前缀（URL-safe base64 字符集，第 3 位 `_` 与标准 base64 Anthropic 签名零碰撞，且无厂商明文）。
pub const OPAQUE_PREFIX: &str = "Eg_1";
/// 历史明文前缀（保留用于跨通道剥离识别；新签发一律使用 [`OPAQUE_PREFIX`]）。
pub const LEGACY_PREFIX: &str = "gplan1.";
/// 兼容别名，指向新不透明前缀。
pub const PREFIX: &str = OPAQUE_PREFIX;

const AEAD_NONCE_LEN: usize = 12;
const AEAD_TAG_LEN: usize = 16;

/// `CallSigCache` 默认单条签名有效时间（30 分钟）。
pub const CALL_SIG_CACHE_TTL: Duration = Duration::from_secs(30 * 60);
/// `CallSigCache` 最大缓存条目数（LRU 淘汰）。
pub const MAX_CALL_SIG_CACHE_ENTRIES: usize = 4096;
/// `CallSigCache` 总内存字节预算上限（16 MiB，按唯一 `Arc<str>` 实占字节计费，防超大签名放大 OOM，M10）。
pub const MAX_CALL_SIG_CACHE_BYTES: usize = 16 * 1024 * 1024;
const MAX_PENDING_THINKING_WS_BYTES: usize = 64 * 1024;

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Payload {
    /// thought 步对应的原始 Google `thought_signature`（可为空）。
    #[serde(rename = "s", default, skip_serializing_if = "String::is_empty")]
    pub sig: String,
    /// `tool_use.id` -> `function_call` 步自带的 `thought_signature`（若有）。
    #[serde(rename = "c", default, skip_serializing_if = "BTreeMap::is_empty")]
    pub call_sigs: BTreeMap<String, String>,
}

impl Payload {
    pub fn is_empty(&self) -> bool {
        self.sig.is_empty() && self.call_sigs.is_empty()
    }
}

/// 封装 256-bit 签名根密钥：自定义 `Debug` 永不打印明文字节，防日志/报错泄露。
#[derive(Clone)]
pub struct SigSecret([u8; 32]);

impl SigSecret {
    pub fn new(bytes: [u8; 32]) -> Self {
        Self(bytes)
    }

    pub fn as_bytes(&self) -> &[u8; 32] {
        &self.0
    }
}

impl std::fmt::Debug for SigSecret {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("SigSecret([REDACTED])")
    }
}

/// 由外部配置的原始密钥字符串做 SHA-256 域分离派生 32 字节根密钥；空串返回 `None`。
pub fn derive_root_secret(raw_secret: &str) -> Option<[u8; 32]> {
    let trimmed = raw_secret.trim();
    if trimmed.is_empty() {
        return None;
    }
    let mut h = Sha256::new();
    h.update(b"caio-gp-env-secret-v1\0");
    h.update(trimmed.as_bytes());
    Some(h.finalize().into())
}

/// 进程级稳定服务端密钥：优先读取 `GOOGLE_PLAN_SIG_SECRET`（支持多 worker / 重启连续性），
/// 未配置时在进程启动期使用 OS CSPRNG 一次性生成 32 字节高熵随机密钥（永不退化为空串）。
fn process_sig_secret() -> &'static [u8; 32] {
    static SECRET: OnceLock<[u8; 32]> = OnceLock::new();
    SECRET.get_or_init(|| {
        if let Ok(raw) = std::env::var("GOOGLE_PLAN_SIG_SECRET") {
            if let Some(derived) = derive_root_secret(&raw) {
                return derived;
            }
        }
        let mut buf = [0u8; 32];
        SystemRandom::new()
            .fill(&mut buf)
            .expect("OS CSPRNG unavailable");
        buf
    })
}

/// 解析单个 `GooglePlanProvider` 实例使用的 256-bit 根签名密钥（优先级：
/// 1. 环境变量 `GOOGLE_PLAN_SIG_SECRET`（非空）
/// 2. 配置项 `cfg["sig_secret"]`（由 worker 从 SQLite `settings` 持久化加载，跨重启不变）
/// 3. 进程级 CSPRNG 随机密钥回退（无 DB 的单测/独立模式））。
pub fn resolve_sig_secret(cfg_secret: Option<&str>) -> [u8; 32] {
    let env_secret = std::env::var("GOOGLE_PLAN_SIG_SECRET").ok();
    resolve_sig_secret_with_env(env_secret.as_deref(), cfg_secret)
}

pub(crate) fn resolve_sig_secret_with_env(
    env_secret: Option<&str>,
    cfg_secret: Option<&str>,
) -> [u8; 32] {
    if let Some(derived) = env_secret.and_then(derive_root_secret) {
        return derived;
    }
    if let Some(derived) = cfg_secret.and_then(derive_root_secret) {
        return derived;
    }
    *process_sig_secret()
}

/// 使用显式稳定种子、账号标识与上游模型派生 256-bit AEAD 密钥；
/// 任一输入为空时返回 `None` 拒绝退化。
pub fn derive_key(seed: &[u8], account_id: &str, upstream_model: &str) -> Option<[u8; 32]> {
    let aid = account_id.trim();
    let model = upstream_model.trim();
    if seed.is_empty() || aid.is_empty() || model.is_empty() {
        return None;
    }
    let mut h = Sha256::new();
    h.update(b"caio-gp-aead-key-v3\0");
    h.update((seed.len() as u64).to_le_bytes());
    h.update(seed);
    h.update(b"\0");
    h.update(aid.as_bytes());
    h.update(b"\0");
    h.update(model.as_bytes());
    Some(h.finalize().into())
}

/// 使用显式根密钥、账号不变标识（`account_id` + 可选 `extra.sub`，绝不依赖会轮换的 `refresh_token`）
/// 与 `upstream_model` 派生签名密钥。若 `account_id` 与 `sub` 均为空或模型名为空则返回 `None`。
pub fn key_for_account_with_secret(
    secret: &[u8; 32],
    account: &Account,
    upstream_model: &str,
) -> Option<[u8; 32]> {
    let aid = account.account_id.trim();
    let sub = account
        .extra_str("sub")
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let stable_identity = match (aid.is_empty(), sub) {
        (false, Some(s)) => format!("{aid}\0{s}"),
        (false, None) => aid.to_string(),
        (true, Some(s)) => format!("\0{s}"),
        (true, None) => return None,
    };
    derive_key(secret, &stable_identity, upstream_model)
}

/// 基于进程稳定密钥、账号不变标识（`account_id` + 可选 `extra.sub`，绝不依赖会轮换的 `refresh_token`）
/// 与 `upstream_model` 派生签名密钥。若 `account_id` 与 `sub` 均为空或模型名为空则返回 `None`。
pub fn key_for_account(account: &Account, upstream_model: &str) -> Option<[u8; 32]> {
    key_for_account_with_secret(process_sig_secret(), account, upstream_model)
}

/// 使用显式 256-bit 根密钥 + 账号 ID（及可选 `sub`）+ `upstream_model` 派生签名密钥。
/// 与 [`key_for_account_with_secret`] 使用同一域分离公式；空输入自动回退为域分离占位符。
pub fn key_for_account_model_with_secret(
    secret: &[u8; 32],
    account_id: &str,
    sub: Option<&str>,
    upstream_model: &str,
) -> [u8; 32] {
    let aid = account_id.trim();
    let sub_clean = sub.map(str::trim).filter(|s| !s.is_empty());
    let stable_identity = match (aid.is_empty(), sub_clean) {
        (false, Some(s)) => format!("{aid}\0{s}"),
        (false, None) => aid.to_string(),
        (true, Some(s)) => format!("\0{s}"),
        (true, None) => "__empty_id__".to_string(),
    };
    let model = upstream_model.trim();
    let model_effective = if model.is_empty() {
        "__empty_model__"
    } else {
        model
    };
    derive_key(secret, &stable_identity, model_effective)
        .expect("non-empty secret, identity, and model")
}

/// 基于进程稳定密钥 + 显式稳定标识（如 `account_id`）+ `upstream_model` 派生密钥。
/// 若 `stable_id` 或 `upstream_model` 为空则回退到不可预测的进程级域分离输入，但调用方仍应优先使用 [`key_for_account_with_secret`]。
pub fn key_for_account_model(stable_id: &str, upstream_model: &str) -> [u8; 32] {
    key_for_account_model_with_secret(process_sig_secret(), stable_id, None, upstream_model)
}

/// 兼容辅助（仅建议测试使用；生产路径请使用 [`key_for_account`] 脱离 `refresh_token`）。
pub fn key_for_refresh_token(stable_seed: &str) -> [u8; 32] {
    key_for_account_model(stable_seed, "default")
}

/// 基于账号不变主体身份（`sub` 优先，缺省回退 `dpop_key` 短指纹）生成脱敏隔离标识，
/// 用于 `CallSigCache` 防止同一 `account_id` 换绑不同 Google 账号后串用旧缓存签名（M8）。
pub fn subject_scope_for_account(account: &Account) -> String {
    if let Some(sub) = account
        .extra_str("sub")
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        let digest = Sha256::digest(format!("sub:{sub}").as_bytes());
        return URL_SAFE_NO_PAD.encode(&digest[..12]);
    }
    if let Some(dk) = account
        .extra_str("dpop_key")
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return format!("dk:{}", dpop_key_fingerprint(dk));
    }
    String::new()
}

/// 常数内存流式计算 `sha256(thinking.trim())`，无论思考流多大都不会在内存中堆积整段 `thinking_text`（M10）。
#[derive(Clone)]
pub struct ThinkingDigest {
    hasher: Sha256,
    started: bool,
    pending_ws: String,
    overflowed: bool,
}

impl Default for ThinkingDigest {
    fn default() -> Self {
        Self::new()
    }
}

impl ThinkingDigest {
    pub fn new() -> Self {
        Self {
            hasher: Sha256::new(),
            started: false,
            pending_ws: String::new(),
            overflowed: false,
        }
    }

    pub fn push_str(&mut self, chunk: &str) {
        if self.overflowed || chunk.is_empty() {
            return;
        }
        let mut run_start: Option<usize> = None;
        for (idx, ch) in chunk.char_indices() {
            if ch.is_whitespace() {
                if let Some(start) = run_start.take() {
                    self.hasher.update(&chunk.as_bytes()[start..idx]);
                }
                if self.started {
                    if self.pending_ws.len().saturating_add(ch.len_utf8())
                        > MAX_PENDING_THINKING_WS_BYTES
                    {
                        self.overflowed = true;
                        self.pending_ws.clear();
                        return;
                    }
                    self.pending_ws.push(ch);
                }
            } else {
                if !self.started {
                    self.started = true;
                }
                if !self.pending_ws.is_empty() {
                    self.hasher.update(self.pending_ws.as_bytes());
                    self.pending_ws.clear();
                }
                if run_start.is_none() {
                    run_start = Some(idx);
                }
            }
        }
        if let Some(start) = run_start {
            self.hasher.update(&chunk.as_bytes()[start..]);
        }
    }

    /// 结束并输出与 `Sha256::digest(full_text.trim().as_bytes())` 逐比特一致的摘要。
    pub fn finalize(self) -> Option<[u8; 32]> {
        if self.overflowed {
            return None;
        }
        Some(self.hasher.finalize().into())
    }
}

fn thinking_aad_from_digest(digest: &[u8; 32]) -> [u8; 40] {
    let mut aad = [0u8; 40];
    aad[..8].copy_from_slice(b"gp-sigv3");
    aad[8..].copy_from_slice(digest);
    aad
}

fn thinking_aad(thinking_text: &str) -> [u8; 40] {
    let digest: [u8; 32] = Sha256::digest(thinking_text.trim().as_bytes()).into();
    thinking_aad_from_digest(&digest)
}

/// 将 `payload` 封装为不透明 AEAD 签名信封，并将预计算的 `sha256(thinking.trim())` 绑定到 AEAD AAD（O(1) 内存流式路径）。
pub fn wrap_with_thinking_digest(
    key: &[u8; 32],
    thinking_sha256: &[u8; 32],
    payload: &Payload,
) -> String {
    let mut nonce_bytes = [0u8; AEAD_NONCE_LEN];
    SystemRandom::new()
        .fill(&mut nonce_bytes)
        .expect("OS CSPRNG unavailable");

    let unbound = UnboundKey::new(&CHACHA20_POLY1305, key).expect("valid 32B key");
    let aead_key = LessSafeKey::new(unbound);
    let nonce = Nonce::assume_unique_for_key(nonce_bytes);
    let aad_bytes = thinking_aad_from_digest(thinking_sha256);

    let mut plaintext = serde_json::to_vec(payload).unwrap_or_default();
    aead_key
        .seal_in_place_append_tag(nonce, Aad::from(&aad_bytes), &mut plaintext)
        .expect("AEAD seal");

    let mut wire = Vec::with_capacity(AEAD_NONCE_LEN + plaintext.len());
    wire.extend_from_slice(&nonce_bytes);
    wire.extend_from_slice(&plaintext);
    format!("{OPAQUE_PREFIX}{}", URL_SAFE_NO_PAD.encode(&wire))
}

/// 将 `payload` 封装为不透明 AEAD 签名信封，并将 `sha256(thinking_text.trim())` 绑定到 AEAD AAD。
pub fn wrap_with_thinking(key: &[u8; 32], thinking_text: &str, payload: &Payload) -> String {
    let digest: [u8; 32] = Sha256::digest(thinking_text.trim().as_bytes()).into();
    wrap_with_thinking_digest(key, &digest, payload)
}

/// 校验并解包不透明 AEAD 签名信封：要求密钥与 `thinking_text`（trim 后）完全匹配。
pub fn unwrap_with_thinking(key: &[u8; 32], thinking_text: &str, s: &str) -> Option<Payload> {
    let rest = s.strip_prefix(OPAQUE_PREFIX)?;
    let raw = URL_SAFE_NO_PAD.decode(rest).ok()?;
    if raw.len() < AEAD_NONCE_LEN + AEAD_TAG_LEN {
        return None;
    }
    let nonce_bytes: [u8; AEAD_NONCE_LEN] = raw[..AEAD_NONCE_LEN].try_into().ok()?;
    let mut in_out = raw[AEAD_NONCE_LEN..].to_vec();

    let unbound = UnboundKey::new(&CHACHA20_POLY1305, key).ok()?;
    let aead_key = LessSafeKey::new(unbound);
    let nonce = Nonce::assume_unique_for_key(nonce_bytes);
    let aad_bytes = thinking_aad(thinking_text);

    let plaintext = aead_key
        .open_in_place(nonce, Aad::from(&aad_bytes), &mut in_out)
        .ok()?;
    serde_json::from_slice(plaintext).ok()
}

/// 历史 `gplan1.`（v2 HMAC）只读兼容密钥派生：严格对齐旧版 `SHA-256("caio-google-plan-sig-v2\0" || refresh_token || "\0" || upstream_model)`。
/// 任一输入为空时返回 `None`，绝不退化为空串密钥；仅用于平滑解包升级前活跃会话的历史签名，绝不用于签发新签名。
pub fn legacy_gplan1_key(refresh_token: &str, upstream_model: &str) -> Option<[u8; 32]> {
    let rt = refresh_token.trim();
    let model = upstream_model.trim();
    if rt.is_empty() || model.is_empty() {
        return None;
    }
    let mut h = Sha256::new();
    h.update(b"caio-google-plan-sig-v2\0");
    h.update(rt.as_bytes());
    h.update(b"\0");
    h.update(model.as_bytes());
    Some(h.finalize().into())
}

/// 从账号 `extra.refresh_token` 与上游模型派生历史 `gplan1.` 只读兼容密钥。
pub fn legacy_gplan1_key_for_account(account: &Account, upstream_model: &str) -> Option<[u8; 32]> {
    let rt = account.extra_str("refresh_token")?;
    legacy_gplan1_key(rt, upstream_model)
}

fn constant_eq(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

/// 只读兼容解包历史 `gplan1.<base64url(JSON)>.<base64url(HMAC-SHA256[..16])>` 签名。
/// 要求 HMAC-SHA256 前 16 字节恒定时间比对通过，跨账号、跨模型或篡改均返回 `None`。
pub fn unwrap_legacy_gplan1(legacy_key: &[u8; 32], s: &str) -> Option<Payload> {
    let rest = s.strip_prefix(LEGACY_PREFIX)?;
    let (body, mac) = rest.rsplit_once('.')?;
    if body.is_empty() || mac.is_empty() {
        return None;
    }
    let got = URL_SAFE_NO_PAD.decode(mac).ok()?;
    if got.len() != 16 {
        return None;
    }
    let hmac_key = hmac::Key::new(hmac::HMAC_SHA256, legacy_key);
    let want = hmac::sign(&hmac_key, body.as_bytes());
    if !constant_eq(&got, &want.as_ref()[..16]) {
        return None;
    }
    let decoded = URL_SAFE_NO_PAD.decode(body).ok()?;
    serde_json::from_slice(&decoded).ok()
}

/// 统一解包入口：优先校验新版 `Eg_1` AEAD（含 `thinking_text` AAD 绑定），
/// 若为历史 `gplan1.` 前缀且调用方提供了对应账号+模型的只读兼容密钥，则平滑验签解包。
pub fn unwrap_with_thinking_and_legacy(
    key: &[u8; 32],
    legacy_key: Option<&[u8; 32]>,
    thinking_text: &str,
    s: &str,
) -> Option<Payload> {
    if s.starts_with(OPAQUE_PREFIX) {
        unwrap_with_thinking(key, thinking_text, s)
    } else if s.starts_with(LEGACY_PREFIX) {
        legacy_key.and_then(|lk| unwrap_legacy_gplan1(lk, s))
    } else {
        None
    }
}

/// 空 `thinking` 文本场景的便捷封装（等价于 `wrap_with_thinking(key, "", payload)`）。
pub fn wrap(key: &[u8; 32], payload: &Payload) -> String {
    wrap_with_thinking(key, "", payload)
}

/// 空 `thinking` 文本场景的便捷解包（等价于 `unwrap_with_thinking(key, "", s)`）。
pub fn unwrap(key: &[u8; 32], s: &str) -> Option<Payload> {
    unwrap_with_thinking(key, "", s)
}

/// 判定签名字符串是否属于本通道签发的思考签名（含新版不透明前缀与历史 `gplan1.` 前缀）。
pub fn is_google_plan_signature(s: &str) -> bool {
    s.starts_with(OPAQUE_PREFIX) || s.starts_with(LEGACY_PREFIX)
}

/// `CallSigCache` 隔离域（M8）：按账号、稳定主体指纹、已认证租户命名空间（`client_scope`）、会话指纹与上游模型严格隔离。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CallSigScope {
    pub account_id: String,
    pub subject_scope: String,
    pub client_scope: String,
    pub conv_scope: String,
    pub upstream_model: String,
}

/// 服务端短 TTL 缓存的工具调用思考签名（通过 `Arc<str>` 在同轮并行 `function_call` 之间零拷贝共享，M10）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CachedCallSig {
    pub thought_sig: Option<Arc<str>>,
    pub call_sig: Option<Arc<str>>,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct CallSigKey {
    account_id: String,
    subject_scope: String,
    client_scope: String,
    conv_scope: String,
    upstream_model: String,
    tool_name: String,
    call_id: String,
}

impl CallSigKey {
    fn byte_size(&self) -> usize {
        self.account_id.len()
            + self.subject_scope.len()
            + self.client_scope.len()
            + self.conv_scope.len()
            + self.upstream_model.len()
            + self.tool_name.len()
            + self.call_id.len()
    }
}

struct CachedEntry {
    sig: CachedCallSig,
    expires_at: Instant,
}

struct CallSigCacheInner {
    map: HashMap<CallSigKey, CachedEntry>,
    order: VecDeque<CallSigKey>,
    /// `Arc::as_ptr as usize -> (byte_len, refcount)`：同轮多工具调用共享同一 `Arc<str>` 时仅计一次字节预算（M10）。
    shared_arcs: HashMap<usize, (usize, usize)>,
    total_bytes: usize,
    ttl: Duration,
    max_entries: usize,
    max_bytes: usize,
}

pub struct CallSigCache {
    inner: Mutex<CallSigCacheInner>,
}

impl Default for CallSigCache {
    fn default() -> Self {
        Self::with_limits_and_bytes(
            CALL_SIG_CACHE_TTL,
            MAX_CALL_SIG_CACHE_ENTRIES,
            MAX_CALL_SIG_CACHE_BYTES,
        )
    }
}

fn arc_ptr_key(s: &Arc<str>) -> usize {
    Arc::as_ptr(s) as *const u8 as usize
}

impl CallSigCache {
    pub fn with_limits(ttl: Duration, max_entries: usize) -> Self {
        Self::with_limits_and_bytes(ttl, max_entries, MAX_CALL_SIG_CACHE_BYTES)
    }

    pub fn with_limits_and_bytes(ttl: Duration, max_entries: usize, max_bytes: usize) -> Self {
        Self {
            inner: Mutex::new(CallSigCacheInner {
                map: HashMap::new(),
                order: VecDeque::new(),
                shared_arcs: HashMap::new(),
                total_bytes: 0,
                ttl,
                max_entries: max_entries.max(1),
                max_bytes: max_bytes.max(1),
            }),
        }
    }

    /// 按完整隔离域（账号 + 主体 + 租户 + 会话 + 模型 + 工具名 + call_id）写入缓存（M8 / L1 / M10）。
    pub fn put_scoped(
        &self,
        scope: &CallSigScope,
        tool_name: &str,
        call_id: &str,
        sig: CachedCallSig,
    ) {
        let aid = scope.account_id.trim();
        let model = scope.upstream_model.trim();
        let cid = call_id.trim();
        if aid.is_empty() || model.is_empty() || cid.is_empty() {
            return;
        }
        let thought_sig = sig.thought_sig.filter(|s| !s.is_empty());
        let call_sig = sig.call_sig.filter(|s| !s.is_empty());
        if thought_sig.is_none() && call_sig.is_none() {
            return;
        }
        let clean_sig = CachedCallSig {
            thought_sig,
            call_sig,
        };
        let key = CallSigKey {
            account_id: aid.to_string(),
            subject_scope: scope.subject_scope.trim().to_string(),
            client_scope: scope.client_scope.trim().to_string(),
            conv_scope: scope.conv_scope.trim().to_string(),
            upstream_model: model.to_string(),
            tool_name: tool_name.trim().to_string(),
            call_id: cid.to_string(),
        };
        let now = Instant::now();
        let mut inner = self.inner.lock();
        Self::purge_expired_locked(&mut inner, now);

        // 若单条自身（key + 独占签名）即超出整个缓存字节预算，直接跳过而不清空缓存
        let standalone_bytes = Self::standalone_entry_bytes(&key, &clean_sig);
        if standalone_bytes > inner.max_bytes {
            return;
        }

        // L1: 若 key 已存在，先原地移除旧条目并扣减其字节数（释放槽位），不再误淘汰其他健康条目！
        if inner.map.contains_key(&key) {
            Self::remove_key_locked(&mut inner, &key);
        }

        loop {
            let incoming_delta = Self::additional_bytes_locked(&inner, &key, &clean_sig);
            let over_entries = inner.map.len() >= inner.max_entries;
            let over_bytes = inner.total_bytes.saturating_add(incoming_delta) > inner.max_bytes;
            if !over_entries && !over_bytes {
                break;
            }
            let Some(oldest) = inner.order.pop_front() else {
                break;
            };
            Self::remove_map_entry_locked(&mut inner, &oldest);
        }

        let expires_at = now + inner.ttl;
        Self::account_insert_locked(&mut inner, &key, &clean_sig);
        inner.order.push_back(key.clone());
        inner.map.insert(
            key,
            CachedEntry {
                sig: clean_sig,
                expires_at,
            },
        );
    }

    pub fn get_scoped(
        &self,
        scope: &CallSigScope,
        tool_name: &str,
        call_id: &str,
    ) -> Option<CachedCallSig> {
        let aid = scope.account_id.trim();
        let model = scope.upstream_model.trim();
        let cid = call_id.trim();
        if aid.is_empty() || model.is_empty() || cid.is_empty() {
            return None;
        }
        let key = CallSigKey {
            account_id: aid.to_string(),
            subject_scope: scope.subject_scope.trim().to_string(),
            client_scope: scope.client_scope.trim().to_string(),
            conv_scope: scope.conv_scope.trim().to_string(),
            upstream_model: model.to_string(),
            tool_name: tool_name.trim().to_string(),
            call_id: cid.to_string(),
        };
        let now = Instant::now();
        let mut inner = self.inner.lock();
        let expired = inner.map.get(&key).is_some_and(|e| e.expires_at <= now);
        if expired {
            Self::remove_key_locked(&mut inner, &key);
            return None;
        }
        let found = inner.map.get(&key).map(|e| e.sig.clone());
        if found.is_some() {
            if let Some(pos) = inner.order.iter().position(|k| k == &key) {
                inner.order.remove(pos);
                inner.order.push_back(key);
            }
        }
        found
    }

    /// 便捷入口（兼容轻量测试调用，默认空主体/租户/会话/工具名域）。
    pub fn put(&self, account_id: &str, upstream_model: &str, call_id: &str, sig: CachedCallSig) {
        let scope = CallSigScope {
            account_id: account_id.to_string(),
            upstream_model: upstream_model.to_string(),
            ..Default::default()
        };
        self.put_scoped(&scope, "", call_id, sig);
    }

    pub fn get(&self, account_id: &str, upstream_model: &str, call_id: &str) -> Option<CachedCallSig> {
        let scope = CallSigScope {
            account_id: account_id.to_string(),
            upstream_model: upstream_model.to_string(),
            ..Default::default()
        };
        self.get_scoped(&scope, "", call_id)
    }

    fn standalone_entry_bytes(key: &CallSigKey, sig: &CachedCallSig) -> usize {
        let mut total = key.byte_size();
        match (&sig.thought_sig, &sig.call_sig) {
            (Some(t), Some(c)) if arc_ptr_key(t) == arc_ptr_key(c) => {
                total = total.saturating_add(t.len());
            }
            (t, c) => {
                if let Some(s) = t {
                    total = total.saturating_add(s.len());
                }
                if let Some(s) = c {
                    total = total.saturating_add(s.len());
                }
            }
        }
        total
    }

    fn additional_bytes_locked(
        inner: &CallSigCacheInner,
        key: &CallSigKey,
        sig: &CachedCallSig,
    ) -> usize {
        let mut delta = key.byte_size();
        let mut counted_thought_ptr: Option<usize> = None;
        if let Some(t) = &sig.thought_sig {
            let ptr = arc_ptr_key(t);
            counted_thought_ptr = Some(ptr);
            if !inner.shared_arcs.contains_key(&ptr) {
                delta = delta.saturating_add(t.len());
            }
        }
        if let Some(c) = &sig.call_sig {
            let ptr = arc_ptr_key(c);
            if counted_thought_ptr != Some(ptr) && !inner.shared_arcs.contains_key(&ptr) {
                delta = delta.saturating_add(c.len());
            }
        }
        delta
    }

    fn account_arc_inc(inner: &mut CallSigCacheInner, s: &Arc<str>) {
        let ptr = arc_ptr_key(s);
        let entry = inner.shared_arcs.entry(ptr).or_insert((s.len(), 0));
        if entry.1 == 0 {
            inner.total_bytes = inner.total_bytes.saturating_add(entry.0);
        }
        entry.1 += 1;
    }

    fn account_arc_dec(inner: &mut CallSigCacheInner, s: &Arc<str>) {
        let ptr = arc_ptr_key(s);
        if let Some((len, count)) = inner.shared_arcs.get_mut(&ptr) {
            if *count <= 1 {
                let freed = *len;
                inner.shared_arcs.remove(&ptr);
                inner.total_bytes = inner.total_bytes.saturating_sub(freed);
            } else {
                *count -= 1;
            }
        }
    }

    fn account_insert_locked(inner: &mut CallSigCacheInner, key: &CallSigKey, sig: &CachedCallSig) {
        inner.total_bytes = inner.total_bytes.saturating_add(key.byte_size());
        if let Some(t) = &sig.thought_sig {
            Self::account_arc_inc(inner, t);
        }
        if let Some(c) = &sig.call_sig {
            Self::account_arc_inc(inner, c);
        }
    }

    fn remove_map_entry_locked(inner: &mut CallSigCacheInner, key: &CallSigKey) {
        if let Some(old) = inner.map.remove(key) {
            inner.total_bytes = inner.total_bytes.saturating_sub(key.byte_size());
            if let Some(t) = &old.sig.thought_sig {
                Self::account_arc_dec(inner, t);
            }
            if let Some(c) = &old.sig.call_sig {
                Self::account_arc_dec(inner, c);
            }
        }
    }

    fn remove_key_locked(inner: &mut CallSigCacheInner, key: &CallSigKey) {
        Self::remove_map_entry_locked(inner, key);
        if let Some(pos) = inner.order.iter().position(|k| k == key) {
            inner.order.remove(pos);
        }
    }

    fn purge_expired_locked(inner: &mut CallSigCacheInner, now: Instant) {
        while let Some(front) = inner.order.front() {
            let is_expired = inner
                .map
                .get(front)
                .is_none_or(|e| e.expires_at <= now);
            if is_expired {
                let Some(k) = inner.order.pop_front() else {
                    break;
                };
                Self::remove_map_entry_locked(inner, &k);
            } else {
                break;
            }
        }
    }

    #[cfg(test)]
    pub(crate) fn len(&self) -> usize {
        self.inner.lock().map.len()
    }

    #[cfg(test)]
    pub(crate) fn total_bytes(&self) -> usize {
        self.inner.lock().total_bytes
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_acc(id: &str, rt: &str, sub: Option<&str>) -> Account {
        let mut extra = BTreeMap::new();
        extra.insert("refresh_token".into(), serde_json::json!(rt));
        if let Some(s) = sub {
            extra.insert("sub".into(), serde_json::json!(s));
        }
        Account {
            account_id: id.into(),
            provider: "google-plan".into(),
            max_concurrency: 1,
            disabled: false,
            created_at: 0,
            extra,
        }
    }

    #[test]
    fn wrap_unwrap_roundtrip_is_opaque_and_binds_thinking_text() {
        let k1 = key_for_account_model("acc-1", "gemini-4-hydrogen");
        let k2 = key_for_account_model("acc-2", "gemini-4-hydrogen");
        let mut p = Payload {
            sig: "opaque-thought-sig".into(),
            call_sigs: BTreeMap::new(),
        };
        p.call_sigs.insert("call_a".into(), "sig-call-a".into());

        let wrapped = wrap_with_thinking(&k1, "Checking file foo.rs", &p);
        assert!(is_google_plan_signature(&wrapped));
        assert!(
            !wrapped.contains("gplan1"),
            "external signature must not leak gplan1 prefix: {wrapped}"
        );
        assert!(
            !wrapped.contains('.'),
            "opaque envelope must not expose dotted plaintext structure: {wrapped}"
        );
        // Raw decoded bytes must not contain plaintext JSON or raw Google signature
        let decoded = URL_SAFE_NO_PAD
            .decode(wrapped.strip_prefix(OPAQUE_PREFIX).unwrap())
            .expect("valid base64url");
        let decoded_lossy = String::from_utf8_lossy(&decoded);
        assert!(!decoded_lossy.contains("opaque-thought-sig"));
        assert!(!decoded_lossy.contains("call_a"));

        // Exact thinking text (whitespace trimmed) succeeds
        assert_eq!(
            unwrap_with_thinking(&k1, "  Checking file foo.rs  ", &wrapped),
            Some(p.clone())
        );
        // Tampered thinking text MUST fail authentication!
        assert_eq!(
            unwrap_with_thinking(&k1, "Checking file bar.rs", &wrapped),
            None,
            "tampered thinking text must fail AEAD verification"
        );
        assert_eq!(
            unwrap_with_thinking(&k1, "", &wrapped),
            None,
            "missing thinking text must fail AEAD verification"
        );
        // Different account fails
        assert_eq!(
            unwrap_with_thinking(&k2, "Checking file foo.rs", &wrapped),
            None
        );
        // Randomized nonce: two wraps produce distinct ciphertexts
        let wrapped2 = wrap_with_thinking(&k1, "Checking file foo.rs", &p);
        assert_ne!(wrapped, wrapped2);
        assert_eq!(
            unwrap_with_thinking(&k1, "Checking file foo.rs", &wrapped2),
            Some(p)
        );

        // Legacy gplan1. prefix is still recognized for cross-lane stripping, but rejected for unwrap
        assert!(is_google_plan_signature("gplan1.abc.def"));
        assert!(!is_google_plan_signature("ErUBCkYICBgC"));
        assert_eq!(unwrap(&k1, "gplan1.abc.def"), None);
        assert_eq!(unwrap(&k1, "agyw1.abc.def"), None);
    }

    #[test]
    fn stable_key_survives_refresh_token_rotation_and_rejects_empty_inputs() {
        let acc_before = sample_acc("acc-1", "rt-old", Some("10001"));
        let acc_after_rt_rotate = sample_acc("acc-1", "rt-brand-new", Some("10001"));
        let k_before = key_for_account(&acc_before, "gemini-4-neon").expect("key");
        let k_after = key_for_account(&acc_after_rt_rotate, "gemini-4-neon").expect("key");
        assert_eq!(
            k_before, k_after,
            "sig_key must stay stable across refresh_token rotation / 7d reauth"
        );

        let k_other_model = key_for_account(&acc_before, "gemini-4-hydrogen").expect("key");
        assert_ne!(k_before, k_other_model, "sig_key must isolate models");

        let empty_acc = sample_acc("", "rt-1", None);
        assert!(key_for_account(&empty_acc, "gemini-4-neon").is_none());
        assert!(derive_key(b"", "acc-1", "gemini-4-neon").is_none());
        assert!(derive_key(b"seed", "", "gemini-4-neon").is_none());
        assert!(derive_key(b"seed", "acc-1", "").is_none());
    }

    #[test]
    fn call_sig_cache_isolates_account_model_respects_lru_and_ttl() {
        let cache = CallSigCache::with_limits(Duration::from_millis(80), 2);
        cache.put(
            "acc-1",
            "gemini-4-hydrogen",
            "call_1",
            CachedCallSig {
                thought_sig: Some("ts-1".into()),
                call_sig: Some("cs-1".into()),
            },
        );
        cache.put(
            "acc-1",
            "gemini-4-hydrogen",
            "call_2",
            CachedCallSig {
                thought_sig: Some("ts-2".into()),
                call_sig: None,
            },
        );
        // Touch call_1 so call_2 becomes LRU
        assert_eq!(
            cache.get("acc-1", "gemini-4-hydrogen", "call_1").unwrap().call_sig.as_deref(),
            Some("cs-1")
        );
        // Isolated by account and model
        assert!(cache.get("acc-2", "gemini-4-hydrogen", "call_1").is_none());
        assert!(cache.get("acc-1", "gemini-4-neon", "call_1").is_none());

        // Inserting call_3 evicts LRU (call_2), preserving MRU (call_1)
        cache.put(
            "acc-1",
            "gemini-4-hydrogen",
            "call_3",
            CachedCallSig {
                thought_sig: Some("ts-3".into()),
                call_sig: None,
            },
        );
        assert_eq!(cache.len(), 2);
        assert!(cache.get("acc-1", "gemini-4-hydrogen", "call_1").is_some());
        assert!(cache.get("acc-1", "gemini-4-hydrogen", "call_2").is_none());
        assert!(cache.get("acc-1", "gemini-4-hydrogen", "call_3").is_some());

        // TTL expiry
        std::thread::sleep(Duration::from_millis(100));
        assert!(cache.get("acc-1", "gemini-4-hydrogen", "call_1").is_none());
    }

    #[test]
    fn call_sig_cache_scopes_tenant_subject_conv_fixes_update_eviction_and_bounds_bytes() {
        // L1: Updating an existing key at full capacity must NOT evict another live entry
        let cache = CallSigCache::with_limits(Duration::from_secs(60), 2);
        cache.put(
            "acc-1",
            "gemini-4-hydrogen",
            "call_a",
            CachedCallSig {
                thought_sig: Some(Arc::from("ts-a1")),
                call_sig: None,
            },
        );
        cache.put(
            "acc-1",
            "gemini-4-hydrogen",
            "call_b",
            CachedCallSig {
                thought_sig: Some(Arc::from("ts-b1")),
                call_sig: None,
            },
        );
        cache.put(
            "acc-1",
            "gemini-4-hydrogen",
            "call_a",
            CachedCallSig {
                thought_sig: Some(Arc::from("ts-a2")),
                call_sig: None,
            },
        );
        assert_eq!(cache.len(), 2, "updating existing key at capacity must keep both entries");
        assert_eq!(
            cache.get("acc-1", "gemini-4-hydrogen", "call_a").unwrap().thought_sig.as_deref(),
            Some("ts-a2")
        );
        assert_eq!(
            cache.get("acc-1", "gemini-4-hydrogen", "call_b").unwrap().thought_sig.as_deref(),
            Some("ts-b1")
        );

        // M8: Scoped isolation across client_scope, subject_scope, conv_scope, and tool_name
        let scoped = CallSigCache::default();
        let scope_a = CallSigScope {
            account_id: "acc-1".into(),
            subject_scope: "sub-a".into(),
            client_scope: "tenant-1".into(),
            conv_scope: "conv-1".into(),
            upstream_model: "gemini-4-hydrogen".into(),
        };
        scoped.put_scoped(
            &scope_a,
            "read_file",
            "call_1",
            CachedCallSig {
                thought_sig: Some(Arc::from("secret-tenant1-sig")),
                call_sig: None,
            },
        );
        assert!(scoped.get_scoped(&scope_a, "read_file", "call_1").is_some());
        // Different tenant
        let mut scope_other_tenant = scope_a.clone();
        scope_other_tenant.client_scope = "tenant-2".into();
        assert!(scoped.get_scoped(&scope_other_tenant, "read_file", "call_1").is_none());
        // Different subject (account rebound to another Google user)
        let mut scope_rebound = scope_a.clone();
        scope_rebound.subject_scope = "sub-b".into();
        assert!(scoped.get_scoped(&scope_rebound, "read_file", "call_1").is_none());
        // Different conversation
        let mut scope_other_conv = scope_a.clone();
        scope_other_conv.conv_scope = "conv-2".into();
        assert!(scoped.get_scoped(&scope_other_conv, "read_file", "call_1").is_none());
        // Different tool name
        assert!(scoped.get_scoped(&scope_a, "bash", "call_1").is_none());

        // M10: Shared Arc<str> thought_sig across many parallel calls counts once in byte budget,
        // while distinct huge entries enforce max_bytes eviction cleanly
        let shared_big: Arc<str> = Arc::from("x".repeat(4096));
        let budget_cache = CallSigCache::with_limits_and_bytes(Duration::from_secs(60), 100, 8192);
        for i in 0..32 {
            budget_cache.put(
                "acc-1",
                "gemini-4-hydrogen",
                &format!("call_{i}"),
                CachedCallSig {
                    thought_sig: Some(Arc::clone(&shared_big)),
                    call_sig: None,
                },
            );
        }
        assert_eq!(budget_cache.len(), 32, "shared Arc<str> should not multiply byte budget 32x");
        assert!(
            budget_cache.total_bytes() < 6000,
            "shared 4 KiB Arc counted once, got {} bytes",
            budget_cache.total_bytes()
        );

        // Distinct 4 KiB entries in 8 KiB budget must evict older entries to stay <= 8192 bytes
        for i in 0..5 {
            budget_cache.put(
                "acc-1",
                "gemini-4-hydrogen",
                &format!("distinct_{i}"),
                CachedCallSig {
                    thought_sig: Some(Arc::from(format!("{i}:{}", "y".repeat(4000)))),
                    call_sig: None,
                },
            );
        }
        assert!(
            budget_cache.total_bytes() <= 8192,
            "byte budget exceeded: {}",
            budget_cache.total_bytes()
        );
        assert!(budget_cache.len() <= 2);
    }

    #[test]
    fn thinking_digest_matches_trimmed_full_sha256_across_arbitrary_chunks() {
        let full = "  \n\t  First line  \n\u{3000}second line\t\n  ";
        let expected: [u8; 32] = Sha256::digest(full.trim().as_bytes()).into();
        let mut digest = ThinkingDigest::new();
        // Feed 1 char at a time to stress whitespace transitions & UTF-8 boundaries
        for ch in full.chars() {
            let mut buf = [0u8; 4];
            digest.push_str(ch.encode_utf8(&mut buf));
        }
        assert_eq!(digest.finalize(), Some(expected));

        // Verify AEAD wrap_with_thinking_digest interoperates with unwrap_with_thinking
        let key = derive_key(b"seed", "acc-1", "gemini-4-hydrogen").unwrap();
        let wrapped = wrap_with_thinking_digest(
            &key,
            &expected,
            &Payload {
                sig: "raw-sig".into(),
                call_sigs: BTreeMap::new(),
            },
        );
        let unpacked = unwrap_with_thinking(&key, full, &wrapped).expect("digest unwrap ok");
        assert_eq!(unpacked.sig, "raw-sig");
    }

    #[test]
    fn sig_secret_precedence_redacted_debug_and_explicit_key_derivation() {
        let s_env = resolve_sig_secret_with_env(Some("env-secret-1"), Some("cfg-secret-1"));
        let s_env_only = resolve_sig_secret_with_env(Some("env-secret-1"), None);
        let s_cfg = resolve_sig_secret_with_env(Some("   "), Some("cfg-secret-1"));
        let s_cfg_2 = resolve_sig_secret_with_env(None, Some("cfg-secret-1"));
        let s_fallback = resolve_sig_secret_with_env(None, Some("  "));

        assert!(
            s_env == s_env_only,
            "GOOGLE_PLAN_SIG_SECRET env takes precedence over cfg"
        );
        assert!(s_env != s_cfg, "env secret must differ from cfg secret");
        assert!(
            s_cfg == s_cfg_2,
            "same cfg sig_secret yields identical root secret"
        );
        assert!(
            s_fallback == *process_sig_secret(),
            "blank env/cfg falls back to process secret"
        );

        let wrapped_secret = SigSecret::new(s_cfg);
        let dbg = format!("{wrapped_secret:?}");
        assert_eq!(dbg, "SigSecret([REDACTED])");

        let acc = sample_acc("acc-persist", "rt-1", Some("sub-42"));
        let k1 = key_for_account_with_secret(&s_cfg, &acc, "gemini-4-hydrogen").unwrap();
        let k2 = key_for_account_model_with_secret(&s_cfg, "acc-persist", Some("sub-42"), "gemini-4-hydrogen");
        assert!(k1 == k2, "explicit secret helpers must derive identical key");
        let k_other = key_for_account_model_with_secret(&s_env, "acc-persist", Some("sub-42"), "gemini-4-hydrogen");
        assert!(k1 != k_other, "distinct root secrets must derive distinct keys");
    }

    /// 精确复刻升级前（`a422ebf`）的 `gplan1.` 打包算法，用于验证只读兼容解包逐比特一致。
    fn test_wrap_legacy_gplan1_a422ebf(refresh_token: &str, upstream_model: &str, payload: &Payload) -> String {
        let key = legacy_gplan1_key(refresh_token, upstream_model).expect("non-empty rt/model");
        let body = URL_SAFE_NO_PAD.encode(serde_json::to_vec(payload).unwrap());
        let mut ipad = [0x36u8; 64];
        let mut opad = [0x5cu8; 64];
        for (i, k) in key.iter().enumerate() {
            ipad[i] ^= k;
            opad[i] ^= k;
        }
        let mut inner = Sha256::new();
        inner.update(ipad);
        inner.update(body.as_bytes());
        let inner_hash = inner.finalize();
        let mut outer = Sha256::new();
        outer.update(opad);
        outer.update(inner_hash);
        let mac = outer.finalize();
        format!("{LEGACY_PREFIX}{body}.{}", URL_SAFE_NO_PAD.encode(&mac[..16]))
    }

    #[test]
    fn legacy_gplan1_read_only_unwrap_and_strict_isolation() {
        let mut call_sigs = BTreeMap::new();
        call_sigs.insert("call_1".into(), "fc-sig-legacy".into());
        let payload = Payload {
            sig: "google-thought-sig-legacy".into(),
            call_sigs,
        };
        let legacy_sig = test_wrap_legacy_gplan1_a422ebf("rt-prod-1", "gemini-4-neon", &payload);
        assert!(legacy_sig.starts_with(LEGACY_PREFIX));
        assert!(is_google_plan_signature(&legacy_sig));

        let acc = sample_acc("acc-1", "rt-prod-1", Some("sub-1"));
        let aead_key = key_for_account(&acc, "gemini-4-neon").expect("aead key");
        let legacy_key = legacy_gplan1_key_for_account(&acc, "gemini-4-neon").expect("legacy key");

        // 1. Valid legacy gplan1. unwraps cleanly regardless of thinking text (old format had no AAD)
        assert_eq!(unwrap_legacy_gplan1(&legacy_key, &legacy_sig), Some(payload.clone()));
        assert_eq!(
            unwrap_with_thinking_and_legacy(&aead_key, Some(&legacy_key), "any summary", &legacy_sig),
            Some(payload.clone())
        );

        // 2. Without legacy key, gplan1. is rejected
        assert_eq!(
            unwrap_with_thinking_and_legacy(&aead_key, None, "any summary", &legacy_sig),
            None
        );

        // 3. Wrong model / wrong RT / tampered body / tampered MAC / truncated MAC all rejected
        let wrong_model_key = legacy_gplan1_key("rt-prod-1", "gemini-4-hydrogen").unwrap();
        let wrong_rt_key = legacy_gplan1_key("rt-other", "gemini-4-neon").unwrap();
        assert_eq!(unwrap_legacy_gplan1(&wrong_model_key, &legacy_sig), None);
        assert_eq!(unwrap_legacy_gplan1(&wrong_rt_key, &legacy_sig), None);

        let mut tampered_body = legacy_sig.clone();
        tampered_body.replace_range(7..8, if &legacy_sig[7..8] == "A" { "B" } else { "A" });
        assert_eq!(unwrap_legacy_gplan1(&legacy_key, &tampered_body), None);

        let mut tampered_mac = legacy_sig.clone();
        let last = tampered_mac.pop().unwrap();
        tampered_mac.push(if last == 'A' { 'B' } else { 'A' });
        assert_eq!(unwrap_legacy_gplan1(&legacy_key, &tampered_mac), None);

        assert_eq!(unwrap_legacy_gplan1(&legacy_key, "gplan1.onlybody"), None);
        assert_eq!(unwrap_legacy_gplan1(&legacy_key, "gplan1.."), None);
        assert_eq!(unwrap_legacy_gplan1(&legacy_key, "gplan1.abc.short"), None);

        // 4. Empty refresh_token / empty model never degrade to empty key
        assert!(legacy_gplan1_key("", "gemini-4-neon").is_none());
        assert!(legacy_gplan1_key("   ", "gemini-4-neon").is_none());
        assert!(legacy_gplan1_key("rt-1", "").is_none());
        assert!(legacy_gplan1_key_for_account(&sample_acc("acc-1", "   ", None), "gemini-4-neon").is_none());

        // 5. Mixed Eg_1 + gplan1. through unified helper, and new wrap NEVER emits gplan1.
        let eg1 = wrap_with_thinking(&aead_key, "new thought", &payload);
        assert!(eg1.starts_with(OPAQUE_PREFIX));
        assert!(!eg1.starts_with(LEGACY_PREFIX));
        assert_eq!(
            unwrap_with_thinking_and_legacy(&aead_key, Some(&legacy_key), "new thought", &eg1),
            Some(payload)
        );
        assert_eq!(
            unwrap_with_thinking_and_legacy(&aead_key, Some(&legacy_key), "tampered", &eg1),
            None,
            "Eg_1 must still enforce thinking AAD even when legacy_key is supplied"
        );
    }
}
