//! 控制面接口:健康快照、设置同步实况、账号运维(重置 / 刷新 / 探针 / 额度 / 超额 / 模型目录)、`/v1/models`。

use super::*;

/// 本 worker 对外宣告的能力列表（`/health` 与 `/settings-sync` 共用同一来源）。
fn worker_capabilities(st: &WorkerState) -> Vec<&'static str> {
    let mut capabilities = vec!["dario_nodes"];
    if st.has_embedded_third_party_capability() {
        capabilities.push("google_plan_embedded");
    }
    capabilities
}

/// `GET /settings-sync` —— 设置热调实况(轻量,不碰 scheduler 与配额)。
pub(super) async fn settings_sync(State(st): State<Arc<WorkerState>>) -> impl IntoResponse {
    let mut body = serde_json::json!({
        "role": "worker",
        "instance": st.instance,
        "group": st.group,
        "provider": st.provider.family(),
        "capabilities": worker_capabilities(&st),
        "control_routes_enabled": st.control_routes_enabled,
        "pool_breaker": st
            .breaker
            .as_ref()
            .map(|b| b.snapshot())
            .unwrap_or_else(super::pool_breaker::snapshot),
        "settings": settings_view(&st),
    });
    if let Some(obj) = body.as_object_mut() {
        if let Some(tp) = st.third_party_state() {
            obj.insert(
                "google_plan_pool_breaker".into(),
                tp.breaker
                    .as_ref()
                    .map(|b| b.snapshot())
                    .unwrap_or(serde_json::Value::Null),
            );
            obj.insert(
                "google_plan_guard".into(),
                tp.provider
                    .feature_config_health()
                    .unwrap_or(serde_json::Value::Null),
            );
            obj.insert(
                "google_plan_control".into(),
                serde_json::json!(st.control_routes_enabled),
            );
        } else if st.provider.family() == "google-plan" {
            obj.insert(
                "google_plan_guard".into(),
                st.provider
                    .feature_config_health()
                    .unwrap_or(serde_json::Value::Null),
            );
            obj.insert(
                "google_plan_control".into(),
                serde_json::json!(st.control_routes_enabled),
            );
        } else if st.provider.family() == "codex" {
            obj.insert(
                "codex_guard".into(),
                st.provider
                    .feature_config_health()
                    .unwrap_or(serde_json::Value::Null),
            );
        } else if st.provider.family() == "kilo" {
            obj.insert(
                "kilo_guard".into(),
                st.provider
                    .feature_config_health()
                    .unwrap_or(serde_json::Value::Null),
            );
        } else if st.provider.family() == "agy" {
            obj.insert(
                "google_plan_control".into(),
                serde_json::json!(st.has_embedded_third_party_capability()),
            );
        }
    }
    Json(body)
}

/// 设置同步实况的 JSON 投影(`/health` 与 `/settings-sync` 共用,免得两处分叉)。
pub(super) fn settings_view(st: &WorkerState) -> serde_json::Value {
    let s = st.settings_sync.read();
    let mut v = serde_json::json!({
        "applied_at": s.applied_at,
        // 距今多少秒。轮询周期 30s,所以 >90 基本就是同步停了。-1 = 一次都没成功过。
        "age_secs": if s.applied_at > 0 { now_unix() - s.applied_at } else { -1 },
        "error": s.error,
        "unknown": s.unknown,
        "effective": s.effective,
        // false = provider 级设置(缓存计费等)对本 worker 要重启才生效。
        "provider_hot": s.provider_hot,
    });
    // 上游自报的设置指纹(如 cursor 的 `cursor_guard_rev`),见 Provider::settings_fingerprints。
    if let Some(map) = v.as_object_mut() {
        map.extend(st.provider.settings_fingerprints());
    }
    v
}

fn agy_quota_share(
    st: &WorkerState,
    account_id: &str,
    quota: Option<&AccountQuota>,
) -> Option<f64> {
    if st.provider.family() != "agy" {
        return None;
    }
    let account = st.scheduler.account(account_id);
    fn non_empty(s: &str) -> Option<&str> {
        let t = s.trim();
        (!t.is_empty()).then_some(t)
    }
    quota
        .and_then(|q| q.plan_tier.as_deref().and_then(non_empty))
        .or_else(|| {
            account
                .as_deref()
                .and_then(|a| a.extra_str("subscription_title").and_then(non_empty))
        })
        .or_else(|| {
            account
                .as_deref()
                .and_then(|a| a.extra_str("plan_type").and_then(non_empty))
        })
        .and_then(gw_agy::quota::quota_share_for_tier)
}

pub(super) async fn health(State(st): State<Arc<WorkerState>>) -> impl IntoResponse {
    // 每账号运行态 + 配额(配额读缓存,陈旧时后台刷新,不阻塞本响应)。
    let snapshots = st.scheduler.status_snapshot();
    let tp_state = st.third_party_state();
    let tp_snapshots: std::collections::HashMap<String, scheduler::AccountStatusSnapshot> = tp_state
        .as_ref()
        .map(|tp| {
            tp.scheduler
                .status_snapshot()
                .into_iter()
                .map(|snap| (snap.account_id.clone(), snap))
                .collect()
        })
        .unwrap_or_default();
    let is_agy = st.provider.family() == "agy";
    let tp_lane_health = tp_state.as_ref().map(|tp| {
        let policy_enabled = st.third_party_policy.read().enabled;
        let breaker_tripped = tp.breaker.as_ref().is_some_and(|b| b.is_blocking());
        let guard_health = tp.provider.feature_config_health();
        let guard_tripped = guard_health
            .as_ref()
            .and_then(|v| v.get("tripped"))
            .and_then(|v| v.as_bool())
            == Some(true);
        let blocked_reason: Option<&'static str> = if !policy_enabled {
            Some("global_disabled")
        } else if breaker_tripped {
            Some("pool_breaker")
        } else if guard_tripped {
            Some("protocol_guard")
        } else {
            None
        };
        (
            policy_enabled,
            breaker_tripped,
            guard_tripped,
            blocked_reason,
            guard_health,
        )
    });
    let mut accounts_status: Vec<serde_json::Value> = Vec::with_capacity(snapshots.len());
    for s in snapshots {
        let parent_acc = st.scheduler.account(&s.account_id);
        let agy_disabled = is_agy
            && parent_acc
                .as_deref()
                .is_some_and(gw_core::account::is_agy_channel_disabled);
        let mut quota = st.quota_cached_or_refresh(&s.account_id);
        // 缓存未命中时就地读一次本地额度只给 google-plan(它的 account_quota 是纯内存快照)。
        // 其余号池保持 main:只读缓存、陈旧时后台刷新 —— dario 的 account_quota 会逐号调
        // supervisor(provision + usage,各 15s 超时),放在 /health 里同步跑会把面板拖到超时(审查 S1)。
        if quota.is_none()
            && matches!(st.provider.family(), "google-plan" | "kilo")
            && st.provider.quota_is_local()
        {
            if let Some(acc) = parent_acc.as_deref() {
                quota = st.provider.account_quota(acc).await.ok().flatten();
            }
        }
        let quota_share = agy_quota_share(&st, &s.account_id, quota.as_ref());
        let mut v = serde_json::to_value(&s).unwrap_or(serde_json::Value::Null);
        if let serde_json::Value::Object(map) = &mut v {
            map.insert("quota".into(), quota_to_json_with_share(quota, quota_share));
            if let Some(share) = quota_share {
                map.insert("quota_share".into(), serde_json::json!(share));
            }
            if let Some(tp) = &tp_state {
                let bound = parent_acc
                    .as_deref()
                    .is_some_and(gw_core::account::has_google_plan_binding);
                let enabled = parent_acc
                    .as_deref()
                    .map(gw_core::account::is_google_plan_enabled)
                    .unwrap_or(false);
                let priority = parent_acc
                    .as_deref()
                    .map(|a| gw_core::account::ThirdPartyPriority::from_account(a).as_str())
                    .unwrap_or("inherit");
                let (tp_disabled, tp_reason, tp_cooldown, tp_in_flight) =
                    match tp_snapshots.get(&s.account_id) {
                        Some(ts) => (
                            ts.disabled,
                            ts.reason.clone(),
                            ts.cooldown_remaining_secs,
                            ts.in_flight,
                        ),
                        None if bound => (true, "invalid_config".to_string(), 0, 0),
                        None => (false, String::new(), 0, 0),
                    };
                let tp_quota = if let Some(tp_acc) = tp.scheduler.account(&s.account_id) {
                    if tp.provider.quota_is_local() {
                        tp.provider.account_quota(&tp_acc).await.ok().flatten()
                    } else {
                        tp.provider.cached_account_quota(&s.account_id)
                    }
                } else {
                    None
                };
                let (tp_policy_enabled, tp_breaker_tripped, tp_guard_tripped, blocked_reason) =
                    tp_lane_health
                        .as_ref()
                        .map(|(pe, bt, gt, br, _)| (*pe, *bt, *gt, *br))
                        .unwrap_or((false, false, false, None));
                let account_config_disabled = parent_acc
                    .as_deref()
                    .map(|a| a.disabled)
                    .unwrap_or(true);
                let effective_routable = bound
                    && enabled
                    && !account_config_disabled
                    && !tp_disabled
                    && tp_policy_enabled
                    && !tp_breaker_tripped
                    && !tp_guard_tripped;
                map.insert(
                    "google_plan".into(),
                    serde_json::json!({
                        "bound": bound,
                        "enabled": enabled,
                        "priority": priority,
                        "agy_disabled": agy_disabled,
                        "disabled": tp_disabled,
                        "reason": tp_reason,
                        "cooldown_remaining_secs": tp_cooldown,
                        "in_flight": tp_in_flight,
                        "effective_routable": effective_routable,
                        "blocked_reason": blocked_reason,
                        "quota": quota_to_json(tp_quota),
                    }),
                );
            }
        }
        accounts_status.push(v);
    }
    let capabilities = worker_capabilities(&st);
    let mut body = serde_json::json!({
        "role": "worker",
        "build_commit": crate::BUILD_COMMIT,
        "instance": st.instance,
        "egress": st.egress_desc,
        "group": st.group,
        "provider": st.provider.family(),
        // 本二进制具备的能力。admin 据此判断能不能做依赖新代码的操作(如把号上到子机:
        // 老 worker 不认 `dario_node`,会把凭证交给本机管理器,与子机形成双持有)。
        "capabilities": capabilities,
        "accounts": st.scheduler.total(),
        // 每账号运行态(冷却/封禁/并发占用)+ 配额,admin 账号页经 router 聚合展示。
        "accounts_status": accounts_status,
        // 排队实况(等待数 / 容量 / 已开号数),admin 账号页展示。
        "queue": st.scheduler.queue_stats(),
        // 本 worker **实际在跑**的选号算法(能力 + 设置同时满足才是 cost_index)。
        // 与 settings 里的配置意图分开报:cursor/dario worker 配置为 cost_index 时这里仍是 affinity。
        "scheduler_algorithm_active": st.scheduler.active_algorithm(),
        // usage 是否在落库:库打开失败时为 false(降级,usage 不入库),便于运维发现。
        "usage_persist": st.usage_sink.is_some(),
        // 设置热调的实况:本 worker **真正在用**的值 + 最近一次同步的结果。
        // 面板据此回答「我保存的设置到底生效没有」—— 见 [`SettingsSync`]。
        "settings": settings_view(&st),
        // feature 分组只报聚合计数与最近错误类型，不报单号配置或凭据。
        "feature_config": st.provider.feature_config_health(),
        // 批量任务拦截实况:模式、累计判定/拦截数、当前已判定的模板(开头 40 字)。
        "batch_guard": gates::batch_guard::snapshot(std::time::Instant::now()),
        // 逐条筛查(探针 / 超大输入)累计命中与拦截数。
        "request_screen": gates::request_screen::snapshot(),
        // 拒答记忆:模式、在记的被拒请求、累计钉号 / 本地拒答次数。
        "refusal_guard": gates::refusal_guard::snapshot(std::time::Instant::now()),
        // 会话级拒答拦截:模式、阈值、在记 / 拦截中的会话数(不含会话键)。
        "conv_refusal": gates::conv_refusal::snapshot(std::time::Instant::now()),
        "account_refusal": gates::account_refusal::snapshot(std::time::Instant::now()),
        // 按终端用户的批量检测:三条规则的模式 / 阈值、暂停中的事件(终端用户 + 规则 + 编号)。
        "user_guard": gates::user_guard::snapshot(std::time::Instant::now()),
        // 号池熔断:模式、是否熔断、窗口内出事的号。
        "pool_breaker": st
            .breaker
            .as_ref()
            .map(|b| b.snapshot())
            .unwrap_or_else(super::pool_breaker::snapshot),
        "status": "ok"
    });
    if let Some(obj) = body.as_object_mut() {
        if let Some(tp) = &tp_state {
            obj.insert(
                "google_plan_pool_breaker".into(),
                tp.breaker
                    .as_ref()
                    .map(|b| b.snapshot())
                    .unwrap_or(serde_json::Value::Null),
            );
            obj.insert(
                "google_plan_guard".into(),
                tp_lane_health
                    .and_then(|(_, _, _, _, g)| g)
                    .unwrap_or(serde_json::Value::Null),
            );
            obj.insert(
                "google_plan_control".into(),
                serde_json::json!(st.control_routes_enabled),
            );
        } else if st.provider.family() == "google-plan" {
            obj.insert(
                "google_plan_guard".into(),
                st.provider
                    .feature_config_health()
                    .unwrap_or(serde_json::Value::Null),
            );
            obj.insert(
                "google_plan_control".into(),
                serde_json::json!(st.control_routes_enabled),
            );
        } else if st.provider.family() == "codex" {
            obj.insert(
                "codex_guard".into(),
                st.provider
                    .feature_config_health()
                    .unwrap_or(serde_json::Value::Null),
            );
        } else if st.provider.family() == "kilo" {
            obj.insert(
                "kilo_guard".into(),
                st.provider
                    .feature_config_health()
                    .unwrap_or(serde_json::Value::Null),
            );
        } else if st.provider.family() == "agy" {
            obj.insert(
                "google_plan_control".into(),
                serde_json::json!(st.has_embedded_third_party_capability()),
            );
        }
    }
    Json(body)
}

