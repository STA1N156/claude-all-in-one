use std::collections::{BTreeMap, HashMap};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use gw_core::account::{Account, FieldSpec, FieldType};
use gw_core::error::{RequestDelivery, UpstreamError, UpstreamErrorKind};
use gw_core::model::ModelInfo;
use gw_core::provider::{
    AccountQuota, CallCtx, ChatRequest, ChatStream, ChatUsage, NativeItem, NativeRequest,
    NativeStream, Provider,
};
use serde_json::Value;

use crate::auth::{map_transport_error, refresh_account, RefreshReason};
use crate::companion;
use crate::config::CodexConfig;
use crate::identity::CodexIdentity;
use crate::quota::{fetch_account_quota, windows_from_snapshots};
use crate::transport::stream::RateLimitSnapshot;
use crate::transport::session::{CodexSessionManager, SessionRequest};

static ACCOUNT_SCHEMA: &[FieldSpec] = &[
    FieldSpec::new("access_token", "Access Token", FieldType::Password, true),
    FieldSpec::new("refresh_token", "Refresh Token", FieldType::Password, true),
    FieldSpec::new("id_token", "ID Token", FieldType::Password, true),
    FieldSpec::new(
        "chatgpt_account_id",
        "ChatGPT Account ID",
        FieldType::String,
        true,
    ),
    FieldSpec::new("expires_at", "Expires At", FieldType::String, false),
    FieldSpec::new("proxy", "HTTP/HTTPS 代理（必填）", FieldType::String, true),
    FieldSpec::new(
        "codex_installation_id",
        "Codex Installation ID",
        FieldType::String,
        false,
    ),
    FieldSpec::new(
        "codex_originator",
        "Codex Originator",
        FieldType::String,
        false,
    ),
    FieldSpec::new(
        "codex_client_version",
        "Codex Client Version",
        FieldType::String,
        false,
    ),
    FieldSpec::new("codex_os_type", "Codex OS Type", FieldType::String, false),
    FieldSpec::new(
        "codex_os_version",
        "Codex OS Version",
        FieldType::String,
        false,
    ),
    FieldSpec::new("codex_arch", "Codex Arch", FieldType::String, false),
    FieldSpec::new("codex_terminal", "Codex Terminal", FieldType::String, false),
    FieldSpec::new("codex_timezone", "Codex Timezone", FieldType::String, false),
    FieldSpec::new("codex_home_dir", "Codex Home Dir", FieldType::String, false),
];

#[derive(Clone)]
struct CachedQuota {
    quota: AccountQuota,
    fetched_at: std::time::Instant,
}

type SessionKey = (String, String);
type SharedSession = Arc<tokio::sync::Mutex<CodexSessionManager>>;
type RenderedPayload = Arc<Mutex<Option<String>>>;

pub struct CodexProvider {
    config: CodexConfig,
    sessions: Mutex<HashMap<SessionKey, SharedSession>>,
    rendered_payloads: Mutex<HashMap<SessionKey, (RenderedPayload, std::time::Instant)>>,
    quotas: Arc<Mutex<HashMap<String, CachedQuota>>>,
    updates: Mutex<Vec<(String, BTreeMap<String, Value>)>>,
    companion_state: Arc<companion::CompanionState>,
    companion_enabled: AtomicBool,
    last_session_reap: Mutex<Option<std::time::Instant>>,
    refresh_locks: Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
    refreshed_accounts: Mutex<HashMap<String, Account>>,
    /// 每号配额**代际**(用重置卡时递增)。任何写配额缓存的路径(wham/usage 查询、推理流
    /// 结束时的 rate-limit 快照)都在开始时记下代际,写入时**在 `quotas` 锁内**再比对,
    /// 代际变了就不写:用卡前已在途的旧查询/旧流晚到也盖不掉新快照(Kimi 审查 M5)。
    /// 锁序固定 `quotas` → `quota_gens`。
    quota_gens: Arc<Mutex<HashMap<String, u64>>>,
}

impl CodexProvider {
    pub fn from_config(cfg: &Value) -> anyhow::Result<Self> {
        let mut config = CodexConfig::default();
        if let Some(enabled) = cfg.get("codex_companion_enabled").and_then(Value::as_bool) {
            config.companion_enabled = enabled;
        }
        Ok(Self::new(config))
    }

