//! router 角色 —— 对外唯一入口。
//!
//! 职责:① API key 鉴权;② 从 metadata 提 session_id → 选 worker(会话亲和);
//! ③ 反向代理转发到选中的 worker。账号归属是 worker 静态决定的,router 只管
//! "同 session 稳定打同 worker"。见 docs/ARCHITECTURE.md §1.3。
//!
//! Phase 0:鉴权用 SQLite(可空库时放行 stub);亲和表纯内存。

use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::body::Bytes;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::response::IntoResponse;
use axum::routing::{get, post};
use axum::{Json, Router};
use gw_core::config::{InstancesConfig, SystemConfig};
use gw_core::routing::extract_session_from_metadata;
use gw_core::store::ControlStore;
use gw_store::SqliteStore;
use parking_lot::Mutex;

use crate::admin::{self, AdminState};
use crate::{CLIENT_KEY_HEADER, END_USER_HEADER, GROUP_HEADER};

/// 一个 worker 的转发目标。
#[derive(Clone)]
struct WorkerTarget {
    instance: u32,
    base_url: String, // http://127.0.0.1:900N
    /// 该 worker 所属账号组(G0/kiro、DARIO/dario…)。router 据此把客户 key 的请求
    /// 派发到匹配组的 worker(数据面按组隔离,见 `pick_worker`)。
    account_group: String,
}

/// session → worker 亲和表项。
struct AffinityEntry {
    instance: u32,
    last_seen: Instant,
}

const AFFINITY_TTL: Duration = Duration::from_secs(30 * 60);
/// 全表过期清理(O(n) retain)的节流间隔:命中路径的过期判断是 O(1) 精确的,
/// 清理只影响负载统计里陈旧条目的滞留时长(≤ 本间隔),不影响亲和正确性。
const AFFINITY_CLEANUP_INTERVAL: Duration = Duration::from_secs(5);

/// 亲和表 + 节流的清理时钟。负载也从这张表派生:
/// 活跃负载 = 钉在该 worker 上的未过期 session 数,session 过期即回落。
struct AffinityTable {
    entries: HashMap<String, AffinityEntry>,
    last_cleanup: Instant,
}

impl AffinityTable {
    fn new() -> Self {
        Self {
            entries: HashMap::new(),
            last_cleanup: Instant::now(),
        }
    }

    /// 到期才做全表 retain(审查 Skeptic#3:不能每请求 O(n) 扫几十万 session)。
    fn cleanup_if_due(&mut self, now: Instant) {
        if now.duration_since(self.last_cleanup) < AFFINITY_CLEANUP_INTERVAL {
            return;
        }
        self.last_cleanup = now;
        self.entries
            .retain(|_, e| now.duration_since(e.last_seen) < AFFINITY_TTL);
    }
}

/// router 侧按账号组缓存的熔断作用域与独立 `GooglePlan` 熔断状态：
/// - 避免数据面热路径每个请求在 async handler 中持锁同步查 SQLite；
/// - 非 `GooglePlan` 组（Kiro/Codex/Cursor/AGY/Dario）及任何查询错误一律直接放行（fail-open），
///   绝不因数据库瞬时锁争用误拒无关号池；
/// - 随 admin `/sync` 或熔断重置调用 [`Self::invalidate`] 即时刷新，并有短 TTL 兜底。
#[derive(Default)]
pub struct RouterScopeCache {
    scopes: Mutex<(
        HashMap<String, crate::worker::pool_breaker::Scope>,
        Option<Instant>,
    )>,
    gp_tripped: Mutex<(bool, Option<Instant>)>,
}

const ROUTER_GP_BREAKER_TTL: Duration = Duration::from_millis(250);

impl RouterScopeCache {
    pub fn new() -> Self {
        Self::default()
    }

    /// 主动失效缓存（在 admin 同步账号 `/sync` 或重置 GooglePlan 熔断后调用）。
    pub fn invalidate(&self) {
        self.scopes.lock().1 = None;
        self.gp_tripped.lock().1 = None;
    }

    /// 预热组作用域缓存（启动时调用一次，失败静默退回按需加载）。
    pub fn warm(&self, store: &SqliteStore) {
        if let Ok(map) = store.pool_breaker_scopes_by_owner() {
            let mut cache = self.scopes.lock();
            cache.0 = map;
            cache.1 = Some(Instant::now());
        }
    }

    /// 查询某 owner 归属组的熔断作用域（带 TTL 内存缓存；读库经 `spawn_blocking` 且绝不在锁内查库）。
    /// 读库失败时沿用旧缓存，无旧缓存则回 `None`（由调用方对非 GooglePlan 组直接放行）。
    async fn owner_scope(
        &self,
        store: &Arc<SqliteStore>,
        owner: &str,
    ) -> Option<crate::worker::pool_breaker::Scope> {
        {
            let cache = self.scopes.lock();
            if cache
                .1
                .is_some_and(|t| Instant::now().duration_since(t) < GROUP_OWNERS_TTL)
            {
                return cache.0.get(owner).copied();
            }
        }
        let store_bg = Arc::clone(store);
        let fetched = tokio::task::spawn_blocking(move || store_bg.pool_breaker_scopes_by_owner())
            .await
            .ok()
            .and_then(|r| match r {
                Ok(m) => Some(m),
                Err(e) => {
                    tracing::warn!("router 刷新组熔断作用域缓存失败，沿用旧缓存/默认放行: {e}");
                    None
                }
            });
        match fetched {
            Some(map) => {
                let scope = map.get(owner).copied();
                let mut cache = self.scopes.lock();
                cache.0 = map;
                cache.1 = Some(Instant::now());
                scope
            }
            None => self.scopes.lock().0.get(owner).copied(),
        }
    }

    /// 转发前检查目标账号组的熔断状态：
    /// - 仅对明确识别为独立 `google-plan` 的账号组（`Scope::GooglePlan`）检查熔断；
    /// - 非 `GooglePlan` 组（Kiro/Codex/Cursor/AGY/Dario）或查询失败直接放行（true），绝不误伤其他号池；
    /// - 嵌入式 3P 通道由 `worker-agy` 内部独立双轨熔断处理。
    async fn allows_forward(&self, store: &Arc<SqliteStore>, owner: &str) -> bool {
        let scope = self.owner_scope(store, owner).await;
        if scope != Some(crate::worker::pool_breaker::Scope::GooglePlan) {
            return true;
        }
        {
            let cache = self.gp_tripped.lock();
            if cache
                .1
                .is_some_and(|t| Instant::now().duration_since(t) < ROUTER_GP_BREAKER_TTL)
            {
                return !cache.0;
            }
        }
        let store_bg = Arc::clone(store);
        let loaded = tokio::task::spawn_blocking(move || {
            crate::worker::pool_breaker::load_stored_for(
                &store_bg,
                crate::worker::pool_breaker::Scope::GooglePlan,
            )
        })
        .await;
        match loaded {
            Ok(Ok(doc)) => {
                let tripped = doc.is_tripped();
                let mut cache = self.gp_tripped.lock();
                cache.0 = tripped;
                cache.1 = Some(Instant::now());
                !tripped
            }
            Ok(Err(e)) => {
                tracing::warn!(owner, "router 读取 GooglePlan 熔断状态失败，沿用安全策略拦截本组: {e}");
                false
            }
            Err(e) => {
                tracing::warn!(owner, "router 后台读取 GooglePlan 熔断任务失败: {e}");
                false
            }
        }
    }
}

struct RouterState {
    /// **所有组**的 worker(跨 `instances*.yaml` 聚合):router 按客户 key 的分组在
    /// 同组子集内做亲和/负载,实现一套入口按组派发(G0→kiro / DARIO→dario)。
    workers: Vec<WorkerTarget>,
    /// 未分组 key('' group)回落到的组 = 本 router 自身 instances.yaml 的主组。
    /// 保持历史行为:未分组 key 仍打本 router 原本服务的那组(kiro 主通道为 G0)。
    default_group: String,
    /// session_id → worker 亲和(纯内存,P0)。
    affinity: Mutex<AffinityTable>,
    store: Option<Arc<SqliteStore>>,
    /// 组名 → 持有其成员的 owner 集合(带取回时刻的 TTL 快照,见 `owners_for`)。
    group_owners: Mutex<(HashMap<String, Vec<String>>, Option<Instant>)>,
    /// 按组缓存的熔断作用域与独立 GooglePlan 熔断快照（避免热路径每请求同步查库）。
    scope_cache: Arc<RouterScopeCache>,
    http: reqwest::Client,
}

/// 内网转发只连接配置中的 worker，不跟随跳转、不走系统代理。
/// 否则跳转后的连接失败无法证明原 POST 未送达。
fn worker_client() -> Result<reqwest::Client, reqwest::Error> {
    reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(Duration::from_secs(5))
        .build()
}

/// 未分组 key 回落:`group_name` 为空(或鉴权降级无 group)时用 router 主组。
fn resolve_group<'a>(key_group: Option<&'a str>, default: &'a str) -> &'a str {
    match key_group {
        Some(g) if !g.is_empty() => g,
        _ => default,
    }
}

/// 组名 → **持有该组成员的 owner 集合**,带 TTL 的内存快照。
///
/// 与 worker 侧成员边同步同频:admin 改完最迟 [`GROUP_OWNERS_TTL`] 生效。读库失败时
/// **沿用上一份快照**而不是清空 —— 控制面抖动不该让数据面整体 503。
const GROUP_OWNERS_TTL: Duration = Duration::from_secs(15);

/// router 侧 5xx 的**对外**中性文案。
///
/// 旧文案("分组 'GECO' 无可用 worker" / "worker 不可达")把两样东西直接印给客户:
/// **分组名就是价格档**,**worker/账号池**就是渠道形态。真正的原因照旧进 `tracing`,
/// 排查一点没少。与 worker 侧 [`gw_core::error::UpstreamErrorKind::client_message`] 同口径。
const CLIENT_UNAVAILABLE: &str = "服务暂时不可用,请稍后重试";

fn owners_for(st: &RouterState, group: &str) -> Vec<String> {
    // 无库(stub 模式):回落到"组名即 owner",与重构前的拓扑假设一致。
    let Some(store) = st.store.as_ref() else {
        return vec![group.to_string()];
    };
    // 先只在锁内判新鲜度并取快照,**绝不在锁内查 SQLite**:查询握着全局锁会让一次控制面
    // 抖动变成整个数据面的队头阻塞(对抗审查 Architect#4)。
    {
        let cache = st.group_owners.lock();
        if cache.1.is_some_and(|t| Instant::now().duration_since(t) < GROUP_OWNERS_TTL) {
            return cache.0.get(group).cloned().unwrap_or_default();
        }
    }
    match store.group_owners() {
        Ok(m) => {
            let owners = m.get(group).cloned().unwrap_or_default();
            let mut cache = st.group_owners.lock();
            cache.0 = m;
            cache.1 = Some(Instant::now());
            owners
        }
        Err(e) => {
            let cache = st.group_owners.lock();
            match cache.1 {
                // 已有快照:沿用旧的继续服务,别让控制面抖动打穿数据面。
                Some(_) => {
                    tracing::warn!("读取分组 owner 映射失败,沿用上轮快照: {e}");
                    cache.0.get(group).cloned().unwrap_or_default()
                }
                // **冷启动**首次就失败:空映射会让每一个组都 503。回落到"组名即 owner"
                // ——那正是本次重构之前的拓扑假设,对单 owner 部署(现状)完全正确。
                None => {
                    tracing::error!("冷启动读取 owner 映射失败,暂按'组名即 owner'服务: {e}");
                    vec![group.to_string()]
                }
            }
        }
    }
}

/// 亲和表键 = `(group, session_id)` 复合键。同一 session_id 在不同组下是**独立**的
/// pin(审查共识:仅用 session_id 时,上层网关给两个客户发同一 user_id/会话键会让
/// 两组互相驱逐对方的亲和、抖动负载与缓存)。组名与 session_id 都不含 NUL,用 NUL 分隔。
fn affinity_key(group: &str, session_id: &str) -> String {
    format!("{group}\u{0}{session_id}")
}

/// 是否是合法的 instances 配置文件名:`instances.yaml` 或 `instances-<seg>.yaml`
/// (单段、无额外点号)。排除备份/样例:`instances.old.yaml`、`instances-x.bak.yaml`、
/// `instances.example.yaml` 等(审查 Skeptic#8/Architect#6:避免聚合到陈旧/他人配置)。
fn is_instances_config_file(name: &str) -> bool {
    if name == "instances.yaml" {
        return true;
    }
    match name.strip_prefix("instances-").and_then(|s| s.strip_suffix(".yaml")) {
        Some(seg) => !seg.is_empty() && !seg.contains('.'),
        None => false,
    }
}

/// 跨 router 运行态可见性:admin 的 worker 扇出应覆盖**所有** worker,而不仅本 router
/// 路由的那批——多 router 部署时(kiro 主 router + 独立 dario router),主面板否则看不到
/// dario worker(账号显示"离线/未服务"),也无法对 dario 账号做 reset/refresh/quota。
/// 扫描 instances 同目录下所有 `instances-*.yaml`,并出 worker(按 listen 去重,own 永在内)。
///
/// **此并集只进 `AdminState`(admin 控制面扇出:/health 聚合 + reset/refresh/quota/sync——
/// 后者本就是"全 worker 幂等扇出,非持有者回 404",故覆盖 dario worker 是正确且有益的)。
/// 数据面路由用 `RouterState.workers`(=本 router 自己的 workers),与此完全分离,路由隔离不变。**
/// 读/解析失败的文件跳过并 warn(可见性功能,静默跳过会让"面板少个 worker"难排查)。
fn aggregate_display_workers(
    instances_path: &Path,
    own: &[gw_core::config::WorkerConfig],
) -> Vec<gw_core::config::WorkerConfig> {
    let mut out: Vec<gw_core::config::WorkerConfig> = own.to_vec();
    let mut seen: std::collections::HashSet<String> =
        out.iter().map(|w| w.listen.clone()).collect();
    let dir = instances_path.parent().unwrap_or_else(|| Path::new("."));
    let Ok(entries) = std::fs::read_dir(dir) else { return out; };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if !is_instances_config_file(&name) {
            continue;
        }
        let path = entry.path();
        let text = match std::fs::read_to_string(&path) {
            Ok(t) => t,
            Err(e) => {
                tracing::warn!(file = %path.display(), "聚合 worker:读取 instances 文件失败,跳过: {e}");
                continue;
            }
        };
        let cfg = match serde_yaml::from_str::<InstancesConfig>(&text) {
            Ok(c) => c,
            Err(e) => {
                tracing::warn!(file = %path.display(), "聚合 worker:解析 instances 文件失败,跳过: {e}");
                continue;
            }
        };
        for w in cfg.workers {
            if seen.insert(w.listen.clone()) {
                out.push(w);
            }
        }
    }
    out
}