#[derive(Debug, Default, serde::Deserialize)]
struct ResetGuardBody {
    #[serde(default)]
    expected_seq: Option<u64>,
}

/// `POST /guard/google-plan/reset` —— 解除 `google-plan`（嵌入式 3P 或独立 worker）的协议守卫锁存。
/// 支持可选 JSON `{"expected_seq": N}` 执行条件 CAS 重置；世代已推进时返回 409 Conflict 拒绝抹除新锁存。
pub(super) async fn reset_google_plan_guard(
    State(st): State<Arc<WorkerState>>,
    body: axum::body::Bytes,
) -> axum::response::Response {
    let expected_seq = if body.is_empty() {
        None
    } else {
        match serde_json::from_slice::<ResetGuardBody>(&body) {
            Ok(b) => b.expected_seq,
            Err(e) => {
                return (
                    StatusCode::BAD_REQUEST,
                    Json(serde_json::json!({
                        "reset": false,
                        "error": format!("协议守卫重置请求体格式无效: {e}"),
                    })),
                )
                    .into_response();
            }
        }
    };
    let tp_owned = st.third_party_state();
    let target = if let Some(tp) = tp_owned.as_deref() {
        Some(tp)
    } else if st.provider.family() == "google-plan" {
        Some(st.as_ref())
    } else {
        None
    };
    if let Some(target_st) = target {
        match target_st.provider.reset_protocol_guard_if_seq(expected_seq) {
            Ok(seq) => {
                return Json(serde_json::json!({"reset": true, "seq": seq})).into_response();
            }
            Err(actual_seq) => {
                return (
                    StatusCode::CONFLICT,
                    Json(serde_json::json!({
                        "reset": false,
                        "conflict": true,
                        "expected_seq": expected_seq,
                        "actual_seq": actual_seq,
                        "error": format!(
                            "协议守卫世代已推进（预期 {:?}，当前 {}），已拒绝抹除新锁存",
                            expected_seq, actual_seq
                        ),
                    })),
                )
                    .into_response();
            }
        }
    }
    Json(serde_json::json!({"reset": true})).into_response()
}

/// `POST /guard/codex/reset` —— 解除 `codex` worker 的运行时协议守卫锁存（含 lane/model/account 隔离与滑窗）。
/// 支持可选 JSON `{"expected_seq": N}` 执行条件 CAS 重置；世代已推进时返回 409 Conflict 拒绝抹除新锁存。
pub(super) async fn reset_codex_guard(
    State(st): State<Arc<WorkerState>>,
    body: axum::body::Bytes,
) -> axum::response::Response {
    let expected_seq = if body.is_empty() {
        None
    } else {
        match serde_json::from_slice::<ResetGuardBody>(&body) {
            Ok(b) => b.expected_seq,
            Err(e) => {
                return (
                    StatusCode::BAD_REQUEST,
                    Json(serde_json::json!({
                        "reset": false,
                        "error": format!("协议守卫重置请求体格式无效: {e}"),
                    })),
                )
                    .into_response();
            }
        }
    };
    if st.provider.family() == "codex" {
        match st.provider.reset_protocol_guard_if_seq(expected_seq) {
            Ok(seq) => {
                st.scheduler.clear_guard_blocked_for("codex");
                return Json(serde_json::json!({"reset": true, "seq": seq})).into_response();
            }
            Err(actual_seq) => {
                return (
                    StatusCode::CONFLICT,
                    Json(serde_json::json!({
                        "reset": false,
                        "conflict": true,
                        "expected_seq": expected_seq,
                        "actual_seq": actual_seq,
                        "error": format!(
                            "协议守卫世代已推进（预期 {:?}，当前 {}），已拒绝抹除新锁存",
                            expected_seq, actual_seq
                        ),
                    })),
                )
                    .into_response();
            }
        }
    }
    Json(serde_json::json!({"reset": true})).into_response()
}

/// `POST /guard/kilo/reset` —— 解除 `kilo` worker 的运行时协议守卫锁存（含 lane/model/account 隔离与滑窗）。
/// 支持可选 JSON `{"expected_seq": N}` 执行条件 CAS 重置；世代已推进时返回 409 Conflict 拒绝抹除新锁存。
pub(super) async fn reset_kilo_guard(
    State(st): State<Arc<WorkerState>>,
    body: axum::body::Bytes,
) -> axum::response::Response {
    let expected_seq = if body.is_empty() {
        None
    } else {
        match serde_json::from_slice::<ResetGuardBody>(&body) {
            Ok(b) => b.expected_seq,
            Err(e) => {
                return (
                    StatusCode::BAD_REQUEST,
                    Json(serde_json::json!({
                        "reset": false,
                        "error": format!("协议守卫重置请求体格式无效: {e}"),
                    })),
                )
                    .into_response();
            }
        }
    };
    if st.provider.family() == "kilo" {
        match st.provider.reset_protocol_guard_if_seq(expected_seq) {
            Ok(seq) => {
                st.scheduler.clear_guard_blocked_for("kilo");
                return Json(serde_json::json!({"reset": true, "seq": seq})).into_response();
            }
            Err(actual_seq) => {
                return (
                    StatusCode::CONFLICT,
                    Json(serde_json::json!({
                        "reset": false,
                        "conflict": true,
                        "expected_seq": expected_seq,
                        "actual_seq": actual_seq,
                        "error": format!(
                            "协议守卫世代已推进（预期 {:?}，当前 {}），已拒绝抹除新锁存",
                            expected_seq, actual_seq
                        ),
                    })),
                )
                    .into_response();
            }
        }
    }
    Json(serde_json::json!({"reset": true})).into_response()
}
#[derive(serde::Deserialize, Default)]
pub(super) struct ResetAccountQuery {
    #[serde(default)]
    force: bool,
}

