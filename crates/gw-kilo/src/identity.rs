//! Kilo CLI `v7.9.0` 账号冻结身份与多子系统精确请求头白名单。
//!
//! 实测基线（2026-12-21，三轮 362 次 HTTP 抓包）：
//! - UTS / Profile：`User-Agent: kilo/7.9.0`；
//! - Models Catalog (`GET /api/v1/models`)：`User-Agent: opencode-kilo-provider/7.9.0`，不带 `X-KILOCODE-*`；
//! - Responses Inference (`POST /api/v1/responses`)：
//!   `User-Agent: Kilo-Code/7.9.0 ai-sdk/provider-utils/4.0.40 runtime/bun/1.4.4`，
//!   严格固定顺序与混合大小写：
//!   `Authorization`, `Content-Type`, `User-Agent`, `X-KILOCODE-EDITORNAME`, `X-KILOCODE-FEATURE`,
//!   (`X-KILOCODE-ORGANIZATIONID`), `http-referer`, `x-kilocode-machineid`, `x-kilocode-mode`,
//!   (`x-kilocode-parent-taskid`), (`x-kilocode-projectid`), `x-kilocode-taskid`,
//!   (`x-parent-session-id`), `x-session-affinity`, `x-session-id`, `x-title`,
//!   `Connection`, `Accept`, `Host`, `Accept-Encoding`, `Content-Length`。

use std::collections::HashMap;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use gw_core::account::Account;
use parking_lot::Mutex;
use ring::rand::{SecureRandom, SystemRandom};
use sha2::{Digest, Sha256};

pub const KILO_CLI_VERSION: &str = "7.9.0";
pub const KILO_UTS_CLIENT_ID: &str = "kilo-cli";

pub const UA_UTS_AND_PROFILE: &str = "kilo/7.9.0";
pub const UA_MODELS_CATALOG: &str = "opencode-kilo-provider/7.9.0";
pub const UA_RESPONSES_INFERENCE: &str =
    "Kilo-Code/7.9.0 ai-sdk/provider-utils/4.0.40 runtime/bun/1.4.4";

pub const HEADER_EDITOR_NAME_VALUE: &str = "Kilo CLI 7.9.0";
pub const HEADER_FEATURE_VALUE: &str = "cli";
pub const HEADER_REFERER_VALUE: &str = "https://kilocode.ai";
pub const HEADER_TITLE_VALUE: &str = "Kilo Code";
pub const ACCEPT_ENCODING_BUN: &str = "gzip, deflate, br, zstd";

/// 每个 Kilo 账号冻结的设备身份上下文。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct KiloIdentity {
    /// 持久化 UUIDv4（`account.extra["machine_id"]`，无则按 `account_id` 确定性派生 UUIDv4 形态，绝不按请求抖动）。
    pub machine_id: String,
    /// 可选团队/组织 ID（个人号为 `None`）。
    pub organization_id: Option<String>,
}

impl KiloIdentity {
    pub fn from_account(account: &Account) -> Self {
        let machine_id = account
            .extra_str("machine_id")
            .map(str::trim)
            .and_then(|s| uuid::Uuid::parse_str(s).ok())
            .map(|u| u.hyphenated().to_string())
            .unwrap_or_else(|| deterministic_machine_uuid(&account.account_id));
        let organization_id = account
            .extra_str("organization_id")
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned);
        Self {
            machine_id,
            organization_id,
        }
    }
}

/// 当存量账号未显式填 `machine_id` 时，按 `account_id` 确定性生成固定 UUIDv4 形态（同号跨重启恒定）。
pub fn deterministic_machine_uuid(account_id: &str) -> String {
    let digest = Sha256::digest(format!("gw-kilo:machine-id:v1:{account_id}").as_bytes());
    let mut bytes = [0u8; 16];
    bytes.copy_from_slice(&digest[..16]);
    bytes[6] = (bytes[6] & 0x0f) | 0x40; // version 4
    bytes[8] = (bytes[8] & 0x3f) | 0x80; // RFC 4122 variant
    uuid::Uuid::from_bytes(bytes).to_string()
}

const SESSION_ID_CACHE_MAX_ENTRIES: usize = 8192;
const SESSION_ID_CACHE_TTL: Duration = Duration::from_secs(24 * 3600);

