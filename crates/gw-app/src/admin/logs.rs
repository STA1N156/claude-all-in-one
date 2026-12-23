//! admin 请求日志端点(调试用):列表 + 详情 + 按需取报文/媒体。
//!
//! - `GET /logs`      列表(按成功/失败、账号、模型、时间窗筛选;不含 payload)
//! - `GET /logs/{id}`  单条详情:默认(含 `?full=true`)返回旧形态(三份完整报文 + 媒体正文),
//!   向后兼容旧调用方;传 `?meta=true` 或 `?full=false` 返回轻量元数据(各报文体积 + 引用媒体
//!   hash/大小,不含正文),供新版管理台按需拉取。
//! - `GET /logs/{id}/payload/{client|kiro|response}`  一份报文的明文,边解压边分块响应
//! - `GET /logs/{id}/blobs/{hash}`  本条日志引用的一个媒体的 base64 正文(hash 须属于该日志)
//!
//! 数据由 worker 在每次 chat 收尾时环形落库(最新 N 条,见 worker::write_request_log)。
//! 时间筛选优先级:`from`/`to`(Unix 秒)> `all=true` > `days`(默认 7,钳 [0,3650])。
//!
//! 每行附带 `credit_hit_ratio`:按当前生效的积分参数从 Kiro 实扣积分反推的缓存命中比例
//! (与计费收尾同一函数 [`hit_ratio_from_credit`])。Kiro 已基本不回报真实命中
//! (`real_cache_read_tokens` 恒 0),日志页「真」列靠它判断这次到底热没热。

use axum::body::Body;
use axum::extract::{Path, Query, State};
use axum::http::{header, StatusCode};
use axum::response::IntoResponse;
use axum::routing::get;
use axum::{Json, Router};
use bytes::Bytes;
use gw_core::store::{LogPayloadKind, RequestLogFilter, RequestLogRow};
use gw_kiro::billing::{hit_ratio_from_credit, CachePolicy};
use serde::{Deserialize, Serialize};

use super::{internal_error, run_blocking, AdminState};

/// 每页默认条数(前端未显式传 page_size/limit 时)。
const DEFAULT_PAGE_SIZE: i64 = 50;
/// 报文响应每次解压的块大小:单步 CPU 有界,内存只放压缩体 + 当前块。
const PAYLOAD_CHUNK: usize = 64 * 1024;
/// 流式脱敏在相邻块之间保留的重叠窗口，防止代理 URL / JWT / DPoP 凭据恰好跨块切分漏脱敏。
const SCRUB_OVERLAP_BYTES: usize = 2048;
/// 单条未闭合长 token/URL 在流式脱敏中的最大缓冲上限，超过后强制流式跳读防内存无限增长。
const SCRUB_MAX_BUFFER_BYTES: usize = 512 * 1024;
/// 每页条数硬上限(钳制客户端传入,防一次请求放大查询/JSON;与环形容量同量级)。
const MAX_LIST_LIMIT: i64 = 2000;

struct LogScrubRegexes {
    url_re: regex::Regex,
    auth_scheme_re: regex::Regex,
    basic_auth_re: regex::Regex,
    jwt_re: regex::Regex,
    token_prefix_re: regex::Regex,
    json_secret_re: regex::Regex,
    escaped_json_secret_re: regex::Regex,
    json_secret_start_re: regex::Regex,
    json_secret_key_pending_re: regex::Regex,
    header_secret_re: regex::Regex,
    header_secret_start_re: regex::Regex,
}

fn log_scrub_regexes() -> &'static LogScrubRegexes {
    use regex::Regex;
    use std::sync::OnceLock;

    static REGEXES: OnceLock<LogScrubRegexes> = OnceLock::new();
    REGEXES.get_or_init(|| {
        const JSON_SECRET_KEYS: &str = r"(?:(?:google_plan_)?(?:access_token|refresh_token|id_token|dpop_key|proxy)|device_code|client_secret|api_key|apikey|x-api-key|x_api_key|authorization|proxy-authorization|dpop|password|passwd|private_key|secret_key|session_token|cookie|set-cookie)";
        LogScrubRegexes {
            url_re: Regex::new(r#"(?i)\b(?:socks5h?|https?)://[^\s"'<>\\)\]\},;]+"#).unwrap(),
            auth_scheme_re: Regex::new(r"(?i)\b(Bearer|DPoP)\s+[A-Za-z0-9._~+/=-]{8,}").unwrap(),
            basic_auth_re: Regex::new(
                r#"(?i)((?:proxy-)?authorization["']?\s*[:=]\s*["']?Basic\s+)[A-Za-z0-9+/=]{6,}"#,
            )
            .unwrap(),
            jwt_re: Regex::new(r"eyJ[A-Za-z0-9_-]{8,}\.eyJ[A-Za-z0-9_-]{8,}\.[A-Za-z0-9_-]{8,}")
                .unwrap(),
            token_prefix_re: Regex::new(
                r"(?:sk-ant-[A-Za-z0-9_-]{10,}|kilo_rt_[A-Za-z0-9._~+/=-]{16,}|ya29\.[A-Za-z0-9._-]{16,}|1//[A-Za-z0-9._-]{16,}|GOCSPX-[A-Za-z0-9_-]{10,}|AIza[0-9A-Za-z_-]{20,})",
            )
            .unwrap(),
            json_secret_re: Regex::new(&format!(
                r#"(?i)("({JSON_SECRET_KEYS})"\s*:\s*")((?:\\.|[^"\\])*)(")"#
            ))
            .unwrap(),
            // P2-07: 匹配工具输出等内嵌序列化 JSON 字符串里的转义敏感字段（如 `\"refresh_token\":\"...\"`）。
            escaped_json_secret_re: Regex::new(&format!(
                r#"(?i)(\\"({JSON_SECRET_KEYS})\\"\s*:\s*\\")((?:\\\\.|[^"\\])*)(\\")"#
            ))
            .unwrap(),
            json_secret_start_re: Regex::new(&format!(
                r#"(?i)"({JSON_SECRET_KEYS})"\s*:\s*""#
            ))
            .unwrap(),
            json_secret_key_pending_re: Regex::new(&format!(
                r#"(?i)"{JSON_SECRET_KEYS}"\s*:?\s*$"#
            ))
            .unwrap(),
            header_secret_re: Regex::new(
                r"(?im)^([ \t]*(?:authorization|proxy-authorization|x-api-key|dpop|cookie|set-cookie)[ \t]*:[ \t]*)([^\r\n]+)",
            )
            .unwrap(),
            header_secret_start_re: Regex::new(
                r"(?i)^[ \t]*(?:authorization|proxy-authorization|x-api-key|dpop|cookie|set-cookie)[ \t]*:[ \t]*",
            )
            .unwrap(),
        }
    })
}

/// 清洗日志报文正文中的代理凭据、Bearer/DPoP/Basic 令牌、JWT 及敏感 JSON/Header 字段（S6），
/// 保持普通对话正文、模型名与多字节 UTF-8 文本原样可读。
fn scrub_log_payload(raw: &str) -> String {
    scrub_log_payload_with_line_start(raw, true)
}