    pub fn new(config: CodexConfig) -> Self {
        let companion_enabled = config.companion_enabled;
        Self {
            config,
            sessions: Mutex::new(HashMap::new()),
            rendered_payloads: Mutex::new(HashMap::new()),
            quotas: Arc::new(Mutex::new(HashMap::new())),
            updates: Mutex::new(Vec::new()),
            companion_state: Arc::new(companion::CompanionState::new()),
            companion_enabled: AtomicBool::new(companion_enabled),
            last_session_reap: Mutex::new(None),
            refresh_locks: Mutex::new(HashMap::new()),
            refreshed_accounts: Mutex::new(HashMap::new()),
            quota_gens: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    fn refresh_lock(&self, account_id: &str) -> Arc<tokio::sync::Mutex<()>> {
        self.refresh_locks
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .entry(account_id.to_owned())
            .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(())))
            .clone()
    }

    fn identity(&self, account: &Account) -> CodexIdentity {
        match CodexIdentity::from_extra(&account.extra.clone().into_iter().collect()) {
            Ok(identity) => identity,
            Err(_) => {
                let identity = CodexIdentity::generate(&account.account_id);
                self.updates
                    .lock()
                    .unwrap_or_else(|poison| poison.into_inner())
                    .push((
                        account.account_id.clone(),
                        identity.to_extra().into_iter().collect(),
                    ));
                identity
            }
        }
    }

    async fn recover_unauthorized(&self, account: &Account) -> Result<Account, UpstreamError> {
        let lock = self.refresh_lock(&account.account_id);
        let _guard = lock.lock().await;
        let rejected_token = account.extra_str("access_token");
        let refreshed = self
            .refreshed_accounts
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .get(&account.account_id)
            .cloned()
            .filter(|latest| latest.extra_str("access_token") != rejected_token);
        let refreshed = match refreshed {
            Some(latest) => latest,
            None => {
                let refreshed = refresh_account(
                    account,
                    &self.config,
                    RefreshReason::UnauthorizedRecovery,
                )
                .await?;
                self.refreshed_accounts
                    .lock()
                    .unwrap_or_else(|poison| poison.into_inner())
                    .insert(account.account_id.clone(), refreshed.clone());
                self.updates
                    .lock()
                    .unwrap_or_else(|poison| poison.into_inner())
                    .push((refreshed.account_id.clone(), refreshed.extra.clone()));
                refreshed
            }
        };
        self.companion_state.update_account(&refreshed);
        self.sessions
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .retain(|(account_id, _), _| account_id != &account.account_id);
        self.rendered_payloads
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .retain(|(account_id, _), _| account_id != &account.account_id);
        Ok(refreshed)
    }

