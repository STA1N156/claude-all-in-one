//! admin 控制面 —— 嵌入 router 进程,`/admin/*` 受 `admin_token` 保护。
//!
//! 仅当 system.yaml 设了非空 `admin.token` 时,router 才挂载本模块(见 router::run)。
//! 鉴权与对外客户 apikey 完全分离:单一管理密钥,经 `x-api-key` 或 `Authorization: Bearer`
//! 传入,与 admin_token **常量时间**比较。SPA 静态资源由 router 在 `/admin` 提供。

use std::sync::atomic::AtomicBool;
use std::sync::Arc;

use axum::extract::{Request, State};
use axum::http::{HeaderMap, StatusCode};
use axum::middleware::{self, Next};
use axum::response::IntoResponse;
use axum::routing::get;
use axum::{Json, Router};
use gw_store::SqliteStore;

pub(crate) mod accounts;
mod account_ops;
pub(crate) mod egress_pool;
mod google_plan;
mod groups;
mod keys;
pub(crate) mod kilo;
mod logs;
pub(crate) mod nodes;
mod pool_breaker;
mod refusals;
mod settings;
mod usage;

/// admin 路由共享态:管理密钥 + 控制面存储(keys / usage / groups / accounts / settings)。
#[derive(Clone)]
pub struct AdminState {
    pub token: Arc<String>,
    pub store: Arc<SqliteStore>,
    /// worker 拓扑(来自 instances.yaml):账号运行态聚合时逐个拉 /health。
    pub workers: Arc<Vec<gw_core::config::WorkerConfig>>,
    /// 聚合 worker /health 用的内网客户端(短超时,worker 掉线不拖死页面)。
    pub http: reqwest::Client,
    /// system.yaml 启动快照(不可变基线)。settings GET/PUT 在它之上叠 DB overlay
    /// 算"有效值";YAML 本身改动需重启,故快照即足够。
    pub yaml_config: Arc<gw_core::config::SystemConfig>,
    /// 拒答证据目录索引(拦截审核用);`None` = 未配置,列表为空。
    pub evidence: Option<Arc<refusals::EvidenceIndex>>,
    /// 外部独立代理池 (`gw-egress`) 控制面客户端；`None` = 未配置（保持本地 `egress_pool` 行为）。
    pub egress_pool: Option<Arc<egress_pool::EgressPoolClient>>,
    /// `sync-existing` 实例级单飞锁（挂在 AdminState 上而非进程全局 static，避免并行测试互相误报 409）。
    pub egress_sync_in_flight: Arc<AtomicBool>,
    /// router 侧按组熔断作用域缓存（与 router 进程共享，`/sync` 与熔断重置时主动失效刷新）。
    pub router_scope_cache: Option<Arc<crate::router::RouterScopeCache>>,
    /// 实例级 Kilo Device Code 待完成会话表（挂在 AdminState 上而非进程全局 static，避免并行测试串味）。
    pub(crate) kilo_pending_sessions: Arc<kilo::KiloPendingSessionStore>,
    /// 仅单测可注入的 Kilo 控制面端点与自签 CA 覆盖。
    #[cfg(test)]
    pub kilo_admin_config: Option<Arc<kilo::KiloAdminConfig>>,
}

impl AdminState {
    pub fn new(
        token: Arc<String>,
        store: Arc<SqliteStore>,
        workers: Vec<gw_core::config::WorkerConfig>,
        yaml_config: gw_core::config::SystemConfig,
    ) -> Self {
        let http = reqwest::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(std::time::Duration::from_secs(2))
            .build()
            .expect("reqwest client 构造失败");
        let egress_client = egress_pool::EgressPoolClient::from_config(&yaml_config.egress_service)
            .map(Arc::new);
        Self {
            token,
            store,
            workers: Arc::new(workers),
            http,
            yaml_config: Arc::new(yaml_config),
            evidence: None,
            egress_pool: egress_client,
            egress_sync_in_flight: Arc::new(AtomicBool::new(false)),
            router_scope_cache: None,
            kilo_pending_sessions: Arc::new(kilo::KiloPendingSessionStore::default()),
            #[cfg(test)]
            kilo_admin_config: None,
        }
    }

    #[cfg(test)]
    pub fn with_kilo_admin_config(mut self, cfg: kilo::KiloAdminConfig) -> Self {
        self.kilo_admin_config = Some(Arc::new(cfg));
        self
    }

    /// 注入自定义 `gw-egress` 客户端（离线 mock 集成测试用；传 `None` 可显式禁用且隔离宿主环境变量）。
    #[cfg(test)]
    pub fn with_egress_pool(mut self, client: Option<egress_pool::EgressPoolClient>) -> Self {
        self.egress_pool = client.map(Arc::new);
        self
    }