fn scrub_log_payload_with_line_start(raw: &str, at_line_start: bool) -> String {
    use regex::Captures;

    if raw.is_empty() {
        return String::new();
    }
    let rx = log_scrub_regexes();

    // 1) 脱敏代理 URL 及含 userinfo / 敏感 query 凭据的 URL。
    let s = rx.url_re.replace_all(raw, |caps: &Captures<'_>| {
        let m = &caps[0];
        let lower = m.to_ascii_lowercase();
        if lower.starts_with("socks5://") || lower.starts_with("socks5h://") {
            return super::redact_proxy_url(m);
        }
        if let Some((_, after_scheme)) = m.split_once("://") {
            let auth_end = after_scheme.find(['/', '?', '#']).unwrap_or(after_scheme.len());
            if after_scheme[..auth_end].contains('@') {
                return super::redact_proxy_url(m);
            }
            if let Some((_, query_part)) = after_scheme.split_once('?') {
                let query = query_part.split('#').next().unwrap_or(query_part);
                let has_sensitive_param = query.split('&').any(|pair| {
                    let key = pair.split('=').next().unwrap_or("").to_ascii_lowercase();
                    matches!(
                        key.as_str(),
                        "auth"
                            | "token"
                            | "key"
                            | "secret"
                            | "password"
                            | "passwd"
                            | "pass"
                            | "apikey"
                            | "api_key"
                            | "access_token"
                            | "refresh_token"
                            | "sig"
                            | "signature"
                            | "credential"
                            | "session"
                            | "cookie"
                    )
                });
                if has_sensitive_param {
                    return super::redact_proxy_url(m);
                }
            }
        }
        m.to_string()
    });

    // 2) 脱敏 JSON 敏感字段（含内嵌转义 JSON 串；proxy / google_plan_proxy 走 redact_proxy_url，其余掩为 [REDACTED]）。
    let s = rx.json_secret_re.replace_all(&s, |caps: &Captures<'_>| {
        let prefix = &caps[1];
        let key = &caps[2];
        let val = &caps[3];
        let suffix = &caps[4];
        if val.is_empty() {
            return caps[0].to_string();
        }
        if key.eq_ignore_ascii_case("proxy") || key.eq_ignore_ascii_case("google_plan_proxy") {
            format!("{prefix}{}{suffix}", super::redact_proxy_url(val))
        } else {
            format!("{prefix}[REDACTED]{suffix}")
        }
    });
    let s = rx.escaped_json_secret_re.replace_all(&s, |caps: &Captures<'_>| {
        let prefix = &caps[1];
        let key = &caps[2];
        let val = &caps[3];
        let suffix = &caps[4];
        if val.is_empty() {
            return caps[0].to_string();
        }
        if key.eq_ignore_ascii_case("proxy") || key.eq_ignore_ascii_case("google_plan_proxy") {
            format!("{prefix}{}{suffix}", super::redact_proxy_url(val))
        } else {
            format!("{prefix}[REDACTED]{suffix}")
        }
    });

    // 3) 脱敏 HTTP 请求头行中的凭据（仅匹配真正的行首，避免切块中段误判）。
    let s = rx.header_secret_re.replace_all(&s, |caps: &Captures<'_>| {
        let m = caps.get(0).unwrap();
        if !at_line_start && m.start() == 0 {
            return m.as_str().to_string();
        }
        format!("{}[REDACTED]", &caps[1])
    });
    // 4) 脱敏内联 Bearer / DPoP / Basic 令牌。
    let s = rx.auth_scheme_re.replace_all(&s, "$1 [REDACTED]");
    let s = rx.basic_auth_re.replace_all(&s, "${1}[REDACTED]");
    // 5) 脱敏裸 JWT 与常见云/OAuth 令牌前缀。
    let s = rx.jwt_re.replace_all(&s, "[REDACTED_JWT]");
    let s = rx.token_prefix_re.replace_all(&s, |caps: &Captures<'_>| {
        let m = &caps[0];
        if m.starts_with("sk-ant-") {
            "sk-ant-[REDACTED]"
        } else if m.starts_with("kilo_rt_") {
            "kilo_rt_[REDACTED]"
        } else if m.starts_with("ya29.") {
            "ya29.[REDACTED]"
        } else if m.starts_with("1//") {
            "1//[REDACTED]"
        } else if m.starts_with("GOCSPX-") {
            "GOCSPX-[REDACTED]"
        } else {
            "AIza[REDACTED]"
        }
    });
    s.into_owned()
}

/// 在 JSON 字符串值内部扫描未转义的结束双引号位置（字节偏移）。
fn scan_json_string_end(s: &str, start: usize) -> Option<usize> {
    let bytes = s.as_bytes();
    let mut i = start;
    let mut escaped = false;
    while i < bytes.len() {
        let b = bytes[i];
        if escaped {
            escaped = false;
        } else if b == b'\\' {
            escaped = true;
        } else if b == b'"' {
            return Some(i);
        }
        i += 1;
    }
    None
}

/// 统计字节切片末尾连续反斜杠奇偶性，供跨块跳读超大 JSON 敏感字符串时保留转义状态。
fn trailing_backslash_odd(bytes: &[u8]) -> bool {
    let mut count = 0usize;
    for &b in bytes.iter().rev() {
        if b == b'\\' {
            count += 1;
        } else {
            break;
        }
    }
    count % 2 == 1
}

fn is_inline_token_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'~' | b'+' | b'/' | b'=' | b'-')
}

enum ScrubStreamState {
    Normal,
    /// 正在跳过已吐出 `"key":"[REDACTED]` 的超长敏感 JSON 字符串体，直到遇到未转义 `"`。
    SkipJsonString { escaped: bool },
    /// 正在跳过已吐出 `Header: [REDACTED]` 的超长敏感请求头行体，直到遇到 `\r` 或 `\n`。
    SkipHeaderLine,
    /// 正在跳过已吐出 `Bearer [REDACTED]` / `DPoP [REDACTED]` 的超长令牌体。
    SkipTokenChars,
}

enum CutPlan {
    /// 安全发射 `valid_str[..cut]` 并保留尾部重叠。
    EmitPrefix(usize),
    /// 缓冲区起始即是一个超大未闭合敏感 JSON 字符串：发射前缀 + 占位，进入跳读态。
    EnterSkipJson {
        prefix_end: usize,
        is_proxy: bool,
    },
    /// 缓冲区起始即是一个超大未闭合敏感 HTTP 头行：发射头名 + `[REDACTED]`，进入跳读态。
    EnterSkipHeader { prefix_end: usize },
    /// 缓冲区起始即是一个超大未闭合 `Bearer`/`DPoP` 令牌：发射方案 + `[REDACTED]`，进入跳读态。
    EnterSkipToken { scheme: String },
    /// 当前窗口尚不足以确定边界（如起始处的长 URL/JWT 跨过 cut），再多读一块。
    NeedMore,
}