pub async fn run(instances_path: &Path, db_path: &Path, system_path: &Path) -> anyhow::Result<()> {
    let instances: InstancesConfig = {
        let text = std::fs::read_to_string(instances_path)
            .map_err(|e| anyhow::anyhow!("读取 {} 失败: {e}", instances_path.display()))?;
        serde_yaml::from_str(&text)?
    };
    instances.validate()?; // 拓扑约束:同组多 worker 等违规直接拒绝启动。
    // 与 worker 同口径:文件缺失 = 用默认值;存在却解析不了 = 拒绝启动。
    // 原先两个 `.ok()` 把「文件读不到」和「YAML 有语法/字段错」压成同一件事,后者静默回落默认值,
    // 于是 router 会带着一套跟 system.yaml 完全无关的配置跑起来(对抗审查 Skeptic#1)。
    let mut system: SystemConfig = match std::fs::read_to_string(system_path) {
        Ok(text) => serde_yaml::from_str(&text).map_err(|e| {
            anyhow::anyhow!(
                "{} 解析失败,拒绝以默认配置启动(默认值会静默重置超时/请求体上限等): {e}",
                system_path.display()
            )
        })?,
        Err(e) => {
            tracing::info!("{} 读取不到({e}),SystemConfig 全用默认值", system_path.display());
            SystemConfig::default()
        }
    };
    if let Ok(token) = std::env::var("ADMIN_TOKEN") {
        let token = token.trim();
        if !token.is_empty() {
            system.admin.token = Some(token.to_string());
        }
    }

    // 数据面 worker 列表 = 跨所有 `instances*.yaml` 聚合(含各自 account_group),
    // 而非仅本 router 自己那批 —— 这样单一入口(38991)即可按 key 的分组派发到对应
    // worker 组(G0→kiro / DARIO→dario)。与 admin 展示扇出共用同一次目录扫描。
    let all_worker_cfgs = aggregate_display_workers(instances_path, &instances.workers);
    let workers: Vec<WorkerTarget> = all_worker_cfgs
        .iter()
        .map(|w| WorkerTarget {
            instance: w.instance,
            base_url: format!("http://{}", w.listen),
            account_group: w.account_group.clone(),
        })
        .collect();

    // 本 router 自身必须定义 ≥1 worker:default_group 由它的首个 worker 派生,空了
    // 会让回落组为 "",空组/降级流量全 503(审查 Skeptic#5)。聚合非空但 own 空时也拒。
    if instances.workers.is_empty() {
        anyhow::bail!("本 router 的 {} 未定义任何 worker", instances_path.display());
    }

    // 全局唯一性护栏:聚合跨文件后,以下重复都会破坏数据面正确性,提级为"启动即报错":
    //  ① account_group 重复 → 两 worker 绑同一组,各自加载同批账号 → 并发翻倍 + rolling
    //     refresh_token 互相覆盖(`config.rs` validate 在单文件内禁止此事,跨文件同理致命);
    //  ② instance 重复 → 亲和/负载按 `instance` 键,撞号会把别组 session 串到错 worker。
    // (listen 重复已被 `aggregate_display_workers` 按 listen 去重,这里不再涉及。)
    {
        let mut groups = std::collections::HashSet::new();
        let mut seen_inst = std::collections::HashSet::new();
        for w in &all_worker_cfgs {
            if !groups.insert(w.account_group.clone()) {
                anyhow::bail!(
                    "路由 worker 聚合非法:账号组 '{}' 被多个 worker 绑定(跨 instances 文件),\
                     并发与凭据刷新会互踩;请确保每组仅一个 worker",
                    w.account_group
                );
            }
            if !seen_inst.insert(w.instance) {
                anyhow::bail!(
                    "路由 worker 聚合非法:instance={} 重复(跨 instances 文件),\
                     亲和/负载按 instance 键会串号路由;请为各组 worker 使用全局唯一的 instance 号",
                    w.instance
                );
            }
        }
    }

    // 未分组 key 的回落组 = 本 router 自身 instances.yaml 的首个 worker 组(kiro 主
    // 通道即 G0)。保持历史语义:未显式分组的 key 仍打本 router 原本服务的那一组。
    let default_group = instances.workers[0].account_group.clone();

    // 鉴权库:打不开就降级为放行(P0 容忍),P4 强制要求。
    let store = match SqliteStore::open(db_path) {
        Ok(s) => Some(Arc::new(s)),
        Err(e) => {
            tracing::warn!("控制面库打开失败,P0 降级放行鉴权: {e}");
            None
        }
    };

    let scope_cache = Arc::new(RouterScopeCache::new());
    if let Some(s) = &store {
        scope_cache.warm(s);
    }

    // admin 控制面:仅当配置了非空 admin_token 且控制面库可用时启用。
    let admin_state = match (system.admin.token(), &store) {
        (Some(token), Some(store)) => {
            let st = AdminState::new(
                Arc::new(token.to_string()),
                store.clone(),
                // 跨 router 并集(与数据面同一份):主面板得以显示 dario worker 等其他
                // router 的运行态;数据面则在其上按组过滤路由。
                all_worker_cfgs.clone(),
                system.clone(),
            )
            // 拒答证据与控制面库同级(worker 端 gates::refusal_evidence 同一规则)。
            .with_evidence_dir(
                db_path.parent().unwrap_or_else(|| Path::new(".")).join("refusal-evidence"),
            )
            .with_router_scope_cache(scope_cache.clone());
            crate::admin::egress_pool::spawn_background_maintenance(st.clone());
            Some(st)
        }
        (Some(_), None) => {
            tracing::warn!("配置了 admin_token 但控制面库不可用,admin 未启用");
            None
        }
        (None, _) => None,
    };

    tracing::info!(
        listen = %instances.router.listen,
        workers = workers.len(),
        "router 就绪"
    );

    let state = Arc::new(RouterState {
        group_owners: Mutex::new((HashMap::new(), None)),
        scope_cache,
        workers,
        default_group,
        affinity: Mutex::new(AffinityTable::new()),
        store,
        http: worker_client()?,
    });

    let max_body = system.effective_max_request_body_bytes();
    let responses_max_body = system.effective_max_responses_body_bytes();
    let mut app = Router::new()
        .route("/v1/messages", post(forward))
        .route("/v1/messages/count_tokens", post(count_tokens))
        // OpenAI 线缆:router 只做鉴权 + 选 worker + **字节透传**,协议转换全在 worker
        // (转换要双向,出站得反解 SSE —— 放这里没有任何好处)。
        // 这两条路径在非 cursor 的 worker 上不存在,worker 会回 404,原样透回客户端。
        .route("/v1/chat/completions", post(forward_openai_chat))
        // /v1/responses(主要是 Codex)单独放宽:内层的 DefaultBodyLimit 覆盖外层全局值。
        .route(
            "/v1/responses",
            post(forward_openai_responses)
                .layer(axum::extract::DefaultBodyLimit::max(responses_max_body)),
        )
        .route("/v1/models", get(forward_models))
        .route("/health", get(health))
        // 子机安装包下载:公开口,用安装票据鉴权(不过 admin 中间件)。
        .route("/node-bundle", get(node_bundle))
        // 一行安装命令背后的安装脚本(内嵌票据/校验和;票据同上)。
        .route("/i/{ticket}", get(node_install_script))
        .with_state(state);

    // admin 启用时:/admin/api 挂 API(自带鉴权);/admin 挂 SPA 静态资源(更具体的
    // /admin/api 优先匹配)。两种资产来源:
    // - 默认:ServeDir 读运行目录的 admin-ui/dist(开发迭代,改前端 bun build 即生效);
    // - `--features embed-ui`:资源内嵌进二进制(单文件部署,见 embedded_ui 模块)。
    if let Some(admin_state) = admin_state {
        app = app.nest("/admin/api", admin::admin_api_router(admin_state));
        #[cfg(feature = "embed-ui")]
        {
            tracing::info!("admin 控制面已启用: /admin(SPA, 内嵌资源) + /admin/api/*");
            app = app.nest_service("/admin", axum::routing::get(embedded_ui::serve));
        }
        #[cfg(not(feature = "embed-ui"))]
        {
            // 用 .fallback(不是 .not_found_service):后者把兜底响应裹成 404(SetStatus),
            // 会让 SPA 客户端路由(/admin/usage 等)拿到 404+index.html;.fallback 保留
            // ServeFile 原状态 200。
            let spa = tower_http::services::ServeDir::new("admin-ui/dist").fallback(
                tower_http::services::ServeFile::new("admin-ui/dist/index.html"),
            );
            tracing::info!("admin 控制面已启用: /admin(SPA, 磁盘 dist) + /admin/api/*");
            app = app.nest_service("/admin", spa);
        }
    }

    // 入站体积上限:客户端 base64 图片/PDF 常 >2MB,axum 默认 2MB 会在 handler 前 413 且不入库
    // (2026-06 线上实测)。提到 system.max_request_body_bytes(默认 16MB),让大请求进得来交给
    // 下游 worker 内容感知护栏(出站 24MB 裁剪/压缩或清晰报错)。有界值(非 disable)防 DoS。
    // **挂在 nest 之后**:axum 的 .layer() 只包住调用时已存在的路由,放这里才能同时覆盖
    // /v1/messages 与 /admin/api(大 JSON 导入),否则 admin 仍受默认 2MB(Skeptic 审查)。
    let app = app
        .layer(axum::extract::DefaultBodyLimit::max(max_body))
        .layer(axum::middleware::from_fn_with_state(
            BodyLimits { general: max_body, responses: responses_max_body },
            friendly_payload_too_large,
        ));
    tracing::info!(
        max_request_body_bytes = max_body,
        max_responses_body_bytes = responses_max_body,
        "router 入站体积上限(/v1/responses 单独放宽;需改请改 system.yaml 后重启)"
    );

    let listener = tokio::net::TcpListener::bind(&instances.router.listen).await?;
    axum::serve(listener, app)
        .with_graceful_shutdown(crate::shutdown_signal("router"))
        .await?;
    Ok(())
}

/// `GET /health` —— **公网**存活探针,只回存活。
///
/// 原实现把各 worker 的 `/health` 原样聚合下发。那份 JSON(生产实测 65 KB)含
/// `provider: kiro`、分组名(= 价格档)、出口 IP,以及 **220 个账号 ID(真实邮箱)**
/// 连同各自的配额、优先级、禁用态 —— 无鉴权、公网可达。报错文案再怎么脱敏,
/// 一次 `curl /health` 就把渠道来源和整个账号池抖干净了,比任何一条报错泄露得都多。
///
/// 明细一条没少:`GET /admin/api/accounts/runtime`(admin 鉴权)返回同样的逐账号运行态,
/// 面板本来走的就是那条,不依赖这里。顺带去掉了「每次公网探针扇出 N 个内网请求」的
/// 放大面(旧实现每请求最多等 N×3s)。
async fn health() -> impl IntoResponse {
    Json(serde_json::json!({"role": "router", "build_commit": crate::BUILD_COMMIT, "status": "ok"}))
}

/// `GET /node-bundle?ticket=<下载票据>` —— 子机一键安装包(**公开口,不过 admin 鉴权**)。
///
/// 鉴权用**安装票据**(建子机时生成,库里只存 sha256,24h 下载有效;吊销子机时票据一起删):
/// 它与加入令牌是两把不同的随机数 —— 安装命令的 URL 会在 shell 历史/访问日志里留痕,
/// 泄了票据只值「24h 内能再下载一次安装包/脚本」。失败一律笼统 403,不区分
/// 「格式错 / 节点不存在 / 票据不对 / 已过期」。
///
/// 文件由 `scripts/build-node-bundle.sh` 产出后放到 [`gw_core::node::bundle_path`]
/// (默认 `data/node-bundle/caio-node.run`);没放就 404 —— 后台生成安装命令时会先看
/// 这个文件在不在,不在就退回「先手动传包再执行」的形态,所以这里 404 只影响手动拼 URL。
async fn node_bundle(
    State(st): State<Arc<RouterState>>,
    axum::extract::Query(q): axum::extract::Query<HashMap<String, String>>,
) -> axum::response::Response {
    let forbidden = || {
        (
            StatusCode::FORBIDDEN,
            Json(serde_json::json!({"type":"error","error":{"message":"下载票据无效、已过期或已吊销"}})),
        )
            .into_response()
    };
    let authed = match q.get("ticket") {
        Some(raw) => bundle_ticket_auth(&st, raw).is_some(),
        None => false,
    };
    if !authed {
        return forbidden();
    }
    let path = gw_core::node::bundle_path();
    let file = match tokio::fs::File::open(&path).await {
        Ok(f) => f,
        Err(_) => {
            return (
                StatusCode::NOT_FOUND,
                format!("主机上还没有安装包:请先把 scripts/build-node-bundle.sh 产出的 .run 放到 {}", path.display()),
            )
                .into_response();
        }
    };
    let size = file.metadata().await.ok().map(|m| m.len());
    let stream = tokio_util::io::ReaderStream::new(file);
    let mut resp = axum::response::Response::new(axum::body::Body::from_stream(stream));
    let h = resp.headers_mut();
    h.insert(axum::http::header::CONTENT_TYPE, axum::http::HeaderValue::from_static("application/octet-stream"));
    h.insert(
        axum::http::header::CONTENT_DISPOSITION,
        axum::http::HeaderValue::from_static("attachment; filename=\"caio-node.run\""),
    );
    if let Some(n) = size {
        if let Ok(v) = axum::http::HeaderValue::from_str(&n.to_string()) {
            h.insert(axum::http::header::CONTENT_LENGTH, v);
        }
    }
    resp
}

/// `/node-bundle` 与 `/i/` 共用的票据鉴权:通过 → Some(节点 ID)。
/// 一律不区分失败原因(格式错 / 节点不存在 / 票据不对 / 已过期),调用方统一笼统 403。
fn bundle_ticket_auth(st: &RouterState, ticket: &str) -> Option<String> {
    // 票据形态:caiob1.<node_id>.<随机>
    let rest = ticket.strip_prefix("caiob1.")?;
    let (node_id, _) = rest.split_once('.')?;
    if !gw_core::node::valid_node_id(node_id) {
        return None;
    }
    let store = st.store.as_ref()?;
    // 节点本身必须还在(吊销 = 库行删除)。
    if !matches!(store.get_node(node_id), Ok(Some(_))) {
        return None;
    }
    match store.get_kv(&crate::admin::nodes::bundle_ticket_key(node_id)) {
        Ok(Some(v)) if crate::admin::nodes::bundle_ticket_valid(&v, ticket) => Some(node_id.to_string()),
        _ => None,
    }
}