    async fn run_native(
        &self,
        request: NativeRequest,
        ctx: &CallCtx,
        account: &Account,
    ) -> Result<NativeStream, UpstreamError> {
        // 发包之前记下配额代际:流结束写 rate-limit 快照时比对,期间用过重置卡就不写(旧窗口)。
        let quota_gen = self.quota_gen(&account.account_id);
        self.reap_sessions(false);
        let identity = self.identity(account);
        let thread_id = thread_id(&request, ctx);
        let turn_id = turn_id(&request);
        let transport = self.config.transport_for_account(account)?;
        let (body, fixes) = crate::native_body::normalize_native_body(&request.body);
        let analytics_facts = crate::analytics::RequestFacts::from_body(&body, &request.model);
        let diag_effort = crate::diag::requested_effort(&body);
        if !fixes.is_empty() {
            tracing::info!(
                model = %request.model,
                wrapped_string_input = fixes.wrapped_string_input,
                dropped_lite_tools = ?fixes.dropped_lite_tools,
                "codex 原生请求体已按上游兼容整形"
            );
        }
        let session_request = SessionRequest {
            account_id: account
                .extra_str("chatgpt_account_id")
                .ok_or_else(|| UpstreamError::bad_request("codex 缺少 chatgpt_account_id"))?
                .to_owned(),
            thread_id: thread_id.clone(),
            turn_id: turn_id.clone(),
            identity: identity.clone(),
            access_token: account
                .extra_str("access_token")
                .ok_or_else(|| UpstreamError::bad_request("codex 缺少 access_token"))?
                .to_owned(),
            client_headers: request.headers.clone(),
            body: body.into_owned(),
        };
        let session_key = (account.account_id.clone(), thread_id.clone());
        let manager = self
            .sessions
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .entry(session_key.clone())
            .or_insert_with(|| {
                Arc::new(tokio::sync::Mutex::new(CodexSessionManager::new(
                    transport,
                    self.config.endpoints(),
                )))
            })
            .clone();
        let request_key = (account.account_id.clone(), request.request_id.clone());
        if let Ok(manager) = manager.try_lock() {
            self.rendered_payloads
                .lock()
                .unwrap_or_else(|poison| poison.into_inner())
                .insert(
                    request_key,
                    (manager.rendered_payload(), std::time::Instant::now()),
                );
        }
        let companion_ctx = companion::CompanionCtx {
            config: self.config.clone(),
            account: Arc::new(account.clone()),
            identity: identity.clone(),
            thread_id: thread_id.clone(),
            enabled: self.companion_enabled.load(Ordering::Relaxed),
            state: Arc::clone(&self.companion_state),
        };
        companion::begin_request(&companion_ctx, analytics_facts.as_ref());
        // 观察者先建:建流失败(上游拒绝)时它随 `?` 被丢弃,按失败计入本轮。
        let mut observer = companion::SamplingObserver::new(companion_ctx, analytics_facts);
        let diag_started = std::time::Instant::now();
        let session = match CodexSessionManager::stream(manager, session_request).await {
            Ok(session) => session,
            Err(error) => {
                observer.fail();
                let delivery = delivery_for_start_error(&error);
                return Err(map_transport_error(error).with_delivery(delivery));
            }
        };
        let response_headers = session.response_headers().to_vec();
        let account_id = account.account_id.clone();
        let quotas = Arc::clone(&self.quotas);
        let quota_gens = Arc::clone(&self.quota_gens);
        // 降级诊断(见 crate::diag):回包模型名不再可信,按请求收集其余线索。
        let mut diag = crate::diag::CodexDiag::new(diag_started, &response_headers, &request.model);
        let stream = async_stream::try_stream! {
            let mut observer = observer;
            yield NativeItem::ResponseHeaders(response_headers);
            let mut session = session;
            while let Some(event) = futures::StreamExt::next(&mut session).await {
                let event = match event {
                    Ok(event) => event,
                    Err(error) => {
                        observer.fail();
                        Err(map_transport_error(error).with_delivery(RequestDelivery::Submitted))?;
                        unreachable!("上一行已返回错误")
                    }
                };
                observer.observe(&event);
                diag.observe(&event.event_type, &event.json);
                yield NativeItem::Frame(bytes::Bytes::from(event.to_sse()));
            }
            let Some(outcome) = session.take_outcome() else {
                observer.fail();
                Err(UpstreamError::new(UpstreamErrorKind::ServerError, "codex 流结束但缺少完成状态"))?;
                unreachable!("上一行已返回错误")
            };
            cache_quota(&quotas, &quota_gens, &account_id, quota_gen, &outcome.rate_limits);
            let transport = match outcome.transport {
                crate::transport::session::SessionTransport::WebSocket => "ws",
                crate::transport::session::SessionTransport::Http => "http",
            };
            diag.log(&account_id, diag_effort.as_deref(), transport, outcome.usage.as_ref());
            observer.finish(outcome.usage.as_ref());
            if let Some(usage) = outcome.usage {
                yield NativeItem::Usage(ChatUsage {
                    input_tokens: usage.input_tokens,
                    output_tokens: usage.output_tokens,
                    cache_read_tokens: usage.cached_input_tokens,
                    cache_creation_tokens: 0,
                    real_cache_read_tokens: 0,
                    metering_credit: 0.0,
                });
            }
        };
        let stream: NativeStream = Box::pin(stream);
        Ok(stream)
    }