/// 在完整 `valid_str`（含尾部 `SCRUB_OVERLAP_BYTES` 前瞻）上计算绝不劈裂任何凭据/头/JSON 敏感字段的切分点（P2-H11）。
fn plan_safe_cut(valid_str: &str, initial_cut: usize, at_line_start: bool) -> CutPlan {
    let rx = log_scrub_regexes();
    let valid_len = valid_str.len();
    let mut cut = initial_cut;
    while cut > 0 && !valid_str.is_char_boundary(cut) {
        cut -= 1;
    }

    loop {
        let prev_cut = cut;

        // 1) 任何跨过 `cut`（或紧贴 `valid_len` 尚未闭合）的敏感模式，一律将 `cut` 回退到匹配起点之前。
        if cut > 0 {
            let mut shrink = |m_start: usize, m_end: usize| {
                if m_start < cut && (m_end > cut || m_end == valid_len) {
                    cut = m_start;
                }
            };
            for m in rx.url_re.find_iter(valid_str) {
                shrink(m.start(), m.end());
            }
            for m in rx.json_secret_re.find_iter(valid_str) {
                shrink(m.start(), m.end());
            }
            for m in rx.header_secret_re.find_iter(valid_str) {
                if !at_line_start && m.start() == 0 {
                    continue;
                }
                shrink(m.start(), m.end());
            }
            for m in rx.auth_scheme_re.find_iter(valid_str) {
                shrink(m.start(), m.end());
            }
            for m in rx.basic_auth_re.find_iter(valid_str) {
                shrink(m.start(), m.end());
            }
            for m in rx.jwt_re.find_iter(valid_str) {
                shrink(m.start(), m.end());
            }
            for m in rx.token_prefix_re.find_iter(valid_str) {
                shrink(m.start(), m.end());
            }
        }

        // 2) 检查 `valid_str[..cut]` 内是否存在未在 `cut` 前闭合的敏感 JSON 字段值（含超长值）。
        if cut > 0 {
            let mut pos = 0usize;
            while pos < cut {
                let Some(caps) = rx.json_secret_start_re.captures_at(valid_str, pos) else {
                    break;
                };
                let whole = caps.get(0).unwrap();
                if whole.start() >= cut {
                    break;
                }
                let val_start = whole.end();
                match scan_json_string_end(valid_str, val_start) {
                    Some(close_pos) if close_pos < cut => {
                        pos = close_pos + 1;
                    }
                    Some(close_pos) => {
                        if whole.start() > 0 {
                            cut = whole.start();
                        } else {
                            // 完整 JSON 字段已在当前缓冲区内闭合：直接发射至闭合引号，绝不丢弃其后内容。
                            return CutPlan::EmitPrefix(close_pos + 1);
                        }
                        break;
                    }
                    None => {
                        if whole.start() > 0 {
                            cut = whole.start();
                        } else {
                            let is_proxy = caps[1].eq_ignore_ascii_case("proxy")
                                || caps[1].eq_ignore_ascii_case("google_plan_proxy");
                            return CutPlan::EnterSkipJson {
                                prefix_end: val_start,
                                is_proxy,
                            };
                        }
                        break;
                    }
                }
            }
        }

        // 3) 检查 `cut` 所在行是否为敏感 HTTP 请求头行，禁止把头名与头值劈到不同块。
        if cut > 0 {
            let line_start = valid_str[..cut].rfind('\n').map(|i| i + 1).unwrap_or(0);
            if line_start > 0 || at_line_start {
                if let Some(hm) = rx.header_secret_start_re.find(&valid_str[line_start..cut]) {
                    if line_start > 0 {
                        cut = line_start;
                    } else if let Some(nl_rel) = valid_str[hm.end()..].find(['\r', '\n']) {
                        return CutPlan::EmitPrefix(hm.end() + nl_rel);
                    } else {
                        return CutPlan::EnterSkipHeader {
                            prefix_end: hm.end(),
                        };
                    }
                }
            }
        }

        // 4) 检查 `valid_str[..cut]` 末尾是否恰好落在一个刚写完键名的敏感 JSON 键（如 `"client_secret": `）。
        if cut > 0 {
            if let Some(m) = rx.json_secret_key_pending_re.find(&valid_str[..cut]) {
                if m.start() > 0 {
                    cut = m.start();
                } else {
                    return CutPlan::NeedMore;
                }
            }
        }

        if cut == prev_cut {
            break;
        }
    }

    if cut > 0 {
        return CutPlan::EmitPrefix(cut);
    }

    // `cut == 0`：某个敏感结构正好从偏移 0 开始并越过 `initial_cut` 或顶到 `valid_len`。
    if let Some(caps) = rx.json_secret_start_re.captures(valid_str) {
        let whole = caps.get(0).unwrap();
        if whole.start() == 0 && scan_json_string_end(valid_str, whole.end()).is_none() {
            let is_proxy = caps[1].eq_ignore_ascii_case("proxy")
                || caps[1].eq_ignore_ascii_case("google_plan_proxy");
            return CutPlan::EnterSkipJson {
                prefix_end: whole.end(),
                is_proxy,
            };
        }
    }
    if at_line_start {
        if let Some(hm) = rx.header_secret_start_re.find(valid_str) {
            if !valid_str[hm.end()..].contains(['\r', '\n']) {
                return CutPlan::EnterSkipHeader {
                    prefix_end: hm.end(),
                };
            }
        }
    }
    if let Some(caps) = rx.auth_scheme_re.captures(valid_str) {
        let whole = caps.get(0).unwrap();
        if whole.start() == 0 && whole.end() == valid_len {
            return CutPlan::EnterSkipToken {
                scheme: caps[1].to_string(),
            };
        }
    }
    CutPlan::NeedMore
}

/// 状态化流式脱敏迭代器（S6 / P2-H11）：
/// 在完整缓冲区（含 2 KiB 前瞻重叠）上计算安全切分点，绝不在空格或敏感 JSON/Header/Bearer 中段劈开凭据，
/// 并支持超长敏感字段的 O(1) 内存流式跳过与多字节 UTF-8 边界保护。
struct ScrubbedChunkIter<I> {
    inner: I,
    buf: Vec<u8>,
    done: bool,
    at_line_start: bool,
    state: ScrubStreamState,
    chunk_size: usize,
}

impl<I> ScrubbedChunkIter<I> {
    fn new(inner: I) -> Self {
        Self::with_chunk_size(inner, PAYLOAD_CHUNK)
    }

    fn with_chunk_size(inner: I, chunk_size: usize) -> Self {
        Self {
            inner,
            buf: Vec::new(),
            done: false,
            at_line_start: true,
            state: ScrubStreamState::Normal,
            chunk_size: chunk_size.max(1),
        }
    }
}

