//! Google AI Ultra 3P（独立 & AGY 内置双通道）管理面专用校验、导入解析、worker 探测与运行态重置。
//!
//! 从 `admin/accounts.rs` 拆出以保持通用账号管理代码可读性，并集中维护 3P 凭据边界与输入校验。

use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::IntoResponse;
use axum::Json;

use super::accounts::{api_error, validate_account_id};
use super::{validate_proxy_url, AdminState};

/// 单次 Google Ultra 3P JSON 导入上限（避免单请求解码海量 ES256 PKCS#8 私钥触发 CPU DoS）。
pub(super) const MAX_GOOGLE_PLAN_IMPORT_ITEMS: usize = 500;

/// Google Ultra 3P 导入项允许的 `max_concurrency` 上限。
const MAX_GOOGLE_PLAN_CONCURRENCY: i64 = 64;

pub(super) const GP_BINDING_CHANGED_CONFLICT_MSG: &str =
    "该账号的 3P 绑定状态已变更（已解绑或已由其他会话更新），请重新发起";

pub(super) struct WorkerProbeInfo {
    pub(super) provider: Option<String>,
    pub(super) capabilities: Vec<String>,
    pub(super) capabilities_present: bool,
    pub(super) google_plan_control: Option<bool>,
}

impl WorkerProbeInfo {
    pub(super) fn has_capability(&self, cap: &str) -> bool {
        self.capabilities.iter().any(|c| c == cap)
    }
}

/// 探测单个 worker 的 provider / capabilities / google_plan_control：
/// 优先请求轻量 `/settings-sync`（避免触发 AGY `/health` 侧重操作），
/// 若老版 worker 的 `/settings-sync` 缺失 `provider` 或 `capabilities`（或未挂载），再回落 `/health`。
pub(super) async fn probe_worker_info(
    st: &AdminState,
    w: &gw_core::config::WorkerConfig,
) -> Option<WorkerProbeInfo> {
    let mut info = WorkerProbeInfo {
        provider: None,
        capabilities: Vec::new(),
        capabilities_present: false,
        google_plan_control: None,
    };
    let mut any_ok = false;

    let sync_url = format!("http://{}/settings-sync", w.listen);
    if let Ok(resp) = st.http.get(&sync_url).send().await {
        if resp.status().is_success() {
            if let Ok(j) = resp.json::<serde_json::Value>().await {
                any_ok = true;
                info.provider = j
                    .get("provider")
                    .and_then(|v| v.as_str())
                    .map(str::to_string);
                if let Some(arr) = j.get("capabilities").and_then(|v| v.as_array()) {
                    info.capabilities_present = true;
                    info.capabilities = arr
                        .iter()
                        .filter_map(|v| v.as_str().map(str::to_string))
                        .collect();
                }
                info.google_plan_control =
                    j.get("google_plan_control").and_then(|v| v.as_bool());
                if info.provider.is_some() && info.capabilities_present {
                    return Some(info);
                }
            }
        }
    }

    let health_url = format!("http://{}/health", w.listen);
    if let Ok(resp) = st.http.get(&health_url).send().await {
        if resp.status().is_success() {
            if let Ok(j) = resp.json::<serde_json::Value>().await {
                any_ok = true;
                if info.provider.is_none() {
                    info.provider = j
                        .get("provider")
                        .and_then(|v| v.as_str())
                        .map(str::to_string);
                }
                if !info.capabilities_present {
                    if let Some(arr) = j.get("capabilities").and_then(|v| v.as_array()) {
                        info.capabilities_present = true;
                        info.capabilities = arr
                            .iter()
                            .filter_map(|v| v.as_str().map(str::to_string))
                            .collect();
                    }
                }
                if info.google_plan_control.is_none() {
                    info.google_plan_control =
                        j.get("google_plan_control").and_then(|v| v.as_bool());
                }
            }
        }
    }

    any_ok.then_some(info)
}