/// `GET /i/{ticket}` —— 一行安装命令真正下载的东西:一段内嵌票据/校验和的 shell 脚本。
///
/// 有了它,后台给的安装命令收敛成 `curl -sSL <base>/i/<票据> | sudo bash`(无 sudo 去掉
/// 即可,安装脚本里自动转用户态)。脚本 `--token` 传的是**票据密钥**而不是加入令牌:
/// 票据在下载口 24h 封死,泄漏窗口短;装好后票据密钥就是子机的长期密钥(hub 认它,
/// 见 node_modes)。票据去掉 `caiob1.` 前缀正好就是短令牌形态 `<节点>.<密钥>`。
///
/// 所有报错(403/404/409)的响应体也都是合法 shell(echo + exit 1):命令是 `curl | bash`
/// 形态,这样即使用户自己去掉 -sS 加回 -f 之外的各种意外,看到的也是人话而不是
/// shell 语法错误。
async fn node_install_script(
    State(st): State<Arc<RouterState>>,
    headers: HeaderMap,
    axum::extract::Path(ticket): axum::extract::Path<String>,
) -> axum::response::Response {
    // 报错但保持可执行:`curl | bash` 的用户能看到原因。
    fn fail(status: StatusCode, msg: &str) -> axum::response::Response {
        let body = format!("#!/bin/sh\necho '{}' >&2\nexit 1\n", msg.replace('\'', "'\\''"));
        (
            status,
            [(axum::http::header::CONTENT_TYPE, "text/x-shellscript; charset=utf-8")],
            body,
        )
            .into_response()
    }
    let Some(node_id) = bundle_ticket_auth(&st, &ticket) else {
        return fail(StatusCode::FORBIDDEN, "安装票据无效、已过期或已吊销(下载口 24h 有效):请在后台重新创建子机获取新命令");
    };
    let Some(store) = &st.store else {
        return fail(StatusCode::SERVICE_UNAVAILABLE, "控制面库不可用");
    };
    // hub 身份(主机地址 + 证书指纹)与安装包缺一不可 —— 缺了说明后台不会给出这行命令,
    // 打到这里的多半是手拼的 URL,把原因说清楚。
    let ident = store
        .get_kv(gw_store::KEY_NODE_HUB_IDENTITY)
        .ok()
        .flatten()
        .and_then(|s| serde_json::from_str::<serde_json::Value>(&s).ok())
        .unwrap_or_default();
    let master = ident.get("public_addr").and_then(|v| v.as_str()).unwrap_or_default();
    let spki = ident.get("spki").and_then(|v| v.as_str()).unwrap_or_default();
    // 两个值都会原样拼进单引号 shell 脚本:收口字符集,防(管理员误配导致的)注入。
    let ok_chars = |s: &str, extra: &[u8]| s.bytes().all(|b| b.is_ascii_alphanumeric() || extra.contains(&b));
    if master.is_empty() || spki.is_empty() {
        return fail(StatusCode::CONFLICT, "hub 还没启动过(缺主机地址/证书指纹):先起 node-hub,再在后台重建子机");
    }
    if !ok_chars(master, b".-:[]") || !ok_chars(spki, b"+/=") {
        return fail(StatusCode::CONFLICT, "hub 的主机地址/证书指纹含非法字符,请检查 node-hub 的 --public-addr 配置");
    }
    let sha = match tokio::task::spawn_blocking(crate::admin::nodes::bundle_sha256).await {
        Ok(Some(v)) => v,
        _ => return fail(StatusCode::NOT_FOUND, "主机上还没有安装包(scripts/build-node-bundle.sh 产出的 .run)"),
    };
    let Some(base) = crate::admin::nodes::request_base(&headers) else {
        return fail(StatusCode::CONFLICT, "推导不出对外地址(Host 头缺失或含非法字符)");
    };
    let token = ticket.strip_prefix("caiob1.").unwrap_or(&ticket);
    let script = format!(
        "#!/bin/sh\n\
         # caio 子机一键安装(节点 {node_id})。票据 24h 内可重复下载;本脚本内含安装凭证,请勿公开转发。\n\
         set -e\n\
         command -v curl >/dev/null 2>&1 || {{ echo '需要 curl' >&2; exit 1; }}\n\
         f=\"${{TMPDIR:-/tmp}}/caio-node.run.$$\"\n\
         trap 'rm -f \"$f\"' EXIT\n\
         curl -fsSL '{base}/node-bundle?ticket={ticket}' -o \"$f\"\n\
         echo '{sha}  '\"$f\" | sha256sum -c --quiet\n\
         bash \"$f\" --master '{master}' --fp '{spki}' --token '{token}'\n"
    );
    (
        [(axum::http::header::CONTENT_TYPE, "text/x-shellscript; charset=utf-8")],
        script,
    )
        .into_response()
}

/// `POST /v1/messages/count_tokens` —— 本地估算,零上游调用(对齐 kiro.rs 默认路径)。
///
/// NewAPI 等上层网关与部分客户端会探测/调用此端点,缺失会 404 影响兼容。
/// 估算口径 = system + 消息 text 块 + 工具定义;计费**不**依赖它(计费走上游 usage),
/// 因此在 router 直接处理,不占用 worker/账号。
async fn count_tokens(
    State(st): State<Arc<RouterState>>,
    headers: HeaderMap,
    body: Bytes,
) -> axum::response::Response {
    let authed = match authorize(&st, &headers).await {
        Ok(a) => a,
        Err(resp) => return resp,
    };
    // 一致性契约:与 /v1/messages、/v1/models 一样,该 key 的分组若无对应 worker 就
    // 503,而非给一个会误导探测的 200(审查 Skeptic#4/Architect#5)。本端点仍是纯本地
    // 估算,不选具体 worker、不触账号。
    // 影子组必须先映射成源组再判有没有 worker —— 影子组自己永远没有 worker。
    let group = resolve_group(authed.group.as_deref(), &st.default_group);
    let owners = owners_for(&st, group);
    if !st.workers.iter().any(|w| owners.iter().any(|o| o == &w.account_group)) {
        tracing::warn!(group, "count_tokens 命中无可用 worker 的分组,拒绝");
        return (StatusCode::SERVICE_UNAVAILABLE, CLIENT_UNAVAILABLE).into_response();
    }
    let parsed: serde_json::Value = match serde_json::from_slice(&body) {
        Ok(v) => v,
        Err(e) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(serde_json::json!({"type":"error","error":{
                    "type":"invalid_request_error","message": format!("无效 JSON: {e}")}})),
            )
                .into_response();
        }
    };
    let tokens = gw_core::text_tokens::count_request_tokens(&parsed);
    Json(serde_json::json!({"input_tokens": tokens})).into_response()
}

/// worker 侧的对外路径。router 逐字节透传,只用它决定 POST 到 worker 的哪条路由。
const PATH_MESSAGES: &str = "/v1/messages";
const PATH_OPENAI_CHAT: &str = "/v1/chat/completions";
const PATH_OPENAI_RESPONSES: &str = "/v1/responses";

async fn forward(
    State(st): State<Arc<RouterState>>,
    headers: HeaderMap,
    body: Bytes,
) -> axum::response::Response {
    forward_to(st, headers, body, PATH_MESSAGES).await
}

/// `POST /v1/chat/completions` —— 与 [`forward`] 同一条转发路径,只换 worker 侧的 URL。
async fn forward_openai_chat(
    State(st): State<Arc<RouterState>>,
    headers: HeaderMap,
    body: Bytes,
) -> axum::response::Response {
    forward_to(st, headers, body, PATH_OPENAI_CHAT).await
}

/// `POST /v1/responses` —— 同上。
async fn forward_openai_responses(
    State(st): State<Arc<RouterState>>,
    headers: HeaderMap,
    body: Bytes,
) -> axum::response::Response {
    forward_to(st, headers, body, PATH_OPENAI_RESPONSES).await
}

async fn forward_to(
    st: Arc<RouterState>,
    headers: HeaderMap,
    body: Bytes,
    path: &'static str,
) -> axum::response::Response {
    // ① 鉴权(拿到客户 key 用于归属 + 分组用于派发)。
    let authed = match authorize(&st, &headers).await {
        Ok(a) => a,
        Err(resp) => return resp,
    };
    let client_key = authed.key_id;
    // 请求所属分组:worker 据此取成员视图。组名同时用于选 worker(谁持有本组成员)。
    let group = resolve_group(authed.group.as_deref(), &st.default_group);

    // ② 在该分组的 worker 子集内选号(会话亲和)。子集为空 = 该组无对应 worker:
    // 明确 503,而非静默把请求错喂给别组 worker(此前数据面无组逻辑的根因)。
    let session_id = parse_session_id_with_headers(&headers, &body, path);
    let target = pick_worker(&st, session_id.as_deref(), group);
    let Some(target) = target else {
        tracing::warn!(group, "请求命中无可用 worker 的分组,拒绝");
        return wire_unavailable(path, StatusCode::SERVICE_UNAVAILABLE);
    };

    // ③ 只有确定连接未建立才允许故障转移。响应头前断开也可能已提交上游，
    // 不能把 send() 的全部错误视为未送达；未知状态保留亲和并返回错误。
    let mut target = target;
    let mut failed_over = false;
    // 已经因「无此协议入口」被排除掉的实例(与连接失败的 `failed_over` 分开计数)。
    let mut tried: Vec<u32> = Vec::new();
    loop {
        if let Some(store) = &st.store {
            if !st.scope_cache.allows_forward(store, &target.account_group).await {
                return wire_unavailable(path, StatusCode::SERVICE_UNAVAILABLE);
            }
        }
        match send_messages_to_worker(
            &st,
            &target,
            &headers,
            &body,
            client_key.as_deref(),
            Some(group),
            path,
        )
        .await
        {
            // 仅信任 worker 对未处理入口的明确标记；旧 worker 的普通 404 原样返回。
            // 按已尝试实例排除，保持混合家族组内有界查找（含纯原生 `/v1/responses` 通道拒接 `/v1/messages` 场景），不能退回已试过的实例。
            Ok(resp)
                if resp.status() == reqwest::StatusCode::NOT_FOUND
                    && resp.headers().get(crate::ENDPOINT_UNAVAILABLE_HEADER)
                        .is_some_and(|v| v == "1") =>
            {
                tried.push(target.instance);
                match capability_failover(&st, session_id.as_deref(), group, &tried) {
                    Some(t) => {
                        tracing::warn!(
                            from = target.instance, to = t.instance, path,
                            "worker 无此协议入口(404),换同组其余 worker 重发"
                        );
                        target = t;
                    }
                    // 同组的 worker 全试过了:这是配置问题(该组没有支持本协议的 worker)。
                    // 原样把 404 交回客户端 —— 它的语义正是「这个端点在这里不存在」。
                    None => {
                        tracing::warn!(group, path, tried = ?tried,
                            "该分组没有支持本协议的 worker");
                        return proxy_response(resp, path);
                    }
                }
            }
            Ok(resp) => return proxy_response(resp, path),
            Err(e) => {
                tracing::error!(instance = target.instance, "转发到 worker 失败: {e}");
                if !e.is_connect() {
                    return wire_unavailable(path, StatusCode::BAD_GATEWAY);
                }
                // OpenAI 路径或已发生过 capability_failover 时：连接失败与「无此协议入口」共用**同一个** `tried` 排除集，
                // 防止选回已排除的不支持该协议的 worker；纯 Anthropic 路径无能力排除时保持原有单次 failover_target 不变。
                if path != PATH_MESSAGES || !tried.is_empty() {
                    tried.push(target.instance);
                    match capability_failover(&st, session_id.as_deref(), group, &tried) {
                        Some(t) => {
                            tracing::warn!(from = target.instance, to = t.instance,
                                "故障转移:换 worker 重发(已排除 {} 个实例)", tried.len());
                            target = t;
                            continue;
                        }
                        None => return wire_unavailable(path, StatusCode::BAD_GATEWAY),
                    }
                }
                if failed_over {
                    return wire_unavailable(path, StatusCode::BAD_GATEWAY);
                }
                match failover_target(&st, session_id.as_deref(), group, target.instance) {
                    Some(t) => {
                        tracing::warn!(from = target.instance, to = t.instance,
                            "故障转移:换 worker 重发");
                        target = t;
                        failed_over = true;
                    }
                    None => return wire_unavailable(path, StatusCode::BAD_GATEWAY),
                }
            }
        }
    }
}

/// 把客户请求发给指定 worker(透传 content-type/accept;Authorization 不传内网;
/// 客户 key 归属经内网头透传,worker 据此把 usage 归到该客户 #v61)。
async fn send_messages_to_worker(
    st: &RouterState,
    target: &WorkerTarget,
    headers: &HeaderMap,
    body: &Bytes,
    client_key: Option<&str>,
    group: Option<&str>,
    path: &str,
) -> Result<reqwest::Response, reqwest::Error> {
    let url = format!("{}{path}", target.base_url);
    let mut req = st.http.post(&url).body(body.clone());
    if let Some(ct) = headers.get(axum::http::header::CONTENT_TYPE) {
        req = req.header(axum::http::header::CONTENT_TYPE, ct);
    }
    if let Some(ac) = headers.get(axum::http::header::ACCEPT) {
        req = req.header(axum::http::header::ACCEPT, ac);
    }
    if path == PATH_MESSAGES {
        if let Some(beta) = gw_core::provider::control_beta_header(
            headers.get_all("anthropic-beta").iter().filter_map(|v| v.to_str().ok()),
        ) {
            req = req.header("anthropic-beta", beta);
        }
    }
    // UA 在本跳后不再透传；先保留 Desktop 来源。客户端伪造的同名内网头不在白名单中。
    if headers
        .get_all(axum::http::header::USER_AGENT)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .any(gw_core::clients::is_desktop_gateway_user_agent)
    {
        req = req.header(crate::DESKTOP_GATEWAY_HEADER, "1");
    }
    if path == PATH_OPENAI_RESPONSES {
        // 严格入站请求头白名单（零黑名单、零 `x-codex-*` 前缀通配）：
        // `x-oai-attestation`、`x-codex-turn-state` 以及任意未登记头均不进入白名单。
        for &name in gw_core::openai::ALLOWED_INBOUND_RESPONSES_HEADERS
            .iter()
            .chain(gw_core::openai::ALLOWED_ROUTER_EXTRA_RESPONSES_HEADERS.iter())
        {
            if let Some(value) = headers.get(name) {
                req = req.header(name, value);
            }
        }
        // 兼容归一化 `session_id` → `session-id`（仅在未显式携带 `session-id` 时回落）。
        let has_session_id = headers
            .get("session-id")
            .and_then(|v| v.to_str().ok())
            .is_some_and(|s| !s.trim().is_empty());
        if !has_session_id {
            if let Some(value) = headers.get("session_id") {
                req = req.header("session-id", value);
            }
        }
    }
    if let Some(k) = client_key {
        req = req.header(CLIENT_KEY_HEADER, k);
    }
    // 终端用户(下游 new-api 覆盖写的 `x-gw-end-user`):所有端点都转,worker 据此按用户做批量
    // 检测、落库。不合规的值不转(worker 侧也会再洗一遍)。
    if let Some(u) = headers
        .get(END_USER_HEADER)
        .and_then(|v| v.to_str().ok())
        .and_then(crate::sanitize_end_user)
    {
        req = req.header(END_USER_HEADER, u);
    }
    // 请求所属分组:worker 据此取成员视图。这是**白名单转发**——客户端自己带的
    // x-gw-group 到不了 worker,伪造不出本分组以外的账号。
    if let Some(g) = group {
        req = req.header(GROUP_HEADER, g);
    }
    req.send().await
}

/// worker 响应 → 客户端响应(状态码 + content-type + 流式透传响应体)。
/// 保持各既有 worker 的 503 响应正文原样透传（3P 自身在 worker 侧直接输出对外中性文案）。
fn proxy_response(resp: reqwest::Response, path: &str) -> axum::response::Response {
    let status = resp.status();
    let mut builder = axum::response::Response::builder().status(status);
    if let Some(ct) = resp.headers().get(reqwest::header::CONTENT_TYPE) {
        builder = builder.header(axum::http::header::CONTENT_TYPE, ct);
    }
    if path == PATH_OPENAI_RESPONSES {
        // 严格下行响应头白名单（零黑名单、零前缀通配）。
        for (name, value) in resp.headers() {
            if gw_core::openai::is_allowed_downstream_responses_header(name.as_str()) {
                builder = builder.header(name, value);
            }
        }
    }
    let body = axum::body::Body::from_stream(resp.bytes_stream());
    builder
        .body(body)
        .unwrap_or_else(|_| (StatusCode::INTERNAL_SERVER_ERROR, "构造响应失败").into_response())
}

