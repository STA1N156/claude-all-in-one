//! gw-dario —— Claude OAuth 号经 dario 直连 api.anthropic.com 的 Provider。
//!
//! 每个号一个**原版** dario 进程(由 `sidecars/dario-supervisor` 管理),令牌交接给 dario 后
//! 由它独占刷新;caio 只负责交接、同步出口、按号路由。见 [`supervisor`]。
mod cc;
mod chat;
mod account_issue;
mod credentials;
mod datefmt;
mod nodes;
pub mod oauth;
pub mod supervisor;
mod token;
mod usage;

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use async_trait::async_trait;
use gw_core::account::{Account, FieldSpec, FieldType};
use gw_core::error::{UpstreamError, UpstreamErrorKind};
use gw_core::model::ModelInfo;
use gw_core::provider::{CallCtx, ChatRequest, ChatStream, Provider};

pub use credentials::parse_cc_credentials;

/// 离线回放(`examples/cc_translate_replay.rs`):给一条请求体和 dario 的 CC 模板原文,返回它在
/// `dario_cc_translate=on` 时会怎么发(透传 / 翻译后的报文 / 拒绝原因)。只算不发。
#[doc(hidden)]
pub fn cc_replay(body: &serde_json::Value, template_json: &str) -> Result<serde_json::Value, String> {
    let tpl = cc::template::CcTemplate::parse(template_json)?;
    Ok(cc::replay_summary(body, &tpl))
}
pub use datefmt::format_rfc3339_z;

const DARIO_ACCOUNT_SCHEMA: &[FieldSpec] = &[
    FieldSpec::new("account_id", "账号 ID", FieldType::String, true),
    FieldSpec::new("access_token", "Access Token", FieldType::Password, false)
        .with_help("OAuth access token;导入 .credentials.json 自动填充"),
    FieldSpec::new("refresh_token", "Refresh Token", FieldType::Password, true)
        .with_help("OAuth refresh token;首次使用时交接给该号的 dario 进程,之后由 dario 刷新,caio 侧清空"),
    FieldSpec::new("expires_at", "过期时间(RFC3339 Z)", FieldType::String, false),
    FieldSpec::new("device_id", "Device ID", FieldType::String, false)
        .with_help("缺失时导入生成稳定 UUID(保 five_hour 计费分类)"),
    FieldSpec::new("account_uuid", "Account UUID", FieldType::String, false),
    FieldSpec::new("proxy", "出口代理", FieldType::String, false),
];

/// 校验并**规范化** dario per-account 出口代理 URL。chat 与 refresh 共用此函数,
/// 保证两条路径对同一字符串得到**字节一致**的判定与缓存键(消除"chat 放行/refresh
/// 回退"的不对称——审查 Skeptic#4/Architect#2)。仅 http(s):dario sidecar 不支持
/// socks。⚠️ 该代理必须是**固定单出口 IP**(非 rotating/backconnect)——refresh(reqwest)
/// 与 chat(dario/Bun)是各自独立连接,只有静态出口才能保证刷新 IP==发包 IP(Skeptic#2)。
pub(crate) fn normalize_dario_proxy(raw: &str) -> Result<String, String> {
    let url = reqwest::Url::parse(raw.trim()).map_err(|e| format!("invalid proxy URL: {e}"))?;
    match url.scheme() {
        "http" | "https" => {}
        s => return Err(format!("dario proxy must be http(s); got {s} (socks unsupported by sidecar)")),
    }
    if url.host_str().unwrap_or("").is_empty() {
        return Err("proxy URL missing host".to_string());
    }
    Ok(url.as_str().to_string())
}

/// dario-supervisor 默认地址(配置键沿用 `dario.sidecar_url`)。
pub const DEFAULT_SUPERVISOR_URL: &str = "http://127.0.0.1:8788";

#[derive(Debug, Clone, Default)]
pub struct DarioConfig {
    /// dario-supervisor 地址(历史键名;以前指单个注入式 sidecar)。
    pub sidecar_url: String,
    /// 子机 hub 的本地口(子机号经它访问子机上的管理器)。来自 system.yaml 顶层
    /// `node_hub_url`,不在 `dario` 段里(该段带 deny_unknown_fields,见 gw-core config)。
    pub hub_url: String,
    /// 管理器鉴权与各 dario 进程的 DARIO_API_KEY 共用。
    pub api_key: String,
    /// dario 的 CC 模板数据文件(翻译成 Claude Code 报文用,见 [`cc`])。空 = 不翻译。
    pub cc_template_path: String,
}

impl DarioConfig {
    fn from_cfg(cfg: &serde_json::Value) -> Self {
        let d = cfg.get("dario");
        DarioConfig {
            sidecar_url: d.and_then(|v| v.get("sidecar_url")).and_then(|v| v.as_str())
                .filter(|s| !s.is_empty()).unwrap_or(DEFAULT_SUPERVISOR_URL).to_string(),
            api_key: d.and_then(|v| v.get("api_key")).and_then(|v| v.as_str()).unwrap_or_default().to_string(),
            hub_url: cfg.get("node_hub_url").and_then(|v| v.as_str()).map(str::trim)
                .filter(|s| !s.is_empty()).unwrap_or(gw_core::node::DEFAULT_HUB_URL).to_string(),
            // 顶层键(见 gw-core `SystemConfig::dario_cc_template_path`:dario 段带 deny_unknown_fields)。
            cc_template_path: cfg.get("dario_cc_template_path").and_then(|v| v.as_str())
                .unwrap_or_default().trim().to_string(),
        }
    }
}

pub struct DarioProvider {
    cfg: DarioConfig,
    /// 直连 loopback(**无代理 + connect 超时**):caio→dario 本机回环,出口代理由 dario 负责。
    sidecar_client: reqwest::Client,
    /// 注入的本组 egress client(worker 级默认出口):账号无 extra.proxy 时 OAuth 换码用它。
    egress_client: reqwest::Client,
    /// 按账号 extra.proxy → OAuth 换码 client 缓存。换码出口必须与该号 dario 进程的出口
    /// (`--upstream-proxy`,同一 proxy 串)一致:铸 token IP == 刷新 IP == 发包 IP。
    /// key = 规范化 proxy URL;reqwest::Client 内部 Arc,clone 廉价。
    proxy_clients: Mutex<HashMap<String, reqwest::Client>>,
    /// dario-supervisor 客户端:交接、出口同步、按号拿端口。
    sup: supervisor::Supervisor,
    /// 子机上的号(`extra.dario_node`):经 hub 路由到子机上的管理器,并维护子机在线快照。
    nodes: nodes::NodeRouter,
    /// 每账号 5h/7d 利用率快照:chat 从 sidecar 透传的 Anthropic 限额头捕获写入,
    /// `account_quota` 与 supervisor 的 OAuth 用量缓存合并。
    ratelimit: chat::RateLimitStore,
}

impl DarioProvider {
    /// 按开关准备发给 dario 的报文;不支持的客户端转成本地 400(`BadRequest`:不换号、不扣号)。
    fn prepare_cc(&self, body: &serde_json::Value) -> Result<cc::Prepared, UpstreamError> {
        // 开关关着就连模板文件都不碰(每个请求一次 stat + 全局锁,关着时没必要)。
        if cc::mode() == gw_core::config::dario_cc::DarioCcMode::Off {
            return Ok(cc::Prepared::legacy());
        }
        let tpl = cc::template::load(&self.cfg.cc_template_path);
        // 文案由我方完全掌控(不含上游原文与账号信息),走「对客户端可见」的入口,
        // 否则客户端只会看到通用的「请求无效,请检查请求体后重试」而反复重试。
        cc::prepare(body, tpl.as_deref()).map_err(|r| {
            UpstreamError::bad_request_visible(format!(
                "This route does not support this client yet ({}): {}",
                r.client.as_str(),
                r.reason
            ))
        })
    }