/// 当目标 AGY 分组配置了 worker 时，校验在线 worker 均已声明 `google_plan_embedded` 能力
///（先查轻量 `/settings-sync`，缺失 `capabilities` 时回落 `/health`）。
/// H5 fail-closed：若 `group_workers` 非空但全部离线/超时，返回 502 拒绝放行；
/// 仅当分组未配置任何 worker（纯 DB / 单测模式）时保持放行。
pub(super) async fn require_agy_group_google_plan_embedded(
    st: &AdminState,
    group: &str,
    require_agy_provider: bool,
) -> Result<(), axum::response::Response> {
    if group.is_empty() {
        return Ok(());
    }
    let group_workers: Vec<&gw_core::config::WorkerConfig> =
        st.workers.iter().filter(|w| w.account_group == group).collect();
    if group_workers.is_empty() {
        return Ok(());
    }
    let probes = group_workers.iter().map(|w| probe_worker_info(st, w));
    let results = futures::future::join_all(probes).await;
    let online: Vec<WorkerProbeInfo> = results.into_iter().flatten().collect();
    if online.is_empty() {
        return Err(api_error(
            StatusCode::BAD_GATEWAY,
            "目标分组配置的 worker 均不可达，无法验证内置第三方(google_plan_embedded)能力，已 fail-closed 拒绝操作",
        ));
    }
    for info in online {
        match info.provider.as_deref() {
            Some(p) => {
                if require_agy_provider && p != "agy" {
                    return Err(api_error(
                        StatusCode::BAD_REQUEST,
                        "Google Ultra 3P 凭据必须导入到 AGY 分组",
                    ));
                }
                if p == "agy" && !info.has_capability("google_plan_embedded") {
                    return Err(api_error(
                        StatusCode::BAD_REQUEST,
                        "该组 AGY worker 未启用内置第三方(google_plan_embedded)能力，请先升级 worker-agy",
                    ));
                }
            }
            None => {
                // P2-M12: 探活响应缺少 provider 视为未验证，绝不静默放行。
                return Err(api_error(
                    StatusCode::BAD_GATEWAY,
                    "目标分组在线 worker 探活响应缺少 provider 字段，无法验证内置第三方(google_plan_embedded)能力，已 fail-closed 拒绝操作",
                ));
            }
        }
    }
    Ok(())
}

pub(super) fn has_embedded_gp_extra_keys(map: &serde_json::Map<String, serde_json::Value>) -> bool {
    map.keys()
        .any(|k| k == "agy_disabled" || k.starts_with(gw_core::account::GOOGLE_PLAN_EXTRA_PREFIX))
}

pub(super) fn validate_gp_dpop_key(raw: &str) -> Result<(), String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("dpop_key 不能为空（需要 base64 PKCS#8 ES256 私钥）".to_string());
    }
    gw_google_plan::dpop::DpopKey::from_pkcs8_b64(trimmed)
        .map(|_| ())
        .map_err(|e| format!("dpop_key 格式无效（需要 base64 PKCS#8 ES256 私钥）: {e}"))
}

pub(super) fn map_has_nonempty_str(
    map: Option<&serde_json::Map<String, serde_json::Value>>,
    key: &str,
) -> bool {
    map.and_then(|m| m.get(key))
        .and_then(|v| v.as_str())
        .map(str::trim)
        .is_some_and(|s| !s.is_empty())
}

pub(super) fn validate_standalone_google_plan_extra(
    effective: &serde_json::Map<String, serde_json::Value>,
    incoming: Option<&serde_json::Map<String, serde_json::Value>>,
    existing: Option<&serde_json::Map<String, serde_json::Value>>,
    require_creds: bool,
    allow_credential_drop: bool,
) -> Result<(), String> {
    if require_creds {
        let rt = effective
            .get("refresh_token")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .unwrap_or("");
        if rt.is_empty() || rt.starts_with("***") {
            return Err("google-plan 账号缺少有效的 refresh_token（新建时禁止掩码占位 ***）".to_string());
        }
        let dk = effective
            .get("dpop_key")
            .and_then(|v| v.as_str())
            .unwrap_or("");
        validate_gp_dpop_key(dk)?;
    } else if let Some(inc) = incoming {
        // P2-M13: 独立 google-plan 的 merge/replace PATCH 均不得静默清空 dpop_key/refresh_token，
        // 也不得在库内无既有凭据时接受 "***" 掩码占位。
        if let Some(v) = inc.get("dpop_key") {
            if v.is_null() {
                if !allow_credential_drop {
                    return Err(
                        "不可清空 google-plan 账号的 dpop_key；确需清空请显式传 allow_credential_drop: true"
                            .to_string(),
                    );
                }
            } else {
                let Some(s) = v.as_str() else {
                    return Err("dpop_key 必须为字符串".to_string());
                };
                let trimmed = s.trim();
                if trimmed.is_empty() {
                    if !allow_credential_drop {
                        return Err(
                            "不可清空 google-plan 账号的 dpop_key；确需清空请显式传 allow_credential_drop: true"
                                .to_string(),
                        );
                    }
                } else if trimmed.starts_with("***") {
                    if !map_has_nonempty_str(existing, "dpop_key") {
                        return Err("当前账号无既有 dpop_key，禁止传入掩码占位 ***".to_string());
                    }
                } else {
                    validate_gp_dpop_key(trimmed)?;
                }
            }
        }
        if let Some(v) = inc.get("refresh_token") {
            if v.is_null() {
                if !allow_credential_drop {
                    return Err(
                        "不可清空 google-plan 账号的 refresh_token；确需清空请显式传 allow_credential_drop: true"
                            .to_string(),
                    );
                }
            } else {
                let Some(s) = v.as_str() else {
                    return Err("refresh_token 必须为字符串".to_string());
                };
                let trimmed = s.trim();
                if trimmed.is_empty() {
                    if !allow_credential_drop {
                        return Err(
                            "不可清空 google-plan 账号的 refresh_token；确需清空请显式传 allow_credential_drop: true"
                                .to_string(),
                        );
                    }
                } else if trimmed.starts_with("***")
                    && !map_has_nonempty_str(existing, "refresh_token")
                {
                    return Err("当前账号无既有 refresh_token，禁止传入掩码占位 ***".to_string());
                }
            }
        }
    }
    if let Some(v) = effective.get("client_profile") {
        if !v.is_null() {
            let Some(s) = v.as_str() else {
                return Err("client_profile 必须为字符串".to_string());
            };
            gw_google_plan::profile::ClientProfile::try_by_name(Some(s))?;
        }
    }
    Ok(())
}

