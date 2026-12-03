// 来源：openai/codex backend-client、analytics 与 golden capture.jsonl，tag rust-v0.170.0。
// 已修改：按账号和 thread 去重，后台顺序执行，失败只记日志，不阻塞推理。
//
// 两个入口:
// - [`begin_request`]:请求开始时调用。线程第一次出现时补发真客户端开线程前后的那几个请求
//   (accounts/check、models、`codex_thread_initialized`)。
// - [`SamplingObserver`]:随流式转发记下本次采样的结果,流结束或被丢弃时交给分轮累计器,
//   一轮结束才发一条 `codex_turn_event`(真 Codex 一轮只发一次,不是每次采样都发)。
// 统计事件只对真 Codex 形态的请求发(见 `analytics::facts`),内容照真 Codex 0.170 的结构体。

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use gw_core::account::Account;
use serde::Serialize;

use crate::analytics::{self, RequestFacts, SamplingEnd, SamplingObservation, ToolCall, TurnRecord, TurnTracker};
use crate::config::CodexConfig;
use crate::identity::CodexIdentity;
use crate::transport::http;
use crate::transport::stream::{SseEvent, Usage};

const MAX_PENDING_TURNS: usize = 64;
const BODY_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

#[derive(Default)]
pub struct CompanionState {
    sent: Mutex<HashSet<(String, String)>>,
    gates: Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
    accounts: Mutex<HashMap<String, Account>>,
    turns: Mutex<TurnTracker>,
    pending: AtomicUsize,
}

impl CompanionState {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn remove_thread(&self, account_id: &str, thread_id: &str) {
        self.sent
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .remove(&(account_id.to_owned(), thread_id.to_owned()));
    }

    pub fn thread_count(&self) -> usize {
        self.sent.lock().unwrap_or_else(|poison| poison.into_inner()).len()
    }

    pub fn update_account(&self, account: &Account) {
        self.accounts
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .insert(account.account_id.clone(), account.clone());
    }

    fn gate(&self, account_id: &str) -> Arc<tokio::sync::Mutex<()>> {
        self.gates
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .entry(account_id.to_owned())
            .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(())))
            .clone()
    }

    fn account(&self, account_id: &str) -> Option<Account> {
        self.accounts
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .get(account_id)
            .cloned()
    }

    fn record_sampling(
        &self,
        account_id: &str,
        facts: &RequestFacts,
        observation: SamplingObservation,
    ) -> Vec<TurnRecord> {
        self.turns
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .record(account_id, facts, observation)
    }

    /// 占一个后台名额;满了返回 false。
    fn reserve(&self) -> bool {
        if self.pending.fetch_add(1, Ordering::SeqCst) >= MAX_PENDING_TURNS {
            self.pending.fetch_sub(1, Ordering::SeqCst);
            return false;
        }
        true
    }
}

struct PendingGuard<'a>(&'a AtomicUsize);

impl Drop for PendingGuard<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

/// 一次请求的伴随上下文。
#[derive(Clone)]
pub struct CompanionCtx {
    pub config: CodexConfig,
    pub account: Arc<Account>,
    pub identity: CodexIdentity,
    pub thread_id: String,
    pub enabled: bool,
    pub state: Arc<CompanionState>,
}

/// 请求开始:线程第一次出现时,后台补发 accounts/check、models,真 Codex 形态的请求再补发
/// `codex_thread_initialized`。
pub fn begin_request(ctx: &CompanionCtx, facts: Option<&RequestFacts>) {
    if !ctx.enabled {
        return;
    }
    let state = &ctx.state;
    let account_id = ctx.account.account_id.clone();
    state.update_account(&ctx.account);
    let key = (account_id.clone(), ctx.thread_id.clone());
    let first = state
        .sent
        .lock()
        .unwrap_or_else(|poison| poison.into_inner())
        .insert(key);
    if !first {
        return;
    }
    if !state.reserve() {
        state.remove_thread(&account_id, &ctx.thread_id);
        tracing::warn!(account = %account_id, thread = %ctx.thread_id, "codex 伴随队列已满，丢弃线程初始化请求");
        return;
    }
    let ctx = ctx.clone();
    let thread_event = facts.map(|facts| {
        let created_at = analytics::thread_created_at_secs(facts, analytics::facts::now_unix_ms());
        analytics::build_thread_initialized(&ctx.identity, facts, created_at)
    });
    tokio::spawn(async move {
        let _pending = PendingGuard(&ctx.state.pending);
        let gate = ctx.state.gate(&account_id);
        let _gate = gate.lock().await;
        let Some(account) = ctx.state.account(&account_id) else {
            tracing::warn!(account = %account_id, "codex 伴随请求执行时账号不存在，丢弃");
            return;
        };
        if let Err(error) = run_first_sequence(&ctx.config, &account, &ctx.identity).await {
            tracing::warn!(account = %account.account_id, error = %error, "codex 会话伴随初始化请求失败");
            return;
        }
        if let Some(event) = thread_event {
            if let Err(error) = post_analytics(&ctx.config, &account, &ctx.identity, &event).await {
                tracing::warn!(account = %account.account_id, error = %error, "codex_thread_initialized 发送失败");
            }
        }
    });
}