/// `POST /accounts/{id}/reset` —— 内网管理:人工救号。清运行时禁用/冷却/失败计数
/// (含 429 节流窗口、RPM 滑动窗口、(账号,模型) 不可用标记;配置层 disabled 不动,
/// 那走 PATCH)。对 Codex `invalid_refresh_token` 在未换凭据时拒绝盲目复活（传 `?force=true` 可显式覆盖）。
pub(super) async fn reset_account(
    State(st): State<Arc<WorkerState>>,
    axum::extract::Path(id): axum::extract::Path<String>,
    axum::extract::Query(query): axum::extract::Query<ResetAccountQuery>,
) -> axum::response::Response {
    // Round3 P1-2：Codex 强置救号（force=true）须先获取 per-account refresh_lock 排空在途刷新/死 RT 落盘，
    // 在锁内先清 `rt_dead_fp` 再解锁调度器并推进 `root_cred_gen`，杜绝“已启用却仍挂死 RT 锁存”的窗口与反写竞态。
    let outcome = if query.force
        && matches!(st.provider.family(), "codex" | "kilo")
        && st.scheduler.account(&id).is_some()
    {
        let lock = st.refresh_lock(&id);
        let _guard = lock.lock().await;
        match st.clear_codex_dead_rt_fp_locked(&id) {
            super::ClearDeadRtOutcome::Cleared => st.scheduler.reset_account_with_force(&id, true),
            super::ClearDeadRtOutcome::CredentialConflict => {
                Err("强制重置清理 rt_dead_fp 时检测到并发凭据冲突，请确认最新凭据后重试".to_owned())
            }
            super::ClearDeadRtOutcome::NotFound => Ok(false),
            super::ClearDeadRtOutcome::PersistFailed(err) => {
                return (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    Json(serde_json::json!({
                        "reset": false,
                        "account_id": id,
                        "error": format!("强制重置清理 rt_dead_fp 落库失败：{err}"),
                    })),
                )
                    .into_response();
            }
        }
    } else {
        st.scheduler.reset_account_with_force(&id, query.force)
    };
    match outcome {
        Ok(true) => {
            // Round3 P1-2 (auth/guard)：解除该账号在 provider 协议守卫中的单号隔离与伴随冷却态，
            // 使 `wham/accounts/check` 导致的单号隔离可按账号粒度人工恢复而不影响全池。
            st.provider.clear_account_protocol_guard(&id);
            // 人工救号 / 原位续签后立即清掉配额缓存与被拒刷新冷却，确保 /health 立刻重算新 7d 授权窗口且不节流后续刷新。
            st.quota_cache.lock().remove(&id);
            st.rejection_refresh_at.lock().remove(&id);
            Json(serde_json::json!({"reset": true, "account_id": id})).into_response()
        }
        Ok(false) => (
            StatusCode::NOT_FOUND,
            Json(serde_json::json!({"reset": false, "account_id": id})),
        )
            .into_response(),
        Err(reason) => (
            StatusCode::CONFLICT,
            Json(serde_json::json!({"reset": false, "account_id": id, "error": reason})),
        )
            .into_response(),
    }
}

/// `POST /accounts/{id}/reset-google-plan` —— 仅重置嵌入式 3P (`google-plan`) 通道的运行态，
/// 清理 3P 冷却/禁用/配额缓存/被拒刷新冷却，绝不碰宿主 AGY 通道的封禁或冷却状态。
pub(super) async fn reset_google_plan_account(
    State(st): State<Arc<WorkerState>>,
    axum::extract::Path(id): axum::extract::Path<String>,
) -> axum::response::Response {
    let Some(tp) = st.third_party_state() else {
        return (
            StatusCode::NOT_FOUND,
            Json(serde_json::json!({"reset": false, "account_id": id})),
        )
            .into_response();
    };
    tp.quota_cache.lock().remove(&id);
    tp.rejection_refresh_at.lock().remove(&id);
    if tp.scheduler.reset_account(&id) {
        Json(serde_json::json!({"reset": true, "account_id": id})).into_response()
    } else {
        (
            StatusCode::NOT_FOUND,
            Json(serde_json::json!({"reset": false, "account_id": id})),
        )
            .into_response()
    }
}

/// router→worker 换码请求体。`proxy`=该号 extra.proxy(None=组默认出口),`code`/`verifier`=PKCE,
/// `state`=上号会话状态(上游换码报文要求带,与官方客户端对齐;老 router 不带时为空串)。
#[derive(serde::Deserialize)]
pub(super) struct OAuthExchangeBody {
    #[serde(default)]
    pub(super) proxy: Option<String>,
    pub(super) code: String,
    pub(super) verifier: String,
    #[serde(default)]
    pub(super) state: String,
}

/// `POST /oauth/exchange` —— **无状态**铸 token:`authorization_code` → token set。
///
/// 走**本 worker 的 egress**(由 `provider.oauth_exchange` 经 `egress_client_for` 选)=该号
/// 将来 refresh/chat 同一出口 IP(铸≠发=关联封号)。router 只把请求扇给目标组(account_group
/// 匹配)的 worker,故出口正确;非 dario provider 默认实现回 BadRequest(400)。
/// 账号此刻尚未入库——纯换码,不碰 scheduler。token 明文只回给同机 router 落库,不进日志。
/// 检查 `Scope::GooglePlan` 持久化号池熔断状态（M2）：
/// 当 Google 合作方客户端已熔断（或状态库不可读）时，在控制面 `/oauth/exchange`、`/refresh`、`/probe`
/// 发起上游请求前 fail-closed 拦截，防止继续用已停用的合作方 OAuth 客户端撞击上游。
fn google_plan_pool_breaker_blocked(st: &WorkerState) -> Option<String> {
    if st.provider.family() != "google-plan" {
        return None;
    }
    if let Some(breaker) = st.breaker.as_ref() {
        return breaker.blocking_message_peek();
    }
    let store = st.store.as_ref()?;
    match pool_breaker::load_stored_for(store, pool_breaker::Scope::GooglePlan) {
        Ok(doc) if doc.is_tripped() => Some("Google AI Ultra 3P 号池已熔断，等待管理员恢复".into()),
        Ok(_) => None,
        Err(_) => Some("Google AI Ultra 3P 熔断状态暂不可读，已暂停控制面操作".into()),
    }
}

pub(super) async fn oauth_exchange(
    State(st): State<Arc<WorkerState>>,
    Json(body): Json<OAuthExchangeBody>,
) -> axum::response::Response {
    // 首次为 AGY 组绑定 3P 账号时（开关已开但尚未懒挂载），按需就地构造嵌入式 3P 通道完成换码。
    let tp_owned = st.third_party_state().or_else(|| {
        if st.provider.family() == "agy" {
            st.ensure_embedded_third_party(&st.scheduler.accounts_snapshot(), false)
        } else {
            None
        }
    });
    let target_st = tp_owned.as_deref().unwrap_or(st.as_ref());
    if let Some(msg) = google_plan_pool_breaker_blocked(target_st) {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(serde_json::json!({
                "type": "error",
                "error": {
                    "type": "overloaded_error",
                    "message": msg,
                    "not_submitted": true,
                },
            })),
        )
            .into_response();
    }
    match target_st
        .provider
        .oauth_exchange(body.proxy.as_deref(), &body.code, &body.verifier, &body.state)
        .await
    {
        Ok(tokens) => Json(tokens).into_response(),
        // 运维端点:换码失败的原因(上游 OAuth 报文)要原样给面板。
        Err(e) => {
            if e.kind == UpstreamErrorKind::GuardBlocked {
                let subject = if target_st.provider.family() == "google-plan" {
                    "google-plan"
                } else {
                    "oauth"
                };
                record_guard_blocked(target_st, subject, &e);
            }
            let code = upstream_status(e.kind);
            (
                code,
                Json(serde_json::json!({
                    "type": "error",
                    "error": {
                        "type": anthropic_error_type(e.kind),
                        "message": e.to_string(),
                        "not_submitted": e.delivery == gw_core::error::RequestDelivery::NotSubmitted,
                    },
                })),
            )
                .into_response()
        }
    }
}

const AGY_CHANNEL_DISABLED_MSG: &str = "AGY channel is disabled or has no AGY credentials";

/// 结合内存调度器与持久化 DB 最新快照复查 AGY 通道是否已禁用，消除等待 `quota_sem` 期间的 TOCTOU 窗口。
pub(super) fn is_agy_disabled_fresh(st: &WorkerState, account: &Account) -> bool {
    if st.provider.family() != "agy" {
        return false;
    }
    if gw_core::account::is_agy_channel_disabled(account) {
        return true;
    }
    if let Some(store) = &st.store {
        if let Ok(Some(row)) = store.get_account(&account.account_id) {
            if let Ok(extra) = serde_json::from_str::<
                std::collections::BTreeMap<String, serde_json::Value>,
            >(&row.extra)
            {
                let db_acc = Account {
                    account_id: row.account_id,
                    provider: row.provider,
                    max_concurrency: row.max_concurrency.max(0) as u32,
                    disabled: row.disabled,
                    created_at: row.created_at,
                    extra,
                };
                if gw_core::account::is_agy_channel_disabled(&db_acc) {
                    return true;
                }
            }
        }
    }
    false
}

fn agy_channel_disabled_response(
    st: &WorkerState,
    account: &Account,
) -> Option<axum::response::Response> {
    if is_agy_disabled_fresh(st, account) {
        Some(
            (
                StatusCode::BAD_REQUEST,
                Json(serde_json::json!({
                    "error": { "message": AGY_CHANNEL_DISABLED_MSG }
                })),
            )
                .into_response(),
        )
    } else {
        None
    }
}