    /// `body` 已按本号标准化。先写成字节并释放 body,再交接 / ensure / 发送:等待这些往返时
    /// 不再持有请求树。
    async fn send(
        &self,
        body: std::borrow::Cow<'_, serde_json::Value>,
        anthropic_beta: Option<&str>,
        ctx: &CallCtx,
    ) -> Result<ChatStream, UpstreamError> {
        // 翻译成 Claude Code 报文(开关 off 时原样)。不支持的客户端在这里就本地拒绝,不交接、不发上游。
        let cc::Prepared { bytes, reverse, client, native_passthrough } = self.prepare_cc(&body)?;
        let outbound = chat::Outbound {
            body: bytes.unwrap_or_else(|| chat::forwarded_body_bytes(&body)),
            reverse,
            client,
            anthropic_beta: anthropic_beta.filter(|_| native_passthrough),
        };
        drop(body);
        if let Some(node) = gw_core::node::account_node(&ctx.account) {
            // 子机号:交接走子机上的管理器;对话由子机在本机 ensure 后转给 dario(省一个往返)。
            let sup = self.nodes.supervisor(node)?;
            sup.provision(&ctx.account).await?;
            let url = sup.node_chat_url(&ctx.account.account_id, "/v1/messages");
            let res = chat::chat_via_sidecar(&self.cfg, &self.sidecar_client, self.ratelimit.clone(), outbound, ctx, &url).await;
            if let Err(e) = &res {
                // 没发出去的失败(子机离线、管理器里没这个号……):下次重新核对交接状态。
                if !e.delivery.may_have_executed() {
                    sup.forget(&ctx.account.account_id);
                }
            }
            return res;
        }
        self.sup.provision(&ctx.account).await?;
        let port = self.sup.ensure(&ctx.account.account_id).await?;
        let url = self.sup.process_url(port, "/v1/messages");
        chat::chat_via_sidecar(&self.cfg, &self.sidecar_client, self.ratelimit.clone(), outbound, ctx, &url).await
    }