/// 按官方 `Kilo-Org/kilocode v7.9.0`（`packages/opencode/src/id/id.ts:52-71`，`Identifier.descending("session")`）
/// 精确位级算法构造单条 `ses_<12位小写hex><14位base62>`：
/// - `encoded = (timestamp_ms << 12) + counter`（`counter` 从 1 起步，每毫秒内单调递增）
/// - 取 `!encoded` 低 48 bit（6 字节大端转 12 位小写 hex，使实测前导字节与末 3 位 `ffe/ffd/ffc` 与官方统计分布完全一致）
/// - 追加 14 位 base62 随机后缀（`bytes[i] % 62`）。
pub fn format_descending_kilo_session_id(
    timestamp_ms: u64,
    counter: u16,
    random_14_bytes: &[u8; 14],
) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    const ALPHABET: &[u8; 62] = b"0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz";

    let c = (counter as u64).clamp(1, 0x0fff);
    let encoded = timestamp_ms.wrapping_shl(12).wrapping_add(c);
    let inverted = (!encoded) & 0x0000_ffff_ffff_ffff_u64;
    let be = inverted.to_be_bytes();

    let mut out = String::with_capacity(30);
    out.push_str("ses_");
    for &b in &be[2..8] {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    for &b in random_14_bytes {
        out.push(ALPHABET[(b as usize) % ALPHABET.len()] as char);
    }
    out
}

/// `KiloProvider` 内有界会话 ID 映射表：
/// - 首次见到某 `session_seed` 时按官方真实毫秒递减时间戳 + 单调计数器 + CSPRNG 生成 `ses_*`（统计分布与真机 `kilo v7.9.0` 一致）；
/// - 同会话后续轮次稳定复用缓存值（刷新活跃时间戳），保障 Kilo Gateway 派生恒定 `prompt_cache_key`（实测 96.4%–99.7% 缓存命中）。
pub struct KiloSessionIdCache {
    inner: Mutex<SessionIdCacheState>,
    rng: SystemRandom,
    max_entries: usize,
    ttl: Duration,
}

struct SessionIdCacheState {
    last_timestamp_ms: u64,
    counter: u16,
    entries: HashMap<String, (String, Instant)>,
}

impl Default for KiloSessionIdCache {
    fn default() -> Self {
        Self::new(SESSION_ID_CACHE_MAX_ENTRIES, SESSION_ID_CACHE_TTL)
    }
}

impl KiloSessionIdCache {
    pub fn new(max_entries: usize, ttl: Duration) -> Self {
        Self {
            inner: Mutex::new(SessionIdCacheState {
                last_timestamp_ms: 0,
                counter: 0,
                entries: HashMap::new(),
            }),
            rng: SystemRandom::new(),
            max_entries: max_entries.max(1),
            ttl,
        }
    }

    fn current_unix_ms() -> u64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(1_797_855_745_508)
    }

    /// 对齐 id.ts:55-59：同一毫秒内递增 counter（1..=4095），满 4095 时推进 1ms 防 12-bit 溢出；
    /// NTP 回调（`now_ms < last_timestamp_ms`）时保持单调递减，不回退。
    fn next_ts_and_counter(st: &mut SessionIdCacheState, now_ms: u64) -> (u64, u16) {
        let ts_ms = if now_ms > st.last_timestamp_ms {
            st.last_timestamp_ms = now_ms;
            st.counter = 1;
            now_ms
        } else if st.counter < 0x0fff {
            st.counter += 1;
            st.last_timestamp_ms
        } else {
            st.last_timestamp_ms = st.last_timestamp_ms.saturating_add(1);
            st.counter = 1;
            st.last_timestamp_ms
        };
        (ts_ms, st.counter)
    }

    fn format_next(&self, ts_ms: u64, counter: u16, fallback_seed: &str) -> String {
        let mut rand_bytes = [0u8; 14];
        if self.rng.fill(&mut rand_bytes).is_err() {
            let digest = Sha256::digest(
                format!("gw-kilo:fallback:{ts_ms}:{counter}:{fallback_seed}").as_bytes(),
            );
            rand_bytes.copy_from_slice(&digest[..14]);
        }
        format_descending_kilo_session_id(ts_ms, counter, &rand_bytes)
    }

    /// 为无会话键的一次性请求生成官方递减形态 `ses_*`，不写入缓存表，防止无状态流量驱逐真实多轮会话。
    pub fn create_ephemeral(&self) -> String {
        self.create_ephemeral_at(Self::current_unix_ms())
    }

    pub fn create_ephemeral_at(&self, now_ms: u64) -> String {
        let (ts_ms, counter) = {
            let mut st = self.inner.lock();
            Self::next_ts_and_counter(&mut st, now_ms)
        };
        self.format_next(ts_ms, counter, "ephemeral")
    }

    /// 查表命中则复用（保前缀缓存），未命中则以当前真实毫秒时钟生成官方递减形态 `ses_*`。
    pub fn get_or_create(&self, session_seed: &str) -> String {
        self.get_or_create_at(session_seed, Self::current_unix_ms(), Instant::now())
    }

    pub fn get_or_create_at(&self, session_seed: &str, now_ms: u64, now_inst: Instant) -> String {
        let mut st = self.inner.lock();
        if let Some((existing, last_used)) = st.entries.get_mut(session_seed) {
            if now_inst.saturating_duration_since(*last_used) < self.ttl {
                *last_used = now_inst;
                return existing.clone();
            }
        }

        // 先回收过期条目；若仍满上限，驱逐最久未活跃条目
        if st.entries.len() >= self.max_entries {
            let ttl = self.ttl;
            st.entries
                .retain(|_, (_, ts)| now_inst.saturating_duration_since(*ts) < ttl);
            while st.entries.len() >= self.max_entries {
                let Some(oldest_key) = st
                    .entries
                    .iter()
                    .min_by_key(|(_, (_, ts))| *ts)
                    .map(|(k, _)| k.clone())
                else {
                    break;
                };
                st.entries.remove(&oldest_key);
            }
        }

        let (ts_ms, counter) = Self::next_ts_and_counter(&mut st, now_ms);
        let sid = self.format_next(ts_ms, counter, session_seed);
        st.entries.insert(session_seed.to_owned(), (sid.clone(), now_inst));
        sid
    }
}

