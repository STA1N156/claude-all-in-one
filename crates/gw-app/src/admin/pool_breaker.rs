//! 号池熔断的管理接口:读状态、手动恢复。
//!
//! 熔断由 Kiro worker 判定,写进 `settings` 表的 `pool_breaker_state`;恢复由这里写
//! `pool_breaker_reset`(两个键分开,见 `worker::pool_breaker` 模块文档)。worker 下一轮同步
//! (≤30s)看到恢复时间后解除熔断并清空计数窗口。
//!
//! 状态同时看库和各 worker 的 `/health`:熔断先在 worker 内存生效、最多 30 秒后才落库,
//! 落库一直失败时库里也不会有 —— 只看库的话,后台既看不到横幅、也点不了恢复,而 worker
//! 正在挡掉所有请求(审查 11-09)。

use axum::extract::{Query, State};
use axum::http::StatusCode;
use axum::response::IntoResponse;
use axum::routing::{get, post};
use axum::{Json, Router};
use serde::Deserialize;

use super::{internal_error, AdminState};
use crate::worker::pool_breaker::{
    load_stored_for, now_ms, reset_if_version, write_reset_for, Event, Scope, StoredState,
};

#[derive(Debug, Default, Deserialize)]
struct ScopeQuery {
    #[serde(default)]
    scope: Option<String>,
}

fn parse_scope(raw: Option<&str>) -> Result<Scope, String> {
    match raw.map(str::trim).filter(|s| !s.is_empty()) {
        None | Some("default") | Some("kiro") => Ok(Scope::Default),
        Some("google-plan") | Some("google_plan") => Ok(Scope::GooglePlan),
        Some(other) => Err(format!("未知熔断作用域: {other}（可选 default / google-plan）")),
    }
}

fn bad_request(msg: &str) -> axum::response::Response {
    (
        StatusCode::BAD_REQUEST,
        Json(serde_json::json!({"type": "error", "error": {"message": msg}})),
    )
        .into_response()
}

pub fn router() -> Router<AdminState> {
    Router::new()
        .route("/pool-breaker", get(status))
        .route("/pool-breaker/reset", post(reset))
        .route("/pool-breaker/google-plan", get(google_plan_status))
        .route("/pool-breaker/google-plan/reset", post(google_plan_reset))
        .route("/guard/codex", get(codex_guard_status))
        .route("/guard/codex/reset", post(codex_guard_reset))
        .route("/guard/kilo", get(kilo_guard_status))
        .route("/guard/kilo/reset", post(kilo_guard_reset))
}

/// 一个 worker 内存里的熔断(`/health` 的 `pool_breaker.tripped`)。
#[derive(Debug, Clone, PartialEq)]
struct LiveTrip {
    at: i64,
    events: Vec<Event>,
}

fn live_trip_of(health: &serde_json::Value) -> Option<LiveTrip> {
    let tripped = health.get("pool_breaker")?.get("tripped")?;
    let at = tripped.get("at")?.as_i64()?;
    let events = serde_json::from_value(tripped.get("events")?.clone()).unwrap_or_default();
    Some(LiveTrip { at, events })
}

struct LiveStatus {
    trips: Vec<LiveTrip>,
    guard: Option<serde_json::Value>,
}

async fn live_status(st: &AdminState, scope: Scope) -> LiveStatus {
    let queries = st.workers.iter().map(|w| {
        let http = st.http.clone();
        let base = format!("http://{}", w.listen);
        async move {
            let mut data = match http.get(format!("{base}/settings-sync")).send().await {
                Ok(resp) if resp.status().is_success() => match resp.json::<serde_json::Value>().await {
                    Ok(v) => v,
                    Err(_) => return (None, None),
                },
                // 旧版 Kiro Worker 可能尚未挂载 /settings-sync：仅 Default 作用域回落 /health（AGY 不走会刷额度的 /health）。
                Ok(resp) if scope == Scope::Default && resp.status() == StatusCode::NOT_FOUND => {
                    let Ok(hr) = http.get(format!("{base}/health")).send().await else {
                        return (None, None);
                    };
                    if !hr.status().is_success() {
                        return (None, None);
                    }
                    match hr.json::<serde_json::Value>().await {
                        Ok(v) => v,
                        Err(_) => return (None, None),
                    }
                }
                _ => return (None, None),
            };
            let provider = data["provider"].as_str();
            let mut worker_guard: Option<serde_json::Value> = None;
            // 收集 google-plan 协议守卫快照（独立 google-plan worker 或内置 3P 的 AGY worker 均可暴露）。
            if scope == Scope::GooglePlan && matches!(provider, Some("agy" | "google-plan")) {
                if let Some(g) = data.get("google_plan_guard").filter(|v| v.is_object()) {
                    let g_tripped = g.get("tripped").and_then(|v| v.as_bool()) == Some(true);
                    let g_drift = g.get("release_drift").and_then(|v| v.as_bool()) == Some(true);
                    if g_tripped || g_drift {
                        worker_guard = Some(g.clone());
                    }
                }
            }
            // AGY worker 内置 3P 通道时在 /settings-sync 独立暴露 google_plan_pool_breaker。
            if scope == Scope::GooglePlan && provider == Some("agy") {
                let trip = data
                    .get("google_plan_pool_breaker")
                    .filter(|v| !v.is_null())
                    .and_then(|gp| live_trip_of(&serde_json::json!({"pool_breaker": gp})));
                return (trip, worker_guard);
            }
            if provider == Some("kilo") {
                // Kilo worker 使用独立三层 ProtocolGuard（见 /guard/kilo），不参与共享 pool_breaker。
                return (None, worker_guard);
            }
            let worker_scope = match provider {
                Some("google-plan") => Some(Scope::GooglePlan),
                Some("agy") => None,
                _ => Some(Scope::Default),
            };
            if worker_scope != Some(scope) {
                return (None, worker_guard);
            }
            // 旧 Claude/Kiro Worker 仍从 /health 读取内存熔断；AGY 不走这个会刷新配额的端点。
            if scope == Scope::Default && data.get("pool_breaker").is_none() {
                let Ok(resp) = http.get(format!("{base}/health")).send().await else {
                    return (None, worker_guard);
                };
                let Ok(legacy) = resp.json::<serde_json::Value>().await else {
                    return (None, worker_guard);
                };
                data = legacy;
            }
            (live_trip_of(&data), worker_guard)
        }
    });
    let results = futures::future::join_all(queries).await;
    let mut trips = Vec::new();
    let mut guard: Option<serde_json::Value> = None;
    // 优先级：tripped=true > release_drift=true > None。
    for (trip, worker_guard) in results {
        if let Some(t) = trip {
            trips.push(t);
        }
        if let Some(g) = worker_guard {
            let g_tripped = g.get("tripped").and_then(|v| v.as_bool()) == Some(true);
            let g_drift = g.get("release_drift").and_then(|v| v.as_bool()) == Some(true);
            let cur_tripped = guard
                .as_ref()
                .and_then(|v| v.get("tripped"))
                .and_then(|v| v.as_bool())
                == Some(true);
            if g_tripped && !cur_tripped {
                guard = Some(g);
            } else if g_drift && guard.is_none() {
                guard = Some(g);
            }
        }
    }
    LiveStatus { trips, guard }
}

/// 库里的视图 + worker 内存里的熔断合成一份。worker 内存里的熔断只有在晚于上次恢复时才算数
/// (恢复刚写进库、worker 还没同步到的那 30 秒里,不能把它又显示成熔断)。
fn view(doc: &StoredState, live: &[LiveTrip]) -> serde_json::Value {
    let reset_at = doc.reset_at.unwrap_or(i64::MIN);
    let live_active = live.iter().filter(|t| t.at > reset_at).min_by_key(|t| t.at);
    let (tripped, tripped_at, events) = if doc.is_tripped() {
        (true, doc.tripped_at, doc.events.clone())
    } else if let Some(t) = live_active {
        (true, Some(t.at), t.events.clone())
    } else {
        (false, doc.tripped_at, doc.events.clone())
    };
    serde_json::json!({
        "tripped": tripped,
        "tripped_at": tripped_at,
        "events": events,
        "reset_at": doc.reset_at,
        // 熔断还只在 worker 内存里、没进库(刚触发 ≤30 秒,或写库一直失败)。
        "persisted": !tripped || doc.is_tripped(),
    })
}

async fn status(
    State(st): State<AdminState>,
    Query(q): Query<ScopeQuery>,
) -> axum::response::Response {
    let scope = match parse_scope(q.scope.as_deref()) {
        Ok(s) => s,
        Err(msg) => return bad_request(&msg),
    };
    status_for(&st, scope).await
}

async fn google_plan_status(State(st): State<AdminState>) -> axum::response::Response {
    status_for(&st, Scope::GooglePlan).await
}

async fn status_for(st: &AdminState, scope: Scope) -> axum::response::Response {
    let doc = match load_stored_for(&st.store, scope) {
        Ok(doc) => doc,
        Err(e) => return internal_error(e),
    };
    let live = live_status(st, scope).await;
    let mut body = view(&doc, &live.trips);
    if scope == Scope::GooglePlan {
        if let Some(obj) = body.as_object_mut() {
            obj.insert("guard".into(), live.guard.unwrap_or(serde_json::Value::Null));
        }
    }
    Json(body).into_response()
}

/// 恢复不要求库里先有熔断:worker 内存里的熔断同样靠这个时间解除。没熔断时点一下也无害
/// (只会清掉下一次熔断之前的旧记录的「熔断中」标记,而那本来就不是熔断中)。
async fn reset(
    State(st): State<AdminState>,
    Query(q): Query<ScopeQuery>,
) -> axum::response::Response {
    let scope = match parse_scope(q.scope.as_deref()) {
        Ok(s) => s,
        Err(msg) => return bad_request(&msg),
    };
    match scope {
        Scope::Default => reset_for(&st, Scope::Default),
        Scope::GooglePlan => google_plan_reset_impl(&st).await,
    }
}

