//! admin「拦截审核」:浏览上游内容分类器拦下的请求原文(worker 落盘的拒答证据)。
//!
//! - `GET    /refusals`                    列表 + 聚合(按来源 / 系统提示 / 模型 / 结论)
//! - `GET    /refusals/export`             按筛选导出 `jsonl.gz`(含全文与结论,上限 [`EXPORT_MAX`] 份)
//! - `GET    /refusals/{name}`             单份全文
//! - `PUT    /refusals/{name}/review`      写结论与备注(空结论空备注 = 撤销)
//! - `POST   /refusals/{name}/keep`        长期保留(挪进 `kept/`,worker 的 48 小时清理不碰)
//! - `DELETE /refusals/{name}/keep`        取消保留(挪回顶层,按原时间参与清理)
//! - `POST   /refusals/{name}/disable-key` 禁用这份证据对应的客户 key
//!
//! 证据目录 = 控制面库同级的 `refusal-evidence/`(与 worker 端同一规则;139 上 router
//! 与 worker 挂的是同一个 data 目录)。目录不存在时列表为空,不报错。
//! 证据里只有客户 key 的 sha256 前缀,这里用 `api_keys` 现算前缀换成标签显示,key 原文不出接口。

mod summary;

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;

use axum::extract::{Path, Query, State};
use axum::http::{header, StatusCode};
use axum::response::IntoResponse;
use axum::routing::{get, post, put};
use axum::{Json, Router};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

pub use summary::EvidenceIndex;
use summary::{hex_prefix, valid_name, Entry, Summary};

use super::{internal_error, AdminState};

const DEFAULT_PAGE_SIZE: usize = 50;
const MAX_PAGE_SIZE: usize = 200;
/// 一次导出的份数上限(每份解压后几十 KB 到几 MB,全量导出会把 router 内存撑大)。
const EXPORT_MAX: usize = 500;
/// `kept/` 份数上限:不设自动清理,所以给个硬顶,超过就拒绝新的保留。
const KEPT_MAX: usize = 2000;
const NOTE_MAX_CHARS: usize = 2000;
/// 同一系统提示在这么多个不同会话里被拦 → 标「疑似客户端模板」。
const TEMPLATE_MIN_CONVS: usize = 3;
const TOP_N: usize = 10;
const VERDICTS: [&str; 4] = ["violation", "template", "false_positive", "pending"];
/// `end_user` 筛选的哨兵:只看没有终端用户的(聚合卡里「key + 空终端用户」那一行)。
const NO_END_USER: &str = "-";
/// 一次导出的原始体积上限(解压后字节,按缓存的摘要预估;导出要在内存里拼好再压缩)。
const EXPORT_MAX_BYTES: usize = 100 * 1024 * 1024;

pub fn router() -> Router<AdminState> {
    Router::new()
        .route("/refusals", get(list))
        .route("/refusals/export", get(export))
        .route("/refusals/{name}", get(detail))
        .route("/refusals/{name}/review", put(review))
        .route("/refusals/{name}/keep", post(keep).delete(unkeep))
        .route("/refusals/{name}/disable-key", post(disable_key))
}

fn api_error(status: StatusCode, msg: &str) -> axum::response::Response {
    (status, Json(json!({"type":"error","error":{"message": msg}}))).into_response()
}

#[derive(Debug, Default, Deserialize)]
pub struct RefusalsQuery {
    /// 起止时间(Unix 秒,含)。
    #[serde(default)]
    from: Option<i64>,
    #[serde(default)]
    to: Option<i64>,
    #[serde(default)]
    model: Option<String>,
    /// 客户 key 的 sha256 前缀。
    #[serde(default)]
    key: Option<String>,
    #[serde(default)]
    end_user: Option<String>,
    #[serde(default)]
    conv: Option<String>,
    #[serde(default)]
    sysfp: Option<String>,
    #[serde(default)]
    client: Option<String>,
    /// 结论;`none` = 未审核。
    #[serde(default)]
    verdict: Option<String>,
    #[serde(default)]
    kept: Option<bool>,
    #[serde(default)]
    page: Option<usize>,
    #[serde(default)]
    page_size: Option<usize>,
}

