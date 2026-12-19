//! 持久化抽象。
//!
//! 只定义 trait,实现在 gw-store。上层(gw-app)依赖这些抽象,
//! 不依赖具体存储(SQLite/Postgres),便于未来替换与测试 mock。

use async_trait::async_trait;
use serde::Serialize;
use serde_json::Value;
use sha2::{Digest, Sha256};

/// 用量统计筛选条件。`None` 字段 = 该维度不限。
/// - `since_unix` / `until_unix`:时间窗 [since, until)(Unix 秒);
/// - `client_key_id`:只统计该客户 key(Some("") 表示只看"未归属"桶)。
#[derive(Debug, Clone, Default)]
pub struct UsageFilter {
    pub since_unix: Option<i64>,
    pub until_unix: Option<i64>,
    pub client_key_id: Option<String>,
}

/// 用量总览(admin 看板顶部卡)。
#[derive(Debug, Clone, Default, Serialize)]
pub struct UsageSummary {
    pub requests: u64,
    pub success_requests: u64,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cache_read_tokens: u64,
    pub cache_creation_tokens: u64,
    /// 真实口径缓存读:Kiro 使用独立记录,Dario 使用 Anthropic 上报的缓存读取。
    pub real_cache_read_tokens: u64,
    /// Kiro 真实积分消耗合计(存量行恒 0,部署后才累计)。
    pub metering_credit: f64,
}

/// 按模型聚合行。
#[derive(Debug, Clone, Default, Serialize)]
pub struct UsageByModel {
    pub model: String,
    pub requests: u64,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cache_read_tokens: u64,
    pub cache_creation_tokens: u64,
    pub real_cache_read_tokens: u64,
    pub metering_credit: f64,
    /// 按 provider 归一后的未缓存输入,前端无需再次减缓存。
    pub billed_input_tokens: u64,
    pub real_input_tokens: u64,
    pub anthropic_requests: u64,
    pub cost_billed_usd: f64,
    pub cost_real_usd: f64,
    pub priced: bool,
    pub unpriced_requests: u64,
}

impl UsageByModel {
    /// 合并已经按 provider、价格档或时段分别计价的同模型记录。
    pub fn add_priced(&mut self, row: &Self) {
        self.requests += row.requests;
        self.input_tokens += row.input_tokens;
        self.output_tokens += row.output_tokens;
        self.cache_read_tokens += row.cache_read_tokens;
        self.cache_creation_tokens += row.cache_creation_tokens;
        self.real_cache_read_tokens += row.real_cache_read_tokens;
        self.metering_credit += row.metering_credit;
        self.billed_input_tokens += row.billed_input_tokens;
        self.real_input_tokens += row.real_input_tokens;
        self.anthropic_requests += row.anthropic_requests;
        self.cost_billed_usd += row.cost_billed_usd;
        self.cost_real_usd += row.cost_real_usd;
        self.priced &= row.priced;
        self.unpriced_requests += row.unpriced_requests;
    }
}

/// 按客户 apikey(client_key_id)聚合行。空 client_key_id = 未归属桶。
#[derive(Debug, Clone, Serialize)]
pub struct UsageByKey {
    pub client_key_id: String,
    pub requests: u64,
    pub success_requests: u64,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cache_read_tokens: u64,
    pub cache_creation_tokens: u64,
    /// Kiro 独立记录的真实命中,或 Dario 原生缓存读取。
    pub real_cache_read_tokens: u64,
    pub metering_credit: f64,
}

/// 按上游账号(account_id)聚合行 —— 每个号消耗了多少积分。
///
/// 账号元信息来自 `accounts` 表 LEFT JOIN:号已被删除时(usage_records 永不裁剪,
/// 历史行还在)这几个字段全为 `None`,前端据此标「已删除」。
#[derive(Debug, Clone, Serialize)]
pub struct UsageByAccount {
    pub account_id: String,
    pub requests: u64,
    pub success_requests: u64,
    pub input_tokens: u64,
    pub output_tokens: u64,
    /// 计费口径缓存读(caio 缓存模拟器给出)。不用 real_cache_read:Kiro 已基本不回报真实
    /// 命中(2026-10 实测 Kiro 号恒 0),按号展示命中率只能用模拟口径。
    pub cache_read_tokens: u64,
    /// Kiro meteringEvent 原始积分合计(负值按 0 计,与其它聚合同口径)。
    pub metering_credit: f64,
    /// 该号在筛选窗口内最后一条用量的时间(Unix 秒)。
    pub last_used_at: i64,
    pub provider: Option<String>,
    pub group_name: Option<String>,
    pub disabled: Option<bool>,
    /// 档位(extra.subscription_title,如 "KIRO PRO+";未采集过为 None)。
    pub subscription_title: Option<String>,
}

/// 一条 usage 记录(发往 UsageSink)。
///
/// 字段与 [`crate::provider::ChatUsage`] 对齐(忠实原始事件日志,不丢任何计费维度):
/// uncached/cache_read/cache_creation 三类 token 经济性都要落库,上层(v59 聚合)才能
/// 重建 cache 折扣成本。
#[derive(Debug, Clone, Default)]
pub struct UsageRecord {
    pub client_key_id: String,
    /// 下游标注的终端用户(`x-gw-end-user`,如 `yapi:u123`;没带 = 空串)。所有下游用户共用
    /// 一个客户 key 时,按它才分得清是谁在用。
    pub end_user: String,
    /// 执行通道(`provider.family()`,如 `"agy"` / `"google-plan"` / `"kiro"`;旧行 = 空串)。
    pub lane: String,
    pub account_id: String,
    pub model: String,
    /// 实际生效的服务档位（如 Codex 上游回传的 `"priority"` / `"flex"` / `"default"`；其他渠道或旧行为空串）。
    pub service_tier: String,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cache_read_tokens: u64,
    pub cache_creation_tokens: u64,
    /// 真:上游 tokenUsageEvent 真实 prefix cache 命中(诊断/真实口径成本;非 Kiro 恒 0)。
    pub real_cache_read_tokens: u64,
    /// credit:Kiro meteringEvent.usage 本次真实积分消耗(成本看板"每积分成本";非 Kiro 恒 0.0)。
    pub metering_credit: f64,
    /// 是否成功。
    pub success: bool,
}