    fn reap_sessions(&self, force: bool) {
        let now = std::time::Instant::now();
        {
            let mut last = self
                .last_session_reap
                .lock()
                .unwrap_or_else(|poison| poison.into_inner());
            if !force
                && last.is_some_and(|at| now.duration_since(at) < self.config.session_reap_interval)
            {
                return;
            }
            *last = Some(now);
        }
        let idle_timeout = self.config.transport.idle_timeout;
        let mut remove = Vec::new();
        let mut connections = Vec::new();
        {
            let mut sessions = self.sessions.lock().unwrap_or_else(|poison| poison.into_inner());
            for (key, manager) in sessions.iter() {
                let Ok(mut manager) = manager.try_lock() else {
                    continue;
                };
                if now.duration_since(manager.last_activity()) >= idle_timeout {
                    remove.push(key.clone());
                    if let Some(connection) = manager.take_connection_for_reap() {
                        connections.push(connection);
                    }
                }
            }
            let excess = sessions.len().saturating_sub(self.config.session_lru_limit.max(1));
            if excess > 0 {
                let mut candidates = sessions
                    .iter()
                    .filter(|(key, _)| !remove.contains(key))
                    .filter_map(|(key, manager)| {
                        manager.try_lock().ok().map(|locked| {
                            (key.clone(), locked.last_activity(), manager.clone())
                        })
                    })
                    .collect::<Vec<_>>();
                candidates.sort_by_key(|(_, last_activity, _)| *last_activity);
                for (key, _, manager) in candidates.into_iter().take(excess) {
                    if let Some(connection) = manager
                        .try_lock()
                        .ok()
                        .and_then(|mut manager| manager.take_connection_for_reap())
                    {
                        connections.push(connection);
                    }
                    remove.push(key);
                }
            }
            for key in remove {
                sessions.remove(&key);
                self.companion_state.remove_thread(&key.0, &key.1);
            }
        }
        {
            let mut payloads = self
                .rendered_payloads
                .lock()
                .unwrap_or_else(|poison| poison.into_inner());
            payloads.retain(|_, (_, created_at)| now.duration_since(*created_at) < idle_timeout);
            let cap = self.config.session_lru_limit.max(1) * 2;
            if payloads.len() > cap {
                let mut entries = payloads
                    .iter()
                    .map(|(key, (_, created_at))| (key.clone(), *created_at))
                    .collect::<Vec<_>>();
                entries.sort_by_key(|(_, created_at)| *created_at);
                for (key, _) in entries.into_iter().take(payloads.len() - cap) {
                    payloads.remove(&key);
                }
            }
        }
        for mut connection in connections {
            if let Ok(handle) = tokio::runtime::Handle::try_current() {
                handle.spawn(async move {
                    connection.close().await;
                });
            }
        }
    }

    #[doc(hidden)]
    pub fn reap_sessions_now(&self) {
        self.reap_sessions(true);
    }

    #[doc(hidden)]
    pub fn session_resource_counts_for_test(&self) -> (usize, usize, usize) {
        (
            self.sessions.lock().unwrap_or_else(|poison| poison.into_inner()).len(),
            self.rendered_payloads
                .lock()
                .unwrap_or_else(|poison| poison.into_inner())
                .len(),
            self.companion_state.thread_count(),
        )
    }

    fn rendered_payload(&self, account_id: &str, request_id: Option<&str>) -> Option<String> {
        let mut payloads = self
            .rendered_payloads
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        let key = if let Some(request_id) = request_id {
            (account_id.to_owned(), request_id.to_owned())
        } else {
            payloads
                .keys()
                .find(|(account, _)| account == account_id)
                .cloned()?
        };
        let (payload, _) = payloads.remove(&key)?;
        let rendered = payload.lock().unwrap_or_else(|poison| poison.into_inner()).take();
        rendered
    }

    /// 该号当前的配额代际(写缓存前在开始处记下)。
    fn quota_gen(&self, account_id: &str) -> u64 {
        current_gen(&self.quota_gens, account_id)
    }

    /// 作废该号的配额快照:同一临界区内递增代际并删缓存。
    fn invalidate_quota(&self, account_id: &str) {
        let mut quotas = self.quotas.lock().unwrap_or_else(|poison| poison.into_inner());
        *self
            .quota_gens
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .entry(account_id.to_owned())
            .or_insert(0) += 1;
        quotas.remove(account_id);
    }

    fn cached_quota(&self, account_id: &str) -> Option<CachedQuota> {
        self.quotas
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .get(account_id)
            .cloned()
    }
}