fn nonempty(s: &Option<String>) -> Option<&str> {
    s.as_deref().map(str::trim).filter(|s| !s.is_empty())
}

impl RefusalsQuery {
    fn in_time(&self, s: &Summary) -> bool {
        let t = (s.ts_ms / 1000) as i64;
        self.from.is_none_or(|f| t >= f) && self.to.is_none_or(|e| t <= e)
    }

    /// 时间之外的筛选(聚合只按时间圈范围,点聚合卡再叠这些)。
    fn matches(&self, e: &Entry, review: Option<&gw_store::RefusalReviewRow>) -> bool {
        let s = &e.summary;
        let eq = |want: Option<&str>, got: &str| want.is_none_or(|w| w == got);
        nonempty(&self.model).is_none_or(|m| s.model.contains(m))
            && eq(nonempty(&self.key), &s.key_hash)
            && nonempty(&self.end_user).is_none_or(|u| if u == NO_END_USER { s.end_user.is_empty() } else { u == s.end_user })
            && eq(nonempty(&self.conv), &s.conv_key)
            && eq(nonempty(&self.sysfp), &s.system_fp)
            && eq(nonempty(&self.client), &s.client)
            && self.kept.is_none_or(|k| k == e.kept)
            && nonempty(&self.verdict).is_none_or(|v| {
                let got = review.map_or("", |r| r.verdict.as_str());
                if v == "none" { got.is_empty() } else { v == got }
            })
    }
}

/// 客户 key 的显示信息(按 sha256 前缀索引)。
#[derive(Clone, Serialize)]
struct KeyInfo {
    label: String,
    group: String,
    disabled: bool,
}

fn key_map(st: &AdminState) -> anyhow::Result<HashMap<String, (String, KeyInfo)>> {
    Ok(st
        .store
        .list_api_keys()?
        .into_iter()
        .map(|k| {
            let h = hex_prefix(&Sha256::digest(k.key.as_bytes()), 6);
            let info = KeyInfo { label: k.label.unwrap_or_default(), group: k.group_name, disabled: k.disabled };
            (h, (k.key, info))
        })
        .collect())
}

#[derive(Serialize)]
struct Item<'a> {
    #[serde(flatten)]
    summary: &'a Summary,
    kept: bool,
    verdict: &'a str,
    note: &'a str,
    reviewed_at: Option<i64>,
    key: Option<&'a KeyInfo>,
}

fn item<'a>(
    e: &'a Entry,
    reviews: &'a HashMap<String, gw_store::RefusalReviewRow>,
    keys: &'a HashMap<String, (String, KeyInfo)>,
) -> Item<'a> {
    let r = reviews.get(&e.summary.name);
    Item {
        summary: &e.summary,
        kept: e.kept,
        verdict: r.map_or("", |r| r.verdict.as_str()),
        note: r.map_or("", |r| r.note.as_str()),
        reviewed_at: r.map(|r| r.updated_at),
        key: keys.get(&e.summary.key_hash).map(|(_, i)| i),
    }
}

/// 扫描证据目录(阻塞 IO 丢给线程池)。未配置目录 → 空。
async fn scan(st: &AdminState) -> Vec<Entry> {
    let Some(idx) = st.evidence.clone() else {
        return Vec::new();
    };
    tokio::task::spawn_blocking(move || idx.scan()).await.unwrap_or_default()
}

fn source_label(key_hash: &str, end_user: &str, keys: &HashMap<String, (String, KeyInfo)>) -> String {
    let base = match keys.get(key_hash) {
        Some((_, k)) if !k.label.is_empty() => k.label.clone(),
        Some(_) => format!("key {key_hash}"),
        None => format!("未知 key {key_hash}"),
    };
    if end_user.is_empty() { base } else { format!("{base} · {end_user}") }
}