/// router 侧「服务不可用」的**按线缆**响应体。
///
/// 旧实现一律回纯文本 [`CLIENT_UNAVAILABLE`]。对 Anthropic 客户端这是既有行为(不动),
/// 但 OpenAI SDK / NewAPI 会按 `{"error":{...}}` schema 解码 —— 拿到纯文本就只能报
/// 一个「无法解析上游响应」,把「池子暂时没号」这个明确原因彻底盖掉
/// (对抗评审 Minimalist#4)。文案仍是同一句中性话,不泄露分组名/账号池形态。
/// 各入口的入站体积上限(用于 413 文案)。
#[derive(Clone, Copy)]
struct BodyLimits {
    general: usize,
    responses: usize,
}

/// 把框架层的 413(axum `DefaultBodyLimit` 拒绝时回的是纯文本)换成各线缆的标准错误 JSON,
/// 文案说明大小、上限和怎么办。NewAPI 解析不了纯文本,只会给用户看
/// 「bad response status code 413」(2026-11-20 yapi 用户撞上)。worker 回的 413 若不是 JSON 也一并换。
async fn friendly_payload_too_large(
    State(limits): State<BodyLimits>,
    req: axum::extract::Request,
    next: axum::middleware::Next,
) -> axum::response::Response {
    let path = req.uri().path().to_owned();
    let declared = req
        .headers()
        .get(axum::http::header::CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.trim().parse::<u64>().ok());
    let resp = next.run(req).await;
    if resp.status() != StatusCode::PAYLOAD_TOO_LARGE {
        return resp;
    }
    let is_json = resp
        .headers()
        .get(axum::http::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.contains("json"));
    if is_json || !path.starts_with("/v1/") {
        return resp;
    }
    let limit = if path == PATH_OPENAI_RESPONSES { limits.responses } else { limits.general };
    payload_too_large_response(&path, limit, declared)
}

fn payload_too_large_response(path: &str, limit: usize, declared: Option<u64>) -> axum::response::Response {
    let message = crate::payload_too_large_message(limit, declared);
    let code = StatusCode::PAYLOAD_TOO_LARGE;
    if path.starts_with(PATH_MESSAGES) {
        // Anthropic 官方 413 的错误类型就是 request_too_large。
        let body = serde_json::json!({
            "type": "error",
            "error": {"type": "request_too_large", "message": message}
        });
        return (code, Json(body)).into_response();
    }
    (
        code,
        Json(gw_core::openai::openai_error_body(code.as_u16(), &message, None, Some("request_too_large"))),
    )
        .into_response()
}

fn wire_unavailable(path: &str, code: StatusCode) -> axum::response::Response {
    if path == PATH_MESSAGES {
        // Anthropic 路径**逐字节**保持旧行为(纯文本)。
        return (code, CLIENT_UNAVAILABLE).into_response();
    }
    (
        code,
        Json(gw_core::openai::openai_error_body(
            code.as_u16(),
            CLIENT_UNAVAILABLE,
            None,
            None,
        )),
    )
        .into_response()
}

/// 「无此协议入口」的故障转移:在同组里挑一个**还没试过**的 worker。
///
/// 与 [`failover_target`] 的区别是它按 `tried` 列表排除多个实例(那个只排除一个),
/// 因为 mixed-family 分组里可能连着撞好几个不支持的 worker。同样会丢弃指向被排除实例的
/// 会话亲和 —— 不丢的话这条会话会一直被钉在 404 的 worker 上。
fn capability_failover(
    st: &RouterState,
    session_id: Option<&str>,
    group: &str,
    tried: &[u32],
) -> Option<WorkerTarget> {
    let owners = owners_for(st, group);
    let candidates: Vec<WorkerTarget> = st
        .workers
        .iter()
        .filter(|w| owners.iter().any(|o| o == &w.account_group) && !tried.contains(&w.instance))
        .cloned()
        .collect();
    // ⚠️ 键必须走 [`affinity_key`](`group + NUL + sid`)。第一版这里用了**裸 sid**:
    // 于是既没删掉那条指向 404 worker 的真条目、又插了一条没人会查的幽灵条目 ——
    // 会话下一轮照样打到 404 的 worker 上,故障转移形同虚设(对抗评审 Skeptic#5)。
    //
    // 删+插在**同一把锁**内完成:分两次加锁会让并发请求在中间插进来互相覆盖。
    let mut aff = st.affinity.lock();
    if let Some(sid) = session_id {
        aff.entries.remove(&affinity_key(group, sid));
    }
    // 与 `failover_target` 同口径按活跃负载选,而不是取候选表第一个 ——
    // 取第一个会让同组所有会话在同一个 worker 上堆起来。
    let chosen = least_loaded_locked(&candidates, &aff.entries)?;
    if let Some(sid) = session_id {
        aff.entries.insert(
            affinity_key(group, sid),
            AffinityEntry {
                instance: chosen.instance,
                last_seen: Instant::now(),
            },
        );
    }
    Some(chosen)
}

/// 转发失败后的故障转移:丢弃指向故障实例的会话亲和,在**同组的其余** worker 里按
/// 活跃负载重选并重钉亲和。故障转移**不得跨组**(否则把 DARIO 请求转到 G0 worker)。
/// 同组无其他 worker 可选时返回 None(调用方 502)。
fn failover_target(
    st: &RouterState,
    session_id: Option<&str>,
    group: &str,
    failed_instance: u32,
) -> Option<WorkerTarget> {
    let owners = owners_for(st, group);
    let candidates: Vec<WorkerTarget> = st
        .workers
        .iter()
        .filter(|w| {
            owners.iter().any(|o| o == &w.account_group) && w.instance != failed_instance
        })
        .cloned()
        .collect();
    let mut aff = st.affinity.lock();
    if let Some(sid) = session_id {
        let key = affinity_key(group, sid);
        if aff.entries.get(&key).map(|e| e.instance) == Some(failed_instance) {
            aff.entries.remove(&key);
        }
    }
    let chosen = least_loaded_locked(&candidates, &aff.entries)?;
    if let Some(sid) = session_id {
        aff.entries.insert(
            affinity_key(group, sid),
            AffinityEntry {
                instance: chosen.instance,
                last_seen: Instant::now(),
            },
        );
    }
    Some(chosen)
}

/// 鉴权结果(通过时)。`key_id`/`group` 为 `None` 表示 store=None 的 P0 降级放行
/// (无归属、无分组,路由回落到 router 主组)。
struct Authed {
    /// 客户 key(用量归属;X-Gw-Client-Key 透传给 worker)。
    key_id: Option<String>,
    /// 客户 key 所属分组(路由派发依据;'' = 未分组 → 回落主组)。
    /// worker 据此取成员视图 —— 每请求现读 DB,admin 改成员边下一个请求即生效。
    group: Option<String>,
}

/// 鉴权(forward / forward_models / count_tokens 共用)。
/// `Ok(Authed{..})`=通过(降级放行时字段为 None);`Err(resp)`=拒绝(401/429/500)。
async fn authorize(
    st: &RouterState,
    headers: &HeaderMap,
) -> Result<Authed, axum::response::Response> {
    let Some(store) = st.store.as_ref() else {
        // P0:无控制面库,放行且无归属/无分组(路由用 default_group)。
        return Ok(Authed { key_id: None, group: None });
    };
    match extract_bearer(headers) {
        Some(k) => match store.authenticate(&k).await {
            Ok(Some(auth)) if auth.disabled => Err(unauthorized("API key 已禁用")),
            // 限额用尽:429(语义对齐 rate limit 家族,客户端可识别;admin 提额或
            // 重置 used 后立即恢复——逐请求查库,无缓存)。
            Ok(Some(auth)) if auth.over_quota => Err((
                StatusCode::TOO_MANY_REQUESTS,
                Json(serde_json::json!({"type":"error","error":{
                    "type":"rate_limit_error","message":"API key 限额已用尽,请联系管理员"}})),
            )
                .into_response()),
            Ok(Some(auth)) => Ok(Authed {
                key_id: Some(auth.key_id),
                group: Some(auth.group_name),
            }),
            Ok(None) => Err(unauthorized("无效 API key")),
            Err(e) => {
                tracing::error!("鉴权查询失败: {e}");
                Err((StatusCode::INTERNAL_SERVER_ERROR, "鉴权失败").into_response())
            }
        },
        None => Err(unauthorized("缺少 API key(x-api-key 或 Authorization: Bearer)")),
    }
}

/// `GET /v1/models` —— 模型目录与会话无关,鉴权后转发到**本 key 分组**内最空的 worker。
///
/// 按组路由(B)后:不同分组对应不同 provider 家族(G0/kiro、DARIO/dario),目录因
/// provider 而异。这里按 key 的分组选该组代表 worker,避免 dario 客户拿到 kiro 目录
/// (反之亦然)。组内多 worker 时取最空者(同组同 provider,目录一致)。
async fn forward_models(
    State(st): State<Arc<RouterState>>,
    headers: HeaderMap,
) -> axum::response::Response {
    let authed = match authorize(&st, &headers).await {
        Ok(a) => a,
        Err(resp) => return resp,
    };
    // 这里同样要按成员归属选 worker:漏了就会让某个分组的 key 探测 /v1/models 拿 503,
    // NewAPI / Claude Code 会直接把整条渠道判为不可用。
    let group = resolve_group(authed.group.as_deref(), &st.default_group);
    // 无 session:在该组子集内取最空 worker(无亲和记忆)。
    let Some(target) = pick_worker(&st, None, group) else {
        tracing::warn!(group, "models 命中无可用 worker 的分组,拒绝");
        return (StatusCode::SERVICE_UNAVAILABLE, CLIENT_UNAVAILABLE).into_response();
    };
    let url = format!("{}/v1/models", target.base_url);
    match st.http.get(&url).timeout(Duration::from_secs(10)).send().await {
        Ok(resp) => {
            let status = resp.status();
            let mut builder = axum::response::Response::builder().status(status);
            if let Some(ct) = resp.headers().get(reqwest::header::CONTENT_TYPE) {
                builder = builder.header(axum::http::header::CONTENT_TYPE, ct);
            }
            let body = axum::body::Body::from_stream(resp.bytes_stream());
            builder.body(body).unwrap_or_else(|_| {
                (StatusCode::INTERNAL_SERVER_ERROR, "构造响应失败").into_response()
            })
        }
        Err(e) => {
            tracing::error!(instance = target.instance, "转发 models 到 worker 失败: {e}");
            (StatusCode::BAD_GATEWAY, CLIENT_UNAVAILABLE).into_response()
        }
    }
}

/// 选 worker:在 `group` 对应的 worker 子集内,命中亲和则复用,否则选活跃负载最低者
/// 并记亲和。子集为空(该组无 worker)返回 None,调用方据此 503(不跨组错路由)。
fn pick_worker(st: &RouterState, session_id: Option<&str>, group: &str) -> Option<WorkerTarget> {
    pick_worker_at(st, session_id, group, Instant::now())
}

/// `now` 注入便于测试过期语义(Instant 无法伪造,只能向前偏移)。
fn pick_worker_at(
    st: &RouterState,
    session_id: Option<&str>,
    group: &str,
    now: Instant,
) -> Option<WorkerTarget> {
    // 先把候选缩到本组子集:亲和复用与负载均衡都只在组内进行。
    let owners = owners_for(st, group);
    let subset: Vec<WorkerTarget> = st
        .workers
        .iter()
        .filter(|w| owners.iter().any(|o| o == &w.account_group))
        .cloned()
        .collect();
    if subset.is_empty() {
        return None; // 该分组无对应 worker。
    }

    let mut aff = st.affinity.lock();
    aff.cleanup_if_due(now);

    if let Some(sid) = session_id {
        let key = affinity_key(group, sid);
        if let Some(entry) = aff.entries.get_mut(&key) {
            // 命中路径 O(1) 精确判过期:全表清理是节流的,不能依赖它兜底。
            if now.duration_since(entry.last_seen) < AFFINITY_TTL {
                let instance = entry.instance;
                // 键已含组,pin 天然属本组;仍校验 pin 落在子集内,兜底拓扑变更
                // (worker 被移除)指向已不存在的 instance → 丢弃重选。
                if let Some(w) = subset.iter().find(|w| w.instance == instance) {
                    entry.last_seen = now;
                    return Some(w.clone());
                }
            }
            // 已过期、或 pin 指向已不存在的 worker:丢弃,走组内重选。
            aff.entries.remove(&key);
        }
        // 未命中:组内选最空 worker,记亲和(插入即计入活跃负载)。
        let chosen = least_loaded_locked(&subset, &aff.entries)?;
        aff.entries.insert(
            key,
            AffinityEntry {
                instance: chosen.instance,
                last_seen: now,
            },
        );
        return Some(chosen);
    }

    // 无 session_id:仍在组内选最空 worker(无亲和记忆,不计负载)。
    least_loaded_locked(&subset, &aff.entries)
}

/// 活跃负载 = 亲和表里钉在该 worker 上的未过期 session 数。
/// (此前用只增不减的累计计数:会话过期后负载不回落,空闲 worker 拿不到新会话。)
/// `workers` 已是按组过滤后的子集;`aff` 含全组 session,但只对子集 instance 取计数,
/// 别组 session 的 instance 不在子集中,天然被忽略(组内负载相互独立)。
fn least_loaded_locked(
    workers: &[WorkerTarget],
    aff: &HashMap<String, AffinityEntry>,
) -> Option<WorkerTarget> {
    let mut counts: HashMap<u32, u64> = HashMap::new();
    for e in aff.values() {
        *counts.entry(e.instance).or_insert(0) += 1;
    }
    workers
        .iter()
        .min_by_key(|w| counts.get(&w.instance).copied().unwrap_or(0))
        .cloned()
}

/// 从 Anthropic body 提 session_id 作为 worker 亲和键。
///
/// 优先 `metadata.user_id` 里的显式 session_id;缺失时(Claude Code 等常不传)回退到
/// **与 worker 选号同源**的 conversationId 派生(v2:system 锚点 + 首条有效 user)。这样
/// router(选 worker)和 worker(选组内账号)、cache_sim(命中估算)三处用**同一会话键**,
/// 同会话稳定钉同 worker→同账号→缓存热(审查 #131①:统一身份链)。仍提不到才 None(轮转)。
/// 从请求体派生会话键。**按路径分派,不靠试解析猜协议。**
///
/// 为什么不能试解析:ChatCompletions 的 `messages`(role + content)在结构上与
/// Anthropic Messages 兼容,带 `max_tokens` 时 `affinity_key_from_body` 会**解析成功**,
/// 于是 OpenAI 专用的锚根本轮不到执行 —— 走哪条路取决于客户端恰好带了哪些字段,
/// 这种「靠形状猜协议」的行为在客户端换个 SDK 时就会静默改变(对抗评审 Architect#7)。
/// 路径是权威的:router 自己就是按路径挂的 handler。
fn parse_session_id_with_headers(
    headers: &HeaderMap,
    body: &Bytes,
    path: &str,
) -> Option<String> {
    if path == PATH_OPENAI_RESPONSES {
        if let Some(session) = headers
            .get("session-id")
            .or_else(|| headers.get("session_id"))
            .and_then(|value| value.to_str().ok())
            .map(str::trim)
            .filter(|value| !value.is_empty())
        {
            return Some(session.to_owned());
        }
        if let Ok(value) = serde_json::from_slice::<serde_json::Value>(body) {
            if let Some(key) = value
                .get("prompt_cache_key")
                .and_then(serde_json::Value::as_str)
                .map(str::trim)
                .filter(|value| !value.is_empty())
            {
                return Some(key.to_owned());
            }
        }
    }
    parse_session_id(body, path)
}