/// 随流式转发记下本次采样;[`Self::finish`] 或被丢弃(客户端断开)时交给分轮累计器。
pub struct SamplingObserver {
    ctx: Option<CompanionCtx>,
    facts: Option<RequestFacts>,
    observation: SamplingObservation,
}

impl SamplingObserver {
    pub fn new(ctx: CompanionCtx, facts: Option<RequestFacts>) -> Self {
        Self {
            ctx: Some(ctx),
            facts,
            observation: SamplingObservation::new(analytics::facts::now_unix_ms()),
        }
    }

    /// 看一个上游事件:记工具调用和终态。
    pub fn observe(&mut self, event: &SseEvent) {
        match event.event_type.as_str() {
            "response.output_item.done" => {
                if let Some(call) = ToolCall::from_output_item_event(&event.json) {
                    self.observation.tool_calls.push(call);
                }
            }
            "response.completed" => self.observation.end = SamplingEnd::Completed,
            "response.incomplete" => self.observation.end = SamplingEnd::Incomplete,
            "response.failed" | "error" => self.observation.end = SamplingEnd::Failed,
            _ => {}
        }
    }

    pub fn fail(&mut self) {
        self.observation.end = SamplingEnd::Failed;
    }

    /// 流正常走完:带上用量收尾。
    pub fn finish(mut self, usage: Option<&Usage>) {
        if let Some(usage) = usage {
            self.observation.input_tokens = usage.input_tokens;
            self.observation.cached_input_tokens = usage.cached_input_tokens;
            self.observation.output_tokens = usage.output_tokens;
            self.observation.reasoning_output_tokens = usage.reasoning_output_tokens;
        }
        if self.observation.end == SamplingEnd::ClientAborted {
            // 流走完却没见到终态事件:按失败算,不当成用户中断。
            self.observation.end = SamplingEnd::Failed;
        }
        self.report();
    }

    fn report(&mut self) {
        let Some(ctx) = self.ctx.take() else {
            return;
        };
        let Some(facts) = self.facts.take() else {
            return;
        };
        if !ctx.enabled {
            return;
        }
        let mut observation = self.observation.clone();
        observation.finished_at_ms = analytics::facts::now_unix_ms();
        let finished = ctx
            .state
            .record_sampling(&ctx.account.account_id, &facts, observation);
        for record in finished {
            spawn_turn_event(&ctx, record);
        }
    }
}

impl Drop for SamplingObserver {
    fn drop(&mut self) {
        // 没走到 finish:客户端断开(默认终态 ClientAborted)或上游出错(已 fail())。
        self.report();
    }
}

fn spawn_turn_event(ctx: &CompanionCtx, record: TurnRecord) {
    let Some(event) = analytics::build_turn_event(&ctx.identity, &record) else {
        tracing::debug!(thread = %record.thread_id, turn = %record.turn_id, "本轮以失败收尾,不发 codex_turn_event");
        return;
    };
    if !ctx.state.reserve() {
        tracing::warn!(account = %ctx.account.account_id, thread = %record.thread_id, "codex 伴随队列已满，丢弃 codex_turn_event");
        return;
    }
    let ctx = ctx.clone();
    tokio::spawn(async move {
        let _pending = PendingGuard(&ctx.state.pending);
        let account_id = ctx.account.account_id.clone();
        let gate = ctx.state.gate(&account_id);
        let _gate = gate.lock().await;
        let Some(account) = ctx.state.account(&account_id) else {
            return;
        };
        if let Err(error) = post_analytics(&ctx.config, &account, &ctx.identity, &event).await {
            tracing::warn!(account = %account.account_id, error = %error, "codex_turn_event 发送失败");
        }
    });
}