/// `POST /accounts/{id}/refresh` —— 人工**强制刷新该账号 token**(rt→at 换一次)。
///
/// 安全性:这就是后台配额轮询 / 按需刷新本来就在做的 OIDC token 交换,**不是** chat,
/// 不触发风控(见 no-chat-test-on-real-accounts 记忆)。操作者可借此验证 refresh_token
/// 仍可用、或在轮换 rt 后立刻换到新 access_token。
///
/// 仅本组持有该账号的 worker 命中;账号不在本组 → 404(admin 据此向其余 worker 续问)。
/// 上游刷新失败(invalid_grant / 网络 / 5xx)→ 经 `upstream_error_response` 透出错误,
/// admin 层据状态码区分"无人持有(404)"与"持有方刷新失败(502/400)"。
/// Codex 禁用/冲突隔离账号保护：迁移隔离（`disabled=1, codex_proxy_key=NULL`）或手工禁用的
/// Codex 账号可能仍保留与其他启用账号撞车的 `extra.proxy`；在其重新分配独立代理并重新启用前，
/// 严禁通过手工 `/refresh`、`/quota`、`/probe` 发起真实上游请求。
pub(super) fn reject_disabled_codex_manual_op(
    st: &WorkerState,
    account: &gw_core::account::Account,
) -> Option<axum::response::Response> {
    if !matches!(st.provider.family(), "codex" | "kilo") {
        return None;
    }
    let label = if st.provider.family() == "kilo" {
        "Kilo"
    } else {
        "Codex"
    };
    if account.disabled {
        return Some(
            (
                StatusCode::BAD_REQUEST,
                Json(serde_json::json!({
                    "error": {
                        "type": "invalid_request_error",
                        "message": format!(
                            "{label} 账号 `{}` 当前已禁用或因代理冲突隔离，请先分配独立出口代理并重新启用后再执行上游操作",
                            account.account_id
                        ),
                    }
                })),
            )
                .into_response(),
        );
    }
    if st
        .scheduler
        .is_codex_invalid_refresh_token_latched(&account.account_id)
    {
        return Some(
            (
                StatusCode::CONFLICT,
                Json(serde_json::json!({
                    "error": {
                        "type": "invalid_request_error",
                        "message": format!(
                            "{label} 账号 `{}` 的 refresh_token 已永久失效且尚未更换凭据，拒绝再次请求上游；请先更新 refresh_token",
                            account.account_id
                        ),
                    }
                })),
            )
                .into_response(),
        );
    }
    None
}

pub(super) async fn refresh_account(
    State(st): State<Arc<WorkerState>>,
    axum::extract::Path(id): axum::extract::Path<String>,
) -> axum::response::Response {
    let Some(account) = st.scheduler.account(&id) else {
        return (
            StatusCode::NOT_FOUND,
            Json(serde_json::json!({"refreshed": false, "account_id": id})),
        )
            .into_response();
    };
    if let Some(resp) = reject_disabled_codex_manual_op(&st, &account) {
        return resp;
    }
    if let Some(msg) = google_plan_pool_breaker_blocked(&st) {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(serde_json::json!({
                "type": "error",
                "error": {
                    "type": "overloaded_error",
                    "message": msg,
                    "not_submitted": true,
                },
            })),
        )
            .into_response();
    }
    if let Some(resp) = agy_channel_disabled_response(&st, &account) {
        return resp;
    }
    // 开工时快照 suspend 世代:本次刷新可能跑几秒,期间账号若发生状态转换
    // (suspend/复活/恢复),迟到的上报就是旧世代回声,不得改写新状态
    // (对抗审查阻断#7;本路径不走 lease,必须自己快照)。
    let gen = st.scheduler.current_suspend_gen(&id);
    let cred_gen = st.scheduler.credential_gen(&id);
    let at_gen = st.scheduler.at_gen(&id);
    match st.force_refresh(account).await {
        Ok(refreshed) => {
            // 绝不回传 token 明文;只给 expires_at 让操作者确认新 token 的有效期窗口。
            let expires_at = refreshed.extra_str("expires_at").map(|s| s.to_string());
            Json(serde_json::json!({
                "refreshed": true,
                "account_id": id,
                "expires_at": expires_at,
            }))
            .into_response()
        }
        Err(e) => {
            // 反映真实状态(审查 Skeptic#1):与 chat 路径一致地 report_failure——
            // rt 永久失效(TokenInvalid)→ 立即标 invalid_refresh_token 禁用,仪表盘即时
            // 见死号、不再被路由到;transient(网络/5xx)→ 仅计失败数(救号一键清)。
            // 不在此换号/重试(人工动作就是要看这一次结果)。
            if e.kind == UpstreamErrorKind::GuardBlocked {
                record_guard_blocked(&st, &id, &e);
            }
            super::flush_provider_guard_block_notifications(&st);
            // 本地等待超时(刷新还在后台跑)等连带失败不是账号故障,不计入账号健康。
            if !e.collateral_failure {
                st.scheduler.report_failure_with_gens(
                    &id,
                    e.kind,
                    gen,
                    cred_gen,
                    at_gen,
                    &e.to_string().chars().take(300).collect::<String>(),
                );
            }
            // 运维端点:人工点"刷新"就是要看这一次的真实失败原因。
            admin_error_response(&e)
        }
    }
}