impl<I, E> Iterator for ScrubbedChunkIter<I>
where
    I: Iterator<Item = Result<Vec<u8>, E>>,
{
    type Item = Result<Bytes, E>;

    fn next(&mut self) -> Option<Self::Item> {
        loop {
            // 先处理超大敏感字段的流式跳读态：不落缓冲、O(1) 内存消费直至字段结束定界符。
            match self.state {
                ScrubStreamState::SkipJsonString { mut escaped } => {
                    if self.buf.is_empty() {
                        if self.done {
                            return None;
                        }
                        match self.inner.next() {
                            Some(Ok(chunk)) => {
                                self.buf.extend_from_slice(&chunk);
                                continue;
                            }
                            Some(Err(e)) => {
                                self.done = true;
                                return Some(Err(e));
                            }
                            None => {
                                self.done = true;
                                return None;
                            }
                        }
                    }
                    let mut closed_at = None;
                    for (idx, &b) in self.buf.iter().enumerate() {
                        if escaped {
                            escaped = false;
                        } else if b == b'\\' {
                            escaped = true;
                        } else if b == b'"' {
                            closed_at = Some(idx);
                            break;
                        }
                    }
                    if let Some(pos) = closed_at {
                        // 保留闭合 `"`，使其紧接已输出的 `[REDACTED]` 后被正常吐出。
                        self.buf.drain(..pos);
                        self.state = ScrubStreamState::Normal;
                        self.at_line_start = false;
                        continue;
                    } else {
                        self.buf.clear();
                        self.state = ScrubStreamState::SkipJsonString { escaped };
                        continue;
                    }
                }
                ScrubStreamState::SkipHeaderLine => {
                    if self.buf.is_empty() {
                        if self.done {
                            return None;
                        }
                        match self.inner.next() {
                            Some(Ok(chunk)) => {
                                self.buf.extend_from_slice(&chunk);
                                continue;
                            }
                            Some(Err(e)) => {
                                self.done = true;
                                return Some(Err(e));
                            }
                            None => {
                                self.done = true;
                                return None;
                            }
                        }
                    }
                    if let Some(pos) = self.buf.iter().position(|&b| b == b'\r' || b == b'\n') {
                        self.buf.drain(..pos);
                        self.state = ScrubStreamState::Normal;
                        self.at_line_start = false;
                        continue;
                    } else {
                        self.buf.clear();
                        continue;
                    }
                }
                ScrubStreamState::SkipTokenChars => {
                    if self.buf.is_empty() {
                        if self.done {
                            return None;
                        }
                        match self.inner.next() {
                            Some(Ok(chunk)) => {
                                self.buf.extend_from_slice(&chunk);
                                continue;
                            }
                            Some(Err(e)) => {
                                self.done = true;
                                return Some(Err(e));
                            }
                            None => {
                                self.done = true;
                                return None;
                            }
                        }
                    }
                    if let Some(pos) = self.buf.iter().position(|&b| !is_inline_token_byte(b)) {
                        self.buf.drain(..pos);
                        self.state = ScrubStreamState::Normal;
                        self.at_line_start = false;
                        continue;
                    } else {
                        self.buf.clear();
                        continue;
                    }
                }
                ScrubStreamState::Normal => {}
            }

            let target_fill = self.chunk_size.saturating_add(SCRUB_OVERLAP_BYTES);
            if !self.done && self.buf.len() < target_fill {
                match self.inner.next() {
                    Some(Ok(chunk)) => {
                        self.buf.extend_from_slice(&chunk);
                        if self.buf.len() < target_fill {
                            continue;
                        }
                    }
                    Some(Err(e)) => {
                        self.done = true;
                        return Some(Err(e));
                    }
                    None => {
                        self.done = true;
                    }
                }
            }

            if self.done {
                if self.buf.is_empty() {
                    return None;
                }
                let remaining = std::mem::take(&mut self.buf);
                let text = String::from_utf8(remaining)
                    .unwrap_or_else(|e| String::from_utf8_lossy(&e.into_bytes()).into_owned());
                let scrubbed = scrub_log_payload_with_line_start(&text, self.at_line_start);
                self.at_line_start = text.ends_with('\n') || text.ends_with('\r');
                return Some(Ok(Bytes::from(scrubbed)));
            }

            let valid_len = match std::str::from_utf8(&self.buf) {
                Ok(_) => self.buf.len(),
                Err(e) => {
                    if e.error_len().is_some() {
                        // 非 UTF-8 坏字节：只刷到坏字节前，或整体 lossy 脱敏避免死循环。
                        if e.valid_up_to() > 0 {
                            e.valid_up_to()
                        } else {
                            let all = std::mem::take(&mut self.buf);
                            let lossy = String::from_utf8_lossy(&all);
                            let scrubbed =
                                scrub_log_payload_with_line_start(&lossy, self.at_line_start);
                            self.at_line_start = lossy.ends_with('\n') || lossy.ends_with('\r');
                            return Some(Ok(Bytes::from(scrubbed)));
                        }
                    } else {
                        e.valid_up_to()
                    }
                }
            };

            if valid_len <= SCRUB_OVERLAP_BYTES {
                match self.inner.next() {
                    Some(Ok(chunk)) => {
                        self.buf.extend_from_slice(&chunk);
                        continue;
                    }
                    Some(Err(e)) => {
                        self.done = true;
                        return Some(Err(e));
                    }
                    None => {
                        self.done = true;
                        continue;
                    }
                }
            }

            let valid_str = std::str::from_utf8(&self.buf[..valid_len]).expect("valid utf-8");
            let initial_cut = valid_len - SCRUB_OVERLAP_BYTES;
            match plan_safe_cut(valid_str, initial_cut, self.at_line_start) {
                CutPlan::EmitPrefix(emit_len) => {
                    let scrubbed =
                        scrub_log_payload_with_line_start(&valid_str[..emit_len], self.at_line_start);
                    let last = self.buf[emit_len - 1];
                    self.at_line_start = last == b'\n' || last == b'\r';
                    self.buf.drain(..emit_len);
                    return Some(Ok(Bytes::from(scrubbed)));
                }
                CutPlan::EnterSkipJson {
                    prefix_end,
                    is_proxy,
                } => {
                    let placeholder = if is_proxy { "***" } else { "[REDACTED]" };
                    let out = format!("{}{placeholder}", &valid_str[..prefix_end]);
                    let escaped = trailing_backslash_odd(&self.buf[prefix_end..valid_len]);
                    self.buf.drain(..valid_len);
                    self.state = ScrubStreamState::SkipJsonString { escaped };
                    self.at_line_start = false;
                    return Some(Ok(Bytes::from(out)));
                }
                CutPlan::EnterSkipHeader { prefix_end } => {
                    let out = format!("{}[REDACTED]", &valid_str[..prefix_end]);
                    self.buf.drain(..valid_len);
                    self.state = ScrubStreamState::SkipHeaderLine;
                    self.at_line_start = false;
                    return Some(Ok(Bytes::from(out)));
                }
                CutPlan::EnterSkipToken { scheme } => {
                    let out = format!("{scheme} [REDACTED]");
                    self.buf.drain(..valid_len);
                    self.state = ScrubStreamState::SkipTokenChars;
                    self.at_line_start = false;
                    return Some(Ok(Bytes::from(out)));
                }
                CutPlan::NeedMore => {
                    if self.buf.len() >= SCRUB_MAX_BUFFER_BYTES {
                        let scrubbed =
                            scrub_log_payload_with_line_start(valid_str, self.at_line_start);
                        let last = self.buf[valid_len - 1];
                        self.at_line_start = last == b'\n' || last == b'\r';
                        self.buf.drain(..valid_len);
                        return Some(Ok(Bytes::from(scrubbed)));
                    }
                    match self.inner.next() {
                        Some(Ok(chunk)) => {
                            self.buf.extend_from_slice(&chunk);
                            continue;
                        }
                        Some(Err(e)) => {
                            self.done = true;
                            return Some(Err(e));
                        }
                        None => {
                            self.done = true;
                            continue;
                        }
                    }
                }
            }
        }
    }
}

#[derive(Debug, Deserialize)]
pub struct LogsQuery {
    #[serde(default)]
    days: Option<i64>,
    #[serde(default)]
    all: Option<bool>,
    #[serde(default)]
    from: Option<i64>,
    #[serde(default)]
    to: Option<i64>,
    /// 按上游账号筛选(空串=不限)。
    #[serde(default)]
    account: Option<String>,
    /// 按模型筛选(空串=不限)。
    #[serde(default)]
    model: Option<String>,
    /// `true`=只看成功;`false`=只看失败;缺省=全部。
    #[serde(default)]
    success: Option<bool>,
    /// 按执行通道筛选(空串=不限)。
    #[serde(default)]
    lane: Option<String>,
    /// 页码(1 起;缺省 1)。
    #[serde(default)]
    page: Option<i64>,
    /// 每页条数(缺省 DEFAULT_PAGE_SIZE,钳 [1, MAX_LIST_LIMIT]);兼容旧 `limit` 参数。
    #[serde(default)]
    page_size: Option<i64>,
    /// 兼容旧客户端:等价于 page_size。
    #[serde(default)]
    limit: Option<i64>,
}

impl LogsQuery {
    /// 解析分页:返回 (page≥1, page_size∈[1,MAX])。page_size 优先 page_size > limit > 默认。
    fn paging(&self) -> (i64, i64) {
        let page_size = self
            .page_size
            .or(self.limit)
            .filter(|n| *n > 0)
            .unwrap_or(DEFAULT_PAGE_SIZE)
            .clamp(1, MAX_LIST_LIMIT);
        let page = self.page.unwrap_or(1).max(1);
        (page, page_size)
    }