enum WorkerResetPlan {
    Skipped {
        provider: Option<String>,
        detail: String,
    },
    Ready {
        provider: String,
        listen: String,
        pre_guard_seq: Option<u64>,
        pre_live_trip_at: Option<i64>,
    },
    PrecheckFailed {
        provider: Option<String>,
        status: &'static str,
        error: String,
    },
}

struct ProbedWorker {
    instance: u32,
    group: String,
    plan: WorkerResetPlan,
}

enum FanoutError {
    Conflict(String),
    Transport(String),
}

async fn google_plan_reset(State(st): State<AdminState>) -> axum::response::Response {
    google_plan_reset_impl(&st).await
}

/// `GET /guard/codex` —— 聚合所有 `codex` worker 的运行时协议守卫快照（lane / model / account 三层隔离态）。
async fn codex_guard_status(State(st): State<AdminState>) -> axum::response::Response {
    let queries = st.workers.iter().map(|w| {
        let http = st.http.clone();
        let listen = w.listen.clone();
        let instance = w.instance;
        let group = w.account_group.clone();
        async move {
            let url = format!("http://{listen}/settings-sync");
            let data = match http.get(url).send().await {
                Ok(resp) if resp.status().is_success() => match resp.json::<serde_json::Value>().await {
                    Ok(v) => v,
                    Err(_) => return (None, Some(listen)),
                },
                _ => return (None, Some(listen)),
            };
            if data["provider"].as_str() != Some("codex") {
                return (None, None);
            }
            let guard = data
                .get("codex_guard")
                .cloned()
                .unwrap_or(serde_json::Value::Null);
            let control_enabled = data
                .get("control_routes_enabled")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            (
                Some(serde_json::json!({
                    "instance": instance,
                    "group": group,
                    "listen": listen,
                    "control_routes_enabled": control_enabled,
                    "guard": guard,
                })),
                None,
            )
        }
    });
    let results = futures::future::join_all(queries).await;
    let mut workers = Vec::new();
    let mut unreachable = Vec::new();
    let mut any_tripped = false;
    for (entry, err) in results {
        if let Some(e) = entry {
            if e.pointer("/guard/tripped").and_then(|v| v.as_bool()) == Some(true) {
                any_tripped = true;
            }
            workers.push(e);
        }
        if let Some(u) = err {
            unreachable.push(u);
        }
    }
    Json(serde_json::json!({
        "scope": "codex",
        "tripped": any_tripped,
        "workers": workers,
        "unreachable": unreachable,
    }))
    .into_response()
}

/// `POST /guard/codex/reset` —— 两阶段预探活 + CAS `expected_seq` 扇出解除所有 `codex` worker 的协议守卫。
async fn codex_guard_reset(State(st): State<AdminState>) -> axum::response::Response {
    let probes = st.workers.iter().map(|w| {
        let http = st.http.clone();
        let listen = w.listen.clone();
        let instance = w.instance;
        let group = w.account_group.clone();
        async move {
            let resp = http.get(format!("http://{listen}/settings-sync")).send().await;
            match resp {
                Ok(r) if r.status().is_success() => match r.json::<serde_json::Value>().await {
                    Ok(v) => Ok((listen, instance, group, v)),
                    Err(e) => Err(format!("{listen}: /settings-sync JSON 无效: {e}")),
                },
                Ok(r) => Err(format!("{listen}: /settings-sync HTTP {}", r.status().as_u16())),
                Err(e) => Err(format!("{listen}: 不可达: {e}")),
            }
        }
    });
    let mut targets: Vec<(String, u32, String, Option<u64>)> = Vec::new();
    let mut probe_errors: Vec<String> = Vec::new();
    for res in futures::future::join_all(probes).await {
        match res {
            Ok((listen, instance, group, data)) => {
                if data["provider"].as_str() != Some("codex") {
                    continue;
                }
                if data.get("control_routes_enabled").and_then(|v| v.as_bool()) != Some(true) {
                    probe_errors.push(format!("{listen}: 控制面路由未启用，无法重置 codex 守卫"));
                    continue;
                }
                let seq = data.pointer("/codex_guard/seq").and_then(|v| v.as_u64());
                targets.push((listen, instance, group, seq));
            }
            Err(e) => probe_errors.push(e),
        }
    }
    if !probe_errors.is_empty() {
        return (
            StatusCode::BAD_GATEWAY,
            Json(serde_json::json!({
                "reset": false,
                "errors": probe_errors,
            })),
        )
            .into_response();
    }
    let resets = targets.into_iter().map(|(listen, instance, group, seq)| {
        let http = st.http.clone();
        async move {
            let body = serde_json::json!({"expected_seq": seq});
            match http
                .post(format!("http://{listen}/guard/codex/reset"))
                .json(&body)
                .send()
                .await
            {
                Ok(r) if r.status().is_success() => Ok(serde_json::json!({
                    "instance": instance,
                    "group": group,
                    "listen": listen,
                    "expected_seq": seq,
                    "reset": true,
                })),
                Ok(r) if r.status() == StatusCode::CONFLICT => Err((
                    StatusCode::CONFLICT,
                    format!("{listen}: 守卫世代已推进（CAS expected_seq={seq:?} 冲突）"),
                )),
                Ok(r) => Err((
                    StatusCode::BAD_GATEWAY,
                    format!("{listen}: /guard/codex/reset 返回 HTTP {}", r.status().as_u16()),
                )),
                Err(e) => Err((
                    StatusCode::BAD_GATEWAY,
                    format!("{listen}: /guard/codex/reset 请求失败: {e}"),
                )),
            }
        }
    });
    let mut succeeded = Vec::new();
    let mut conflict = false;
    let mut errors = Vec::new();
    for res in futures::future::join_all(resets).await {
        match res {
            Ok(v) => succeeded.push(v),
            Err((code, msg)) => {
                if code == StatusCode::CONFLICT {
                    conflict = true;
                }
                errors.push(msg);
            }
        }
    }
    if !errors.is_empty() {
        let status = if conflict {
            StatusCode::CONFLICT
        } else {
            StatusCode::BAD_GATEWAY
        };
        return (
            status,
            Json(serde_json::json!({
                "reset": false,
                "conflict": conflict,
                "succeeded": succeeded,
                "errors": errors,
            })),
        )
            .into_response();
    }
    Json(serde_json::json!({
        "reset": true,
        "workers": succeeded,
    }))
    .into_response()
}

/// 从 DB 构建 `group -> providers` 索引：用于判断**离线/不可达**的 worker 是否确定不属于 `kilo` 分组。
/// 对在线 worker 始终通过 `/settings-sync` 的实时 `provider` 字段判定（兼容 `GW_WORKER_PROVIDER=kilo` 复用旧分组的场景）；
/// 仅当某 worker 离线/不可达且 DB 中该分组已有账号且全部非 `kilo` 时才跳过，避免无关离线 worker 阻塞 `POST /guard/kilo/reset`。
fn db_group_providers(
    st: &AdminState,
) -> std::collections::HashMap<String, std::collections::HashSet<String>> {
    let mut group_providers: std::collections::HashMap<String, std::collections::HashSet<String>> =
        std::collections::HashMap::new();
    if let Ok(rows) = st.store.list_accounts() {
        for r in rows {
            if !r.group_name.is_empty() && !r.provider.is_empty() {
                group_providers
                    .entry(r.group_name)
                    .or_default()
                    .insert(r.provider);
            }
        }
    }
    group_providers
}

fn is_known_non_kilo_group(
    group_providers: &std::collections::HashMap<String, std::collections::HashSet<String>>,
    group: &str,
) -> bool {
    match group_providers.get(group) {
        Some(providers) if !providers.is_empty() => !providers.contains("kilo"),
        _ => false,
    }
}

/// `GET /guard/kilo` —— 聚合所有 `kilo` worker 的运行时协议守卫快照（lane / model / account 三层隔离态）。
async fn kilo_guard_status(State(st): State<AdminState>) -> axum::response::Response {
    let group_providers = db_group_providers(&st);
    let queries = st.workers.iter().map(|w| {
        let http = st.http.clone();
        let listen = w.listen.clone();
        let instance = w.instance;
        let group = w.account_group.clone();
        let skip_if_offline = is_known_non_kilo_group(&group_providers, &group);
        async move {
            let url = format!("http://{listen}/settings-sync");
            let data = match http.get(url).send().await {
                Ok(resp) if resp.status().is_success() => match resp.json::<serde_json::Value>().await {
                    Ok(v) => v,
                    Err(_) => return (None, (!skip_if_offline).then_some(listen)),
                },
                _ => return (None, (!skip_if_offline).then_some(listen)),
            };
            if data["provider"].as_str() != Some("kilo") {
                return (None, None);
            }
            let guard = data
                .get("kilo_guard")
                .cloned()
                .unwrap_or(serde_json::Value::Null);
            let control_enabled = data
                .get("control_routes_enabled")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            (
                Some(serde_json::json!({
                    "instance": instance,
                    "group": group,
                    "listen": listen,
                    "control_routes_enabled": control_enabled,
                    "guard": guard,
                })),
                None,
            )
        }
    });
    let results = futures::future::join_all(queries).await;
    let mut workers = Vec::new();
    let mut unreachable = Vec::new();
    let mut any_tripped = false;
    for (entry, err) in results {
        if let Some(e) = entry {
            if e.pointer("/guard/tripped").and_then(|v| v.as_bool()) == Some(true) {
                any_tripped = true;
            }
            workers.push(e);
        }
        if let Some(u) = err {
            unreachable.push(u);
        }
    }
    Json(serde_json::json!({
        "scope": "kilo",
        "tripped": any_tripped,
        "workers": workers,
        "unreachable": unreachable,
    }))
    .into_response()
}