    pub fn new(cfg: DarioConfig) -> Self {
        Self::with_clients(cfg, reqwest::Client::new(), reqwest::Client::new())
    }
    pub fn with_clients(cfg: DarioConfig, sidecar_client: reqwest::Client, egress_client: reqwest::Client) -> Self {
        let url = if cfg.sidecar_url.trim().is_empty() { DEFAULT_SUPERVISOR_URL } else { cfg.sidecar_url.as_str() };
        let sup = supervisor::Supervisor::new(url, &cfg.api_key, sidecar_client.clone()).unwrap_or_else(|e| {
            tracing::error!(error = %e, "dario.sidecar_url 非法,回退默认 {DEFAULT_SUPERVISOR_URL}");
            supervisor::Supervisor::new(DEFAULT_SUPERVISOR_URL, &cfg.api_key, sidecar_client.clone())
                .expect("默认管理器地址合法")
        });
        let hub_url = if cfg.hub_url.trim().is_empty() { gw_core::node::DEFAULT_HUB_URL } else { cfg.hub_url.as_str() };
        let nodes = nodes::NodeRouter::new(hub_url, &cfg.api_key, sidecar_client.clone());
        // 在 worker 的运行时里构造时就开始拉子机状态,第一个请求到来时快照已就绪。
        nodes.ensure_poller();
        Self {
            cfg,
            sidecar_client,
            egress_client,
            proxy_clients: Mutex::new(HashMap::new()),
            sup,
            nodes,
            ratelimit: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    /// refresh_auth 的出口 client。**fail-closed**(审查 Skeptic#1/Architect#1 共识阻断点):
    /// - 账号**未设** proxy → worker 级默认 egress_client(与 chat 默认出口一致);
    /// - 设了**合法 http(s)** proxy → 走该代理(与 chat 的 x-dario-upstream-proxy **同一**
    ///   规范化 URL → 同出口);
    /// - 设了但**非法/socks/构造失败** → **返回 Err 拒绝刷新**,绝不静默回退默认 IP
    ///   (回退 = 刷新 IP≠发包 IP = 正中关联封号)。刷新失败 = 该号暂不可用(token 过期后
    ///   下线),是**安全**的失败,远好于换 IP 刷新。
    /// 锁内同步构造(reqwest builder 无 await),消除并发重复 build;poison 用 into_inner 恢复。
    /// 按 **proxy 字符串**选出口 client(fail-closed)。`egress_client_for(account)`(refresh)与
    /// `oauth_exchange`(铸 token)**共用**此函数,保证「同一 proxy 串 → 同一出口 client」——egress
    /// 选择只依赖 proxy 串这一个输入,消除对 Account 其它字段的隐藏耦合(审查 Architect#4)。
    /// - `None`/空 → worker 级默认 egress_client(与 chat 默认出口一致);
    /// - 合法 http(s) → 该代理(与 chat 的 x-dario-upstream-proxy 同一规范化 URL → 同出口);
    /// - 非法/socks/构造失败 → **Err 拒绝**,绝不静默回退默认 IP(回退=换 IP=关联封号)。
    fn client_for_proxy(&self, raw_proxy: Option<&str>) -> Result<reqwest::Client, UpstreamError> {
        let raw = match raw_proxy.map(str::trim).filter(|s| !s.is_empty()) {
            Some(p) => p,
            None => return Ok(self.egress_client.clone()),
        };
        let norm = normalize_dario_proxy(raw).map_err(|e| {
            UpstreamError::new(
                UpstreamErrorKind::BadRequest,
                format!("dario proxy 非法({e}),拒绝以防换 IP(刷新/铸 token 出口必须==发包出口)"),
            )
        })?;
        let mut cache = self.proxy_clients.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(c) = cache.get(&norm) {
            return Ok(c.clone());
        }
        let proxy = reqwest::Proxy::all(&norm).map_err(|e| {
            UpstreamError::new(UpstreamErrorKind::BadRequest, format!("dario proxy 解析失败: {e}"))
        })?;
        let client = reqwest::Client::builder()
            .proxy(proxy)
            .connect_timeout(std::time::Duration::from_secs(10))
            .build()
            .map_err(|e| {
                UpstreamError::new(UpstreamErrorKind::Other, format!("build dario proxy client: {e}"))
            })?;
        cache.insert(norm, client.clone());
        Ok(client)
    }

    /// 该账号的出口 client:仅取 `extra.proxy`,委托 [`Self::client_for_proxy`]。
    #[cfg(test)]
    fn egress_client_for(&self, account: &Account) -> Result<reqwest::Client, UpstreamError> {
        self.client_for_proxy(account.extra_str("proxy"))
    }
    pub fn from_config(cfg: &serde_json::Value, egress_client: reqwest::Client) -> anyhow::Result<Arc<dyn Provider>> {
        let c = DarioConfig::from_cfg(cfg);
        if c.api_key.is_empty() {
            tracing::warn!("dario.api_key 为空:dario-supervisor 要求非空 key,所有请求都会 401");
        }
        // 地址非法直接报错(启动期),不在运行中静默回退。
        supervisor::Supervisor::new(&c.sidecar_url, &c.api_key, reqwest::Client::new())?;
        let sidecar_client = reqwest::Client::builder()
            .no_proxy()
            .connect_timeout(std::time::Duration::from_secs(5))
            // 回环连接不留空闲池:sidecar(bun)对 keep-alive 空闲连接关闭得很凶,
            // 池里复用到已死的连接会让 POST(ensure/对话)0ms 瞬间失败且不留痕迹
            // (2026-10-12 Bean 连续 8 次 Network 502 的根因)。回环建连亚毫秒,不值得池化。
            .pool_max_idle_per_host(0)
            .build()
            .map_err(|e| anyhow::anyhow!("build dario sidecar client: {e}"))?;
        Ok(Arc::new(Self::with_clients(c, sidecar_client, egress_client)))
    }
}

#[async_trait]
impl Provider for DarioProvider {
    fn family(&self) -> &'static str { "claude-dario" }

    async fn redeem_reset_card(&self, account: &Account, request: &gw_core::provider::ResetCardRequest)
        -> Result<gw_core::provider::ResetCardResult, UpstreamError> {
        request.validate().map_err(UpstreamError::bad_request)?;
        let result = match gw_core::node::account_node(account) {
            Some(node) => {
                let sup = self.nodes.supervisor(node)?;
                sup.provision(account).await?;
                sup.redeem_reset_card(&account.account_id, request).await?
            }
            None => {
                self.sup.provision(account).await?;
                self.sup.redeem_reset_card(&account.account_id, request).await?
            }
        };
        if result.result == "reset" || result.result == "already_used" {
            self.ratelimit.lock().unwrap_or_else(|p| p.into_inner()).remove(&account.account_id);
        }
        Ok(result)
    }

    /// 令牌已交接给该号自己的 dario 进程独占刷新(见 `supervisor`)。caio 再刷新同一条
    /// refresh token 会被 Anthropic 判为复用、整族作废。
    fn refresh_exempt(&self, _account: &Account) -> bool {
        true
    }

    /// 挡掉导入时缺凭据(access_token + refresh_token)的号。
    fn validate_on_load(&self) -> bool {
        true
    }

    fn startup_warnings(&self, egress: &str) -> Vec<String> {
        vec![format!(
            "dario 组:本 worker 的 egress({egress})必须与所连 dario sidecar 的出口为同一 IP,且等于该账号登录授权的来源 IP(二者均 direct 或同一代理皆可;不一致=刷新 IP≠发包 IP,关联封号风险)"
        )]
    }
    fn account_schema(&self) -> &'static [FieldSpec] { DARIO_ACCOUNT_SCHEMA }

    fn validate_account(&self, account: &Account) -> Result<(), UpstreamError> {
        // 已交接给 dario 的号 caio 侧不再有 refresh_token,凭 dario_rev 认定有效。
        let present = |k: &str| account.extra_str(k).map(str::trim).is_some_and(|s| !s.is_empty());
        if !(present("refresh_token") || present("access_token") || present(supervisor::HANDOVER_REV_KEY)) {
            return Err(UpstreamError::bad_request("claude-dario account missing access_token & refresh_token"));
        }
        Ok(())
    }

    async fn list_models(&self) -> Result<Vec<ModelInfo>, UpstreamError> {
        let mk = |id: &str, d: &str| {
            let mut m = ModelInfo::new(id);
            m.display_name = Some(d.into()); m.context_length = Some(200_000);
            m.supports_thinking = true; m.supports_tools = true; m.supports_vision = true; m
        };
        let mut fable = mk("claude-fable-5-2", "Claude Fable 5.2 (dario)");
        fable.context_length = Some(1_000_000);
        Ok(vec![
            fable,
            // 订阅直连是 passthrough(上游认什么就能跑什么),清单按当前订阅实际可用维护:
            // 5.5 全系 2026-10-12 实测可用(opus/sonnet/haiku,含 adaptive thinking)。
            mk("claude-opus-5-5", "Claude Opus 5.5 (dario)"),
            mk("claude-sonnet-5-5", "Claude Sonnet 5.5 (dario)"),
            mk("claude-haiku-5-5", "Claude Haiku 5.5 (dario)"),
            mk("claude-opus-4-8", "Claude Opus 4.8 (dario)"),
            mk("claude-sonnet-4-6", "Claude Sonnet 4.6 (dario)"),
            mk("claude-haiku-4-5", "Claude Haiku 4.5 (dario)"),
        ])
    }

    /// 会话亲和键:优先取 `metadata.user_id` 里的 Claude Code 原生 session_id(UUID),
    /// 回退完整首条用户内容哈希。多号下让同一会话钉到组内同账号,最大化 Anthropic
    /// prompt cache 命中(按账号隔离)。详见 [`chat::affinity_key_from_body`]。
    ///
    /// worker 的可信显式会话头优先于此处的 body 派生。
    fn affinity_key(&self, req: &ChatRequest) -> Option<String> {
        chat::affinity_key_from_body(&req.body)
    }

    fn affinity_scoped_by_client(&self) -> bool { true }

    async fn account_issue_events(&self, accounts: &[Arc<Account>]) -> Vec<(String, gw_core::error::AccountIssue, i64)> {
        let mut events = self.sup.account_issue_events().await;
        let nodes: std::collections::HashSet<&str> = accounts.iter().filter_map(|a| gw_core::node::account_node(a)).collect();
        for node in nodes {
            if let Ok(sup) = self.nodes.supervisor(node) {
                events.extend(sup.account_issue_events().await);
            }
        }
        events.retain(|(id, _, _)| accounts.iter().any(|a| !a.disabled && a.account_id == *id));
        events
    }

    async fn chat(&self, mut req: ChatRequest, ctx: &CallCtx) -> Result<ChatStream, UpstreamError> {
        // 协议模式 agy 号发给客户端的 thinking 块带 `agyw1.` 签名包(谷歌签名);同一段对话换到
        // dario 时,直通路径会把它原样发给 Anthropic、触发签名校验失败。先剥掉。
        strip_agy_wire_thinking(&mut req.body);
        // 报文环境标准化(按当次号的人设;dario 不改客户端系统提示词里的环境段,只能在这里做)。
        // 纯改 body、不碰网络,放在最前面:翻译要基于标准化之后的报文。
        gw_core::envnorm::apply_for(self.family(), &mut req.body, &ctx.account);
        let body = std::mem::take(&mut req.body);
        self.send(std::borrow::Cow::Owned(body), req.anthropic_beta(), ctx).await
    }

    /// worker 保留原请求做重试与日志；只有要改正文时才复制。
    async fn chat_ref(&self, req: &ChatRequest, ctx: &CallCtx) -> Result<ChatStream, UpstreamError> {
        let body = if has_agy_wire_thinking(&req.body) {
            let mut body = req.body.clone();
            strip_agy_wire_thinking(&mut body);
            gw_core::envnorm::apply_for(self.family(), &mut body, &ctx.account);
            std::borrow::Cow::Owned(body)
        } else {
            gw_core::envnorm::apply_for_cow(self.family(), &req.body, &ctx.account)
        };
        self.send(body, req.anthropic_beta(), ctx).await
    }

    /// 只读本线路自己的开关 `dario_cc_translate`。缓存计费、图像压缩等 provider 级设置 dario 仍然
    /// 不热应用,所以 [`Provider::hot_settings_supported`] 保持 `false`(那个标志在面板上的含义是
    /// 「缓存计费这半边也热生效」);本开关的实际取值经 [`Self::settings_fingerprints`] 回显。
    fn apply_hot_settings(&self, settings: &serde_json::Value) -> Result<(), String> {
        let key = gw_core::config::dario_cc::SETTING_KEY;
        let raw = settings.get(key).and_then(|v| v.as_str()).unwrap_or("");
        match gw_core::config::dario_cc::DarioCcMode::parse(raw) {
            Ok(m) => {
                if m != cc::mode() {
                    tracing::info!(from = cc::mode().as_str(), to = m.as_str(), "dario 翻译成 CC 报文的开关已切换");
                }
                cc::set_mode(m);
                Ok(())
            }
            Err(e) => {
                tracing::error!("{key} 未应用(沿用上一份有效值): {e}");
                Err(format!("{key} 未应用: {e}"))
            }
        }
    }

    /// 回显本线路翻译开关与模板版本:回答「线上实际在按哪个模式、哪版 CC 模板翻译」。
    fn settings_fingerprints(&self) -> serde_json::Map<String, serde_json::Value> {
        let mut m = serde_json::Map::new();
        m.insert("dario_cc_translate".into(), serde_json::json!(cc::mode().as_str()));
        let version = cc::template::load(&self.cfg.cc_template_path).map(|t| t.version.clone());
        m.insert("dario_cc_template".into(), serde_json::json!(version));
        m
    }

    /// 子机号:所在子机在线且没被排空才参与选号(快照每 2 秒从 hub 拉一次)。本机号恒可用。
    fn account_routable(&self, account: &Account) -> bool {
        match gw_core::node::account_node(account) {
            Some(node) => self.nodes.routable(node),
            None => true,
        }
    }

    /// 上游读取由 supervisor 按小时节流；worker 可随时合并本地聊天快照。
    fn quota_is_local(&self) -> bool {
        true
    }

    fn cached_account_quota(&self, account_id: &str) -> Option<gw_core::provider::AccountQuota> {
        self.ratelimit.lock().unwrap_or_else(|p| p.into_inner())
            .get(account_id).and_then(|s| s.to_quota())
    }

    /// 经托管凭据的 supervisor 读取用量、各窗口重置时间与重置卡，再合并更新的聊天利用率。
    /// 查询失败不进入账号健康/刷新体系；仍可显示已捕获的聊天快照。
    async fn account_quota(&self, account: &Account) -> Result<Option<gw_core::provider::AccountQuota>, UpstreamError> {
        if !account.disabled {
            let read = async |sup: &supervisor::Supervisor| {
                sup.provision(account).await?;
                sup.usage(&account.account_id).await
            };
            let res = match gw_core::node::account_node(account) {
                Some(node) if !self.nodes.routable(node) => Ok(None),
                Some(node) => match self.nodes.supervisor(node) {
                    Ok(sup) => read(&sup).await,
                    Err(e) => Err(e),
                },
                None => read(&self.sup).await,
            };
            match res {
                Ok(Some(snapshot)) => {
                    let m = self.ratelimit.lock().unwrap_or_else(|p| p.into_inner());
                    return Ok(Some(snapshot.into_quota(m.get(&account.account_id))));
                }
                Err(e) if e.account_issue.is_some() => return Err(e),
                Err(e) => tracing::debug!(account = %account.account_id, error = %e, "dario 用量查询失败，沿用聊天快照"),
                Ok(None) => {}
            }
        }
        let m = self.ratelimit.lock().unwrap_or_else(|p| p.into_inner());
        Ok(m.get(&account.account_id).and_then(|s| s.to_quota()))
    }

    /// 令牌由该号的 dario 进程独占刷新,caio 绝不刷新(两方刷新同一条 refresh token 会被
    /// Anthropic 判为复用、整族作废)。worker 已对 claude-dario 豁免刷新,这里再兜底成空操作。
    async fn refresh_auth(&self, account: &Account) -> Result<Account, UpstreamError> {
        Ok(account.clone())
    }

    /// 交接成功后待落库的 extra 增量:清空 refresh_token、记 dario_rev / 交接时间。
    fn poll_token_updates(&self) -> Vec<(String, std::collections::BTreeMap<String, serde_json::Value>)> {
        let mut all = self.sup.drain_updates();
        all.extend(self.nodes.drain_updates());
        all
    }

    /// OAuth 上号:`authorization_code` → token set。
    /// **复用 `egress_client_for`**(同 fail-closed + 同缓存):换码出口由该号 `proxy` 决定,
    /// 与它将来 refresh/chat 字节一致的同一 egress → 铸 token IP == 刷新 IP == 发包 IP。
    /// proxy 非法(socks/缺 host)直接 Err,绝不静默走默认 IP 换码。
    async fn oauth_exchange(
        &self,
        proxy: Option<&str>,
        code: &str,
        verifier: &str,
        state: &str,
    ) -> Result<serde_json::Value, UpstreamError> {
        // 换码出口 = 该号 proxy 选出的 client = 它将来 refresh/chat 的同一出口(同一 proxy 串)。
        let client = self.client_for_proxy(proxy)?;
        let fields = oauth::exchange(&client, code, verifier, state).await?;
        Ok(serde_json::Value::Object(fields))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gw_core::provider::Provider;
    #[test] fn family_is_claude_dario() {
        assert_eq!(DarioProvider::new(DarioConfig::default()).family(), "claude-dario");
    }
    #[tokio::test]
    async fn catalog_advertises_fable_52_with_native_context_and_tools() {
        let models = DarioProvider::new(DarioConfig::default()).list_models().await.unwrap();
        let model = models.iter().find(|m| m.id == "claude-fable-5-2").unwrap();
        assert_eq!(model.context_length, Some(1_000_000));
        assert!(model.supports_thinking && model.supports_tools && model.supports_vision);
    }
    #[test] fn schema_has_required_refresh_token() {
        let p = DarioProvider::new(DarioConfig::default());
        let s = p.account_schema();
        assert!(s.iter().any(|f| f.name == "refresh_token" && f.required));
        assert!(s.iter().any(|f| f.name == "device_id"));
    }
    #[test] fn from_config_reads_sidecar() {
        let cfg = serde_json::json!({"dario":{"sidecar_url":"http://127.0.0.1:39100","api_key":"k"}});
        assert_eq!(DarioProvider::from_config(&cfg, reqwest::Client::new()).unwrap().family(), "claude-dario");
    }
    #[test] fn from_config_warns_empty_api_key_but_builds() {
        // 空 api_key 不阻断构造(loopback dario 可不设 DARIO_API_KEY),仅记 warn。
        assert!(DarioProvider::from_config(&serde_json::Value::Null, reqwest::Client::new()).is_ok());
    }

    #[test]
    fn egress_client_for_failclosed_and_caches() {
        use std::collections::BTreeMap;
        fn acct(proxy: Option<&str>) -> Account {
            let mut e = BTreeMap::new();
            if let Some(p) = proxy { e.insert("proxy".into(), serde_json::json!(p)); }
            Account { account_id: "d1".into(), provider: "claude-dario".into(), max_concurrency: 2, disabled: false, created_at: 0, extra: e }
        }
        let p = DarioProvider::new(DarioConfig::default());
        // 无 proxy → Ok(worker 默认出口),缓存不增长。
        assert!(p.egress_client_for(&acct(None)).is_ok());
        assert_eq!(p.proxy_clients.lock().unwrap().len(), 0);
        // socks → 不支持 → Err(fail-closed:不回退默认 IP,不缓存)。
        assert!(p.egress_client_for(&acct(Some("socks5://1.2.3.4:1080"))).is_err());
        // 非法(缺 host)→ Err。
        assert!(p.egress_client_for(&acct(Some("http://"))).is_err());
        assert_eq!(p.proxy_clients.lock().unwrap().len(), 0);
        // http(含内嵌 basic auth)→ Ok,缓存一份;同 URL 二次复用不新增。
        assert!(p.egress_client_for(&acct(Some("http://caio:pw@45.77.219.188:13128"))).is_ok());
        assert!(p.egress_client_for(&acct(Some("http://caio:pw@45.77.219.188:13128"))).is_ok());
        assert_eq!(p.proxy_clients.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn oauth_exchange_failclosed_on_socks_proxy() {
        // socks proxy 非法 → egress_client_for 直接 Err(在任何换码网络请求之前),
        // 绝不静默走默认 IP 换码(铸 token IP≠发包 IP = 关联封号)。
        let p = DarioProvider::new(DarioConfig::default());
        let r = p
            .oauth_exchange(Some("socks5://1.2.3.4:1080"), "code", "verifier", "state")
            .await;
        assert!(r.is_err(), "socks proxy 必须 fail-closed");
    }

    /// 端到端:chat → 管理器(交接已完成的号)→ ensure 拿端口 → 发给该号的 dario 进程。
    /// 断言发出去的只有入站 key 与会话键,令牌 / 身份 / 代理头全都不再出现;refresh_auth 是空操作。
    #[tokio::test]
    async fn chat_routes_to_the_account_process_without_credential_headers() {
        use axum::routing::{get, post};
        use futures::StreamExt;
        use std::collections::BTreeMap;
        let seen: Arc<Mutex<Vec<(String, String)>>> = Arc::new(Mutex::new(Vec::new()));
        let body_seen: Arc<Mutex<serde_json::Value>> = Arc::new(Mutex::new(serde_json::Value::Null));
        // 模拟该号的 dario 进程。
        let (seen2, body2) = (seen.clone(), body_seen.clone());
        let dario = axum::Router::new().route("/v1/messages", post(move |h: axum::http::HeaderMap, b: axum::Json<serde_json::Value>| {
            let (seen, body) = (seen2.clone(), body2.clone());
            async move {
                *seen.lock().unwrap() = h.iter().map(|(k, v)| (k.to_string(), v.to_str().unwrap_or("").to_string())).collect();
                *body.lock().unwrap() = b.0;
                let sse = concat!(
                    "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"usage\":{\"input_tokens\":3,\"output_tokens\":0}}}\n\n",
                    "event: message_delta\ndata: {\"type\":\"message_delta\",\"usage\":{\"output_tokens\":2}}\n\n",
                    "event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n",
                );
                ([("content-type", "text/event-stream"), ("anthropic-ratelimit-unified-5h-utilization", "0.25")], sse)
            }
        }));
        let dl = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let dport = dl.local_addr().unwrap().port();
        tokio::spawn(async move { axum::serve(dl, dario).await.unwrap() });
        // 模拟管理器:号已交接(rev 与 caio 侧 dario_rev 一致),ensure 返回上面进程的端口。
        let sup = axum::Router::new()
            .route("/accounts/{id}", get(|| async { axum::Json(serde_json::json!({"rev": "rt-x", "port": 1, "proxy": null, "needsRelogin": false})) }))
            .route("/accounts/{id}/ensure", post(move || async move { axum::Json(serde_json::json!({"port": dport})) }));
        let sl = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let saddr = sl.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(sl, sup).await.unwrap() });

        let p = DarioProvider::new(DarioConfig { sidecar_url: format!("http://{saddr}"), api_key: "k-in".into(), ..Default::default() });
        let mut e = BTreeMap::new();
        e.insert("dario_rev".into(), serde_json::json!("rt-x"));
        e.insert("access_token".into(), serde_json::json!("stale-at"));
        let account = Arc::new(Account { account_id: "a@b.com".into(), provider: "claude-dario".into(), max_concurrency: 2, disabled: false, created_at: 0, extra: e });
        let ctx = CallCtx { account: account.clone(), session_id: "sess-1".into(), cache_key: String::new() };
        let req = ChatRequest::from_anthropic_body(serde_json::json!({"model": "claude-opus-4-8", "max_tokens": 8, "stream": false, "messages": [{"role": "user", "content": "hi"}]}));
        let items: Vec<_> = p.chat(req, &ctx).await.unwrap().collect().await;
        assert!(items.iter().all(|i| i.is_ok()), "{items:?}");

        let headers = seen.lock().unwrap().clone();
        let h = |k: &str| headers.iter().find(|(n, _)| n == k).map(|(_, v)| v.clone());
        assert_eq!(h("x-api-key").as_deref(), Some("k-in"));
        let expected = format!("caio-session-v1-{}", gw_core::routing::short_hash(&["dario-sidecar-v1", "sess-1"]));
        assert_eq!(h("x-session-id").as_deref(), Some(expected.as_str()));
        for gone in ["x-dario-upstream-token", "x-dario-device-id", "x-dario-account-uuid", "x-dario-upstream-proxy", "authorization"] {
            assert!(h(gone).is_none(), "{gone} 不应再发给 dario");
        }
        assert_eq!(body_seen.lock().unwrap()["stream"], true, "仍强制流式");
        // 额度快照仍从响应头捕获。
        let q = p.account_quota(&account).await.unwrap();
        assert!(q.is_some());
        let cached = p.cached_account_quota(&account.account_id).unwrap();
        assert_eq!(cached.windows, q.unwrap().windows);
        assert!(cached.windows.iter().all(|w| w.observed_at.is_some_and(|at| at > 0)));
        assert!(p.cached_account_quota("unknown-account").is_none());
        // 令牌归 dario:refresh_auth 原样返回,不发任何请求。
        let same = p.refresh_auth(&account).await.unwrap();
        assert_eq!(same.extra, account.extra);

        // 含 NUL 的会话键仍能发到 sidecar，摘要不丢命名空间区别。
        let ctx2 = CallCtx { account, session_id: "DGRP\0sess-2".into(), cache_key: String::new() };
        let req2 = ChatRequest::from_anthropic_body(serde_json::json!({"model": "claude-opus-4-8", "max_tokens": 8, "stream": false, "messages": [{"role": "user", "content": "hi"}]}));
        let items2: Vec<_> = p.chat(req2, &ctx2).await.unwrap().collect().await;
        assert!(items2.iter().all(|i| i.is_ok()), "带 NUL 的会话键必须能发出去: {items2:?}");
        let headers2 = seen.lock().unwrap().clone();
        let sent = headers2.iter().find(|(n, _)| n == "x-session-id").map(|(_, v)| v.clone());
        let expected = format!("caio-session-v1-{}", gw_core::routing::short_hash(&["dario-sidecar-v1", &ctx2.session_id]));
        assert_eq!(sent.as_deref(), Some(expected.as_str()));
        assert!(!sent.as_deref().unwrap_or_default().contains('\0'));
    }

    #[test]
    fn validate_accepts_handed_over_account_without_tokens() {
        use std::collections::BTreeMap;
        let p = DarioProvider::new(DarioConfig::default());
        let mut e = BTreeMap::new();
        e.insert("refresh_token".into(), serde_json::json!(""));
        e.insert("dario_rev".into(), serde_json::json!("rt-x"));
        let a = Account { account_id: "a".into(), provider: "claude-dario".into(), max_concurrency: 1, disabled: false, created_at: 0, extra: e };
        assert!(p.validate_account(&a).is_ok());
        let empty = Account { extra: BTreeMap::new(), ..a };
        assert!(p.validate_account(&empty).is_err());
    }

    #[test]
    fn normalize_dario_proxy_rules() {
        assert!(normalize_dario_proxy("http://h:8080").is_ok());
        assert!(normalize_dario_proxy("https://user:pw@h:8443").is_ok());
        assert!(normalize_dario_proxy("socks5://h:1080").is_err());
        assert!(normalize_dario_proxy("http://").is_err());
        assert!(normalize_dario_proxy("not a url").is_err());
    }
}