    /// 指定拒答证据目录(控制面库同级的 `refusal-evidence/`,与 worker 端同一规则)。
    pub fn with_evidence_dir(mut self, dir: std::path::PathBuf) -> Self {
        self.evidence = Some(Arc::new(refusals::EvidenceIndex::new(dir)));
        self
    }

    /// 绑定 router 的组作用域缓存句柄，便于账号变更 `/sync` 或熔断重置后即时刷新。
    pub fn with_router_scope_cache(
        mut self,
        cache: Arc<crate::router::RouterScopeCache>,
    ) -> Self {
        self.router_scope_cache = Some(cache);
        self
    }

    /// 主动失效 router 侧组作用域与 GooglePlan 熔断快照缓存。
    pub fn invalidate_router_scopes(&self) {
        if let Some(cache) = &self.router_scope_cache {
            cache.invalidate();
        }
    }
}

/// 组装 admin API 子路由(全部受鉴权中间件保护)。挂到 `/admin/api` 下。
pub fn admin_api_router(state: AdminState) -> Router {
    Router::new()
        .route("/ping", get(ping))
        .merge(usage::router())
        .merge(keys::router())
        .merge(groups::router())
        .merge(accounts::router())
        .merge(kilo::router())
        .merge(egress_pool::router())
        .merge(settings::router())
        .merge(logs::router())
        .merge(nodes::router())
        .merge(pool_breaker::router())
        .merge(refusals::router())
        .route_layer(middleware::from_fn_with_state(state.clone(), require_admin))
        .with_state(state)
}

/// 500 错误响应(查询/存储失败)。详细错误只进服务端日志,对外回笼统信息
/// (避免向 admin 调用方泄漏 DB/schema/路径等细节,审查 #4)。
pub(crate) fn internal_error(e: impl std::fmt::Display) -> axum::response::Response {
    tracing::error!("admin 处理失败: {e}");
    (
        StatusCode::INTERNAL_SERVER_ERROR,
        Json(serde_json::json!({"type":"error","error":{"message":"内部错误"}})),
    )
        .into_response()
}

/// 在阻塞线程池上跑同步的 SQLite 读(全历史聚合、大报文读取不占 async worker)。
/// 任务 panic 转成 `Err`,由调用方走 [`internal_error`]。
pub(crate) async fn run_blocking<T, F>(f: F) -> anyhow::Result<T>
where
    F: FnOnce() -> anyhow::Result<T> + Send + 'static,
    T: Send + 'static,
{
    tokio::task::spawn_blocking(f)
        .await
        .map_err(|e| anyhow::anyhow!("阻塞任务失败: {e}"))?
}

/// 校验出口代理 URL(写入边界 fail-closed,审查 Skeptic#2/Architect#2):trim 后用
/// `reqwest::Proxy` 解析;非法或含掩码占位 `***` → `Err(消息)`。空串=清除,调用方先判空跳过。
/// 返回 trim 后的合法 URL。在写库前校验,避免"配了代理却静默回退裸 IP"的防封语义破坏。
pub(crate) fn validate_proxy_url(raw: &str) -> Result<String, &'static str> {
    let s = raw.trim();
    if s.is_empty() {
        return Err("代理 URL 为空");
    }
    if s.contains("***") {
        return Err("代理含掩码占位 ***,请输入完整 URL 或留空清除");
    }
    // 带 scheme 时额外校验协议与主机(#3);不带 scheme 的 `host:port` / `user:pass@host:port`
    // 保持 main 口径交给 reqwest 按 http 解析 —— 线上 egress_pool 里存着这类条目,
    // 收紧会让重新保存设置直接失败(审查 S4)。
    if s.contains("://") {
        let lower = s.to_ascii_lowercase();
        if !["http://", "https://", "socks4://", "socks4a://", "socks5://", "socks5h://"]
            .iter()
            .any(|p| lower.starts_with(p))
        {
            return Err("代理 URL 非法(支持 socks5:// / http:// / https://)");
        }
        if reqwest::Url::parse(s)
            .ok()
            .and_then(|u| u.host_str().filter(|h| !h.is_empty()).map(|_| ()))
            .is_none()
        {
            return Err("代理 URL 非法(支持 socks5:// / http:// / https://)");
        }
    }
    reqwest::Proxy::all(s)
        .map_err(|_| "代理 URL 非法(支持 socks5:// / http:// / https://)")?;
    Ok(s.to_string())
}