/// 统一校验 AGY 账号的内置 3P (`google_plan_*` / `agy_disabled`) 字段、成对凭据、`dpop_key` 格式、
/// `client_profile` 白名单与 H2 双轨出口代理对齐（`create_account` 与 `update_account` 共用）。
pub(super) fn validate_agy_embedded_gp_fields(
    effective: &serde_json::Map<String, serde_json::Value>,
    incoming: Option<&serde_json::Map<String, serde_json::Value>>,
    existing: Option<&serde_json::Map<String, serde_json::Value>>,
    check_proxy_alignment: bool,
) -> Result<(), String> {
    let check_map = incoming.unwrap_or(effective);
    for bool_key in ["google_plan_enabled", "agy_disabled"] {
        if let Some(v) = check_map.get(bool_key) {
            if !v.is_null() && v.as_bool().is_none() {
                return Err(format!("{bool_key} 须为布尔值(true/false)或 null"));
            }
        }
    }
    if let Some(v) = check_map.get("google_plan_priority") {
        if !v.is_null() {
            let Some(s) = v.as_str() else {
                return Err("google_plan_priority 须为字符串或 null".to_string());
            };
            gw_core::account::ThirdPartyPriority::parse(s).map_err(str::to_string)?;
        }
    }
    if let Some(v) = check_map.get("google_plan_client_profile") {
        if !v.is_null() {
            let Some(s) = v.as_str() else {
                return Err("google_plan_client_profile 须为字符串或 null".to_string());
            };
            gw_google_plan::profile::ClientProfile::try_by_name(Some(s))?;
        }
    }
    let touches_gp_creds = incoming.is_some_and(|m| {
        m.contains_key("google_plan_refresh_token") || m.contains_key("google_plan_dpop_key")
    });
    if touches_gp_creds {
        let rt_ok = effective
            .get("google_plan_refresh_token")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .is_some_and(|s| !s.is_empty());
        let dk_ok = effective
            .get("google_plan_dpop_key")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .is_some_and(|s| !s.is_empty());
        if rt_ok != dk_ok {
            return Err(
                "google_plan_refresh_token 与 google_plan_dpop_key 必须成对提供（缺一不可）"
                    .to_string(),
            );
        }
        // P2-M13: 仅当库内已存在对应凭据（PATCH 场景）时才允许 "***" 掩码哨兵，create_account 或首次绑定一律拒绝。
        if let Some(rt_val) = incoming.and_then(|m| m.get("google_plan_refresh_token")) {
            if !rt_val.is_null() {
                let Some(s) = rt_val.as_str() else {
                    return Err("google_plan_refresh_token 必须为字符串或 null".to_string());
                };
                if s.trim().starts_with("***")
                    && !map_has_nonempty_str(existing, "google_plan_refresh_token")
                {
                    return Err(
                        "新建或未绑定 3P 凭据的账号禁止在 google_plan_refresh_token 传入掩码占位 ***"
                            .to_string(),
                    );
                }
            }
        }
        if let Some(dk_val) = incoming.and_then(|m| m.get("google_plan_dpop_key")) {
            if !dk_val.is_null() {
                let Some(s) = dk_val.as_str() else {
                    return Err("google_plan_dpop_key 必须为字符串或 null".to_string());
                };
                let trimmed = s.trim();
                if !trimmed.is_empty() {
                    if trimmed.starts_with("***") {
                        if !map_has_nonempty_str(existing, "google_plan_dpop_key") {
                            return Err(
                                "新建或未绑定 3P 凭据的账号禁止在 google_plan_dpop_key 传入掩码占位 ***"
                                    .to_string(),
                            );
                        }
                    } else {
                        validate_gp_dpop_key(trimmed)?;
                    }
                }
            }
        }
    }
    if check_proxy_alignment {
        let agy_channel_disabled = effective
            .get("agy_disabled")
            .and_then(|v| v.as_bool())
            == Some(true)
            || effective
                .get("refresh_token")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .unwrap_or("")
                .is_empty();
        let host_proxy = effective.get("proxy").and_then(|v| v.as_str());
        let gp_proxy = effective.get("google_plan_proxy").and_then(|v| v.as_str());
        gw_core::account::validate_google_plan_proxy_alignment(
            agy_channel_disabled,
            host_proxy,
            gp_proxy,
        )
        .map_err(str::to_string)?;
    }
    Ok(())
}