#[async_trait]
impl Provider for CodexProvider {
    fn family(&self) -> &'static str {
        "codex"
    }

    fn account_schema(&self) -> &'static [FieldSpec] {
        ACCOUNT_SCHEMA
    }

    fn validate_account(&self, account: &Account) -> Result<(), UpstreamError> {
        self.config.validate_account(account)
    }

    fn validate_on_load(&self) -> bool {
        true
    }

    async fn list_models(&self) -> Result<Vec<ModelInfo>, UpstreamError> {
        let catalog: Value =
            serde_json::from_str(include_str!("../vendor/models-manager/models.json"))
                .map_err(|error| UpstreamError::new(UpstreamErrorKind::Other, error.to_string()))?;
        let models = catalog["models"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|model| model["visibility"] == "list")
            .map(|model| ModelInfo {
                id: model["slug"].as_str().unwrap_or_default().to_owned(),
                display_name: model["display_name"].as_str().map(ToOwned::to_owned),
                context_length: model["context_window"].as_u64().map(|value| value as u32),
                supports_thinking: true,
                supports_tools: true,
                supports_vision: model["input_modalities"]
                    .as_array()
                    .is_some_and(|items| items.iter().any(|item| item == "image")),
            })
            .collect();
        Ok(models)
    }

    async fn chat(&self, _req: ChatRequest, _ctx: &CallCtx) -> Result<ChatStream, UpstreamError> {
        Err(UpstreamError::bad_request(
            "codex 通道仅支持原生 /v1/responses，不支持 /v1/messages",
        ))
    }

    fn native_responses(&self) -> bool {
        true
    }

    fn openai_wire(&self) -> bool {
        true
    }

    async fn chat_native(
        &self,
        req: NativeRequest,
        ctx: &CallCtx,
    ) -> Result<NativeStream, UpstreamError> {
        self.config.validate_account(&ctx.account)?;
        match self.run_native(req.clone(), ctx, &ctx.account).await {
            Ok(stream) => Ok(stream),
            Err(error)
                if error.kind == UpstreamErrorKind::TokenInvalid
                    && error.status_code == Some(401) =>
            {
                let refreshed = self.recover_unauthorized(&ctx.account).await?;
                self.run_native(req, ctx, &refreshed).await
            }
            Err(error) => Err(error),
        }
    }

    async fn refresh_auth(&self, account: &Account) -> Result<Account, UpstreamError> {
        refresh_account(account, &self.config, RefreshReason::ProactiveExpiry).await
    }

    fn poll_token_updates(&self) -> Vec<(String, BTreeMap<String, Value>)> {
        std::mem::take(
            &mut *self
                .updates
                .lock()
                .unwrap_or_else(|poison| poison.into_inner()),
        )
    }

    async fn account_quota(
        &self,
        account: &Account,
    ) -> Result<Option<AccountQuota>, UpstreamError> {
        // 代际必须在读旧缓存**之前**记下:这份旧缓存及其失败回写都绑定这个代际,
        // 读完缓存后才发生的用卡会让回写被拒(Kimi 三审 Medium-1)。
        let gen = self.quota_gen(&account.account_id);
        let cached = self.cached_quota(&account.account_id);
        if let Some(cached) = &cached {
            let used = cached.quota.percent_used;
            let ttl_secs = if used >= 99.0 {
                5
            } else if used >= 90.0 {
                15
            } else if used >= 75.0 {
                30
            } else {
                60
            };
            if cached.fetched_at.elapsed().as_secs() < ttl_secs {
                return Ok(Some(cached.quota.clone()));
            }
        }
        match fetch_account_quota(account, &self.config).await {
            Ok(quota) => {
                // 查询途中该号用过重置卡:这份结果可能是用卡前的,不写缓存(照常返回给本次调用方)。
                store_quota_if_current(
                    &self.quotas,
                    &self.quota_gens,
                    &account.account_id,
                    gen,
                    CachedQuota { quota: quota.clone(), fetched_at: std::time::Instant::now() },
                );
                Ok(Some(quota))
            }
            Err(error) => {
                if let Some(mut cached) = cached {
                    // 失败也推进节流时刻，避免面板轮询把故障接口打爆；仍展示最后快照。
                    // 代际已变(期间用过卡)= 旧快照作废,不写回也不返回。
                    cached.fetched_at = std::time::Instant::now();
                    if store_quota_if_current(
                        &self.quotas,
                        &self.quota_gens,
                        &account.account_id,
                        gen,
                        cached.clone(),
                    ) {
                        return Ok(Some(cached.quota));
                    }
                }
                Err(error)
            }
        }
    }

    fn quota_is_local(&self) -> bool {
        true
    }

    fn reset_credit_supported(&self) -> bool {
        true
    }

    async fn consume_reset_credit(
        &self,
        account: &Account,
        redeem_request_id: &str,
    ) -> Result<gw_core::provider::ResetCreditOutcome, UpstreamError> {
        // 发出前、拿到结果后各作废一次:任何与用卡交错的旧配额查询都写不回缓存。
        self.invalidate_quota(&account.account_id);
        let result =
            crate::reset_credit::consume_reset_credit(account, &self.config, redeem_request_id).await;
        self.invalidate_quota(&account.account_id);
        let outcome = result?;
        // 立刻真打一次 wham/usage 写入新快照(代际在两次作废之后记下,允许写回),
        // 调用方随后读到的就是用卡后的额度与卡数。失败不影响用卡结果。
        let gen = self.quota_gen(&account.account_id);
        match fetch_account_quota(account, &self.config).await {
            Ok(quota) => {
                store_quota_if_current(
                    &self.quotas,
                    &self.quota_gens,
                    &account.account_id,
                    gen,
                    CachedQuota { quota, fetched_at: std::time::Instant::now() },
                );
            }
            Err(error) => {
                tracing::warn!(account = %account.account_id, "重置卡后回读额度失败: {error}");
            }
        }
        Ok(outcome)
    }

    fn render_upstream_payload(&self, req: &ChatRequest, account: &Account) -> Option<String> {
        let _ = req;
        self.rendered_payload(&account.account_id, None)
    }

    fn render_native_upstream_payload(
        &self,
        req: &NativeRequest,
        account: &Account,
    ) -> Option<String> {
        self.rendered_payload(&account.account_id, Some(&req.request_id))
    }

    fn refresh_lead_secs(&self) -> u64 {
        300
    }

    fn apply_hot_settings(&self, settings: &Value) -> Result<(), String> {
        if let Some(enabled) = settings
            .get("codex_companion_enabled")
            .and_then(Value::as_bool)
        {
            self.companion_enabled.store(enabled, Ordering::Relaxed);
        }
        Ok(())
    }

    fn hot_settings_supported(&self) -> bool {
        true
    }
}