    fn to_filter(&self) -> RequestLogFilter {
        let (since, until) = if self.from.is_some() || self.to.is_some() {
            (self.from, self.to)
        } else if self.all.unwrap_or(false) {
            (None, None)
        } else {
            let days = self.days.unwrap_or(7).clamp(0, 3650);
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_secs() as i64)
                .unwrap_or(0);
            (Some(now.saturating_sub(days.saturating_mul(86_400))), None)
        };
        let (page, page_size) = self.paging();
        RequestLogFilter {
            since_unix: since,
            until_unix: until,
            account_id: self.account.clone().filter(|s| !s.is_empty()),
            model: self.model.clone().filter(|s| !s.is_empty()),
            success: self.success,
            lane: self.lane.clone().filter(|s| !s.is_empty()),
            limit: page_size,
            offset: (page - 1).saturating_mul(page_size),
        }
    }
}

pub fn router() -> Router<AdminState> {
    Router::new()
        .route("/logs", get(list))
        .route("/logs/{id}", get(detail))
        .route("/logs/{id}/payload/{kind}", get(payload))
        .route("/logs/{id}/blobs/{hash}", get(blob))
}

#[derive(Debug, Default, Deserialize)]
pub struct DetailQuery {
    /// `true` = 轻量元数据模式（只返回各报文体积与媒体哈希，admin UI 默认传 `?meta=true` 按需拉取正文）。
    #[serde(default)]
    meta: Option<bool>,
    /// 兼容参数：`true` = 返回完整报文与媒体正文（与不传参时的历史默认契约一致）；`false` = 轻量元数据模式。
    #[serde(default)]
    full: Option<bool>,
}

impl DetailQuery {
    fn wants_meta_only(&self) -> bool {
        if let Some(m) = self.meta {
            return m;
        }
        self.full == Some(false)
    }
}

/// 日志行 + 积分反推命中比例(诊断字段,不落库;非 Kiro / 不满足反推前提 → null)。
#[derive(Serialize)]
struct WithCreditHit<T: Serialize> {
    #[serde(flatten)]
    row: T,
    credit_hit_ratio: Option<f64>,
}

/// 当前生效的缓存计费参数(YAML 基线 + DB 热调 overlay),与 worker 收尾时用的同一份口径。
/// 读 overlay 失败 → 只用基线(诊断字段,不值得让整页报错)。
fn current_cache_policy(st: &AdminState) -> CachePolicy {
    let mut cfg = (*st.yaml_config).clone();
    if let Ok(overlay) = super::settings::read_overlay(st) {
        overlay.apply_to(&mut cfg);
    }
    serde_json::to_value(&cfg.cache)
        .map(|v| CachePolicy::from_cfg(&v))
        .unwrap_or_default()
}

/// 按积分反推本条的缓存命中比例。日志里的输入/输出在 `cache_io_correction` 开启时
/// 就是反推口径;关闭时输入多含本轮输出,结果略偏冷(生产已开)。
fn credit_hit_ratio(policy: &CachePolicy, row: &RequestLogRow) -> Option<f64> {
    let kiro_model = gw_kiro::converter::map_model(&row.model)?;
    let to_i32 = |n: i64| n.clamp(0, i32::MAX as i64) as i32;
    hit_ratio_from_credit(
        policy,
        &kiro_model,
        to_i32(row.input_tokens),
        to_i32(row.output_tokens),
        row.metering_credit,
    )
    .ok()
}

async fn list(State(st): State<AdminState>, Query(q): Query<LogsQuery>) -> axum::response::Response {
    let filter = q.to_filter();
    let (page, page_size) = q.paging();
    let res = run_blocking(move || {
        let rows = st.store.list_request_logs(&filter, DEFAULT_PAGE_SIZE)?;
        let total = st.store.count_request_logs(&filter)?;
        let policy = current_cache_policy(&st);
        let items: Vec<_> = rows
            .into_iter()
            .map(|row| WithCreditHit {
                credit_hit_ratio: credit_hit_ratio(&policy, &row),
                row,
            })
            .collect();
        Ok((items, total))
    })
    .await;
    let (items, total) = match res {
        Ok(v) => v,
        Err(e) => return internal_error(e),
    };
    Json(serde_json::json!({
        "items": items,
        "total": total,
        "page": page,
        "page_size": page_size,
    }))
    .into_response()
}

fn not_found(message: &str) -> axum::response::Response {
    (
        StatusCode::NOT_FOUND,
        Json(serde_json::json!({"type":"error","error":{"message":message}})),
    )
        .into_response()
}

async fn detail(
    State(st): State<AdminState>,
    Path(id): Path<i64>,
    Query(q): Query<DetailQuery>,
) -> axum::response::Response {
    // 序列化也放在阻塞任务里:full 形态可达数十 MB。
    // 默认保留旧版完整契约以向后兼容旧前端/外部调用方；新版管理台显式传 `?meta=true`（或 `?full=false`）按需拉取正文。
    let meta_only = q.wants_meta_only();
    let res = run_blocking(move || {
        let policy = || current_cache_policy(&st);
        if !meta_only {
            let Some(mut d) = st.store.get_request_log(id)? else { return Ok(None) };
            // 凭据脱敏(#3 S6):代理 userinfo / Bearer / JWT / DPoP / RT 等一律打码后再出管理面;
            // 与 `/payload/{kind}` 的流式脱敏同口径,且在阻塞线程里跑正则不占 async 线程。
            d.client_payload = scrub_log_payload(&d.client_payload);
            d.kiro_payload = scrub_log_payload(&d.kiro_payload);
            d.response_payload = scrub_log_payload(&d.response_payload);
            let credit_hit_ratio = credit_hit_ratio(&policy(), &d.row);
            return Ok(Some(serde_json::to_vec(&WithCreditHit {
                row: d,
                credit_hit_ratio,
            })?));
        }
        let Some(m) = st.store.get_request_log_meta(id)? else { return Ok(None) };
        let credit_hit_ratio = credit_hit_ratio(&policy(), &m.row);
        Ok(Some(serde_json::to_vec(&WithCreditHit {
            row: m,
            credit_hit_ratio,
        })?))
    })
    .await;
    match res {
        Ok(Some(body)) => ([(header::CONTENT_TYPE, "application/json")], body).into_response(),
        Ok(None) => not_found("请求日志不存在"),
        Err(e) => internal_error(e),
    }
}

/// 一份报文的明文。库读与首块预读都在阻塞线程池上执行:若确认是 gzip 但首块解压失败,
/// 在发 HTTP 200 响应头之前即返回 500;通过后每次解压一块([`PAYLOAD_CHUNK`]),
/// 不在内存里放整份明文,慢客户端也不占阻塞线程。
async fn payload(
    State(st): State<AdminState>,
    Path((id, kind)): Path<(i64, String)>,
) -> axum::response::Response {
    let Some(kind) = LogPayloadKind::parse(&kind) else {
        return not_found("未知报文类型");
    };
    let res = run_blocking(move || {
        let Some(stored) = st.store.get_request_log_payload(id, kind)? else {
            return Ok(None);
        };
        // 凭据脱敏(#3 S6 / P2-H11):逐块解压后经状态化流式脱敏再下发,跨块切开的
        // 代理 userinfo / Bearer / JWT / 敏感 JSON 字段不漏网;与全量详情的 `scrub_log_payload` 逐字节同口径。
        let mut chunks = ScrubbedChunkIter::new(stored.into_chunks(PAYLOAD_CHUNK));
        let first = match chunks.next() {
            Some(Ok(bytes)) => Some(bytes),
            Some(Err(e)) => return Err(anyhow::anyhow!("报文解压失败: {e}")),
            None => None,
        };
        Ok(Some((first, chunks)))
    })
    .await;
    let (first, rest) = match res {
        Ok(Some(pair)) => pair,
        Ok(None) => return not_found("请求日志不存在"),
        Err(e) => return internal_error(e),
    };
    let stream = futures::stream::iter(first.into_iter().map(Ok::<Bytes, std::io::Error>).chain(rest));
    (
        [(header::CONTENT_TYPE, "text/plain; charset=utf-8")],
        Body::from_stream(stream),
    )
        .into_response()
}