/// 按时间范围内的全部证据算聚合。
fn aggregates(
    entries: &[&Entry],
    reviews: &HashMap<String, gw_store::RefusalReviewRow>,
    keys: &HashMap<String, (String, KeyInfo)>,
) -> Value {
    let mut by_source: HashMap<(&str, &str), usize> = HashMap::new();
    let mut by_model: HashMap<&str, usize> = HashMap::new();
    let mut by_verdict: HashMap<&str, usize> = HashMap::new();
    struct Sys<'a> {
        count: usize,
        convs: HashSet<&'a str>,
        sources: HashSet<(&'a str, &'a str)>,
        clients: HashMap<&'a str, usize>,
    }
    let mut by_system: HashMap<&str, Sys> = HashMap::new();
    // 按客户端形态:同一客户端的系统提示会随用户开的功能变化(记忆、工具段),指纹聚不到一起,
    // 但「Chatbox 在 N 个会话里被拦」本身就是客户端模板误拦的信号。
    let mut by_client: HashMap<&str, (usize, HashSet<&str>)> = HashMap::new();
    for e in entries {
        let s = &e.summary;
        *by_source.entry((&s.key_hash, &s.end_user)).or_default() += 1;
        *by_model.entry(&s.model).or_default() += 1;
        let v = reviews.get(&s.name).map(|r| r.verdict.as_str()).filter(|v| !v.is_empty()).unwrap_or("none");
        *by_verdict.entry(v).or_default() += 1;
        if !s.client.is_empty() {
            let c = by_client.entry(&s.client).or_default();
            c.0 += 1;
            if !s.conv_key.is_empty() {
                c.1.insert(&s.conv_key);
            }
        }
        if !s.system_fp.is_empty() {
            let g = by_system.entry(&s.system_fp).or_insert_with(|| Sys {
                count: 0,
                convs: HashSet::new(),
                sources: HashSet::new(),
                clients: HashMap::new(),
            });
            g.count += 1;
            if !s.conv_key.is_empty() {
                g.convs.insert(&s.conv_key);
            }
            g.sources.insert((&s.key_hash, &s.end_user));
            *g.clients.entry(&s.client).or_default() += 1;
        }
    }
    let mut sources: Vec<Value> = by_source
        .into_iter()
        .map(|((k, u), n)| json!({"key_hash": k, "end_user": u, "label": source_label(k, u, keys), "count": n}))
        .collect();
    sources.sort_by(|a, b| b["count"].as_u64().cmp(&a["count"].as_u64()));
    sources.truncate(TOP_N);
    let mut systems: Vec<Value> = by_system
        .into_iter()
        .map(|(fp, g)| {
            let client = g.clients.into_iter().max_by_key(|(_, n)| *n).map(|(c, _)| c).unwrap_or("");
            json!({
                "system_fp": fp,
                "count": g.count,
                "convs": g.convs.len(),
                "sources": g.sources.len(),
                "client": client,
                "suspect_template": g.convs.len() >= TEMPLATE_MIN_CONVS,
            })
        })
        .collect();
    systems.sort_by(|a, b| b["count"].as_u64().cmp(&a["count"].as_u64()));
    systems.truncate(TOP_N);
    let mut models: Vec<(&str, usize)> = by_model.into_iter().collect();
    models.sort_by_key(|m| std::cmp::Reverse(m.1));
    let mut clients: Vec<Value> = by_client
        .into_iter()
        .map(|(c, (n, convs))| json!({"client": c, "count": n, "convs": convs.len()}))
        .collect();
    clients.sort_by(|a, b| b["count"].as_u64().cmp(&a["count"].as_u64()));
    json!({
        "by_source": sources,
        "by_client": clients,
        "by_system": systems,
        "by_model": models.into_iter().map(|(m, n)| json!({"model": m, "count": n})).collect::<Vec<_>>(),
        "by_verdict": by_verdict,
    })
}