fn delivery_for_start_error(error: &crate::transport::TransportError) -> RequestDelivery {
    use crate::transport::TransportError as E;
    match error {
        E::RequestWritten(_) => RequestDelivery::Unknown,
        E::UpstreamStatus { status, .. } => {
            if (400..500).contains(status) {
                RequestDelivery::NotSubmitted
            } else {
                RequestDelivery::Unknown
            }
        }
        E::UpstreamEvent { status, body } => {
            if status.is_some_and(|status| (400..500).contains(&status))
                || known_pre_generation_error(body)
            {
                RequestDelivery::NotSubmitted
            } else {
                RequestDelivery::Unknown
            }
        }
        E::Io(_)
        | E::Timeout
        | E::Tls(_)
        | E::Url(_)
        | E::Http(_)
        | E::WebSocket(_)
        | E::PreviousResponseNotFound
        | E::WebSocketConnectionLimitReached => RequestDelivery::NotSubmitted,
        E::Json(_) | E::Rewrite(_) | E::Protocol(_) => RequestDelivery::Unknown,
    }
}

fn known_pre_generation_error(body: &str) -> bool {
    let Ok(value) = serde_json::from_str::<Value>(body) else {
        return false;
    };
    value
        .pointer("/error/code")
        .or_else(|| value.pointer("/response/error/code"))
        .and_then(Value::as_str)
        .is_some_and(|code| {
            matches!(
                code,
                "usage_limit_reached"
                    | "context_length_exceeded"
                    | "model_not_found"
                    | "previous_response_not_found"
                    | "websocket_connection_limit_reached"
                    | "deactivated_workspace"
                    | "account_deactivated"
                    | "account_suspended"
            )
        })
}

fn current_gen(gens: &Mutex<HashMap<String, u64>>, account_id: &str) -> u64 {
    gens.lock()
        .unwrap_or_else(|poison| poison.into_inner())
        .get(account_id)
        .copied()
        .unwrap_or(0)
}