/// 无状态确定性派生与官方 `kilo v7.9.0`（`packages/opencode/src/id/id.ts:52-71`）同形态会话 ID
/// （保留供纯离线确定性单测使用；运行时 `KiloProvider` 使用带真实毫秒时钟的 `KiloSessionIdCache`）。
pub fn derive_kilo_session_id(session_seed: &str) -> String {
    let digest = Sha256::digest(format!("gw-kilo:session-id:v2:{session_seed}").as_bytes());
    // 确定性映射到 2026-12 附近的毫秒窗 + counter=1，确保无状态派生也满足真实递减分布（末三位 ffe）
    let offset_ms = u32::from_be_bytes([digest[0], digest[1], digest[2], digest[3]]) as u64
        % (30 * 24 * 3600 * 1000);
    let ts_ms = 1_797_855_745_508_u64.saturating_add(offset_ms);
    let mut rand_bytes = [0u8; 14];
    rand_bytes.copy_from_slice(&digest[6..20]);
    format_descending_kilo_session_id(ts_ms, 1, &rand_bytes)
}

/// 构造 `POST uts.kiloapps.io/*`（`/device_authorization`, `/token`, `/introspect`, `/revoke`）精确头序。
pub fn build_uts_headers(dpop_proof: Option<&str>) -> Vec<(String, String)> {
    let mut headers = Vec::with_capacity(6);
    if let Some(dpop) = dpop_proof {
        headers.push(("DPoP".to_owned(), dpop.to_owned()));
    }
    headers.push((
        "Content-Type".to_owned(),
        "application/x-www-form-urlencoded;charset=UTF-8".to_owned(),
    ));
    headers.push(("Connection".to_owned(), "keep-alive".to_owned()));
    headers.push(("User-Agent".to_owned(), UA_UTS_AND_PROFILE.to_owned()));
    headers.push(("Accept".to_owned(), "*/*".to_owned()));
    // Host / Accept-Encoding / Content-Length 由 transport 层按固定尾部位置补齐
    headers
}

/// 构造 `GET app.kilo.ai/api/profile` 精确头序（无 `DPoP`，对齐 R1 #27 与 R4 #20）。
pub fn build_profile_headers(kilo_api_access_token: &str) -> Vec<(String, String)> {
    vec![
        (
            "Authorization".to_owned(),
            format!("Bearer {kilo_api_access_token}"),
        ),
        ("Connection".to_owned(), "keep-alive".to_owned()),
        ("User-Agent".to_owned(), UA_UTS_AND_PROFILE.to_owned()),
        ("Accept".to_owned(), "*/*".to_owned()),
    ]
}