static STRIP_THINKING_DOWNGRADE_COUNT: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(0);

/// 累计因剥离跨通道思考块而自动关闭 `thinking` / 降档 `output_config.effort` 的次数（可观测性计数）。
pub fn thinking_downgrade_count() -> u64 {
    STRIP_THINKING_DOWNGRADE_COUNT.load(std::sync::atomic::Ordering::Relaxed)
}

fn is_agy_wire_thinking(block: &serde_json::Value) -> bool {
    if block.get("type").and_then(serde_json::Value::as_str) != Some("thinking") {
        return false;
    }
    match block
        .get("signature")
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
    {
        None | Some("") => true,
        Some(s) => s.starts_with("agyw1.") || s.starts_with("gplan1.") || s.starts_with("Eg_1"),
    }
}

fn is_valid_thinking_block(block: &serde_json::Value) -> bool {
    matches!(
        block.get("type").and_then(serde_json::Value::as_str),
        Some("thinking" | "redacted_thinking")
    )
}

fn is_tool_result_only_user(msg: &serde_json::Value) -> bool {
    if msg.get("role").and_then(serde_json::Value::as_str) != Some("user") {
        return false;
    }
    msg.get("content")
        .and_then(serde_json::Value::as_array)
        .is_some_and(|blocks| {
            !blocks.is_empty()
                && blocks
                    .iter()
                    .all(|b| b.get("type").and_then(serde_json::Value::as_str) == Some("tool_result"))
        })
}