/// 本条日志引用的一个媒体的 base64 正文。hash 不属于该日志 → 404。
async fn blob(
    State(st): State<AdminState>,
    Path((id, hash)): Path<(i64, String)>,
) -> axum::response::Response {
    match run_blocking(move || st.store.get_request_log_blob(id, &hash)).await {
        Ok(Some(b)) => ([(header::CONTENT_TYPE, "text/plain; charset=utf-8")], b.data).into_response(),
        Ok(None) => not_found("媒体不存在或不属于该日志"),
        Err(e) => internal_error(e),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::admin::tests_support::{app, req};
    use gw_core::store::{LogBlob, RequestLog};
    use http_body_util::BodyExt;
    use tower::ServiceExt;

    fn sample_log(tag: &str, blobs: &[&str]) -> RequestLog {
        RequestLog {
            client_key_id: "k".into(),
            end_user: String::new(),
            lane: String::new(),
            account_id: "acc".into(),
            model: "claude-opus-5-5".into(),
            stream: true,
            success: true,
            status_code: Some(200),
            error_kind: None,
            duration_ms: Some(10),
            ttfb_ms: Some(1),
            input_tokens: 1,
            output_tokens: 2,
            cache_read_tokens: 0,
            cache_creation_tokens: 0,
            reported_tokens: 3,
            real_cache_read_tokens: 0,
            metering_credit: 0.0,
            // 跨过多个 PAYLOAD_CHUNK,含多字节字符(块边界会切开 UTF-8)。
            client_payload: format!(r#"{{"tag":"{tag}","text":"{}"}}"#, "中文 😀 abc ".repeat(40_000)),
            kiro_payload: format!(r#"{{"conversationState":"{tag}"}}"#),
            response_payload: format!(r#"{{"type":"message","tag":"{tag}"}}"#),
            blobs: blobs
                .iter()
                .map(|h| LogBlob {
                    hash: (*h).into(),
                    media_type: "image/png".into(),
                    data: format!("base64-of-{h}"),
                    bytes: 12,
                })
                .collect(),
        }
    }

    async fn fetch(app: &Router, uri: &str) -> (StatusCode, String, String) {
        let resp = app.clone().oneshot(req("GET", uri, None)).await.unwrap();
        let status = resp.status();
        let ct = resp
            .headers()
            .get(header::CONTENT_TYPE)
            .map(|v| v.to_str().unwrap().to_string())
            .unwrap_or_default();
        let body = resp.into_body().collect().await.unwrap().to_bytes();
        (status, ct, String::from_utf8(body.to_vec()).unwrap())
    }

    #[tokio::test]
    async fn detail_returns_sizes_and_blob_refs_without_bodies() {
        let (app, store) = app();
        let log = sample_log("one", &["hA"]);
        store.insert_request_log(&log, 100).unwrap();
        let id = store.list_request_logs(&RequestLogFilter::default(), 10).unwrap()[0].id;

        for query in ["?meta=true", "?full=false"] {
            let (status, ct, body) = fetch(&app, &format!("/logs/{id}{query}")).await;
            assert_eq!(status, StatusCode::OK, "{query}");
            assert_eq!(ct, "application/json", "{query}");
            let v: serde_json::Value = serde_json::from_str(&body).unwrap();
            assert_eq!(v["id"], id);
            assert_eq!(v["model"], "claude-opus-5-5");
            assert!(v.get("credit_hit_ratio").is_some());
            assert_eq!(v["payloads"]["client"]["bytes"], log.client_payload.len());
            assert_eq!(v["payloads"]["kiro"]["bytes"], log.kiro_payload.len());
            assert_eq!(v["payloads"]["response"]["bytes"], log.response_payload.len());
            assert_eq!(v["blobs"], serde_json::json!([{"hash":"hA","media_type":"image/png","bytes":12}]));
            assert!(v.get("client_payload").is_none());
            assert!(!body.contains("base64-of-hA") && !body.contains("中文"));
        }

        let (status, _, _) = fetch(&app, "/logs/999999?meta=true").await;
        assert_eq!(status, StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn detail_full_keeps_legacy_shape() {
        let (app, store) = app();
        let log = sample_log("legacy", &["hL"]);
        store.insert_request_log(&log, 100).unwrap();
        let id = store.list_request_logs(&RequestLogFilter::default(), 10).unwrap()[0].id;
        for query in ["", "?full=true"] {
            let (status, ct, body) = fetch(&app, &format!("/logs/{id}{query}")).await;
            assert_eq!(status, StatusCode::OK, "{query}");
            assert_eq!(ct, "application/json", "{query}");
            let v: serde_json::Value = serde_json::from_str(&body).unwrap();
            assert_eq!(v["client_payload"], log.client_payload);
            assert_eq!(v["kiro_payload"], log.kiro_payload);
            assert_eq!(v["response_payload"], log.response_payload);
            assert_eq!(v["blobs"][0]["data"], "base64-of-hL");
            assert!(v.get("credit_hit_ratio").is_some());
        }
    }

    #[tokio::test]
    async fn payload_endpoint_streams_each_body_verbatim() {
        let (app, store) = app();
        let log = sample_log("p", &[]);
        store.insert_request_log(&log, 100).unwrap();
        let id = store.list_request_logs(&RequestLogFilter::default(), 10).unwrap()[0].id;
        assert!(log.client_payload.len() > 3 * PAYLOAD_CHUNK);
        for (kind, want) in [
            ("client", &log.client_payload),
            ("kiro", &log.kiro_payload),
            ("response", &log.response_payload),
        ] {
            let (status, ct, body) = fetch(&app, &format!("/logs/{id}/payload/{kind}")).await;
            assert_eq!(status, StatusCode::OK, "{kind}");
            assert_eq!(ct, "text/plain; charset=utf-8");
            assert_eq!(&body, want, "{kind}");
        }
        assert_eq!(fetch(&app, &format!("/logs/{id}/payload/other")).await.0, StatusCode::NOT_FOUND);
        assert_eq!(fetch(&app, "/logs/999999/payload/client").await.0, StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn payload_endpoint_returns_500_on_corrupt_gzip_while_meta_stays_nonzero() {
        let (app, store) = app();
        let log = sample_log("corrupt", &[]);
        // 21 字节(> 20)且尾部 ISIZE==0 的损坏 gzip:meta 必须报非零体积,正文端点必须返回 500。
        let corrupt_gz = vec![
            0x1f, 0x8b, 0x08, 0x00, 0xde, 0xad, 0xbe, 0xef, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
            0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        ];
        let payloads = gw_store::GzippedLogPayloads {
            client: gw_store::gzip_text(&log.client_payload),
            upstream: corrupt_gz.clone(),
            response: gw_store::gzip_text(""),
        };
        store.insert_request_log_gzipped(&log, &payloads, 100).unwrap();
        let id = store.list_request_logs(&RequestLogFilter::default(), 10).unwrap()[0].id;

        let (status, _, body) = fetch(&app, &format!("/logs/{id}?meta=true")).await;
        assert_eq!(status, StatusCode::OK);
        let v: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(v["payloads"]["kiro"]["bytes"], corrupt_gz.len());
        assert_eq!(v["payloads"]["response"]["bytes"], 0, "合法空 gzip 仍报 0");

        let (status, _, _) = fetch(&app, &format!("/logs/{id}/payload/kiro")).await;
        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);

        // 旧全文接口保留向后兼容的 lossy 兜底(不崩 500)。
        let (status, _, _) = fetch(&app, &format!("/logs/{id}")).await;
        assert_eq!(status, StatusCode::OK);
    }

    #[tokio::test]
    async fn blob_endpoint_only_serves_hashes_of_that_log() {
        let (app, store) = app();
        store.insert_request_log(&sample_log("1", &["hX", "hY"]), 100).unwrap();
        store.insert_request_log(&sample_log("2", &["hX"]), 100).unwrap();
        let rows = store.list_request_logs(&RequestLogFilter::default(), 10).unwrap();
        let (id2, id1) = (rows[0].id, rows[1].id);

        let (status, _, body) = fetch(&app, &format!("/logs/{id1}/blobs/hY")).await;
        assert_eq!((status, body.as_str()), (StatusCode::OK, "base64-of-hY"));
        assert_eq!(fetch(&app, &format!("/logs/{id2}/blobs/hX")).await.0, StatusCode::OK);
        assert_eq!(fetch(&app, &format!("/logs/{id2}/blobs/hY")).await.0, StatusCode::NOT_FOUND);
        assert_eq!(fetch(&app, "/logs/999999/blobs/hX").await.0, StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn detail_returns_full_payloads_and_blobs_and_404_when_missing() {
        let (app, store) = app();
        let log = sample_log("full", &["hL"]);
        store.insert_request_log(&log, 100).unwrap();
        let id = store.list_request_logs(&RequestLogFilter::default(), 10).unwrap()[0].id;
        let (status, ct, body) = fetch(&app, &format!("/logs/{id}")).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(ct, "application/json");
        let v: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(v["id"], id);
        assert_eq!(v["model"], "claude-opus-5-5");
        assert_eq!(v["client_payload"], log.client_payload);
        assert_eq!(v["kiro_payload"], log.kiro_payload);
        assert_eq!(v["response_payload"], log.response_payload);
        assert_eq!(v["blobs"][0]["data"], "base64-of-hL");
        assert!(v.get("credit_hit_ratio").is_some());

        let (status, _, _) = fetch(&app, "/logs/999999").await;
        assert_eq!(status, StatusCode::NOT_FOUND);
    }

    fn row(model: &str, input: i64, output: i64, credit: f64) -> RequestLogRow {
        RequestLogRow {
            id: 1,
            created_at: 0,
            client_key_id: String::new(),
            end_user: String::new(),
            lane: String::new(),
            service_tier: String::new(),
            account_id: "a".into(),
            model: model.into(),
            stream: true,
            success: true,
            status_code: Some(200),
            error_kind: None,
            duration_ms: None,
            ttfb_ms: None,
            input_tokens: input,
            output_tokens: output,
            cache_read_tokens: 0,
            cache_creation_tokens: 0,
            reported_tokens: 0,
            real_cache_read_tokens: 0,
            metering_credit: credit,
        }
    }

    #[test]
    fn credit_hit_ratio_matches_billing_inference() {
        let p = CachePolicy::default();
        // 2026-10-08 生产真实请求:96 万输入只扣 3.26 积分 → 全热(全冷约 11.8)。
        let hot = credit_hit_ratio(&p, &row("claude-opus-5-5", 961_466, 166, 3.255_764)).unwrap();
        assert!(hot > 0.99, "hot={hot}");
        // 同样输入按全冷扣费 → 冷。
        let cold = credit_hit_ratio(&p, &row("claude-opus-5-5", 961_466, 166, 11.8)).unwrap();
        assert!(cold < 0.05, "cold={cold}");
    }

    #[test]
    fn credit_hit_ratio_none_without_preconditions() {
        let p = CachePolicy::default();
        assert_eq!(credit_hit_ratio(&p, &row("claude-opus-5-5", 961_466, 166, 0.0)), None, "无积分(非 Kiro)");
        assert_eq!(credit_hit_ratio(&p, &row("composer-2.5", 961_466, 166, 3.0)), None, "映射不到 Kiro 模型");
        assert_eq!(credit_hit_ratio(&p, &row("claude-opus-5-5", 961_466, 5_000, 9.0)), None, "长输出");
        assert_eq!(credit_hit_ratio(&p, &row("claude-opus-5-5", 500, 10, 0.1)), None, "输入太小");
    }

    #[tokio::test]
    async fn logs_endpoint_serializes_and_filters_by_lane() {
        let (app, store) = app();
        let mut gp = sample_log("gp", &[]);
        gp.lane = "google-plan".into();
        let mut agy = sample_log("agy", &[]);
        agy.lane = "agy".into();
        store.insert_request_log(&gp, 100).unwrap();
        store.insert_request_log(&agy, 100).unwrap();

        let (status, _, body) = fetch(&app, "/logs?all=true&lane=google-plan").await;
        assert_eq!(status, StatusCode::OK);
        let parsed: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(parsed["total"], 1);
        let items = parsed["items"].as_array().unwrap();
        assert_eq!(items.len(), 1);
        assert_eq!(items[0]["lane"], "google-plan");

        let gp_id = items[0]["id"].as_i64().unwrap();
        let (status, _, detail_body) = fetch(&app, &format!("/logs/{gp_id}")).await;
        assert_eq!(status, StatusCode::OK);
        let detail: serde_json::Value = serde_json::from_str(&detail_body).unwrap();
        assert_eq!(detail["lane"], "google-plan");

        let (status, _, full_body) = fetch(&app, &format!("/logs/{gp_id}?full=true")).await;
        assert_eq!(status, StatusCode::OK);
        let full: serde_json::Value = serde_json::from_str(&full_body).unwrap();
        assert_eq!(full["lane"], "google-plan");

        // 不带 lane 时返回全部 2 条
        let (status, _, all_body) = fetch(&app, "/logs?all=true").await;
        assert_eq!(status, StatusCode::OK);
        let all: serde_json::Value = serde_json::from_str(&all_body).unwrap();
        assert_eq!(all["total"], 2);
    }

    #[tokio::test]
    async fn payload_and_full_detail_scrub_proxies_tokens_and_cross_chunk_secrets() {
        let (app, store) = app();
        let jwt = "eyJhbGciOiJFUzI1NiJ9.eyJodG0iOiJQT1NUIiwiaWF0IjoxNzAwMDAwMDAwfQ.sig_secret_123456";
        // 在 64 KiB 边界附近放置 Bearer 与代理凭据并附加 4 KiB 尾填充，确保触发多块重叠切分路径且不漏网。
        let pad = "x".repeat(PAYLOAD_CHUNK - 10);
        let tail = "y".repeat(SCRUB_OVERLAP_BYTES * 2);
        let mut log = sample_log("sec", &[]);
        log.client_payload = format!(
            r#"{{"pad":"{pad}","proxy":"socks5://tok-only-secret@10.0.0.1:1080","google_plan_proxy":"http://user:pw999@10.0.0.2:8080?auth=qsecret","refresh_token":"1//0gSuperSecretRefreshToken123456","dpop_key":"MIGHAgEAMBMGByqGSM49AgEGCCqGSM49AwEH","client_secret":"GOCSPX-fixture","note":"Authorization: Bearer ya29.a0ARrdaM_secret_access_token_xyz DPoP {jwt}","tail":"{tail}"}}"#
        );
        log.kiro_payload = format!(
            "Authorization: Basic dXNlcjpwYXNz\nX-Api-Key: sk-ant-api03-supersecretkey123\nCookie: session=abc123456\nproxy=socks5://u:p@proxy.local:1080?token=tval"
        );
        log.response_payload = format!(
            r#"{{"error":"upstream failed via https://u:pass@egress.local:443","id_token":"{jwt}"}}"#
        );
        store.insert_request_log(&log, 100).unwrap();
        let id = store.list_request_logs(&RequestLogFilter::default(), 10).unwrap()[0].id;

        let secrets = [
            "tok-only-secret",
            "pw999",
            "qsecret",
            "0gSuperSecretRefreshToken123456",
            "MIGHAgEAMBMGByqGSM49AgEGCCqGSM49AwEH",
            "topsecretvalue1234",
            "a0ARrdaM_secret_access_token_xyz",
            "sig_secret_123456",
            "dXNlcjpwYXNz",
            "api03-supersecretkey123",
            "abc123456",
            "tval",
            "u:pass@",
        ];

        for (kind, raw) in [
            ("client", &log.client_payload),
            ("kiro", &log.kiro_payload),
            ("response", &log.response_payload),
        ] {
            let pieces: Vec<std::io::Result<Vec<u8>>> = raw
                .as_bytes()
                .chunks(PAYLOAD_CHUNK)
                .map(|c| Ok(c.to_vec()))
                .collect();
            let mut out = Vec::new();
            for item in ScrubbedChunkIter::new(pieces.into_iter()) {
                out.extend_from_slice(&item.unwrap());
            }
            let body = String::from_utf8(out).unwrap();
            for leaked in secrets {
                assert!(
                    !body.contains(leaked),
                    "{kind} streaming scrubber leaked secret {leaked:?}"
                );
            }
        }

        let (status, _, full_body) = fetch(&app, &format!("/logs/{id}")).await;
        assert_eq!(status, StatusCode::OK);
        for leaked in secrets {
            assert!(
                !full_body.contains(leaked),
                "detail leaked secret {leaked:?}"
            );
        }
        assert!(full_body.contains("socks5://***@10.0.0.1:1080"));
    }

    #[test]
    fn streaming_scrubber_never_leaks_bearer_json_or_oversized_secrets_across_chunk_cuts() {
        let run_stream = |input: &str, input_chunk: usize, emit_chunk: usize| -> String {
            let pieces: Vec<std::io::Result<Vec<u8>>> = input
                .as_bytes()
                .chunks(input_chunk)
                .map(|c| Ok(c.to_vec()))
                .collect();
            let mut out = Vec::new();
            for item in ScrubbedChunkIter::with_chunk_size(pieces.into_iter(), emit_chunk) {
                out.extend_from_slice(&item.unwrap());
            }
            String::from_utf8(out).unwrap()
        };

        // 1) 精确卡在输出切点上的 "Authorization: Bearer <opaque>" 与 "\"client_secret\": \"<opaque>\""
        //    （无特殊令牌前缀，若在空格处劈开将直接裸泄凭据！P2-H11）
        let bearer_secret = "opaque_bearer_tok_9876543210";
        let json_secret = "opaque_client_secret_value_without_prefix_5555";
        let tail = "z".repeat(SCRUB_OVERLAP_BYTES * 2);

        for offset_delta in [0usize, 1, 8, 16, 20, 24, 30] {
            let pad_len = PAYLOAD_CHUNK.saturating_sub(offset_delta);
            let pad = "a".repeat(pad_len);

            let bearer_doc = format!(
                "{pad}\nAuthorization: Bearer {bearer_secret}\n{tail}"
            );
            let bearer_inline_doc = format!(
                r#"{{"pad":"{pad}","note":"Authorization: Bearer {bearer_secret}","tail":"{tail}"}}"#
            );
            let json_spaced_doc = format!(
                r#"{{"pad":"{pad}", "client_secret": "{json_secret}", "tail":"{tail}"}}"#
            );

            for (label, doc, secret) in [
                ("header_bearer", bearer_doc, bearer_secret),
                ("inline_bearer", bearer_inline_doc, bearer_secret),
                ("json_spaced_secret", json_spaced_doc, json_secret),
            ] {
                let streamed = run_stream(&doc, PAYLOAD_CHUNK, PAYLOAD_CHUNK);
                assert!(
                    !streamed.contains(secret),
                    "{label} (delta={offset_delta}) leaked {secret:?}"
                );
                assert_eq!(
                    streamed,
                    scrub_log_payload(&doc),
                    "{label} (delta={offset_delta}) streaming output must match full scrub"
                );
            }
        }

        // 2) 超过 PAYLOAD_CHUNK (70 KiB) 的超大 JSON 敏感字段（含转义引号 \\\"）流式跳过不泄漏、不截断尾部。
        let huge_secret = format!("SECRET_HEAD_{}_\\\"_SECRET_TAIL", "K".repeat(PAYLOAD_CHUNK + 8192));
        let huge_doc = format!(
            r#"{{"before":"ok","dpop_key":"{huge_secret}","after":"visible_end"}}"#
        );
        let huge_streamed = run_stream(&huge_doc, 4096, PAYLOAD_CHUNK);
        assert!(!huge_streamed.contains("SECRET_HEAD_"));
        assert!(!huge_streamed.contains("SECRET_TAIL"));
        assert!(!huge_streamed.contains("KKKKKK"));
        assert_eq!(
            huge_streamed,
            r#"{"before":"ok","dpop_key":"[REDACTED]","after":"visible_end"}"#
        );

        // 3) 极端细碎输入块（17 字节切片）+ 多字节 UTF-8 混合：结果与全量 scrub 逐字节一致。
        let mixed = format!(
            "中文前缀😀\nAuthorization: Bearer {bearer_secret}\n{{\"client_secret\": \"{json_secret}\", \"proxy\": \"socks5://u:pw@1.2.3.4:1080?auth=q1\", \"ok\": \"中文尾部🚀\"}}\n{}",
            "段".repeat(1200)
        );
        let tiny_streamed = run_stream(&mixed, 17, 64);
        assert_eq!(tiny_streamed, scrub_log_payload(&mixed));
    }

    #[test]
    fn p2_07_scrub_log_payload_masks_escaped_nested_json_secrets() {
        let nested = r#"{"output":"{\"refresh_token\":\"dummy_opaque_value\",\"proxy\":\"http://u:pw@10.0.0.9:8080\"}"}"#;
        let scrubbed = scrub_log_payload(nested);
        assert!(!scrubbed.contains("dummy_opaque_value"), "内嵌转义 refresh_token 不得泄漏: {scrubbed}");
        assert!(!scrubbed.contains("u:pw@"), "内嵌转义 proxy 口令不得泄漏: {scrubbed}");
        assert!(scrubbed.contains("[REDACTED]"));
    }

    #[test]
    fn scrub_log_payload_redacts_kilo_rt_and_device_code() {
        let raw = r#"{"device_code":"kilo_dev_secret_987654321","note":"leaked kilo_rt_AbCdEf0123456789_XYZ9876543210 in text"}"#;
        let scrubbed = scrub_log_payload(raw);
        assert!(!scrubbed.contains("kilo_dev_secret_987654321"), "device_code 不得泄漏: {scrubbed}");
        assert!(!scrubbed.contains("AbCdEf0123456789"), "裸 kilo_rt_* 不得泄漏: {scrubbed}");
        assert!(scrubbed.contains(r#""device_code":"[REDACTED]""#), "device_code 应脱敏: {scrubbed}");
        assert!(scrubbed.contains("kilo_rt_[REDACTED]"), "裸 kilo_rt_* 应脱敏: {scrubbed}");
    }
}