/// 代际没变才写入(比对与写入在同一把 `quotas` 锁内,锁序 quotas → gens)。返回是否写入。
fn store_quota_if_current(
    quotas: &Mutex<HashMap<String, CachedQuota>>,
    gens: &Mutex<HashMap<String, u64>>,
    account_id: &str,
    gen: u64,
    cached: CachedQuota,
) -> bool {
    let mut quotas = quotas.lock().unwrap_or_else(|poison| poison.into_inner());
    if current_gen(gens, account_id) != gen {
        return false;
    }
    quotas.insert(account_id.to_owned(), cached);
    true
}

fn cache_quota(
    quotas: &Mutex<HashMap<String, CachedQuota>>,
    gens: &Mutex<HashMap<String, u64>>,
    account_id: &str,
    gen: u64,
    snapshots: &[RateLimitSnapshot],
) {
    let windows = windows_from_snapshots(snapshots);
    if windows.is_empty() {
        return;
    }
    // 流内的 rate-limit 快照只带窗口:标签、档位、重置卡张数沿用上一份 wham/usage 的结果,
    // 否则每次普通推理都会把卡数抹成「不知道」(Kimi 审查 L1)。同一把锁内读改写;
    // 流开始后该号用过重置卡(代际变了)就不写,旧窗口不能盖掉用卡后的快照。
    let mut quotas = quotas.lock().unwrap_or_else(|poison| poison.into_inner());
    if current_gen(gens, account_id) != gen {
        return;
    }
    let previous = quotas.get(account_id).map(|cached| &cached.quota);
    let mut quota = AccountQuota::from_windows(windows, previous.and_then(|q| q.currency.clone()));
    quota.plan_tier = previous.and_then(|q| q.plan_tier.clone());
    quota.reset_credits = previous.and_then(|q| q.reset_credits);
    quotas.insert(
        account_id.to_owned(),
        CachedQuota { quota, fetched_at: std::time::Instant::now() },
    );
}

fn thread_id(request: &NativeRequest, ctx: &CallCtx) -> String {
    for candidate in ["thread-id", "session-id"] {
        if let Some(value) = request
            .headers
            .iter()
            .find(|(name, _)| name.eq_ignore_ascii_case(candidate))
            .map(|(_, value)| value.clone())
        {
            return value;
        }
    }
    if !ctx.session_id.is_empty() {
        return ctx.session_id.clone();
    }
    serde_json::from_str::<Value>(&request.body)
        .ok()
        .and_then(|body| body["prompt_cache_key"].as_str().map(ToOwned::to_owned))
        .unwrap_or_else(|| uuid::Uuid::new_v4().to_string())
}

fn turn_id(request: &NativeRequest) -> String {
    serde_json::from_str::<Value>(&request.body)
        .ok()
        .and_then(|body| {
            body["client_metadata"]["turn_id"]
                .as_str()
                .map(ToOwned::to_owned)
        })
        .unwrap_or_else(|| uuid::Uuid::new_v4().to_string())
}


#[cfg(test)]
mod tests {
    use super::*;
    use crate::transport::TransportError;

    fn weekly_snapshot(pct: f64) -> RateLimitSnapshot {
        RateLimitSnapshot {
            limit_id: "codex".into(),
            primary: Some(crate::transport::stream::RateLimitWindow {
                used_percent: pct,
                window_minutes: Some(10080),
                reset_at: Some(1),
            }),
            secondary: None,
        }
    }

    /// 流内 rate-limit 快照只更新窗口,不能把 wham/usage 读到的卡数/档位抹掉(Kimi L1)。
    #[test]
    fn stream_snapshot_keeps_reset_credits_label_and_tier() {
        let quotas = Mutex::new(HashMap::new());
        let mut first = AccountQuota::from_windows(Vec::new(), Some("PROLITE".into()));
        first.plan_tier = Some("Pro".into());
        first.reset_credits = Some(2);
        quotas.lock().unwrap().insert(
            "a".to_string(),
            CachedQuota { quota: first, fetched_at: std::time::Instant::now() },
        );
        let gens = Mutex::new(HashMap::new());
        cache_quota(&quotas, &gens, "a", 0, &[weekly_snapshot(40.0)]);
        let q = quotas.lock().unwrap().get("a").unwrap().quota.clone();
        assert_eq!(q.reset_credits, Some(2));
        assert_eq!(q.plan_tier.as_deref(), Some("Pro"));
        assert_eq!(q.currency.as_deref(), Some("PROLITE"));
        assert_eq!(q.percent_used, 40.0);
        // 没有上一份时就是不知道
        cache_quota(&quotas, &gens, "b", 0, &[weekly_snapshot(10.0)]);
        assert_eq!(quotas.lock().unwrap().get("b").unwrap().quota.reset_credits, None);
    }