/// `POST /accounts/{id}/quota` —— 按需验活:确保 token 有效(必要时刷新,只读 OIDC
/// 交换)→ getUsageLimits 查配额。导入对话框逐账号验活用。**全程只读,绝不发 chat**
/// (见 no-chat-test-on-real-accounts 记忆)。
///
/// 仅本组持有该账号的 worker 命中;不在本组 → 404(admin 据此向其余 worker 续问)。
/// 上游失败 → report_failure(与 refresh 同理:死号立即标禁用,导入即见)+ 透出错误。
/// **人工探针**:钉住指定账号发一次**最小** chat,看上游到底出不出词。
///
/// 为什么需要它:`/quota` 的 `verified:true` 只证明**控制面**凭据活着,`/models` 只证明
/// 目录里有这个模型 —— 两者都不代表数据面能出词。实测过「有额度、有目录,一发 chat
/// 恒 `ModelNotAvailable`」的号。判定一个停用号能不能复活,只有真的收到 delta 才算数。
///
/// 风控约束(见 memory caio-kiro-key-suspend-lesson):`max_tokens=16`、单轮 "hi"、
/// 非流式语义下只读到首个文本 delta 就断流,走该账号自己的出口。**调用方必须串行 + 限速**,
/// 短时高频 chat 验号历史上直接导致过 `TEMPORARILY_SUSPENDED`。
///
/// **不上报账号健康**:这是人工动作,失败不该计入与真实流量共用的失败池/冷却,
/// 否则批量探测会把好号探成 `too_many_failures`(与 `/quota` 的取舍一致)。
pub(super) async fn probe_account(
    State(st): State<Arc<WorkerState>>,
    axum::extract::Path(id): axum::extract::Path<String>,
    axum::extract::Query(q): axum::extract::Query<std::collections::HashMap<String, String>>,
) -> axum::response::Response {
    use futures::StreamExt;

    let default_model = if st.provider.family() == "google-plan" {
        gw_google_plan::models::MODEL_FAMILIES
            .first()
            .map(|f| f.upstream_id)
            .unwrap_or("gemini-4-hydrogen")
    } else if st.provider.family() == "kilo" {
        "gpt-6.3-astra"
    } else {
        "claude-haiku-4.5"
    };
    let model = q
        .get("model")
        .map(|s| s.as_str())
        .filter(|s| !s.is_empty())
        .unwrap_or(default_model)
        .to_string();

    let Some(account) = st.scheduler.account(&id) else {
        return (
            StatusCode::NOT_FOUND,
            Json(serde_json::json!({"replied": false, "account_id": id})),
        )
            .into_response();
    };
    if let Some(resp) = reject_disabled_codex_manual_op(&st, &account) {
        return resp;
    }
    if let Some(msg) = google_plan_pool_breaker_blocked(&st) {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(serde_json::json!({
                "replied": false,
                "account_id": id,
                "model": model,
                "stage": "pool_breaker",
                "error_kind": "PoolBreaker",
                "error": msg,
                "not_submitted": true,
            })),
        )
            .into_response();
    }
    if let Some(resp) = agy_channel_disabled_response(&st, &account) {
        return resp;
    }
    // 与配额探测共用信号量:人工探针不突破既有上游压力边界。
    let _permit = match st.quota_sem.clone().acquire_owned().await {
        Ok(p) => p,
        Err(_) => {
            return (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(serde_json::json!({"replied": false, "account_id": id})),
            )
                .into_response();
        }
    };
    // 等信号量期间账号可能被 /sync 移走或关闭 AGY 通道：拿锁后按最新快照与 DB 复查。
    let Some(account) = st.scheduler.account(&id) else {
        return (
            StatusCode::NOT_FOUND,
            Json(serde_json::json!({"replied": false, "account_id": id})),
        )
            .into_response();
    };
    if let Some(resp) = reject_disabled_codex_manual_op(&st, &account) {
        return resp;
    }
    if let Some(resp) = agy_channel_disabled_response(&st, &account) {
        return resp;
    }

    let account = match st.ensure_credentialed(account).await {
        Ok(a) => a,
        Err(e) => {
            super::flush_provider_guard_block_notifications(&st);
            return Json(serde_json::json!({
                "replied": false, "account_id": id, "model": model,
                "stage": "credential", "error_kind": format!("{:?}", e.kind),
                "error": e.message.clone(),
            }))
            .into_response();
        }
    };
    let account = st.ensure_profile_arn(account).await;

    // Kilo 防风控铁律：禁止对实号发 `"hi"` 短探针 + 首字断流！
    // 改为只读控制面 BYOK 验活（刷新 gateway AT + `GET /api/v1/models` 核验目标模型 `hasUserByokAvailable == true`）。
    if st.provider.family() == "kilo" {
        let started = std::time::Instant::now();
        match st.provider.model_catalog(&account).await {
            Ok(Some(summary)) => {
                super::flush_provider_guard_block_notifications(&st);
                let count = summary
                    .get("byok_openai_count")
                    .and_then(|v| v.as_u64())
                    .unwrap_or(0);
                let supported = st.provider.account_supports_model(&account, &model);
                let replied = count > 0 && supported;
                let (error_kind, error) = if count == 0 {
                    (
                        Some("GuardBlocked".to_owned()),
                        Some("该 Kilo 账号 BYOK 模型目录为空（未绑定或已解绑 ChatGPT 订阅）".to_owned()),
                    )
                } else if !supported {
                    (
                        Some("ModelNotAvailable".to_owned()),
                        Some(format!("该 Kilo 账号 BYOK 目录不包含模型 {model}")),
                    )
                } else {
                    (None, None)
                };
                return Json(serde_json::json!({
                    "replied": replied,
                    "account_id": id,
                    "model": model,
                    "elapsed_ms": started.elapsed().as_millis() as u64,
                    "text": if replied { format!("BYOK verified ({count} models)") } else { String::new() },
                    "error_kind": error_kind,
                    "error": error,
                }))
                .into_response();
            }
            Ok(None) => {
                super::flush_provider_guard_block_notifications(&st);
                return Json(serde_json::json!({
                    "replied": false,
                    "account_id": id,
                    "model": model,
                    "elapsed_ms": started.elapsed().as_millis() as u64,
                    "stage": "catalog",
                    "error_kind": "Other",
                    "error": "未能获取 Kilo BYOK 模型目录",
                }))
                .into_response();
            }
            Err(e) => {
                if e.kind == UpstreamErrorKind::GuardBlocked {
                    record_guard_blocked(&st, &id, &e);
                }
                super::flush_provider_guard_block_notifications(&st);
                return Json(serde_json::json!({
                    "replied": false,
                    "account_id": id,
                    "model": model,
                    "elapsed_ms": started.elapsed().as_millis() as u64,
                    "stage": "catalog",
                    "error_kind": format!("{:?}", e.kind),
                    "error": e.message.clone(),
                }))
                .into_response();
            }
        }
    }

    let req = gw_core::provider::ChatRequest::from_anthropic_body(serde_json::json!({
        "model": model,
        "max_tokens": 16,
        "stream": true,
        "messages": [{"role": "user", "content": "hi"}],
    }));
    let ctx = gw_core::provider::CallCtx {
        account: account.clone(),
        session_id: format!("probe-{id}"),
        cache_key: format!("probe-{id}"),
    };

    let started = std::time::Instant::now();
    // 定频准入:人工探针也是一次真实的上游调用,同样受有效 RPM 上限约束(含暖机)。
    // 达限就如实报"被定频拦住"、绝不硬发 —— 探一个已接近上限的号把它推过阈值,
    // 正是定频闸门要防的事。探针无分组上下文,按 default_rank 口径(低频人工操作,
    // 取舍见 effective_rpm_limit 注释)。
    if !st.scheduler.note_manual_upstream_call(&ctx.account.account_id) {
        return Json(serde_json::json!({
            "replied": false, "account_id": id, "model": model,
            "stage": "rpm_limited",
            "error": "该号已达有效 RPM 上限(含暖机),探针未发出",
        }))
        .into_response();
    }

    let mut text = String::new();
    let mut err: Option<(String, String)> = None;
    if st.provider.native_responses() {
        let probe_body = serde_json::json!({
            "model": model,
            "input": [{
                "type": "message",
                "role": "user",
                "content": [{"type": "input_text", "text": "hi"}],
            }],
            "stream": true,
            "store": false,
        })
        .to_string();
        let mut native_req = match gw_core::provider::NativeRequest::from_responses_body(
            probe_body,
            Vec::new(),
        ) {
            Ok(r) => r,
            Err(e) => {
                return Json(serde_json::json!({
                    "replied": false, "account_id": id, "model": model,
                    "stage": "connect", "error_kind": "BadRequest",
                    "error": format!("原生探针请求构造失败: {e}"),
                }))
                .into_response();
            }
        };
        native_req.request_id = format!("probe-{id}");
        let native_res = match &st.breaker {
            Some(breaker) => match breaker.run(st.provider.chat_native(native_req, &ctx)).await {
                Ok(r) => r,
                Err(_) => Err(gw_core::error::UpstreamError::new(
                    gw_core::error::UpstreamErrorKind::Other,
                    super::pool_breaker::CLIENT_BREAKER_MESSAGE,
                )),
            },
            None => st.provider.chat_native(native_req, &ctx).await,
        };
        let mut stream = match native_res {
            Ok(s) => s,
            Err(e) => {
                return Json(serde_json::json!({
                    "replied": false, "account_id": id, "model": model,
                    "stage": "connect", "error_kind": format!("{:?}", e.kind),
                    "error": e.message.clone(),
                }))
                .into_response();
            }
        };
        let deadline = tokio::time::sleep(std::time::Duration::from_secs(90));
        tokio::pin!(deadline);
        loop {
            tokio::select! {
                _ = &mut deadline => {
                    err = Some(("Timeout".into(), "探针 90s 未收到任何内容".into()));
                    break;
                }
                item = stream.next() => {
                    match item {
                        None => break,
                        Some(Err(e)) => {
                            err = Some((format!("{:?}", e.kind), e.message.clone()));
                            break;
                        }
                        Some(Ok(gw_core::provider::NativeItem::ResponseHeaders(_) | gw_core::provider::NativeItem::Usage(_))) => {}
                        Some(Ok(gw_core::provider::NativeItem::Frame(frame))) => {
                            if let Ok(raw) = std::str::from_utf8(&frame) {
                                for line in raw.lines() {
                                    let Some(data) = line.strip_prefix("data:") else {
                                        continue;
                                    };
                                    let Ok(v) = serde_json::from_str::<serde_json::Value>(data.trim()) else {
                                        continue;
                                    };
                                    if v.get("type").and_then(|t| t.as_str()) == Some("response.output_text.delta") {
                                        if let Some(d) = v.get("delta").and_then(|d| d.as_str()) {
                                            text.push_str(d);
                                        }
                                    }
                                }
                            }
                            if !text.trim().is_empty() {
                                break;
                            }
                        }
                    }
                }
            }
        }
        drop(stream);
    } else {
        let stream = match st.guarded_chat(&req, &ctx).await {
            Ok(s) => s,
            Err(e) => {
                return Json(serde_json::json!({
                    "replied": false, "account_id": id, "model": model,
                    "stage": "connect", "error_kind": format!("{:?}", e.kind),
                    "error": e.message.clone(),
                }))
                .into_response();
            }
        };

        // 收到首个文本 delta 即判定"能出词"并断流 —— 不把 16 个 token 读完,少烧一点是一点。
        let mut stream = stream;
        let deadline = tokio::time::sleep(std::time::Duration::from_secs(90));
        tokio::pin!(deadline);
        loop {
            tokio::select! {
                _ = &mut deadline => {
                    err = Some(("Timeout".into(), "探针 90s 未收到任何内容".into()));
                    break;
                }
                item = stream.next() => {
                    match item {
                        None => break,
                        Some(Err(e)) => {
                            err = Some((format!("{:?}", e.kind), e.message.clone()));
                            break;
                        }
                        Some(Ok(gw_core::provider::StreamItem::Usage(_))) => {}
                        // 探针只认首个文本即断流,掐流信号与探针判定无关,忽略。
                        Some(Ok(
                            gw_core::provider::StreamItem::UpstreamCut
                            | gw_core::provider::StreamItem::UpstreamKeepAlive,
                        )) => {}
                        Some(Ok(gw_core::provider::StreamItem::Sse(ev))) => {
                            if let Some(t) = ev
                                .data
                                .get("delta")
                                .and_then(|d| d.get("text"))
                                .and_then(|t| t.as_str())
                            {
                                text.push_str(t);
                                if !text.trim().is_empty() {
                                    break;
                                }
                            }
                        }
                    }
                }
            }
        }
        drop(stream);
    }

    let replied = !text.trim().is_empty();
    Json(serde_json::json!({
        "replied": replied,
        "account_id": id,
        "model": model,
        "elapsed_ms": started.elapsed().as_millis() as u64,
        // 只回显前 40 字符:够判断"是真回复还是拒答模板",又不至于把内容灌进日志。
        "text": text.chars().take(40).collect::<String>(),
        "error_kind": err.as_ref().map(|(k, _)| k.clone()),
        "error": err.as_ref().map(|(_, m)| m.clone()),
    }))
    .into_response()
}

/// 管理面「验额度」探测失败是否计入账号惩罚(冷却/禁用)。
///
/// **ksk_ 号一律不罚**:这是只读控制面探测,401/403 大量来自区域回落与权限面抖动
/// (实抓 GetProfile 全是 400 或无响应);ksk_ 没有 refresh_token,`InvalidRefreshToken`
/// 那种永久禁用理由本身就不成立。原文照常透给运维,只做展示。
pub(super) fn quota_probe_penalizes(
    family: &str,
    account: &gw_core::account::Account,
    error: &gw_core::error::UpstreamError,
) -> bool {
    if gw_kiro::machine_id::is_api_key_credential(account) {
        tracing::warn!(
            account = %account.account_id,
            kind = ?error.kind,
            "ksk_ 账号的额度探测失败:只透传原文,不停用、不冷却"
        );
        return false;
    }
    let is_agy = family == "agy";
    !error.collateral_failure
        && (error.kind == UpstreamErrorKind::TokenInvalid
            || error.account_issue.is_some()
            || (is_agy && error.kind == UpstreamErrorKind::TemporarilyBlocked))
}