/// `POST /guard/kilo/reset` —— 两阶段预探活 + CAS `expected_seq` 扇出解除所有 `kilo` worker 的协议守卫。
async fn kilo_guard_reset(State(st): State<AdminState>) -> axum::response::Response {
    let group_providers = db_group_providers(&st);
    let probes = st.workers.iter().map(|w| {
        let http = st.http.clone();
        let listen = w.listen.clone();
        let instance = w.instance;
        let group = w.account_group.clone();
        let skip_if_offline = is_known_non_kilo_group(&group_providers, &group);
        async move {
            let resp = http.get(format!("http://{listen}/settings-sync")).send().await;
            match resp {
                Ok(r) if r.status().is_success() => match r.json::<serde_json::Value>().await {
                    Ok(v) => Ok(Some((listen, instance, group, v))),
                    Err(e) if skip_if_offline => {
                        tracing::debug!(listen = %listen, group = %group, "跳过无关离线非 Kilo worker: {e}");
                        Ok(None)
                    }
                    Err(e) => Err(format!("{listen}: /settings-sync JSON 无效: {e}")),
                },
                Ok(r) if skip_if_offline => {
                    tracing::debug!(listen = %listen, group = %group, status = r.status().as_u16(), "跳过无关异常非 Kilo worker");
                    Ok(None)
                }
                Ok(r) => Err(format!("{listen}: /settings-sync HTTP {}", r.status().as_u16())),
                Err(e) if skip_if_offline => {
                    tracing::debug!(listen = %listen, group = %group, "跳过无关离线非 Kilo worker: {e}");
                    Ok(None)
                }
                Err(e) => Err(format!("{listen}: 不可达: {e}")),
            }
        }
    });
    let mut targets: Vec<(String, u32, String, Option<u64>)> = Vec::new();
    let mut probe_errors: Vec<String> = Vec::new();
    for res in futures::future::join_all(probes).await {
        match res {
            Ok(None) => continue,
            Ok(Some((listen, instance, group, data))) => {
                if data["provider"].as_str() != Some("kilo") {
                    continue;
                }
                if data.get("control_routes_enabled").and_then(|v| v.as_bool()) != Some(true) {
                    probe_errors.push(format!("{listen}: 控制面路由未启用，无法重置 kilo 守卫"));
                    continue;
                }
                let seq = data.pointer("/kilo_guard/seq").and_then(|v| v.as_u64());
                targets.push((listen, instance, group, seq));
            }
            Err(e) => probe_errors.push(e),
        }
    }
    if !probe_errors.is_empty() {
        return (
            StatusCode::BAD_GATEWAY,
            Json(serde_json::json!({
                "reset": false,
                "errors": probe_errors,
            })),
        )
            .into_response();
    }
    let resets = targets.into_iter().map(|(listen, instance, group, seq)| {
        let http = st.http.clone();
        async move {
            let body = serde_json::json!({"expected_seq": seq});
            match http
                .post(format!("http://{listen}/guard/kilo/reset"))
                .json(&body)
                .send()
                .await
            {
                Ok(r) if r.status().is_success() => Ok(serde_json::json!({
                    "instance": instance,
                    "group": group,
                    "listen": listen,
                    "expected_seq": seq,
                    "reset": true,
                })),
                Ok(r) if r.status() == StatusCode::CONFLICT => Err((
                    StatusCode::CONFLICT,
                    format!("{listen}: 守卫世代已推进（CAS expected_seq={seq:?} 冲突）"),
                )),
                Ok(r) => Err((
                    StatusCode::BAD_GATEWAY,
                    format!("{listen}: /guard/kilo/reset 返回 HTTP {}", r.status().as_u16()),
                )),
                Err(e) => Err((
                    StatusCode::BAD_GATEWAY,
                    format!("{listen}: /guard/kilo/reset 请求失败: {e}"),
                )),
            }
        }
    });
    let mut succeeded = Vec::new();
    let mut conflict = false;
    let mut errors = Vec::new();
    for res in futures::future::join_all(resets).await {
        match res {
            Ok(v) => succeeded.push(v),
            Err((code, msg)) => {
                if code == StatusCode::CONFLICT {
                    conflict = true;
                }
                errors.push(msg);
            }
        }
    }
    if !errors.is_empty() {
        let status = if conflict {
            StatusCode::CONFLICT
        } else {
            StatusCode::BAD_GATEWAY
        };
        return (
            status,
            Json(serde_json::json!({
                "reset": false,
                "conflict": conflict,
                "succeeded": succeeded,
                "errors": errors,
            })),
        )
            .into_response();
    }
    Json(serde_json::json!({
        "reset": true,
        "workers": succeeded,
    }))
    .into_response()
}