fn parse_session_id(body: &Bytes, path: &str) -> Option<String> {
    let v: serde_json::Value = serde_json::from_slice(body).ok()?;
    if path != PATH_MESSAGES {
        // OpenAI 线缆:只作用于 router 的 **session→worker** 亲和。worker 侧的
        // **账号**亲和是在协议转换之后由 `Provider::affinity_key` 从 Anthropic body
        // 派生的,与这里无关 —— 两层各管一件事,不必共享同一个键。
        return gw_core::openai::session_hint(&v);
    }
    if let Some(user_id) = v.get("metadata").and_then(|m| m.get("user_id")).and_then(|u| u.as_str()) {
        if let Some(sid) = extract_session_from_metadata(user_id) {
            return Some(sid);
        }
    }
    // 回退:Kiro conversationId 派生(与 worker 亲和键同源)。
    gw_kiro::converter::affinity_key_from_body(&v)
}

/// 提取客户端 API key。**两种鉴权头都认**:
/// 1. `x-api-key: <key>` —— **Anthropic 标准头**(真 Anthropic API 用它)。NewAPI 的
///    Claude/Anthropic 渠道、Anthropic SDK、Claude Code 指到本网关都发这个;旧版只认
///    `Authorization` → 这些客户端一律 401,上游(如 NewAPI)再包装成 500。
/// 2. `Authorization: Bearer <key>`(或直接把 key 放进 Authorization)—— OpenAI 风格。
///
/// 两者都在时优先 `x-api-key`(本网关对外是 Anthropic 线缆)。空白值跳过、回退下一种。
fn extract_bearer(headers: &HeaderMap) -> Option<String> {
    if let Some(k) = headers.get("x-api-key").and_then(|v| v.to_str().ok()) {
        let k = k.trim();
        if !k.is_empty() {
            return Some(k.to_string());
        }
    }
    let raw = headers
        .get(axum::http::header::AUTHORIZATION)?
        .to_str()
        .ok()?
        .trim();
    let key = raw
        .strip_prefix("Bearer ")
        .or_else(|| raw.strip_prefix("bearer "))
        .unwrap_or(raw) // 兼容把 key 直接放进 Authorization(无 Bearer 前缀)。
        .trim();
    (!key.is_empty()).then(|| key.to_string())
}

fn unauthorized(msg: &str) -> axum::response::Response {
    (
        StatusCode::UNAUTHORIZED,
        Json(serde_json::json!({"type":"error","error":{"type":"authentication_error","message": msg}})),
    )
        .into_response()
}

/// `--features embed-ui`:admin SPA 资源内嵌进二进制(单文件部署)。
/// rust-embed 语义:release 编译期嵌入;debug 仍从磁盘实时读(改前端无需重编译)。
#[cfg(feature = "embed-ui")]
mod embedded_ui {
    use axum::http::{header, StatusCode, Uri};
    use axum::response::IntoResponse;

    #[derive(rust_embed::RustEmbed)]
    #[folder = "../../admin-ui/dist"]
    struct AdminAssets;

    /// nest_service 已剥掉 /admin 前缀;空路径(GET /admin)落到 index.html。
    fn asset_key(uri_path: &str) -> &str {
        let p = uri_path.trim_start_matches('/');
        if p.is_empty() {
            "index.html"
        } else {
            p
        }
    }