pub(super) async fn quota_account(
    State(st): State<Arc<WorkerState>>,
    axum::extract::Path(id): axum::extract::Path<String>,
) -> axum::response::Response {
    let Some(account) = st.scheduler.account(&id) else {
        return (
            StatusCode::NOT_FOUND,
            Json(serde_json::json!({"verified": false, "account_id": id})),
        )
            .into_response();
    };
    if let Some(resp) = reject_disabled_codex_manual_op(&st, &account) {
        return resp;
    }
    if let Some(resp) = agy_channel_disabled_response(&st, &account) {
        return resp;
    }
    // 与后台轮询/预热同走 quota_sem(审查 Architect#2/Minimalist#1):并发验活
    // 不突破 QUOTA_MAX_CONCURRENCY,不绕开既有上游压力边界。
    let _permit = match st.quota_sem.clone().acquire_owned().await {
        Ok(p) => p,
        Err(_) => {
            return (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(serde_json::json!({"verified": false, "account_id": id})),
            )
                .into_response();
        }
    };
    let Some((account, initial_root_gen, initial_at_gen)) =
        st.scheduler.account_with_cred_gens(&id)
    else {
        return (
            StatusCode::NOT_FOUND,
            Json(serde_json::json!({"verified": false, "account_id": id})),
        )
            .into_response();
    };
    if let Some(resp) = reject_disabled_codex_manual_op(&st, &account) {
        return resp;
    }
    if let Some(resp) = agy_channel_disabled_response(&st, &account) {
        return resp;
    }
    let started = std::time::Instant::now();
    let epoch = super::account_ops::quota_epoch(&id);
    let gen = st.scheduler.current_suspend_gen(&id);
    let mut cred_gen = Some(initial_root_gen);
    let mut at_gen = Some(initial_at_gen);
    match st.try_fetch_quota_with_gens(&id, &mut cred_gen, &mut at_gen).await {
        Ok(q) => {
            // 手动刷新与后台轮询同一口径:额度已恢复就提前解除额度窗口冷却(google-plan 7d / kilo 30d 授权寿命非配额余量)。
            if !matches!(st.provider.family(), "google-plan" | "kilo")
                && q.as_ref().is_some_and(super::quota_has_headroom)
            {
                st.scheduler.lift_quota_window(&id, started);
            }
            // 预检与取数之间账号可能被并发 /sync 移除(审查 Skeptic#3):try_fetch_quota
            // 对"不在本组"也回 Ok(None),与"上游无配额数据"撞语义——复查持有,不在则
            // 404 让 admin 继续问真正的持有方,而非误报 200"无配额"。
            if st.scheduler.account(&id).is_none() {
                return (
                    StatusCode::NOT_FOUND,
                    Json(serde_json::json!({"verified": false, "account_id": id})),
                )
                    .into_response();
            }
            // 写共享配额缓存:表格积分列(/health runtime)立刻反映,且按 TTL
            // 节流后台轮询(刚验过的号本轮 sweep 自动跳过,不产生双倍流量)。
            super::account_ops::store_worker_quota_if_current(&st, &id, epoch, q.clone());
            let quota_share = agy_quota_share(&st, &id, q.as_ref());
            // verified=false + 200:账号可刷新但上游无配额数据(非硬失败,前端显示"—")。
            Json(serde_json::json!({
                "verified": q.is_some(),
                "account_id": id,
                "quota": quota_to_json_with_share(q, quota_share),
            }))
            .into_response()
        }
        Err(e) => {
            // 只读探测失败**只对真死号/明确受限惩罚**:TokenInvalid / account_issue / AGY TemporarilyBlocked
            // → report_failure 进入冷却/禁用;瞬时错误(网络/5xx/429)只透传给前端展示,不计入与 chat 共用的失败池/冷却。
            // 失败也写"尝试时刻"(None),与后台轮询同一节流口径;期间用过重置卡则不写(代际),也不施加过时惩罚。
            let current_acct = st.scheduler.account(&id);
            let stored = !e.collateral_failure
                && super::account_ops::store_worker_quota_if_current(&st, &id, epoch, None);
            let effective_acct = current_acct.as_deref().unwrap_or(&account);
            if stored && quota_probe_penalizes(st.provider.family(), effective_acct, &e) {
                st.scheduler.report_failure_with_gens(
                    &id,
                    e.kind,
                    gen,
                    cred_gen,
                    at_gen,
                    &e.to_string().chars().take(300).collect::<String>(),
                );
                // Round 4 P1-1：传入最新快照（若 try_fetch_quota_manual 途经 RT 轮换 rt1->rt2，确保匹配新 rt2）。
                super::WorkerState::spawn_persist_codex_dead_rt_fp(
                    &st,
                    effective_acct,
                    &e,
                    cred_gen,
                    at_gen,
                );
            }
            // 运维端点:导入对话框要按这段原文区分"死号"与"上游抖动"。
            admin_error_response(&e)
        }
    }
}

/// `POST /accounts/{id}/reset-card`：管理员确认后兑换一次重置卡，成功后回读额度。
pub(super) async fn reset_card_account(
    State(st): State<Arc<WorkerState>>,
    axum::extract::Path(id): axum::extract::Path<String>,
    Json(request): Json<gw_core::provider::ResetCardRequest>,
) -> axum::response::Response {
    if let Err(message) = request.validate() {
        return (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({"error":{"message":message}})),
        )
            .into_response();
    }
    let Some(account) = st.scheduler.account(&id) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let Ok(_permit) = st.quota_sem.clone().acquire_owned().await else {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    };
    let Some(store) = &st.store else {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(serde_json::json!({"error":{"message":"重置卡操作需要可用的持久化数据库"}})),
        )
            .into_response();
    };
    let before = st.quota_cache.lock().get(&id).and_then(|(quota, _)| quota.clone());
    let before = gw_store::ResetCardSnapshot::capture(before.as_ref(), &request.grant_id);
    let operation = match store.begin_reset_card_operation(&id, &request, now_unix(), &before) {
        Ok(operation) => operation,
        Err(error) => {
            tracing::error!("重置卡提交前记录失败: {error}");
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(serde_json::json!({"error":{"message":"未能保存重置卡操作，尚未提交兑换"}})),
            )
                .into_response();
        }
    };
    if operation.is_final() {
        return Json(serde_json::json!({"account_id": id, "result": operation.result}))
            .into_response();
    }
    // 写操作不刷新凭据、不计账号失败、不修改 RPM 或本地限流保护。
    let result = match st.provider.redeem_reset_card(&account, &request).await {
        Ok(result) => result,
        Err(error) => {
            if let Err(record_error) = store.finish_reset_card_operation(
                &id,
                &request.request_id,
                "unconfirmed",
                now_unix(),
                None,
            ) {
                tracing::error!("重置卡未确认结果记录失败: {record_error}");
            }
            return admin_error_response(&error);
        }
    };
    let completed_at = now_unix();
    if let Err(error) = store.finish_reset_card_operation(
        &id,
        &request.request_id,
        &result.result,
        completed_at,
        None,
    ) {
        tracing::error!("重置卡兑换结果记录失败: {error}");
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({"error":{"message":"兑换结果记录未完成，请沿用原请求编号确认"}})),
        )
            .into_response();
    }
    if result.result == "reset" || result.result == "already_used" {
        super::account_ops::invalidate_worker_quota(&st, &id);
        let epoch = super::account_ops::quota_epoch(&id);
        if let Ok(quota) = st.try_fetch_quota(&id).await {
            let after = gw_store::ResetCardSnapshot::capture(quota.as_ref(), &request.grant_id);
            super::account_ops::store_worker_quota_if_current(&st, &id, epoch, quota);
            if let Err(error) =
                store.save_reset_card_after_snapshot(&id, &request.request_id, &after)
            {
                tracing::error!("重置卡回读快照记录失败: {error}");
                return (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    Json(serde_json::json!({"error":{"message":"重置结果已记录，回读快照未保存；请沿用原请求编号确认"}})),
                )
                    .into_response();
            }
        }
    }
    Json(serde_json::json!({"account_id": id, "result": result.result})).into_response()
}

