//! `KiroRuntimeService.GetFeatureConfiguration` 客户端、声明表与按身份内存缓存。
//!
//! 只在聊天路径按账号触发；不做全池轮询，也不经过控制面 `quota_sem`。
//! CLI39 使用独立 origin/version、缓存身份和缺省 2000ms 首次有界等待。

use std::collections::{BTreeMap, HashMap};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use gw_core::account::Account;
use serde::Serialize;
use serde_json::Value;
use sha2::{Digest, Sha256};
use tokio::time::Instant;

use crate::client_profile::{self, UaGroup};
use crate::wire_1642::{self, AwsJsonOperation};

const KEY_SALT: &str = "kiro-feature-config-key-salt-3e9b1d7a";
const SUCCESS_TTL: Duration = Duration::from_secs(15 * 60);
const FAILURE_BACKOFF: Duration = Duration::from_secs(60);
const FETCH_TIMEOUT: Duration = Duration::from_secs(5);
const ENTRY_IDLE_TTL: Duration = Duration::from_secs(24 * 60 * 60);
const MAX_CACHE_ENTRIES: usize = 4096;
const CACHE_SWEEP_INTERVAL: Duration = Duration::from_secs(60);

const DECLARATIONS: &[(&str, &str)] = &[
    ("system_field_injection", "false"),
    ("steering_supervisor", "false"),
    ("cgs_delegation_v2", "false"),
    ("user_agent_refactoring_enabled", "false"),
    ("kiroInfraSafetyMonitor", "false"),
    ("validation", "false"),
    ("empty_response_retry", "true"),
    ("truncated_response_retry", "true"),
    ("stream_error_retry", "true"),
    ("stream_idle_watchdog", "true"),
    ("stall_reasoning_retry", "true"),
    ("auth_expiry_retry", "true"),
    ("stall_tool_continuation", "true"),
    ("model_fallback_refusal", "true"),
    ("model_fallback_availability", "true"),
    ("model_fallback_auto_refusal", "true"),
    ("model_picker", "false"),
    ("memory_import_feature_internal_enabled", "false"),
    ("memory_import_feature_external_enabled", "false"),
    ("memory_quality_internal_enabled", "\"disabled\""),
    ("memory_quality_external_enabled", "false"),
    ("memory_quality_enabled", "true"),
    ("memory_migration_internal_v2_enabled", "\"disabled\""),
    ("memory_migration_external_enabled", "false"),
    ("vibe_to_default_v2_routing_enabled", "false"),
    ("mom_config", "\"disabled\""),
    ("companion_shadow_mode", "false"),
    ("background_execution", "false"),
    ("universal_background_tool", "false"),
    ("create_response_api", "\"disabled\""),
    ("create_response_api_auxiliary", "\"disabled\""),
    ("sandbox_org_settings", "true"),
    ("kuts_telemetry", "true"),
    ("sandbox_unified_rules", "true"),
    (
        "dynamic_delegation_config",
        "\"{\\\"delegationEnabled\\\":false}\"",
    ),
    ("cascade_config", "\"{\\\"cascadeEnabled\\\":false}\""),
    ("server_cascade_config", "\"\""),
    ("skill_name_qualifiers", "false"),
    ("memory_sync_internal_enabled", "\"disabled\""),
    ("memory_sync_external_enabled", "false"),
    ("memory_sync_enabled", "false"),
    ("gateway_attestation_enabled", "false"),
    ("in_app_notifications", "false"),
];

pub(crate) const CREATE_RESPONSE_API: &str = "create_response_api";
pub(crate) const CREATE_RESPONSE_API_AUXILIARY: &str = "create_response_api_auxiliary";

#[derive(Debug, Clone, Default)]
pub(crate) struct FeatureConfig {
    configuration: BTreeMap<String, Value>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ProtocolGroup {
    CreateResponse,
    Disabled,
    Unknown,
}

impl FeatureConfig {
    fn from_response(body: &str) -> Result<Self, FeatureFetchError> {
        let root: Value = serde_json::from_str(body).map_err(|e| {
            FeatureFetchError::new("invalid_response", format!("feature 响应不是 JSON: {e}"))
        })?;
        let configuration = root
            .get("configuration")
            .and_then(Value::as_object)
            .map(|m| m.iter().map(|(k, v)| (k.clone(), v.clone())).collect())
            .unwrap_or_default();
        Ok(Self { configuration })
    }

