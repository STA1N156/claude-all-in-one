//! 拒答证据留存:上游内容分类器拒答的请求,把完整客户报文落盘保留一段时间(默认 48 小时,热设置可调)。
//!
//! # 为什么要做
//!
//! 2026-11-29 追查「谁的违规请求让 10 个企业号被收回模型」时,DOG 不存请求正文,
//! caio 请求日志只留最新 2000 行(约 40 分钟),事发 3 小时后已无从查起。被拒的请求
//! 本身就是封号风险最高的那一类,单独留一份,下次能直接看到发了什么。
//!
//! # 做法
//!
//! - 目录 = 控制面库同级的 `refusal-evidence/`(容器里是 `/app/data/refusal-evidence`),
//!   目录 0700、文件 0600:里面是客户原文。
//! - 每条一个 `<毫秒时间戳>-<模型>-<号前缀>.json.gz`:元数据(时间、模型、号、终端用户、
//!   客户 key 的 sha256 前缀(不存 key 本身)、会话键前缀(对得上会话级拦截)、客户收到的
//!   拒答文案)+ 原始请求体。只在 Kiro worker 上留(与 [`super::conv_refusal`] 同开关)。
//! - 记录组装、哈希、压缩、写盘都丢给阻塞线程池,不卡请求收尾;失败只打日志。
//! - 清理:启动时一次;之后每次尝试写入(成功与否)若距上次清理超过 10 分钟,删保留期之前的
//!   文件与残留的临时文件;总量超过上限(默认 300MB,文件数随之放大)时从最旧的删起(139 根分区常年 80%+)。
//!
//! 未初始化(单测、没有库路径的进程)时不落盘。
//! 保留时长 / 总量上限是热设置(默认 48h / 300MB),见 `purge_limits`;有效配置确认前不删任何文件。

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde_json::Value;
use sha2::{Digest, Sha256};

const DIR_NAME: &str = "refusal-evidence";
/// 保留时长与总量上限来自热设置 `refusal_guard_evidence_retention_hours` /
/// `refusal_guard_evidence_max_mb`(默认 48h / 300MB);文件数上限随总量等比放大
/// (300MB 对应 5000 个,与原先一致)。
const FILES_PER_300MB: u64 = 5000;
const PURGE_EVERY: Duration = Duration::from_secs(600);

static DIR: OnceLock<PathBuf> = OnceLock::new();
static LAST_PURGE: Mutex<Option<Instant>> = Mutex::new(None);
/// 有效拒答配置(含热设置 overlay)是否已确认载入。没确认就**不做任何删除**:
/// 拿不准保留期时按默认值删,会把后台调长保留期后应留的证据永久删掉(Kimi 复审阻断)。
static CONFIG_CONFIRMED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// 有效拒答配置已载入(启动初载全部成功,或 30s 轮询成功应用)后调用。
pub fn confirm_config() {
    CONFIG_CONFIRMED.store(true, std::sync::atomic::Ordering::Relaxed);
}

fn config_confirmed() -> bool {
    CONFIG_CONFIRMED.load(std::sync::atomic::Ordering::Relaxed)
}

/// 启动时调用一次:`db_path` 是控制面库路径,证据目录放在它旁边。
///
/// **这里不清理**:此时热设置还没载入,`refusal_guard::current()` 还是内置默认
/// (48h / 300MB)。若后台已把保留期调长,按默认清就会误删(Kimi 审查 12-03 阻断项)。
/// 启动清理放到 [`startup_purge`],由 startup 在拒答配置初载之后调用。
pub fn init(db_path: &Path) {
    let dir = db_path.parent().unwrap_or_else(|| Path::new(".")).join(DIR_NAME);
    // 在 startup_purge 之前,周期清理也不得触发(save 里按 LAST_PURGE 判断)。
    *LAST_PURGE.lock().unwrap_or_else(|p| p.into_inner()) = Some(Instant::now());
    let _ = DIR.set(dir);
}