/// 脱敏代理 URL 中的全部凭据（委托 `gw_google_plan::resolver::redact_proxy_url`，S6）：
/// - `scheme://user:pass@host` → `scheme://user:***@host`
/// - 单令牌无冒号 `scheme://<token>@host` → `scheme://***@host`
/// - query 参数 `?auth=secret&k=v` → `?auth=***&k=***`（并剥除 `#fragment`）
///
/// 保留 scheme/host/port 供识别；真实值仍存库，resolver 用真实值发包。
pub(crate) fn redact_proxy_url(s: &str) -> String {
    let redacted = gw_google_plan::resolver::redact_proxy_url(s);
    // `reqwest::Url::to_string` 会给无路径的 http(s) URL 补上末尾 `/`，若原始输入
    // 在 `://` 之后没有路径分隔符则去掉该合成斜杠，保持与原 URL 形态一致。
    if let Some(stripped) = redacted.strip_suffix('/') {
        let orig_no_query_frag = s.trim().split(['?', '#']).next().unwrap_or("");
        if let Some((_, after_scheme)) = orig_no_query_frag.split_once("://") {
            if !after_scheme.contains('/') {
                return stripped.to_string();
            }
        }
    }
    redacted
}

/// 连通性探针(需鉴权)。前端登录时用它校验 admin_token 是否正确。
async fn ping() -> impl IntoResponse {
    Json(serde_json::json!({"ok": true, "role": "admin"}))
}

/// admin 鉴权中间件:凭证与 admin_token 常量时间相等才放行,否则 401。
async fn require_admin(
    State(st): State<AdminState>,
    headers: HeaderMap,
    req: Request,
    next: Next,
) -> axum::response::Response {
    match extract_admin_key(&headers) {
        Some(key) if ct_eq(key.as_bytes(), st.token.as_bytes()) => next.run(req).await,
        _ => unauthorized(),
    }
}

fn unauthorized() -> axum::response::Response {
    (
        StatusCode::UNAUTHORIZED,
        Json(serde_json::json!({"type":"error","error":{"type":"authentication_error","message":"admin 鉴权失败"}})),
    )
        .into_response()
}

/// 从请求头提取 admin 凭证:优先 `x-api-key`,否则 `Authorization: Bearer <token>`。
fn extract_admin_key(headers: &HeaderMap) -> Option<String> {
    if let Some(v) = headers.get("x-api-key").and_then(|v| v.to_str().ok()) {
        if !v.is_empty() {
            return Some(v.to_string());
        }
    }
    let auth = headers
        .get(axum::http::header::AUTHORIZATION)?
        .to_str()
        .ok()?;
    auth.strip_prefix("Bearer ")
        .or_else(|| auth.strip_prefix("bearer "))
        .filter(|s| !s.is_empty())
        .map(|s| s.to_string())
}

/// 常量时间比较两个字节串是否相等(避免 token 比较的时序侧信道)。
/// 长度不等直接 false(长度本身非敏感);等长则全程异或累积,不短路。
pub(crate) fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

/// 各端点测试共用的 app/req 构造(in-memory 库 + 空 worker 拓扑)。
#[cfg(test)]
pub(crate) mod tests_support {
    use std::sync::Arc;

    use axum::body::Body;
    use axum::http::Request;
    use gw_store::SqliteStore;

    use super::{admin_api_router, AdminState};

    pub const TOKEN: &str = "admt-test";

    pub fn app() -> (axum::Router, Arc<SqliteStore>) {
        let store = Arc::new(SqliteStore::open_in_memory().unwrap());
        let st = AdminState::new(
            Arc::new(TOKEN.to_string()),
            store.clone(),
            vec![],
            gw_core::config::SystemConfig::default(),
        );
        (admin_api_router(st), store)
    }

    /// 同 [`app`],但注入 worker 拓扑(OAuth 上号/运行态聚合等需要 worker 的测试用)。
    pub fn app_with_workers(
        workers: Vec<gw_core::config::WorkerConfig>,
    ) -> (axum::Router, Arc<SqliteStore>) {
        let store = Arc::new(SqliteStore::open_in_memory().unwrap());
        let st = AdminState::new(
            Arc::new(TOKEN.to_string()),
            store.clone(),
            workers,
            gw_core::config::SystemConfig::default(),
        );
        (admin_api_router(st), store)
    }

    pub fn req(method: &str, uri: &str, body: Option<&str>) -> Request<Body> {
        let b = Request::builder()
            .method(method)
            .uri(uri)
            .header("x-api-key", TOKEN);
        match body {
            Some(s) => b
                .header("content-type", "application/json")
                .body(Body::from(s.to_string()))
                .unwrap(),
            None => b.body(Body::empty()).unwrap(),
        }
    }

    /// CAIO_NODE_BUNDLE 是进程级环境变量:凡是要动它的测试都先抢这把锁
    /// (admin::nodes 与 router 的安装包测试在同一个测试进程里跑)。
    pub static BUNDLE_ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::header::HeaderValue;
    use axum::http::HeaderName;

    fn headers(pairs: &[(&str, &str)]) -> HeaderMap {
        let mut h = HeaderMap::new();
        for (k, v) in pairs {
            let name = HeaderName::from_bytes(k.as_bytes()).unwrap();
            h.insert(name, HeaderValue::from_str(v).unwrap());
        }
        h
    }