fn content_into_blocks(content: serde_json::Value) -> Vec<serde_json::Value> {
    match content {
        serde_json::Value::String(s) if !s.is_empty() => {
            vec![serde_json::json!({"type": "text", "text": s})]
        }
        serde_json::Value::Array(blocks) => blocks,
        _ => Vec::new(),
    }
}

fn take_content_blocks(msg: &mut serde_json::Value) -> Vec<serde_json::Value> {
    let content = msg
        .as_object_mut()
        .and_then(|o| o.get_mut("content"))
        .map(std::mem::take)
        .unwrap_or(serde_json::Value::Null);
    content_into_blocks(content)
}

fn merge_adjacent_same_role(msgs: Vec<serde_json::Value>) -> Vec<serde_json::Value> {
    let mut out: Vec<serde_json::Value> = Vec::with_capacity(msgs.len());
    let mut iter = msgs.into_iter().peekable();
    while let Some(mut first) = iter.next() {
        let role = first
            .get("role")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("")
            .to_string();
        if role.is_empty()
            || iter
                .peek()
                .and_then(|next| next.get("role").and_then(serde_json::Value::as_str))
                != Some(role.as_str())
        {
            out.push(first);
            continue;
        }
        let mut blocks = take_content_blocks(&mut first);
        while iter
            .peek()
            .and_then(|next| next.get("role").and_then(serde_json::Value::as_str))
            == Some(role.as_str())
        {
            let mut next = iter.next().expect("peeked Some");
            blocks.extend(take_content_blocks(&mut next));
        }
        if role == "user" {
            // Anthropic 1P 要求 user 消息里的 tool_result 必须位于普通内容块之前（每段仅分区一次，O(N)）
            let (mut results, rest): (Vec<_>, Vec<_>) = blocks.into_iter().partition(|b| {
                b.get("type").and_then(serde_json::Value::as_str) == Some("tool_result")
            });
            results.extend(rest);
            first["content"] = serde_json::Value::Array(results);
        } else {
            first["content"] = serde_json::Value::Array(blocks);
        }
        out.push(first);
    }
    out
}