/// `POST /accounts/{id}/on-demand` —— 设置该号的超额(on-demand)额度上限。
///
/// body: `{"limit_usd": 50}`(美元整数);`0` 或 `null` = **关闭**超额。
///
/// ⚠️ 与 `/quota` 不同,这是**写**操作:它改上游账号的计费设置,开启后套餐用尽会产生
/// 真实费用。只由 admin 面板的显式运维动作触发,绝不在任何轮询路径上。
///
/// 成功后**顺带刷新配额缓存**:否则面板要等一个 TTL 才看到新上限,运维会以为没生效。
pub(super) async fn on_demand_account(
    State(st): State<Arc<WorkerState>>,
    axum::extract::Path(id): axum::extract::Path<String>,
    body: Option<Json<serde_json::Value>>,
) -> axum::response::Response {
    if st.scheduler.account(&id).is_none() {
        return (
            StatusCode::NOT_FOUND,
            Json(serde_json::json!({"ok": false, "account_id": id})),
        )
            .into_response();
    }
    if !st.provider.on_demand_supported() {
        return (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({
                "error": {"message": format!("provider {} 不支持超额额度设置", st.provider.family())}
            })),
        )
            .into_response();
    }
    // limit_usd 缺省/null/0 → 关闭超额。负数或超 i32 的值直接拒:上游字段是 i32,
    // 静默截断会把「设 $50」变成别的数字。
    let raw = body
        .as_ref()
        .and_then(|Json(v)| v.get("limit_usd").cloned())
        .unwrap_or(serde_json::Value::Null);
    let limit_usd: Option<u32> = if raw.is_null() {
        None
    } else {
        match raw.as_i64() {
            Some(n) if (0..=i32::MAX as i64).contains(&n) => Some(n as u32),
            _ => {
                return (
                    StatusCode::BAD_REQUEST,
                    Json(serde_json::json!({
                        "error": {"message": "limit_usd 必须是 0..=2147483647 的整数(美元),0 或 null = 关闭超额"}
                    })),
                )
                    .into_response();
            }
        }
    };

    // 与配额查询同走 quota_sem:控制面对上游的并发压力边界只有这一处。
    let _permit = match st.quota_sem.clone().acquire_owned().await {
        Ok(p) => p,
        Err(_) => {
            return (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(serde_json::json!({"ok": false, "account_id": id})),
            )
                .into_response();
        }
    };
    let Some(account) = st.scheduler.account(&id) else {
        return (
            StatusCode::NOT_FOUND,
            Json(serde_json::json!({"ok": false, "account_id": id})),
        )
            .into_response();
    };
    let account = match st.ensure_credentialed(account).await {
        Ok(a) => a,
        Err(e) => {
            super::flush_provider_guard_block_notifications(&st);
            return admin_error_response(&e);
        }
    };
    if let Err(e) = st.provider.set_on_demand_limit(&account, limit_usd).await {
        // 上游拒绝(如未绑支付方式的 failed_precondition)按原文透出:运维要能区分
        // 「我们发错了」和「这号上游不允许」。写操作失败**不计失败池**:它与 chat
        // 可用性无关,一次计费设置被拒不该让号进冷却。
        return admin_error_response(&e);
    }
    // 回读一次(顺带刷新面板缓存)。回读失败不算设置失败:上游已经接受了。
    let quota = match st.try_fetch_quota(&id).await {
        Ok(q) => {
            st.quota_cache
                .lock()
                .insert(id.clone(), (q.clone(), std::time::Instant::now()));
            q
        }
        Err(e) => {
            tracing::debug!(account = %id, "超额设置成功但回读失败: {e}");
            None
        }
    };
    Json(serde_json::json!({
        "ok": true,
        "account_id": id,
        "quota": quota_to_json(quota),
    }))
    .into_response()
}

/// `POST /accounts/{id}/models` —— 用该账号拉一次上游**模型目录**并落库。
///
/// 目的是把 `rateMultiplier`(定价)与逐模型的 thinking 档位表从"代码里写死的印象"
/// 换成"上游当下的事实"。**全程只读**,与 `/quota` 同为控制面 GET,绝不发 chat
/// (见 no-chat-test-on-real-accounts 记忆)。
///
/// 仅本 worker 持有该账号时命中;不持有 → 404(admin 据此向其余 worker 续问)。
/// 与配额查询共用 `quota_sem`,不额外突破对上游的并发压力边界。
///
/// 目录是**全局**事实(不随账号变),所以落 `settings` 表单键覆盖;`fetched_by`
/// 记下是哪个号拉的,便于回溯不同订阅档位看到的模型集差异。
pub(super) async fn models_account(
    State(st): State<Arc<WorkerState>>,
    axum::extract::Path(id): axum::extract::Path<String>,
) -> axum::response::Response {
    // 预检只为快速 404 与 AGY 停用拦截,**不能**拿这里的副本去刷新 —— 见下方等锁后的复查。
    let Some(account) = st.scheduler.account(&id) else {
        return (
            StatusCode::NOT_FOUND,
            Json(serde_json::json!({"fetched": false, "account_id": id})),
        )
            .into_response();
    };
    if let Some(resp) = agy_channel_disabled_response(&st, &account) {
        return resp;
    }
    if let Some(resp) = reject_disabled_codex_manual_op(&st, &account) {
        return resp;
    }
    let _permit = match st.quota_sem.clone().acquire_owned().await {
        Ok(p) => p,
        Err(_) => {
            return (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(serde_json::json!({"fetched": false, "account_id": id})),
            )
                .into_response();
        }
    };
    // ⚠️ 等信号量期间账号可能被 `/sync` 移走、由**另一个 worker 接管**，或 AGY 通道被关闭。
    // 拿到 permit 之后重新取并复查，取不到就交还给真正的持有方。
    let Some(account) = st.scheduler.account(&id) else {
        return (
            StatusCode::NOT_FOUND,
            Json(serde_json::json!({"fetched": false, "account_id": id})),
        )
            .into_response();
    };
    if let Some(resp) = agy_channel_disabled_response(&st, &account) {
        return resp;
    }
    if let Some(resp) = reject_disabled_codex_manual_op(&st, &account) {
        return resp;
    }
    let account = match st.ensure_credentialed(account).await {
        Ok(a) => a,
        Err(e) => {
            super::flush_provider_guard_block_notifications(&st);
            return admin_error_response(&e);
        }
    };
    // 企业/IdC 号的控制面调用同样要求 profileArn,缺则先发现+持久化(与配额路径同款)。
    let account = st.ensure_profile_arn(account).await;
    match st.provider.model_catalog(&account).await {
        Ok(Some(catalog)) => {
            super::flush_provider_guard_block_notifications(&st);
            // 空目录**绝不落库**:上游/代理以 200 返回 `{}`、或字段名变更导致解析出空数组时,
            // 若照写会把上一份好快照(19 个模型 + 倍率)冲掉,而调用方还看到 persisted:true。
            // 宁可保留旧快照并如实说明没写。
            let model_count = catalog
                .get("models")
                .and_then(|m| m.as_array())
                .map(|a| a.len())
                .unwrap_or(0);
            // `KEY_MODEL_CATALOG` 是 Kiro 全局目录（含 effort_drift 校验）；非 Kiro 渠道（如 Kilo）只透出不覆写该键。
            let persisted = if st.provider.family() != "kiro" {
                false
            } else {
                match (&st.store, serde_json::to_string(&catalog)) {
                    _ if model_count == 0 => {
                        tracing::warn!("模型目录为空，拒绝落库以保护既有快照");
                        false
                    }
                    (Some(store), Ok(json)) => {
                        match store.upsert_kv(gw_store::SqliteStore::KEY_MODEL_CATALOG, &json) {
                            Ok(()) => true,
                            Err(e) => {
                                // 落库失败不算整个请求失败:目录本身已经拿到,先透出给调用方,
                                // 免得一次 DB 抖动就白打一次上游。
                                tracing::warn!("模型目录落库失败: {e}");
                                false
                            }
                        }
                    }
                    // 无库 = 降级模式(账号只来自 yaml 快照),此时只透出不落库。
                    _ => false,
                }
            };
            Json(serde_json::json!({
                "fetched": true,
                "persisted": persisted,
                "model_count": model_count,
                "account_id": id,
                "catalog": catalog,
            }))
            .into_response()
        }
        // provider 不支持(如 dario)——不是错误,如实说明。
        Ok(None) => Json(serde_json::json!({
            "fetched": false,
            "persisted": false,
            "account_id": id,
            "reason": "该 provider 不提供模型目录",
        }))
        .into_response(),
        Err(e) => {
            if e.kind == UpstreamErrorKind::GuardBlocked {
                super::record_guard_blocked(&st, &id, &e);
            }
            super::flush_provider_guard_block_notifications(&st);
            // ⚠️ **绝不 report_failure。** 配额路径那样做是因为它兼职"导入验活",要让死号
            // 立刻现形;而本端点只是拉一份**全局**目录,与"这个号好不好"无关。
            //
            // 若照抄配额的惩罚逻辑,会有一条报废健康账号的路:导入的号没有 `expires_at`,
            // `has_fresh_token` 误判 token 新鲜 → 不预刷 → 目录调用 401 → 按 TokenInvalid
            // 永久标 invalid_refresh_token。配额路径为此专门做了"强刷 + 强制发现 profileArn
            // 再重试一次"的兜底(见 try_fetch_quota),本路径没有,也不该为此把那套复制过来 ——
            // 一个管理员手点的目录刷新,失败就如实报错,不该有任何禁号副作用。
            admin_error_response(&e)
        }
    }
}

