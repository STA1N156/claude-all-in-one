use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use gw_core::account::Account;
use gw_core::error::{UpstreamError, UpstreamErrorKind};
use serde_json::{json, Value};

use crate::config::{QuickAccount, QuickConfig};

/// 后台（配额/健康）复查的成功缓存；聊天发包前一律现查，不用这个缓存。
const CHECK_TTL: Duration = Duration::from_secs(60);
/// 一次复查（含可能的关闭/清空/再读）的总时限，超时按暂时不可调度处理。
const VERIFY_DEADLINE: Duration = Duration::from_secs(20);
/// Quick 在一轮结束后几秒内写 trace 记忆；轮末延迟这么久再清一次。
pub const POST_TURN_CLEANUP_DELAY: Duration = Duration::from_secs(5);

#[derive(Debug, Clone)]
struct MemoryCheck {
    at: Instant,
    result: Result<(), String>,
}

#[derive(Debug, Default)]
pub struct MemoryGate {
    checks: Mutex<HashMap<String, MemoryCheck>>,
    /// 每号一个单飞锁：并发的复查排队，后到的直接复用排队期间完成的结果。
    flights: Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
    #[cfg(test)]
    trusted: Mutex<std::collections::HashSet<String>>,
}

impl MemoryGate {
    pub fn is_routable(&self, account_id: &str) -> bool {
        self.checks
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .get(account_id)
            .is_some_and(|check| check.result.is_ok())
    }

    pub fn reason(&self, account_id: &str) -> String {
        self.checks
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .get(account_id)
            .map(|check| match &check.result {
                Ok(()) if check.at.elapsed() >= CHECK_TTL => {
                    "记忆预检已过期，正在等待重新检查".to_owned()
                }
                Ok(()) => "记忆预检通过".to_owned(),
                Err(reason) => reason.clone(),
            })
            .unwrap_or_else(|| "尚未完成远端记忆预检；要求 enabled=false 且记忆条目为 0".to_owned())
    }

    /// 后台路径：60 秒内成功过就放行。
    pub async fn verify(
        &self,
        account: &Account,
        config: &QuickConfig,
    ) -> Result<(), UpstreamError> {
        self.verify_within(account, config, CHECK_TTL).await
    }

    /// 聊天发包前：必须现查（并发请求共享同一次）。Quick 在上一轮结束后几秒才写记忆，
    /// 60 秒成功缓存会让上一会话的新记忆漏进同号下一会话。
    pub async fn verify_fresh(
        &self,
        account: &Account,
        config: &QuickConfig,
    ) -> Result<(), UpstreamError> {
        self.verify_within(account, config, Duration::ZERO).await
    }

    async fn verify_within(
        &self,
        account: &Account,
        config: &QuickConfig,
        max_age: Duration,
    ) -> Result<(), UpstreamError> {
        #[cfg(test)]
        if self.trusted.lock().unwrap().contains(&account.account_id) {
            return Ok(());
        }
        let requested = Instant::now();
        if self.cached_ok_within(&account.account_id, max_age) {
            return Ok(());
        }
        let flight = self
            .flights
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .entry(account.account_id.clone())
            .or_default()
            .clone();
        let _guard = flight.lock().await;
        // 排队期间别人刚查完：直接用它的结果，不重复关开关/清空。
        if let Some(result) = self.result_since(&account.account_id, requested) {
            return result.map_err(blocked);
        }
        let result = match tokio::time::timeout(VERIFY_DEADLINE, verify_remote(account, config)).await {
            Ok(result) => result,
            Err(_) => Err(format!(
                "quick 记忆复查超过 {} 秒未完成，暂不调度",
                VERIFY_DEADLINE.as_secs()
            )),
        };
        self.checks
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .insert(
                account.account_id.clone(),
                MemoryCheck {
                    at: Instant::now(),
                    result: result.clone(),
                },
            );
        result.map_err(blocked)
    }

    /// 轮末延迟清理：不阻塞响应；失败只记日志（下一轮发包前还会现查）。
    pub fn schedule_post_turn_cleanup(
        self: &Arc<Self>,
        account: Arc<Account>,
        config: QuickConfig,
    ) {
        #[cfg(test)]
        if self.trusted.lock().unwrap().contains(&account.account_id) {
            return;
        }
        let gate = Arc::clone(self);
        tokio::spawn(async move {
            tokio::time::sleep(POST_TURN_CLEANUP_DELAY).await;
            if let Err(error) = gate.verify_fresh(&account, &config).await {
                tracing::warn!(account = %account.account_id, error = %error.message, "quick 轮末记忆清理失败");
            }
        });
    }