/// 拒答配置初载完成后调用一次,按有效设置清理过期 / 超量证据。配置未确认时跳过:
/// 设置读取 / 解析 / 应用失败 → 等 30s 轮询成功应用后由周期清理接手;**库打不开**时
/// 不会有轮询,要重启后重新确认(期间证据只增不删)。
pub fn startup_purge() {
    if !config_confirmed() {
        tracing::warn!("拒答证据:有效配置未确认,跳过启动清理(不按默认保留期删除)");
    } else if let Some(dir) = DIR.get().filter(|d| d.exists()) {
        purge_if_confirmed(dir);
    }
    *LAST_PURGE.lock().unwrap_or_else(|p| p.into_inner()) = Some(Instant::now());
}

/// 一条拒答证据的元数据(原始请求体另传)。
pub struct Meta<'a> {
    pub model: &'a str,
    pub account_id: &'a str,
    pub end_user: &'a str,
    pub client_key: &'a str,
    pub client_message: Option<&'a str>,
    /// 伪造思考签名(上游验签失败)而非分类器拒答:证据里的 `conv_key` 用伪造签名键,与拦截键一致。
    pub forged_signature: bool,
}

/// 当前进程是否同时满足「上游启用会话拦截」且「证据目录已初始化」。
pub fn is_active() -> bool {
    super::conv_refusal::enabled() && DIR.get().is_some()
}

/// 记一条拒答证据。异步落盘,永不失败(失败只打日志)。
pub fn save(meta: Meta<'_>, body: &Value) {
    if !super::conv_refusal::enabled() {
        return;
    }
    let Some(dir) = DIR.get().cloned() else {
        return;
    };
    let now_ms = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis()).unwrap_or(0);
    let name = evidence_name(now_ms, meta.model, meta.account_id);
    // 请求体的深拷贝躲不掉(要带进线程池);哈希与组装 JSON 都挪到线程池里做。
    let owned = OwnedMeta::from_meta(&meta);
    let body = body.clone();
    let job = move || {
        let record = build_record(now_ms as u64, &owned, body);
        write_and_purge(&dir, &name, &record);
    };
    spawn_evidence_job(job);
}

/// 同 [`save`],用于流式收尾(已不再持有原始 `Value`,改从提前算好的会话键 + 压缩客户报文 +
/// 实际被抽取过的媒体位置精确还原原始请求)。
pub fn save_keyed(
    meta: Meta<'_>,
    conv_key: Option<[u8; 32]>,
    client_gz: Vec<u8>,
    blobs: Vec<gw_core::store::LogBlob>,
    blob_slots: Vec<gw_core::store::LogBlobSlot>,
) {
    if !super::conv_refusal::enabled() {
        return;
    }
    let Some(dir) = DIR.get().cloned() else {
        return;
    };
    let now_ms = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis()).unwrap_or(0);
    let name = evidence_name(now_ms, meta.model, meta.account_id);
    let owned = OwnedMeta::from_meta(&meta);
    let job = move || {
        let mut body = if client_gz.is_empty() {
            Value::Null
        } else {
            let text = gw_store::ungzip_text(client_gz);
            serde_json::from_str::<Value>(&text).unwrap_or(Value::String(text))
        };
        gw_core::store::restore_log_blobs_at(&mut body, &blobs, &blob_slots);
        let conv = conv_key.map(|k| hex_prefix(&k, 8));
        let record = build_record_with_key(now_ms as u64, &owned, conv, body);
        write_and_purge(&dir, &name, &record);
    };
    spawn_evidence_job(job);
}

fn spawn_evidence_job(job: impl FnOnce() + Send + 'static) {
    match tokio::runtime::Handle::try_current() {
        Ok(h) => {
            h.spawn_blocking(job);
        }
        Err(_) => job(),
    }
}

/// 证据文件名:`<毫秒>-<模型>-<号>-<序号>-<完整UUID>.json.gz`。进程内序号叠加 UUID
/// 后缀后即使多容器 worker 共用同一证据目录且 PID/序号相同也不会撞名或共用临时文件。
fn evidence_name(now_ms: u128, model: &str, account_id: &str) -> String {
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let seq = SEQ.fetch_add(1, Ordering::Relaxed) % 1_000_000;
    let uid = uuid::Uuid::new_v4().simple();
    format!("{now_ms}-{}-{}-{seq}-{uid}.json.gz", sanitize(model, 40), sanitize(account_id, 24))
}