/// 客户端 API key 鉴权结果。
#[derive(Debug, Clone)]
pub struct AuthenticatedKey {
    pub key_id: String,
    pub disabled: bool,
    /// 已超限额(quota_tokens 非 NULL 且 used_tokens >= quota_tokens)。
    /// router 据此拒绝(429),计算在 SQL 内完成,鉴权路径零额外查询。
    pub over_quota: bool,
    /// 客户 key 所属分组('' = 未分组)。router 据此把请求派发到对应账号组的
    /// worker(G0→kiro / DARIO→dario);未分组回落到 router 自身主组。
    pub group_name: String,
}

/// 一条客户端 API key 元数据(admin 管理页 / CRUD 用)。
/// `key` 即明文密钥本身(也是主键):admin 是密钥的发放方,需要完整值交付客户,
/// 列表接口直接返回明文,前端负责掩码展示。
#[derive(Debug, Clone, Serialize)]
pub struct ApiKeyRow {
    pub key: String,
    pub label: Option<String>,
    pub disabled: bool,
    /// 所属分组(组织/筛选用;'' = 未分组)。
    pub group_name: String,
    /// 限额(单位 token,input+output 计;NULL = 不限)。
    pub quota_tokens: Option<i64>,
    /// 已用量(token,由 UsageSink 落库时原子累加;admin 可重置)。
    pub used_tokens: i64,
    pub created_at: i64,
}

/// API key 部分更新(None 字段不动)。
#[derive(Debug, Clone, Default)]
pub struct ApiKeyPatch {
    /// `Some("")` = 清空备注(落 NULL)。
    pub label: Option<String>,
    pub disabled: Option<bool>,
    /// `Some("")` = 移出分组。
    pub group_name: Option<String>,
    /// `Some(v)`:v > 0 设限额;v <= 0 清除限额(NULL,不限)。
    pub quota_tokens: Option<i64>,
    /// true = 把 used_tokens 归零(限额周期重置)。
    pub reset_used: bool,
}

/// 一个分组(账号组,同时用于 key 的组织归类)。
#[derive(Debug, Clone, Serialize)]
pub struct GroupRow {
    pub name: String,
    /// 前端 chip 颜色(如 "#7c6cf6";'' = 默认)。
    pub color: String,
    pub note: String,
    /// 组内账号数 / 绑定 key 数(列表页直接展示,免前端二次聚合)。
    pub account_count: u64,
    pub key_count: u64,
    pub created_at: i64,
    /// 组内成员数(成员边条数)。与 `account_count`(**归属**本组的账号数)是两件事:
    /// 一个号可以归属 G0、同时是低价组的成员,那时它只计入 G0 的 account_count,
    /// 但同时出现在两个组的 member_count 里。
    pub member_count: u64,
}

/// 一个上游账号(配置态;运行态由 worker 调度器快照提供)。
/// `extra` 是 provider 专属字段的 JSON 文本(refresh_token 等敏感值在内,
/// admin 端点返回前须脱敏)。
#[derive(Debug, Clone, Serialize)]
pub struct AccountRow {
    pub account_id: String,
    pub group_name: String,
    pub provider: String,
    pub max_concurrency: i64,
    pub disabled: bool,
    pub extra: String,
    pub created_at: i64,
    /// 累计成功请求数(监控用,非计费)。每次上游调用**终态**收尾 +1(见 worker::write_request_log)。
    pub success_count: i64,
    /// 累计失败请求数(监控用,非计费)。含首包前 400/429/网络/额度耗尽等终态失败。
    pub failure_count: i64,
}

/// 账号部分更新(None 字段不动)。
#[derive(Debug, Clone, Default)]
pub struct AccountPatch {
    pub group_name: Option<String>,
    pub max_concurrency: Option<i64>,
    pub disabled: Option<bool>,
    /// 整体替换 extra JSON(凭据轮换/修正)。
    pub extra: Option<String>,
}

/// suspend 生命周期持久化行(独立表 `account_lifecycle`,与 `accounts.extra` 隔离——
/// extra 承担凭据/配置且有整体替换与导入合并路径,生命周期状态放进去会被误洗)。
///
/// 落库是事实源、内存是运行镜像:重启后按本行水合,**不会重抽退避抖动**,
/// 也不会让"已退到 24h 档"的号因部署重启提前复活。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SuspendLifecycle {
    /// 连续 suspend 次数(一次**完整**成功才清零)。
    pub suspend_streak: u32,
    /// 当前生命周期原因:`temporarily_suspended`(冷却中/观察期) /
    /// `suspended_retired`(自动退役)。None = 健康在役。
    pub reason: Option<String>,
    /// 冷却到期的绝对时刻(Unix 秒)。None = 不在冷却。
    pub retry_at: Option<i64>,
    /// 持久化世代:人工恢复单调递增;worker 写入必须匹配才算生效(条件写),
    /// 杜绝「恢复后又被 worker 队列里的旧状态反写」。
    pub epoch: i64,
    /// 同一 epoch 内的转换序号(每次生命周期转换单调递增)。条件写要求
    /// `revision` 严格更大才生效——detached 即时写之间没有顺序保证,
    /// 没有它,同 epoch 的旧状态可能最后落库、永久覆盖新状态(对抗审查二轮阻断#1)。
    pub revision: i64,
}

/// 持久化的 Google Plan (3P) DPoP-Nonce 记录（用于重启后恢复 `NonceCache`，避免全池齐步撞 400）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, serde::Deserialize)]
pub struct DpopNonceRow {
    pub account_id: String,
    pub key_fp: String,
    pub nonce: String,
    pub updated_at: i64,
}

