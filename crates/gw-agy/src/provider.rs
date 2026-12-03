//! `AgyProvider` —— 实现 [`gw_core::Provider`],把 Google Antigravity (`agy acp`) 接入 caio 多进程网关。

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, RwLock};

use async_trait::async_trait;
use gw_core::account::{Account, FieldSpec, FieldType};
use gw_core::config::ImageConfig;
use gw_core::error::{RequestDelivery, UpstreamError, UpstreamErrorKind};
use gw_core::model::ModelInfo;
use gw_core::provider::{AccountQuota, CallCtx, ChatRequest, ChatStream, Provider};
use serde_json::{json, Value};
use tokio::sync::OnceCell;

use crate::acp::{
    resume_held_turn, start_new_or_warm_turn, AgyDaemonPool, HeldTurnState, TurnRunContext,
};
use crate::builtin_xlate::BuiltinXlate;
use crate::context::{
    affinity_key_from_body, base_conversation_id, prepare_prompt, system_append_for,
    tail_prompt_blocks, AcpPromptBlock, ContextPolicies, PreparedPrompt, SessionCloseGuard,
    SessionRegistry, ThinkingEchoRing, WarmSessionRecord,
};
use crate::mcp_bridge::{
    client_declares_web_search, extract_trailing_tool_results, tools_fingerprint, HeldTurns,
    LoopbackMcpBridge,
};
use crate::models::{resolve_model_and_thought_level, AgyModelCatalog};

/// Antigravity 账号表单 Schema(驱动 `/admin` 动态表单与配置校验)。
pub static AGY_ACCOUNT_SCHEMA: &[FieldSpec] = &[
    FieldSpec::new(
        "refresh_token",
        "Google Refresh Token",
        FieldType::Password,
        true,
    )
    .with_help("Google Antigravity OAuth 刷新令牌(形如 1//06...)"),
    FieldSpec::new("email", "账号邮箱", FieldType::String, false)
        .with_help("可选展示标识(如 foo@gmail.com)"),
    FieldSpec::new("proxy", "专属出口代理", FieldType::String, false)
        .with_help("强烈建议绑定固定美区代理(如 http://user:pass@host:port),防多号同 IP 关联"),
    FieldSpec::new("plan_type", "套餐档位", FieldType::String, false)
        .with_help("可选标记(Free / Pro / Ultra)"),
];

pub struct AgyProvider {
    daemon_pool: Arc<AgyDaemonPool>,
    mcp_bridge: OnceCell<Arc<LoopbackMcpBridge>>,
    catalog: Arc<AgyModelCatalog>,
    session_registry: Arc<SessionRegistry>,
    held_turns: Arc<HeldTurns<HeldTurnState>>,
    echo_ring: Arc<ThinkingEchoRing>,
    policies: ContextPolicies,
    image_cfg: RwLock<ImageConfig>,
    web_search_enabled: AtomicBool,
    hold_tool_streams: AtomicBool,
    /// 账号是否有**独立的 Argon 周额度组**(Pro 号;Ultra 的 argon 算在 Gemini 组里)。
    /// 取自最近一次额度快照,决定 argon 额度用完时只停 argon 还是停整个号。
    argon_pool_separate: parking_lot::Mutex<std::collections::HashMap<String, bool>>,
}

impl AgyProvider {
    /// 记下这个号最近一次额度快照里有没有独立的 Argon 组(见 [`Self::scope_pool_quota`])。
    fn note_quota_pools(&self, account_id: &str, q: &AccountQuota) {
        let separate = q.windows.iter().any(|w| w.label.starts_with("Argon"));
        self.argon_pool_separate.lock().insert(account_id.to_string(), separate);
    }

    /// Pro 号的 Argon 只有独立的周额度:argon 用完时 Gemini 池可能还有余量,不能禁整个号,
    /// 改报「模型不可用」,只让这个号暂时不接 argon(worker 记 (号,模型) 不可用标记并换号)。
    fn scope_pool_quota(&self, account_id: &str, upstream_model: &str, e: UpstreamError) -> UpstreamError {
        let separate = self.argon_pool_separate.lock().get(account_id).copied().unwrap_or(false);
        scope_argon_pool_quota(separate, upstream_model, e)
    }
    /// 符合 `gw_app::registry::ProviderFactory` 签名的同步工厂方法。
    pub fn from_config(
        cfg: &Value,
        _egress_client: reqwest::Client,
    ) -> anyhow::Result<Arc<dyn Provider>> {
        let binary_path = resolve_agy_binary_path(cfg);
        let runtime_root = resolve_runtime_root(cfg);
        let default_proxy = cfg
            .get("default_proxy")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);

        let image_cfg: ImageConfig = cfg
            .get("image")
            .cloned()
            .and_then(|v| serde_json::from_value(v).ok())
            .unwrap_or_default();

        let extra_models: Vec<String> = cfg
            .get("agy_extra_models")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(Value::as_str)
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_default();

        let session_registry = Arc::new(SessionRegistry::default());
        let held_turns: Arc<HeldTurns<HeldTurnState>> = Arc::new(HeldTurns::default());