    fn cached_ok_within(&self, account_id: &str, max_age: Duration) -> bool {
        self.checks
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .get(account_id)
            .is_some_and(|check| check.at.elapsed() < max_age && check.result.is_ok())
    }

    fn result_since(&self, account_id: &str, since: Instant) -> Option<Result<(), String>> {
        self.checks
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .get(account_id)
            .filter(|check| check.at >= since)
            .map(|check| check.result.clone())
    }

    #[cfg(test)]
    pub fn mark_verified(&self, account_id: &str) {
        self.trusted.lock().unwrap().insert(account_id.to_owned());
        self.checks
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .insert(
                account_id.to_owned(),
                MemoryCheck {
                    at: Instant::now(),
                    result: Ok(()),
                },
            );
    }
}

/// 远端记忆检查并自愈：开关不是 false 就关掉，条目不为 0 就 reset，然后再读一次。
///
/// 为什么要自愈而不是只拦：实测（11-25）开关为 false 时 Quick 仍会在对话后几秒内、
/// 以及后台批量（约 8 小时一批 7 条 fact）生成记忆，只拦不清会让号每次对话后都被冷却。
/// 记忆是按账号存的，不清会把一个客户的对话内容带进同号的其他会话。
fn blocked(message: String) -> UpstreamError {
    UpstreamError::new(UpstreamErrorKind::TemporarilyBlocked, message)
}

async fn verify_remote(account: &Account, config: &QuickConfig) -> Result<(), String> {
    let (enabled, total) = read_memory_state(account, config).await?;
    if enabled == Some(false) && total == Some(0) {
        return Ok(());
    }
    if enabled != Some(false) {
        tracing::warn!(account = %account.account_id, ?enabled, "quick 记忆开关不是 false，自动关闭");
        invoke(account, config, "POST", "api/memory/settings", json!({"enabled": false}))
            .await
            .map_err(|error| format!("quick 记忆开关关闭失败：{}", error.message))?;
    }
    if total != Some(0) {
        tracing::warn!(account = %account.account_id, ?total, "quick 记忆条目不为 0，自动清空");
        invoke(account, config, "POST", "api/memory/reset", json!({}))
            .await
            .map_err(|error| format!("quick 记忆清空失败：{}", error.message))?;
    }
    let (enabled, total) = read_memory_state(account, config).await?;
    if enabled != Some(false) {
        return Err("quick 账号不能进调度：自动关闭后记忆开关仍不是 enabled=false".to_owned());
    }
    if total != Some(0) {
        return Err(format!(
            "quick 账号不能进调度：自动清空后记忆条目仍未清零（total={total:?}）"
        ));
    }
    Ok(())
}

async fn read_memory_state(
    account: &Account,
    config: &QuickConfig,
) -> Result<(Option<bool>, Option<u64>), String> {
    let (settings, memories) = tokio::join!(
        invoke_get_retry_5xx(account, config, "api/memory/settings"),
        invoke_get_retry_5xx(account, config, "api/memory"),
    );
    let settings =
        settings.map_err(|error| format!("quick 记忆开关读取失败：{}", error.message))?;
    let memories =
        memories.map_err(|error| format!("quick 记忆条目读取失败：{}", error.message))?;
    Ok((settings.get("enabled").and_then(Value::as_bool), memory_total(&memories)))
}

fn memory_total(memories: &Value) -> Option<u64> {
    memories.get("total").and_then(Value::as_u64).or_else(|| {
        memories
            .get("memories")
            .and_then(Value::as_array)
            .map(|items| items.len() as u64)
    })
}

/// 只读查询遇 5xx 隔 2 秒重试一次：闲置很久后控制面首个调用偶发 500（11-26 本地实测），
/// 不重试的话号要等下一轮配额轮询（4~5 分钟）才回到调度。
async fn invoke_get_retry_5xx(
    account: &Account,
    config: &QuickConfig,
    path: &str,
) -> Result<Value, UpstreamError> {
    match invoke_get(account, config, path).await {
        Err(error) if error.kind == UpstreamErrorKind::ServerError => {
            tracing::warn!(account = %account.account_id, path, error = %error.message, "quick 控制面 5xx，2 秒后重试一次");
            tokio::time::sleep(Duration::from_secs(2)).await;
            invoke_get(account, config, path).await
        }
        other => other,
    }
}

pub async fn invoke_get(
    account: &Account,
    config: &QuickConfig,
    path: &str,
) -> Result<Value, UpstreamError> {
    invoke(account, config, "GET", path, json!({})).await
}