/// 控制面存储:鉴权、账号/key/组元数据。
#[async_trait]
pub trait ControlStore: Send + Sync {
    /// 校验一个客户端 API key,返回鉴权信息(None = 无效)。
    async fn authenticate(&self, api_key: &str) -> anyhow::Result<Option<AuthenticatedKey>>;
}

/// usage 写入汇。
#[async_trait]
pub trait UsageSink: Send + Sync {
    async fn record(&self, usage: UsageRecord) -> anyhow::Result<()>;
}

// === 请求日志(调试用:存最新 N 条的报文 + 去重的媒体 blob)===

/// 从报文中抽出的媒体 blob(用户上传的图片/文档 base64)。**内容寻址**:`hash` 为 base64
/// 文本的 sha256,入库 `INSERT OR IGNORE` 自动去重——同一张图在一个会话里每轮都发,只存一份。
#[derive(Debug, Clone, Serialize)]
pub struct LogBlob {
    /// sha256(base64 文本) 十六进制,作内容寻址主键。
    pub hash: String,
    /// MIME 类型(如 `image/png` / `application/pdf`),取自同级 `media_type`,缺失为空。
    pub media_type: String,
    /// base64 原文(前端据此渲染 `data:` URI / 下载)。
    pub data: String,
    /// base64 文本字节数(原始二进制体积 ≈ 本值 ×3/4;前端据此估算原图大小)。
    pub bytes: i64,
}

/// 媒体 blob 抽取阈值:base64 字符串短于此(典型 1x1 占位/小图标)不抽,留原样省去引用开销。
const LOG_BLOB_MIN_LEN: usize = 256;

/// Base64 `data:` URI 前缀（`data:<mime>[;...];base64,`）的上限字节数，防止畸形超长参数头放大内存。
const MAX_DATA_URI_PREFIX_LEN: usize = 256;

/// [`extract_log_blobs_tracked`] 记录 JSON Pointer 字符串的累计字节硬上限(2 MiB)。
/// 防止恶意深嵌套/超长键名叠加大量媒体字段导致 O(depth × count) 内存放大与 OOM;
/// 触顶后停止记录后续槽位指针(媒体抽取本身照常执行,已记录的槽位仍可精确还原)。
const MAX_TRACKED_POINTER_BYTES: usize = 2 * 1024 * 1024;

/// [`extract_log_blobs_tracked`] 记录的单个媒体抽取槽位：RFC 6901 JSON Pointer、内容 hash，
/// 以及原值为 `data:<mime>;base64,...` 时的精确前缀（供 [`restore_log_blobs_at`] 字节级无损还原）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LogBlobSlot {
    pub pointer: String,
    pub hash: String,
    pub data_uri_prefix: Option<String>,
}

/// 从 JSON 报文里**就地**抽出媒体 base64,替换为 `"blob:<hash>"` 短引用,返回抽出的 blob 列表
/// (未去重;去重在入库时按 hash 做)。
///
/// **字段感知**:
/// - Anthropic `image/document.source.data`（需同级有 `media_type` 或 `type=="base64"`）、
///   Kiro `source.bytes`、`images[].source.bytes`；
/// - OpenAI Responses / Chat Completions 的 `image_url`（字符串或其子对象 `image_url.url` 为
///   `data:<mime>;base64,...`）与 `input_file.file_data`（`data:<mime>;base64,...` 或同级
///   `type=="input_file"` 下的纯 base64 长串）。
///
/// 对话正文走 `text` 键、普通 HTTP(S) 图片链接、非媒体对象下的 `data`/`url` **绝不会被误抽**。
/// `data:` URI 会剥离前缀、存纯 base64 与归一化小写 `media_type`，与 Anthropic 抽取结果共享同一套
/// `sha256` 去重口径与前端 `MediaView` 渲染契约。
///
/// 普通日志路径完全不构造或克隆 JSON Pointer 字符串。
pub fn extract_log_blobs(v: &mut Value) -> Vec<LogBlob> {
    let mut out = Vec::new();
    extract_blobs_into(v, &mut out, None, false);
    out
}

/// 同 [`extract_log_blobs`],同时记录每个实际被抽取字段的 [`LogBlobSlot`]，
/// 供 [`restore_log_blobs_at`] 精确还原而不误伤客户原本提交的字面量 `"blob:<hash>"` 或触发重复放大。
///
/// 累计记录的指针与前缀字节数受 [`MAX_TRACKED_POINTER_BYTES`] 硬上限约束;超限时跳过后续槽位记录,
/// 但所有媒体字段仍照常抽取为 `blob:<hash>`。
pub fn extract_log_blobs_tracked(v: &mut Value) -> (Vec<LogBlob>, Vec<LogBlobSlot>) {
    extract_log_blobs_tracked_with_cap(v, MAX_TRACKED_POINTER_BYTES)
}

fn extract_log_blobs_tracked_with_cap(
    v: &mut Value,
    max_pointer_bytes: usize,
) -> (Vec<LogBlob>, Vec<LogBlobSlot>) {
    let mut out = Vec::new();
    let mut tracker = SlotTracker {
        path: String::new(),
        slots: Vec::new(),
        pointer_bytes: 0,
        max_pointer_bytes,
    };
    extract_blobs_into(v, &mut out, Some(&mut tracker), false);
    (out, tracker.slots)
}

struct SlotTracker {
    path: String,
    slots: Vec<LogBlobSlot>,
    pointer_bytes: usize,
    max_pointer_bytes: usize,
}

impl SlotTracker {
    fn remaining_bytes(&self) -> usize {
        self.max_pointer_bytes.saturating_sub(self.pointer_bytes)
    }
}

fn escaped_segment_len(seg: &str) -> usize {
    // '/' + seg 原字节数 + 每个 '~' / '/' 额外多 1 字节("~0" / "~1")。
    1 + seg.len() + seg.bytes().filter(|&b| b == b'~' || b == b'/').count()
}

fn decimal_len(mut n: usize) -> usize {
    let mut digits = 1;
    while n >= 10 {
        n /= 10;
        digits += 1;
    }
    digits
}