        // 若处于 Tokio 运行时内,启动 60s 周期后台闲置清扫协程(持 Weak 引用,Provider 释放时自动退出),
        // 确保零流量时段到期的挂起轮次(5m)与温热会话(2h)亦能准时向 `agy acp` 发 `session/close` 回收内存!
        let daemon_pool = Arc::new(AgyDaemonPool::new(binary_path, runtime_root, default_proxy));
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            let weak_reg = Arc::downgrade(&session_registry);
            let weak_held = Arc::downgrade(&held_turns);
            let weak_pool = Arc::downgrade(&daemon_pool);
            handle.spawn(async move {
                let mut ticker = tokio::time::interval(std::time::Duration::from_secs(60));
                ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
                loop {
                    ticker.tick().await;
                    let (Some(reg), Some(held)) = (weak_reg.upgrade(), weak_held.upgrade()) else {
                        break;
                    };
                    reg.sweep_expired();
                    held.sweep_expired();
                    // PDF 附件 TTL / 总量清理(硬盘小)
                    if let Some(pool) = weak_pool.upgrade() {
                        let root = pool.runtime_root().to_path_buf();
                        let _ = tokio::task::spawn_blocking(move || {
                            crate::sandbox::sweep_attachments(
                                &root,
                                crate::sandbox::ATTACHMENT_TTL,
                                crate::sandbox::ATTACHMENT_MAX_TOTAL_BYTES,
                            )
                        })
                        .await;
                    }
                }
            });
        }

        Ok(Arc::new(Self {
            daemon_pool,
            mcp_bridge: OnceCell::new(),
            catalog: Arc::new(AgyModelCatalog::with_extra_models(extra_models)),
            session_registry,
            held_turns,
            echo_ring: Arc::new(ThinkingEchoRing::default()),
            policies: ContextPolicies::default(),
            image_cfg: RwLock::new(image_cfg),
            web_search_enabled: AtomicBool::new(true),
            hold_tool_streams: AtomicBool::new(true),
            argon_pool_separate: parking_lot::Mutex::new(std::collections::HashMap::new()),
        }))
    }

    async fn ensure_mcp_bridge(&self) -> Result<&Arc<LoopbackMcpBridge>, UpstreamError> {
        self.mcp_bridge
            .get_or_try_init(|| async {
                LoopbackMcpBridge::start().await.map_err(|e| {
                    UpstreamError::new(
                        UpstreamErrorKind::ServerError,
                        format!("启动本地回环 MCP 桥失败: {e}"),
                    )
                    .with_delivery(RequestDelivery::NotSubmitted)
                })
            })
            .await
    }
}

/// 见 [`AgyProvider::scope_pool_quota`]:额度用完时,只要用完的是独立额度池,就改报「模型不可用」
/// (只停这个号的这个模型),不让整个号冷却:
/// - 有独立 Argon 组(`argon_separate`,Pro 号)的 argon 请求;
/// - Claude / GPT-OSS(两种号都单独走 Claude/GPT 的 5 小时 + 周额度池,和 Gemini 无关)。
///
/// 其余原样返回。
fn scope_argon_pool_quota(argon_separate: bool, upstream_model: &str, e: UpstreamError) -> UpstreamError {
    if e.kind != UpstreamErrorKind::QuotaExhausted {
        return e;
    }
    let pool = if crate::models::is_non_gemini_model(upstream_model) {
        "Claude/GPT 额度池用完,只停该模型、不停整个号"
    } else if argon_separate && upstream_model.starts_with("gemini-4-argon") {
        "Pro 号的 Argon 周额度用完,只停 argon、不停整个号"
    } else {
        return e;
    };
    UpstreamError::new(UpstreamErrorKind::ModelNotAvailable, format!("{pool}: {}", e.message))
        .with_status(429)
        .with_delivery(e.delivery)
}