    #[cfg(test)]
    pub(crate) fn from_configuration(configuration: BTreeMap<String, Value>) -> Self {
        Self { configuration }
    }

    fn default_value(name: &str) -> Value {
        let raw = DECLARATIONS
            .iter()
            .find_map(|(key, default)| (*key == name).then_some(*default))
            .unwrap_or("null");
        serde_json::from_str(raw).unwrap_or_else(|error| {
            tracing::error!(key = name, %error, "内置 feature 默认值不是合法 JSON，按 null 处理");
            Value::Null
        })
    }

    fn resolve_with_env(&self, name: &str, env: impl Fn(&str) -> Option<String>) -> Value {
        let env_name = format!("KIRO_FEATURE_{}", name.to_ascii_uppercase());
        if let Some(raw) = env(&env_name) {
            match raw.trim() {
                "true" => return Value::Bool(true),
                "false" => return Value::Bool(false),
                "" => {}
                other => tracing::warn!(
                    key = name,
                    value = other,
                    "feature 环境覆盖只接受 trim 后精确 true/false，已忽略"
                ),
            }
        }
        wire_key(name)
            .and_then(|key| self.configuration.get(&key).cloned())
            .unwrap_or_else(|| Self::default_value(name))
    }

    pub(crate) fn resolve(&self, name: &str) -> Value {
        self.resolve_with_env(name, |key| std::env::var(key).ok())
    }

    pub(crate) fn protocol_group(&self, name: &str) -> ProtocolGroup {
        match self.resolve(name).as_str() {
            Some("create_response") => ProtocolGroup::CreateResponse,
            Some("disabled") => ProtocolGroup::Disabled,
            _ => ProtocolGroup::Unknown,
        }
    }

    #[cfg(test)]
    pub(crate) fn uses_responses(&self, name: &str) -> bool {
        self.resolve(name).as_str() == Some("create_response")
    }

    pub(crate) fn default_v2_mode(&self) -> bool {
        js_truthy(&self.resolve("vibe_to_default_v2_routing_enabled"))
    }

    /// Responses instructions / Generate systemPrompt 共用的条件开关。
    pub(crate) fn system_field_injection(&self) -> bool {
        js_truthy(&self.resolve("system_field_injection"))
    }

    pub(crate) fn ua_group(&self) -> UaGroup {
        if js_truthy(&self.resolve("user_agent_refactoring_enabled")) {
            UaGroup::Experiment
        } else {
            UaGroup::Control
        }
    }

    #[cfg(test)]
    pub(crate) fn declarations_len() -> usize {
        DECLARATIONS.len()
    }
}

fn js_truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(v) => *v,
        Value::Number(n) => n.as_f64().is_some_and(|v| v != 0.0 && !v.is_nan()),
        Value::String(s) => !s.is_empty(),
        Value::Array(_) | Value::Object(_) => true,
    }
}

pub(crate) fn wire_key(name: &str) -> Option<String> {
    DECLARATIONS.iter().any(|(key, _)| *key == name).then(|| {
        let digest = Sha256::digest(format!("{KEY_SALT}{name}").as_bytes());
        let mut hex = String::with_capacity(64);
        for byte in digest {
            use std::fmt::Write;
            let _ = write!(hex, "{byte:02x}");
        }
        hex
    })
}

#[derive(Debug, Clone)]
pub(crate) struct FeatureFetchError {
    kind: &'static str,
    message: String,
}

impl FeatureFetchError {
    fn new(kind: &'static str, message: String) -> Self {
        Self { kind, message }
    }
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct FeatureRequestBody<'a> {
    origin: &'static str,
    version: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    profile_arn: Option<&'a str>,
}

pub(crate) fn feature_request_body(profile_arn: Option<&str>) -> Result<String, serde_json::Error> {
    serde_json::to_string(&FeatureRequestBody {
        origin: "AI_EDITOR",
        version: client_profile::IDE_VERSION,
        profile_arn,
    })
}