/// 解析 RFC 2397 base64 `data:` URI（如 `data:image/png;base64,<b64>`）。
/// 仅在 payload 达到 [`LOG_BLOB_MIN_LEN`] 且 MIME 合法（可为空）时返回 `(lowercase_media_type, comma_byte_idx)`；
/// 非 `data:` URI、非 `;base64`、畸形 MIME 或过短 payload 一律返回 `None`。
fn parse_base64_data_uri(s: &str) -> Option<(String, usize)> {
    if s.len() < 13 || !s.as_bytes()[..5].eq_ignore_ascii_case(b"data:") {
        return None;
    }
    let search_end = s.len().min(MAX_DATA_URI_PREFIX_LEN);
    let comma = s.as_bytes()[..search_end].iter().position(|&b| b == b',')?;
    let payload = &s[comma + 1..];
    if payload.len() < LOG_BLOB_MIN_LEN {
        return None;
    }
    let meta = &s[5..comma];
    let (before_b64, b64_tag) = meta.rsplit_once(';')?;
    if !b64_tag.trim().eq_ignore_ascii_case("base64") {
        return None;
    }
    let raw_mime = before_b64.split(';').next().unwrap_or("").trim();
    if raw_mime.is_empty() {
        return Some((String::new(), comma));
    }
    let (top, sub) = raw_mime.split_once('/')?;
    let valid_token = |t: &str| {
        !t.is_empty()
            && t.bytes().all(|b| {
                b.is_ascii_alphanumeric()
                    || matches!(b, b'!' | b'#' | b'$' | b'&' | b'^' | b'_' | b'.' | b'+' | b'-')
            })
    };
    if !valid_token(top) || !valid_token(sub) {
        return None;
    }
    Some((raw_mime.to_ascii_lowercase(), comma))
}

/// [`extract_log_blobs_tracked`] 的精确逆操作:仅按记录的 JSON Pointer 位置把实际被抽取过的
/// 媒体字段还原回原始值(含 `data:<mime>;base64,` 前缀);客户原始请求里自己写的字面量
/// `"blob:<hash>"`(包括在 `data` / `bytes` / `image_url` / `file_data` 字段里)绝不会被改写或重复展开。
pub fn restore_log_blobs_at(v: &mut Value, blobs: &[LogBlob], slots: &[LogBlobSlot]) {
    if blobs.is_empty() || slots.is_empty() {
        return;
    }
    let by_hash: std::collections::HashMap<&str, &str> =
        blobs.iter().map(|b| (b.hash.as_str(), b.data.as_str())).collect();
    for slot in slots {
        let Some(&data) = by_hash.get(slot.hash.as_str()) else {
            continue;
        };
        if let Some(target) = v.pointer_mut(&slot.pointer) {
            if target.as_str().and_then(|s| s.strip_prefix("blob:")) == Some(slot.hash.as_str()) {
                let restored = match &slot.data_uri_prefix {
                    Some(prefix) => format!("{prefix}{data}"),
                    None => data.to_string(),
                };
                *target = Value::String(restored);
            }
        }
    }
}

fn push_pointer_segment(path: &mut String, seg: &str) {
    path.push('/');
    for ch in seg.chars() {
        match ch {
            '~' => path.push_str("~0"),
            '/' => path.push_str("~1"),
            c => path.push(c),
        }
    }
}

fn extract_blobs_into(
    v: &mut Value,
    out: &mut Vec<LogBlob>,
    mut tracker: Option<&mut SlotTracker>,
    in_image_url: bool,
) {
    match v {
        Value::Object(map) => {
            // 同级 media_type 给 data/bytes 用(不可变借用,在进入 iter_mut 前 clone 出)。
            let media_type = map
                .get("media_type")
                .and_then(|m| m.as_str())
                .unwrap_or("")
                .to_string();
            let obj_type = map.get("type").and_then(|t| t.as_str());
            // 是否为媒体 source 对象:有 media_type 或 type=="base64"。用于收紧 "data" 抽取——
            // 只有真正的 image/document.source 才抽,避免把工具入参里名为 "data" 的长正文误抽。
            let looks_like_source = !media_type.is_empty() || obj_type == Some("base64");
            let is_input_file = obj_type == Some("input_file");
            let is_image_obj = in_image_url || matches!(obj_type, Some("image_url" | "input_image"));
            let base_len = tracker.as_ref().map_or(0, |t| t.path.len());
            for (k, val) in map.iter_mut() {
                // 返回 Some((blob_media_type, Option<data_uri_comma_idx>)) 表示命中媒体字段。
                let extraction = val.as_str().and_then(|s| {
                    if (k == "bytes" || (k == "data" && looks_like_source))
                        && s.len() >= LOG_BLOB_MIN_LEN
                    {
                        Some((media_type.clone(), None))
                    } else if k == "image_url" || (k == "url" && is_image_obj) {
                        parse_base64_data_uri(s).map(|(mt, comma)| (mt, Some(comma)))
                    } else if k == "file_data" {
                        if let Some((mt, comma)) = parse_base64_data_uri(s) {
                            Some((mt, Some(comma)))
                        } else if is_input_file
                            && s.len() >= LOG_BLOB_MIN_LEN
                            && !s.as_bytes().get(..7).is_some_and(|p| p.eq_ignore_ascii_case(b"http://"))
                            && !s.as_bytes().get(..8).is_some_and(|p| p.eq_ignore_ascii_case(b"https://"))
                            && !s.as_bytes().get(..5).is_some_and(|p| p.eq_ignore_ascii_case(b"data:"))
                        {
                            Some((media_type.clone(), None))
                        } else {
                            None
                        }
                    } else {
                        None
                    }
                });

                if let Some((blob_media_type, data_uri_comma)) = extraction {
                    // 取出原字符串(替换为 Null 释放借用),再回填 blob 引用。
                    let mut raw = match std::mem::replace(val, Value::Null) {
                        Value::String(s) => s,
                        other => {
                            *val = other;
                            continue;
                        }
                    };
                    let data_uri_prefix = if let Some(comma) = data_uri_comma {
                        let prefix = if tracker.is_some() {
                            Some(raw[..=comma].to_string())
                        } else {
                            None
                        };
                        raw.drain(..=comma);
                        prefix
                    } else {
                        None
                    };
                    let data = raw;
                    let bytes = data.len() as i64;
                    let hash = sha256_hex(data.as_bytes());
                    *val = Value::String(format!("blob:{hash}"));
                    if let Some(t) = tracker.as_deref_mut() {
                        let seg_len = escaped_segment_len(k);
                        let prefix_len = data_uri_prefix.as_ref().map_or(0, String::len);
                        let slot_bytes = base_len.saturating_add(seg_len).saturating_add(prefix_len);
                        if slot_bytes <= t.remaining_bytes() {
                            t.path.truncate(base_len);
                            push_pointer_segment(&mut t.path, k);
                            t.pointer_bytes = t.pointer_bytes.saturating_add(
                                t.path.len().saturating_add(prefix_len),
                            );
                            t.slots.push(LogBlobSlot {
                                pointer: t.path.clone(),
                                hash: hash.clone(),
                                data_uri_prefix,
                            });
                            t.path.truncate(base_len);
                        }
                    }
                    out.push(LogBlob {
                        hash,
                        media_type: blob_media_type,
                        data,
                        bytes,
                    });
                } else {
                    let child_in_image_url = k == "image_url";
                    if let Some(t) = tracker.as_deref_mut() {
                        let seg_len = escaped_segment_len(k);
                        if base_len.saturating_add(seg_len) < t.remaining_bytes() {
                            t.path.truncate(base_len);
                            push_pointer_segment(&mut t.path, k);
                            extract_blobs_into(val, out, Some(&mut *t), child_in_image_url);
                            t.path.truncate(base_len);
                        } else {
                            extract_blobs_into(val, out, None, child_in_image_url);
                        }
                    } else {
                        extract_blobs_into(val, out, None, child_in_image_url);
                    }
                }
            }
            if let Some(t) = tracker {
                t.path.truncate(base_len);
            }
        }
        Value::Array(a) => {
            if let Some(t) = tracker {
                let base_len = t.path.len();
                for (idx, x) in a.iter_mut().enumerate() {
                    let seg_len = 1 + decimal_len(idx);
                    if base_len.saturating_add(seg_len) < t.remaining_bytes() {
                        t.path.truncate(base_len);
                        t.path.push('/');
                        use std::fmt::Write;
                        let _ = write!(&mut t.path, "{idx}");
                        extract_blobs_into(x, out, Some(&mut *t), false);
                        t.path.truncate(base_len);
                    } else {
                        extract_blobs_into(x, out, None, false);
                    }
                }
                t.path.truncate(base_len);
            } else {
                for x in a.iter_mut() {
                    extract_blobs_into(x, out, None, false);
                }
            }
        }
        _ => {}
    }
}