#[async_trait]
impl Provider for AgyProvider {
    fn family(&self) -> &'static str {
        "agy"
    }

    fn account_schema(&self) -> &'static [FieldSpec] {
        AGY_ACCOUNT_SCHEMA
    }

    fn validate_on_load(&self) -> bool {
        true
    }

    fn validate_account(&self, account: &Account) -> Result<(), UpstreamError> {
        let rt = account
            .extra_str("refresh_token")
            .map(str::trim)
            .unwrap_or("");
        if rt.is_empty() {
            return Err(UpstreamError::bad_request(format!(
                "agy 账号 {} 缺少 refresh_token",
                account.account_id
            )));
        }
        if let Some(proxy) = account
            .extra_str("proxy")
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            reqwest::Proxy::all(proxy).map_err(|e| {
                UpstreamError::bad_request(format!(
                    "agy 账号 {} 的出口代理 URL 格式非法: {e}",
                    account.account_id
                ))
            })?;
        }
        Ok(())
    }

    /// 挂载 `/v1/chat/completions` 与 `/v1/responses`,让 Anthropic / OpenAI / Cursor / Codex 全客户端直连。
    fn openai_wire(&self) -> bool {
        true
    }

    /// 有状态会话续写必须按客户 API Key 分层隔离,杜绝多租户同开场白串话。
    fn affinity_scoped_by_client(&self) -> bool {
        true
    }

    /// 令牌由各账号常驻 `agy acp` 守护进程经美区代理独占刷新并通过 `poll_token_updates` 回写 SQLite,
    /// 免除 worker 周期预刷任务争抢刷新令牌。
    fn refresh_exempt(&self, _account: &Account) -> bool {
        true
    }

    fn hot_settings_supported(&self) -> bool {
        true
    }

    fn apply_hot_settings(&self, settings: &Value) -> Result<(), String> {
        {
            let mut img = self.image_cfg.write().unwrap_or_else(|p| p.into_inner());
            gw_media::image::apply_settings(&mut img, settings);
        }

        apply_binary_path_setting(&self.daemon_pool, settings);

        if let Some(arr) = settings.get("agy_extra_models").and_then(Value::as_array) {
            let extra: Vec<String> = arr
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect();
            self.catalog.set_extra_models(extra);
        }

        if let Some(ws) = settings.get("agy_web_search").and_then(Value::as_bool) {
            self.web_search_enabled.store(ws, Ordering::Relaxed);
        }

        if let Some(hold) = settings
            .get("agy_hold_tool_streams")
            .and_then(Value::as_bool)
        {
            self.hold_tool_streams.store(hold, Ordering::Relaxed);
        }

        if let Some(tg) = settings.get("agy_tool_guard").and_then(Value::as_str) {
            let opt = (!tg.trim().is_empty()).then(|| tg.to_string());
            self.policies.set_tool_guard(opt);
        }

        if let Some(nudge) = settings.get("agy_tool_loop_nudge").and_then(Value::as_str) {
            let opt = (!nudge.trim().is_empty()).then(|| nudge.to_string());
            self.policies.set_tool_loop_nudge(opt);
        }

        // 放最后:非法规则只报错、沿用旧规则,不影响上面各项已生效。
        if let Some(raw) = settings
            .get(gw_core::config::agy_prompt::SETTING_KEY)
            .and_then(Value::as_str)
        {
            let rw = crate::prompt_rewrite::PromptRewriter::from_setting(raw)
                .map_err(|e| format!("agy_prompt_rewrites 未生效,沿用旧规则: {e}"))?;
            self.policies.set_prompt_rewriter(rw);
        }

        Ok(())
    }

    fn settings_fingerprints(&self) -> serde_json::Map<String, Value> {
        let (guard_rev, nudge_rev) = self.policies.fingerprints();
        let mut m = serde_json::Map::new();
        m.insert("agy_guard_rev".into(), json!(guard_rev));
        m.insert("agy_loop_nudge_rev".into(), json!(nudge_rev));
        m.insert(
            "agy_prompt_rewrites_rev".into(),
            json!(self.policies.prompt_rewriter().rev()),
        );
        m.insert(
            "agy_web_search".into(),
            json!(self.web_search_enabled.load(Ordering::Relaxed)),
        );
        m.insert(
            "agy_hold_tool_streams".into(),
            json!(self.hold_tool_streams.load(Ordering::Relaxed)),
        );
        m.insert(
            "agy_warm_daemons".into(),
            json!(self.daemon_pool.active_daemon_count()),
        );
        m.insert(
            "agy_warm_sessions".into(),
            json!(self.session_registry.len()),
        );
        m.insert("agy_held_turns".into(), json!(self.held_turns.len()));
        m
    }

    fn affinity_key(&self, req: &ChatRequest) -> Option<String> {
        affinity_with_anchor(&self.session_registry, &req.body)
    }

    fn account_supports_model(&self, account: &Account, model: &str) -> bool {
        self.catalog.account_supports_model(account, model)
    }

    async fn list_models(&self) -> Result<Vec<ModelInfo>, UpstreamError> {
        let ids = self.catalog.supported_models();
        Ok(ids
            .into_iter()
            .map(|id| ModelInfo {
                display_name: Some(id.clone()),
                context_length: Some(crate::models::context_limit_for(&id) as u32),
                id,
                supports_thinking: true,
                supports_tools: true,
                supports_vision: true,
            })
            .collect())
    }

    fn poll_token_updates(&self) -> Vec<(String, BTreeMap<String, Value>)> {
        let mut merged: BTreeMap<String, BTreeMap<String, Value>> = BTreeMap::new();
        for wb in self.daemon_pool.drain_token_updates() {
            let id = wb.account_id.clone();
            let entry = merged.entry(id).or_default();
            for (k, v) in wb.into_extra_delta() {
                entry.insert(k, v);
            }
        }
        for (id, models) in self.catalog.drain_dirty_account_models() {
            let inferred_plan = if models.iter().any(|m| m.starts_with("gemini-4-")) {
                "Ultra"
            } else {
                "Pro"
            };
            let entry = merged.entry(id).or_default();
            entry.insert("available_models".to_string(), json!(models));
            entry.insert(
                "plan_type".to_string(),
                Value::String(inferred_plan.to_string()),
            );
        }
        merged.into_iter().collect()
    }

    /// 供管理台手动点击「刷新」时调用:强制重启该账号守护进程并建一次空会话触发美区 OAuth 刷新与模型探测。
    async fn refresh_auth(&self, account: &Account) -> Result<Account, UpstreamError> {
        let mut probe_acct = account.clone();
        // 将探针副本的 expires_at 置为过去时刻,强制 agy 向 Google 刷新一次最新 access_token
        probe_acct.extra.insert(
            "expires_at".into(),
            Value::String("2000-01-01T00:00:00Z".into()),
        );

        let daemon = self
            .daemon_pool
            .respawn_for_refresh(&probe_acct, &self.session_registry)
            .await?;
        let (sid, _) = daemon.create_session(None, None, &self.catalog).await?;
        daemon.close_session_fire_and_forget(sid);

        let mut updated = account.clone();
        for wb in self
            .daemon_pool
            .drain_token_updates_for_account(&account.account_id)
        {
            for (k, v) in wb.into_extra_delta() {
                updated.extra.insert(k, v);
            }
        }
        Ok(updated)
    }

    /// 供管理台导入「验活」(`POST /admin/api/accounts/{id}/quota`)与启动只读检查使用:
    /// - 若该账号尚未启动守护进程或尚未探测可用模型,走专属代理执行一次纯控制面
    ///   `initialize` + `session/new` + `session/close`(零对话、零 Token 消耗!),
    ///   既可当场揪出 `invalid_grant` 失效死号并回写新 `access_token`,又预热了常驻进程与分账号模型表;
    /// - 一旦该账号已完成过预热与模型探测,直接 0ms 返回 `Ok(None)`,使后台周期配额轮询零开销。
    async fn account_quota(
        &self,
        account: &Account,
    ) -> Result<Option<AccountQuota>, UpstreamError> {
        let warm = self.daemon_pool.has_alive_daemon(account)
            && self.catalog.has_live_models(&account.account_id);

        let daemon = self
            .daemon_pool
            .get_or_spawn(account, &self.session_registry)
            .await?;
        if !warm {
            let (sid, _) = daemon.create_session(None, None, &self.catalog).await?;
            daemon.close_session_fire_and_forget(sid);
        }

        // 2026-11-19:wire 驱动的号改由 agy-wire 用与 agy 同一套 Go 传输查(TLS、UA、头顺序一致,
        // 额度汇总缓存 10 分钟),不再由网关自己的 HTTP 客户端直连 —— 以前同一个号的流量里混着
        // 两种客户端指纹(1.5.11 对照报告「应该改 #3」)。失败只记日志、不影响账号健康。
        if crate::acp::agy_driver_is_wire(account) {
            return match daemon.wire_quota().await {
                Ok((lca, summary)) => {
                    let q = crate::quota::build_quota(&lca, &summary);
                    self.note_quota_pools(&account.account_id, &q);
                    Ok(Some(q))
                }
                Err(e) => {
                    tracing::warn!(account = %account.account_id, "agy 额度查询(经 agy-wire)失败: {e}");
                    Ok(None)
                }
            };
        }

        // 2026-11-15:额度与真实档位(只读接口,走账号自己的代理;失败只记日志、不影响账号健康)
        // 只剩官方 agy 驱动的号走这条网关直连路径。
        let Some(at) = daemon.current_access_token() else {
            return Ok(None);
        };
        let proxy = self.daemon_pool.effective_proxy(account);
        match crate::quota::fetch_quota(&at, proxy.as_deref()).await {
            Ok(q) => {
                self.note_quota_pools(&account.account_id, &q);
                Ok(Some(q))
            }
            Err(e) => {
                tracing::warn!(account = %account.account_id, "agy 额度查询失败: {e}");
                Ok(None)
            }
        }
    }

    async fn chat(&self, mut req: ChatRequest, ctx: &CallCtx) -> Result<ChatStream, UpstreamError> {
        // 0. 记下「本请求尾巴 → 本轮用的原始亲和键」,下一轮键变了也能接回(见 `crate::realign`)。
        //    必须在压图之前算:下一轮选号时看到的是客户端原样的请求。
        if !ctx.session_id.starts_with("probe-") {
            note_request_anchor(&self.session_registry, &req.body);
        }
        // 1. 多模态附件总数封顶 + 解压炸弹护栏图像压缩
        let _ = gw_media::media_cap::cap_body_media(
            &mut req.body,
            gw_media::media_cap::DEFAULT_MAX_MEDIA,
            gw_media::media_cap::DEFAULT_SHED_STEP,
        );
        let img_cfg = *self.image_cfg.read().unwrap_or_else(|p| p.into_inner());
        gw_media::image::compress_body_images(&mut req.body, &img_cfg).await;

        let resolved_model = resolve_model_and_thought_level(&req.body);
        let client_model_name = if req.model.trim().is_empty() {
            resolved_model.upstream_model.clone()
        } else {
            req.model.clone()
        };

        let body_affinity = affinity_key_from_body(&req.body);
        let cache_session = !ctx.session_id.starts_with("probe-")
            && (!ctx.session_id.is_empty() || body_affinity.is_some());
        let base_conv_id = if !ctx.session_id.is_empty() {
            uuid::Uuid::new_v5(&uuid::Uuid::NAMESPACE_OID, ctx.session_id.as_bytes()).to_string()
        } else {
            base_conversation_id(&req.body, None)
        };

        // PDF 附件:agy 的 ACP 消息不收 PDF(resource 块被忽略、image 块拒 application/pdf),
        // 但 agy 自带 read_file 能原生读 PDF。落盘到本会话附件目录,原位换成「用 read_file 读此路径」。
        // 以前 document 块被静默丢弃,opencode 读 PDF 拿到空结果反复重读(2026-11-15)。
        if crate::sandbox::has_binary_documents(&req.body) {
            let dir = crate::sandbox::session_attachment_dir(
                &self.daemon_pool.account_dir(&ctx.account.account_id),
                &base_conv_id,
            );
            let owner = crate::sandbox::privdrop_ids(&ctx.account.account_id);
            let n = crate::sandbox::materialize_documents(&mut req.body, &dir, owner);
            if n > 0 {
                crate::sandbox::sweep_attachments(
                    self.daemon_pool.runtime_root(),
                    crate::sandbox::ATTACHMENT_TTL,
                    crate::sandbox::ATTACHMENT_MAX_TOTAL_BYTES,
                );
            }
        }

        // 客户端压缩对话的请求:在原会话里做(会话照续、工具照挂),模型调工具由网关回绝(见 `compaction`)。
        let is_compaction = crate::compaction::is_compaction_request(&req.body);
        let client_tools: Vec<Value> = req
            .body
            .get("tools")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        if is_compaction {
            tracing::info!(
                account = %ctx.account.account_id,
                conv = %base_conv_id,
                model = %resolved_model.upstream_model,
                declared_tools = client_tools.len(),
                "agy 识别为客户端上下文压缩请求,在原会话里压缩(工具调用由网关回绝)"
            );
        }
        let t_fp = tools_fingerprint(&client_tools);
        let hold_enabled = self.hold_tool_streams.load(Ordering::Relaxed);

        // 虚拟缓存模拟:按改写前的请求体(system + tools + messages)取前缀指纹,
        // 账号 + 稳定会话双键隔离;上游没给真实缓存时用它兜底(见 `cache_sim`)。
        let sim_fps = crate::cache_sim::fingerprints_from_request_body(&req.body);
        let sim_key = crate::cache_sim::sim_session_key(&ctx.account.account_id, &base_conv_id);
        let sim = crate::cache_sim::peek(&sim_key, &resolved_model.upstream_model, &sim_fps);

        // 上下文硬上限:超了 agy 会静默压缩历史(按模型分档,见 `models::context_limit_for`)。
        // 在发给 agy 之前拦下,按官方原文报 400,让客户端自己压缩,尽量不触发服务端压缩。
        // 压缩请求本身豁免:拦它等于让客户端永远压缩不了(超出部分由 agy 自己压缩后照样出摘要)。
        // 2026-11-19:本地估算比谷歌实际少 30%~45%(见 `ctx_calib`),改为按校准后的
        // 「谷歌实际 token」预测值和真实上限比,否则估算 450k 时实际已到 600k+。
        let ctx_limit = crate::models::upstream_context_limit_for(&resolved_model.upstream_model);
        let pred = crate::ctx_calib::predict(&base_conv_id, &resolved_model.upstream_model, sim.total_tokens);
        if pred.predicted > ctx_limit && is_compaction {
            tracing::info!(
                account = %ctx.account.account_id,
                conv = %base_conv_id,
                estimated_tokens = sim.total_tokens,
                predicted_tokens = pred.predicted,
                ctx_limit,
                "agy 压缩请求超上下文上限,豁免放行"
            );
        }
        if pred.predicted > ctx_limit && !is_compaction {
            tracing::info!(
                account = %ctx.account.account_id,
                conv = %base_conv_id,
                model = %resolved_model.upstream_model,
                estimated_tokens = sim.total_tokens,
                predicted_tokens = pred.predicted,
                ratio = pred.ratio,
                ratio_from_conv = pred.from_conv,
                "agy 请求体超上下文上限,已拒绝并提示客户端压缩"
            );
            return Err(UpstreamError::bad_request_visible(
                crate::models::context_too_long_message(pred.predicted, ctx_limit),
            )
            .with_delivery(RequestDelivery::NotSubmitted));
        }

        // 协议模式 v2(extra.agy_driver = "wire2"):整段对话结构化交给 agy-wire,
        // 不走 ACP 会话续用 / MCP 中转挂起 / 铺历史(见 `acp::wire_chat`)。
        if crate::acp::agy_driver_is_wire2(&ctx.account) {
            let daemon = self
                .daemon_pool
                .get_or_spawn(&ctx.account, &self.session_registry)
                .await?;
            return crate::acp::wire_chat::chat_via_wire(
                daemon,
                crate::acp::wire_chat::WireChatArgs {
                    account: ctx.account.clone(),
                    conv_key: base_conv_id.clone(),
                    base_conversation_id: base_conv_id.clone(),
                    upstream_model: resolved_model.upstream_model.clone(),
                    emit_thinking: resolved_model.emit_thinking,
                    client_model_name: client_model_name.clone(),
                    body: req.body,
                    is_compaction,
                    policies: self.policies.clone(),
                    sim,
                    sim_key,
                    sim_fps,
                    pool: self.daemon_pool.clone(),
                },
            )
            .await
            .map_err(|e| self.scope_pool_quota(&ctx.account.account_id, &resolved_model.upstream_model, e));
        }

        // 压缩请求撞上挂起的工具轮:不能像普通续跑那样把结果写回挂着的调用、指令并在结果后面
        // (模型把它当工具输出无视,线上 opencode 压缩回了 read)。取消那一轮,在同一会话里把
        // 「工具结果 + 压缩指令」作为新用户消息发出;取消不干净才退回下面的常规路径。
        if is_compaction {
            if let Some((held_state, pending)) = self.held_turns.take(
                &ctx.account.account_id,
                &base_conv_id,
                &extract_trailing_tool_results(&req.body),
            ) {
                let (mut blocks, priming) = crate::context::tail_prompt_blocks(
                    &req.body,
                    &ctx.account.account_id,
                    &base_conv_id,
                    &self.echo_ring,
                );
                if priming.is_empty() {
                    if let Some(crate::context::AcpPromptBlock::Text { text }) = blocks
                        .iter_mut()
                        .find(|b| matches!(b, crate::context::AcpPromptBlock::Text { .. }))
                    {
                        *text = format!("{}{text}", crate::acp::HELD_RESULT_PREAMBLE);
                    }
                    blocks.push(crate::context::AcpPromptBlock::Text {
                        text: crate::compaction::COMPACTION_GUIDE.to_string(),
                    });
                    let mut body_copy = req.body.clone();
                    let req_fps = crate::context::request_msg_fps(
                        &mut body_copy,
                        &ctx.account.account_id,
                        &base_conv_id,
                        &self.echo_ring,
                    );
                    tracing::info!(
                        conv = %base_conv_id,
                        account = %ctx.account.account_id,
                        decision = "held_compact",
                        reason = "-",
                        msgs = req_fps.len(),
                        "agy 会话判定"
                    );
                    let run_ctx = TurnRunContext {
                        account_id: ctx.account.account_id.clone(),
                        base_conversation_id: base_conv_id.clone(),
                        client_model_name: client_model_name.clone(),
                        emit_thinking: resolved_model.emit_thinking,
                        hold_tool_streams: hold_enabled,
                        cache_session,
                        req_all_msg_fps: req_fps,
                        tools_fp: t_fp,
                        current_model: resolved_model.upstream_model.clone(),
                        session_registry: self.session_registry.clone(),
                        held_turns: self.held_turns.clone(),
                        echo_ring: self.echo_ring.clone(),
                        sim,
                        sim_key: sim_key.clone(),
                        sim_fps: Some(sim_fps.clone()),
                        chain_billed_in: 0,
                        deny_client_tools: true,
                    };
                    match crate::acp::compact_on_held_turn(held_state, pending, blocks, run_ctx)
                        .await?
                    {
                        crate::acp::HeldCompaction::Started(stream) => return Ok(stream),
                        crate::acp::HeldCompaction::Unavailable => {}
                    }
                }
                // 走到这里:本条消息自己就超单条上限(极少见),或挂起轮取消不干净。
                // 挂起项已取出,随 Drop 关掉那个会话;下面按常规路径重铺。
            }
        }

        // 2. 快路径:检查是否命中挂流续跑(`HeldTurns`)!
        //    若客户端末条消息携带匹配的 tool_result,零历史重传原位唤醒挂起的 POST /mcp!
        let incoming_tool_results = extract_trailing_tool_results(&req.body);
        // 挂起轮所在的进程撑不到下一步时,摘下来的 (会话 id, MCP 桥句柄):稍后在当前进程里恢复
        let mut migrate_held: Option<(String, Arc<crate::mcp_bridge::SessionBridgeHandle>)> = None;
        if hold_enabled && !is_compaction && !incoming_tool_results.is_empty() {
            if let Some((held_state, matched_outcomes)) = self.held_turns.take_matching(
                &ctx.account.account_id,
                &base_conv_id,
                &incoming_tool_results,
            ) {
                if self
                    .daemon_pool
                    .held_daemon_expiring(&ctx.account, &held_state.daemon)
                {
                    let pending = matched_outcomes.into_iter().map(|(tx, _)| tx).collect();
                    migrate_held = Some(crate::acp::detach_held_turn(held_state, pending).await);
                } else {
                    // 计算本轮消息指纹供 EndTurn 时 confirm 登记(只算指纹,不碰注册表)
                    let mut body_copy = req.body.clone();
                    let req_fps = crate::context::request_msg_fps(
                        &mut body_copy,
                        &ctx.account.account_id,
                        &base_conv_id,
                        &self.echo_ring,
                    );
                    tracing::info!(
                        conv = %base_conv_id,
                        account = %ctx.account.account_id,
                        decision = "held_resume",
                        reason = "-",
                        msgs = req_fps.len(),
                        "agy 会话判定"
                    );
                    let run_ctx = TurnRunContext {
                        account_id: ctx.account.account_id.clone(),
                        base_conversation_id: base_conv_id,
                        client_model_name,
                        emit_thinking: resolved_model.emit_thinking,
                        hold_tool_streams: hold_enabled,
                        cache_session,
                        req_all_msg_fps: req_fps,
                        tools_fp: t_fp,
                        current_model: resolved_model.upstream_model.clone(),
                        session_registry: self.session_registry.clone(),
                        held_turns: self.held_turns.clone(),
                        echo_ring: self.echo_ring.clone(),
                        sim,
                        sim_key,
                        sim_fps: Some(sim_fps),
                        chain_billed_in: 0,
                        deny_client_tools: false,
                    };
                    return resume_held_turn(held_state, matched_outcomes, run_ctx).await;
                }
            }
        } else if !hold_enabled {
            self.held_turns
                .remove(&ctx.account.account_id, &base_conv_id);
        }

        // 3. 常规路径:获取该账号的温热 `agy acp` 守护进程 + 增量续轮 / 折叠新建会话
        let bridge = self.ensure_mcp_bridge().await?;
        let daemon = self
            .daemon_pool
            .get_or_spawn(&ctx.account, &self.session_registry)
            .await?;

        // 压缩轮不把 agy 自带工具翻译成客户端工具(翻译了就会给客户端发 tool_use),也不放行联网搜索
        let builtin_xlate = if is_compaction {
            BuiltinXlate::from_tools(&[])
        } else {
            BuiltinXlate::from_tools(&client_tools)
        };
        // 若全局开启联网搜索且客户端未自行接管 WebSearch 工具,放行 Google 原生 search_web
        let allow_builtin_ws = !is_compaction
            && self.web_search_enabled.load(Ordering::Relaxed)
            && !client_declares_web_search(&client_tools);

        // 挂起的工具轮所在进程已退出或令牌将尽:在当前进程恢复原会话,工具结果以文字续发
        let mut migrated: Option<PreparedPrompt> = None;
        if let Some((sid, bridge_handle)) = migrate_held {
            // 在副本上归一:恢复失败时下面整段重铺要用原请求体,客户端系统提示才不会丢
            let mut norm_body = req.body.clone();
            let system_append =
                system_append_for(&mut norm_body, !client_tools.is_empty(), &self.policies);
            let mcp_url = (!client_tools.is_empty()).then(|| bridge_handle.mcp_url());
            match daemon
                .resume_session(&sid, mcp_url.as_deref(), system_append.as_deref())
                .await
            {
                Ok(model) => {
                    let (mut blocks, priming) = tail_prompt_blocks(
                        &norm_body,
                        &ctx.account.account_id,
                        &base_conv_id,
                        &self.echo_ring,
                    );
                    if let Some(AcpPromptBlock::Text { text }) = blocks
                        .iter_mut()
                        .find(|b| matches!(b, AcpPromptBlock::Text { .. }))
                    {
                        *text = format!("{}{text}", crate::acp::HELD_RESULT_PREAMBLE);
                    }
                    let mut body_copy = norm_body;
                    let all_msg_fps = crate::context::request_msg_fps(
                        &mut body_copy,
                        &ctx.account.account_id,
                        &base_conv_id,
                        &self.echo_ring,
                    );
                    tracing::info!(
                        conv = %base_conv_id,
                        account = %ctx.account.account_id,
                        decision = "held_migrate",
                        reason = "daemon_expiring",
                        msgs = all_msg_fps.len(),
                        "agy 会话判定"
                    );
                    migrated = Some(PreparedPrompt {
                        system_append,
                        blocks,
                        priming,
                        all_msg_fps,
                        warm_continue: Some(WarmSessionRecord {
                            account_id: ctx.account.account_id.clone(),
                            acp_session_id: sid,
                            bridge_handle,
                            completed_req_fps: Vec::new(),
                            tools_fp: t_fp,
                            current_model: model,
                            updated_at: std::time::Instant::now(),
                            close_guard: SessionCloseGuard::noop(),
                            pending_builtin: None,
                            daemon_instance: daemon.instance_id(),
                        }),
                        stale_acp_session_to_close: None,
                    });
                }
                Err(e) => {
                    tracing::warn!(
                        account = %ctx.account.account_id,
                        conv = %base_conv_id,
                        session_id = %sid,
                        "agy 挂起轮迁移:新进程恢复原会话失败,改为整段重铺: {e}"
                    );
                    daemon.discard_session_records(&sid);
                }
            }
        }

        let mut prepared = match migrated {
            Some(p) => p,
            None => {
                let mut p = prepare_prompt(
                    &mut req.body,
                    &ctx.account.account_id,
                    &base_conv_id,
                    t_fp,
                    !client_tools.is_empty(),
                    &self.session_registry,
                    &self.echo_ring,
                    &self.policies,
                );
                // 温热会话加载在另一个 agy 进程实例里(每小时换令牌的进程轮换、崩溃重启):
                // 对话库还在盘上,在当前进程里恢复它,历史不用重发
                let stale = p
                    .warm_continue
                    .as_ref()
                    .filter(|w| w.daemon_instance != daemon.instance_id())
                    .map(|w| (w.acp_session_id.clone(), w.bridge_handle.mcp_url()));
                if let Some((sid, url)) = stale {
                    let mcp_url = (!client_tools.is_empty()).then_some(url);
                    match daemon
                        .resume_session(&sid, mcp_url.as_deref(), p.system_append.as_deref())
                        .await
                    {
                        Ok(model) => {
                            tracing::info!(
                                account = %ctx.account.account_id,
                                conv = %base_conv_id,
                                session_id = %sid,
                                "agy 进程已换:已在新进程恢复原会话(历史不重发)"
                            );
                            if let Some(w) = p.warm_continue.as_mut() {
                                w.current_model = model;
                                w.daemon_instance = daemon.instance_id();
                            }
                        }
                        Err(e) => {
                            tracing::warn!(
                                account = %ctx.account.account_id,
                                conv = %base_conv_id,
                                session_id = %sid,
                                "agy 新进程恢复原会话失败,改为整段重铺: {e}"
                            );
                            daemon.discard_session_records(&sid);
                            let system = p.system_append.take();
                            // 登记表里的记录已被上一次查询取走,这次必然判为新会话、整段(分段)重铺
                            p = prepare_prompt(
                                &mut req.body,
                                &ctx.account.account_id,
                                &base_conv_id,
                                t_fp,
                                !client_tools.is_empty(),
                                &self.session_registry,
                                &self.echo_ring,
                                &self.policies,
                            );
                            p.system_append = system;
                        }
                    }
                }
                p
            }
        };
        if is_compaction {
            prepared.blocks.push(crate::context::AcpPromptBlock::Text {
                text: crate::compaction::COMPACTION_GUIDE.to_string(),
            });
        }

        let run_ctx = TurnRunContext {
            account_id: ctx.account.account_id.clone(),
            base_conversation_id: base_conv_id,
            client_model_name,
            emit_thinking: resolved_model.emit_thinking,
            hold_tool_streams: hold_enabled,
            cache_session,
            req_all_msg_fps: prepared.all_msg_fps.clone(),
            tools_fp: t_fp,
            current_model: resolved_model.upstream_model.clone(),
            session_registry: self.session_registry.clone(),
            held_turns: self.held_turns.clone(),
            echo_ring: self.echo_ring.clone(),
            sim,
            sim_key,
            sim_fps: Some(sim_fps),
            chain_billed_in: 0,
            deny_client_tools: is_compaction,
        };

        start_new_or_warm_turn(
            daemon,
            bridge,
            &self.catalog,
            prepared,
            &client_tools,
            builtin_xlate,
            allow_builtin_ws,
            &resolved_model,
            run_ctx,
        )
        .await
    }
}