async fn google_plan_reset_impl(st: &AdminState) -> axum::response::Response {
    // H6: 严禁吞掉 list_accounts() 读库错误；基于账号库与 worker 实况权威判定目标 worker，
    // 绝不依赖分组名关键字（AGY|GOOGLE|GPLAN|ULTRA）做启发式猜测。
    let accounts = match st.store.list_accounts() {
        Ok(rows) => rows,
        Err(e) => return internal_error(e),
    };
    // P2-H8: 扇出前先快照 DB 熔断版本，后续仅对该版本执行原子 CAS reset，
    // 杜绝 Phase 1/2 期间新发生的熔断被无条件 reset 静默擦除。
    let pre_version = match st.store.pool_breaker_version(Scope::GooglePlan) {
        Ok(v) => v,
        Err(e) => return internal_error(e),
    };
    let mut group_providers: std::collections::HashMap<String, String> =
        std::collections::HashMap::new();
    for a in accounts {
        if matches!(a.provider.as_str(), "agy" | "google-plan") {
            group_providers.insert(a.group_name, a.provider);
        } else {
            group_providers
                .entry(a.group_name)
                .or_insert(a.provider);
        }
    }

    // 阶段 1（全员预探活）：在向任何 worker 发送 `/guard/google-plan/reset` 之前，先并发探查
    // 全部 worker 的可达性与渠道/控制面状态。只要任一目标 worker（或无法排除 3P 的离线 worker）
    // 不可达或控制面不可用，立即中止并返回 502，杜绝部分 worker 内存守卫提前解锁。
    let preprobes = st.workers.iter().map(|w| {
        let http = st.http.clone();
        let base = format!("http://{}", w.listen);
        let listen = w.listen.clone();
        let instance = w.instance;
        let group = w.account_group.clone();
        let db_provider = group_providers.get(&w.account_group).cloned();
        async move {
            let mut probe_err: Option<String> = None;
            let mut sync_json: Option<serde_json::Value> = None;
            match http.get(format!("{base}/settings-sync")).send().await {
                Ok(resp) if resp.status().is_success() => {
                    match resp.json::<serde_json::Value>().await {
                        Ok(v) => sync_json = Some(v),
                        Err(e) => probe_err = Some(format!("/settings-sync 响应 JSON 解析失败: {e}")),
                    }
                }
                Ok(resp) if resp.status() == StatusCode::NOT_FOUND => {
                    // 旧版非 AGY worker 可能尚未挂载 /settings-sync，尝试回落 /health 确认渠道。
                    match http.get(format!("{base}/health")).send().await {
                        Ok(hr) if hr.status().is_success() => {
                            match hr.json::<serde_json::Value>().await {
                                Ok(v) => sync_json = Some(v),
                                Err(e) => {
                                    probe_err = Some(format!("/health 响应 JSON 解析失败: {e}"));
                                }
                            }
                        }
                        Ok(hr) => {
                            probe_err = Some(format!("/settings-sync 404 且 /health HTTP {}", hr.status().as_u16()));
                        }
                        Err(e) => probe_err = Some(format!("/health 不可达: {e}")),
                    }
                }
                Ok(resp) => {
                    probe_err = Some(format!("/settings-sync 返回 HTTP {}", resp.status().as_u16()));
                }
                Err(e) => {
                    probe_err = Some(format!("不可达: {e}"));
                }
            }

            let sync_provider = sync_json
                .as_ref()
                .and_then(|v| v.get("provider").and_then(|p| p.as_str()).map(str::to_string));

            let pre_guard_seq = sync_json
                .as_ref()
                .and_then(|v| v.pointer("/google_plan_guard/seq"))
                .and_then(|v| v.as_u64());
            let plan = match sync_provider {
                Some(p) if p == "google-plan" => {
                    let gp_control = sync_json
                        .as_ref()
                        .and_then(|v| v.get("google_plan_control"))
                        .and_then(|v| v.as_bool());
                    let pre_live_trip_at = sync_json
                        .as_ref()
                        .and_then(live_trip_of)
                        .map(|t| t.at);
                    if gp_control == Some(false) {
                        WorkerResetPlan::PrecheckFailed {
                            provider: Some(p),
                            status: "control_disabled",
                            error: format!(
                                "worker #{instance} ({group}) 未挂载 3P 控制面路由 (google_plan_control=false)"
                            ),
                        }
                    } else {
                        WorkerResetPlan::Ready {
                            provider: p,
                            listen,
                            pre_guard_seq,
                            pre_live_trip_at,
                        }
                    }
                }
                Some(p) if p == "agy" => {
                    let gp_control = sync_json
                        .as_ref()
                        .and_then(|v| v.get("google_plan_control"))
                        .and_then(|v| v.as_bool());
                    let gp_tripped = sync_json
                        .as_ref()
                        .and_then(|v| v.pointer("/google_plan_guard/tripped"))
                        .and_then(|v| v.as_bool())
                        == Some(true);
                    let pre_live_trip_at = sync_json
                        .as_ref()
                        .and_then(|v| v.get("google_plan_pool_breaker"))
                        .filter(|v| !v.is_null())
                        .and_then(|gp| live_trip_of(&serde_json::json!({"pool_breaker": gp})))
                        .map(|t| t.at);
                    if gp_control == Some(false) && !gp_tripped {
                        WorkerResetPlan::Skipped {
                            provider: Some(p),
                            detail: "google_plan_control=false 且协议守卫未锁存".to_string(),
                        }
                    } else if gp_control == Some(false) && gp_tripped {
                        WorkerResetPlan::PrecheckFailed {
                            provider: Some(p),
                            status: "control_disabled",
                            error: format!(
                                "worker #{instance} ({group}) 协议守卫已锁存但未挂载控制面路由 (google_plan_control=false)"
                            ),
                        }
                    } else {
                        WorkerResetPlan::Ready {
                            provider: p,
                            listen,
                            pre_guard_seq,
                            pre_live_trip_at,
                        }
                    }
                }
                Some(other) => WorkerResetPlan::Skipped {
                    provider: Some(other.clone()),
                    detail: format!("非 3P 渠道 ({other})"),
                },
                None => {
                    let reason = probe_err.unwrap_or_else(|| "探活未返回有效 provider".to_string());
                    match db_provider {
                        Some(other) if !matches!(other.as_str(), "agy" | "google-plan") => {
                            WorkerResetPlan::Skipped {
                                provider: Some(other.clone()),
                                detail: format!("离线非 3P 组 ({other})"),
                            }
                        }
                        Some(p) => WorkerResetPlan::PrecheckFailed {
                            provider: Some(p),
                            status: "unreachable",
                            error: format!(
                                "worker #{instance} ({group}) 探活失败({reason})，无法执行协议守卫重置"
                            ),
                        },
                        None => WorkerResetPlan::PrecheckFailed {
                            provider: None,
                            status: "unreachable",
                            error: format!(
                                "worker #{instance} ({group}) 探活失败({reason})且账号库无所属渠道记录，已 fail-closed 拒绝解锁"
                            ),
                        },
                    }
                }
            };

            ProbedWorker {
                instance,
                group,
                plan,
            }
        }
    });
    let probed = futures::future::join_all(preprobes).await;

    let precheck_errors: Vec<String> = probed
        .iter()
        .filter_map(|pw| match &pw.plan {
            WorkerResetPlan::PrecheckFailed { error, .. } => Some(error.clone()),
            _ => None,
        })
        .collect();
    if !precheck_errors.is_empty() {
        let worker_statuses: Vec<serde_json::Value> = probed
            .iter()
            .map(|pw| match &pw.plan {
                WorkerResetPlan::PrecheckFailed {
                    provider,
                    status,
                    error,
                } => serde_json::json!({
                    "instance": pw.instance,
                    "group": pw.group,
                    "provider": provider,
                    "status": status,
                    "ok": false,
                    "error": error,
                }),
                WorkerResetPlan::Ready { provider, .. } => serde_json::json!({
                    "instance": pw.instance,
                    "group": pw.group,
                    "provider": provider,
                    "status": "skipped_precheck",
                    "ok": true,
                    "error": serde_json::Value::Null,
                    "detail": "因其他目标 worker 预探活失败，本次未发送重置请求",
                }),
                WorkerResetPlan::Skipped { provider, detail } => serde_json::json!({
                    "instance": pw.instance,
                    "group": pw.group,
                    "provider": provider,
                    "status": "skipped",
                    "ok": true,
                    "error": serde_json::Value::Null,
                    "detail": detail,
                }),
            })
            .collect();
        let doc = match load_stored_for(&st.store, Scope::GooglePlan) {
            Ok(doc) => doc,
            Err(e) => return internal_error(e),
        };
        let live = live_status(st, Scope::GooglePlan).await;
        let err_msg = precheck_errors.join("; ");
        tracing::warn!(
            scope = ?Scope::GooglePlan,
            error = %err_msg,
            "协议守卫重置预探活未全部通过，已中止扇出并保留 DB 熔断状态（零部分解锁）"
        );
        let mut body = view(&doc, &live.trips);
        if let Some(obj) = body.as_object_mut() {
            obj.insert("error".into(), serde_json::json!({ "message": err_msg }));
            obj.insert("guard".into(), live.guard.unwrap_or(serde_json::Value::Null));
            obj.insert("workers".into(), serde_json::Value::Array(worker_statuses));
        }
        return (StatusCode::BAD_GATEWAY, Json(body)).into_response();
    }

    // P2-H8: Phase 2 发送前复查 DB 熔断版本是否已在 Phase 1 期间变化，有新故障则零解锁中止。
    let cur_version = match st.store.pool_breaker_version(Scope::GooglePlan) {
        Ok(v) => v,
        Err(e) => return internal_error(e),
    };
    if cur_version != pre_version {
        let worker_statuses: Vec<serde_json::Value> = probed
            .iter()
            .map(|pw| match &pw.plan {
                WorkerResetPlan::Ready { provider, .. } => serde_json::json!({
                    "instance": pw.instance,
                    "group": pw.group,
                    "provider": provider,
                    "status": "skipped_precheck",
                    "ok": true,
                    "error": serde_json::Value::Null,
                    "detail": "预探活期间检测到新的号池熔断或并发状态变更，未发送重置请求",
                }),
                WorkerResetPlan::Skipped { provider, detail } => serde_json::json!({
                    "instance": pw.instance,
                    "group": pw.group,
                    "provider": provider,
                    "status": "skipped",
                    "ok": true,
                    "error": serde_json::Value::Null,
                    "detail": detail,
                }),
                WorkerResetPlan::PrecheckFailed { .. } => {
                    unreachable!("precheck failures already short-circuited")
                }
            })
            .collect();
        let doc = match load_stored_for(&st.store, Scope::GooglePlan) {
            Ok(doc) => doc,
            Err(e) => return internal_error(e),
        };
        let live = live_status(st, Scope::GooglePlan).await;
        let err_msg = "预探活期间检测到新的号池熔断或并发状态变更，已中止恢复（零解锁），请刷新核对后重试";
        let mut body = view(&doc, &live.trips);
        if let Some(obj) = body.as_object_mut() {
            obj.insert("error".into(), serde_json::json!({ "message": err_msg }));
            obj.insert("guard".into(), live.guard.unwrap_or(serde_json::Value::Null));
            obj.insert("workers".into(), serde_json::Value::Array(worker_statuses));
        }
        return (StatusCode::CONFLICT, Json(body)).into_response();
    }

    let pre_max_live_trip_at = probed
        .iter()
        .filter_map(|pw| match &pw.plan {
            WorkerResetPlan::Ready { pre_live_trip_at, .. } => *pre_live_trip_at,
            _ => None,
        })
        .max();
    let pre_trip_watermark = [pre_version.tripped_at, pre_version.reset_at, pre_max_live_trip_at]
        .into_iter()
        .flatten()
        .max()
        .unwrap_or(i64::MIN);

    // 阶段 2（执行重置）：全部目标 worker 均已预探活确认可达且支持重置，并发扇出 `/guard/google-plan/reset`，
    // 透传阶段 1 捕获的 `expected_seq` 做条件 CAS 重置，杜绝抹除并发新锁存。
    let fanout = probed.into_iter().map(|pw| {
        let http = st.http.clone();
        async move {
            match pw.plan {
                WorkerResetPlan::Skipped { provider, detail } => (
                    None,
                    serde_json::json!({
                        "instance": pw.instance,
                        "group": pw.group,
                        "provider": provider,
                        "status": "skipped",
                        "ok": true,
                        "error": serde_json::Value::Null,
                        "detail": detail,
                    }),
                ),
                WorkerResetPlan::Ready {
                    provider,
                    listen,
                    pre_guard_seq,
                    ..
                } => {
                    let url = format!("http://{listen}/guard/google-plan/reset");
                    let req = match pre_guard_seq {
                        Some(seq) => http
                            .post(&url)
                            .json(&serde_json::json!({ "expected_seq": seq })),
                        None => http.post(&url),
                    };
                    match req.send().await {
                        Ok(resp) if resp.status().is_success() => (
                            None,
                            serde_json::json!({
                                "instance": pw.instance,
                                "group": pw.group,
                                "provider": provider,
                                "status": "reset",
                                "ok": true,
                                "error": serde_json::Value::Null,
                                "pre_guard_seq": pre_guard_seq,
                            }),
                        ),
                        Ok(resp) if resp.status() == StatusCode::CONFLICT => {
                            let msg = format!(
                                "worker #{} ({}) 协议守卫世代已推进（expected_seq={:?}），拒绝覆盖新锁存: HTTP 409",
                                pw.instance, pw.group, pre_guard_seq
                            );
                            (
                                Some(FanoutError::Conflict(msg.clone())),
                                serde_json::json!({
                                    "instance": pw.instance,
                                    "group": pw.group,
                                    "provider": provider,
                                    "status": "conflict",
                                    "ok": false,
                                    "error": msg,
                                    "pre_guard_seq": pre_guard_seq,
                                }),
                            )
                        }
                        Ok(resp) => {
                            let msg = format!(
                                "worker #{} ({}) 协议守卫重置失败: HTTP {}",
                                pw.instance,
                                pw.group,
                                resp.status().as_u16()
                            );
                            (
                                Some(FanoutError::Transport(msg.clone())),
                                serde_json::json!({
                                    "instance": pw.instance,
                                    "group": pw.group,
                                    "provider": provider,
                                    "status": "failed",
                                    "ok": false,
                                    "error": msg,
                                }),
                            )
                        }
                        Err(e) => {
                            let msg = format!(
                                "worker #{} ({}) 协议守卫重置失败: {e}",
                                pw.instance, pw.group
                            );
                            (
                                Some(FanoutError::Transport(msg.clone())),
                                serde_json::json!({
                                    "instance": pw.instance,
                                    "group": pw.group,
                                    "provider": provider,
                                    "status": "failed",
                                    "ok": false,
                                    "error": msg,
                                }),
                            )
                        }
                    }
                }
                WorkerResetPlan::PrecheckFailed { .. } => {
                    unreachable!("precheck failures already short-circuited")
                }
            }
        }
    });
    let results = futures::future::join_all(fanout).await;
    let mut transport_errors: Vec<String> = Vec::new();
    let mut conflict_errors: Vec<String> = Vec::new();
    let mut worker_statuses: Vec<serde_json::Value> = Vec::with_capacity(results.len());
    for (err, status_row) in results {
        match err {
            Some(FanoutError::Conflict(e)) => conflict_errors.push(e),
            Some(FanoutError::Transport(e)) => transport_errors.push(e),
            None => {}
        }
        worker_statuses.push(status_row);
    }
    if !transport_errors.is_empty() || !conflict_errors.is_empty() {
        let doc = match load_stored_for(&st.store, Scope::GooglePlan) {
            Ok(doc) => doc,
            Err(e) => return internal_error(e),
        };
        let live = live_status(st, Scope::GooglePlan).await;
        let (status_code, err_msg) = if !transport_errors.is_empty() {
            let mut all = transport_errors;
            all.extend(conflict_errors);
            (StatusCode::BAD_GATEWAY, all.join("; "))
        } else {
            (StatusCode::CONFLICT, conflict_errors.join("; "))
        };
        tracing::warn!(
            scope = ?Scope::GooglePlan,
            status = status_code.as_u16(),
            error = %err_msg,
            "协议守卫重置未全部成功，保留 DB 熔断状态避免掩盖锁存状态"
        );
        let mut body = view(&doc, &live.trips);
        if let Some(obj) = body.as_object_mut() {
            obj.insert("error".into(), serde_json::json!({ "message": err_msg }));
            obj.insert("guard".into(), live.guard.unwrap_or(serde_json::Value::Null));
            obj.insert("workers".into(), serde_json::Value::Array(worker_statuses));
        }
        return (status_code, Json(body)).into_response();
    }

    // P2-H8: 扇出完成后复读各 worker 实时状态，若期间发生了新的协议守卫锁存或更新的实时熔断，
    // 绝不清除 DB 熔断状态，直接返回 409 Conflict 并透出最新 live guard。
    let post_live = live_status(st, Scope::GooglePlan).await;
    let guard_still_tripped = post_live
        .guard
        .as_ref()
        .and_then(|g| g.get("tripped"))
        .and_then(|v| v.as_bool())
        == Some(true);
    let newer_live_trip = post_live.trips.iter().any(|t| t.at > pre_trip_watermark);
    if guard_still_tripped || newer_live_trip {
        let doc = match load_stored_for(&st.store, Scope::GooglePlan) {
            Ok(doc) => doc,
            Err(e) => return internal_error(e),
        };
        let err_msg = if guard_still_tripped {
            "协议守卫重置后检测到 worker 仍处于锁存状态（或期间触发了新协议异常），已保留 DB 熔断状态，请刷新核对最新故障"
        } else {
            "恢复期间检测到新的 worker 实时号池熔断，已保留 DB 熔断状态，请刷新核对最新故障"
        };
        tracing::warn!(
            scope = ?Scope::GooglePlan,
            guard_still_tripped,
            newer_live_trip,
            "google_plan_reset 复查发现新故障，拒绝覆盖 DB 熔断状态"
        );
        let mut body = view(&doc, &post_live.trips);
        if let Some(obj) = body.as_object_mut() {
            obj.insert("error".into(), serde_json::json!({ "message": err_msg }));
            obj.insert("guard".into(), post_live.guard.unwrap_or(serde_json::Value::Null));
            obj.insert("workers".into(), serde_json::Value::Array(worker_statuses));
        }
        return (StatusCode::CONFLICT, Json(body)).into_response();
    }

    // P2-H8: 使用条件 CAS 重置 DB 熔断器，期间若有新 DB 熔断或并发重置则拒绝覆盖并返回 409。
    match reset_if_version(&st.store, Scope::GooglePlan, &pre_version, now_ms()) {
        Ok(gw_store::ResetPoolBreakerOutcome::Reset { .. }) => {
            st.invalidate_router_scopes();
        }
        Ok(gw_store::ResetPoolBreakerOutcome::Stale { .. }) => {
            let doc = match load_stored_for(&st.store, Scope::GooglePlan) {
                Ok(doc) => doc,
                Err(e) => return internal_error(e),
            };
            let err_msg = "恢复期间数据库检测到新的号池熔断或并发恢复操作，已拒绝覆盖最新状态，请刷新核对";
            tracing::warn!(
                scope = ?Scope::GooglePlan,
                "reset_if_version 命中 Stale，保留最新 DB 熔断状态"
            );
            let mut body = view(&doc, &post_live.trips);
            if let Some(obj) = body.as_object_mut() {
                obj.insert("error".into(), serde_json::json!({ "message": err_msg }));
                obj.insert("guard".into(), post_live.guard.unwrap_or(serde_json::Value::Null));
                obj.insert("workers".into(), serde_json::Value::Array(worker_statuses));
            }
            return (StatusCode::CONFLICT, Json(body)).into_response();
        }
        Err(e) => return internal_error(e),
    }

    let doc = match load_stored_for(&st.store, Scope::GooglePlan) {
        Ok(doc) => doc,
        Err(e) => return internal_error(e),
    };
    tracing::warn!(
        scope = ?Scope::GooglePlan,
        tripped_at = ?doc.tripped_at,
        events = doc.events.len(),
        "号池熔断与协议守卫:管理员手动恢复"
    );
    // P2-H8: 200 响应真实回显复读得到的 live guard（如仍有 release_drift 则如实呈现），绝不硬编码 null。
    let mut body = view(&doc, &post_live.trips);
    if let Some(obj) = body.as_object_mut() {
        obj.insert("guard".into(), post_live.guard.unwrap_or(serde_json::Value::Null));
        obj.insert("workers".into(), serde_json::Value::Array(worker_statuses));
    }
    Json(body).into_response()
}