fn sha256_hex(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    let digest = hasher.finalize();
    let mut s = String::with_capacity(digest.len() * 2);
    for b in digest {
        use std::fmt::Write;
        let _ = write!(s, "{b:02x}");
    }
    s
}

/// 一条请求日志(写入 DTO)。保留**发 Kiro 前的报文**与**用户原始 Anthropic 报文**(文本完整,
/// 媒体 base64 已抽到 `blobs` 去重存储,正文以 `blob:<hash>` 引用),便于调试工具调用/转换问题。
/// 环形保留最新 N 条(见 `SqliteStore::insert_request_log`)。
#[derive(Debug, Clone)]
pub struct RequestLog {
    pub client_key_id: String,
    /// 下游标注的终端用户(同 [`UsageRecord::end_user`])。
    pub end_user: String,
    /// 执行通道(`provider.family()`,同 [`UsageRecord::lane`])。
    pub lane: String,
    pub account_id: String,
    pub model: String,
    /// 客户端是否请求流式。
    pub stream: bool,
    pub success: bool,
    /// 我方/上游返回码(可空)。
    pub status_code: Option<i64>,
    /// 错误分类(可空,如 rate_limited / quota_exhausted)。
    pub error_kind: Option<String>,
    /// 总耗时毫秒(可空)。
    pub duration_ms: Option<i64>,
    /// 首字节毫秒(流式,可空)。
    pub ttfb_ms: Option<i64>,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cache_read_tokens: u64,
    pub cache_creation_tokens: u64,
    /// 上报给客户的总 token("报",cache-sim 上报口径)。
    pub reported_tokens: u64,
    /// 真:上游真实 cacheReadInputTokens(Kiro tokenUsageEvent;0=miss/无该信号)。
    pub real_cache_read_tokens: u64,
    /// credit:Kiro meteringEvent.usage(真号本次真实计费;0=无该信号)。
    pub metering_credit: f64,
    /// 用户发来的原始 Anthropic 请求体(JSON 文本,媒体已替换为 `blob:<hash>` 引用)。
    pub client_payload: String,
    /// 转换后、发往 Kiro 前的请求体(JSON 文本,媒体已替换为 `blob:<hash>` 引用)。
    pub kiro_payload: String,
    /// 模型回复(我方把上游 SSE 折叠成的单条 Anthropic Messages 响应 JSON;失败/无回复=空串)。
    /// 便于复盘"用户问了什么→模型答了什么";正文为纯文本/思考/工具调用,不含媒体 blob。
    pub response_payload: String,
    /// 从两份报文抽出的媒体 blob(图片/文档),入库按 hash 去重。
    pub blobs: Vec<LogBlob>,
}