struct OwnedMeta {
    model: String,
    account_id: String,
    end_user: String,
    client_key: String,
    client_message: Option<String>,
    forged_signature: bool,
}

impl OwnedMeta {
    fn from_meta(meta: &Meta<'_>) -> Self {
        Self {
            model: meta.model.to_string(),
            account_id: meta.account_id.to_string(),
            end_user: meta.end_user.to_string(),
            client_key: meta.client_key.to_string(),
            client_message: meta.client_message.map(str::to_string),
            forged_signature: meta.forged_signature,
        }
    }
}

/// 证据记录。伪造签名的 `conv_key` 用伪造签名键(与拦截键同口径),普通拒答用普通会话键。
fn build_record(ts_ms: u64, m: &OwnedMeta, body: Value) -> Value {
    let conv = if m.forged_signature {
        super::conv_refusal::forged_key(&m.client_key, &m.end_user, &body)
    } else {
        super::conv_refusal::conv_key(&m.client_key, &m.end_user, &body)
    }
    .map(|k| hex_prefix(&k, 8));
    build_record_with_key(ts_ms, m, conv, body)
}

fn build_record_with_key(ts_ms: u64, m: &OwnedMeta, conv: Option<String>, body: Value) -> Value {
    let key_sha = key_log_tag(&m.client_key);
    serde_json::json!({
        "ts_ms": ts_ms,
        "model": m.model,
        "account_id": m.account_id,
        "end_user": m.end_user,
        "client_key_sha256": key_sha,
        "conv_key": conv,
        "forged_signature": m.forged_signature,
        "client_message": m.client_message,
        "body": body,
    })
}

fn write_and_purge(dir: &Path, name: &str, record: &Value) {
    if let Err(e) = write_one(dir, name, record) {
        tracing::warn!(error = %e, "拒答证据落盘失败");
    }
    // 写失败(多半是磁盘满)更要清理,所以不管成败都看一眼。
    let due = {
        let mut last = LAST_PURGE.lock().unwrap_or_else(|p| p.into_inner());
        let due = last.is_none_or(|t| t.elapsed() >= PURGE_EVERY);
        if due {
            *last = Some(Instant::now());
        }
        due
    };
    if due {
        purge_if_confirmed(dir);
    }
}

/// 只有有效配置已确认才删(见 [`CONFIG_CONFIRMED`])。
fn purge_if_confirmed(dir: &Path) {
    if config_confirmed() {
        purge(dir, SystemTime::now());
    }
}

fn write_one(dir: &Path, name: &str, record: &Value) -> std::io::Result<()> {
    create_private_dir(dir)?;
    let text = serde_json::to_string(record).map_err(std::io::Error::other)?;
    let gz = gw_store::gzip_text(&text);
    let tmp = dir.join(format!(".{name}.tmp"));
    use std::io::Write;
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    let mut file = options.open(&tmp)?;
    let written = file.write_all(&gz);
    drop(file);
    // 同目录硬链接原子发布完整文件;目标已存在时返回 AlreadyExists,保留原证据。
    let published = written.and_then(|()| std::fs::hard_link(&tmp, dir.join(name)));
    let cleanup = std::fs::remove_file(&tmp);
    published.and(cleanup)
}

#[cfg(unix)]
fn create_private_dir(dir: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
    if !dir.exists() {
        std::fs::DirBuilder::new().recursive(true).mode(0o700).create(dir)?;
    }
    std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))
}

#[cfg(not(unix))]
fn create_private_dir(dir: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(dir)
}