#[derive(Debug, Serialize)]
struct Cli39FeatureRequestBody {
    origin: &'static str,
    version: &'static str,
}

pub(crate) fn cli39_feature_request_body() -> Result<String, serde_json::Error> {
    serde_json::to_string(&Cli39FeatureRequestBody {
        origin: crate::cli_api_key::ORIGIN,
        version: crate::cli_api_key::profile::VERSION,
    })
}

#[async_trait]
pub(crate) trait FeatureFetch: Send + Sync {
    async fn fetch(
        &self,
        client: &reqwest::Client,
        account: &Account,
    ) -> Result<FeatureConfig, FeatureFetchError>;
}

struct HttpFeatureFetch;

#[async_trait]
impl FeatureFetch for HttpFeatureFetch {
    async fn fetch(
        &self,
        client: &reqwest::Client,
        account: &Account,
    ) -> Result<FeatureConfig, FeatureFetchError> {
        if crate::machine_id::is_api_key_credential(account) {
            return fetch_cli39(client, account).await;
        }
        let access_token = crate::headers::bearer_token(account).ok_or_else(|| {
            FeatureFetchError::new("credential", "feature 请求缺少 access token".into())
        })?;
        let region = account_region(account);
        let base_url = format!("https://runtime.{region}.kiro.dev");
        let profile_arn = crate::headers::resolve_profile_arn(account);
        let body = feature_request_body(profile_arn.as_deref())
            .map_err(|e| FeatureFetchError::new("serialize", e.to_string()))?;
        let machine_id = crate::machine_id::generate_from_account(account);
        let response = wire_1642::apply_aws_json_headers(
            client.post(format!("{base_url}/")),
            account,
            &base_url,
            access_token,
            &machine_id,
            body.len(),
            AwsJsonOperation::FeatureConfiguration,
            UaGroup::Control,
        )
        .body(body)
        .send()
        .await
        .map_err(|e| FeatureFetchError::new("network", format!("feature 请求失败: {e}")))?;
        let status = response.status();
        if !status.is_success() {
            return Err(FeatureFetchError::new(
                "http_status",
                format!("feature 响应 HTTP {}", status.as_u16()),
            ));
        }
        let body = response
            .text()
            .await
            .map_err(|e| FeatureFetchError::new("network", format!("feature 响应读取失败: {e}")))?;
        FeatureConfig::from_response(&body)
    }
}

