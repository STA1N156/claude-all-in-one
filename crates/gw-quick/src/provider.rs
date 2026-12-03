use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use gw_core::account::{Account, FieldSpec, FieldType};
use gw_core::error::{RequestDelivery, UpstreamError};
use gw_core::model::ModelInfo;
use gw_core::provider::{AccountQuota, CallCtx, ChatRequest, ChatStream, Provider};
use serde_json::Value;
use sha2::{Digest, Sha256};
use tokio::sync::Mutex as AsyncMutex;
use tokio::time::Instant;

use crate::config::QuickConfig;
use crate::memory::MemoryGate;
use crate::models::{catalog, resolve_model};
use crate::session_map::{plan_turn, CanonicalRequest, TurnPlan};
use crate::stream::{StreamControl, StreamConverter};
use crate::tools::{
    tool_error_frame, tool_timeout_frame, ToolRegistry, ToolTracker, UnavailableToolCall,
};
use crate::transport::{reject_control_event, upstream_event_error, QuickConnection};

static ACCOUNT_SCHEMA: &[FieldSpec] = &[
    FieldSpec::new("access_token", "Access Token", FieldType::Password, true),
    FieldSpec::new(
        "refresh_token",
        "Rolling Refresh Token",
        FieldType::Password,
        true,
    ),
    FieldSpec::new("client_id", "IdC Client ID", FieldType::String, true),
    FieldSpec::new(
        "client_secret",
        "IdC Client Secret",
        FieldType::Password,
        true,
    ),
    FieldSpec::new("expires_at", "Expires At", FieldType::String, false),
    FieldSpec::new("region", "IdC Region", FieldType::String, true),
    FieldSpec::new("tenant_url", "Quick Tenant URL", FieldType::String, true),
    FieldSpec::new("ws_host", "Quick WSS Host", FieldType::String, true),
    FieldSpec::new("surface", "Quick Surface", FieldType::String, true),
    FieldSpec::new("actor_arn", "Quick Actor", FieldType::Password, true),
    FieldSpec::new("outpost_id", "Outpost ID(仅 MCP 模式必填)", FieldType::Password, false),
    FieldSpec::new("proxy", "固定 HTTP/HTTPS 代理", FieldType::String, false),
];

#[path = "provider_text.rs"]
mod text_chat;

type SharedSession = Arc<AsyncMutex<QuickSession>>;

/// 账号 `extra.quick_tool_mode`：缺省 = 纯文本工具（网关自己解析工具调用）；
/// `"mcp"` = 旧的官方 MCP 预注册映射。
fn uses_mcp_tools(account: &Account) -> bool {
    account.extra.get("quick_tool_mode").and_then(Value::as_str) == Some("mcp")
}

const MAX_UNAVAILABLE_TOOL_CALLS: u8 = 3;

#[derive(Default)]
struct UnavailableToolGuard {
    last_name: Option<String>,
    consecutive: u8,
}

impl UnavailableToolGuard {
    fn record(&mut self, name: &str) -> u8 {
        if self.last_name.as_deref() == Some(name) {
            self.consecutive = self.consecutive.saturating_add(1);
        } else {
            self.last_name = Some(name.to_owned());
            self.consecutive = 1;
        }
        self.consecutive
    }

    fn reset(&mut self) {
        self.last_name = None;
        self.consecutive = 0;
    }
}

#[derive(Debug)]
enum Phase {
    Ready,
    Running,
    AwaitingTools,
    Failed,
}

struct QuickSession {
    thread_id: String,
    confirmed: Vec<String>,
    /// 文本模式：上一轮实际下发的 assistant（正文 + tool_use id），下一轮核对回显。
    emitted: Option<crate::text_session::EmittedTurn>,
    connection: Option<QuickConnection>,
    phase: Phase,
    tools: ToolTracker,
    last_activity: Instant,
    connection_idle_since: Option<Instant>,
    maintenance: Arc<tokio::sync::Notify>,
    /// 本 thread 已上传并绑定的附件：内容 sha256 → 消息里的附件条目（换 thread 即作废）。
    attachments: HashMap<String, Value>,
}

impl QuickSession {
    fn new() -> Self {
        Self {
            thread_id: crate::convert::new_thread_id(),
            confirmed: Vec::new(),
            emitted: None,
            connection: None,
            phase: Phase::Ready,
            tools: ToolTracker::default(),
            last_activity: Instant::now(),
            connection_idle_since: None,
            maintenance: Arc::new(tokio::sync::Notify::new()),
            attachments: HashMap::new(),
        }
    }
}

pub struct QuickProvider {
    config: QuickConfig,
    sessions: Arc<Mutex<HashMap<(String, String), SharedSession>>>,
    memory: Arc<MemoryGate>,
}

impl QuickProvider {
    pub fn from_config(cfg: &Value, http: reqwest::Client) -> anyhow::Result<Self> {
        Ok(Self::new(QuickConfig::from_value(cfg, http)?))
    }

    pub fn new(config: QuickConfig) -> Self {
        Self {
            config,
            sessions: Arc::new(Mutex::new(HashMap::new())),
            memory: Arc::new(MemoryGate::default()),
        }
    }

    fn session(&self, account_id: &str, session_id: String) -> SharedSession {
        let key = (account_id.to_owned(), session_id);
        let mut sessions = self
            .sessions
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        if let Some(existing) = sessions.get(&key) {
            return existing.clone();
        }
        let shared = Arc::new(AsyncMutex::new(QuickSession::new()));
        sessions.insert(key.clone(), shared.clone());
        drop(sessions);
        Self::spawn_maintenance(
            &self.sessions,
            key,
            &shared,
            self.config.connection_idle_timeout,
            self.config.session_idle_timeout,
        );
        shared
    }

    fn spawn_maintenance(
        sessions: &Arc<Mutex<HashMap<(String, String), SharedSession>>>,
        key: (String, String),
        shared: &SharedSession,
        connection_idle_timeout: std::time::Duration,
        session_idle_timeout: std::time::Duration,
    ) {
        let sessions = Arc::downgrade(sessions);
        let shared = Arc::downgrade(shared);
        tokio::spawn(async move {
            let notify = {
                let Some(shared) = shared.upgrade() else {
                    return;
                };
                let notify = shared.lock().await.maintenance.clone();
                notify
            };
            let mut wait = connection_idle_timeout.min(session_idle_timeout);
            loop {
                tokio::select! {
                    _ = tokio::time::sleep(wait) => {}
                    _ = notify.notified() => {
                        wait = std::time::Duration::ZERO;
                        continue;
                    }
                }
                let (Some(sessions), Some(shared)) = (sessions.upgrade(), shared.upgrade()) else {
                    return;
                };
                let expired;
                {
                    let mut session = shared.lock().await;
                    let now = Instant::now();
                    expired = now.duration_since(session.last_activity) >= session_idle_timeout;
                    if expired {
                        Self::shutdown_connection(
                            &mut session,
                            "caio session expired; cancelling held tool call",
                        )
                        .await;
                    } else {
                        let connection_expired =
                            session.connection_idle_since.is_some_and(|since| {
                                now.duration_since(since) >= connection_idle_timeout
                            });
                        if connection_expired {
                            if let Some(mut connection) = session.connection.take() {
                                connection.close().await;
                            }
                            session.connection_idle_since = None;
                        }
                    }
                    if expired {
                        sessions
                            .lock()
                            .unwrap_or_else(|poison| poison.into_inner())
                            .remove(&key);
                    } else {
                        let session_remaining = session_idle_timeout
                            .saturating_sub(now.duration_since(session.last_activity));
                        let connection_remaining = session
                            .connection_idle_since
                            .map(|since| {
                                connection_idle_timeout.saturating_sub(now.duration_since(since))
                            })
                            .unwrap_or(session_idle_timeout);
                        wait = session_remaining.min(connection_remaining);
                    }
                }
                if expired {
                    return;
                }
            }
        });
    }