/// 删过期文件,再按总量 / 个数从最旧的删起。只碰本模块写的 `*.json.gz`。
fn purge(dir: &Path, now: SystemTime) {
    let Ok(rd) = std::fs::read_dir(dir) else {
        return;
    };
    let entries: Vec<std::fs::DirEntry> = rd.filter_map(Result::ok).collect();
    // 写到一半失败残留的临时文件:超过 1 小时的直接删(正常写入毫秒级就 rename 掉了)。
    for e in &entries {
        let name = e.file_name().to_string_lossy().into_owned();
        if name.starts_with('.') && name.ends_with(".json.gz.tmp") {
            let stale = e
                .metadata()
                .and_then(|m| m.modified())
                .is_ok_and(|t| now.duration_since(t).is_ok_and(|age| age > Duration::from_secs(3600)));
            if stale {
                let _ = std::fs::remove_file(e.path());
            }
        }
    }
    let mut files: Vec<(SystemTime, u64, PathBuf)> = entries
        .iter()
        .filter(|e| e.file_name().to_string_lossy().ends_with(".json.gz"))
        .filter_map(|e| {
            let md = e.metadata().ok()?;
            Some((md.modified().ok()?, md.len(), e.path()))
        })
        .collect();
    let cfg = super::refusal_guard::current();
    let (retention, max_total_bytes, max_files) = purge_limits(cfg.evidence_retention_hours, cfg.evidence_max_mb);
    files.sort_by_key(|f| f.0);
    let mut total: u64 = files.iter().map(|f| f.1).sum();
    let mut count = files.len();
    let mut removed = 0usize;
    for (mtime, len, path) in &files {
        let expired = now.duration_since(*mtime).is_ok_and(|age| age > retention);
        if !expired && total <= max_total_bytes && count <= max_files {
            break;
        }
        if std::fs::remove_file(path).is_ok() {
            total = total.saturating_sub(*len);
            count -= 1;
            removed += 1;
        }
    }
    if removed > 0 {
        tracing::info!(removed, kept = count, kept_bytes = total, "拒答证据:清理过期/超量文件");
    }
}

/// (保留时长, 总字节上限, 文件数上限)。
fn purge_limits(hours: u64, max_mb: u64) -> (Duration, u64, usize) {
    let hours = hours.max(1);
    let max_mb = max_mb.max(1);
    let files = (FILES_PER_300MB.saturating_mul(max_mb) / 300).max(FILES_PER_300MB);
    (Duration::from_secs(hours * 3600), max_mb.saturating_mul(1024 * 1024), usize::try_from(files).unwrap_or(usize::MAX))
}

/// 客户端 key 的日志指纹:sha256 前 6 字节(12 位十六进制)。日志、证据只记它,**不记明文 key**
/// (明文 key 进 docker 日志等于泄密,2026-12-14 发现 worker 多处 `client_key = %client_key`)。
pub fn key_log_tag(client_key: &str) -> String {
    hex_prefix(&Sha256::digest(client_key.as_bytes()), 6)
}

fn hex_prefix(bytes: &[u8], n: usize) -> String {
    bytes.iter().take(n).map(|b| format!("{b:02x}")).collect()
}