    /// 用卡递增代际:代际变化前开始的查询 / 推理流不得写回,之后开始的可以(Kimi M5)。
    #[test]
    fn quota_generation_blocks_stale_writers_from_queries_and_streams() {
        let p = CodexProvider::new(CodexConfig::default());
        let old_gen = p.quota_gen("a");
        p.quotas.lock().unwrap().insert(
            "a".to_string(),
            CachedQuota {
                quota: AccountQuota::from_windows(Vec::new(), None),
                fetched_at: std::time::Instant::now(),
            },
        );
        p.invalidate_quota("a");
        assert!(p.cached_quota("a").is_none(), "作废即删缓存");
        let new_gen = p.quota_gen("a");
        assert_ne!(old_gen, new_gen);

        // 旧查询晚到:不写
        let stale = CachedQuota { quota: AccountQuota::from_windows(Vec::new(), None), fetched_at: std::time::Instant::now() };
        assert!(!store_quota_if_current(&p.quotas, &p.quota_gens, "a", old_gen, stale));
        assert!(p.cached_quota("a").is_none());
        // 旧推理流晚到:不写
        cache_quota(&p.quotas, &p.quota_gens, "a", old_gen, &[weekly_snapshot(100.0)]);
        assert!(p.cached_quota("a").is_none(), "用卡前开始的流不得写回 100% 旧窗口");
        // 新查询:写
        let mut fresh = AccountQuota::from_windows(Vec::new(), None);
        fresh.reset_credits = Some(1);
        assert!(store_quota_if_current(&p.quotas, &p.quota_gens, "a", new_gen, CachedQuota { quota: fresh, fetched_at: std::time::Instant::now() }));
        // 新流:写,且保留卡数
        cache_quota(&p.quotas, &p.quota_gens, "a", new_gen, &[weekly_snapshot(3.0)]);
        let q = p.cached_quota("a").unwrap().quota;
        assert_eq!((q.percent_used, q.reset_credits), (3.0, Some(1)));
        assert_eq!(p.quota_gen("b"), 0, "别的号不受影响");
    }

    #[test]
    fn start_delivery_distinguishes_rejection_connection_and_written_request() {
        for status in [400, 401, 402, 403, 404, 408, 409, 413, 422, 429] {
            assert_eq!(
                delivery_for_start_error(&TransportError::UpstreamStatus {
                    status,
                    message: String::new(),
                }),
                RequestDelivery::NotSubmitted
            );
            assert_eq!(
                delivery_for_start_error(&TransportError::UpstreamEvent {
                    status: Some(status),
                    body: "{}".to_owned(),
                }),
                RequestDelivery::NotSubmitted
            );
        }
        for error in [
            TransportError::Timeout,
            TransportError::Tls("tls".to_owned()),
            TransportError::Url("url".to_owned()),
            TransportError::Http("connect".to_owned()),
            TransportError::WebSocket("connect".to_owned()),
            TransportError::Io(std::io::Error::new(std::io::ErrorKind::ConnectionRefused, "refused")),
        ] {
            assert_eq!(delivery_for_start_error(&error), RequestDelivery::NotSubmitted);
        }
        assert_eq!(
            delivery_for_start_error(&TransportError::UpstreamStatus {
                status: 500,
                message: String::new(),
            }),
            RequestDelivery::Unknown
        );
        assert_eq!(
            delivery_for_start_error(&TransportError::RequestWritten(Box::new(
                TransportError::Timeout,
            ))),
            RequestDelivery::Unknown
        );
        assert_eq!(
            delivery_for_start_error(&TransportError::UpstreamEvent {
                status: None,
                body: r#"{"error":{"code":"usage_limit_reached"}}"#.to_owned(),
            }),
            RequestDelivery::NotSubmitted
        );
        assert_eq!(
            delivery_for_start_error(&TransportError::UpstreamEvent {
                status: None,
                body: r#"{"error":{"message":"token count 1401"}}"#.to_owned(),
            }),
            RequestDelivery::Unknown
        );
    }
}