    async fn ensure_connection(
        &self,
        session: &mut QuickSession,
        account: &Account,
    ) -> Result<(), UpstreamError> {
        if session.connection.is_some() {
            return Ok(());
        }
        self.make_connection_room(&account.account_id).await;
        let connection = QuickConnection::connect(account, &self.config).await?;
        connection
            .send_event(&crate::convert::get_settings())
            .await?;
        session.connection = Some(connection);
        Ok(())
    }

    /// 新开连接前给本号腾位置：上游每号最多 5 条活动连接，超了直接拒（LimitExceededException）。
    /// 正在流式回答的会话锁被占着（try_lock 失败），算作占用；拿得到锁且连着的是空闲连接，
    /// 超额时从最久没用的开始关——thread 历史在服务端，下一轮重连即可续上。
    async fn make_connection_room(&self, account_id: &str) {
        let others = self
            .sessions
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .iter()
            .filter(|((account, _), _)| account == account_id)
            .map(|(_, shared)| shared.clone())
            .collect::<Vec<_>>();
        let mut busy = 0usize;
        let mut idle = Vec::new();
        for shared in others {
            match shared.try_lock_owned() {
                Ok(guard) if guard.connection.is_some() => idle.push(guard),
                Ok(_) => {}
                // 调用方自己的会话也在这里（锁在调用方手里），正好算上即将新开的那一条。
                Err(_) => busy += 1,
            }
        }
        let limit = self.config.max_connections_per_account;
        let mut open = busy + idle.len();
        if open <= limit {
            return;
        }
        // 没有 idle_since 却连着且锁空闲 = 流中途被客户端丢下的连接，最该先关（None 排最前）。
        idle.sort_by_key(|guard| guard.connection_idle_since);
        let mut closed = 0usize;
        for mut guard in idle {
            if open <= limit {
                break;
            }
            if let Some(mut connection) = guard.connection.take() {
                connection.close().await;
            }
            guard.connection_idle_since = None;
            open -= 1;
            closed += 1;
        }
        tracing::info!(account = %account_id, closed, busy, limit, "quick 连接数到上限，已关闭最久未用的空闲连接");
    }

    fn notify_maintenance(session: &QuickSession) {
        session.maintenance.notify_one();
    }

    async fn shutdown_connection(session: &mut QuickSession, tool_error: &str) {
        let pending = session.tools.drain();
        if let Some(mut connection) = session.connection.take() {
            for call_id in pending {
                let _ = connection
                    .send_event(&tool_error_frame(&call_id, tool_error))
                    .await;
            }
            connection.close().await;
        }
        session.connection_idle_since = None;
    }

    async fn reset_thread(&self, session: &mut QuickSession) {
        Self::shutdown_connection(session, "caio cancelled the held tool call").await;
        session.thread_id = crate::convert::new_thread_id();
        session.attachments.clear();
        session.confirmed.clear();
        session.emitted = None;
        session.phase = Phase::Ready;
    }

    async fn fail_thread(session: &mut QuickSession) {
        if let Some(connection) = session.connection.as_mut() {
            connection.close().await;
        }
        session.connection = None;
        session.connection_idle_since = None;
        session.confirmed.clear();
        session.emitted = None;
        session.phase = Phase::Ready;
        session.tools.drain();
    }

    async fn reject_unavailable_tool(
        session: &mut QuickSession,
        registry: &ToolRegistry,
        guard: &mut UnavailableToolGuard,
        call: &UnavailableToolCall,
    ) -> Result<(), UpstreamError> {
        let consecutive = guard.record(&call.name);
        let message = registry.unavailable_tool_message();
        tracing::info!(
            tool_name = %call.name,
            consecutive,
            "quick 模型调用本轮不可用工具，已返回工具错误"
        );
        let connection = session
            .connection
            .as_ref()
            .ok_or_else(|| UpstreamError::network("quick 不可用工具应答时连接已丢失"))?;
        connection
            .send_event(&tool_error_frame(&call.call_id, &message))
            .await?;
        if consecutive > MAX_UNAVAILABLE_TOOL_CALLS {
            return Err(UpstreamError::bad_request_visible(format!(
                "Quick 连续 {consecutive} 次调用不可用工具 {:?}，已终止本轮；{message}",
                call.name
            )));
        }
        Ok(())
    }

    fn spawn_timeout(shared: &SharedSession, call_id: String, timeout: std::time::Duration) {
        let weak = Arc::downgrade(shared);
        tokio::spawn(async move {
            tokio::time::sleep(timeout).await;
            let Some(shared) = weak.upgrade() else {
                return;
            };
            let mut session = shared.lock().await;
            let expired = session.tools.expire_due(Instant::now());
            if !expired.contains(&call_id) {
                return;
            }
            if let Some(connection) = session.connection.as_mut() {
                let _ = connection.send_event(&tool_timeout_frame(&call_id)).await;
            }
            session.phase = Phase::Failed;
            session.last_activity = Instant::now();
            Self::notify_maintenance(&session);
        });
    }
}