/// `GET /accounts/{id}/models/local` —— 该号的模型可用清单(**纯本地,绝不打上游**):
/// provider 静态目录 × (档位静态支持 `account_supports_model` − 已学 INVALID_MODEL_ID
/// 标记)。面板「查看模型」按钮的数据源。
///
/// 「可用」口径是**本地认知**:未观察到拒绝 ≠ 上游保证(半死号要真发一次才知道,
/// 上游真相用 `POST /accounts/{id}/models` 拉目录 + `/probe` 验)。本端点零风险,
/// 随便点。仅本 worker 持有该账号时命中;不持有 → 404(admin 据此向其余 worker 续问)。
pub(super) async fn models_local(
    State(st): State<Arc<WorkerState>>,
    axum::extract::Path(id): axum::extract::Path<String>,
) -> axum::response::Response {
    let Some(account) = st.scheduler.account(&id) else {
        return (
            StatusCode::NOT_FOUND,
            Json(serde_json::json!({"account_id": id})),
        )
            .into_response();
    };
    let mut catalog = match st.provider.list_models().await {
        Ok(c) => c,
        Err(e) => return admin_error_response(&e),
    };
    let agy_channel_enabled = !(st.provider.family() == "agy"
        && gw_core::account::is_agy_channel_disabled(&account));
    let tp_active = st
        .third_party_state()
        .filter(|_| st.third_party_policy.read().enabled)
        .filter(|_| gw_core::account::is_google_plan_enabled(&account))
        .and_then(|tp| {
            tp.scheduler
                .account(&id)
                .filter(|tp_acc| tp.provider.account_routable(tp_acc))
                .map(|tp_acc| (tp, tp_acc))
        });
    if let Some((tp, _)) = &tp_active {
        if let Ok(tp_catalog) = tp.provider.list_models().await {
            let mut seen: std::collections::HashSet<String> =
                catalog.iter().map(|m| m.id.clone()).collect();
            for m in tp_catalog {
                if seen.insert(m.id.clone()) {
                    catalog.push(m);
                }
            }
        }
    }
    let marks = st.scheduler.model_marks_for(&id);
    let tp_marks = tp_active
        .as_ref()
        .map(|(tp, _)| tp.scheduler.model_marks_for(&id))
        .unwrap_or_default();
    let tp_lane_blocked = tp_active.as_ref().is_some_and(|(tp, _)| {
        let breaker_tripped = tp.breaker.as_ref().is_some_and(|b| b.is_blocking());
        let guard_tripped = tp
            .provider
            .feature_config_health()
            .as_ref()
            .and_then(|v| v.get("tripped"))
            .and_then(|v| v.as_bool())
            == Some(true);
        breaker_tripped || guard_tripped
    });
    let tp_account_available = tp_active
        .as_ref()
        .is_some_and(|(tp, _)| !account.disabled && !tp.scheduler.is_disabled(&id));
    let mut in_catalog: std::collections::HashSet<&str> = std::collections::HashSet::new();
    let models: Vec<serde_json::Value> = catalog
        .iter()
        .map(|m| {
            in_catalog.insert(m.id.as_str());
            let host_supported =
                agy_channel_enabled && st.provider.account_supports_model(&account, &m.id);
            // 走调度器的匹配(含额度池的前缀标记,如 `claude-*`),与选号时跳过谁同一口径。
            let host_mark = st.scheduler.model_mark_remaining_secs(&id, &m.id);
            let host_available = host_supported && host_mark.is_none();

            let (tp_supported, tp_mark, tp_available) = match &tp_active {
                Some((tp, tp_acc)) => {
                    let s = tp.provider.account_supports_model(tp_acc, &m.id);
                    let mk = tp.scheduler.model_mark_remaining_secs(&id, &m.id);
                    (
                        s,
                        mk,
                        s && mk.is_none() && !tp_lane_blocked && tp_account_available,
                    )
                }
                None => (false, None, false),
            };

            let supported = host_supported || tp_supported;
            let available = host_available || tp_available;
            let mark = if available {
                None
            } else {
                match (host_supported, tp_supported) {
                    (true, true) => match (host_mark, tp_mark) {
                        (Some(a), Some(b)) => Some(a.min(b)),
                        (a, b) => a.or(b),
                    },
                    (true, false) => host_mark,
                    (false, true) => tp_mark,
                    (false, false) => match (agy_channel_enabled, host_mark, tp_mark) {
                        (true, Some(a), Some(b)) => Some(a.min(b)),
                        (true, a, b) => a.or(b),
                        (false, _, b) => b,
                    },
                }
            };
            serde_json::json!({
                "id": m.id,
                "display_name": m.display_name,
                "supported": supported,
                "mark_remaining_secs": mark,
                "available": available,
            })
        })
        .collect();
    // 目录外的标记(上游新模型/请求变体名打不中目录行)单独透出,不悄悄丢掉。
    // 额度池的前缀标记(`claude-*`)也在这里:它不是目录里的某一行,带 `prefix` / `quota`
    // 让调用方分得清「一组模型的额度用完」和「一个目录外的模型名」。
    let mut off_marks: std::collections::BTreeMap<String, (u64, bool, bool, bool)> =
        std::collections::BTreeMap::new();
    if agy_channel_enabled {
        for m in &marks {
            if m.prefix || !in_catalog.contains(m.model.as_str()) {
                off_marks.insert(
                    m.model.clone(),
                    (m.remaining_secs, m.quota, m.transient, m.prefix),
                );
            }
        }
    }
    for m in &tp_marks {
        if m.prefix || !in_catalog.contains(m.model.as_str()) {
            off_marks
                .entry(m.model.clone())
                .and_modify(|(secs, quota, transient, prefix)| {
                    *secs = (*secs).min(m.remaining_secs);
                    *quota |= m.quota;
                    *transient |= m.transient;
                    *prefix |= m.prefix;
                })
                .or_insert((m.remaining_secs, m.quota, m.transient, m.prefix));
        }
    }
    let off_catalog_marks: Vec<serde_json::Value> = off_marks
        .into_iter()
        .map(|(model, (remaining_secs, quota, transient, prefix))| {
            serde_json::json!({
                "model": model,
                "remaining_secs": remaining_secs,
                "quota": quota,
                "transient": transient,
                "prefix": prefix,
            })
        })
        .collect();
    Json(serde_json::json!({
        "account_id": id,
        "models": models,
        "off_catalog_marks": off_catalog_marks,
    }))
    .into_response()
}
/// admin 导入账号后主动捅一下,消除"导入后 30s 内按号操作报无人持有"的窗口。
/// 无库(降级模式)/读库失败 → 503,调用方按 best-effort 忽略。
pub(super) async fn sync_now(State(st): State<Arc<WorkerState>>) -> axum::response::Response {
    match st.sync_accounts_from_db().await {
        Some((added, removed)) => {
            Json(serde_json::json!({
                "synced": true,
                "added": added,
                "removed": removed,
            }))
            .into_response()
        }
        None => (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(serde_json::json!({"synced": false})),
        )
            .into_response(),
    }
}

/// `GET /v1/models` —— 暴露 provider 的模型目录(Anthropic 线缆格式)。
/// provider 一处实现 `list_models`,框架在此映射成对外响应(写一次,各 provider 共享)。
pub(super) async fn models(State(st): State<Arc<WorkerState>>) -> axum::response::Response {
    // created_at 占位:Kiro 不提供每模型创建时间(见 kiro-model-versioning 记忆),
    // 但 Anthropic /v1/models 条目带 created_at,严格类型客户端会校验——给个固定占位值
    // 以保证兼容(非真实日期,仅占位)。
    const MODEL_CREATED_AT: &str = "2025-01-01T00:00:00Z";
    // OpenAI 形状用的 unix 秒占位(与上面那个 ISO 串同一个时刻,只是另一种编码)。
    const MODEL_CREATED_UNIX: i64 = 1_735_689_600;
    // OpenAI 字段**只在开了 OpenAI 入口的 worker 上**追加。
    //
    // 这是个共享端点:kiro / dario / claude-subprocess 也走它。给所有家族无条件加字段
    // 就是为了迁就一种协议去改另一种协议的共享响应 —— 按 JSON Schema 严校验的客户端、
    // 或对响应体做快照/哈希的代理都会看到不兼容变化(对抗评审 Architect#2)。
    // 只有 cursor 的客户端会说 OpenAI,也只有它需要这几个键。
    let openai_shape = st.provider.openai_wire();
    match st.provider.list_models().await {
        Ok(list) => {
            // 按本 worker 持有的账号裁目录(如 cursor 纯 bot 池),见 Provider::models_for_accounts。
            let list = st.provider.models_for_accounts(list, &st.scheduler.accounts_snapshot());
            let data: Vec<serde_json::Value> = list
                .iter()
                .map(|m| {
                    let mut item = serde_json::json!({
                        "type": "model",
                        "id": m.id,
                        "display_name": m.display_name.clone().unwrap_or_else(|| m.id.clone()),
                        "created_at": MODEL_CREATED_AT,
                    });
                    if openai_shape {
                        if let Some(o) = item.as_object_mut() {
                            o.insert("object".into(), serde_json::json!("model"));
                            o.insert("created".into(), serde_json::json!(MODEL_CREATED_UNIX));
                            let owner = if st.provider.family() == "kilo" {
                                "openai"
                            } else {
                                st.provider.family()
                            };
                            o.insert("owned_by".into(), serde_json::json!(owner));
                        }
                    }
                    item
                })
                .collect();
            let first = list.first().map(|m| m.id.clone());
            let last = list.last().map(|m| m.id.clone());
            let mut body = serde_json::json!({
                "data": data,
                "has_more": false,
                "first_id": first,
                "last_id": last,
            });
            if openai_shape {
                if let Some(o) = body.as_object_mut() {
                    o.insert("object".into(), serde_json::json!("list"));
                }
            }
            Json(body).into_response()
        }
        Err(e) => {
            // 目录当前是本地生成、恒 Ok;一旦改成真实上游查询,原文只剩这一条日志路。
            tracing::warn!(kind = ?e.kind, "模型目录获取失败: {e}");
            upstream_error_response(&e)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gw_core::account::Account;
    use gw_core::error::{UpstreamError, UpstreamErrorKind};

    fn account(extra: serde_json::Value) -> Account {
        Account {
            account_id: "probe-test".into(),
            provider: "kiro".into(),
            max_concurrency: 1,
            disabled: false,
            created_at: 0,
            extra: extra.as_object().unwrap().clone().into_iter().collect(),
        }
    }

    /// 管理面「验额度」探测路径:ksk_ 号遇到 TokenInvalid 也**不得**停用。
    #[test]
    fn ksk账号的额度探测失败不计入惩罚() {
        let ksk = account(serde_json::json!({"kiro_api_key": "ksk_test"}));
        let token_invalid = UpstreamError::new(UpstreamErrorKind::TokenInvalid, "401");
        assert!(!quota_probe_penalizes("kiro", &ksk, &token_invalid));
        let with_issue = UpstreamError::new(UpstreamErrorKind::Other, "boom")
            .with_account_issue(gw_core::error::AccountIssue::CredentialInvalid);
        assert!(!quota_probe_penalizes("kiro", &ksk, &with_issue));
        // 对照:非 ksk_ 的 OAuth 号仍按原口径罚。
        let oauth = account(serde_json::json!({"refresh_token": "rt"}));
        assert!(quota_probe_penalizes("kiro", &oauth, &token_invalid));
        // 对照:非 ksk_ 的网络抖动仍不罚。
        let network = UpstreamError::new(UpstreamErrorKind::Network, "timeout");
        assert!(!quota_probe_penalizes("kiro", &oauth, &network));
    }
}