pub(super) fn extra_agy_channel_disabled(extra: &serde_json::Value) -> bool {
    extra.get("agy_disabled").and_then(|v| v.as_bool()) == Some(true)
        || extra
            .get("refresh_token")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .unwrap_or("")
            .is_empty()
}

/// 读取 AGY 账号内置 3P 通道的有效出口代理（与 `gw_core::account::effective_google_plan_proxy` 及
/// `gw_store::extra_map_effective_google_plan_proxy` 完全一致，H2）：
/// - AGY 主通道关闭/无主凭据：`google_plan_proxy` 优先，回落宿主 `proxy`；
/// - AGY 主通道活跃：强制对齐宿主 `proxy`。
pub(super) fn effective_google_plan_proxy(extra: &serde_json::Value) -> Option<String> {
    let host = extra
        .get("proxy")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty());
    if extra_agy_channel_disabled(extra) {
        extra
            .get("google_plan_proxy")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .or(host)
            .map(str::to_string)
    } else {
        host.map(str::to_string)
    }
}

pub(super) fn extra_google_plan_rev(extra: &serde_json::Value) -> Option<String> {
    extra
        .get(gw_core::account::GOOGLE_PLAN_REV_KEY)
        .and_then(|v| {
            v.as_str()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .or_else(|| v.as_i64().map(|n| n.to_string()))
        })
}

pub(super) fn extra_has_google_plan_binding(extra: &serde_json::Value) -> bool {
    let rt_ok = extra
        .get("google_plan_refresh_token")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .is_some_and(|s| !s.is_empty());
    let dpop_ok = extra
        .get("google_plan_dpop_key")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .is_some_and(|s| !s.is_empty());
    rt_ok && dpop_ok
}

pub(super) struct ParsedGooglePlanImport {
    pub(super) account_id: String,
    pub(super) explicit_account_id: bool,
    pub(super) auth_issued_at_explicit: bool,
    pub(super) max_concurrency: i64,
    pub(super) extra: serde_json::Map<String, serde_json::Value>,
}

pub(super) fn normalize_google_plan_expires_at(val: &serde_json::Value) -> Option<String> {
    let unix = crate::worker::parse_expires_at_unix(val)?;
    Some(gw_google_plan::auth::format_rfc3339_z(unix))
}

pub(super) fn looks_like_google_plan_import_item(val: &serde_json::Value) -> bool {
    let Some(obj) = val.as_object() else {
        return false;
    };
    // 明确排除 Kilo 凭据（同样含 `dpop_key`，绝不得误归类为 Google Ultra 3P 导致凭据外泄至 Google OAuth）。
    if obj
        .get("provider")
        .and_then(|v| v.as_str())
        .is_some_and(|p| p.eq_ignore_ascii_case("kilo"))
        || obj
            .get("type")
            .and_then(|v| v.as_str())
            .is_some_and(|t| t.eq_ignore_ascii_case("kilo"))
        || obj.contains_key("kilo_sub")
        || obj
            .get("refresh_token")
            .and_then(|v| v.as_str())
            .is_some_and(|rt| rt.trim().starts_with("kilo_rt_"))
    {
        return false;
    }
    if obj
        .get("type")
        .and_then(|v| v.as_str())
        .is_some_and(|t| {
            t.eq_ignore_ascii_case("google-plan")
                || t.eq_ignore_ascii_case("google_plan")
                || t.eq_ignore_ascii_case("ultra-3p")
        })
    {
        return true;
    }
    obj.contains_key("dpop_key")
        || obj.contains_key("google_plan_dpop_key")
        || obj.contains_key("google_plan_refresh_token")
}