#[async_trait]
impl Provider for QuickProvider {
    fn family(&self) -> &'static str {
        "quick"
    }

    fn account_schema(&self) -> &'static [FieldSpec] {
        ACCOUNT_SCHEMA
    }

    fn validate_account(&self, account: &Account) -> Result<(), UpstreamError> {
        self.config.validate_account(account)?;
        ToolRegistry::from_account(account)?;
        Ok(())
    }

    fn validate_on_load(&self) -> bool {
        true
    }

    /// 挂 OpenAI 入口：Codex 走 `/v1/responses`，由 worker 边界转成 Anthropic 后进来。
    fn openai_wire(&self) -> bool {
        true
    }

    async fn list_models(&self) -> Result<Vec<ModelInfo>, UpstreamError> {
        Ok(catalog())
    }

    async fn chat(&self, req: ChatRequest, ctx: &CallCtx) -> Result<ChatStream, UpstreamError> {
        self.validate_account(&ctx.account)?;
        if !uses_mcp_tools(&ctx.account) {
            return self.chat_text(req, ctx).await;
        }
        let mode = resolve_model(&req.model)?;
        let account_registry = ToolRegistry::from_account(&ctx.account)?;
        let registry =
            account_registry.for_declared(req.body.get("tools").and_then(Value::as_array))?;
        let tool_guidance = registry.prompt_guidance();
        let canonical = CanonicalRequest::parse(&req.body)?;
        let session_id = if ctx.session_id.is_empty() {
            affinity_key(&req).unwrap_or_else(|| format!("quick-once:{}", uuid::Uuid::new_v4()))
        } else {
            ctx.session_id.clone()
        };
        let shared = self.session(&ctx.account.account_id, session_id);
        let mut session = shared.clone().lock_owned().await;
        // 与文本模式同口径：拿到会话锁后、发包前现查记忆。
        self.memory.verify_fresh(&ctx.account, &self.config).await?;
        session.last_activity = Instant::now();
        session.connection_idle_since = None;
        Self::notify_maintenance(&session);

        let interrupted = matches!(session.phase, Phase::Running | Phase::Failed);
        let awaiting_tools = matches!(session.phase, Phase::AwaitingTools);
        let plan = if interrupted {
            TurnPlan::Rebuild {
                text: String::new(),
                custom_prompt: None,
            }
        } else {
            plan_turn(
                &session.confirmed,
                awaiting_tools,
                &canonical,
                &tool_guidance,
            )?
        };

        let mut tool_results = None;
        let (text, custom_prompt, rebuild) = match plan {
            TurnPlan::Increment {
                text,
                custom_prompt,
            } => (text, custom_prompt, false),
            TurnPlan::Rebuild { .. } if interrupted => {
                self.reset_thread(&mut session).await;
                let TurnPlan::Rebuild {
                    text,
                    custom_prompt,
                } = plan_turn(&[], false, &canonical, &tool_guidance)?
                else {
                    unreachable!()
                };
                (text, custom_prompt, true)
            }
            TurnPlan::Rebuild {
                text,
                custom_prompt,
            } => {
                self.reset_thread(&mut session).await;
                (text, custom_prompt, true)
            }
            TurnPlan::ContinueTools(results) => {
                tool_results = Some(results);
                (String::new(), None, false)
            }
        };
        if rebuild {
            debug_assert!(session.confirmed.is_empty());
        }

        if let Some(results) = tool_results {
            let expired = session.tools.expire_due(Instant::now());
            if !expired.is_empty() {
                if let Some(connection) = session.connection.as_mut() {
                    for call_id in expired {
                        let _ = connection.send_event(&tool_timeout_frame(&call_id)).await;
                    }
                }
                Self::fail_thread(&mut session).await;
                return Err(UpstreamError::bad_request_visible(
                    "工具执行超过 270 秒期限，已回顶层 error；下次请求将自动重建会话",
                ));
            }
            let frames = session.tools.prepare_results(&results, Instant::now())?;
            for (result, frame) in results.iter().zip(frames) {
                let send_result = match session.connection.as_ref() {
                    Some(connection) => connection.send_event(&frame).await,
                    None => {
                        Self::fail_thread(&mut session).await;
                        return Err(UpstreamError::bad_request_visible(
                            "工具挂起连接已失效；下次请求将自动重建会话",
                        ));
                    }
                };
                if let Err(error) = send_result {
                    Self::fail_thread(&mut session).await;
                    return Err(error.with_delivery(RequestDelivery::Unknown));
                }
                session.tools.complete_result(&result.tool_use_id);
            }
            debug_assert!(session.tools.is_empty());
        } else {
            self.ensure_connection(&mut session, &ctx.account).await?;
            let thread_id = session.thread_id.clone();
            let message = crate::convert::user_message(
                &self.config.validate_account(&ctx.account)?,
                &self.config.app_version,
                &text,
                &thread_id,
                mode,
                crate::convert::thinking_effort(&req.body),
                custom_prompt.as_deref(),
                &[],
            );
            session
                .connection
                .as_ref()
                .expect("刚建立连接")
                .send_event(&message)
                .await
                .map_err(|error| error.with_delivery(RequestDelivery::Unknown))?;
        }
        session.phase = Phase::Running;
        let client_model = req.model.clone();
        let current_hashes = canonical.message_hashes.clone();
        let read_timeout = self.config.read_timeout;
        let tool_timeout = self.config.tool_timeout;
        let timeout_shared = shared.clone();
        let stream = async_stream::try_stream! {
            let mut converter = StreamConverter::new(&client_model, mode);
            yield converter.start();
            let mut tool_calls = Vec::new();
            let mut unavailable_guard = UnavailableToolGuard::default();
            loop {
                let event = {
                    let connection = session.connection.as_mut().ok_or_else(|| {
                        UpstreamError::network("quick 会话连接在响应前丢失")
                    })?;
                    connection.next_event(read_timeout).await
                };
                let event = match event {
                    Ok(Some(event)) => event,
                    Ok(None) => {
                        Self::fail_thread(&mut session).await;
                        Err(UpstreamError::network("quick 在 message_complete 前关闭").with_delivery(RequestDelivery::Submitted))?
                    }
                    Err(error) => {
                        Self::fail_thread(&mut session).await;
                        Err(error.with_delivery(RequestDelivery::Submitted))?
                    }
                };
                if let Err(error) = reject_control_event(&event) {
                    Self::fail_thread(&mut session).await;
                    Err(error.with_delivery(RequestDelivery::Submitted))?
                }
                if event.get("type").and_then(Value::as_str) == Some("error") {
                    Self::fail_thread(&mut session).await;
                    Err(upstream_event_error(&event).with_delivery(RequestDelivery::Submitted))?
                }
                let effect = match converter.push(&event, &registry) {
                    Ok(effect) => effect,
                    Err(error) => {
                        if event.get("type").and_then(Value::as_str) == Some("tool_call") {
                            if let Some(call_id) = event.pointer("/payload/tool_call_id").and_then(Value::as_str) {
                                let _ = session.connection.as_ref().expect("流连接").send_event(&tool_error_frame(call_id, "caio refused the tool call")).await;
                            }
                        }
                        Self::fail_thread(&mut session).await;
                        Err(error.with_delivery(RequestDelivery::Submitted))?
                    }
                };
                for item in effect.items {
                    yield item;
                }
                match effect.control {
                    Some(StreamControl::UnavailableTool(call)) => {
                        match Self::reject_unavailable_tool(&mut session, &registry, &mut unavailable_guard, &call).await {
                            Ok(()) => continue,
                            Err(error) => {
                                Self::fail_thread(&mut session).await;
                                Err(error.with_delivery(RequestDelivery::Submitted))?
                            }
                        }
                    }
                    Some(StreamControl::FetchSchemas { call_id, connectors }) => {
                        unavailable_guard.reset();
                        let frame = match registry.schema_result(&call_id, &connectors) {
                            Ok(frame) => frame,
                            Err(error) => {
                                let _ = session.connection.as_ref().expect("流连接").send_event(&tool_error_frame(&call_id, "caio has no registered schema for this connector")).await;
                                Self::fail_thread(&mut session).await;
                                Err(error.with_delivery(RequestDelivery::Submitted))?
                            }
                        };
                        session.connection.as_ref().expect("流连接").send_event(&frame).await?;
                    }
                    Some(StreamControl::Complete) => {
                        session.confirmed = current_hashes.clone();
                        session.phase = Phase::Ready;
                        session.last_activity = Instant::now();
                        session.connection_idle_since = Some(Instant::now());
                        Self::notify_maintenance(&session);
                        break;
                    }
                    Some(StreamControl::ToolCall(call)) => {
                        unavailable_guard.reset();
                        tool_calls.push(call);
                        session.last_activity = Instant::now();
                        Self::notify_maintenance(&session);
                        break;
                    }
                    None => {}
                }
            }

            if !tool_calls.is_empty() {
                loop {
                    let next = {
                        let connection = session.connection.as_mut().expect("工具流连接");
                        tokio::time::timeout(std::time::Duration::from_millis(100), connection.next_event(read_timeout)).await
                    };
                    let event = match next {
                        Err(_) => break,
                        Ok(Err(error)) => {
                            Self::fail_thread(&mut session).await;
                            Err(error.with_delivery(RequestDelivery::Submitted))?
                        }
                        Ok(Ok(None)) => {
                            Self::fail_thread(&mut session).await;
                            Err(UpstreamError::network("quick 在并行工具帧期间关闭").with_delivery(RequestDelivery::Submitted))?
                        }
                        Ok(Ok(Some(event))) => event,
                    };
                    if let Err(error) = reject_control_event(&event) {
                        Self::fail_thread(&mut session).await;
                        Err(error.with_delivery(RequestDelivery::Submitted))?
                    }
                    if event.get("type").and_then(Value::as_str) == Some("error") {
                        Self::fail_thread(&mut session).await;
                        Err(upstream_event_error(&event).with_delivery(RequestDelivery::Submitted))?
                    }
                    let effect = match converter.push(&event, &registry) {
                        Ok(effect) => effect,
                        Err(error) => {
                            if event.get("type").and_then(Value::as_str) == Some("tool_call") {
                                if let Some(call_id) = event.pointer("/payload/tool_call_id").and_then(Value::as_str) {
                                    let _ = session.connection.as_ref().expect("流连接").send_event(&tool_error_frame(call_id, "caio refused the tool call")).await;
                                }
                            }
                            Self::fail_thread(&mut session).await;
                            Err(error.with_delivery(RequestDelivery::Submitted))?
                        }
                    };
                    for item in effect.items {
                        yield item;
                    }
                    match effect.control {
                        Some(StreamControl::UnavailableTool(call)) => {
                            match Self::reject_unavailable_tool(&mut session, &registry, &mut unavailable_guard, &call).await {
                                Ok(()) => continue,
                                Err(error) => {
                                    Self::fail_thread(&mut session).await;
                                    Err(error.with_delivery(RequestDelivery::Submitted))?
                                }
                            }
                        }
                        Some(StreamControl::ToolCall(call)) => {
                            unavailable_guard.reset();
                            tool_calls.push(call);
                        }
                        Some(StreamControl::FetchSchemas { call_id, connectors }) => {
                            unavailable_guard.reset();
                            let frame = match registry.schema_result(&call_id, &connectors) {
                                Ok(frame) => frame,
                                Err(error) => {
                                    let _ = session.connection.as_ref().expect("流连接").send_event(&tool_error_frame(&call_id, "caio has no registered schema for this connector")).await;
                                    Self::fail_thread(&mut session).await;
                                    Err(error.with_delivery(RequestDelivery::Submitted))?
                                }
                            };
                            session.connection.as_ref().expect("流连接").send_event(&frame).await?;
                        }
                        _ => break,
                    }
                }
                let now = Instant::now();
                for call in &tool_calls {
                    if let Err(error) = session.tools.register(call, tool_timeout, now) {
                        Self::fail_thread(&mut session).await;
                        Err(error.with_delivery(RequestDelivery::Submitted))?
                    }
                }
                session.confirmed = current_hashes.clone();
                session.phase = Phase::AwaitingTools;
                session.last_activity = Instant::now();
                session.connection_idle_since = None;
                Self::notify_maintenance(&session);
                for item in converter.finish_tool_use() {
                    yield item;
                }
                for call in tool_calls {
                    Self::spawn_timeout(&timeout_shared, call.call_id, tool_timeout);
                }
            }
        };
        Ok(Box::pin(stream))
    }

    async fn refresh_auth(&self, account: &Account) -> Result<Account, UpstreamError> {
        crate::auth::refresh_account(account, &self.config).await
    }

    fn affinity_key(&self, req: &ChatRequest) -> Option<String> {
        affinity_key(req)
    }

    fn thread_key(&self, req: &ChatRequest) -> Option<String> {
        affinity_key(req)
    }

    fn affinity_scoped_by_client(&self) -> bool {
        true
    }

    fn account_supports_model(&self, _account: &Account, model: &str) -> bool {
        resolve_model(model).is_ok()
    }

    fn account_routable(&self, account: &Account) -> bool {
        self.memory.is_routable(&account.account_id)
    }

    async fn account_quota(
        &self,
        account: &Account,
    ) -> Result<Option<AccountQuota>, UpstreamError> {
        self.memory
            .verify(account, &self.config)
            .await
            .inspect_err(|_| {
                tracing::warn!(account = %account.account_id, reason = %self.memory.reason(&account.account_id), "quick 记忆预检失败，账号保持不可调度");
            })?;
        tracing::info!(account = %account.account_id, "quick 记忆预检通过，账号已可调度");
        // 套餐额度只做展示:查失败不影响调度(记忆闸已决定号能不能用),只记一行。
        match crate::usage::fetch_usage(account, &self.config).await {
            Ok(quota) => Ok(quota),
            Err(error) => {
                tracing::warn!(account = %account.account_id, error = %error.message, "quick 套餐额度查询失败(不影响调度)");
                Ok(None)
            }
        }
    }

    fn startup_warnings(&self, _egress: &str) -> Vec<String> {
        vec![
            "quick：账号每 60 秒复查记忆，开关非 false 自动关闭、条目非 0 自动清空，清不干净不进调度"
                .to_owned(),
            "quick：缺省纯文本工具模式（网关解析工具调用，不需要 outpost/MCP 注册）；图片/PDF 按号 extra.quick_media_mode 上传（缺省 upload，可设 inline/off）".to_owned(),
        ]
    }
}