/// 构造 `GET app.kilo.ai/api/profile?client_context=v1` 精确头序（对齐 R1 #28 与 `kg_api_client_context.ts:220`：
/// `Accept: application/json` 显式居首，其次 `Authorization` / `Connection` / `User-Agent`）。
pub fn build_profile_client_context_headers(kilo_api_access_token: &str) -> Vec<(String, String)> {
    vec![
        ("Accept".to_owned(), "application/json".to_owned()),
        (
            "Authorization".to_owned(),
            format!("Bearer {kilo_api_access_token}"),
        ),
        ("Connection".to_owned(), "keep-alive".to_owned()),
        ("User-Agent".to_owned(), UA_UTS_AND_PROFILE.to_owned()),
    ]
}

/// 构造 `GET ai-gateway.kilo.ai/api/v1/models` 精确头序（无 `DPoP`，无 `X-KILOCODE-*` 推理头；
/// 组织号按 `kg_api_constants.ts:98` 带全大写 `X-KILOCODE-ORGANIZATIONID`）。
pub fn build_models_headers(
    gateway_access_token: &str,
    organization_id: Option<&str>,
) -> Vec<(String, String)> {
    let mut headers = vec![
        (
            "Authorization".to_owned(),
            format!("Bearer {gateway_access_token}"),
        ),
        ("Content-Type".to_owned(), "application/json".to_owned()),
        ("User-Agent".to_owned(), UA_MODELS_CATALOG.to_owned()),
    ];
    if let Some(org) = organization_id.map(str::trim).filter(|s| !s.is_empty()) {
        headers.push(("X-KILOCODE-ORGANIZATIONID".to_owned(), org.to_owned()));
    }
    headers.push(("Connection".to_owned(), "keep-alive".to_owned()));
    headers.push(("Accept".to_owned(), "*/*".to_owned()));
    headers
}

/// `POST ai-gateway.kilo.ai/api/v1/responses` 的可选路由头。
#[derive(Clone, Debug, Default)]
pub struct ResponsesHeaderContext<'a> {
    pub mode: &'a str,
    pub task_id: &'a str,
    pub parent_task_id: Option<&'a str>,
    pub project_id: Option<&'a str>,
}