    /// vite 产物文件名带内容哈希 → assets/ 下永久缓存;index.html 等必须每次再验证,
    /// 否则发布新版后浏览器拿旧 index 引用已不存在的旧哈希资源。
    fn cache_control(path: &str) -> &'static str {
        if path.starts_with("assets/") {
            "public, max-age=31536000, immutable"
        } else {
            "no-cache"
        }
    }

    pub async fn serve(uri: Uri) -> axum::response::Response {
        let path = asset_key(uri.path());
        match AdminAssets::get(path) {
            Some(f) => asset_response(path, f),
            // SPA 客户端路由(/admin/usage 等)兜底:回 index.html 保持 200。
            None => match AdminAssets::get("index.html") {
                Some(f) => asset_response("index.html", f),
                None => (
                    StatusCode::NOT_FOUND,
                    "admin UI 资源缺失:构建二进制前未执行 `bun run build`",
                )
                    .into_response(),
            },
        }
    }

    fn asset_response(path: &str, file: rust_embed::EmbeddedFile) -> axum::response::Response {
        let mime = mime_guess::from_path(path).first_or_octet_stream();
        let body = match file.data {
            std::borrow::Cow::Borrowed(b) => axum::body::Body::from(b),
            std::borrow::Cow::Owned(v) => axum::body::Body::from(v),
        };
        (
            [
                (header::CONTENT_TYPE, mime.as_ref()),
                (header::CACHE_CONTROL, cache_control(path)),
            ],
            body,
        )
            .into_response()
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn asset_key_normalizes_paths() {
            assert_eq!(asset_key("/"), "index.html");
            assert_eq!(asset_key(""), "index.html");
            assert_eq!(asset_key("/assets/index-abc123.js"), "assets/index-abc123.js");
            assert_eq!(asset_key("/usage"), "usage"); // 未知路径由 serve 兜底回 index.html
        }

        #[test]
        fn hashed_assets_cache_forever_index_revalidates() {
            assert_eq!(
                cache_control("assets/index-abc123.js"),
                "public, max-age=31536000, immutable"
            );
            assert_eq!(cache_control("index.html"), "no-cache");
            assert_eq!(cache_control("favicon.svg"), "no-cache");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 真正读完 POST 再按指定方式回应，覆盖 HTTP 送达事实而非只测错误分类。
    struct ReplayWorker {
        url: String,
        calls: Arc<std::sync::atomic::AtomicUsize>,
        request: Arc<Mutex<Vec<u8>>>,
        task: tokio::task::JoinHandle<()>,
    }

    impl Drop for ReplayWorker {
        fn drop(&mut self) { self.task.abort(); }
    }

    impl ReplayWorker {
        async fn start(response: &'static [u8]) -> Self {
            use tokio::io::{AsyncReadExt, AsyncWriteExt};
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let url = format!("http://{}", listener.local_addr().unwrap());
            let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let count = calls.clone();
            let request = Arc::new(Mutex::new(Vec::new()));
            let captured = request.clone();
            let task = tokio::spawn(async move {
                while let Ok((mut socket, _)) = listener.accept().await {
                    let mut data = Vec::new();
                    let mut chunk = [0; 4096];
                    loop {
                        let n = socket.read(&mut chunk).await.unwrap();
                        if n == 0 { break; }
                        data.extend_from_slice(&chunk[..n]);
                        assert!(data.len() < 64 * 1024);
                        if let Some(end) = data.windows(4).position(|w| w == b"\r\n\r\n") {
                            let headers = String::from_utf8_lossy(&data[..end]).to_ascii_lowercase();
                            let len: usize = headers.lines()
                                .find_map(|l| l.strip_prefix("content-length:"))
                                .unwrap().trim().parse().unwrap();
                            if data.len() >= end + 4 + len { break; }
                        }
                    }
                    count.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    *captured.lock() = data;
                    socket.write_all(response).await.unwrap();
                    socket.shutdown().await.unwrap();
                }
            });
            Self { url, calls, request, task }
        }

        fn count(&self) -> usize { self.calls.load(std::sync::atomic::Ordering::SeqCst) }
        fn request_text(&self) -> String { String::from_utf8_lossy(&self.request.lock()).into_owned() }
    }

    const REPLAY_OK: &[u8] = b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}";

    #[test]
    fn responses_affinity_prefers_session_header_then_prompt_cache_key() {
        let body = Bytes::from(
            serde_json::json!({"model":"m","prompt_cache_key":"cache-key","input":"hello"})
                .to_string(),
        );
        let headers = hdr(&[("session-id", "session-header")]);
        assert_eq!(
            parse_session_id_with_headers(&headers, &body, PATH_OPENAI_RESPONSES).as_deref(),
            Some("session-header")
        );
        assert_eq!(
            parse_session_id_with_headers(&HeaderMap::new(), &body, PATH_OPENAI_RESPONSES)
                .as_deref(),
            Some("cache-key")
        );
        assert!(parse_session_id_with_headers(
            &HeaderMap::new(),
            &Bytes::from(r#"{"model":"m","input":"hello"}"#),
            PATH_OPENAI_RESPONSES,
        )
        .is_some());
    }

    #[tokio::test]
    async fn responses_forwards_native_headers_and_returns_response_headers() {
        let worker = ReplayWorker::start(
            b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nx-codex-plan-type: plus\r\nx-codex-request-id: unknown-must-drop\r\nx-codex-turn-state: secret-turn-state\r\nx-request-id: request-id\r\nopenai-processing-ms: 12\r\nopenai-unknown: must-drop\r\nx-secret: no\r\nConnection: close\r\n\r\n",
        )
        .await;
        let mut state = mk_state(1);
        state.workers[0].base_url = worker.url.clone();
        let body = Bytes::from(r#"{"model":"gpt-test","input":[]}"#);
        let headers = hdr(&[
            ("session_id", "session"),
            ("thread-id", "thread"),
            ("x-client-request-id", "client-request"),
            ("x-codex-window-id", "win-1"),
            ("x-codex-test", "unknown-must-drop"),
            ("x-codex-turn-state", "client-turn-state-must-drop"),
            ("x-oai-attestation", "attestation-must-drop"),
            ("x-openai-subagent", "review"),
            ("x-openai-internal-codex-responses-lite", "1"),
            ("originator", "codex_cli_rs"),
            ("version", "0.177.3"),
            ("user-agent", "codex-test"),
            ("openai-beta", "responses=v1"),
            ("accept", "text/event-stream"),
            ("content-encoding", "identity"),
            ("authorization", "must-not-forward"),
        ]);
        let response = forward_to(
            Arc::new(state),
            headers,
            body.clone(),
            PATH_OPENAI_RESPONSES,
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.headers()["x-codex-plan-type"], "plus");
        assert!(!response.headers().contains_key("x-codex-request-id"));
        assert!(!response.headers().contains_key("x-codex-turn-state"));
        assert_eq!(response.headers()["x-request-id"], "request-id");
        assert_eq!(response.headers()["openai-processing-ms"], "12");
        assert!(!response.headers().contains_key("openai-unknown"));
        assert!(!response.headers().contains_key("x-secret"));
        let sent = worker.request_text().to_ascii_lowercase();
        for expected in [
            "session-id: session",
            "thread-id: thread",
            "x-client-request-id: client-request",
            "x-codex-window-id: win-1",
            "x-openai-subagent: review",
            "x-openai-internal-codex-responses-lite: 1",
            "originator: codex_cli_rs",
            "version: 0.177.3",
            "user-agent: codex-test",
            "openai-beta: responses=v1",
            "accept: text/event-stream",
            "content-encoding: identity",
        ] {
            assert!(sent.contains(expected), "缺少请求头 {expected}: {sent}");
        }
        assert!(!sent.contains("authorization:"));
        assert!(!sent.contains("x-oai-attestation:"));
        assert!(!sent.contains("x-codex-turn-state:"));
        assert!(!sent.contains("x-codex-test:"));
        assert!(sent.ends_with(&String::from_utf8_lossy(&body).to_ascii_lowercase()));
    }

    /// 终端用户头:三个端点都转给 worker;不合规的值不转。
    #[tokio::test]
    async fn end_user_header_is_forwarded_on_every_endpoint() {
        for path in [PATH_MESSAGES, PATH_OPENAI_CHAT, PATH_OPENAI_RESPONSES] {
            for (value, forwarded) in [("yapi:u123", true), ("bad value!", false)] {
                let worker = ReplayWorker::start(REPLAY_OK).await;
                let mut state = mk_state(1);
                state.workers[0].base_url = worker.url.clone();
                let body = Bytes::from(serde_json::json!({"model": "m", "max_tokens": 8,
                    "messages": [{"role": "user", "content": "hi"}], "input": "hi"}).to_string());
                let headers = hdr(&[(END_USER_HEADER, value)]);
                let response = forward_to(Arc::new(state), headers, body, path).await;
                assert_eq!(response.status(), StatusCode::OK, "{path}");
                let sent = worker.request_text().to_ascii_lowercase();
                assert_eq!(
                    sent.contains(&format!("{END_USER_HEADER}: {value}")),
                    forwarded,
                    "{path} {value:?}: {sent}"
                );
                if !forwarded {
                    assert!(!sent.contains(END_USER_HEADER), "{path}: 不合规的值一个字节都不转");
                }
            }
        }
    }

    async fn replay_probe(path: &'static str, response: &'static [u8], may_retry: bool, body_error: bool) {
        let a = ReplayWorker::start(response).await;
        let b = ReplayWorker::start(REPLAY_OK).await;
        let other = ReplayWorker::start(REPLAY_OK).await;
        let mut state = mk_state_grouped(vec![(0, "G0".into()), (1, "G0".into()), (2, "OTHER".into())]);
        state.http = worker_client().unwrap();
        for (w, fake) in state.workers.iter_mut().zip([&a, &b, &other]) {
            w.base_url = fake.url.clone();
        }
        let body = Bytes::from(serde_json::json!({"model":"test", "max_tokens":10,
            "messages":[{"role":"user","content":"probe"}], "input":"probe"}).to_string());
        let sid = parse_session_id(&body, path).unwrap();
        state.affinity.lock().entries.insert(affinity_key("G0", &sid),
            AffinityEntry { instance: 0, last_seen: Instant::now() });
        let state = Arc::new(state);
        let result = tokio::time::timeout(Duration::from_secs(5),
            forward_to(state.clone(), HeaderMap::new(), body, path)).await.unwrap();
        let status = result.status();
        assert!(!result.headers().contains_key("x-gw-endpoint-unavailable"));
        let collected = axum::body::to_bytes(result.into_body(), 4096).await;
        assert_eq!(collected.is_err(), body_error);
        assert_eq!(a.count(), 1);
        assert_eq!(b.count(), usize::from(may_retry), "{path}: 送达未知不得重放");
        assert_eq!(other.count(), 0, "不得跨组");
        assert_eq!(state.affinity.lock().entries[&affinity_key("G0", &sid)].instance,
            u32::from(may_retry), "未知送达必须保留亲和");
        if may_retry { assert_eq!(status, StatusCode::OK); }
    }

    #[tokio::test]
    async fn replay_unknown_delivery_does_not_replay_any_wire() {
        for path in [PATH_MESSAGES, PATH_OPENAI_CHAT, PATH_OPENAI_RESPONSES] {
            replay_probe(path, b"", false, false).await;
        }
    }

    #[tokio::test]
    async fn replay_body_disconnect_keeps_existing_no_retry_behavior() {
        for path in [PATH_MESSAGES, PATH_OPENAI_CHAT, PATH_OPENAI_RESPONSES] {
            replay_probe(path, b"HTTP/1.1 200 OK\r\nContent-Length: 100\r\nConnection: close\r\n\r\nx", false, true).await;
        }
    }

    #[tokio::test]
    async fn replay_unmarked_404_is_not_capability_evidence() {
        for path in [PATH_MESSAGES, PATH_OPENAI_CHAT, PATH_OPENAI_RESPONSES] {
            replay_probe(path, b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n", false, false).await;
        }
    }

    #[tokio::test]
    async fn replay_redirect_is_not_followed_or_retried() {
        for path in [PATH_MESSAGES, PATH_OPENAI_CHAT, PATH_OPENAI_RESPONSES] {
            replay_probe(path, b"HTTP/1.1 307 Temporary Redirect\r\nLocation: http://127.0.0.1:1/\r\nContent-Length: 0\r\nConnection: close\r\n\r\n", false, false).await;
        }
    }

    #[tokio::test]
    async fn replay_connect_refused_only_tries_same_group() {
        for path in [PATH_MESSAGES, PATH_OPENAI_CHAT, PATH_OPENAI_RESPONSES] {
            for same_group in [true, false] {
                let dead = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
                let dead_url = format!("http://{}", dead.local_addr().unwrap());
                let b = ReplayWorker::start(REPLAY_OK).await;
                let mut state = mk_state_grouped(vec![(0, "G0".into()),
                    (1, if same_group { "G0" } else { "OTHER" }.into())]);
                state.workers[0].base_url = dead_url;
                state.workers[1].base_url = b.url.clone();
                drop(dead);
                let body = Bytes::from(serde_json::json!({"model":"test", "max_tokens":10,
                    "messages":[{"role":"user","content":"probe"}],"input":"probe"}).to_string());
                let response = tokio::time::timeout(Duration::from_secs(5),
                    forward_to(Arc::new(state), HeaderMap::new(), body, path)).await.unwrap();
                assert_eq!(response.status(), if same_group { StatusCode::OK } else { StatusCode::BAD_GATEWAY });
                assert_eq!(b.count(), usize::from(same_group));
            }
        }
    }

    #[tokio::test]
    async fn replay_explicit_missing_endpoint_can_try_same_group() {
        // 含 Kilo 等纯原生 `/v1/responses` 通道在内：worker 仅在本地明确拒接未开放入口时返回
        // `404 + x-gw-endpoint-unavailable: 1`（绝未触达上游），三端均可安全在同组内能力转移。
        let response = b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nx-gw-endpoint-unavailable: 1\r\nConnection: close\r\n\r\n";
        for path in [PATH_MESSAGES, PATH_OPENAI_CHAT, PATH_OPENAI_RESPONSES] {
            replay_probe(path, response, true, false).await;
        }
    }

    fn hdr(pairs: &[(&str, &str)]) -> HeaderMap {
        let mut h = HeaderMap::new();
        for (k, v) in pairs {
            h.insert(
                axum::http::HeaderName::from_bytes(k.as_bytes()).unwrap(),
                v.parse().unwrap(),
            );
        }
        h
    }

    /// 公网 `/health` 只回存活。
    ///
    /// 它此前无鉴权吐 65 KB:`provider: kiro`、分组名(= 价格档)、出口 IP,以及 220 个
    /// 账号 ID(真实邮箱)+ 配额/优先级。报错文案脱敏得再干净,这一条 `curl` 就全抖出去了。
    #[tokio::test]
    async fn public_health_exposes_nothing_but_liveness() {
        let resp = health().await.into_response();
        let bytes = axum::body::to_bytes(resp.into_body(), 64 * 1024).await.unwrap();
        let s = String::from_utf8(bytes.to_vec()).unwrap();
        for fp in ["kiro", "provider", "accounts", "egress", "group", "instance", "@"] {
            assert!(!s.contains(fp), "公网 /health 泄露 `{fp}`: {s}");
        }
        // 反向:探针要的是"活着"这一个信号,不能连它也删了(监控会误判宕机)。
        let v: serde_json::Value = serde_json::from_str(&s).unwrap();
        assert_eq!(v["status"], "ok");
    }

    /// OpenAI 形状的请求体也要能派生会话,否则同一会话会在同组 worker 之间弹,
    /// 把下游的账号亲和整个打散(那层才是保上游 prefix cache 的)。
    #[test]
    fn openai_请求体也能派生会话_且同会话稳定() {
        let chat = |q1: &str| {
            Bytes::from(
                serde_json::json!({
                    "model": "grok-4.5",
                    "messages": [
                        {"role": "system", "content": "S"},
                        {"role": "user", "content": q1},
                        {"role": "assistant", "content": "A1"},
                        {"role": "user", "content": "Q2"},
                    ]
                })
                .to_string(),
            )
        };
        let a = parse_session_id(&chat("Q1"), PATH_OPENAI_CHAT).expect("OpenAI body 必须能派生会话");
        // 同一会话再追一轮:锚(system + 前两条 user)没变 → 派生结果必须一样。
        let longer = Bytes::from(
            serde_json::json!({
                "model": "grok-4.5",
                "messages": [
                    {"role": "system", "content": "S"},
                    {"role": "user", "content": "Q1"},
                    {"role": "assistant", "content": "A1"},
                    {"role": "user", "content": "Q2"},
                    {"role": "assistant", "content": "A2"},
                    {"role": "user", "content": "Q3"},
                ]
            })
            .to_string(),
        );
        assert_eq!(a, parse_session_id(&longer, PATH_OPENAI_CHAT).unwrap());
        // 换个会话(换开场问题)就该换 worker 候选。
        assert_ne!(a, parse_session_id(&chat("另一个开场"), PATH_OPENAI_CHAT).unwrap());
        // Anthropic 路径**不走** OpenAI 锚:同一份 body 走两条路径不该得到同一个键。
        // (走 Anthropic 路径时它要么被 kiro 派生成另一个键、要么根本解析不出来 ——
        // 取决于客户端恰好带了哪些可选字段,这种脆弱性正是「按路径分派」要消掉的。)
        assert_ne!(
            Some(a.clone()),
            parse_session_id(&chat("Q1"), PATH_MESSAGES),
            "协议判定必须看路径,不能靠试解析请求体"
        );

        // Responses 形状同理。
        let resp_body = Bytes::from(
            serde_json::json!({"model":"m","instructions":"I","input":"hello"}).to_string(),
        );
        assert!(parse_session_id(&resp_body, PATH_OPENAI_RESPONSES).is_some());
    }

    /// Anthropic 请求体的派生路径**没变**:仍优先 metadata.user_id,其次 kiro 派生。
    #[test]
    fn anthropic_请求体仍走原来的两条派生路径() {
        let with_meta = Bytes::from(
            serde_json::json!({
                "model":"m","messages":[{"role":"user","content":"hi"}],
                "metadata": {"user_id": "user_abc_session_deadbeef"}
            })
            .to_string(),
        );
        let sid = parse_session_id(&with_meta, PATH_MESSAGES).unwrap();
        assert_eq!(
            sid, "session_deadbeef",
            "metadata.user_id 优先级最高,不能被新回退顶掉"
        );
    }

    #[test]
    fn extract_bearer_accepts_x_api_key_and_authorization() {
        // Anthropic 标准头(NewAPI Claude 渠道 / Anthropic SDK / Claude Code 都发这个)。
        assert_eq!(
            extract_bearer(&hdr(&[("x-api-key", "sk-abc")])).as_deref(),
            Some("sk-abc")
        );
        // OpenAI 风格 Bearer。
        assert_eq!(
            extract_bearer(&hdr(&[("authorization", "Bearer sk-def")])).as_deref(),
            Some("sk-def")
        );
        // 直接把 key 放进 Authorization(无 Bearer 前缀)。
        assert_eq!(
            extract_bearer(&hdr(&[("authorization", "sk-ghi")])).as_deref(),
            Some("sk-ghi")
        );
        // 两者都在 → 优先 x-api-key(本网关对外是 Anthropic 线缆)。
        assert_eq!(
            extract_bearer(&hdr(&[("x-api-key", "sk-xak"), ("authorization", "Bearer sk-auth")]))
                .as_deref(),
            Some("sk-xak")
        );
        // 空 x-api-key 回退到 Authorization。
        assert_eq!(
            extract_bearer(&hdr(&[("x-api-key", "  "), ("authorization", "Bearer sk-fallback")]))
                .as_deref(),
            Some("sk-fallback")
        );
        // 都没有 → None。
        assert_eq!(extract_bearer(&hdr(&[("accept", "application/json")])), None);
    }

    #[test]
    fn parse_session_from_body() {
        let body = Bytes::from(
            serde_json::json!({
                "model": "m",
                "metadata": {"user_id": "{\"session_id\":\"sess-xyz\"}"}
            })
            .to_string(),
        );
        assert_eq!(parse_session_id(&body, PATH_MESSAGES), Some("sess-xyz".into()));
    }

    /// /v1/responses 单独放宽上限、413 回可读 JSON(2026-11-20 yapi 用户只看到「bad response status code 413」)。
    #[tokio::test]
    async fn responses_route_has_larger_limit_and_413_is_readable_json() {
        use axum::body::Body;
        use tower::ServiceExt;

        async fn echo_bytes(body: Bytes) -> String {
            body.len().to_string()
        }
        // 与生产同形:全局通用上限 + /v1/responses 内层放宽 + 最外层友好 413。
        let (general, responses) = (64usize, 256usize);
        let app: Router = Router::new()
            .route(PATH_MESSAGES, post(echo_bytes))
            .route(
                PATH_OPENAI_RESPONSES,
                post(echo_bytes).layer(axum::extract::DefaultBodyLimit::max(responses)),
            )
            .layer(axum::extract::DefaultBodyLimit::max(general))
            .layer(axum::middleware::from_fn_with_state(
                BodyLimits { general, responses },
                friendly_payload_too_large,
            ));
        let send = |uri: &'static str, n: usize| {
            let app = app.clone();
            async move {
                let req = axum::http::Request::builder()
                    .method("POST")
                    .uri(uri)
                    .header("content-length", n.to_string())
                    .body(Body::from("x".repeat(n)))
                    .unwrap();
                let resp = app.oneshot(req).await.unwrap();
                let status = resp.status();
                let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX).await.unwrap();
                (status, String::from_utf8_lossy(&bytes).into_owned())
            }
        };

        // /v1/responses:超过通用上限但在自己的上限内 → 放行。
        assert_eq!(send(PATH_OPENAI_RESPONSES, 200).await.0, StatusCode::OK);
        // /v1/responses 超过自己的上限 → OpenAI 形状的 JSON,带中文说明。
        let (st, body) = send(PATH_OPENAI_RESPONSES, 300).await;
        assert_eq!(st, StatusCode::PAYLOAD_TOO_LARGE);
        let v: serde_json::Value = serde_json::from_str(&body).expect("413 必须是 JSON");
        assert_eq!(v["error"]["code"], "request_too_large");
        assert!(v["error"]["message"].as_str().unwrap().contains("压缩会话"), "{body}");
        // /v1/messages 仍按通用上限 → Anthropic 形状。
        let (st, body) = send(PATH_MESSAGES, 100).await;
        assert_eq!(st, StatusCode::PAYLOAD_TOO_LARGE);
        let v: serde_json::Value = serde_json::from_str(&body).expect("413 必须是 JSON");
        assert_eq!(v["type"], "error");
        assert_eq!(v["error"]["type"], "request_too_large");
        assert_eq!(send(PATH_MESSAGES, 60).await.0, StatusCode::OK);
    }

    /// 用与生产 router/worker 同形的 layer(读 SystemConfig 的有效上限)验证 DefaultBodyLimit
    /// 机制:<=上限放行、>上限回 413。锁住"客户端大图片/PDF 不再在入口被框架闷死"的契约,
    /// 并防 axum 升级改变默认行为时悄悄回归。覆盖 `Bytes`(router 用)与 `Json`(worker 用)
    /// 两种全量缓冲提取器,以及精确边界(N 放行 / N+1 拒)。
    #[tokio::test]
    async fn default_body_limit_layer_allows_under_and_rejects_over() {
        use axum::body::Body;
        use tower::ServiceExt; // oneshot

        async fn echo_bytes(body: Bytes) -> String {
            body.len().to_string()
        }
        async fn echo_json(Json(v): Json<serde_json::Value>) -> String {
            v.to_string()
        }

        // 取小上限(64B)构造同形 layer(经 effective_max_request_body_bytes,显式值不回落)。
        let mut cfg = gw_core::config::SystemConfig::default();
        cfg.max_request_body_bytes = 64;
        let limit = cfg.effective_max_request_body_bytes();
        assert_eq!(limit, 64); // 显式值不被 0 回落覆盖。

        // Bytes(router /v1/messages 用)+ Json(worker messages 用)两条都挂同一 layer。
        let app: Router = Router::new()
            .route("/b", post(echo_bytes))
            .route("/j", post(echo_json))
            .layer(axum::extract::DefaultBodyLimit::max(limit));

        let post = |uri: &str, n: usize| {
            // /j 需合法 JSON;用一个长度可控的 JSON 字符串。
            let body = if uri == "/j" {
                let pad = "x".repeat(n.saturating_sub(9).max(1)); // {"k":"…"} 约 9 字节壳
                format!("{{\"k\":\"{pad}\"}}")
            } else {
                "x".repeat(n)
            };
            axum::http::Request::builder()
                .method("POST")
                .uri(uri)
                .header("content-type", "application/json")
                .body(Body::from(body))
                .unwrap()
        };
        let status = |app: Router, uri: &'static str, n: usize| async move {
            app.oneshot(post(uri, n)).await.unwrap().status()
        };

        // Bytes:32B 放行;精确边界 64B 放行、65B 拒;200B 拒。
        assert_eq!(status(app.clone(), "/b", 32).await, StatusCode::OK);
        assert_eq!(status(app.clone(), "/b", 64).await, StatusCode::OK);
        assert_eq!(
            status(app.clone(), "/b", 65).await,
            StatusCode::PAYLOAD_TOO_LARGE
        );
        assert_eq!(
            status(app.clone(), "/b", 200).await,
            StatusCode::PAYLOAD_TOO_LARGE
        );

        // Json:小 body 放行;超限 body 在提取阶段 413(handler 不执行)。
        assert_eq!(status(app.clone(), "/j", 20).await, StatusCode::OK);
        assert_eq!(
            status(app.clone(), "/j", 400).await,
            StatusCode::PAYLOAD_TOO_LARGE
        );
    }

    #[test]
    fn parse_session_none_when_absent() {
        let body = Bytes::from(serde_json::json!({"model": "m"}).to_string());
        assert_eq!(parse_session_id(&body, PATH_MESSAGES), None);
    }

    #[test]
    fn parse_session_falls_back_to_conversation_id() {
        // 无 metadata 但有 messages → 回退到 conversationId 派生(与 worker 亲和同源)。
        let mk = || {
            Bytes::from(
                serde_json::json!({
                    "model": "claude-opus-4-8",
                    "max_tokens": 1024,
                    "messages": [{"role": "user", "content": "hello world"}]
                })
                .to_string(),
            )
        };
        let k1 = parse_session_id(&mk(), PATH_MESSAGES);
        let k2 = parse_session_id(&mk(), PATH_MESSAGES);
        assert!(k1.is_some(), "有 messages 时应派生出会话键");
        assert_eq!(k1, k2, "同内容派生的会话键必须稳定");
    }

    /// n 个 worker,全部同一组 "G0"(覆盖原有的组内亲和/负载语义)。
    fn mk_state(n: u32) -> RouterState {
        mk_state_grouped((0..n).map(|i| (i, "G0".to_string())).collect())
    }

    /// 按 (instance, group) 列表构造,用于按组路由测试。
    fn mk_state_grouped(specs: Vec<(u32, String)>) -> RouterState {
        let default_group = specs.first().map(|(_, g)| g.clone()).unwrap_or_default();
        RouterState {
            group_owners: Mutex::new((HashMap::new(), None)),
            scope_cache: Arc::new(RouterScopeCache::new()),
            workers: specs
                .into_iter()
                .map(|(i, g)| WorkerTarget {
                    instance: i,
                    base_url: format!("http://127.0.0.1:{}", 9000 + i),
                    account_group: g,
                })
                .collect(),
            default_group,
            affinity: Mutex::new(AffinityTable::new()),
            store: None,
            http: worker_client().unwrap(),
        }
    }

    #[test]
    fn affinity_sticks_same_session_to_same_worker() {
        let st = mk_state(3);
        let first = pick_worker(&st, Some("s1"), "G0").unwrap();
        for _ in 0..5 {
            let again = pick_worker(&st, Some("s1"), "G0").unwrap();
            assert_eq!(again.instance, first.instance, "同 session 必须钉同 worker");
        }
    }

    #[test]
    fn new_sessions_spread_across_workers() {
        let st = mk_state(2);
        let a = pick_worker(&st, Some("sa"), "G0").unwrap();
        let b = pick_worker(&st, Some("sb"), "G0").unwrap();
        // 2 worker、各空,第二个新 session 应落到另一个(负载均衡)。
        assert_ne!(a.instance, b.instance);
    }

    #[test]
    fn load_recedes_when_sessions_expire() {
        let st = mk_state(2);
        let t0 = Instant::now();
        // 4 个 session 均匀铺开(2/2)。
        let placed: Vec<u32> = ["s1", "s2", "s3", "s4"]
            .iter()
            .map(|sid| pick_worker_at(&st, Some(sid), "G0", t0).unwrap().instance)
            .collect();
        let a = placed[0];
        assert_eq!(placed.iter().filter(|&&i| i == a).count(), 2, "前置:应 2/2 均铺");

        // a 上的两个 session 全部过期(模拟时间推进:只刷新另一台的 last_seen)。
        let t1 = t0 + AFFINITY_TTL + Duration::from_secs(1);
        {
            let mut aff = st.affinity.lock();
            for e in aff.entries.values_mut() {
                if e.instance != a {
                    e.last_seen = t1;
                }
            }
        }
        // 活跃负载 a=0、b=2:接下来两个新 session 都必须落到 a。
        // (旧实现累计计数不回落,第二个会被错误分到 b。)
        assert_eq!(pick_worker_at(&st, Some("n1"), "G0", t1).unwrap().instance, a);
        assert_eq!(pick_worker_at(&st, Some("n2"), "G0", t1).unwrap().instance, a);
    }

    #[test]
    fn stale_affinity_to_removed_worker_repicks() {
        let st = mk_state(2);
        let key = affinity_key("G0", "ghost");
        st.affinity.lock().entries.insert(
            key.clone(),
            AffinityEntry { instance: 99, last_seen: Instant::now() },
        );
        // 亲和指向已不存在的 worker(拓扑变更):应重选一个真实 worker 并修正亲和。
        let picked = pick_worker(&st, Some("ghost"), "G0").expect("应能重选真实 worker");
        assert!(st.workers.iter().any(|w| w.instance == picked.instance));
        assert_eq!(st.affinity.lock().entries.get(&key).unwrap().instance, picked.instance);
    }

    #[test]
    fn expired_pin_not_honored_between_cleanups() {
        let st = mk_state(2);
        let t0 = Instant::now();
        let t1 = t0 + AFFINITY_TTL + Duration::from_secs(1);
        {
            let mut aff = st.affinity.lock();
            // s1 钉在 instance 1 上但早已过期;全表清理"刚跑过"(节流未到期)。
            aff.entries
                .insert(affinity_key("G0", "s1"), AffinityEntry { instance: 1, last_seen: t0 });
            aff.last_cleanup = t1;
        }
        // 命中路径必须 O(1) 精确判过期,不依赖节流的全表清理兜底:
        // 两 worker 均无活跃负载,重选 tie 取 workers[0]=instance 0。
        let picked = pick_worker_at(&st, Some("s1"), "G0", t1).unwrap();
        assert_eq!(picked.instance, 0, "过期 pin 不得被复用");
    }

    #[test]
    fn failover_moves_session_off_dead_worker_and_repins() {
        let st = mk_state(2);
        let first = pick_worker(&st, Some("s1"), "G0").unwrap();
        let next =
            failover_target(&st, Some("s1"), "G0", first.instance).expect("双 worker 应有备选");
        assert_ne!(next.instance, first.instance, "备选必须避开故障实例");
        assert_eq!(
            st.affinity.lock().entries.get(&affinity_key("G0", "s1")).unwrap().instance,
            next.instance,
            "亲和应重钉到备选 worker"
        );
    }

    #[test]
    fn failover_none_when_no_alternative() {
        let st = mk_state(1);
        let only = pick_worker(&st, Some("x"), "G0").unwrap();
        assert!(
            failover_target(&st, Some("x"), "G0", only.instance).is_none(),
            "单 worker 无备选,只能 502"
        );
    }

    #[test]
    fn empty_group_resolves_to_default() {
        // 显式分组按原样;空/缺失回落到 router 主组(向后兼容:未分组 key 仍打 kiro)。
        assert_eq!(resolve_group(Some("DARIO"), "G0"), "DARIO");
        assert_eq!(resolve_group(Some(""), "G0"), "G0");
        assert_eq!(resolve_group(None, "G0"), "G0");
    }

    #[test]
    fn routes_to_matching_group_only() {
        // 一套入口、两组 worker:G0 key 永远落 G0 worker,DARIO key 永远落 DARIO worker。
        // (B 的核心契约:不再把 DARIO 请求静默错喂给 G0/kiro。)
        let st = mk_state_grouped(vec![(0, "G0".into()), (1, "DARIO".into())]);
        for _ in 0..5 {
            assert_eq!(pick_worker(&st, Some("g0-sess"), "G0").unwrap().instance, 0);
            assert_eq!(
                pick_worker(&st, Some("dario-sess"), "DARIO").unwrap().instance,
                1
            );
        }
    }

    #[test]
    fn unknown_group_yields_no_worker() {
        // 配了分组但无对应 worker(如 G1)→ None,调用方 503;绝不回落到别组。
        let st = mk_state_grouped(vec![(0, "G0".into()), (1, "DARIO".into())]);
        assert!(pick_worker(&st, Some("s"), "G1").is_none());
        assert!(pick_worker(&st, None, "G1").is_none(), "/v1/models 路径同样不跨组");
    }

    #[test]
    fn same_session_id_across_groups_keeps_independent_pins() {
        // 同一 session 键在两组下是独立 pin:G0 钉 instance 0、DARIO 钉 instance 1,
        // 且彼此**不驱逐**(审查共识修复:复合键 (group,sid) 杜绝跨组亲和抖动)。
        let st = mk_state_grouped(vec![(0, "G0".into()), (1, "DARIO".into())]);
        assert_eq!(pick_worker(&st, Some("shared"), "G0").unwrap().instance, 0);
        assert_eq!(pick_worker(&st, Some("shared"), "DARIO").unwrap().instance, 1);
        // 关键:DARIO 那次不得抹掉 G0 的 pin —— 再查 G0 仍稳定在 0。
        assert_eq!(pick_worker(&st, Some("shared"), "G0").unwrap().instance, 0);
        assert_eq!(pick_worker(&st, Some("shared"), "DARIO").unwrap().instance, 1);
        // 两组各自一条亲和记录,共存。
        assert_eq!(st.affinity.lock().entries.len(), 2);
    }

    #[test]
    fn failover_stays_within_group() {
        // G0 两台 + DARIO 一台:G0 故障转移只在 G0 内换,绝不跳到 DARIO。
        let st = mk_state_grouped(vec![(0, "G0".into()), (1, "G0".into()), (2, "DARIO".into())]);
        let first = pick_worker(&st, Some("s1"), "G0").unwrap();
        assert_eq!(first.account_group, "G0");
        let next = failover_target(&st, Some("s1"), "G0", first.instance).unwrap();
        assert_eq!(next.account_group, "G0", "故障转移不得跨组");
        assert_ne!(next.instance, first.instance);
    }

    #[test]
    fn instances_config_file_glob_excludes_backups() {
        assert!(is_instances_config_file("instances.yaml"));
        assert!(is_instances_config_file("instances-dario.yaml"));
        assert!(is_instances_config_file("instances-us_pool.yaml"));
        // 备份/样例/陈旧文件必须排除,否则会聚合到他人/过期 worker。
        assert!(!is_instances_config_file("instances.old.yaml"));
        assert!(!is_instances_config_file("instances-dario.bak.yaml"));
        assert!(!is_instances_config_file("instances.example.yaml"));
        assert!(!is_instances_config_file("instances.yaml.bak"));
        assert!(!is_instances_config_file("docker-compose.yml"));
        assert!(!is_instances_config_file("instances-.yaml"));
    }

    // ───────── 影子组(低价档)路由 ─────────

    /// `/node-bundle`:下载票据鉴权(公开口);吊销/不存在的节点一律笼统 403。
    #[tokio::test]
    async fn node_bundle_serves_only_with_valid_token() {
        use axum::http::Request;
        use tower::ServiceExt;

        let _guard = crate::admin::tests_support::BUNDLE_ENV_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        let dir = std::env::temp_dir().join(format!("caio-bundle-rt-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let bundle = dir.join("caio-node.run");
        std::fs::write(&bundle, b"run-bytes").unwrap();
        std::env::set_var("CAIO_NODE_BUNDLE", &bundle);

        let store = Arc::new(gw_store::SqliteStore::open_in_memory().unwrap());
        let secret = gw_node::join::new_secret();
        store.create_node("n-b1", "测试", &gw_node::join::secret_hash(&secret)).unwrap();
        let ticket = format!("caiob1.n-b1.{}", gw_node::join::new_secret());
        store
            .upsert_kv(&crate::admin::nodes::bundle_ticket_key("n-b1"), &gw_node::join::secret_hash(&ticket))
            .unwrap();
        let mut st = mk_state(1);
        st.store = Some(store.clone());
        let app = Router::new().route("/node-bundle", get(node_bundle)).with_state(Arc::new(st));
        let get = |uri: String| app.clone().oneshot(Request::get(uri).body(axum::body::Body::empty()).unwrap());

        // 无票据 / 乱票据 / 正确节点错票据 / 未知节点 / 加入令牌(不是票据):全部 403。
        for uri in [
            "/node-bundle".to_string(),
            "/node-bundle?ticket=garbage".to_string(),
            format!("/node-bundle?ticket=caiob1.n-b1.{}", gw_node::join::new_secret()),
            format!("/node-bundle?ticket=caiob1.n-nope.{}", gw_node::join::new_secret()),
            format!("/node-bundle?token=n-b1.{secret}"),
        ] {
            let resp = get(uri).await.unwrap();
            assert_eq!(resp.status(), StatusCode::FORBIDDEN);
        }
        // 合法票据:拿到与磁盘一致的字节。
        let resp = get(format!("/node-bundle?ticket={ticket}")).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(
            resp.headers().get("content-disposition").unwrap(),
            "attachment; filename=\"caio-node.run\""
        );
        let bytes = http_body_util::BodyExt::collect(resp.into_body()).await.unwrap().to_bytes();
        assert_eq!(&bytes[..], b"run-bytes");
        // 吊销(库行删除)后立即 403。
        store.delete_node("n-b1").unwrap();
        let resp = get(format!("/node-bundle?ticket={ticket}")).await.unwrap();
        assert_eq!(resp.status(), StatusCode::FORBIDDEN);

        std::env::remove_var("CAIO_NODE_BUNDLE");
        std::fs::remove_dir_all(&dir).ok();
    }

    /// 主机上还没放安装包:合法票据也只配拿 404(不是 403 —— 便于区分「没权限」与「没放包」)。
    #[tokio::test]
    async fn node_bundle_404_when_file_missing() {
        use axum::http::Request;
        use tower::ServiceExt;

        let _guard = crate::admin::tests_support::BUNDLE_ENV_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        std::env::set_var("CAIO_NODE_BUNDLE", std::env::temp_dir().join("caio-bundle-definitely-missing.run"));

        let store = Arc::new(gw_store::SqliteStore::open_in_memory().unwrap());
        store.create_node("n-b2", "测试", &gw_node::join::secret_hash(&gw_node::join::new_secret())).unwrap();
        let ticket = format!("caiob1.n-b2.{}", gw_node::join::new_secret());
        store
            .upsert_kv(&crate::admin::nodes::bundle_ticket_key("n-b2"), &gw_node::join::secret_hash(&ticket))
            .unwrap();
        let mut st = mk_state(1);
        st.store = Some(store);
        let app = Router::new().route("/node-bundle", get(node_bundle)).with_state(Arc::new(st));
        let resp = app
            .oneshot(Request::get(format!("/node-bundle?ticket={ticket}")).body(axum::body::Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::NOT_FOUND);

        std::env::remove_var("CAIO_NODE_BUNDLE");
    }

    /// `/i/{ticket}`:一行安装命令背后的脚本 —— 内嵌票据密钥(短令牌形态)、sha256 校验、
    /// --master/--fp;鉴权失败/过期一律 403,且响应体仍是可执行 shell(报错 + exit 1)。
    #[tokio::test]
    async fn install_script_served_with_embedded_ticket() {
        use axum::http::Request;
        use tower::ServiceExt;

        let _guard = crate::admin::tests_support::BUNDLE_ENV_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        let dir = std::env::temp_dir().join(format!("caio-bundle-rt-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let bundle = dir.join("caio-node.run");
        std::fs::write(&bundle, b"run-bytes").unwrap();
        std::env::set_var("CAIO_NODE_BUNDLE", &bundle);

        let store = Arc::new(gw_store::SqliteStore::open_in_memory().unwrap());
        store.create_node("n-b3", "测试", &gw_node::join::secret_hash(&gw_node::join::new_secret())).unwrap();
        let ticket = crate::admin::nodes::issue_bundle_ticket(&store, "n-b3").unwrap();
        store
            .upsert_kv(
                gw_store::KEY_NODE_HUB_IDENTITY,
                &serde_json::json!({"spki": gw_node::join::spki_b64(&[3u8; 32]), "public_addr": "203.0.113.9:38993"}).to_string(),
            )
            .unwrap();
        let mut st = mk_state(1);
        st.store = Some(store.clone());
        let app = Router::new()
            .route("/node-bundle", get(node_bundle))
            .route("/i/{ticket}", get(node_install_script))
            .with_state(Arc::new(st));
        let get = |uri: String, host: bool| {
            let req = Request::get(uri).body(axum::body::Body::empty()).unwrap();
            let req = if host {
                let (mut parts, body) = req.into_parts();
                parts.headers.insert("host", "gw.example:38991".parse().unwrap());
                Request::from_parts(parts, body)
            } else {
                req
            };
            app.clone().oneshot(req)
        };

        // 鉴权失败:403;响应体是可执行 shell(echo 原因 + exit 1),不是 JSON。
        let resp = get("/i/garbage".to_string(), true).await.unwrap();
        assert_eq!(resp.status(), StatusCode::FORBIDDEN);
        let bytes = http_body_util::BodyExt::collect(resp.into_body()).await.unwrap().to_bytes();
        let text = String::from_utf8(bytes.to_vec()).unwrap();
        assert!(text.starts_with("#!/bin/sh\n") && text.contains("exit 1"), "{text}");

        // 合法票据:脚本内嵌短令牌(= 票据去前缀)、下载 URL、sha256 校验、--master/--fp。
        let resp = get(format!("/i/{ticket}"), true).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let bytes = http_body_util::BodyExt::collect(resp.into_body()).await.unwrap().to_bytes();
        let script = String::from_utf8(bytes.to_vec()).unwrap();
        let short = ticket.strip_prefix("caiob1.").unwrap();
        assert!(script.contains(&format!("curl -fsSL 'http://gw.example:38991/node-bundle?ticket={ticket}'")), "{script}");
        assert!(script.contains("sha256sum -c --quiet"), "{script}");
        assert!(script.contains("--master '203.0.113.9:38993'"), "{script}");
        assert!(script.contains(&format!("--fp '{}'", gw_node::join::spki_b64(&[3u8; 32]))), "{script}");
        assert!(script.contains(&format!("--token '{short}'")), "{script}");
        assert!(!script.contains("caio1."), "脚本里不该出现完整加入令牌: {script}");

        // 过期票据:/i/ 与 /node-bundle 都 403(下载口 24h 封死)。
        let expired = format!("caiob1.n-b3.{}", gw_node::join::new_ticket_secret());
        store
            .upsert_kv(
                &crate::admin::nodes::bundle_ticket_key("n-b3"),
                &serde_json::json!({"h": gw_node::join::secret_hash(&expired), "exp": 1}).to_string(),
            )
            .unwrap();
        let resp = get(format!("/i/{expired}"), true).await.unwrap();
        assert_eq!(resp.status(), StatusCode::FORBIDDEN);
        let resp = get(format!("/node-bundle?ticket={expired}"), false).await.unwrap();
        assert_eq!(resp.status(), StatusCode::FORBIDDEN);

        std::env::remove_var("CAIO_NODE_BUNDLE");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[tokio::test]
    async fn router_breaker_precheck_caches_scopes_and_fails_open_for_non_google_plan() {
        use crate::worker::pool_breaker::{Event, EventKind, Scope, StoredState};

        let store = Arc::new(SqliteStore::open_in_memory().unwrap());
        let cache = RouterScopeCache::new();
        // 独立 Google Plan 组
        store
            .create_account(
                "gp-1",
                "GPLAN",
                "google-plan",
                2,
                r#"{"refresh_token":"1//gp-rt","dpop_key":"dpop-b64"}"#,
            )
            .unwrap();
        // 组 AGY-3P：有绑定且启用 3P 的 AGY 宿主账号
        store
            .create_account(
                "agy-with-3p",
                "AGY-3P",
                "agy",
                2,
                r#"{"refresh_token":"1//agy-rt","google_plan_refresh_token":"1//gp-rt","google_plan_dpop_key":"dpop-b64","google_plan_enabled":true}"#,
            )
            .unwrap();
        // 组 AGY-ONLY：纯 AGY 账号
        store
            .create_account(
                "agy-plain",
                "AGY-ONLY",
                "agy",
                2,
                r#"{"refresh_token":"1//agy-rt"}"#,
            )
            .unwrap();
        // 组 KIRO：非 GooglePlan 组
        store
            .create_account("kiro-1", "KIRO", "kiro", 2, r#"{"refresh_token":"1//k-rt"}"#)
            .unwrap();
        // 组 KILO：非 GooglePlan 组，使用独立 ProtocolGuard，绝不连坐
        store
            .create_account("kilo-1", "KILO", "kilo", 2, r#"{"refresh_token":"kilo_rt_router_test_123456"}"#)
            .unwrap();

        // 1) 未熔断时全部放行（含未知组与 KILO 组）
        assert!(cache.allows_forward(&store, "GPLAN").await);
        assert!(cache.allows_forward(&store, "AGY-3P").await);
        assert!(cache.allows_forward(&store, "AGY-ONLY").await);
        assert!(cache.allows_forward(&store, "KIRO").await);
        assert!(cache.allows_forward(&store, "KILO").await);
        assert!(cache.allows_forward(&store, "UNKNOWN_GROUP").await);

        // 2) Scope::Default（Kiro）熔断不得在 router 层误拦 AGY、KIRO、KILO 或独立 Google Plan 组
        let default_trip = StoredState {
            tripped_at: Some(1_000),
            events: vec![Event {
                account: "kiro-1".into(),
                kind: EventKind::Suspended,
                at: 1_000,
            }],
            reset_at: None,
        };
        store
            .persist_pool_breaker_state(
                Scope::Default,
                &serde_json::to_string(&default_trip).unwrap(),
            )
            .unwrap();
        cache.invalidate();
        assert!(cache.allows_forward(&store, "GPLAN").await);
        assert!(cache.allows_forward(&store, "AGY-3P").await);
        assert!(cache.allows_forward(&store, "AGY-ONLY").await);
        assert!(cache.allows_forward(&store, "KIRO").await);
        assert!(cache.allows_forward(&store, "KILO").await);

        // 3) Scope::GooglePlan 熔断：独立 GPLAN 组在失效刷新后立即拦截；AGY/KIRO/KILO 组继续放行
        let gp_trip = StoredState {
            tripped_at: Some(2_000),
            events: vec![Event {
                account: "gp-1".into(),
                kind: EventKind::GooglePlanClientDisabled,
                at: 2_000,
            }],
            reset_at: None,
        };
        store
            .persist_pool_breaker_state(
                Scope::GooglePlan,
                &serde_json::to_string(&gp_trip).unwrap(),
            )
            .unwrap();
        cache.invalidate();
        assert!(!cache.allows_forward(&store, "GPLAN").await);
        assert!(cache.allows_forward(&store, "AGY-3P").await);
        assert!(cache.allows_forward(&store, "AGY-ONLY").await);
        assert!(cache.allows_forward(&store, "KIRO").await);
        assert!(cache.allows_forward(&store, "KILO").await);

        // 4) 缓存命中期间非 GooglePlan 组完全不触库；即使 GooglePlan 熔断 KV 损坏，
        //    也仅 fail-closed 拦截独立 GooglePlan 组，非 GooglePlan 组（AGY/KIRO/未知组）必须继续放行。
        store
            .upsert_kv(Scope::GooglePlan.state_key(), "{broken-json")
            .unwrap();
        cache.invalidate();
        assert!(!cache.allows_forward(&store, "GPLAN").await);
        assert!(cache.allows_forward(&store, "AGY-3P").await);
        assert!(cache.allows_forward(&store, "AGY-ONLY").await);
        assert!(cache.allows_forward(&store, "KIRO").await);
        assert!(cache.allows_forward(&store, "KILO").await);

        let empty_cache = RouterScopeCache::new();
        assert!(empty_cache.allows_forward(&store, "NON_EXISTENT").await);
    }

    #[tokio::test]
    async fn router_preserves_worker_503_body() {
        let worker = Router::new().route(PATH_MESSAGES, post(|| async {
            (StatusCode::SERVICE_UNAVAILABLE, "custom worker 503 payload")
        }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move { axum::serve(listener, worker).await.unwrap() });
        let mut state = mk_state(1);
        state.workers[0].base_url = url;
        state.http = worker_client().unwrap();
        let state = Arc::new(state);
        let body = Bytes::from_static(br#"{"model":"m","messages":[{"role":"user","content":"hi"}]}"#);
        let resp = forward_to(state, HeaderMap::new(), body, PATH_MESSAGES).await;
        assert_eq!(resp.status(), StatusCode::SERVICE_UNAVAILABLE);
        let bytes = axum::body::to_bytes(resp.into_body(), 65536).await.unwrap();
        let text = String::from_utf8(bytes.to_vec()).unwrap();
        assert_eq!(text, "custom worker 503 payload", "router 不得改写既有 worker 的 503 文案");
        server.abort();
    }

    #[tokio::test]
    async fn desktop_gateway_marker_is_generated_at_router_entry_not_forwarded_from_client() {
        async fn capture(headers: HeaderMap, body: Bytes) -> impl IntoResponse {
            let value = |name: &str| headers.get(name).map(|v| v.to_str().unwrap().to_owned());
            Json(serde_json::json!({
                "desktop": value(crate::DESKTOP_GATEWAY_HEADER),
                "ua": value("user-agent"),
                "desktop_count": headers.get_all(crate::DESKTOP_GATEWAY_HEADER).iter().count(),
                "body": String::from_utf8(body.to_vec()).unwrap(),
            }))
        }
        let worker_app = Router::new()
            .route(PATH_MESSAGES, post(capture))
            .route(PATH_OPENAI_CHAT, post(capture))
            .route(PATH_OPENAI_RESPONSES, post(capture));
        let worker_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let worker_addr = worker_listener.local_addr().unwrap();
        let worker_task =
            tokio::spawn(async move { axum::serve(worker_listener, worker_app).await.unwrap() });
        let mut state = mk_state(1);
        state.workers[0].base_url = format!("http://{worker_addr}");
        state.http = worker_client().unwrap();
        let router_app = Router::new()
            .route(PATH_MESSAGES, post(forward))
            .route(PATH_OPENAI_CHAT, post(forward_openai_chat))
            .route(PATH_OPENAI_RESPONSES, post(forward_openai_responses))
            .with_state(Arc::new(state));
        let router_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let router_addr = router_listener.local_addr().unwrap();
        let router_task =
            tokio::spawn(async move { axum::serve(router_listener, router_app).await.unwrap() });
        let client = worker_client().unwrap();
        let body = r#"{"model":"m","messages":[{"role":"user","content":"Synthetic input"}]}"#;
        for path in [PATH_MESSAGES, PATH_OPENAI_CHAT, PATH_OPENAI_RESPONSES] {
            for (ua, desktop) in [
                (None, false),
                (Some("anthropic-sdk-typescript/0.69.0"), false),
                (Some("claude-cli/2.1.318 (external, cli)"), false),
                (Some("opencode/2.2.6"), false),
                (Some("claude-desktop/1.0"), false),
                (Some("notclaude-desktop-3p"), false),
                (Some("claude-desktop-3pro"), false),
                (Some("claude-desktop-3p/1.0"), true),
                (Some("Mozilla/5.0 (claude-desktop-3p)"), true),
                (Some("not-claude-desktop-3p"), false),
                (Some("claude-desktop-3p-extra"), false),
                (Some("CLAUDE-DESKTOP-3P"), false),
            ] {
                let mut request = client
                    .post(format!("http://{router_addr}{path}"))
                    .timeout(Duration::from_secs(5))
                    .header(crate::DESKTOP_GATEWAY_HEADER, if desktop { "0" } else { "1" })
                    .header(crate::DESKTOP_GATEWAY_HEADER, "forged-duplicate")
                    .header("content-type", "application/json")
                    .body(body);
                if let Some(ua) = ua {
                    request = request.header("user-agent", ua);
                }
                let response = request.send().await.unwrap();
                assert_eq!(response.status(), StatusCode::OK);
                let captured: serde_json::Value = response.json().await.unwrap();
                assert_eq!(
                    captured["desktop"],
                    if desktop { serde_json::json!("1") } else { serde_json::Value::Null },
                    "{path}: {ua:?}"
                );
                assert_eq!(captured["desktop_count"], usize::from(desktop), "只发送单个自产 true 标记");
                if path == PATH_OPENAI_RESPONSES {
                    assert_eq!(
                        captured["ua"],
                        ua.map(serde_json::Value::from).unwrap_or(serde_json::Value::Null),
                        "Codex 原生 Responses 端点透传 UA"
                    );
                } else {
                    assert!(captured["ua"].is_null(), "原始 UA 不作为上游身份透传");
                }
                assert_eq!(captured["body"], body, "Router 不改写原始 body");
            }
        }
        router_task.abort();
        worker_task.abort();
    }

    #[tokio::test]
    async fn control_betas_cross_router_only_on_messages_without_auth_spoofing() {
        async fn capture(headers: HeaderMap, body: Bytes) -> impl IntoResponse {
            let value = |name: &str| headers.get(name).map(|v| v.to_str().unwrap().to_owned());
            Json(serde_json::json!({
                "beta": value("anthropic-beta"),
                "auth": value("authorization"),
                "api_key": value("x-api-key"),
                "group": value(GROUP_HEADER),
                "client_key": value(CLIENT_KEY_HEADER),
                "body": String::from_utf8(body.to_vec()).unwrap(),
            }))
        }
        let app = Router::new()
            .route(PATH_MESSAGES, post(capture))
            .route(PATH_OPENAI_CHAT, post(capture))
            .route(PATH_OPENAI_RESPONSES, post(capture));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let mut state = mk_state(1);
        state.workers[0].base_url = format!("http://{addr}");
        state.http = worker_client().unwrap();
        let mut headers = hdr(&[
            ("authorization", "Bearer synthetic-client-secret"),
            ("x-api-key", "synthetic-client-secret"),
            (GROUP_HEADER, "SPOOFED"),
            (CLIENT_KEY_HEADER, "SPOOFED"),
            ("anthropic-beta", "per-turn-control-2026-07-01,context-1m-2025-08-07,unknown-beta"),
        ]);
        headers.append(
            "anthropic-beta",
            axum::http::HeaderValue::from_static(
                "mid-conversation-system-2026-04-07,per-turn-control-2026-07-01",
            ),
        );
        let body = Bytes::from_static(br#"{"messages":[{"role":"user","content":"synthetic"}]}"#);
        for path in [PATH_MESSAGES, PATH_OPENAI_CHAT, PATH_OPENAI_RESPONSES] {
            let response = send_messages_to_worker(
                &state,
                &state.workers[0],
                &headers,
                &body,
                Some("trusted-key-id"),
                Some("DARIO"),
                path,
            )
            .await
            .unwrap();
            let value: serde_json::Value = response.json().await.unwrap();
            assert_eq!(
                value["beta"],
                if path == PATH_MESSAGES {
                    serde_json::json!("per-turn-control-2026-07-01,mid-conversation-system-2026-04-07")
                } else {
                    serde_json::Value::Null
                }
            );
            assert!(value["auth"].is_null() && value["api_key"].is_null());
            assert_eq!(value["group"], "DARIO");
            assert_eq!(value["client_key"], "trusted-key-id");
        }
        server.abort();
    }
}