async fn run_first_sequence(
    config: &CodexConfig,
    account: &Account,
    identity: &CodexIdentity,
) -> Result<(), crate::transport::TransportError> {
    let transport = config
        .transport_for_account(account)
        .map_err(|error| crate::transport::TransportError::Protocol(error.to_string()))?;
    let access_token = account.extra_str("access_token").unwrap_or_default();
    let account_id = account.extra_str("chatgpt_account_id").unwrap_or_default();
    let common = vec![
        ("authorization".to_owned(), format!("Bearer {access_token}")),
        ("chatgpt-account-id".to_owned(), account_id.to_owned()),
        ("originator".to_owned(), identity.originator.clone()),
        ("user-agent".to_owned(), identity.user_agent()),
        ("accept".to_owned(), "*/*".to_owned()),
    ];
    let started_at = std::time::Instant::now();
    let response = http::get(
        &format!("{}wham/accounts/check", config.chatgpt_base_url),
        common.clone(),
        &transport,
    )
    .await?;
    log_response("wham/accounts/check", started_at, response.status);
    read_body(response).await?;
    let mut models_headers = common;
    models_headers.insert(0, ("version".to_owned(), identity.client_version.clone()));
    let started_at = std::time::Instant::now();
    let response = http::get(
        &format!(
            "{}codex/models?client_version={}",
            config.chatgpt_base_url, identity.client_version
        ),
        models_headers,
        &transport,
    )
    .await?;
    log_response("codex/models", started_at, response.status);
    read_body(response).await?;
    Ok(())
}

async fn post_analytics<T: Serialize>(
    config: &CodexConfig,
    account: &Account,
    identity: &CodexIdentity,
    event: &T,
) -> Result<(), crate::transport::TransportError> {
    let transport = config
        .transport_for_account(account)
        .map_err(|error| crate::transport::TransportError::Protocol(error.to_string()))?;
    let access_token = account.extra_str("access_token").unwrap_or_default();
    let account_id = account.extra_str("chatgpt_account_id").unwrap_or_default();
    // 头的名字与顺序同 golden 抓包(authorization, chatgpt-account-id, content-type, originator,
    // user-agent, accept)。
    let headers = vec![
        ("authorization".to_owned(), format!("Bearer {access_token}")),
        ("chatgpt-account-id".to_owned(), account_id.to_owned()),
        ("content-type".to_owned(), "application/json".to_owned()),
        ("originator".to_owned(), identity.originator.clone()),
        ("user-agent".to_owned(), identity.user_agent()),
        ("accept".to_owned(), "*/*".to_owned()),
    ];
    let body = serde_json::to_vec(&analytics::events::TrackEventsRequest { events: [event] })?;
    let started_at = std::time::Instant::now();
    let response = http::post(
        &format!("{}codex/analytics-events/events", config.chatgpt_base_url),
        headers,
        body,
        &transport,
    )
    .await?;
    log_response("codex/analytics-events/events", started_at, response.status);
    read_body(response).await?;
    Ok(())
}

async fn read_body(response: crate::transport::http::HttpResponse) -> Result<(), crate::transport::TransportError> {
    tokio::time::timeout(BODY_TIMEOUT, response.into_bytes())
        .await
        .map_err(|_| crate::transport::TransportError::Timeout)??;
    Ok(())
}

fn log_response(path: &str, started_at: std::time::Instant, status: u16) {
    tracing::info!(
        path,
        status,
        duration_ms = started_at.elapsed().as_millis() as u64,
        "codex 伴随请求完成"
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ctx(state: Arc<CompanionState>) -> CompanionCtx {
        CompanionCtx {
            config: CodexConfig::default(),
            account: Arc::new(Account {
                account_id: "codex-test".to_owned(),
                provider: "codex".to_owned(),
                max_concurrency: 1,
                disabled: false,
                created_at: 0,
                extra: Default::default(),
            }),
            identity: CodexIdentity::generate("codex-test"),
            thread_id: "thread-full".to_owned(),
            enabled: true,
            state,
        }
    }

    #[tokio::test]
    async fn full_companion_queue_drops_without_leaking_thread_marker() {
        let state = Arc::new(CompanionState::new());
        state.pending.store(MAX_PENDING_TURNS, Ordering::SeqCst);
        begin_request(&ctx(Arc::clone(&state)), None);
        assert_eq!(state.pending.load(Ordering::SeqCst), MAX_PENDING_TURNS);
        assert_eq!(state.thread_count(), 0);
    }

    #[tokio::test]
    async fn observer_without_codex_facts_reports_nothing() {
        let state = Arc::new(CompanionState::new());
        let observer = SamplingObserver::new(ctx(Arc::clone(&state)), None);
        drop(observer);
        assert_eq!(state.turns.lock().unwrap().open_turns(), 0);
        assert_eq!(state.pending.load(Ordering::SeqCst), 0);
    }
}