async fn fetch_cli39(
    client: &reqwest::Client,
    account: &Account,
) -> Result<FeatureConfig, FeatureFetchError> {
    let api_key = account.extra_str("kiro_api_key").ok_or_else(|| {
        FeatureFetchError::new("credential", "CLI39 feature 请求缺少 API Key".into())
    })?;
    let region = crate::cli_api_key::region::runtime_region(account);
    crate::cli_api_key::region::spawn_discovery(client, account);
    let base_url = crate::headers::env_base_override()
        .unwrap_or_else(|| format!("https://runtime.{region}.kiro.dev"));
    let body = cli39_feature_request_body()
        .map_err(|error| FeatureFetchError::new("serialize", error.to_string()))?;
    let response = crate::cli_api_key::wire::apply_aws_json_headers(
        client.post(format!("{base_url}/")),
        &base_url,
        api_key,
        body.len(),
        crate::cli_api_key::wire::AwsJsonOperation::FeatureConfiguration,
        &uuid::Uuid::new_v4().to_string(),
    )
    .body(body)
    .send()
    .await
    .map_err(|error| FeatureFetchError::new("network", format!("CLI39 feature 请求失败: {error}")))?;
    let status = response.status();
    if !status.is_success() {
        return Err(FeatureFetchError::new(
            "http_status",
            format!("CLI39 feature 响应 HTTP {}", status.as_u16()),
        ));
    }
    let body = response
        .text()
        .await
        .map_err(|error| FeatureFetchError::new("network", format!("CLI39 feature 响应读取失败: {error}")))?;
    FeatureConfig::from_response(&body)
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct FeatureIdentity {
    profile_arn: Option<String>,
    region: String,
    auth_method: String,
    provider: String,
    token_sha256_prefix: String,
    effective_profile: &'static str,
    origin: &'static str,
    version: &'static str,
}

impl FeatureIdentity {
    fn new(account: &Account) -> Self {
        let token = crate::headers::bearer_token(account).unwrap_or("");
        let token_digest = Sha256::digest(token.as_bytes());
        let token_sha256_prefix = token_digest[..8]
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        Self {
            profile_arn: crate::headers::resolve_profile_arn(account),
            region: account_region(account),
            auth_method: account.extra_str("auth_method").unwrap_or("").to_string(),
            provider: account
                .extra_str("kiro_provider")
                .unwrap_or(&account.provider)
                .to_string(),
            token_sha256_prefix,
            effective_profile: if crate::machine_id::is_api_key_credential(account) {
                crate::cli_api_key::EFFECTIVE_PROFILE
            } else {
                "ide_1_6_42"
            },
            origin: if crate::machine_id::is_api_key_credential(account) {
                crate::cli_api_key::ORIGIN
            } else {
                "AI_EDITOR"
            },
            version: if crate::machine_id::is_api_key_credential(account) {
                crate::cli_api_key::profile::VERSION
            } else {
                client_profile::IDE_VERSION
            },
        }
    }
}

pub(crate) fn account_region(account: &Account) -> String {
    account
        .extra_str("api_region")
        .filter(|v| !v.is_empty())
        .or_else(|| account.extra_str("region").filter(|v| !v.is_empty()))
        .unwrap_or("us-east-1")
        .to_string()
}

struct EntryState {
    identity: FeatureIdentity,
    config: FeatureConfig,
    attempted: bool,
    succeeded: bool,
    last_resolve: Instant,
    next_refresh: Instant,
    background_scheduled: bool,
    last_error: Option<&'static str>,
}

impl EntryState {
    fn new(identity: FeatureIdentity, now: Instant) -> Self {
        Self {
            identity,
            config: FeatureConfig::default(),
            attempted: false,
            succeeded: false,
            last_resolve: now,
            next_refresh: now,
            background_scheduled: false,
            last_error: None,
        }
    }
}

struct CacheEntry {
    state: parking_lot::Mutex<EntryState>,
    /// 发请求权:只有持有它的一方(leader)才真正发请求、才有权判定超时。
    in_flight: Arc<tokio::sync::Mutex<()>>,
    /// leader 每次结束(成功/失败/超时)就 +1,唤醒跟随等待者。
    done: tokio::sync::watch::Sender<u64>,
}

impl CacheEntry {
    fn new(identity: FeatureIdentity, now: Instant) -> Self {
        Self {
            state: parking_lot::Mutex::new(EntryState::new(identity, now)),
            in_flight: Arc::new(tokio::sync::Mutex::new(())),
            done: tokio::sync::watch::channel(0_u64).0,
        }
    }

    fn finish(&self) {
        self.done.send_modify(|generation| *generation = generation.wrapping_add(1));
    }
}

pub(crate) struct FeatureConfigService {
    entries: parking_lot::Mutex<HashMap<String, Arc<CacheEntry>>>,
    fetcher: Arc<dyn FeatureFetch>,
    failures_total: AtomicU64,
    last_error: parking_lot::Mutex<Option<&'static str>>,
    last_sweep: parking_lot::Mutex<Option<Instant>>,
}

impl FeatureConfigService {
    pub(crate) fn new() -> Arc<Self> {
        Arc::new(Self {
            entries: parking_lot::Mutex::new(HashMap::new()),
            fetcher: Arc::new(HttpFeatureFetch),
            failures_total: AtomicU64::new(0),
            last_error: parking_lot::Mutex::new(None),
            last_sweep: parking_lot::Mutex::new(None),
        })
    }

    #[cfg(test)]
    fn with_fetcher(fetcher: Arc<dyn FeatureFetch>) -> Arc<Self> {
        Arc::new(Self {
            entries: parking_lot::Mutex::new(HashMap::new()),
            fetcher,
            failures_total: AtomicU64::new(0),
            last_error: parking_lot::Mutex::new(None),
            last_sweep: parking_lot::Mutex::new(None),
        })
    }

    fn sweep_entries(&self, now: Instant) {
        {
            let mut last_sweep = self.last_sweep.lock();
            if last_sweep
                .is_some_and(|previous| now.duration_since(previous) < CACHE_SWEEP_INTERVAL)
            {
                return;
            }
            *last_sweep = Some(now);
        }
        let mut entries = self.entries.lock();
        entries.retain(|_, entry| {
            now.duration_since(entry.state.lock().last_resolve) < ENTRY_IDLE_TTL
        });
        while entries.len() >= MAX_CACHE_ENTRIES {
            let oldest = entries
                .iter()
                .min_by_key(|(_, entry)| entry.state.lock().last_resolve)
                .map(|(account_id, _)| account_id.clone());
            let Some(oldest) = oldest else { break };
            entries.remove(&oldest);
        }
    }

    pub(crate) async fn resolve(
        self: &Arc<Self>,
        account: &Account,
        client: reqwest::Client,
    ) -> FeatureConfig {
        let wait = if crate::machine_id::is_api_key_credential(account) {
            crate::cli_api_key::feature_wait(account)
        } else {
            FETCH_TIMEOUT
        };
        let deadline = Instant::now() + wait;
        let identity = FeatureIdentity::new(account);
        self.sweep_entries(Instant::now());
        let entry = self
            .entries
            .lock()
            .entry(account.account_id.clone())
            .or_insert_with(|| Arc::new(CacheEntry::new(identity.clone(), Instant::now())))
            .clone();
        let now = Instant::now();
        {
            let mut state = entry.state.lock();
            state.last_resolve = now;
            if state.identity != identity {
                *state = EntryState::new(identity.clone(), now);
            }
            if state.attempted {
                if now < state.next_refresh {
                    return state.config.clone();
                }
                if !state.background_scheduled {
                    state.background_scheduled = true;
                    self.spawn_refresh(entry.clone(), account.clone(), client);
                }
                return state.config.clone();
            }
        }
        // 超时**只由真正发请求的那一方(leader)判定**;跟随等待者超时不改共享状态,
        // 否则「leader 200ms 后就能成功」会被等待者的 timeout 污染成默认 config。
        // 跟随者被唤醒后重新争抢一次:leader 已完成(attempted)就直接读快照;
        // leader 是**旧身份**已作废时,自己接手发请求(与改动前「共用 deadline」的语义一致)。
        for _ in 0..16 {
            if entry.state.lock().attempted {
                break;
            }
            match entry.in_flight.clone().try_lock_owned().ok() {
                Some(guard) => {
                    let fetch =
                        self.fetch_locked(entry.clone(), account.clone(), client.clone(), guard);
                    if tokio::time::timeout_at(deadline, fetch).await.is_err() {
                        self.handle_resolve_timeout(&entry, &identity, account.clone(), client);
                    }
                    break;
                }
                None => {
                    // 跟随者:先订阅再查状态(避免丢唤醒);自己超时只返回当前快照,绝不写 state。
                    let mut done = entry.done.subscribe();
                    if entry.state.lock().attempted {
                        break;
                    }
                    if tokio::time::timeout_at(deadline, done.changed()).await.is_err() {
                        break;
                    }
                }
            }
        }
        let state = entry.state.lock();
        state.config.clone()
    }

    fn handle_resolve_timeout(
        self: &Arc<Self>,
        entry: &Arc<CacheEntry>,
        identity: &FeatureIdentity,
        account: Account,
        client: reqwest::Client,
    ) {
        let should_spawn = {
            let mut state = entry.state.lock();
            if state.identity != *identity {
                false
            } else {
                state.attempted = true;
                state.last_error = Some("timeout");
                // 让后台立即补拉；若后台也失败，再由 fetch_entry 进入 60 秒退避。
                state.next_refresh = Instant::now();
                if state.background_scheduled {
                    false
                } else {
                    state.background_scheduled = true;
                    true
                }
            }
        };
        self.failures_total.fetch_add(1, Ordering::Relaxed);
        *self.last_error.lock() = Some("timeout");
        if should_spawn {
            self.spawn_refresh(entry.clone(), account, client);
        }
        // leader 已放弃本次等待:唤醒跟随者,让它们直接读当前快照。
        entry.finish();
    }

    fn spawn_refresh(
        self: &Arc<Self>,
        entry: Arc<CacheEntry>,
        account: Account,
        client: reqwest::Client,
    ) {
        let service = self.clone();
        tokio::spawn(async move {
            service.fetch_entry(entry.clone(), account, client).await;
            entry.state.lock().background_scheduled = false;
        });
    }

    async fn fetch_entry(
        self: &Arc<Self>,
        entry: Arc<CacheEntry>,
        account: Account,
        client: reqwest::Client,
    ) {
        let guard = entry.in_flight.clone().lock_owned().await;
        self.fetch_locked(entry, account, client, guard).await;
    }

    /// 已持有发请求权的一方才真正发请求;无论成功失败都唤醒跟随者。
    async fn fetch_locked(
        self: &Arc<Self>,
        entry: Arc<CacheEntry>,
        account: Account,
        client: reqwest::Client,
        _guard: tokio::sync::OwnedMutexGuard<()>,
    ) {
        let identity = FeatureIdentity::new(&account);
        {
            let state = entry.state.lock();
            if state.identity != identity {
                drop(state);
                entry.finish();
                return;
            }
            if state.attempted && Instant::now() < state.next_refresh {
                drop(state);
                entry.finish();
                return;
            }
        }
        let result = tokio::time::timeout(FETCH_TIMEOUT, self.fetcher.fetch(&client, &account))
            .await
            .map_err(|_| FeatureFetchError::new("timeout", "feature 拉取超过 5 秒".into()))
            .and_then(|result| result);
        let mut state = entry.state.lock();
        if state.identity != identity {
            drop(state);
            entry.finish();
            return;
        }
        match result {
            Ok(config) => {
                state.config = config;
                state.succeeded = true;
                state.last_error = None;
                state.next_refresh = Instant::now() + SUCCESS_TTL;
                *self.last_error.lock() = None;
            }
            Err(error) => {
                tracing::warn!(kind = error.kind, detail = %error.message, "feature 拉取失败，沿用上一次结果或本地默认");
                state.last_error = Some(error.kind);
                state.next_refresh = Instant::now() + FAILURE_BACKOFF;
                self.failures_total.fetch_add(1, Ordering::Relaxed);
                *self.last_error.lock() = Some(error.kind);
            }
        }
        state.attempted = true;
        drop(state);
        entry.finish();
    }

    /// 请求日志渲染只读当前快照;这里绝不因日志路径补发上游请求。
    pub(crate) fn cached(&self, account: &Account) -> FeatureConfig {
        let identity = FeatureIdentity::new(account);
        self.entries
            .lock()
            .get(&account.account_id)
            .and_then(|entry| {
                let state = entry.state.lock();
                (state.identity == identity).then(|| state.config.clone())
            })
            .unwrap_or_default()
    }

    pub(crate) fn health_snapshot(&self) -> serde_json::Value {
        let mut fetched_accounts = 0usize;
        let mut failed_accounts = 0usize;
        let mut main = [0usize; 3];
        let mut auxiliary = [0usize; 3];
        let now = Instant::now();
        for entry in self.entries.lock().values() {
            let state = entry.state.lock();
            if now.duration_since(state.last_resolve) >= ENTRY_IDLE_TTL {
                continue;
            }
            if state.succeeded {
                fetched_accounts += 1;
            }
            if state.last_error.is_some() {
                failed_accounts += 1;
            }
            let index = |group| match group {
                ProtocolGroup::CreateResponse => 0,
                ProtocolGroup::Disabled => 1,
                ProtocolGroup::Unknown => 2,
            };
            main[index(state.config.protocol_group(CREATE_RESPONSE_API))] += 1;
            auxiliary[index(state.config.protocol_group(CREATE_RESPONSE_API_AUXILIARY))] += 1;
        }
        let counts = |v: [usize; 3]| serde_json::json!({"create_response": v[0], "disabled": v[1], "unknown": v[2]});
        serde_json::json!({
            "fetched_accounts": fetched_accounts,
            "create_response_api": counts(main),
            "create_response_api_auxiliary": counts(auxiliary),
            "failed_accounts": failed_accounts,
            "fetch_failures_total": self.failures_total.load(Ordering::Relaxed),
            "last_error_type": *self.last_error.lock(),
        })
    }
}

#[cfg(test)]
mod tests;