/// 经 invokeAgent 代理调用 Quick 本地 API（与官方客户端同一入口）。
pub async fn invoke(
    account: &Account,
    config: &QuickConfig,
    method: &str,
    path: &str,
    payload: Value,
) -> Result<Value, UpstreamError> {
    let quick = QuickAccount::parse(account)?;
    let http = config.http_for_account(account)?;
    let body = json!({
        "eventType": "invokeAgent",
        "eventBody": {"invokeAgent": {
            "path": path,
            "queryParams": {"_method": method},
            "body": payload,
        }},
    });
    let response = http
        .post(format!(
            "{}/integration/quick-work/qbs-event",
            quick.tenant_url
        ))
        .bearer_auth(quick.access_token)
        .header(
            "x-amzn-qs-internal-trace-id",
            uuid::Uuid::new_v4().to_string(),
        )
        .json(&body)
        .send()
        .await
        .map_err(|error| UpstreamError::network(format!("quick 控制面调用失败：{error}")))?;
    let status = response.status().as_u16();
    if status != 200 {
        let kind = match status {
            401 | 403 => UpstreamErrorKind::TokenInvalid,
            429 => UpstreamErrorKind::RateLimited,
            status if status >= 500 => UpstreamErrorKind::ServerError,
            _ => UpstreamErrorKind::Other,
        };
        return Err(
            UpstreamError::new(kind, format!("quick 控制面 HTTP {status}")).with_status(status),
        );
    }
    let outer: Value = response.json().await.map_err(|error| {
        UpstreamError::new(
            UpstreamErrorKind::ServerError,
            format!("quick 控制面响应 JSON 无效：{error}"),
        )
    })?;
    unwrap_invoke_response(outer)
}

pub fn unwrap_invoke_response(outer: Value) -> Result<Value, UpstreamError> {
    let mut value = outer
        .get("eventResponse")
        .and_then(|response| response.get("invokeAgentResponse"))
        .cloned()
        .unwrap_or(outer);
    if let Value::String(text) = value {
        value = serde_json::from_str(&text).map_err(|error| {
            UpstreamError::new(
                UpstreamErrorKind::ServerError,
                format!("quick invokeAgentResponse 内层 JSON 无效：{error}"),
            )
        })?;
    }
    if value.get("type").and_then(Value::as_str) == Some("api_response") {
        let status = value.get("status").and_then(Value::as_u64).unwrap_or(0);
        // 2xx 都算成功：`files/upload/<thread>` 回 201（11-27 实测）。
        if !(200..300).contains(&status) {
            return Err(UpstreamError::new(
                UpstreamErrorKind::ServerError,
                format!("quick invokeAgent 内层状态为 {status}"),
            ));
        }
        let body = value.get("body").and_then(Value::as_str).unwrap_or("{}");
        return serde_json::from_str(body).map_err(|error| {
            UpstreamError::new(
                UpstreamErrorKind::ServerError,
                format!("quick api_response.body JSON 无效：{error}"),
            )
        });
    }
    Ok(value)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn 嵌套只读响应解包() {
        let value = unwrap_invoke_response(json!({
            "eventResponse": {"invokeAgentResponse": {
                "type": "api_response", "status": 200, "body": "{\"enabled\":false}"
            }}
        }))
        .unwrap();
        assert_eq!(value["enabled"], false);
    }

    #[test]
    fn 记忆条目数优先total否则数数组() {
        assert_eq!(memory_total(&json!({"total": 3, "memories": []})), Some(3));
        assert_eq!(memory_total(&json!({"memories": [1, 2]})), Some(2));
        assert_eq!(memory_total(&json!({})), None);
    }

    #[test]
    fn 排队期间别人查完的结果直接复用且聊天路径不吃旧成功缓存() {
        let gate = MemoryGate::default();
        let before = Instant::now();
        gate.checks.lock().unwrap().insert(
            "a".into(),
            MemoryCheck { at: Instant::now(), result: Err("脏".into()) },
        );
        assert_eq!(gate.result_since("a", before), Some(Err("脏".into())));
        assert_eq!(gate.result_since("a", Instant::now() + Duration::from_secs(1)), None);
        gate.checks.lock().unwrap().insert(
            "b".into(),
            MemoryCheck { at: Instant::now(), result: Ok(()) },
        );
        assert!(gate.cached_ok_within("b", CHECK_TTL));
        assert!(!gate.cached_ok_within("b", Duration::ZERO));
    }

    #[test]
    fn 未预检账号不可路由() {
        let gate = MemoryGate::default();
        assert!(!gate.is_routable("a"));
        assert!(gate.reason("a").contains("enabled=false"));
        gate.mark_verified("a");
        assert!(gate.is_routable("a"));
    }
}