fn has_agy_wire_thinking(body: &serde_json::Value) -> bool {
    body.get("messages").and_then(serde_json::Value::as_array).is_some_and(|messages| {
        messages.iter().any(|m| {
            m.get("role").and_then(serde_json::Value::as_str) == Some("assistant")
                && m.get("content").and_then(serde_json::Value::as_array)
                    .is_some_and(|blocks| blocks.iter().any(is_agy_wire_thinking))
        })
    })
}

/// 剥掉历史里带 `agyw1.` / `gplan1.` / `Eg_1` 签名包（谷歌/3P 通道签名）或无签名的 thinking 块（M6.3）：
/// - assistant 回合被剥空时直接移除该空回合，并合并因此相邻的同角色消息
///   （既不向 Anthropic 1P 注入非法空 `text: ""`，也不注入人工占位痕迹 `"(thinking omitted)"`）；
/// - 若请求开启了 thinking（`enabled` / `adaptive`），且当前在途尾段（最近一条非纯 `tool_result` 的
///   user 消息之后）的 assistant 回合（如 `[thinking(gplan1.), tool_use]`）因剥离而不再以合法
///   `thinking` / `redacted_thinking` 开头，则自动把本次请求的 `thinking` 收敛为 `{"type": "disabled"}`
///   （若 `output_config.effort` 为 `xhigh`/`max` 则同步降到 `high`），避免 Anthropic 1P 返回 400。
pub fn strip_agy_wire_thinking(body: &mut serde_json::Value) {
    let active_turn_lost_thinking = {
        let Some(msgs) = body.get_mut("messages").and_then(serde_json::Value::as_array_mut) else {
            return;
        };
        let mut any_stripped = false;
        let mut any_dropped = false;
        let mut keep: Vec<serde_json::Value> = Vec::with_capacity(msgs.len());
        for m in std::mem::take(msgs) {
            if m.get("role").and_then(serde_json::Value::as_str) != Some("assistant") {
                keep.push(m);
                continue;
            }
            let mut m = m;
            let mut emptied = false;
            if let Some(blocks) = m.get_mut("content").and_then(serde_json::Value::as_array_mut) {
                let before = blocks.len();
                blocks.retain(|b| !is_agy_wire_thinking(b));
                if blocks.len() < before {
                    any_stripped = true;
                }
                emptied = before > 0 && blocks.is_empty();
            }
            if emptied {
                any_dropped = true;
                continue;
            }
            keep.push(m);
        }
        if any_dropped {
            *msgs = merge_adjacent_same_role(keep);
        } else {
            *msgs = keep;
        }

        if !any_stripped {
            false
        } else {
            // 定位最近一条「非纯 tool_result」的 user 消息，其后全部属于当前在途 assistant/tool 回合。
            let active_start = msgs
                .iter()
                .rposition(|m| {
                    m.get("role").and_then(serde_json::Value::as_str) == Some("user")
                        && !is_tool_result_only_user(m)
                })
                .map(|i| i + 1)
                .unwrap_or(0);
            msgs[active_start..].iter().enumerate().any(|(rel, m)| {
                if m.get("role").and_then(serde_json::Value::as_str) != Some("assistant") {
                    return false;
                }
                let abs = active_start + rel;
                let is_last = abs + 1 == msgs.len();
                let blocks = m.get("content").and_then(serde_json::Value::as_array);
                let starts_with_thinking = blocks
                    .and_then(|b| b.first())
                    .is_some_and(is_valid_thinking_block);
                let has_tool_use = blocks.is_some_and(|b| {
                    b.iter().any(|blk| {
                        blk.get("type").and_then(serde_json::Value::as_str) == Some("tool_use")
                    })
                });
                !starts_with_thinking && (has_tool_use || is_last)
            })
        }
    };

    if active_turn_lost_thinking {
        let thinking_active = matches!(
            body.pointer("/thinking/type").and_then(serde_json::Value::as_str),
            Some("enabled" | "adaptive")
        );
        if thinking_active {
            if let Some(obj) = body.as_object_mut() {
                let prev_thinking_type = obj
                    .get("thinking")
                    .and_then(|v| v.get("type"))
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or("unknown")
                    .to_string();
                obj.insert(
                    "thinking".to_string(),
                    serde_json::json!({"type": "disabled"}),
                );
                let mut effort_downgraded_from: Option<String> = None;
                if let Some(effort) = obj
                    .get_mut("output_config")
                    .and_then(serde_json::Value::as_object_mut)
                    .and_then(|oc| oc.get_mut("effort"))
                {
                    if let Some(prev) = effort.as_str() {
                        if matches!(prev, "xhigh" | "max") {
                            effort_downgraded_from = Some(prev.to_string());
                            *effort = serde_json::json!("high");
                        }
                    }
                }
                let total = STRIP_THINKING_DOWNGRADE_COUNT
                    .fetch_add(1, std::sync::atomic::Ordering::Relaxed)
                    + 1;
                tracing::warn!(
                    prev_thinking_type = %prev_thinking_type,
                    effort_downgraded_from = ?effort_downgraded_from,
                    downgrade_count = total,
                    "dario 剥离跨通道非法思考签名后，在途尾段失去合法 thinking 开头，自动关闭本次请求 thinking 并收敛高档 effort 避免上游 400"
                );
            }
        }
    }
}