/// 构造 `POST ai-gateway.kilo.ai/api/v1/responses` 精确顺序与大小写白名单头。
///
/// 严格对齐三轮实测基线（#49/#73/#89/#44/#75）：
/// 仅 `Authorization` / `Content-Type` / `User-Agent` / `X-KILOCODE-EDITORNAME` /
/// `X-KILOCODE-FEATURE` 使用大写或首字母大写，其余 `http-referer`、`x-kilocode-*`、
/// `x-session-*`、`x-title` 保持小写；绝不透传下游客户端任何未知头或 `Cookie`。
pub fn build_responses_headers(
    gateway_access_token: &str,
    identity: &KiloIdentity,
    ctx: &ResponsesHeaderContext<'_>,
) -> Vec<(String, String)> {
    let mode = match ctx.mode.trim() {
        "code" | "ask" | "explore" | "architect" | "debug" => ctx.mode.trim(),
        _ => "code",
    };
    let mut headers = Vec::with_capacity(16);
    headers.push((
        "Authorization".to_owned(),
        format!("Bearer {gateway_access_token}"),
    ));
    headers.push(("Content-Type".to_owned(), "application/json".to_owned()));
    headers.push(("User-Agent".to_owned(), UA_RESPONSES_INFERENCE.to_owned()));
    headers.push((
        "X-KILOCODE-EDITORNAME".to_owned(),
        HEADER_EDITOR_NAME_VALUE.to_owned(),
    ));
    headers.push((
        "X-KILOCODE-FEATURE".to_owned(),
        HEADER_FEATURE_VALUE.to_owned(),
    ));
    // 对齐 `kg_api_constants.ts:98` + Bun Headers ASCII 排序：全大写 `X-KILOCODE-ORGANIZATIONID` 位于 `http-referer` 之前
    if let Some(org) = identity.organization_id.as_deref() {
        headers.push(("X-KILOCODE-ORGANIZATIONID".to_owned(), org.to_owned()));
    }
    headers.push(("http-referer".to_owned(), HEADER_REFERER_VALUE.to_owned()));
    headers.push((
        "x-kilocode-machineid".to_owned(),
        identity.machine_id.clone(),
    ));
    headers.push(("x-kilocode-mode".to_owned(), mode.to_owned()));
    let parent_opt = ctx
        .parent_task_id
        .map(str::trim)
        .filter(|s| !s.is_empty());
    if let Some(parent) = parent_opt {
        headers.push(("x-kilocode-parent-taskid".to_owned(), parent.to_owned()));
    }
    if let Some(proj) = ctx.project_id.map(str::trim).filter(|s| !s.is_empty()) {
        headers.push(("x-kilocode-projectid".to_owned(), proj.to_owned()));
    }
    headers.push(("x-kilocode-taskid".to_owned(), ctx.task_id.to_owned()));
    // 对齐 R3 #75 + `packages/opencode/src/session/llm/request.ts:263,266`：子代理同时发出 `x-parent-session-id`
    if let Some(parent) = parent_opt {
        headers.push(("x-parent-session-id".to_owned(), parent.to_owned()));
    }
    headers.push(("x-session-affinity".to_owned(), ctx.task_id.to_owned()));
    headers.push(("x-session-id".to_owned(), ctx.task_id.to_owned()));
    headers.push(("x-title".to_owned(), HEADER_TITLE_VALUE.to_owned()));
    headers.push(("Connection".to_owned(), "keep-alive".to_owned()));
    headers.push(("Accept".to_owned(), "*/*".to_owned()));
    headers
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn responses_headers_match_live_wire_order_and_casing() {
        let identity = KiloIdentity {
            machine_id: "11111111-2222-4333-8444-555555555555".to_owned(),
            organization_id: None,
        };
        let sid = derive_kilo_session_id("client=abc;session=123");
        assert!(sid.starts_with("ses_"));
        assert_eq!(sid.len(), 30);
        let hex_part = &sid[4..16];
        let b62_part = &sid[16..30];
        assert!(
            hex_part
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)),
            "ses_ 前 12 位必须严格为小写 hex: {sid}"
        );
        assert!(
            b62_part.bytes().all(|b| b.is_ascii_alphanumeric()),
            "ses_ 后 14 位必须严格为 base62: {sid}"
        );
        assert_eq!(sid, derive_kilo_session_id("client=abc;session=123"));

        let hdrs = build_responses_headers(
            "tok",
            &identity,
            &ResponsesHeaderContext {
                mode: "code",
                task_id: &sid,
                parent_task_id: None,
                project_id: None,
            },
        );
        let names: Vec<&str> = hdrs.iter().map(|(k, _)| k.as_str()).collect();
        assert_eq!(
            names,
            vec![
                "Authorization",
                "Content-Type",
                "User-Agent",
                "X-KILOCODE-EDITORNAME",
                "X-KILOCODE-FEATURE",
                "http-referer",
                "x-kilocode-machineid",
                "x-kilocode-mode",
                "x-kilocode-taskid",
                "x-session-affinity",
                "x-session-id",
                "x-title",
                "Connection",
                "Accept",
            ]
        );
        assert_eq!(hdrs[2].1, UA_RESPONSES_INFERENCE);
        assert_eq!(hdrs[3].1, "Kilo CLI 7.9.0");
        assert_eq!(hdrs[4].1, "cli");
    }

    #[test]
    fn models_headers_never_carry_kilocode_inference_headers() {
        let hdrs = build_models_headers("tok", None);
        let names: Vec<&str> = hdrs.iter().map(|(k, _)| k.as_str()).collect();
        assert_eq!(
            names,
            vec!["Authorization", "Content-Type", "User-Agent", "Connection", "Accept"]
        );
        assert_eq!(hdrs[2].1, UA_MODELS_CATALOG);
    }

    #[test]
    fn deterministic_machine_uuid_is_stable_and_valid_v4() {
        let a = deterministic_machine_uuid("kilo-acc-1");
        let b = deterministic_machine_uuid("kilo-acc-1");
        let c = deterministic_machine_uuid("kilo-acc-2");
        assert_eq!(a, b);
        assert_ne!(a, c);
        let parsed = uuid::Uuid::parse_str(&a).unwrap();
        assert_eq!(parsed.get_version_num(), 4);
    }

    #[test]
    fn descending_session_id_matches_official_id_ts_exact_bit_layout_and_caches_per_session() {
        // 精确对齐 R1 实测抓包 `ses_d67716a1bffe3tcS76VfKuFene`（2026-12-21T11:56:51.044Z, counter=1）
        let exact = format_descending_kilo_session_id(1_797_855_811_044, 1, &[0u8; 14]);
        assert_eq!(&exact[..16], "ses_d67716a1bffe");
        assert_eq!(exact.len(), 30);

        let cache = KiloSessionIdCache::new(4, Duration::from_secs(60));
        let t0 = Instant::now();
        let s1 = cache.get_or_create_at("sess-a", 1_797_855_811_044, t0);
        let s1_again = cache.get_or_create_at("sess-a", 1_797_855_819_999, t0 + Duration::from_secs(5));
        assert_eq!(s1, s1_again, "同会话在 TTL 内必须稳定复用以保前缀缓存");
        assert!(s1[4..16].ends_with("ffe"), "同毫秒首号末 3 位应为 ffe: {s1}");

        let s2 = cache.get_or_create_at("sess-b", 1_797_855_811_044, t0);
        assert!(s2[4..16].ends_with("ffd"), "同毫秒次号末 3 位应递减为 ffd: {s2}");
        assert!(s2[4..16] < s1[4..16], "descending ID 必须严格递减");

        let s3 = cache.get_or_create_at("sess-c", 1_797_855_812_044, t0 + Duration::from_secs(1));
        assert!(s3[4..16] < s2[4..16], "新毫秒的 descending ID 必须继续递减");
        assert!(s3[4..16].ends_with("ffe"));
    }

    #[test]
    fn session_id_cache_handles_counter_overflow_clock_jump_eviction_and_ephemeral_isolation() {
        let cache = KiloSessionIdCache::new(2, Duration::from_secs(10));
        let t0 = Instant::now();

        // 1. 填满 2 条多轮会话，随后大量一次性 ephemeral 请求绝不能污染或驱逐已有会话
        let a = cache.get_or_create_at("multi-a", 1_797_855_811_000, t0);
        let b = cache.get_or_create_at("multi-b", 1_797_855_811_001, t0 + Duration::from_secs(1));
        let mut prev_eph = b.clone();
        for _ in 0..10 {
            let e = cache.create_ephemeral_at(1_797_855_811_001);
            assert!(e[4..16] < prev_eph[4..16], "ephemeral 也必须保持单调递减");
            prev_eph = e;
        }
        assert_eq!(cache.inner.lock().entries.len(), 2, "ephemeral 不得写入 entries");
        assert_eq!(
            cache.get_or_create_at("multi-a", 1_797_855_811_005, t0 + Duration::from_secs(2)),
            a,
            "ephemeral 流量后 multi-a 必须仍命中原 ID"
        );
        // 刚刚刷新了 multi-a（t0+2s），此时 multi-b（t0+1s）最久未用，再插 multi-c 应驱逐 multi-b 而保留 multi-a
        let _c = cache.get_or_create_at("multi-c", 1_797_855_811_006, t0 + Duration::from_secs(3));
        assert_eq!(
            cache.get_or_create_at("multi-a", 1_797_855_811_007, t0 + Duration::from_secs(4)),
            a
        );
        assert_ne!(
            cache.get_or_create_at("multi-b", 1_797_855_811_008, t0 + Duration::from_secs(5)),
            b,
            "被 LRU 驱逐的 multi-b 再次访问应获得新 ID"
        );

        // 2. TTL 过期刷新
        let a_after_ttl =
            cache.get_or_create_at("multi-a", 1_797_855_830_000, t0 + Duration::from_secs(20));
        assert_ne!(a_after_ttl, a, "超过 TTL 后应生成新 ID");

        // 3. NTP 倒拨（now_ms < last_timestamp_ms）仍严格递减，且 counter == 0x0fff 满后自动推进 1ms
        let back = cache.create_ephemeral_at(1_797_855_000_000);
        assert!(back[4..16] < a_after_ttl[4..16], "时钟回调时不得倒退");
        {
            let mut st = cache.inner.lock();
            st.last_timestamp_ms = 1_797_855_900_000;
            st.counter = 0x0ffe;
        }
        let c_fff = cache.create_ephemeral_at(1_797_855_900_000);
        assert!(c_fff[4..16].ends_with("000"), "counter=0x0fff 按位取反末三位应为 000: {c_fff}");
        let c_next_ms = cache.create_ephemeral_at(1_797_855_900_000);
        assert!(
            c_next_ms[4..16] < c_fff[4..16],
            "counter 溢出推进 1ms 后仍须严格递减: prev={c_fff}, next={c_next_ms}"
        );
        assert!(
            c_next_ms[4..16].ends_with("ffe"),
            "推进 1ms 后 counter 复位为 1，末三位应为 ffe: {c_next_ms}"
        );
    }
}