fn reset_for(st: &AdminState, scope: Scope) -> axum::response::Response {
    if let Err(e) = write_reset_for(&st.store, scope, now_ms()) {
        return internal_error(e);
    }
    let doc = match load_stored_for(&st.store, scope) {
        Ok(doc) => doc,
        Err(e) => return internal_error(e),
    };
    tracing::warn!(?scope, tripped_at = ?doc.tripped_at, events = doc.events.len(), "号池熔断:管理员手动恢复");
    Json(view(&doc, &[])).into_response()
}

#[cfg(test)]
mod tests {
    use super::super::tests_support::{app, req};
    use super::*;
    use crate::worker::pool_breaker::{load_stored, EventKind, STATE_KEY};
    use axum::body::to_bytes;
    use axum::http::StatusCode;
    use tower::ServiceExt;

    async fn body_json(resp: axum::response::Response) -> serde_json::Value {
        let bytes = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
        serde_json::from_slice(&bytes).unwrap()
    }

    #[tokio::test]
    async fn status_and_reset() {
        let (app, store) = app();
        let resp = app.clone().oneshot(req("GET", "/pool-breaker", None)).await.unwrap();
        assert_eq!(body_json(resp).await["tripped"], false);

        let at = now_ms() - 1000;
        let tripped = StoredState {
            tripped_at: Some(at),
            events: vec![Event { account: "a".into(), kind: EventKind::Suspended, at }],
            reset_at: None,
        };
        store.upsert_kv(STATE_KEY, &serde_json::to_string(&tripped).unwrap()).unwrap();
        let v = body_json(app.clone().oneshot(req("GET", "/pool-breaker", None)).await.unwrap()).await;
        assert_eq!(v["tripped"], true);
        assert_eq!(v["events"][0]["kind"], "suspended");

        let resp = app.clone().oneshot(req("POST", "/pool-breaker/reset", None)).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let saved = load_stored(&store).unwrap();
        assert!(!saved.is_tripped());
        assert_eq!(saved.tripped_at, Some(at), "保留上次熔断信息供展示");
        let raw: StoredState = serde_json::from_str(&store.get_kv(STATE_KEY).unwrap().unwrap()).unwrap();
        assert!(raw.reset_at.is_none(), "恢复只写 RESET_KEY,不碰 worker 写的那个键");
    }

    /// 审查 S5 回归:库里 Kiro 熔断状态 JSON 损坏时,`POST /pool-breaker/reset` 照常恢复(覆盖写恢复键),不回 500。
    #[tokio::test]
    async fn kiro_reset_tolerates_corrupt_state_json() {
        let (app, store) = app();
        store.upsert_kv(STATE_KEY, "{not json").unwrap();
        store.upsert_kv(Scope::Default.reset_key(), "also not json").unwrap();
        let resp = app.clone().oneshot(req("POST", "/pool-breaker/reset", None)).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let raw = store.get_kv(Scope::Default.reset_key()).unwrap().unwrap();
        let v: serde_json::Value = serde_json::from_str(&raw).unwrap();
        assert!(v["reset_at"].as_i64().is_some(), "恢复键被覆盖为合法 JSON: {raw}");
    }