/// 热设置 `agy_binary_path`:字段在就生效,空串 = 回到默认探测路径;字段不在不动。
///
/// 2026-11-21:旧版只认非空值,清空设置后池里一直留着实验路径(文件已删),
/// 官方 agy 号拉进程报 No such file,管理接口 quota 502。
fn apply_binary_path_setting(pool: &AgyDaemonPool, settings: &Value) {
    if let Some(bin) = settings.get("agy_binary_path").and_then(Value::as_str) {
        pool.set_binary_path(resolve_agy_binary_path(&serde_json::json!({ "agy_binary_path": bin })));
    }
}

fn resolve_agy_binary_path(cfg: &Value) -> PathBuf {
    if let Some(p) = cfg
        .get("agy_binary_path")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return PathBuf::from(p);
    }
    if let Ok(env_p) = std::env::var("AGY_BINARY_PATH") {
        let trimmed = env_p.trim();
        if !trimmed.is_empty() {
            return PathBuf::from(trimmed);
        }
    }
    let mut candidates = vec![PathBuf::from("/usr/local/bin/agy")];
    if let Ok(home) = std::env::var("HOME") {
        candidates.push(PathBuf::from(&home).join(".local/bin/agy"));
        candidates.push(PathBuf::from(&home).join(".antigravity/bin/agy"));
    }
    for c in candidates {
        if c.is_file() {
            return c;
        }
    }
    PathBuf::from("agy")
}