#[cfg(test)]
mod agy_wire_strip_tests {
    #[test]
    fn 剥掉_agy_协议模式签名的思考块_空尾回合直接移除不补空文本() {
        let mut body = serde_json::json!({"messages": [
            {"role": "user", "content": "q"},
            {"role": "assistant", "content": [
                {"type": "thinking", "thinking": "t", "signature": "agyw1.abc.def"},
                {"type": "thinking", "thinking": "c", "signature": "ErUBCkYICBgC"},
                {"type": "text", "text": "a"}
            ]},
            {"role": "assistant", "content": [{"type": "thinking", "thinking": "", "signature": "agyw1.x.y"}]}
        ]});
        assert!(super::has_agy_wire_thinking(&body));
        super::strip_agy_wire_thinking(&mut body);
        assert!(!super::has_agy_wire_thinking(&body));
        let msgs = body["messages"].as_array().unwrap();
        assert_eq!(msgs.len(), 2, "剥空的尾 assistant 回合直接移除，不得留空 text");
        let a = &msgs[1]["content"];
        assert_eq!(a.as_array().unwrap().len(), 2);
        assert_eq!(a[0]["signature"], "ErUBCkYICBgC", "Anthropic 自家签名保留");
        assert_eq!(a[1]["text"], "a");
    }

    #[test]
    fn 剥掉_gplan1_与_eg1_不透明签名思考块_保留_anthropic_签名() {
        let mut body = serde_json::json!({"messages": [
            {"role": "user", "content": "q"},
            {"role": "assistant", "content": [
                {"type": "thinking", "thinking": "gp", "signature": "gplan1.abc.def"},
                {"type": "thinking", "thinking": "aead", "signature": "Eg_1aBcDeFgHiJk"},
                {"type": "thinking", "thinking": "c", "signature": "ErUBCkYICBgC"},
                {"type": "text", "text": "a"}
            ]},
            {"role": "assistant", "content": [
                {"type": "thinking", "thinking": "", "signature": "Eg_1onlyopaque"}
            ]}
        ]});
        assert!(super::has_agy_wire_thinking(&body));
        super::strip_agy_wire_thinking(&mut body);
        assert!(!super::has_agy_wire_thinking(&body));
        let msgs = body["messages"].as_array().unwrap();
        assert_eq!(msgs.len(), 2, "仅剩被剥块的尾回合直接移除，不产生 text:\"\"");
        let a = &msgs[1]["content"];
        assert_eq!(a.as_array().unwrap().len(), 2);
        assert_eq!(a[0]["type"], "thinking");
        assert_eq!(a[0]["signature"], "ErUBCkYICBgC", "Anthropic 自家签名保留");
        assert_eq!(a[1]["type"], "text");
        assert_eq!(a[1]["text"], "a");
    }

    #[test]
    fn 剥掉无签名思考块_非末尾空回合移除并合并相邻用户消息无人工痕迹() {
        let mut body = serde_json::json!({"messages": [
            {"role": "user", "content": "q1"},
            {"role": "assistant", "content": [
                {"type": "thinking", "thinking": "unsigned 1"},
                {"type": "thinking", "thinking": "unsigned 2", "signature": "   "},
                {"type": "thinking", "thinking": "gplan only", "signature": "gplan1.x.y"}
            ]},
            {"role": "user", "content": "q2"},
            {"role": "assistant", "content": [
                {"type": "thinking", "thinking": "unsigned 3", "signature": null},
                {"type": "thinking", "thinking": "claude ok", "signature": "ErUBCkYICBgC"},
                {"type": "text", "text": "ans"}
            ]}
        ]});
        assert!(super::has_agy_wire_thinking(&body));
        super::strip_agy_wire_thinking(&mut body);
        assert!(!super::has_agy_wire_thinking(&body));

        let serialized = body.to_string();
        assert!(!serialized.contains("(thinking omitted)"), "不得注入人工占位痕迹");
        assert!(!serialized.contains("\"text\":\"\""), "不得生成空文本块");

        let msgs = body["messages"].as_array().unwrap();
        assert_eq!(msgs.len(), 2, "移除空中间 assistant 后相邻 user 合并保持交替");
        assert_eq!(msgs[0]["role"], "user");
        assert_eq!(msgs[0]["content"][0]["text"], "q1");
        assert_eq!(msgs[0]["content"][1]["text"], "q2");

        let last = &msgs[1]["content"];
        assert_eq!(last.as_array().unwrap().len(), 2);
        assert_eq!(last[0]["signature"], "ErUBCkYICBgC");
        assert_eq!(last[1]["text"], "ans");
    }

    #[test]
    fn 开启思考且当前工具回合剥掉_3p_思考块时自动降级_thinking_防_anthropic_400() {
        let mut body = serde_json::json!({
            "model": "claude-opus-4-8",
            "thinking": {"type": "enabled", "budget_tokens": 10000},
            "output_config": {"effort": "max"},
            "messages": [
                {"role": "user", "content": "read foo.rs"},
                {"role": "assistant", "content": [
                    {"type": "thinking", "thinking": "plan", "signature": "gplan1.abc.def"},
                    {"type": "tool_use", "id": "toolu_1", "name": "read", "input": {"path": "foo.rs"}}
                ]},
                {"role": "user", "content": [
                    {"type": "tool_result", "tool_use_id": "toolu_1", "content": "fn main() {}"}
                ]}
            ]
        });
        super::strip_agy_wire_thinking(&mut body);
        assert_eq!(body["thinking"], serde_json::json!({"type": "disabled"}));
        assert_eq!(body["output_config"]["effort"], "high");
        let asst_blocks = body["messages"][1]["content"].as_array().unwrap();
        assert_eq!(asst_blocks.len(), 1);
        assert_eq!(asst_blocks[0]["type"], "tool_use");
        assert_eq!(body["messages"][2]["content"][0]["type"], "tool_result");
    }