async fn list(State(st): State<AdminState>, Query(q): Query<RefusalsQuery>) -> axum::response::Response {
    let entries = scan(&st).await;
    let (reviews, keys) = match (st.store.list_refusal_reviews(), key_map(&st)) {
        (Ok(r), Ok(k)) => (r, k),
        (Err(e), _) | (_, Err(e)) => return internal_error(e),
    };
    let in_range: Vec<&Entry> = entries.iter().filter(|e| q.in_time(&e.summary)).collect();
    let filtered: Vec<&Entry> = in_range.iter().copied().filter(|e| q.matches(e, reviews.get(&e.summary.name))).collect();
    let page_size = q.page_size.unwrap_or(DEFAULT_PAGE_SIZE).clamp(1, MAX_PAGE_SIZE);
    let page = q.page.unwrap_or(1).max(1);
    let items: Vec<Item> = filtered
        .iter()
        .skip((page - 1).saturating_mul(page_size))
        .take(page_size)
        .map(|e| item(e, &reviews, &keys))
        .collect();
    Json(json!({
        "enabled": st.evidence.is_some(),
        "total": filtered.len(),
        "page": page,
        "page_size": page_size,
        "items": items,
        "aggregates": aggregates(&in_range, &reviews, &keys),
        "stats": {
            "files": entries.len(),
            "kept": entries.iter().filter(|e| e.kept).count(),
            "kept_max": KEPT_MAX,
        },
    }))
    .into_response()
}

/// 名字校验 + 定位;失败给出状态码与可外露的消息。
fn locate(st: &AdminState, name: &str) -> Result<(PathBuf, bool), (StatusCode, &'static str)> {
    if !valid_name(name) {
        return Err((StatusCode::BAD_REQUEST, "文件名不合法"));
    }
    let Some(idx) = st.evidence.as_ref() else {
        return Err((StatusCode::NOT_FOUND, "未启用证据目录"));
    };
    idx.locate(name).ok_or((StatusCode::NOT_FOUND, "证据不存在(可能已过期清理)"))
}

/// 读证据失败:被 worker 恰好清理掉 → 404,其余(损坏)→ 422。
fn read_error(e: anyhow::Error) -> axum::response::Response {
    match e.downcast_ref::<std::io::Error>() {
        Some(io) if io.kind() == std::io::ErrorKind::NotFound => {
            api_error(StatusCode::NOT_FOUND, "证据不存在(可能已过期清理)")
        }
        _ => api_error(StatusCode::UNPROCESSABLE_ENTITY, &format!("证据文件无法解析: {e}")),
    }
}

async fn detail(State(st): State<AdminState>, Path(name): Path<String>) -> axum::response::Response {
    let (path, kept) = match locate(&st, &name) {
        Ok(v) => v,
        Err((code, msg)) => return api_error(code, msg),
    };
    let read = tokio::task::spawn_blocking(move || summary::read_record(&path)).await;
    let (rec, len) = match read {
        Ok(Ok(v)) => v,
        Ok(Err(e)) => return read_error(e),
        Err(e) => return internal_error(e),
    };
    let (reviews, keys) = match (st.store.list_refusal_reviews(), key_map(&st)) {
        (Ok(r), Ok(k)) => (r, k),
        (Err(e), _) | (_, Err(e)) => return internal_error(e),
    };
    let entry = Entry { summary: Arc::new(summary::summarize(&name, &rec, len)), kept };
    Json(json!({
        "item": item(&entry, &reviews, &keys),
        "body": rec.get("body").cloned().unwrap_or(Value::Null),
    }))
    .into_response()
}

#[derive(Debug, Deserialize)]
pub struct ReviewBody {
    #[serde(default)]
    verdict: String,
    #[serde(default)]
    note: String,
}

async fn review(
    State(st): State<AdminState>,
    Path(name): Path<String>,
    Json(body): Json<ReviewBody>,
) -> axum::response::Response {
    if let Err((code, msg)) = locate(&st, &name) {
        return api_error(code, msg);
    }
    let verdict = body.verdict.trim();
    if !verdict.is_empty() && !VERDICTS.contains(&verdict) {
        return api_error(StatusCode::BAD_REQUEST, "结论取值不合法");
    }
    let note = body.note.trim();
    if note.chars().count() > NOTE_MAX_CHARS {
        return api_error(StatusCode::BAD_REQUEST, "备注过长(最多 2000 字)");
    }
    match st.store.put_refusal_review(&name, verdict, note) {
        Ok(()) => Json(json!({"name": name, "verdict": verdict, "note": note})).into_response(),
        Err(e) => internal_error(e),
    }
}