pub(super) fn derive_google_plan_account_id(
    email: Option<&str>,
    refresh_token: &str,
    idx: usize,
) -> String {
    if let Some(em) = email {
        let local = em.split('@').next().unwrap_or(em);
        let slug: String = local
            .chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() {
                    c.to_ascii_lowercase()
                } else {
                    '-'
                }
            })
            .collect();
        let trimmed = slug.trim_matches('-');
        if !trimmed.is_empty() {
            let capped: String = trimmed.chars().take(40).collect();
            return format!("agy-{}", capped.trim_end_matches('-'));
        }
    }
    let fp = gw_google_plan::auth::dpop_key_fingerprint(refresh_token);
    let short: String = fp
        .chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .take(10)
        .collect::<String>()
        .to_ascii_lowercase();
    if !short.is_empty() {
        format!("agy-3p-{short}")
    } else {
        format!("agy-3p-{}", idx + 1)
    }
}

/// 严格读取字符串字段：若键存在且非 `null`，则必须是无控制字符的 JSON 字符串（非字符串一律报错，绝不静默丢弃）。
fn pick_strict_str(
    obj: &serde_json::Map<String, serde_json::Value>,
    keys: &[&str],
    idx: usize,
) -> Result<Option<String>, String> {
    let mut chosen: Option<String> = None;
    for &k in keys {
        let Some(v) = obj.get(k) else {
            continue;
        };
        if v.is_null() {
            continue;
        }
        let Some(raw) = v.as_str() else {
            return Err(format!(
                "第 {} 条 Google Ultra 3P 记录的字段 {k} 必须为字符串",
                idx + 1
            ));
        };
        let trimmed = raw.trim();
        if trimmed.chars().any(|c| c.is_control()) {
            return Err(format!(
                "第 {} 条 Google Ultra 3P 记录的字段 {k} 包含非法控制字符",
                idx + 1
            ));
        }
        if chosen.is_none() && !trimmed.is_empty() {
            chosen = Some(trimmed.to_string());
        }
    }
    Ok(chosen)
}