fn resolve_runtime_root(cfg: &Value) -> PathBuf {
    if let Some(p) = cfg
        .get("agy_runtime_dir")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return PathBuf::from(p);
    }
    if let Ok(env_p) = std::env::var("AGY_RUNTIME_DIR") {
        let trimmed = env_p.trim();
        if !trimmed.is_empty() {
            return PathBuf::from(trimmed);
        }
    }
    std::env::temp_dir().join(format!("ws-rt-{}", std::process::id()))
}

/// 亲和键是否只是按内容哈希出来的(没有 metadata 会话 ID 等显式锚点),见 `affinity_key_from_body`。
fn is_content_hash_key(k: &str) -> bool {
    k.starts_with("agy-conv:")
}

/// 选号用的亲和键。没有显式会话锚点、只能按内容哈希的请求(第三方 chatbox)键每轮可能都变
/// (滑动窗口丢最早消息、system 带时间),先按「上一轮请求的尾巴」找回原来的键(见 `crate::realign`)。
fn affinity_with_anchor(registry: &SessionRegistry, body: &Value) -> Option<String> {
    let own = affinity_key_from_body(body);
    if own.as_deref().is_some_and(is_content_hash_key) {
        if let Some(prev) = crate::realign::anchor_keys(body)
            .probe
            .and_then(|probe| registry.anchors.find(probe))
        {
            return Some(prev);
        }
    }
    own
}