/// 串行化 `kept/` 的数量上限检查与文件挪动,防止并发 keep 请求越过 `KEPT_MAX`。
static KEEP_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// 在顶层与 `kept/` 之间挪文件。`to_kept` 已在目标处则视为成功(幂等)。
fn move_file(idx: &EvidenceIndex, name: &str, to_kept: bool) -> Result<(), (StatusCode, String)> {
    let _guard = KEEP_LOCK.lock().unwrap_or_else(|p| p.into_inner());
    let kept_dir = idx.kept_dir();
    let (src, dst) = if to_kept {
        (idx.root().join(name), kept_dir.join(name))
    } else {
        (kept_dir.join(name), idx.root().join(name))
    };
    if dst.is_file() {
        return Ok(());
    }
    if !src.is_file() {
        return Err((StatusCode::NOT_FOUND, "证据不存在(可能已过期清理)".into()));
    }
    if to_kept {
        let count = std::fs::read_dir(&kept_dir).map(|rd| rd.filter_map(Result::ok).count()).unwrap_or(0);
        if count >= KEPT_MAX {
            return Err((StatusCode::CONFLICT, format!("长期保留已满 {KEPT_MAX} 份,请先取消一些")));
        }
        create_private_dir(&kept_dir).map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    }
    std::fs::rename(&src, &dst).map_err(|e| match e.kind() {
        // worker 恰好在这一刻清理掉了它
        std::io::ErrorKind::NotFound => (StatusCode::NOT_FOUND, "证据不存在(可能已过期清理)".into()),
        _ => (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    })?;
    if !to_kept {
        // 挪回顶层的文件按修改时间参与 48 小时清理;保留了很久的文件不刷新就会在下一轮被删。
        let touched = std::fs::File::options()
            .append(true)
            .open(&dst)
            .and_then(|f| f.set_modified(std::time::SystemTime::now()));
        if let Err(e) = touched {
            tracing::warn!(file = %name, error = %e, "取消保留后刷新修改时间失败");
        }
    }
    Ok(())
}

#[cfg(unix)]
fn create_private_dir(dir: &std::path::Path) -> std::io::Result<()> {
    use std::os::unix::fs::DirBuilderExt;
    if dir.is_dir() {
        return Ok(());
    }
    std::fs::DirBuilder::new().recursive(true).mode(0o700).create(dir)
}

#[cfg(not(unix))]
fn create_private_dir(dir: &std::path::Path) -> std::io::Result<()> {
    std::fs::create_dir_all(dir)
}

async fn set_kept(st: AdminState, name: String, to_kept: bool) -> axum::response::Response {
    if !valid_name(&name) {
        return api_error(StatusCode::BAD_REQUEST, "文件名不合法");
    }
    let Some(idx) = st.evidence.clone() else {
        return api_error(StatusCode::NOT_FOUND, "未启用证据目录");
    };
    let n = name.clone();
    match tokio::task::spawn_blocking(move || move_file(&idx, &n, to_kept)).await {
        Ok(Ok(())) => Json(json!({"name": name, "kept": to_kept})).into_response(),
        Ok(Err((StatusCode::INTERNAL_SERVER_ERROR, msg))) => internal_error(msg),
        Ok(Err((code, msg))) => api_error(code, &msg),
        Err(e) => internal_error(e),
    }
}

async fn keep(State(st): State<AdminState>, Path(name): Path<String>) -> axum::response::Response {
    set_kept(st, name, true).await
}

async fn unkeep(State(st): State<AdminState>, Path(name): Path<String>) -> axum::response::Response {
    set_kept(st, name, false).await
}

async fn disable_key(State(st): State<AdminState>, Path(name): Path<String>) -> axum::response::Response {
    let (path, _) = match locate(&st, &name) {
        Ok(v) => v,
        Err((code, msg)) => return api_error(code, msg),
    };
    let rec = match tokio::task::spawn_blocking(move || summary::read_record(&path)).await {
        Ok(Ok((rec, _))) => rec,
        Ok(Err(e)) => return read_error(e),
        Err(e) => return internal_error(e),
    };
    let hash = rec.get("client_key_sha256").and_then(Value::as_str).unwrap_or("");
    let keys = match st.store.list_api_keys() {
        Ok(k) => k,
        Err(e) => return internal_error(e),
    };
    let hits: Vec<_> = keys
        .into_iter()
        .filter(|k| !hash.is_empty() && hex_prefix(&Sha256::digest(k.key.as_bytes()), 6) == hash)
        .collect();
    let [k] = hits.as_slice() else {
        return api_error(StatusCode::NOT_FOUND, "找不到对应的客户 key(可能已删除)");
    };
    let patch = gw_core::store::ApiKeyPatch { disabled: Some(true), ..Default::default() };
    match st.store.update_api_key(&k.key, &patch) {
        Ok(true) => {
            tracing::warn!(label = k.label.as_deref().unwrap_or(""), evidence = %name, "拦截审核:禁用客户 key");
            Json(json!({"disabled": true, "label": k.label, "group": k.group_name})).into_response()
        }
        Ok(false) => api_error(StatusCode::NOT_FOUND, "找不到对应的客户 key(可能已删除)"),
        Err(e) => internal_error(e),
    }
}

async fn export(State(st): State<AdminState>, Query(q): Query<RefusalsQuery>) -> axum::response::Response {
    let entries = scan(&st).await;
    let reviews = match st.store.list_refusal_reviews() {
        Ok(r) => r,
        Err(e) => return internal_error(e),
    };
    let chosen: Vec<&Entry> = entries
        .iter()
        .filter(|e| q.in_time(&e.summary) && q.matches(e, reviews.get(&e.summary.name)))
        .collect();
    let bytes: usize = chosen.iter().map(|e| e.summary.body_bytes).sum();
    if bytes > EXPORT_MAX_BYTES {
        return api_error(
            StatusCode::BAD_REQUEST,
            &format!("导出内容约 {} MB,超过 {} MB 上限,请缩小筛选范围", bytes >> 20, EXPORT_MAX_BYTES >> 20),
        );
    }
    let picked: Vec<(String, bool)> = chosen.iter().map(|e| (e.summary.name.clone(), e.kept)).collect();
    if picked.is_empty() {
        return api_error(StatusCode::NOT_FOUND, "没有符合条件的证据");
    }
    if picked.len() > EXPORT_MAX {
        return api_error(
            StatusCode::BAD_REQUEST,
            &format!("一次最多导出 {EXPORT_MAX} 份,当前 {} 份,请缩小筛选范围", picked.len()),
        );
    }
    let Some(idx) = st.evidence.clone() else {
        return api_error(StatusCode::NOT_FOUND, "未启用证据目录");
    };
    let built = tokio::task::spawn_blocking(move || {
        let mut out = String::new();
        let mut skipped = 0usize;
        for (name, kept) in picked {
            let dir = if kept { idx.kept_dir() } else { idx.root().to_path_buf() };
            let Ok((mut rec, _)) = summary::read_record(&dir.join(&name)) else {
                skipped += 1;
                continue;
            };
            if let Some(obj) = rec.as_object_mut() {
                let r = reviews.get(&name);
                obj.insert("file".into(), json!(name));
                obj.insert("kept".into(), json!(kept));
                obj.insert("verdict".into(), json!(r.map_or("", |r| r.verdict.as_str())));
                obj.insert("note".into(), json!(r.map_or("", |r| r.note.as_str())));
            }
            out.push_str(&rec.to_string());
            out.push('\n');
        }
        (gw_store::gzip_text(&out), skipped)
    })
    .await;
    match built {
        Ok((gz, skipped)) => {
            let ts = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_secs())
                .unwrap_or(0);
            (
                [
                    (header::CONTENT_TYPE, "application/gzip".to_string()),
                    (header::CONTENT_DISPOSITION, format!("attachment; filename=\"refusals-{ts}.jsonl.gz\"")),
                    // 读不出来(导出途中被清理或损坏)而跳过的份数
                    (header::HeaderName::from_static("x-skipped"), skipped.to_string()),
                ],
                gz,
            )
                .into_response()
        }
        Err(e) => internal_error(e),
    }
}

#[cfg(test)]
mod tests;