    #[test]
    fn 自适应思考遇到_eg1_工具回合同样收敛_disabled() {
        let mut body = serde_json::json!({
            "model": "claude-sonnet-5-5",
            "thinking": {"type": "adaptive", "display": "omitted"},
            "messages": [
                {"role": "user", "content": "run tests"},
                {"role": "assistant", "content": [
                    {"type": "thinking", "thinking": "plan", "signature": "Eg_1opaque"},
                    {"type": "tool_use", "id": "toolu_2", "name": "bash", "input": {"cmd": "cargo test"}}
                ]},
                {"role": "user", "content": [
                    {"type": "tool_result", "tool_use_id": "toolu_2", "content": "ok"}
                ]}
            ]
        });
        super::strip_agy_wire_thinking(&mut body);
        assert_eq!(body["thinking"], serde_json::json!({"type": "disabled"}));
        assert_eq!(body["messages"][1]["content"].as_array().unwrap().len(), 1);
    }

    #[test]
    fn 早期历史回合剥掉_3p_思考不影响当前新回合继续开启思考() {
        let mut body = serde_json::json!({
            "model": "claude-opus-4-8",
            "thinking": {"type": "enabled", "budget_tokens": 8000},
            "messages": [
                {"role": "user", "content": "turn 1"},
                {"role": "assistant", "content": [
                    {"type": "thinking", "thinking": "old", "signature": "gplan1.old.sig"},
                    {"type": "tool_use", "id": "toolu_1", "name": "read", "input": {}}
                ]},
                {"role": "user", "content": [
                    {"type": "tool_result", "tool_use_id": "toolu_1", "content": "data"}
                ]},
                {"role": "assistant", "content": [
                    {"type": "text", "text": "done"}
                ]},
                {"role": "user", "content": "turn 2"}
            ]
        });
        super::strip_agy_wire_thinking(&mut body);
        assert_eq!(
            body["thinking"],
            serde_json::json!({"type": "enabled", "budget_tokens": 8000}),
            "当前在途回合未失去 thinking，必须保留客户端开启的 thinking"
        );
        assert_eq!(body["messages"][1]["content"].as_array().unwrap().len(), 1);
        assert_eq!(body["messages"][1]["content"][0]["type"], "tool_use");
    }

    #[test]
    fn 当前工具回合若仍以合法_anthropic_思考开头则保持开启思考() {
        let mut body = serde_json::json!({
            "model": "claude-opus-4-8",
            "thinking": {"type": "enabled", "budget_tokens": 8000},
            "messages": [
                {"role": "user", "content": "check"},
                {"role": "assistant", "content": [
                    {"type": "thinking", "thinking": "bad", "signature": "gplan1.drop.me"},
                    {"type": "thinking", "thinking": "valid", "signature": "ErUBCkYICBgC"},
                    {"type": "tool_use", "id": "toolu_1", "name": "read", "input": {}}
                ]},
                {"role": "user", "content": [
                    {"type": "tool_result", "tool_use_id": "toolu_1", "content": "ok"}
                ]}
            ]
        });
        super::strip_agy_wire_thinking(&mut body);
        assert_eq!(
            body["thinking"],
            serde_json::json!({"type": "enabled", "budget_tokens": 8000})
        );
        let blocks = body["messages"][1]["content"].as_array().unwrap();
        assert_eq!(blocks.len(), 2);
        assert_eq!(blocks[0]["signature"], "ErUBCkYICBgC");
        assert_eq!(blocks[1]["type"], "tool_use");
    }

    #[test]
    fn 合并相邻用户消息时_tool_result_保持排在文本块之前() {
        let mut body = serde_json::json!({"messages": [
            {"role": "user", "content": "intro"},
            {"role": "assistant", "content": [
                {"type": "thinking", "thinking": "dropped", "signature": "gplan1.x.y"}
            ]},
            {"role": "user", "content": [
                {"type": "tool_result", "tool_use_id": "t1", "content": "res"},
                {"type": "text", "text": "follow"}
            ]}
        ]});
        super::strip_agy_wire_thinking(&mut body);
        let msgs = body["messages"].as_array().unwrap();
        assert_eq!(msgs.len(), 1);
        let blocks = msgs[0]["content"].as_array().unwrap();
        assert_eq!(blocks[0]["type"], "tool_result", "合并后 tool_result 必须在最前");
        assert_eq!(blocks[1]["text"], "intro");
        assert_eq!(blocks[2]["text"], "follow");
    }

    #[test]
    fn 连续多段同角色消息合并保序且_tool_result_全置顶() {
        let mut body = serde_json::json!({"messages": [
            {"role": "user", "content": "u1"},
            {"role": "assistant", "content": [{"type": "thinking", "thinking": "d1", "signature": "gplan1.1"}]},
            {"role": "user", "content": [
                {"type": "text", "text": "u2"},
                {"type": "tool_result", "tool_use_id": "t1", "content": "r1"}
            ]},
            {"role": "assistant", "content": [{"type": "thinking", "thinking": "d2", "signature": "gplan1.2"}]},
            {"role": "user", "content": [
                {"type": "tool_result", "tool_use_id": "t2", "content": "r2"},
                {"type": "text", "text": "u3"}
            ]},
            {"role": "assistant", "content": [{"type": "text", "text": "a1"}]},
            {"role": "assistant", "content": "a2"}
        ]});
        super::strip_agy_wire_thinking(&mut body);
        let msgs = body["messages"].as_array().unwrap();
        assert_eq!(msgs.len(), 2);
        let u_blocks = msgs[0]["content"].as_array().unwrap();
        assert_eq!(u_blocks.len(), 5);
        assert_eq!(u_blocks[0]["tool_use_id"], "t1");
        assert_eq!(u_blocks[1]["tool_use_id"], "t2");
        assert_eq!(u_blocks[2]["text"], "u1");
        assert_eq!(u_blocks[3]["text"], "u2");
        assert_eq!(u_blocks[4]["text"], "u3");
        let a_blocks = msgs[1]["content"].as_array().unwrap();
        assert_eq!(a_blocks.len(), 2);
        assert_eq!(a_blocks[0]["text"], "a1");
        assert_eq!(a_blocks[1]["text"], "a2");
    }

    #[test]
    fn 降级关闭_thinking_时递增可观测计数() {
        let before = super::thinking_downgrade_count();
        let mut body = serde_json::json!({
            "thinking": {"type": "enabled", "budget_tokens": 8000},
            "output_config": {"effort": "max"},
            "messages": [
                {"role": "user", "content": "q"},
                {"role": "assistant", "content": [
                    {"type": "thinking", "thinking": "t", "signature": "gplan1.abc"},
                    {"type": "tool_use", "id": "tu_1", "name": "bash", "input": {}}
                ]},
                {"role": "user", "content": [
                    {"type": "tool_result", "tool_use_id": "tu_1", "content": "ok"}
                ]}
            ]
        });
        super::strip_agy_wire_thinking(&mut body);
        assert_eq!(body["thinking"], serde_json::json!({"type": "disabled"}));
        assert_eq!(body["output_config"]["effort"], "high");
        assert!(
            super::thinking_downgrade_count() > before,
            "降级关闭 thinking 必须递增 thinking_downgrade_count"
        );
    }
}