/// 解析 Google AI Ultra 3P 凭据 JSON（兼容 `get-rt.ps1 [4]` 单条对象、数组或 `{ "accounts": [...] }`）。
/// 强制校验：
/// - 批量上限（最多 500 条）；
/// - `refresh_token` 非空、无控制字符、非掩码占位 `***`；
/// - `dpop_key` 为合法 ES256 PKCS#8 私钥，防止裸 RT 导入后无法刷新；
/// - 字符串字段类型严格（拒绝数字/数组/对象静默忽略）；
/// - 显式 `account_id` 合法性、`max_concurrency` 范围 `1..=64`、`proxy` 与 `google_plan_proxy` 冲突检测。
pub(super) fn parse_google_plan_import(
    input: &str,
) -> Option<Result<Vec<ParsedGooglePlanImport>, String>> {
    let root = gw_kiro::import::parse_import_json(input).ok()?;
    let raw_items: Vec<&serde_json::Value> = match &root {
        serde_json::Value::Array(arr) => {
            if !arr.iter().any(looks_like_google_plan_import_item) {
                return None;
            }
            arr.iter().collect()
        }
        serde_json::Value::Object(obj) => {
            if let Some(arr) = obj.get("accounts").and_then(|v| v.as_array()) {
                if !arr.iter().any(looks_like_google_plan_import_item) {
                    return None;
                }
                arr.iter().collect()
            } else if looks_like_google_plan_import_item(&root) {
                vec![&root]
            } else {
                return None;
            }
        }
        _ => return None,
    };

    if raw_items.len() > MAX_GOOGLE_PLAN_IMPORT_ITEMS {
        return Some(Err(format!(
            "单次 Google Ultra 3P 导入最多允许 {} 条记录（当前 {} 条）",
            MAX_GOOGLE_PLAN_IMPORT_ITEMS,
            raw_items.len()
        )));
    }

    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    let now_rfc3339 = gw_google_plan::auth::format_rfc3339_z(now);

    let mut out = Vec::with_capacity(raw_items.len());
    for (idx, item) in raw_items.into_iter().enumerate() {
        let Some(obj) = item.as_object() else {
            return Some(Err(format!("第 {} 条 Google Ultra 3P 记录不是 JSON 对象", idx + 1)));
        };
        // 按单条记录选定凭据命名空间，绝不跨 `google_plan_*` 与无前缀键逐字段回落：
        // 含 `google_plan_refresh_token` 或 `google_plan_dpop_key` 时仅读取 `google_plan_*` 认证字段；
        // 否则按标准 `get-rt.ps1` 导出仅读取无前缀认证字段。
        let use_prefixed_auth = obj.contains_key("google_plan_refresh_token")
            || obj.contains_key("google_plan_dpop_key");
        let (rt, dpop_key, access_token, raw_auth_issued_at, raw_expires_at) = if use_prefixed_auth
        {
            let gp_rt = match pick_strict_str(obj, &["google_plan_refresh_token"], idx) {
                Ok(v) => v,
                Err(e) => return Some(Err(e)),
            };
            let gp_dpop = match pick_strict_str(obj, &["google_plan_dpop_key"], idx) {
                Ok(v) => v,
                Err(e) => return Some(Err(e)),
            };
            let plain_rt = match pick_strict_str(obj, &["refresh_token"], idx) {
                Ok(v) => v,
                Err(e) => return Some(Err(e)),
            };
            let plain_dpop = match pick_strict_str(obj, &["dpop_key"], idx) {
                Ok(v) => v,
                Err(e) => return Some(Err(e)),
            };
            let Some(rt) = gp_rt else {
                if plain_rt.is_some() {
                    return Some(Err(format!(
                        "第 {} 条 Google Ultra 3P 凭据混用了 google_plan_* 与未加前缀的 refresh_token，缺少 google_plan_refresh_token",
                        idx + 1
                    )));
                }
                return Some(Err(format!(
                    "第 {} 条 Google Ultra 3P 凭据缺少 google_plan_refresh_token",
                    idx + 1
                )));
            };
            let Some(dpop_key) = gp_dpop else {
                if plain_dpop.is_some() {
                    return Some(Err(format!(
                        "第 {} 条 Google Ultra 3P 凭据混用了 google_plan_* 与未加前缀的 dpop_key，缺少 google_plan_dpop_key",
                        idx + 1
                    )));
                }
                return Some(Err(format!(
                    "第 {} 条 Google Ultra 3P 凭据缺少 google_plan_dpop_key（Google 3P RT 绑定 ES256 DPoP 私钥，裸 RT 无法刷新，请使用 get-rt.ps1 [4] 导出的完整 JSON）",
                    idx + 1
                )));
            };
            if let Some(pd) = plain_dpop {
                if pd != dpop_key {
                    return Some(Err(format!(
                        "第 {} 条 Google Ultra 3P 凭据同时包含不同的 google_plan_dpop_key 与 dpop_key，拒绝导入",
                        idx + 1
                    )));
                }
            }
            let access_token = match pick_strict_str(obj, &["google_plan_access_token"], idx) {
                Ok(v) => v,
                Err(e) => return Some(Err(e)),
            };
            let raw_auth_issued_at = obj
                .get("google_plan_auth_issued_at")
                .filter(|v| !v.is_null() && v.as_str().map(str::trim) != Some(""));
            let raw_expires_at = obj
                .get("google_plan_expires_at")
                .filter(|v| !v.is_null() && v.as_str().map(str::trim) != Some(""));
            (rt, dpop_key, access_token, raw_auth_issued_at, raw_expires_at)
        } else {
            let rt_opt = match pick_strict_str(obj, &["refresh_token"], idx) {
                Ok(v) => v,
                Err(e) => return Some(Err(e)),
            };
            let Some(rt) = rt_opt else {
                return Some(Err(format!(
                    "第 {} 条 Google Ultra 3P 凭据缺少 refresh_token",
                    idx + 1
                )));
            };
            let dk_opt = match pick_strict_str(obj, &["dpop_key"], idx) {
                Ok(v) => v,
                Err(e) => return Some(Err(e)),
            };
            let Some(dpop_key) = dk_opt else {
                return Some(Err(format!(
                    "第 {} 条 Google Ultra 3P 凭据缺少 dpop_key（Google 3P RT 绑定 ES256 DPoP 私钥，裸 RT 无法刷新，请使用 get-rt.ps1 [4] 导出的完整 JSON）",
                    idx + 1
                )));
            };
            let access_token = match pick_strict_str(obj, &["access_token"], idx) {
                Ok(v) => v,
                Err(e) => return Some(Err(e)),
            };
            let raw_auth_issued_at = obj
                .get("auth_issued_at")
                .filter(|v| !v.is_null() && v.as_str().map(str::trim) != Some(""));
            let raw_expires_at = obj
                .get("expires_at")
                .filter(|v| !v.is_null() && v.as_str().map(str::trim) != Some(""));
            (rt, dpop_key, access_token, raw_auth_issued_at, raw_expires_at)
        };
        if rt.starts_with("***") {
            return Some(Err(format!(
                "第 {} 条 Google Ultra 3P 凭据的 refresh_token 为脱敏掩码占位 ***，请导入完整凭据",
                idx + 1
            )));
        }
        if access_token
            .as_deref()
            .is_some_and(|at| at.starts_with("***"))
        {
            return Some(Err(format!(
                "第 {} 条 Google Ultra 3P 凭据的 access_token 为脱敏掩码占位 ***，请导入完整凭据",
                idx + 1
            )));
        }
        if let Err(e) = gw_google_plan::dpop::DpopKey::from_pkcs8_b64(&dpop_key) {
            return Some(Err(format!(
                "第 {} 条 Google Ultra 3P 凭据的 dpop_key 格式无效（需要 base64 PKCS#8 ES256 私钥）: {e}",
                idx + 1
            )));
        }

        let email = match pick_strict_str(obj, &["google_plan_email", "email"], idx) {
            Ok(v) => v,
            Err(e) => return Some(Err(e)),
        };
        let sub = match pick_strict_str(obj, &["google_plan_sub", "sub"], idx) {
            Ok(v) => v,
            Err(e) => return Some(Err(e)),
        };
        let raw_profile =
            match pick_strict_str(obj, &["google_plan_client_profile", "client_profile"], idx) {
                Ok(v) => v,
                Err(e) => return Some(Err(e)),
            };
        let client_profile =
            match gw_google_plan::profile::ClientProfile::try_by_name(raw_profile.as_deref()) {
                Ok(p) => p.id,
                Err(e) => {
                    return Some(Err(format!(
                        "第 {} 条 Google Ultra 3P 凭据的 client_profile 无效: {e}",
                        idx + 1
                    )));
                }
            };
        let (auth_issued_at, auth_issued_at_explicit) = match raw_auth_issued_at {
            None => (now_rfc3339.clone(), false),
            Some(v) => match normalize_google_plan_expires_at(v) {
                Some(norm) => (norm, true),
                None => {
                    return Some(Err(format!(
                        "第 {} 条 Google Ultra 3P 凭据的 auth_issued_at 格式无效（需为 RFC3339 时间戳或 Unix 秒整数）",
                        idx + 1
                    )));
                }
            },
        };
        let expires_at = match raw_expires_at {
            None => None,
            Some(v) => match normalize_google_plan_expires_at(v) {
                Some(norm) => Some(norm),
                None => {
                    return Some(Err(format!(
                        "第 {} 条 Google Ultra 3P 凭据的 expires_at 格式无效（需为 RFC3339 时间戳或 Unix 秒整数）",
                        idx + 1
                    )));
                }
            },
        };

        let explicit_id = match pick_strict_str(obj, &["account_id"], idx) {
            Ok(v) => v,
            Err(e) => return Some(Err(e)),
        };
        if let Some(ref id) = explicit_id {
            if let Err(msg) = validate_account_id(id) {
                return Some(Err(format!(
                    "第 {} 条 Google Ultra 3P 记录的 account_id 无效: {msg}",
                    idx + 1
                )));
            }
        }
        let explicit_account_id = explicit_id.is_some();
        let account_id = explicit_id
            .unwrap_or_else(|| derive_google_plan_account_id(email.as_deref(), &rt, idx));

        let max_concurrency = match obj.get("max_concurrency") {
            None => 2,
            Some(v) if v.is_null() => 2,
            Some(v) => match v.as_i64() {
                Some(n) if (1..=MAX_GOOGLE_PLAN_CONCURRENCY).contains(&n) => n,
                _ => {
                    return Some(Err(format!(
                        "第 {} 条 Google Ultra 3P 记录的 max_concurrency 须为 1..={MAX_GOOGLE_PLAN_CONCURRENCY} 的整数",
                        idx + 1
                    )));
                }
            },
        };

        let mut extra = serde_json::Map::new();
        extra.insert("google_plan_refresh_token".into(), serde_json::json!(rt));
        extra.insert("google_plan_dpop_key".into(), serde_json::json!(dpop_key));
        extra.insert(
            "google_plan_client_profile".into(),
            serde_json::json!(client_profile),
        );
        extra.insert(
            "google_plan_auth_issued_at".into(),
            serde_json::json!(auth_issued_at),
        );
        extra.insert("google_plan_enabled".into(), serde_json::json!(true));
        if let Some(at) = access_token {
            extra.insert("google_plan_access_token".into(), serde_json::json!(at));
        }
        if let Some(exp) = expires_at {
            extra.insert("google_plan_expires_at".into(), serde_json::json!(exp));
        }
        if let Some(em) = email {
            extra.insert("google_plan_email".into(), serde_json::json!(em));
        }
        if let Some(s) = sub {
            extra.insert("google_plan_sub".into(), serde_json::json!(s));
        }
        let gp_proxy_norm = match pick_strict_str(obj, &["google_plan_proxy"], idx) {
            Ok(Some(p)) => match validate_proxy_url(&p) {
                Ok(valid) => Some(valid),
                Err(msg) => {
                    return Some(Err(format!("第 {} 条 google_plan_proxy 无效: {msg}", idx + 1)));
                }
            },
            Ok(None) => None,
            Err(e) => return Some(Err(e)),
        };
        let host_proxy_norm = match pick_strict_str(obj, &["proxy"], idx) {
            Ok(Some(p)) => match validate_proxy_url(&p) {
                Ok(valid) => Some(valid),
                Err(msg) => {
                    return Some(Err(format!("第 {} 条 proxy 无效: {msg}", idx + 1)));
                }
            },
            Ok(None) => None,
            Err(e) => return Some(Err(e)),
        };
        if let (Some(gp), Some(host)) = (&gp_proxy_norm, &host_proxy_norm) {
            if gp != host {
                return Some(Err(format!(
                    "第 {} 条 Google Ultra 3P 记录同时指定了不同的 proxy 与 google_plan_proxy，拒绝导入",
                    idx + 1
                )));
            }
        }
        if let Some(p) = gp_proxy_norm {
            extra.insert("google_plan_proxy".into(), serde_json::json!(p));
        }
        if let Some(p) = host_proxy_norm {
            extra.insert("proxy".into(), serde_json::json!(p));
        }

        out.push(ParsedGooglePlanImport {
            account_id,
            explicit_account_id,
            auth_issued_at_explicit,
            max_concurrency,
            extra,
        });
    }

    Some(Ok(out))
}