fn affinity_key(req: &ChatRequest) -> Option<String> {
    if let Some(metadata) = req.body.get("metadata") {
        for key in ["session_id", "conversation_id"] {
            if let Some(value) = metadata
                .get(key)
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                return Some(format!("quick-meta:{value}"));
            }
        }
        // 与其它线同一套解析：Claude Code 的 JSON user_id、OpenAI 入口生成的 `session_<id>`。
        if let Some(session) = metadata
            .get("user_id")
            .and_then(Value::as_str)
            .and_then(gw_core::routing::extract_session_from_metadata)
        {
            return Some(format!("quick-session:{session}"));
        }
    }
    // 内容锚点必须基于**翻译后**的报文：pi 的原始首条 user 是中转补的 `...`、真正的系统提示
    // 在 developer 消息里，不翻译会让所有 pi 会话共用一个键。
    let mut body = req.body.clone();
    crate::clients::translate(&mut body);
    let first_user = body
        .get("messages")
        .and_then(Value::as_array)
        .and_then(|messages| {
            messages
                .iter()
                .find(|message| message.get("role").and_then(Value::as_str) == Some("user"))
        })?;
    // 去掉 cache_control/signature 再取哈希：OpenCode 只在「最新一条」消息上挂
    // cache_control，首轮的首条 user 带、后续轮不带，不归一会每轮换会话、整段重建。
    let anchor = serde_json::json!({
        "system": crate::session_map::canonical_value(body.get("system").unwrap_or(&Value::Null)),
        "first_user": crate::session_map::canonical_value(first_user.get("content").unwrap_or(&Value::Null)),
    });
    let bytes = serde_json::to_vec(&anchor).ok()?;
    let hash = Sha256::digest(bytes);
    let short: String = hash[..12]
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    Some(format!("quick-content:{short}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn 记忆门控直接参与调度钩子() {
        let provider = QuickProvider::new(QuickConfig::new(reqwest::Client::new()));
        let account = crate::config::test_account();
        assert!(!provider.account_routable(&account));
        provider.memory.mark_verified(&account.account_id);
        assert!(provider.account_routable(&account));
    }

    #[test]
    fn pi不同会话锚点不同且openai会话id被识别() {
        let pi = |prompt: &str, question: &str| {
            ChatRequest::from_anthropic_body(json!({
                "model":"quick-fast",
                "messages":[
                    {"role":"user","content":"..."},
                    {"role":"developer","content":prompt},
                    {"role":"user","content":question}
                ]
            }))
        };
        assert_ne!(affinity_key(&pi("P", "a")), affinity_key(&pi("P", "b")));
        assert_ne!(affinity_key(&pi("P1", "a")), affinity_key(&pi("P2", "a")));
        let openai = ChatRequest::from_anthropic_body(json!({
            "model":"quick-fast","metadata":{"user_id":"session_abc-123"},
            "messages":[{"role":"user","content":"q"}]
        }));
        assert_eq!(affinity_key(&openai).as_deref(), Some("quick-session:session_abc-123"));
    }

    #[test]
    fn 内容锚点忽略cache_control位置变化() {
        let first = ChatRequest::from_anthropic_body(json!({
            "model":"quick-fast",
            "system":[{"type":"text","text":"S","cache_control":{"type":"ephemeral"}}],
            "messages":[{"role":"user","content":[{"type":"text","text":"q","cache_control":{"type":"ephemeral"}}]}]
        }));
        let later = ChatRequest::from_anthropic_body(json!({
            "model":"quick-fast",
            "system":[{"type":"text","text":"S","cache_control":{"type":"ephemeral"}}],
            "messages":[
                {"role":"user","content":[{"type":"text","text":"q"}]},
                {"role":"assistant","content":"a"},
                {"role":"user","content":[{"type":"text","text":"next","cache_control":{"type":"ephemeral"}}]}
            ]
        }));
        assert_eq!(affinity_key(&first), affinity_key(&later));
    }

    #[test]
    fn 显式会话锚点优先() {
        let req = ChatRequest::from_anthropic_body(json!({
            "model":"quick-fast",
            "metadata":{"user_id":"user_session_abc"},
            "messages":[{"role":"user","content":"你好"}]
        }));
        assert_eq!(affinity_key(&req).as_deref(), Some("quick-session:session_abc"));
    }

    #[test]
    fn 目录同时含档位和指定别名() {
        let provider = QuickProvider::new(QuickConfig::new(reqwest::Client::new()));
        let models = futures::executor::block_on(provider.list_models()).unwrap();
        assert_eq!(models.len(), 6);
        assert!(models
            .iter()
            .all(|model| model.supports_tools && !model.supports_vision));
    }

    #[tokio::test]
    async fn 每次正常完成都重启连接空闲计时且会话按ttl淘汰() {
        use base64::engine::general_purpose::STANDARD as BASE64;
        use base64::Engine;
        use futures::{SinkExt, StreamExt};
        use tokio_tungstenite::tungstenite::protocol::Message;

        async fn next_type<S>(ws: &mut tokio_tungstenite::WebSocketStream<S>) -> String
        where
            S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Send + Unpin,
        {
            let Message::Binary(bytes) = ws.next().await.unwrap().unwrap() else {
                panic!("握手只应收 binary")
            };
            let outer: Value = serde_json::from_slice(&bytes).unwrap();
            let encoded = outer["payload"]["payload"].as_str().unwrap();
            let event: Value = serde_json::from_slice(&BASE64.decode(encoded).unwrap()).unwrap();
            event["type"].as_str().unwrap().to_owned()
        }

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();
            assert_eq!(next_type(&mut ws).await, "session_connect");
            assert_eq!(next_type(&mut ws).await, "federate_status");
            let connected =
                crate::codec::encode_raw_output(&json!({"type":"connected","payload":{}})).unwrap();
            ws.send(Message::Binary(connected.into())).await.unwrap();
            assert!(matches!(ws.next().await, Some(Ok(Message::Close(_)))));
        });
        let mut account = crate::config::test_account();
        account.extra.insert(
            "test_ws_url".to_owned(),
            Value::String(format!("ws://{address}/streaming/test")),
        );
        account
            .extra
            .insert("quick_tool_mode".to_owned(), Value::String("mcp".to_owned()));
        let mut config = QuickConfig::new(reqwest::Client::new());
        config.connection_idle_timeout = std::time::Duration::from_secs(1);
        config.session_idle_timeout = std::time::Duration::from_secs(2);
        let connection = QuickConnection::connect(&account, &config).await.unwrap();
        tokio::time::pause();
        let provider = QuickProvider::new(config);
        let shared = provider.session(&account.account_id, "idle".to_owned());
        {
            let mut session = shared.lock().await;
            session.connection = Some(connection);
            session.connection_idle_since = Some(Instant::now());
        }
        tokio::task::yield_now().await;
        tokio::time::advance(std::time::Duration::from_secs(1)).await;
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        assert!(shared.lock().await.connection.is_none());
        server.await.unwrap();
        assert_eq!(provider.sessions.lock().unwrap().len(), 1);
        {
            let mut session = shared.lock().await;
            session.last_activity = Instant::now();
            session.connection_idle_since = Some(Instant::now());
            QuickProvider::notify_maintenance(&session);
        }
        tokio::task::yield_now().await;
        tokio::time::advance(std::time::Duration::from_secs(1)).await;
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        assert!(shared.lock().await.connection_idle_since.is_none());
        assert_eq!(provider.sessions.lock().unwrap().len(), 1);
        tokio::time::advance(std::time::Duration::from_secs(1)).await;
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        assert!(provider.sessions.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn 会话淘汰会取消挂起工具() {
        tokio::time::pause();
        let mut config = QuickConfig::new(reqwest::Client::new());
        config.connection_idle_timeout = std::time::Duration::from_secs(1);
        config.session_idle_timeout = std::time::Duration::from_secs(2);
        let provider = QuickProvider::new(config);
        let shared = provider.session("quick-test", "pending".to_owned());
        {
            let mut session = shared.lock().await;
            session.phase = Phase::AwaitingTools;
            session
                .tools
                .register(
                    &crate::tools::DeviceCall {
                        call_id: "call-pending".to_owned(),
                        client_name: "Echo".to_owned(),
                        input: json!({}),
                        timeout: std::time::Duration::from_secs(300),
                    },
                    std::time::Duration::from_secs(270),
                    Instant::now(),
                )
                .unwrap();
        }
        tokio::task::yield_now().await;
        tokio::time::advance(std::time::Duration::from_secs(2)).await;
        tokio::task::yield_now().await;
        assert!(shared.lock().await.tools.is_empty());
        assert!(provider.sessions.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn 失败会话的下一请求自动新thread并重建工具历史() {
        use base64::engine::general_purpose::STANDARD as BASE64;
        use base64::Engine;
        use futures::{SinkExt, StreamExt};
        use tokio_tungstenite::tungstenite::protocol::Message;

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();
            for expected in ["session_connect", "federate_status"] {
                let Message::Binary(bytes) = ws.next().await.unwrap().unwrap() else {
                    panic!("握手只应收 binary")
                };
                let outer: Value = serde_json::from_slice(&bytes).unwrap();
                let encoded = outer["payload"]["payload"].as_str().unwrap();
                let event: Value =
                    serde_json::from_slice(&BASE64.decode(encoded).unwrap()).unwrap();
                assert_eq!(event["type"], expected);
            }
            let connected =
                crate::codec::encode_raw_output(&json!({"type":"connected","payload":{}})).unwrap();
            ws.send(Message::Binary(connected.into())).await.unwrap();
            let mut user = None;
            for expected in ["get_settings", "user_message"] {
                let Message::Binary(bytes) = ws.next().await.unwrap().unwrap() else {
                    panic!("上行只应收 binary")
                };
                let outer: Value = serde_json::from_slice(&bytes).unwrap();
                let encoded = outer["payload"]["payload"].as_str().unwrap();
                let event: Value =
                    serde_json::from_slice(&BASE64.decode(encoded).unwrap()).unwrap();
                assert_eq!(event["type"], expected);
                if expected == "user_message" {
                    user = Some(event);
                }
            }
            let complete =
                crate::codec::encode_raw_output(&json!({"type":"message_complete","payload":{}}))
                    .unwrap();
            ws.send(Message::Binary(complete.into())).await.unwrap();
            user.unwrap()
        });
        let mut account = crate::config::test_account();
        account.extra.insert(
            "test_ws_url".to_owned(),
            Value::String(format!("ws://{address}/streaming/test")),
        );
        account
            .extra
            .insert("quick_tool_mode".to_owned(), Value::String("mcp".to_owned()));
        let account = Arc::new(account);
        let provider = QuickProvider::new(QuickConfig::new(reqwest::Client::new()));
        provider.memory.mark_verified(&account.account_id);
        let shared = provider.session(&account.account_id, "failed".to_owned());
        {
            let mut session = shared.lock().await;
            session.phase = Phase::Failed;
            session.confirmed = vec!["stale".to_owned()];
        }
        let request = ChatRequest::from_anthropic_body(json!({
            "model":"quick-fast","stream":true,
            "messages":[
                {"role":"user","content":"读取文件"},
                {"role":"assistant","content":[{"type":"tool_use","id":"call-1","name":"Read","input":{"path":"/tmp/fake"}}]},
                {"role":"user","content":[{"type":"tool_result","tool_use_id":"call-1","content":"旧结果"}]},
                {"role":"user","content":"根据结果继续"}
            ]
        }));
        let ctx = CallCtx {
            account,
            session_id: "failed".to_owned(),
            cache_key: "failed".to_owned(),
        };
        let events: Vec<_> = provider.chat(request, &ctx).await.unwrap().collect().await;
        assert!(events.iter().all(|event| event.is_ok()));
        let user = server.await.unwrap();
        let prompt = user["payload"]["custom_prompt"].as_str().unwrap();
        assert!(prompt.contains("tool_call"));
        assert!(prompt.contains("旧结果"));
        assert_eq!(user["payload"]["text"], "根据结果继续");
        assert_ne!(user["payload"]["thread_id"], "");
    }

    #[tokio::test]
    async fn 不可用内置工具回错后改用本轮声明工具() {
        use base64::engine::general_purpose::STANDARD as BASE64;
        use base64::Engine;
        use futures::{SinkExt, StreamExt};
        use gw_core::provider::StreamItem;
        use tokio_tungstenite::tungstenite::protocol::Message;

        fn decode_input(bytes: &[u8]) -> Value {
            let outer: Value = serde_json::from_slice(bytes).unwrap();
            let encoded = outer["payload"]["payload"].as_str().unwrap();
            serde_json::from_slice(&BASE64.decode(encoded).unwrap()).unwrap()
        }

        async fn next_input<S>(ws: &mut tokio_tungstenite::WebSocketStream<S>) -> Value
        where
            S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Send + Unpin,
        {
            let Message::Binary(bytes) = ws.next().await.unwrap().unwrap() else {
                panic!("fake 服务端只应收 binary")
            };
            decode_input(&bytes)
        }

        async fn send_output<S>(ws: &mut tokio_tungstenite::WebSocketStream<S>, event: Value)
        where
            S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Send + Unpin,
        {
            let bytes = crate::codec::encode_raw_output(&event).unwrap();
            ws.send(Message::Binary(bytes.into())).await.unwrap();
        }

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();
            assert_eq!(next_input(&mut ws).await["type"], "session_connect");
            assert_eq!(next_input(&mut ws).await["type"], "federate_status");
            send_output(&mut ws, json!({"type":"connected","payload":{}})).await;
            assert_eq!(next_input(&mut ws).await["type"], "get_settings");
            let user = next_input(&mut ws).await;
            assert_eq!(user["type"], "user_message");

            send_output(
                &mut ws,
                json!({"type":"tool_call","payload":{
                    "tool_call_id":"call-file-matches",
                    "tool_name":"file_matches",
                    "arguments":{"path":"ZORBEX_42"},
                    "timeout_ms":300000
                }}),
            )
            .await;
            let rejected = next_input(&mut ws).await;
            assert_eq!(rejected["type"], "tool_result");
            assert_eq!(rejected["payload"]["tool_call_id"], "call-file-matches");
            assert_eq!(
                rejected["payload"]["error"],
                "该工具在此环境不可用；可用工具：outpost.echo"
            );

            send_output(
                &mut ws,
                json!({"type":"tool_call","payload":{
                    "tool_call_id":"call-echo",
                    "tool_name":"connector__echo",
                    "arguments":{"params":{"arguments":{"text":"ZORBEX_42"}}},
                    "timeout_ms":300000
                }}),
            )
            .await;
            tokio::time::sleep(std::time::Duration::from_millis(150)).await;
            (user, rejected)
        });

        let mut account = crate::config::test_account();
        account.extra.insert(
            "test_ws_url".to_owned(),
            Value::String(format!("ws://{address}/streaming/test")),
        );
        account
            .extra
            .insert("quick_tool_mode".to_owned(), Value::String("mcp".to_owned()));
        let schema = json!({"type":"object","properties":{"text":{"type":"string"}}});
        account.extra.insert(
            "quick_tools".to_owned(),
            json!([{
                "registered_name":"connector__echo",
                "model_name":"outpost.echo",
                "client_name":"Echo",
                "connector_id":"mcp__echo",
                "description":"无副作用测试",
                "input_schema":schema
            }]),
        );
        let account = Arc::new(account);
        let provider = QuickProvider::new(QuickConfig::new(reqwest::Client::new()));
        provider.memory.mark_verified(&account.account_id);
        let request = ChatRequest::from_anthropic_body(json!({
            "model":"quick-fast","stream":true,
            "system":"客户端工具名为 Echo",
            "messages":[{"role":"user","content":"搜索 ZORBEX_42"}],
            "tools":[{"name":"Echo","input_schema":schema}]
        }));
        let ctx = CallCtx {
            account,
            session_id: "unavailable-recovery".to_owned(),
            cache_key: "unavailable-recovery".to_owned(),
        };
        let events: Vec<_> = provider.chat(request, &ctx).await.unwrap().collect().await;
        assert!(
            events.iter().all(|event| event.is_ok()),
            "纠错后整轮不应失败：{events:?}"
        );
        let tool_uses = events
            .iter()
            .filter_map(|item| match item {
                Ok(StreamItem::Sse(event))
                    if event.event == "content_block_start"
                        && event.data["content_block"]["type"] == "tool_use" =>
                {
                    Some(&event.data["content_block"])
                }
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(tool_uses.len(), 1);
        assert_eq!(tool_uses[0]["id"], "call-echo");
        assert_eq!(tool_uses[0]["name"], "Echo");
        let (user, _) = server.await.unwrap();
        let prompt = user["payload"]["custom_prompt"].as_str().unwrap();
        assert!(prompt.ends_with(
            "工具名对照（只能调用右侧的完整模型可见名；其他工具均不可用）：\nEcho → outpost.echo"
        ));
    }

    #[tokio::test]
    async fn 同名不可用工具连续第四次终止本轮() {
        use base64::engine::general_purpose::STANDARD as BASE64;
        use base64::Engine;
        use futures::{SinkExt, StreamExt};
        use tokio_tungstenite::tungstenite::protocol::Message;

        async fn next_input<S>(ws: &mut tokio_tungstenite::WebSocketStream<S>) -> Value
        where
            S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Send + Unpin,
        {
            let Message::Binary(bytes) = ws.next().await.unwrap().unwrap() else {
                panic!("fake 服务端只应收 binary")
            };
            let outer: Value = serde_json::from_slice(&bytes).unwrap();
            let encoded = outer["payload"]["payload"].as_str().unwrap();
            serde_json::from_slice(&BASE64.decode(encoded).unwrap()).unwrap()
        }

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();
            for expected in [
                "session_connect",
                "federate_status",
                "get_settings",
                "user_message",
            ] {
                assert_eq!(next_input(&mut ws).await["type"], expected);
                if expected == "federate_status" {
                    let connected =
                        crate::codec::encode_raw_output(&json!({"type":"connected","payload":{}}))
                            .unwrap();
                    ws.send(Message::Binary(connected.into())).await.unwrap();
                }
            }
            let mut rejections = Vec::new();
            for attempt in 1..=4 {
                let event = json!({"type":"tool_call","payload":{
                    "tool_call_id":format!("call-file-matches-{attempt}"),
                    "tool_name":"file_matches",
                    "arguments":{"path":"ZORBEX_42"},
                    "timeout_ms":300000
                }});
                let bytes = crate::codec::encode_raw_output(&event).unwrap();
                ws.send(Message::Binary(bytes.into())).await.unwrap();
                let rejected = next_input(&mut ws).await;
                assert_eq!(rejected["type"], "tool_result");
                assert!(rejected["payload"]["error"]
                    .as_str()
                    .unwrap()
                    .contains("可用工具：outpost.echo"));
                rejections.push(rejected);
            }
            rejections
        });

        let mut account = crate::config::test_account();
        account.extra.insert(
            "test_ws_url".to_owned(),
            Value::String(format!("ws://{address}/streaming/test")),
        );
        account
            .extra
            .insert("quick_tool_mode".to_owned(), Value::String("mcp".to_owned()));
        let schema = json!({"type":"object","properties":{"text":{"type":"string"}}});
        account.extra.insert(
            "quick_tools".to_owned(),
            json!([{
                "registered_name":"connector__echo",
                "model_name":"outpost.echo",
                "client_name":"Echo",
                "connector_id":"mcp__echo",
                "description":"无副作用测试",
                "input_schema":schema
            }]),
        );
        let account = Arc::new(account);
        let provider = QuickProvider::new(QuickConfig::new(reqwest::Client::new()));
        provider.memory.mark_verified(&account.account_id);
        let request = ChatRequest::from_anthropic_body(json!({
            "model":"quick-fast","stream":true,
            "messages":[{"role":"user","content":"搜索 ZORBEX_42"}],
            "tools":[{"name":"Echo","input_schema":schema}]
        }));
        let ctx = CallCtx {
            account,
            session_id: "unavailable-loop".to_owned(),
            cache_key: "unavailable-loop".to_owned(),
        };
        let events: Vec<_> = provider.chat(request, &ctx).await.unwrap().collect().await;
        let error = events
            .iter()
            .find_map(|event| event.as_ref().err())
            .unwrap();
        assert!(error.client_message().contains("连续 4 次调用不可用工具"));
        assert!(error.client_message().contains("file_matches"));
        assert!(error.client_message().contains("可用工具：outpost.echo"));
        assert!(!events.iter().any(|item| {
            matches!(item, Ok(gw_core::provider::StreamItem::Sse(event)) if event.data["content_block"]["type"] == "tool_use")
        }));
        assert_eq!(server.await.unwrap().len(), 4);
    }

    #[tokio::test]
    async fn provider并行工具乱序结果在同一连接续答() {
        use base64::engine::general_purpose::STANDARD as BASE64;
        use base64::Engine;
        use futures::{SinkExt, StreamExt};
        use gw_core::provider::StreamItem;
        use tokio_tungstenite::tungstenite::protocol::Message;

        fn decode_input(bytes: &[u8]) -> Value {
            let outer: Value = serde_json::from_slice(bytes).unwrap();
            let encoded = outer["payload"]["payload"].as_str().unwrap();
            serde_json::from_slice(&BASE64.decode(encoded).unwrap()).unwrap()
        }

        async fn next_input<S>(ws: &mut tokio_tungstenite::WebSocketStream<S>) -> Value
        where
            S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Send + Unpin,
        {
            let Message::Binary(bytes) = ws.next().await.unwrap().unwrap() else {
                panic!("fake 服务端只应收 binary")
            };
            decode_input(&bytes)
        }

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();
            let mut received = Vec::new();
            for expected in ["session_connect", "federate_status"] {
                let event = next_input(&mut ws).await;
                assert_eq!(event["type"], expected);
                received.push(event);
            }
            let connected =
                crate::codec::encode_raw_output(&json!({"type":"connected","payload":{}})).unwrap();
            ws.send(Message::Binary(connected.into())).await.unwrap();
            for expected in ["get_settings", "user_message"] {
                let event = next_input(&mut ws).await;
                assert_eq!(event["type"], expected);
                received.push(event);
            }
            let hidden = json!({"type":"tool_call","payload":{
                "tool_call_id":"call-hidden",
                "tool_name":"connector__hidden",
                "arguments":{"params":{"arguments":{}}},
                "timeout_ms":300000
            }});
            let bytes = crate::codec::encode_raw_output(&hidden).unwrap();
            ws.send(Message::Binary(bytes.into())).await.unwrap();
            let rejected = next_input(&mut ws).await;
            assert_eq!(rejected["type"], "tool_result");
            assert_eq!(rejected["payload"]["tool_call_id"], "call-hidden");
            let error = rejected["payload"]["error"].as_str().unwrap();
            assert!(error.contains("该工具在此环境不可用"));
            assert!(error.contains("可用工具：outpost.echo"));
            received.push(rejected);
            for (id, text) in [("call-alpha", "alpha-104"), ("call-beta", "beta-205")] {
                let event = json!({"type":"tool_call","payload":{
                    "tool_call_id":id,
                    "tool_name":"connector__echo",
                    "arguments":{"params":{"arguments":{"text":text}}},
                    "timeout_ms":300000
                }});
                let bytes = crate::codec::encode_raw_output(&event).unwrap();
                ws.send(Message::Binary(bytes.into())).await.unwrap();
            }
            for _ in 0..2 {
                let event = next_input(&mut ws).await;
                assert_eq!(event["type"], "tool_result");
                received.push(event);
            }
            for event in [
                json!({"type":"text_delta","payload":{"delta":"alpha-104/beta-205"}}),
                json!({"type":"turn_usage","payload":{"input_tokens":4,"output_tokens":8,"resolved_model_id":"us.anthropic.claude-haiku-5-5"}}),
                json!({"type":"message_complete","payload":{}}),
            ] {
                let bytes = crate::codec::encode_raw_output(&event).unwrap();
                ws.send(Message::Binary(bytes.into())).await.unwrap();
            }
            received
        });

        let mut account = crate::config::test_account();
        account.extra.insert(
            "test_ws_url".to_owned(),
            Value::String(format!("ws://{address}/streaming/test")),
        );
        account
            .extra
            .insert("quick_tool_mode".to_owned(), Value::String("mcp".to_owned()));
        let schema = json!({"type":"object","properties":{"text":{"type":"string"}}});
        account.extra.insert(
            "quick_tools".to_owned(),
            json!([{
                "registered_name":"connector__echo",
                "model_name":"outpost.echo",
                "client_name":"Echo",
                "connector_id":"mcp__echo",
                "description":"无副作用测试",
                "input_schema":schema
            }, {
                "registered_name":"connector__hidden",
                "model_name":"outpost.hidden",
                "client_name":"Hidden",
                "connector_id":"mcp__hidden",
                "description":"本轮未声明",
                "input_schema":{"type":"object"}
            }]),
        );
        let account = Arc::new(account);
        let provider = QuickProvider::new(QuickConfig::new(reqwest::Client::new()));
        provider.memory.mark_verified(&account.account_id);
        let declared_tools = json!([{"name":"Echo","input_schema":schema}]);
        let first = ChatRequest::from_anthropic_body(json!({
            "model":"quick-fast","stream":true,
            "messages":[{"role":"user","content":"并行调用两次 Echo"}],
            "tools":declared_tools
        }));
        let ctx = CallCtx {
            account: account.clone(),
            session_id: "quick-session".to_owned(),
            cache_key: "quick-session".to_owned(),
        };
        let events: Vec<_> = provider.chat(first, &ctx).await.unwrap().collect().await;
        for event in &events {
            assert!(event.is_ok(), "首轮流应成功：{event:?}");
        }
        let tool_uses = events.iter().filter(|item| {
            matches!(item, Ok(StreamItem::Sse(event)) if event.event == "content_block_start" && event.data["content_block"]["type"] == "tool_use")
        }).count();
        assert_eq!(tool_uses, 2);

        let partial = ChatRequest::from_anthropic_body(json!({
            "model":"quick-fast","stream":true,
            "messages":[
                {"role":"user","content":"并行调用两次 Echo"},
                {"role":"assistant","content":[
                    {"type":"tool_use","id":"call-alpha","name":"Echo","input":{"text":"alpha-104"}},
                    {"type":"tool_use","id":"call-beta","name":"Echo","input":{"text":"beta-205"}}
                ]},
                {"role":"user","content":[
                    {"type":"tool_result","tool_use_id":"call-alpha","content":"alpha-104"}
                ]}
            ],
            "tools":declared_tools
        }));
        let error = match provider.chat(partial, &ctx).await {
            Err(error) => error,
            Ok(_) => panic!("缺一个并行结果时必须在任何上行前报错"),
        };
        assert!(error.client_message().contains("未发送任何结果"));
        assert!(error.client_message().contains("call-beta"));

        let second = ChatRequest::from_anthropic_body(json!({
            "model":"quick-fast","stream":true,
            "messages":[
                {"role":"user","content":"并行调用两次 Echo"},
                {"role":"assistant","content":[
                    {"type":"thinking","thinking":"需要先读取两个值","signature":"fake-signature"},
                    {"type":"text","text":"我会并行读取两个值。"},
                    {"type":"tool_use","id":"call-alpha","name":"Echo","input":{"text":"alpha-104"}},
                    {"type":"tool_use","id":"call-beta","name":"Echo","input":{"text":"beta-205"}}
                ]},
                {"role":"user","content":[
                    {"type":"tool_result","tool_use_id":"call-beta","content":"beta-205"},
                    {"type":"tool_result","tool_use_id":"call-alpha","content":"alpha-104"}
                ]}
            ],
            "tools":declared_tools
        }));
        let events: Vec<_> = provider.chat(second, &ctx).await.unwrap().collect().await;
        for event in &events {
            assert!(event.is_ok(), "续轮流应成功：{event:?}");
        }
        assert!(events.iter().any(|item| {
            matches!(item, Ok(StreamItem::Sse(event)) if event.data["delta"]["text"] == "alpha-104/beta-205")
        }));

        let received = server.await.unwrap();
        assert_eq!(received.len(), 7, "第二轮不应再发 user_message");
        assert_eq!(received[5]["payload"]["tool_call_id"], "call-beta");
        assert_eq!(received[6]["payload"]["tool_call_id"], "call-alpha");
        assert_eq!(
            received[5]["payload"]["result"]["content"][0]["text"],
            "beta-205"
        );
        assert_eq!(
            received[6]["payload"]["result"]["content"][0]["text"],
            "alpha-104"
        );
    }
}