    #[tokio::test]
    async fn google_plan_reset_does_not_resume_default_pool_and_scope_query_works() {
        let (app, store) = app();
        let at = now_ms() - 1000;
        for (scope, kind) in [
            (Scope::Default, EventKind::Suspended),
            (Scope::GooglePlan, EventKind::GooglePlanClientDisabled),
        ] {
            let state = StoredState {
                tripped_at: Some(at),
                events: vec![Event { account: "fixture".into(), kind, at }],
                reset_at: None,
            };
            store.upsert_kv(scope.state_key(), &serde_json::to_string(&state).unwrap()).unwrap();
        }
        for uri in ["/pool-breaker/google-plan", "/pool-breaker?scope=google-plan", "/pool-breaker?scope=google_plan"] {
            let resp = app.clone().oneshot(req("GET", uri, None)).await.unwrap();
            assert_eq!(resp.status(), StatusCode::OK, "{uri}");
            let status = body_json(resp).await;
            assert_eq!(status["tripped"], true, "{uri}");
            assert_eq!(status["events"][0]["kind"], "google_plan_client_disabled", "{uri}");
        }
        // 非法 scope（含已移除的 agy）返回 400
        let bad = app.clone().oneshot(req("GET", "/pool-breaker?scope=agy", None)).await.unwrap();
        assert_eq!(bad.status(), StatusCode::BAD_REQUEST);

        let resp = app.clone().oneshot(req("POST", "/pool-breaker/reset?scope=google-plan", None)).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        assert!(!load_stored_for(&store, Scope::GooglePlan).unwrap().is_tripped());
        assert!(load_stored_for(&store, Scope::Default).unwrap().is_tripped());
    }
    #[test]
    fn live_trip_in_worker_memory_shows_until_reset() {
        let health = serde_json::json!({"pool_breaker": {"tripped": {"at": 5000, "events": [
            {"account": "a", "kind": "downgraded", "at": 4000}]}}});
        let live = vec![live_trip_of(&health).unwrap()];
        assert!(live_trip_of(&serde_json::json!({"pool_breaker": {"tripped": null}})).is_none());
        // 库里没有(还没落库 / 写库失败):照样显示熔断,并标出没落库。
        let v = view(&StoredState::default(), &live);
        assert_eq!(v["tripped"], true);
        assert_eq!(v["persisted"], false);
        assert_eq!(v["events"][0]["account"], "a");
        // 恢复时间晚于它:worker 还没同步到的那 30 秒里不再显示成熔断。
        let reset = StoredState { reset_at: Some(6000), ..StoredState::default() };
        assert_eq!(view(&reset, &live)["tripped"], false);
    }