/// 请求日志列表项(**不含**大 payload,列表页用——避免一次拉回上百万字符)。
#[derive(Debug, Clone, Serialize)]
pub struct RequestLogRow {
    pub id: i64,
    pub created_at: i64,
    pub client_key_id: String,
    /// 下游标注的终端用户(旧日志 / 没带 = 空串)。
    pub end_user: String,
    /// 执行通道(`provider.family()`;旧日志 = 空串)。
    #[serde(default)]
    pub lane: String,
    /// 实际生效的服务档位（如 Codex 上游回传的 `"priority"` / `"flex"` / `"default"`；旧日志 = 空串）。
    #[serde(default)]
    pub service_tier: String,
    pub account_id: String,
    pub model: String,
    pub stream: bool,
    pub success: bool,
    pub status_code: Option<i64>,
    pub error_kind: Option<String>,
    pub duration_ms: Option<i64>,
    pub ttfb_ms: Option<i64>,
    pub input_tokens: i64,
    pub output_tokens: i64,
    pub cache_read_tokens: i64,
    pub cache_creation_tokens: i64,
    pub reported_tokens: i64,
    /// 真:上游真实命中(0=miss)。
    pub real_cache_read_tokens: i64,
    /// credit:Kiro 原生计费(真号真实消耗)。
    pub metering_credit: f64,
}

/// 请求日志详情(含报文 + 该日志引用的去重媒体 blob,详情页/调试用)。
#[derive(Debug, Clone, Serialize)]
pub struct RequestLogDetail {
    #[serde(flatten)]
    pub row: RequestLogRow,
    pub client_payload: String,
    pub kiro_payload: String,
    /// 模型回复(折叠后的 Anthropic Messages 响应 JSON;旧日志/失败请求=空串)。
    pub response_payload: String,
    /// 本条日志报文里 `blob:<hash>` 引用到的媒体(图片/文档),前端据此渲染。
    pub blobs: Vec<LogBlob>,
}

/// 请求日志的一份报文列(详情接口按它单独取正文)。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LogPayloadKind {
    /// 用户原始请求体(`client_payload`)。
    Client,
    /// 发往上游前的请求体(`kiro_payload`)。
    Upstream,
    /// 模型回复 / 客户端实收错误体(`response_payload`)。
    Response,
}

impl LogPayloadKind {
    /// URL 段名,与旧详情 JSON 的字段前缀一致(`client` / `kiro` / `response`)。
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "client" => Some(Self::Client),
            "kiro" => Some(Self::Upstream),
            "response" => Some(Self::Response),
            _ => None,
        }
    }
}

/// 一份报文的体积(不含正文)。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
pub struct LogPayloadSize {
    /// 解压后的字节数(gzip 行取尾部 ISIZE,旧明文行即原长);0 = 空报文。
    pub bytes: i64,
    /// 库内实际存储字节数(gzip 压缩后)。
    pub stored_bytes: i64,
}

/// 三份报文的体积。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
pub struct LogPayloadSizes {
    pub client: LogPayloadSize,
    pub kiro: LogPayloadSize,
    pub response: LogPayloadSize,
}

/// 媒体 blob 的元数据(不含 base64 正文;正文按 hash 单独取)。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct LogBlobMeta {
    pub hash: String,
    pub media_type: String,
    /// base64 文本字节数。
    pub bytes: i64,
}

/// 请求日志详情的轻量形态:元数据 + 各报文体积 + 引用媒体的 hash/大小。
/// 报文与媒体正文都不在其中,由前端按需单独拉取。
#[derive(Debug, Clone, Serialize)]
pub struct RequestLogMeta {
    #[serde(flatten)]
    pub row: RequestLogRow,
    pub payloads: LogPayloadSizes,
    pub blobs: Vec<LogBlobMeta>,
}

/// 请求日志筛选(列表查询)。
#[derive(Debug, Clone, Default)]
pub struct RequestLogFilter {
    pub since_unix: Option<i64>,
    pub until_unix: Option<i64>,
    pub account_id: Option<String>,
    pub model: Option<String>,
    /// `Some(true)`=只看成功;`Some(false)`=只看失败;`None`=全部。
    pub success: Option<bool>,
    /// 按执行通道筛选(精确匹配;`None` 或空串 = 不限)。
    pub lane: Option<String>,
    /// 返回条数上限(0 或负 → 用调用方默认)。
    pub limit: i64,
    /// 分页偏移(跳过前 N 条,id 降序;0=第一页)。
    pub offset: i64,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extract_pulls_anthropic_image_keeps_text() {
        let big = "A".repeat(LOG_BLOB_MIN_LEN + 10);
        let mut v = serde_json::json!({
            "messages": [{
                "role": "user",
                "content": [
                    {"type": "text", "text": "看这张图,a+b/c=d 是什么"},
                    {"type": "image", "source": {"type": "base64", "media_type": "image/png", "data": big}}
                ]
            }]
        });
        let blobs = extract_log_blobs(&mut v);
        assert_eq!(blobs.len(), 1, "应抽出 1 个 blob");
        assert_eq!(blobs[0].media_type, "image/png");
        assert_eq!(blobs[0].bytes, (LOG_BLOB_MIN_LEN + 10) as i64);
        // 报文里 data 变成 blob 引用,正文原样保留。
        let s = serde_json::to_string(&v).unwrap();
        assert!(s.contains(&format!("blob:{}", blobs[0].hash)));
        assert!(s.contains("看这张图"));
        assert!(s.contains("a+b/c=d"), "含标点正文不应被误抽");
        assert!(!s.contains(&"A".repeat(LOG_BLOB_MIN_LEN)), "原始 base64 不应留在报文");
    }

    #[test]
    fn extract_dedup_same_image_same_hash() {
        // 同一张图出现两次(模拟多轮重复发) → 同 hash,前端/入库据此去重。
        let big = "Zm9v".repeat(100);
        let mut v = serde_json::json!({
            "a": {"source": {"bytes": big.clone()}},
            "b": {"source": {"bytes": big}},
        });
        let blobs = extract_log_blobs(&mut v);
        assert_eq!(blobs.len(), 2);
        assert_eq!(blobs[0].hash, blobs[1].hash, "相同内容 → 相同 hash");
    }

    #[test]
    fn extract_skips_bare_data_without_media_sibling() {
        // 工具入参里名为 "data" 的长正文(无 media_type / type=base64 同级)不应被误抽。
        let long = "x".repeat(LOG_BLOB_MIN_LEN + 10);
        let mut v = serde_json::json!({ "input": { "data": long.clone() } });
        let blobs = extract_log_blobs(&mut v);
        assert!(blobs.is_empty(), "非媒体 source 的 data 不抽");
        assert!(serde_json::to_string(&v).unwrap().contains(&long), "长正文原样保留");
    }