    #[test]
    fn ct_eq_matches_only_identical() {
        assert!(ct_eq(b"secret-token", b"secret-token"));
        assert!(!ct_eq(b"secret-token", b"secret-toketX"));
        assert!(!ct_eq(b"short", b"longer-token"));
        assert!(!ct_eq(b"", b"x"));
        assert!(ct_eq(b"", b""));
    }

    #[test]
    fn extract_x_api_key() {
        assert_eq!(
            extract_admin_key(&headers(&[("x-api-key", "tok123")])),
            Some("tok123".to_string())
        );
    }

    #[test]
    fn extract_bearer_token() {
        assert_eq!(
            extract_admin_key(&headers(&[("authorization", "Bearer tok456")])),
            Some("tok456".to_string())
        );
        assert_eq!(
            extract_admin_key(&headers(&[("authorization", "bearer tok789")])),
            Some("tok789".to_string())
        );
    }

    #[test]
    fn extract_prefers_x_api_key_over_bearer() {
        let h = headers(&[("x-api-key", "fromkey"), ("authorization", "Bearer frombearer")]);
        assert_eq!(extract_admin_key(&h), Some("fromkey".to_string()));
    }

    #[test]
    fn extract_none_when_absent_or_empty() {
        assert_eq!(extract_admin_key(&headers(&[])), None);
        assert_eq!(extract_admin_key(&headers(&[("x-api-key", "")])), None);
        assert_eq!(extract_admin_key(&headers(&[("authorization", "Basic xxx")])), None);
        assert_eq!(extract_admin_key(&headers(&[("authorization", "Bearer ")])), None);
    }

    #[test]
    fn validate_proxy_url_accepts_valid_rejects_garbage_and_masked() {
        assert_eq!(validate_proxy_url("  socks5://u:p@h:1080  ").unwrap(), "socks5://u:p@h:1080");
        assert!(validate_proxy_url("http://1.2.3.4:8888").is_ok());
        assert!(validate_proxy_url("").is_err());
        assert!(validate_proxy_url("   ").is_err());
        // 含掩码占位的回传值必须拒绝(防把脱敏形态当真值存进库)。
        assert!(validate_proxy_url("socks5://u:***@h:1080").is_err());
    }

    /// 审查 S4 回归:main 接受的写法(不带 scheme 的 `host:port` / `user:pass@host:port`,
    /// reqwest 支持的 socks4)仍然接受 —— 线上 egress_pool 里有这类条目,收紧会让重新保存设置失败;
    /// 带 scheme 时仍拒绝不支持的协议与缺主机的 URL。
    #[test]
    fn validate_proxy_url_still_accepts_main_era_schemeless_entries() {
        assert_eq!(validate_proxy_url(" 1.2.3.4:8080 ").unwrap(), "1.2.3.4:8080");
        assert!(validate_proxy_url("user:pass@1.2.3.4:8080").is_ok());
        assert!(validate_proxy_url("socks4://1.2.3.4:1080").is_ok());
        assert!(validate_proxy_url("ftp://1.2.3.4:21").is_err());
        assert!(validate_proxy_url("http://").is_err());
        assert!(validate_proxy_url("1.2.3.4:***").is_err());
    }

    #[test]
    fn redact_proxy_url_masks_userinfo_and_query_credentials() {
        assert_eq!(redact_proxy_url("socks5://user:secret@host:1080"), "socks5://user:***@host:1080");
        // 密码里含 '@' 时按最后一个 '@' 切分，不泄漏密码后半段。
        assert_eq!(
            redact_proxy_url("socks5://user:p@ss@word@host:1080"),
            "socks5://user:***@host:1080"
        );
        assert_eq!(
            redact_proxy_url("http://user:p@ss@host:8080/path@1"),
            "http://user:***@host:8080/path@1"
        );
        assert_eq!(
            redact_proxy_url("http://host:8080/path@1"),
            "http://host:8080/path@1"
        );
        // S6: 单令牌无冒号形态（socks5://<token>@host）同样必须脱敏。
        assert_eq!(redact_proxy_url("socks5://secret-token@host:1080"), "socks5://***@host:1080");
        // S6: query 凭据参数脱敏并剥离 fragment。
        assert_eq!(
            redact_proxy_url("socks5://host:1080?auth=mysecret&k=v#frag"),
            "socks5://host:1080?auth=***&k=***"
        );
        assert_eq!(
            redact_proxy_url("http://user:pw@host:8080#frag"),
            "http://user:***@host:8080"
        );
        // 无 userinfo 原样返回（不凭空补尾斜杠）。
        assert_eq!(redact_proxy_url("http://host:8888"), "http://host:8888");
        assert_eq!(redact_proxy_url("socks5://1.2.3.4:1080"), "socks5://1.2.3.4:1080");
    }
}