    #[tokio::test]
    async fn requires_admin_token() {
        let (app, _store) = app();
        let unauth = axum::http::Request::builder()
            .method("POST")
            .uri("/pool-breaker/reset")
            .body(axum::body::Body::empty())
            .unwrap();
        let resp = app.oneshot(unauth).await.unwrap();
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
    }
    #[tokio::test]
    async fn google_plan_status_aggregates_live_trip_from_agy_worker_embedded_breaker() {
        use super::super::tests_support::app_with_workers;
        use axum::routing::get;

        let tripped_at = now_ms() - 500;
        let router = axum::Router::new().route(
            "/settings-sync",
            get(move || async move {
                Json(serde_json::json!({
                    "provider": "agy",
                    "pool_breaker": { "tripped": null },
                    "google_plan_pool_breaker": {
                        "tripped": {
                            "at": tripped_at,
                            "events": [
                                {"account": "agy-emb-1", "kind": "google_plan_client_disabled", "at": tripped_at}
                            ]
                        }
                    }
                }))
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });

        let worker = gw_core::config::WorkerConfig {
            instance: 5,
            listen: addr.to_string(),
            egress: gw_core::config::EgressConfig::Direct,
            account_group: "AGY".into(),
        };
        let (app, _store) = app_with_workers(vec![worker]);

        // 默认 Kiro 熔断不受 AGY worker 嵌入式 3P 熔断影响
        let def_resp = app.clone().oneshot(req("GET", "/pool-breaker", None)).await.unwrap();
        let def_v = body_json(def_resp).await;
        assert_eq!(def_v["tripped"], false);

        // GooglePlan 熔断必须从 AGY worker 的 google_plan_pool_breaker 聚合出来
        for uri in ["/pool-breaker/google-plan", "/pool-breaker?scope=google-plan"] {
            let gp_resp = app.clone().oneshot(req("GET", uri, None)).await.unwrap();
            let gp_v = body_json(gp_resp).await;
            assert_eq!(gp_v["tripped"], true, "{uri}");
            assert_eq!(gp_v["persisted"], false, "{uri}");
            assert_eq!(gp_v["events"][0]["account"], "agy-emb-1", "{uri}");
            assert_eq!(gp_v["events"][0]["kind"], "google_plan_client_disabled", "{uri}");
            assert!(gp_v["guard"].is_null(), "{uri}");
        }
    }

    #[tokio::test]
    async fn google_plan_guard_surfaces_in_status_and_resets_via_fanout() {
        use super::super::tests_support::app_with_workers;
        use axum::routing::{get, post};
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
        use std::sync::Arc;

        let guard_tripped = Arc::new(AtomicBool::new(true));
        let release_drift = Arc::new(AtomicBool::new(true));
        let reset_hits = Arc::new(AtomicUsize::new(0));

        let tripped_r = guard_tripped.clone();
        let drift_r = release_drift.clone();
        let tripped_w = guard_tripped.clone();
        let hits_w = reset_hits.clone();

        let router = axum::Router::new()
            .route(
                "/settings-sync",
                get(move || {
                    let t = tripped_r.load(Ordering::SeqCst);
                    let d = drift_r.load(Ordering::SeqCst);
                    async move {
                        Json(serde_json::json!({
                            "provider": "agy",
                            "pool_breaker": { "tripped": null },
                            "google_plan_pool_breaker": { "tripped": null },
                            "google_plan_guard": {
                                "scope": "google_plan",
                                "tripped": t,
                                "code": if t { "unknown_sse_event_type" } else { "" },
                                "field": if t { "mystery_event" } else { "" },
                                "tripped_at": if t { 1700000000i64 } else { 0i64 },
                                "seq": 1,
                                "pinned_client": "opencode/2.5.1",
                                "upstream_latest_release": if d { serde_json::json!("2.6.0") } else { serde_json::Value::Null },
                                "release_drift": d
                            }
                        }))
                    }
                }),
            )
            .route(
                "/guard/google-plan/reset",
                post(move || {
                    hits_w.fetch_add(1, Ordering::SeqCst);
                    tripped_w.store(false, Ordering::SeqCst);
                    async { Json(serde_json::json!({ "reset": true })) }
                }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });

        let worker = gw_core::config::WorkerConfig {
            instance: 5,
            listen: addr.to_string(),
            egress: gw_core::config::EgressConfig::Direct,
            account_group: "AGY".into(),
        };
        let (app, _store) = app_with_workers(vec![worker]);

        // 1) 协议守卫触发时，GET /pool-breaker/google-plan 吐出 guard 对象（默认 Kiro 路由不含 guard）。
        let gp_v = body_json(
            app.clone()
                .oneshot(req("GET", "/pool-breaker/google-plan", None))
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(gp_v["tripped"], false);
        assert_eq!(gp_v["guard"]["tripped"], true);
        assert_eq!(gp_v["guard"]["code"], "unknown_sse_event_type");
        assert_eq!(gp_v["guard"]["field"], "mystery_event");

        let def_v = body_json(
            app.clone()
                .oneshot(req("GET", "/pool-breaker", None))
                .await
                .unwrap(),
        )
        .await;
        assert!(def_v.get("guard").is_none());

        // 2) POST /pool-breaker/google-plan/reset 扇出 /guard/google-plan/reset 清除守卫，
        //    且如实回显复读后的 live guard（仍存在 release_drift 时绝不硬编码 null，P2-H8）。
        let reset_resp = app
            .clone()
            .oneshot(req("POST", "/pool-breaker/google-plan/reset", None))
            .await
            .unwrap();
        assert_eq!(reset_resp.status(), StatusCode::OK);
        let reset_v = body_json(reset_resp).await;
        assert_eq!(reset_v["guard"]["tripped"], false);
        assert_eq!(reset_v["guard"]["release_drift"], true);
        assert_eq!(reset_v["guard"]["upstream_latest_release"], "2.6.0");
        assert_eq!(reset_hits.load(Ordering::SeqCst), 1);

        // 3) 守卫解除但仍有 release_drift=true 时仍回显 guard 供观测；两者都为 false 时回 null。
        let drift_v = body_json(
            app.clone()
                .oneshot(req("GET", "/pool-breaker/google-plan", None))
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(drift_v["guard"]["tripped"], false);
        assert_eq!(drift_v["guard"]["release_drift"], true);
        assert_eq!(drift_v["guard"]["upstream_latest_release"], "2.6.0");

        release_drift.store(false, Ordering::SeqCst);
        let clean_v = body_json(
            app.oneshot(req("GET", "/pool-breaker/google-plan", None))
                .await
                .unwrap(),
        )
        .await;
        assert!(clean_v["guard"].is_null());
    }

    #[tokio::test]
    async fn google_plan_reset_returns_502_and_live_guard_when_worker_fails() {
        use super::super::tests_support::app_with_workers;
        use axum::routing::{get, post};

        // 1) AGY worker with control routes disabled (/guard/google-plan/reset -> 404) while guard tripped
        let failing_agy = axum::Router::new().route(
            "/settings-sync",
            get(|| async {
                Json(serde_json::json!({
                    "provider": "agy",
                    "pool_breaker": { "tripped": null },
                    "google_plan_pool_breaker": { "tripped": null },
                    "google_plan_guard": {
                        "scope": "google_plan",
                        "tripped": true,
                        "code": "inference_dpop_required",
                        "field": "www-authenticate",
                        "tripped_at": 1700000000i64,
                        "seq": 1
                    }
                }))
            }),
        );
        let l1 = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let a1 = l1.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(l1, failing_agy).await.unwrap() });

        let w1 = gw_core::config::WorkerConfig {
            instance: 5,
            listen: a1.to_string(),
            egress: gw_core::config::EgressConfig::Direct,
            account_group: "AGY".into(),
        };
        let (app1, store1) = app_with_workers(vec![w1]);
        let at = now_ms() - 1000;
        let tripped = StoredState {
            tripped_at: Some(at),
            events: vec![Event {
                account: "gp-1".into(),
                kind: EventKind::GooglePlanClientDisabled,
                at,
            }],
            reset_at: None,
        };
        store1
            .upsert_kv(
                Scope::GooglePlan.state_key(),
                &serde_json::to_string(&tripped).unwrap(),
            )
            .unwrap();
        let resp = app1
            .oneshot(req("POST", "/pool-breaker/google-plan/reset", None))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::BAD_GATEWAY);
        let body = body_json(resp).await;
        assert!(body["error"]["message"]
            .as_str()
            .is_some_and(|s| s.contains("404")));
        assert_eq!(body["tripped"], true);
        assert_eq!(body["guard"]["tripped"], true);
        assert_eq!(body["guard"]["code"], "inference_dpop_required");
        assert!(
            load_stored_for(&store1, Scope::GooglePlan)
                .unwrap()
                .is_tripped(),
            "502 失败时绝不能提前清除 DB 里的 google-plan 熔断状态"
        );

        // 2) Healthy AGY worker + non-AGY (kiro) worker missing the route -> 200 OK { guard: null }
        let ok_agy = axum::Router::new()
            .route(
                "/settings-sync",
                get(|| async { Json(serde_json::json!({ "provider": "agy" })) }),
            )
            .route(
                "/guard/google-plan/reset",
                post(|| async { Json(serde_json::json!({ "reset": true })) }),
            );
        let l_agy = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let a_agy = l_agy.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(l_agy, ok_agy).await.unwrap() });

        let kiro_no_route = axum::Router::new().route(
            "/settings-sync",
            get(|| async { Json(serde_json::json!({ "provider": "kiro" })) }),
        );
        let l_kiro = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let a_kiro = l_kiro.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(l_kiro, kiro_no_route).await.unwrap() });

        let (app2, _store2) = app_with_workers(vec![
            gw_core::config::WorkerConfig {
                instance: 5,
                listen: a_agy.to_string(),
                egress: gw_core::config::EgressConfig::Direct,
                account_group: "AGY".into(),
            },
            gw_core::config::WorkerConfig {
                instance: 0,
                listen: a_kiro.to_string(),
                egress: gw_core::config::EgressConfig::Direct,
                account_group: "KIRO".into(),
            },
        ]);
        let resp2 = app2
            .oneshot(req("POST", "/pool-breaker/google-plan/reset", None))
            .await
            .unwrap();
        assert_eq!(resp2.status(), StatusCode::OK);
        assert!(body_json(resp2).await["guard"].is_null());
    }

    #[tokio::test]
    async fn google_plan_reset_skips_offline_known_non_agy_but_fails_closed_for_unknown_or_agy_without_partial_unlock() {
        use super::super::tests_support::app_with_workers;
        use axum::routing::{get, post};
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::Arc;

        // Allocate closed ports for offline workers
        let dead_kiro_addr = {
            let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            l.local_addr().unwrap()
        };
        let dead_custom_addr = {
            let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            l.local_addr().unwrap()
        };

        let ok_agy_reset_hits = Arc::new(AtomicUsize::new(0));
        let ok_agy_reset_hits_w = ok_agy_reset_hits.clone();
        let ok_agy = axum::Router::new()
            .route(
                "/settings-sync",
                get(|| async { Json(serde_json::json!({ "provider": "agy" })) }),
            )
            .route(
                "/guard/google-plan/reset",
                post(move || {
                    ok_agy_reset_hits_w.fetch_add(1, Ordering::SeqCst);
                    async { Json(serde_json::json!({ "reset": true })) }
                }),
            );
        let l_agy = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let a_agy = l_agy.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(l_agy, ok_agy).await.unwrap() });

        // 1) Offline KIRO worker authoritatively backed by kiro account in DB + healthy AGY -> 200 OK & structured workers
        let (app_ok, store_ok) = app_with_workers(vec![
            gw_core::config::WorkerConfig {
                instance: 0,
                listen: dead_kiro_addr.to_string(),
                egress: gw_core::config::EgressConfig::Direct,
                account_group: "KIRO".into(),
            },
            gw_core::config::WorkerConfig {
                instance: 5,
                listen: a_agy.to_string(),
                egress: gw_core::config::EgressConfig::Direct,
                account_group: "AGY".into(),
            },
        ]);
        store_ok
            .create_account("kiro-1", "KIRO", "kiro", 2, "{}")
            .unwrap();
        let at = now_ms() - 1000;
        let tripped = StoredState {
            tripped_at: Some(at),
            events: vec![Event {
                account: "gp-1".into(),
                kind: EventKind::GooglePlanClientDisabled,
                at,
            }],
            reset_at: None,
        };
        store_ok
            .upsert_kv(
                Scope::GooglePlan.state_key(),
                &serde_json::to_string(&tripped).unwrap(),
            )
            .unwrap();
        let resp_ok = app_ok
            .oneshot(req("POST", "/pool-breaker/google-plan/reset", None))
            .await
            .unwrap();
        assert_eq!(resp_ok.status(), StatusCode::OK);
        let ok_body = body_json(resp_ok).await;
        assert_eq!(ok_body["workers"].as_array().unwrap().len(), 2);
        assert_eq!(ok_body["workers"][0]["status"], "skipped");
        assert_eq!(ok_body["workers"][1]["status"], "reset");
        assert_eq!(ok_body["workers"][1]["ok"], true);
        assert_eq!(ok_agy_reset_hits.load(Ordering::SeqCst), 1);
        assert!(
            !load_stored_for(&store_ok, Scope::GooglePlan)
                .unwrap()
                .is_tripped()
        );

        // 2) H6: Healthy AGY worker #1 + offline worker #2 in custom-named group ("PROD_POOL", no AGY/GOOGLE keyword!)
        //    -> Pre-probe MUST abort BEFORE calling /guard/google-plan/reset on worker #1 (ZERO partial unlock!)
        let (app_fail, store_fail) = app_with_workers(vec![
            gw_core::config::WorkerConfig {
                instance: 5,
                listen: a_agy.to_string(),
                egress: gw_core::config::EgressConfig::Direct,
                account_group: "AGY".into(),
            },
            gw_core::config::WorkerConfig {
                instance: 6,
                listen: dead_custom_addr.to_string(),
                egress: gw_core::config::EgressConfig::Direct,
                account_group: "PROD_POOL".into(),
            },
        ]);
        store_fail
            .upsert_kv(
                Scope::GooglePlan.state_key(),
                &serde_json::to_string(&tripped).unwrap(),
            )
            .unwrap();
        let resp_fail = app_fail
            .oneshot(req("POST", "/pool-breaker/google-plan/reset", None))
            .await
            .unwrap();
        assert_eq!(resp_fail.status(), StatusCode::BAD_GATEWAY);
        let body_fail = body_json(resp_fail).await;
        assert!(body_fail["error"]["message"]
            .as_str()
            .is_some_and(|s| s.contains("PROD_POOL")));
        let workers = body_fail["workers"].as_array().unwrap();
        assert_eq!(workers.len(), 2);
        assert_eq!(workers[0]["instance"], 5);
        assert_eq!(workers[0]["status"], "skipped_precheck");
        assert_eq!(workers[1]["instance"], 6);
        assert_eq!(workers[1]["ok"], false);
        assert_eq!(workers[1]["status"], "unreachable");
        assert_eq!(
            ok_agy_reset_hits.load(Ordering::SeqCst),
            1,
            "预探活失败时绝不能向健康的 worker #5 发 /guard/google-plan/reset（零部分解锁）"
        );
        assert!(
            load_stored_for(&store_fail, Scope::GooglePlan)
                .unwrap()
                .is_tripped(),
            "离线未知渠道 worker 必须 fail-closed 返回 502 且不清空 DB 熔断状态"
        );
    }

    #[tokio::test]
    async fn google_plan_reset_skips_unmounted_bridge_agy_worker_unless_guard_tripped() {
        use super::super::tests_support::app_with_workers;
        use axum::routing::{get, post};
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
        use std::sync::Arc;

        let bridge_tripped = Arc::new(AtomicBool::new(false));
        let bridge_tripped_r = bridge_tripped.clone();
        // Bridge AGY worker: google_plan_control == false and NO /guard/google-plan/reset route
        let bridge_agy = axum::Router::new().route(
            "/settings-sync",
            get(move || {
                let tripped = bridge_tripped_r.load(Ordering::SeqCst);
                async move {
                    Json(serde_json::json!({
                        "provider": "agy",
                        "google_plan_control": false,
                        "google_plan_guard": { "tripped": tripped }
                    }))
                }
            }),
        );
        let l_bridge = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let a_bridge = l_bridge.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(l_bridge, bridge_agy).await.unwrap() });

        let ok_hits = Arc::new(AtomicUsize::new(0));
        let ok_hits_r = ok_hits.clone();
        let ok_hits_w = ok_hits.clone();
        let ok_agy = axum::Router::new()
            .route(
                "/settings-sync",
                get(move || {
                    let tripped = ok_hits_r.load(Ordering::SeqCst) == 0;
                    async move {
                        Json(serde_json::json!({
                            "provider": "agy",
                            "google_plan_control": true,
                            "google_plan_guard": { "tripped": tripped }
                        }))
                    }
                }),
            )
            .route(
                "/guard/google-plan/reset",
                post(move || {
                    ok_hits_w.fetch_add(1, Ordering::SeqCst);
                    async { Json(serde_json::json!({ "reset": true })) }
                }),
            );
        let l_ok = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let a_ok = l_ok.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(l_ok, ok_agy).await.unwrap() });

        let (app, store) = app_with_workers(vec![
            gw_core::config::WorkerConfig {
                instance: 1,
                listen: a_bridge.to_string(),
                egress: gw_core::config::EgressConfig::Direct,
                account_group: "AGY_BRIDGE".into(),
            },
            gw_core::config::WorkerConfig {
                instance: 2,
                listen: a_ok.to_string(),
                egress: gw_core::config::EgressConfig::Direct,
                account_group: "AGY".into(),
            },
        ]);

        // 1) Bridge AGY with google_plan_control=false & tripped=false -> skipped, healthy AGY reset succeeds (200)
        let resp1 = app
            .clone()
            .oneshot(req("POST", "/pool-breaker/google-plan/reset", None))
            .await
            .unwrap();
        assert_eq!(resp1.status(), StatusCode::OK);
        assert_eq!(ok_hits.load(Ordering::SeqCst), 1);

        // 2) Bridge AGY with google_plan_control=false BUT tripped=true -> MUST attempt reset and fail with 502!
        let at = now_ms() + 1000;
        let tripped = StoredState {
            tripped_at: Some(at),
            events: vec![Event {
                account: "gp-1".into(),
                kind: EventKind::GooglePlanClientDisabled,
                at,
            }],
            reset_at: None,
        };
        store
            .upsert_kv(
                Scope::GooglePlan.state_key(),
                &serde_json::to_string(&tripped).unwrap(),
            )
            .unwrap();
        bridge_tripped.store(true, Ordering::SeqCst);
        let resp2 = app
            .oneshot(req("POST", "/pool-breaker/google-plan/reset", None))
            .await
            .unwrap();
        assert_eq!(resp2.status(), StatusCode::BAD_GATEWAY);
        let v2 = body_json(resp2).await;
        assert_eq!(v2["workers"][0]["status"], "control_disabled");
        assert_eq!(v2["workers"][0]["ok"], false);
        assert_eq!(v2["workers"][1]["status"], "skipped_precheck");
        assert_eq!(
            ok_hits.load(Ordering::SeqCst),
            1,
            "bridge worker 预探活报 control_disabled 时，绝不解锁已就绪的 AGY worker #2"
        );
        assert!(load_stored_for(&store, Scope::GooglePlan).unwrap().is_tripped());
    }

    #[tokio::test]
    async fn google_plan_reset_returns_409_and_preserves_new_db_trip_or_guard_retrip_during_fanout() {
        use super::super::tests_support::app_with_workers;
        use axum::routing::{get, post};
        use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
        use std::sync::Arc;

        // 场景 1: Phase 2 扇出期间 DB 出现新熔断 -> reset_if_version 命中 Stale -> 409 且不擦除新熔断。
        let store_holder: Arc<tokio::sync::Mutex<Option<Arc<gw_store::SqliteStore>>>> =
            Arc::new(tokio::sync::Mutex::new(None));
        let store_w = store_holder.clone();
        let w1 = axum::Router::new()
            .route(
                "/settings-sync",
                get(|| async { Json(serde_json::json!({ "provider": "agy" })) }),
            )
            .route(
                "/guard/google-plan/reset",
                post(move || {
                    let sw = store_w.clone();
                    async move {
                        if let Some(st) = sw.lock().await.as_ref() {
                            let new_at = now_ms() + 10;
                            let new_trip = StoredState {
                                tripped_at: Some(new_at),
                                events: vec![Event {
                                    account: "gp-new-trip".into(),
                                    kind: EventKind::GooglePlanClientDisabled,
                                    at: new_at,
                                }],
                                reset_at: None,
                            };
                            st.upsert_kv(
                                Scope::GooglePlan.state_key(),
                                &serde_json::to_string(&new_trip).unwrap(),
                            )
                            .unwrap();
                        }
                        Json(serde_json::json!({ "reset": true }))
                    }
                }),
            );
        let l1 = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let a1 = l1.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(l1, w1).await.unwrap() });

        let (app1, store1) = app_with_workers(vec![gw_core::config::WorkerConfig {
            instance: 1,
            listen: a1.to_string(),
            egress: gw_core::config::EgressConfig::Direct,
            account_group: "AGY".into(),
        }]);
        *store_holder.lock().await = Some(store1.clone());
        let old_at = now_ms() - 5_000;
        let old_trip = StoredState {
            tripped_at: Some(old_at),
            events: vec![Event {
                account: "gp-old".into(),
                kind: EventKind::GooglePlanClientDisabled,
                at: old_at,
            }],
            reset_at: None,
        };
        store1
            .upsert_kv(
                Scope::GooglePlan.state_key(),
                &serde_json::to_string(&old_trip).unwrap(),
            )
            .unwrap();

        let resp1 = app1
            .oneshot(req("POST", "/pool-breaker/google-plan/reset", None))
            .await
            .unwrap();
        assert_eq!(resp1.status(), StatusCode::CONFLICT);
        let v1 = body_json(resp1).await;
        assert_eq!(v1["tripped"], true);
        assert_eq!(v1["events"][0]["account"], "gp-new-trip");
        let after1 = load_stored_for(&store1, Scope::GooglePlan).unwrap();
        assert!(after1.is_tripped(), "新熔断绝不能被并发旧恢复擦除");
        assert_eq!(after1.events[0].account, "gp-new-trip");

        // 场景 2: Phase 2 后 worker 协议守卫重新锁存（新 seq）-> 409 且保留 DB 熔断并透出 live guard。
        let guard_seq = Arc::new(AtomicU64::new(1));
        let guard_tripped = Arc::new(AtomicBool::new(true));
        let seq_r = guard_seq.clone();
        let tripped_r = guard_tripped.clone();
        let seq_w = guard_seq.clone();
        let tripped_w = guard_tripped.clone();
        let w2 = axum::Router::new()
            .route(
                "/settings-sync",
                get(move || {
                    let s = seq_r.load(Ordering::SeqCst);
                    let t = tripped_r.load(Ordering::SeqCst);
                    async move {
                        Json(serde_json::json!({
                            "provider": "google-plan",
                            "google_plan_control": true,
                            "google_plan_guard": {
                                "scope": "google_plan",
                                "tripped": t,
                                "code": if s > 1 { "new_drift_during_reset" } else { "old_drift" },
                                "seq": s
                            }
                        }))
                    }
                }),
            )
            .route(
                "/guard/google-plan/reset",
                post(move || {
                    // 模拟重置瞬间又触发了新一轮协议守卫锁存（seq 递增且仍 tripped=true）。
                    seq_w.fetch_add(1, Ordering::SeqCst);
                    tripped_w.store(true, Ordering::SeqCst);
                    async { Json(serde_json::json!({ "reset": true })) }
                }),
            );
        let l2 = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let a2 = l2.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(l2, w2).await.unwrap() });

        let (app2, store2) = app_with_workers(vec![gw_core::config::WorkerConfig {
            instance: 2,
            listen: a2.to_string(),
            egress: gw_core::config::EgressConfig::Direct,
            account_group: "GP".into(),
        }]);
        store2
            .upsert_kv(
                Scope::GooglePlan.state_key(),
                &serde_json::to_string(&old_trip).unwrap(),
            )
            .unwrap();

        let resp2 = app2
            .oneshot(req("POST", "/pool-breaker/google-plan/reset", None))
            .await
            .unwrap();
        assert_eq!(resp2.status(), StatusCode::CONFLICT);
        let v2 = body_json(resp2).await;
        assert_eq!(v2["guard"]["tripped"], true);
        assert_eq!(v2["guard"]["code"], "new_drift_during_reset");
        assert_eq!(v2["guard"]["seq"], 2);
        assert!(
            load_stored_for(&store2, Scope::GooglePlan).unwrap().is_tripped(),
            "worker 协议守卫重触发时绝不能清除 DB 熔断状态"
        );
    }

    #[tokio::test]
    async fn google_plan_reset_forwards_expected_seq_and_returns_409_on_worker_seq_conflict() {
        use super::super::tests_support::app_with_workers;
        use axum::routing::{get, post};
        use std::sync::atomic::{AtomicU64, Ordering};
        use std::sync::Arc;

        let seen_expected_seq = Arc::new(AtomicU64::new(0));
        let seen_w = seen_expected_seq.clone();
        let worker_router = axum::Router::new()
            .route(
                "/settings-sync",
                get(|| async {
                    Json(serde_json::json!({
                        "provider": "google-plan",
                        "google_plan_control": true,
                        "google_plan_guard": {
                            "scope": "google_plan",
                            "tripped": true,
                            "code": "stale_seq_case",
                            "seq": 7
                        }
                    }))
                }),
            )
            .route(
                "/guard/google-plan/reset",
                post(move |Json(payload): Json<serde_json::Value>| {
                    let sw = seen_w.clone();
                    async move {
                        if let Some(seq) = payload.get("expected_seq").and_then(|v| v.as_u64()) {
                            sw.store(seq, Ordering::SeqCst);
                        }
                        (
                            StatusCode::CONFLICT,
                            Json(serde_json::json!({
                                "reset": false,
                                "conflict": true,
                                "expected_seq": 7,
                                "actual_seq": 8
                            })),
                        )
                    }
                }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, worker_router).await.unwrap() });

        let (app, store) = app_with_workers(vec![gw_core::config::WorkerConfig {
            instance: 3,
            listen: addr.to_string(),
            egress: gw_core::config::EgressConfig::Direct,
            account_group: "GP".into(),
        }]);
        let at = now_ms() - 1_000;
        let tripped = StoredState {
            tripped_at: Some(at),
            events: vec![Event {
                account: "gp-seq".into(),
                kind: EventKind::GooglePlanClientDisabled,
                at,
            }],
            reset_at: None,
        };
        store
            .upsert_kv(
                Scope::GooglePlan.state_key(),
                &serde_json::to_string(&tripped).unwrap(),
            )
            .unwrap();

        let resp = app
            .oneshot(req("POST", "/pool-breaker/google-plan/reset", None))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::CONFLICT);
        assert_eq!(
            seen_expected_seq.load(Ordering::SeqCst),
            7,
            "Phase 2 必须把 Phase 1 捕获的 seq 作为 expected_seq 传给 worker"
        );
        let body = body_json(resp).await;
        assert_eq!(body["workers"][0]["status"], "conflict");
        assert_eq!(body["workers"][0]["ok"], false);
        assert_eq!(body["tripped"], true);
        assert!(
            load_stored_for(&store, Scope::GooglePlan).unwrap().is_tripped(),
            "worker 返回 409 时绝不能清除 DB 熔断状态"
        );
    }
}