    #[test]
    fn extract_pulls_kiro_bytes() {
        let big = "Qk0".to_string() + &"B".repeat(LOG_BLOB_MIN_LEN);
        let mut v = serde_json::json!({ "source": { "bytes": big } });
        let blobs = extract_log_blobs(&mut v);
        assert_eq!(blobs.len(), 1);
        assert_eq!(blobs[0].media_type, "", "Kiro 线缆无同级 media_type → 空");
    }

    #[test]
    fn extract_skips_short_and_text_fields() {
        let long_text = "The quick brown fox. ".repeat(50); // 长正文(含空格)在 text 键
        let mut v = serde_json::json!({
            "text": long_text.clone(),
            "data": "c2hvcnQ=",  // 短 base64 < 阈值
        });
        let blobs = extract_log_blobs(&mut v);
        assert!(blobs.is_empty(), "text 键与短 data 都不抽");
        let s = serde_json::to_string(&v).unwrap();
        assert!(s.contains("The quick brown fox."));
        assert!(s.contains("c2hvcnQ="));
    }

    #[test]
    fn restore_log_blobs_roundtrips_media_and_ignores_unextracted_literals() {
        let img = "QUJD".repeat(100);
        let kiro_bytes = "Qk0".to_string() + &"B".repeat(LOG_BLOB_MIN_LEN);
        let img_hash = sha256_hex(img.as_bytes());
        let literal_ref = format!("blob:{img_hash}");
        let original = serde_json::json!({
            "messages": [{
                "role": "user",
                "content": [
                    { "type": "text", "text": literal_ref },
                    // 客户在媒体字段里直接传了短字面量 `blob:<hash>`:未被抽取,还原时不得改写或放大。
                    { "type": "image", "source": { "type": "base64", "media_type": "image/png", "data": literal_ref } },
                    { "type": "image", "source": { "type": "base64", "media_type": "image/png", "data": img } }
                ]
            }],
            "special~key/with/slash": { "bytes": kiro_bytes }
        });
        let mut mutated = original.clone();
        let (blobs, slots) = extract_log_blobs_tracked(&mut mutated);
        assert_eq!(blobs.len(), 2);
        assert_eq!(slots.len(), 2);
        assert_ne!(mutated, original);

        restore_log_blobs_at(&mut mutated, &blobs, &slots);
        assert_eq!(mutated, original);
    }

    #[test]
    fn extract_log_blobs_without_slots_and_tracked_respects_pointer_byte_cap() {
        let img = "QUJD".repeat(64); // 256 bytes == LOG_BLOB_MIN_LEN
        let items: Vec<Value> = (0..150)
            .map(|_| serde_json::json!({ "source": { "bytes": img } }))
            .collect();
        // 20 层 × 1024 字节键名 → 公共前缀 > 20 KiB,150 个媒体字段累计指针超 3 MiB(> 2 MiB 上限)。
        let long_key = "k".repeat(1024);
        let mut deep = Value::Array(items);
        for _ in 0..20 {
            let mut m = serde_json::Map::new();
            m.insert(long_key.clone(), deep);
            deep = Value::Object(m);
        }

        // 普通路径:无 slot 追踪,所有媒体照常抽出并替换为 blob:<hash>。
        let mut untracked = deep.clone();
        let plain_blobs = extract_log_blobs(&mut untracked);
        assert_eq!(plain_blobs.len(), 150);
        let plain_json = serde_json::to_string(&untracked).unwrap();
        assert!(!plain_json.contains(&img));

        // 追踪路径:所有媒体照常抽出,但累计指针字节严格受 MAX_TRACKED_POINTER_BYTES 限制。
        let mut tracked = deep.clone();
        let (tracked_blobs, slots) = extract_log_blobs_tracked(&mut tracked);
        assert_eq!(tracked_blobs.len(), 150);
        assert!(!slots.is_empty() && slots.len() < 150, "应触发指针上限截断: slots={}", slots.len());
        let total_ptr_bytes: usize = slots
            .iter()
            .map(|s| s.pointer.len() + s.data_uri_prefix.as_ref().map_or(0, String::len))
            .sum();
        assert!(
            total_ptr_bytes <= MAX_TRACKED_POINTER_BYTES,
            "total_ptr_bytes={total_ptr_bytes} > {MAX_TRACKED_POINTER_BYTES}"
        );
        // 已记录的槽位仍可精确还原回原始 base64。
        restore_log_blobs_at(&mut tracked, &tracked_blobs, &slots);
        for slot in &slots {
            assert_eq!(tracked.pointer(&slot.pointer).and_then(Value::as_str), Some(img.as_str()));
        }

        // 超长键名子树无法追踪时,不应污染或阻断后续短路径兄弟节点的追踪。
        let mut mixed = serde_json::json!({
            "a_huge": { "nested": { "bytes": img.clone() } },
            "z_ok": { "bytes": img.clone() }
        });
        // cap=20 字节: "/a_huge/nested/bytes"(20) 放得下,把 cap 收紧到 14 让前者超限、"/z_ok/bytes"(11) 仍可记录。
        let (mixed_blobs, mixed_slots) = extract_log_blobs_tracked_with_cap(&mut mixed, 14);
        assert_eq!(mixed_blobs.len(), 2);
        assert_eq!(mixed_slots.len(), 1);
        assert_eq!(mixed_slots[0].pointer, "/z_ok/bytes");
    }