/// best-effort 捅所有 worker 立即清理指定账号的内置 3P 通道运行态(解绑/续签后立即清缓存与冷却)。
pub(super) async fn poke_workers_reset_google_plan(st: &AdminState, id: &str) {
    let fanout = st.workers.iter().map(|w| {
        let http = st.http.clone();
        let url = format!("http://{}/accounts/{}/reset-google-plan", w.listen, id);
        let instance = w.instance;
        async move {
            if let Err(e) = http.post(&url).send().await {
                tracing::debug!(instance, "reset-google-plan 扇出失败(worker 离线?): {e}");
            }
        }
    });
    futures::future::join_all(fanout).await;
}

/// `POST /accounts/{id}/reset-google-plan` —— 仅重置指定账号在 worker 内存中的内置第三方(3P)通道运行态
/// (冷却/禁用/配额缓存),**绝不**碰该账号 AGY 自身通道的封禁或冷却状态。
pub(super) async fn reset_google_plan_account(
    State(st): State<AdminState>,
    Path(id): Path<String>,
) -> axum::response::Response {
    if let Err(msg) = validate_account_id(&id) {
        return api_error(StatusCode::BAD_REQUEST, msg);
    }
    let fanout = st.workers.iter().map(|w| {
        let http = st.http.clone();
        let id = id.clone();
        async move {
            let url = format!("http://{}/accounts/{}/reset-google-plan", w.listen, id);
            match http.post(&url).send().await {
                Ok(resp) if resp.status().is_success() => Some(w.instance),
                Ok(_) => None, // 404 = 账号不在该 worker 组或未启用内置 3P
                Err(e) => {
                    tracing::debug!(
                        instance = w.instance,
                        "reset-google-plan 扇出失败(worker 离线?): {e}"
                    );
                    None
                }
            }
        }
    });
    let hits: Vec<u32> = futures::future::join_all(fanout)
        .await
        .into_iter()
        .flatten()
        .collect();
    if hits.is_empty() {
        return api_error(
            StatusCode::NOT_FOUND,
            "没有 worker 持有该账号的第三方通道(账号未绑定、worker 离线或组未被任何 worker 绑定)",
        );
    }
    Json(serde_json::json!({"reset": true, "account_id": id, "workers": hits})).into_response()
}