/// 记下「本请求尾巴 → 本轮用的原始亲和键」,下一轮键变了也能接回。本轮失败也无害:
/// 键指向的会话没登记,下一轮照旧是新会话。
fn note_request_anchor(registry: &SessionRegistry, body: &Value) {
    let Some(raw) = affinity_with_anchor(registry, body).filter(|k| is_content_hash_key(k)) else {
        return;
    };
    if let Some(tail) = crate::realign::anchor_keys(body).own_tail {
        registry.anchors.note(tail, &raw);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// chatbox 的会话键每轮都变(system 带时间、滑动窗口丢最早消息)时,选号前按上一轮请求的
    /// 尾巴找回原来的键;带显式会话 ID 的请求不受影响。
    #[test]
    fn 会话键变了也能按上一轮尾巴找回原键() {
        let reg = SessionRegistry::default();
        let req = |sys: &str, turns: &[(&str, &str)]| {
            json!({
                "system": sys,
                "messages": turns.iter().map(|(r, t)| json!({"role": r, "content": t})).collect::<Vec<_>>()
            })
        };
        let r1 = req("now=10:00", &[("user", "u1"), ("assistant", "a1"), ("user", "u2")]);
        let k1 = affinity_with_anchor(&reg, &r1).unwrap();
        note_request_anchor(&reg, &r1);

        // 第 2 轮:system 变了、还丢掉了 u1
        let r2 = req("now=10:05", &[("assistant", "a1"), ("user", "u2"), ("assistant", "a2"), ("user", "u3")]);
        assert_ne!(affinity_key_from_body(&r2), Some(k1.clone()), "按内容哈希键本该变");
        assert_eq!(affinity_with_anchor(&reg, &r2), Some(k1.clone()));
        // 第 2 轮登记后,第 3 轮(再丢两条)仍回到同一个键
        note_request_anchor(&reg, &r2);
        let r3 = req("now=10:09", &[("assistant", "a2"), ("user", "u3"), ("assistant", "a3"), ("user", "u4")]);
        assert_eq!(affinity_with_anchor(&reg, &r3), Some(k1));

        // 对不上的对话照旧用自己的键
        let other = req("now=10:05", &[("user", "x"), ("assistant", "y"), ("user", "z"), ("assistant", "w"), ("user", "v")]);
        assert_eq!(affinity_with_anchor(&reg, &other), affinity_key_from_body(&other));

        // 带 metadata 会话 ID 的请求不查索引
        let mut meta = r2.clone();
        meta["metadata"] = json!({"session_id": "s-1"});
        assert_eq!(affinity_with_anchor(&reg, &meta).as_deref(), Some("agy-meta:s-1"));
    }

    #[test]
    fn pro_号_argon_额度用完只停_argon() {
        let q = || UpstreamError::new(UpstreamErrorKind::QuotaExhausted, "Individual quota reached").with_quota_resets_at(1);
        let e = scope_argon_pool_quota(true, "gemini-4-argon-high", q());
        assert_eq!(e.kind, UpstreamErrorKind::ModelNotAvailable, "Pro 号 argon 周额度用完只停 argon");
        // Ultra(argon 在 Gemini 组里)或非 argon 模型:整号的窗口额度用完,原样交给调度器按重置时刻冷却。
        assert_eq!(scope_argon_pool_quota(false, "gemini-4-argon-high", q()).kind, UpstreamErrorKind::QuotaExhausted);
        let g = scope_argon_pool_quota(true, "gemini-4-neon-high", q());
        assert_eq!(g.kind, UpstreamErrorKind::QuotaExhausted);
        assert_eq!(g.quota_resets_at, Some(1), "原样保留重置时刻");
        // Claude / GPT-OSS 是独立额度池:不论 Pro / Ultra 都只停该模型,Gemini 照常接。
        for m in ["claude-opus-5-5-high", "claude-sonnet-5-5-low", "gpt-oss-120b-medium"] {
            for sep in [true, false] {
                assert_eq!(scope_argon_pool_quota(sep, m, q()).kind, UpstreamErrorKind::ModelNotAvailable, "{m}");
            }
        }
        let other = UpstreamError::new(UpstreamErrorKind::ModelNotAvailable, "x");
        assert_eq!(scope_argon_pool_quota(true, "claude-opus-5-5-high", other).message, "x", "非额度错误原样返回");
    }

    /// 2026-11-21:热设置清空 agy_binary_path 要回到默认路径,不能留着上一次的实验路径。
    #[test]
    fn 清空热设置的二进制路径回到默认() {
        let default = resolve_agy_binary_path(&Value::Null);
        let pool = AgyDaemonPool::new(default.clone(), std::env::temp_dir(), None);
        let exp = std::path::PathBuf::from("/app/data/agy-exp");
        apply_binary_path_setting(&pool, &json!({"agy_binary_path": " /app/data/agy-exp "}));
        assert_eq!(pool.current_binary_path(), exp);
        apply_binary_path_setting(&pool, &json!({"agy_binary_path": ""}));
        assert_eq!(pool.current_binary_path(), default, "空串回到默认探测路径");
        apply_binary_path_setting(&pool, &json!({"agy_binary_path": "/app/data/agy-exp"}));
        apply_binary_path_setting(&pool, &json!({}));
        assert_eq!(pool.current_binary_path(), exp, "没带这个字段时不动");
    }

    #[test]
    fn 同步环境无_tokio_runtime_亦可安全构造_provider() {
        let p = AgyProvider::from_config(&Value::Null, reqwest::Client::new()).unwrap();
        assert_eq!(p.family(), "agy");
        assert!(p.openai_wire());
        assert!(p.affinity_scoped_by_client());
        assert!(p.hot_settings_supported());
    }
}