    #[test]
    fn extract_pulls_openai_responses_media_and_skips_dirty_or_non_media_fields() {
        let png_b64 = "iVBORw0K".repeat(40); // 320 bytes >= LOG_BLOB_MIN_LEN
        let jpeg_b64 = "/9j/4AAQ".repeat(40);
        let pdf_b64 = "JVBERi0x".repeat(40);
        let raw_file_b64 = "UEsDBBQA".repeat(40);
        let png_uri = format!("data:IMAGE/PNG;charset=utf-8;base64,{png_b64}");
        let jpeg_uri = format!("data:image/jpeg;base64,{jpeg_b64}");
        let pdf_uri = format!("data:application/pdf;base64,{pdf_b64}");
        let short_uri = "data:image/png;base64,iVBORw0K".to_string();
        let plain_text_uri = format!("data:text/plain,{}", "a".repeat(300));
        let bad_mime_uri = format!("data:image/png<script>;base64,{png_b64}");
        let huge_prefix_uri = format!("data:image/png;p={};base64,{png_b64}", "x".repeat(300));
        let non_media_url = format!("data:image/png;base64,{png_b64}");
        let https_url = "https://example.com/screenshot.png";

        let original = serde_json::json!({
            "model": "gpt-6.3-astra",
            "input": [
                {
                    "type": "custom_tool_call_output",
                    "output": [
                        { "type": "input_text", "text": png_uri },
                        { "type": "input_image", "image_url": png_uri, "detail": "original" },
                        { "type": "input_image", "image_url": https_url },
                        { "type": "input_image", "image_url": short_uri },
                        { "type": "input_image", "image_url": plain_text_uri },
                        { "type": "input_image", "image_url": bad_mime_uri },
                        { "type": "input_image", "image_url": huge_prefix_uri },
                        { "type": "input_image", "image_url": { "url": jpeg_uri, "detail": "high" } },
                        { "type": "input_file", "filename": "a.pdf", "file_data": pdf_uri },
                        { "type": "input_file", "filename": "b.bin", "file_data": raw_file_b64 },
                        { "type": "input_file", "filename": "c.pdf", "file_data": https_url },
                    ]
                },
                {
                    "type": "message",
                    "role": "user",
                    "content": [
                        { "type": "image_url", "image_url": { "url": jpeg_uri } },
                        // 非媒体对象里的 url 字段，即使长像 data URI 也不应误抽。
                        { "type": "custom_link", "url": non_media_url },
                        // 非 input_file 对象的普通长串 file_data 不应误抽。
                        { "type": "note", "file_data": raw_file_b64 },
                    ]
                }
            ]
        });

        let mut mutated = original.clone();
        let (blobs, slots) = extract_log_blobs_tracked(&mut mutated);
        assert_eq!(blobs.len(), 5, "应抽出 png + 2×jpeg + pdf + raw_file 共 5 处媒体");
        assert_eq!(slots.len(), 5);

        let png_hash = sha256_hex(png_b64.as_bytes());
        let jpeg_hash = sha256_hex(jpeg_b64.as_bytes());
        let pdf_hash = sha256_hex(pdf_b64.as_bytes());
        let raw_hash = sha256_hex(raw_file_b64.as_bytes());

        // 1) 正文引用替换为 blob:<sha256(pure_b64)>，与 Anthropic 同口径去重。
        assert_eq!(
            mutated.pointer("/input/0/output/1/image_url").and_then(Value::as_str),
            Some(format!("blob:{png_hash}").as_str())
        );
        assert_eq!(
            mutated.pointer("/input/0/output/7/image_url/url").and_then(Value::as_str),
            Some(format!("blob:{jpeg_hash}").as_str())
        );
        assert_eq!(
            mutated.pointer("/input/0/output/8/file_data").and_then(Value::as_str),
            Some(format!("blob:{pdf_hash}").as_str())
        );
        assert_eq!(
            mutated.pointer("/input/0/output/9/file_data").and_then(Value::as_str),
            Some(format!("blob:{raw_hash}").as_str())
        );
        assert_eq!(
            mutated.pointer("/input/1/content/0/image_url/url").and_then(Value::as_str),
            Some(format!("blob:{jpeg_hash}").as_str())
        );

        // 2) blob 存纯 base64 + 归一化小写 media_type。
        assert_eq!(blobs[0].media_type, "image/png");
        assert_eq!(blobs[0].data, png_b64);
        assert_eq!(blobs[0].bytes, png_b64.len() as i64);
        assert_eq!(blobs[1].media_type, "image/jpeg");
        assert_eq!(blobs[1].data, jpeg_b64);
        assert_eq!(blobs[2].media_type, "application/pdf");
        assert_eq!(blobs[2].data, pdf_b64);
        assert_eq!(blobs[3].media_type, "");
        assert_eq!(blobs[3].data, raw_file_b64);
        assert_eq!(blobs[4].hash, blobs[1].hash, "重复图 hash 一致");

        // 3) 脏输入与非媒体字段必须原样保留。
        assert_eq!(mutated.pointer("/input/0/output/0/text").and_then(Value::as_str), Some(png_uri.as_str()));
        assert_eq!(mutated.pointer("/input/0/output/2/image_url").and_then(Value::as_str), Some(https_url));
        assert_eq!(mutated.pointer("/input/0/output/3/image_url").and_then(Value::as_str), Some(short_uri.as_str()));
        assert_eq!(mutated.pointer("/input/0/output/4/image_url").and_then(Value::as_str), Some(plain_text_uri.as_str()));
        assert_eq!(mutated.pointer("/input/0/output/5/image_url").and_then(Value::as_str), Some(bad_mime_uri.as_str()));
        assert_eq!(mutated.pointer("/input/0/output/6/image_url").and_then(Value::as_str), Some(huge_prefix_uri.as_str()));
        assert_eq!(mutated.pointer("/input/0/output/10/file_data").and_then(Value::as_str), Some(https_url));
        assert_eq!(mutated.pointer("/input/1/content/1/url").and_then(Value::as_str), Some(non_media_url.as_str()));
        assert_eq!(mutated.pointer("/input/1/content/2/file_data").and_then(Value::as_str), Some(raw_file_b64.as_str()));

        // 4) restore_log_blobs_at 精确还原（含原始大小写与 charset 参数的 data URI 前缀）。
        restore_log_blobs_at(&mut mutated, &blobs, &slots);
        assert_eq!(mutated, original);
    }
}