/// 文件名片段:只留字母数字和 `-_.`,截断到 `max` 字符。
fn sanitize(s: &str, max: usize) -> String {
    let out: String = s
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.') { c } else { '_' })
        .take(max)
        .collect();
    if out.is_empty() { "-".into() } else { out }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn 清理上限随热设置() {
        let (r, b, f) = purge_limits(48, 300);
        assert_eq!((r.as_secs(), b, f), (48 * 3600, 300 * 1024 * 1024, 5000), "默认与旧常量一致");
        let (r, b, f) = purge_limits(168, 1200);
        assert_eq!((r.as_secs(), b, f), (168 * 3600, 1200 * 1024 * 1024, 20_000));
        assert_eq!(purge_limits(0, 10).2, 5000, "文件数不低于 5000");
    }
    use serde_json::json;

    #[test]
    fn 配置未确认时不删_确认后按配置删() {
        let dir = std::env::temp_dir().join(format!("refev-gate-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let old = dir.join("old.json.gz");
        std::fs::write(&old, b"x").unwrap();
        let f = std::fs::File::options().write(true).open(&old).unwrap();
        f.set_modified(SystemTime::now() - Duration::from_secs(1000 * 3600)).unwrap();
        drop(f);
        assert!(!config_confirmed(), "进程起来时默认未确认");
        purge_if_confirmed(&dir);
        assert!(old.exists(), "未确认有效配置时不得按默认保留期删除");
        confirm_config();
        purge_if_confirmed(&dir);
        assert!(!old.exists(), "确认后 1000 小时前的文件按 48h 默认被删");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn 写入可读回且权限私有() {
        let dir = std::env::temp_dir().join(format!("refev-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let rec = json!({"model": "m", "body": {"messages": [{"role": "user", "content": "x"}]}});
        write_one(&dir, "1-m-a.json.gz", &rec).unwrap();
        let raw = std::fs::read(dir.join("1-m-a.json.gz")).unwrap();
        assert_eq!(&raw[..2], &[0x1f, 0x8b], "gzip");
        let s = gw_store::ungzip_text(raw);
        assert_eq!(serde_json::from_str::<Value>(&s).unwrap(), rec);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let m = std::fs::metadata(dir.join("1-m-a.json.gz")).unwrap().permissions().mode();
            assert_eq!(m & 0o777, 0o600);
            let d = std::fs::metadata(&dir).unwrap().permissions().mode();
            assert_eq!(d & 0o777, 0o700);
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn 清理删过期留新的() {
        let dir = std::env::temp_dir().join(format!("refev-purge-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        write_one(&dir, "old.json.gz", &json!({})).unwrap();
        write_one(&dir, "new.json.gz", &json!({})).unwrap();
        std::fs::write(dir.join("other.txt"), b"x").unwrap();
        std::fs::write(dir.join(".dead.json.gz.tmp"), b"x").unwrap();
        // 把「现在」挪到 49 小时后:两份都过期;但 other.txt 不是本模块的文件,不能碰。
        purge(&dir, SystemTime::now() + Duration::from_secs(49 * 3600));
        assert!(!dir.join("old.json.gz").exists() && !dir.join("new.json.gz").exists());
        assert!(dir.join("other.txt").exists());
        assert!(!dir.join(".dead.json.gz.tmp").exists(), "残留临时文件也清");
        write_one(&dir, "fresh.json.gz", &json!({})).unwrap();
        purge(&dir, SystemTime::now());
        assert!(dir.join("fresh.json.gz").exists(), "未过期、未超量不删");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn 同一毫秒的证据不撞名() {
        let a = evidence_name(1, "m", "acc");
        let b = evidence_name(1, "m", "acc");
        assert_ne!(a, b);
        assert!(a.starts_with("1-m-acc-") && a.ends_with(".json.gz"), "{a}");
        let uid = a.trim_end_matches(".json.gz").rsplit('-').next().unwrap();
        assert_eq!(uid.len(), 32);
        assert!(uuid::Uuid::parse_str(uid).is_ok());
    }

    #[test]
    fn existing_evidence_is_not_replaced() {
        let dir = std::env::temp_dir().join(format!("refev-collision-{}", uuid::Uuid::new_v4()));
        let name = "collision.json.gz";
        write_one(&dir, name, &json!("first")).unwrap();
        let original = std::fs::read(dir.join(name)).unwrap();
        let error = write_one(&dir, name, &json!("second")).unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::AlreadyExists);
        assert_eq!(std::fs::read(dir.join(name)).unwrap(), original);
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn 伪造签名证据的会话键与拦截键一致() {
        let body = serde_json::json!({"model": "claude-sonnet-5-5", "max_tokens": 100, "messages": [
            {"role": "user", "content": "q"},
            {"role": "assistant", "content": [{"type": "thinking", "thinking": "t", "signature": "s"}]},
            {"role": "user", "content": "again"}]});
        let m = OwnedMeta {
            model: "m".into(),
            account_id: "a".into(),
            end_user: String::new(),
            client_key: "k".into(),
            client_message: None,
            forged_signature: true,
        };
        let rec = build_record(1, &m, body.clone());
        let want = super::super::conv_refusal::forged_key("k", "", &body).map(|k| hex_prefix(&k, 8));
        assert!(want.is_some());
        assert_eq!(rec["conv_key"], serde_json::json!(want));
        assert_eq!(rec["forged_signature"], true);
    }

    #[test]
    fn 文件名清洗() {
        assert_eq!(sanitize("claude-opus-5-5", 40), "claude-opus-5-5");
        assert_eq!(sanitize("a/../b c", 40), "a_.._b_c");
        assert_eq!(sanitize("", 5), "-");
        assert_eq!(sanitize("abcdefgh", 3), "abc");
    }
}
