//! 单账号常驻 `agy acp` 守护进程池、JSON-RPC 2.0 多路复用、硬权限闸门与挂流续跑泵(`acp`)。
//!
//! ## 安全与性能不变量
//!
//! 1. **一账号一温热守护进程**:同一账号内所有会话共享同一个 `agy acp` 进程,
//!    新建会话耗时从冷启动 `4.6s` 降至 `4.5ms`,且天然隔离各账号出口代理与 D-Bus 钥匙串。
//! 2. **零宿主越权**:
//!    - 绝不传 `--dangerously-skip-permissions`;
//!    - 每个账号运行在空 `0700` 目录(`empty-cwd`)与独立 `HOME` 下;
//!    - `session/request_permission` 回调仅对回环 MCP 工具(`mcp_c_*`)和显式开启的 `search_web`
//!      回 `"allow"`,其余全部宿主内置工具一律回 `"deny"`,并经 [`BuiltinXlate`] 翻译为客户端 `tool_use`。
//! 3. **首包前透明容错**:
//!    在收到首个实质事件(思考块/文本块/工具调用)前停留在 `Provider::chat` 异步边界内,
//!    一旦上游在首包前报 `429`/`401`/`503`/`ModelNotAvailable`,直接返回 `Err(UpstreamError)`
//!    交由 `gw-app` 调度器透明换号或退避重试,下游绝不会看到半截断流。

use std::collections::{HashMap, HashSet};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, Ordering};
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use base64::Engine;
use futures::StreamExt;
use gw_core::error::RequestDelivery;
use gw_core::{
    Account, ChatStream, ChatUsage, SseEvent, StreamItem, UpstreamError, UpstreamErrorKind,
};
use parking_lot::Mutex;
use serde::Deserialize;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{ChildStdin, Command};
use tokio::sync::{mpsc, oneshot};

use crate::builtin_xlate::{scrub_sandbox_in_json, scrub_sandbox_in_text, BuiltinXlate};
use crate::cli_refresh::{CliRefreshOutcome, CliRefresher};
use crate::context::{
    AcpPromptBlock, PendingBuiltinResult, PreparedPrompt, SessionCloseGuard, SessionRegistry, ThinkingEchoRing,
    WarmSessionRecord,
};
use crate::keyring_stub::{
    AccountKeyringStub, KeyringOAuthToken, KeyringStoredToken, TokenWriteback,
};
use crate::mcp_bridge::{
    HeldEntry, HeldTurns, InterceptedMcpCall, LoopbackMcpBridge, McpCallOutcome, McpContentItem,
    SessionBridgeHandle,
};
use crate::models::{AgyModelCatalog, ResolvedModelSpec};

/// `_wire/quota` 的网关侧时限(agy-wire 内部 45s,含等首次目录就绪与一次额度查询)。
const WIRE_QUOTA_RPC_TIMEOUT: Duration = Duration::from_secs(60);
/// ACP `initialize` / `session/new` / `session/set_model` 控制面调用超时。
const CONTROL_RPC_TIMEOUT: Duration = Duration::from_secs(30);
/// 单条 `session/prompt` RPC 总存活安全兜底上限(2 小时)。
/// 注意:`HeldTurns` 挂流续跑期间,十余步连续工具调用与客户端本地执行耗时全部共享同一条外层
/// `session/prompt` RPC(单步卡死由 `gw-app` 流静默闸与 `HELD_IDLE_TTL = 5m` 负责回收),
/// 因此外层 RPC 超时必须远大于单步耗时,避免长链路编码任务在 10 分钟整点被误切。
const PROMPT_RPC_TIMEOUT: Duration = Duration::from_secs(7200);
/// 并行工具调用聚拢窗口:收到首个 `POST /mcp` `tools/call` 后再等 25ms,把同一步并发工具调用打包进同一轮返回。
const PARALLEL_TOOL_COALESCE: Duration = Duration::from_millis(25);
/// 首个正文像上游行内错误(`⚠ STATUS (code N)`)时,最多等多久看本轮是否就此收尾。
const INLINE_ERROR_WAIT: Duration = Duration::from_secs(10);
/// 首个输出前看到 agy 重试提示后,最多再等多久。agy 自己会退避重试约 2.5 分钟(4s、7s、14s…),
/// chatbox 客户端等不了那么久;30 秒内约有 4 次重试,等不到就按过载(529)交回、客户端自行重试。
const UPSTREAM_RETRY_WAIT: Duration = Duration::from_secs(30);
/// 内置工具翻译轮发出 `session/cancel` 后等 `session/prompt` 收尾的上限(本机实测 <10ms)。
const TRANSLATED_CANCEL_WAIT: Duration = Duration::from_secs(8);

/// 内置工具被拒后本轮 0 字正文收尾时,在同一会话追发的续写指令(2026-11-16)。
///
/// 线上:无工具的压缩/总结请求,Gemini 常去调 agy 自带 `run_command`(想把结果写进文件),
/// 被权限闸门拒绝后直接 end_turn,客户端拿到空回复(06:37 后 11 次,全是 run_command)。
/// 本机复现同样如此,无工具守则挡不住。追发一次让它把答案直接写成文字,接着流给客户端。
const TOOLLESS_NUDGE: &str = "Tool calls are not available in this environment and your previous \
tool call was rejected. Do not call any tools. Write your complete answer to the user's last \
request directly as plain text now.";
/// 每轮最多追发几次续写指令。
const TOOLLESS_NUDGE_MAX: u8 = 1;

/// 压缩轮里模型调用客户端工具时,网关直接回给它的结果(不转给客户端)。
/// 139 实测压缩指令作为真正的用户消息进入原会话时 carbon 一次工具都不调,这里只是保险。
const TOOLS_DISABLED_REPLY: &str = "Tool calls are disabled for this turn. Do not call any tools. \
Write the complete answer directly in your reply as plain text now.";

/// 压缩轮里最多回绝这么多次工具调用,再调就取消本轮(防止模型和回绝死磕)。
const COMPACTION_MAX_DENIED_CALLS: u32 = 6;

/// 取消挂起工具轮时,先等这么久看它自己收尾;还没收尾再把挂着的工具调用回掉。
const HELD_CANCEL_GRACE: Duration = Duration::from_secs(2);

/// 挂起的工具调用因用户发来新消息(压缩)而被打断时,回给模型的结果。
const HELD_INTERRUPTED_REPLY: &str = "This tool call was interrupted because the user sent a new \
message. Its real result is included in that message.";

/// 挂起的工具轮所在进程的令牌只剩这么久(或进程已退出)时,不再往那个进程续,
/// 改在当前进程里 `session/resume` 后续发工具结果:agy 自己刷不动 IDE 令牌,一到期整条链就断。
const HELD_MIGRATE_SECS: i64 = 90;

/// 盘上的会话记录超过这么久没动就清掉(比登记表的 2 小时保留期略长)。
const STALE_SESSION_RECORD_AGE: Duration = Duration::from_secs(150 * 60);

/// 铺历史时段与段之间的间隔:不让一个对话连着把几十万 token 砸给谷歌。
const PRIMING_PART_GAP: Duration = Duration::from_millis(1500);

/// 铺历史每一段的等待上限(139 实测 flash 每 15 万字节 3~9 秒)。
const PRIMING_PART_TIMEOUT: Duration = Duration::from_secs(180);


/// Antigravity「IDE 客户端」的 Google OAuth2 令牌刷新端点与客户端凭据。
///
/// 2026-12-13 实测更正:这个客户端就是 agy 1.5.28 及以前命令行登录用的客户端(`auth_method=consumer`),
/// RT 前缀(`1//06` / `1//0e` ...)与签发客户端无关,不能拿来判断。网关经账号专属出口代理预先换取
/// 60 分钟 `access_token` 注入令牌存储。
/// 1.5.30 起个人登录换了新客户端(scope 只有 `flexible-api`),这类 RT 用本客户端刷新会回 `unauthorized_client`,
/// 改由官方刷新器处理(见 [`refresh_rt`] 与 `crate::cli_refresh`)。
const GOOGLE_OAUTH_TOKEN_URL: &str = "https://oauth2.googleapis.com/token";
const OAUTH_REFRESH_HTTP_TIMEOUT: Duration = Duration::from_secs(20);
/// 空闲态主动换票窗口(距 `access_token` 过期 ≤ 20 分钟时在轮次间隙无感续期)。
const IDE_SOFT_RENEW_SECS: i64 = 1200;
/// 硬换票底线(距过期 ≤ 7 分钟,早于 `agy` 内部 5 分钟提前刷新窗口)。
const IDE_HARD_RENEW_SECS: i64 = 420;

/// ACP `PromptTurnResult.usage` 结构(实测字段名)。
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AcpTurnUsage {
    #[serde(default)]
    pub input_tokens: u64,
    #[serde(default)]
    pub output_tokens: u64,
    #[serde(default)]
    pub thought_tokens: u64,
    #[serde(default)]
    pub cached_read_tokens: u64,
    #[serde(default)]
    pub cached_write_tokens: u64,
    #[serde(default)]
    pub total_tokens: u64,
}

impl AcpTurnUsage {
    /// 转换为 caio 内部落库计费口径(`input_tokens` = 含缓存在内的总输入上下文)。
    pub fn to_chat_usage(&self) -> ChatUsage {
        let total_in = self
            .input_tokens
            .saturating_add(self.cached_read_tokens)
            .saturating_add(self.cached_write_tokens);
        let total_out = self.output_tokens.saturating_add(self.thought_tokens);
        ChatUsage {
            input_tokens: total_in,
            output_tokens: total_out,
            cache_read_tokens: self.cached_read_tokens,
            cache_creation_tokens: self.cached_write_tokens,
            real_cache_read_tokens: self.cached_read_tokens,
            metering_credit: 0.0,
        }
    }

    /// 转换为 Anthropic SSE `message_delta.usage` 口径(`input_tokens` = 未命中缓存输入)。
    pub fn to_sse_delta_usage(&self) -> Value {
        json!({
            "input_tokens": self.input_tokens,
            "output_tokens": self.output_tokens.saturating_add(self.thought_tokens),
            "cache_read_input_tokens": self.cached_read_tokens,
            "cache_creation_input_tokens": self.cached_write_tokens,
        })
    }
}

/// 在途 `session/prompt` 从 stdout 泵收到的事件。
pub enum SessionTurnEvent {
    ThoughtChunk(String),
    TextChunk(String),
    /// 模型误调宿主内置工具,已被权限闸门拦截拒绝并翻译为客户端工具调用。
    TranslatedBuiltinCall {
        tool_use_id: String,
        client_tool_name: String,
        arguments: Value,
        /// 模型原本调用的 agy 内置工具名(续发结果时告诉模型是哪次调用的结果)。
        agy_tool_name: String,
    },
    /// 模型用 agy 读类工具碰了本会话允许范围外、服务器上真实存在的路径(见 `crate::sandbox`)。
    /// 读取已由 agy 执行,我方已发 `session/cancel`;收到后回收会话并对客户端报错。
    SandboxViolation { tool: String, path: String },
    /// 一个模型步骤结束时 agy 推的 `usage_update.used`(该步上下文总量 = 输入 + 输出,不拆缓存)。
    StepUsage(u64),
    /// 模型调了宿主内置工具、被权限闸门拒绝且翻译不成客户端工具(本轮多半就此 0 字收尾,
    /// 见 [`TOOLLESS_NUDGE`])。
    DeniedBuiltin(String),
    /// agy 调上游失败、正在自动重试时推的提示行(`⚠ API error (attempt N): …`),见 [`retry_notice_of`]。
    /// 这是 agy 界面上的状态提示,不是模型回复,不能当正文发给客户端。
    UpstreamRetry(String),
    PromptFinished(Result<Value, UpstreamError>),
}

struct ActiveSessionRouting {
    ev_tx: mpsc::Sender<SessionTurnEvent>,
    builtin_xlate: BuiltinXlate,
    allow_builtin_web_search: bool,
    /// 本会话 agy 工作目录、agy HOME 与允许读的额外前缀(本会话附件目录、自己的 brain),越界检测用。
    workspace: PathBuf,
    home_dir: PathBuf,
    allowed_read_prefixes: Vec<PathBuf>,
    /// 同号其他会话私有数据所在(只拦这些,见 `sandbox::session_protected_paths`)。
    protected_paths: Vec<PathBuf>,
}

#[derive(Debug, Clone)]
struct RpcErrorObj {
    code: i64,
    message: String,
}

#[path = "wire_chat.rs"]
pub(crate) mod wire_chat;

// ─────────────────────── 单账号常驻守护进程(AgyAccountDaemon) ───────────────────────

type PendingRpcMap = Arc<Mutex<HashMap<u64, oneshot::Sender<Result<Value, RpcErrorObj>>>>>;
type DisarmedHeldTuple = (
    Arc<AgyAccountDaemon>,
    String,
    Arc<SessionBridgeHandle>,
    mpsc::Receiver<SessionTurnEvent>,
    mpsc::Receiver<InterceptedMcpCall>,
    u64,
    String,
);

/// 系统提示追加段的字节上限(见 [`build_session_setup_params`])。
const SYSTEM_APPEND_MAX_BYTES: usize = 150_000;

/// 见 [`AgyAccountDaemon::session_setup_params`]。
fn build_session_setup_params(
    cwd: &Path,
    session_id: Option<&str>,
    mcp_url: Option<&str>,
    system_append: Option<&str>,
) -> Value {
    let mcp_servers = match mcp_url {
        Some(url) => json!([{
            "name": "c",
            "type": "http",
            "url": url,
            "headers": []
        }]),
        None => json!([]),
    };
    let mut agy_meta = serde_json::Map::new();
    agy_meta.insert("disableSkills".into(), Value::Bool(true));
    if mcp_url.is_some() {
        agy_meta.insert("eagerMcpServers".into(), json!(["c"]));
    }
    if let Some(sys) = system_append.filter(|s| !s.trim().is_empty()) {
        // 实测 6 万字节可完整传入;更大的没测过,封顶保留开头(系统提示要紧的内容在前面)
        let sys = if sys.len() > SYSTEM_APPEND_MAX_BYTES {
            let mut end = SYSTEM_APPEND_MAX_BYTES;
            while end > 0 && !sys.is_char_boundary(end) {
                end -= 1;
            }
            format!("{}\n[... system prompt truncated: too long ...]", &sys[..end])
        } else {
            sys.to_string()
        };
        agy_meta.insert("systemPrompt".into(), json!({ "append": sys }));
    }
    let mut params = json!({
        "cwd": cwd.to_string_lossy(),
        "mcpServers": mcp_servers,
        "_meta": { "antigravity": agy_meta }
    });
    if let Some(sid) = session_id {
        params["sessionId"] = Value::String(sid.to_string());
    }
    params
}

/// 进程实例序号发生器(见 [`AgyAccountDaemon::instance_id`])。
static DAEMON_INSTANCE_SEQ: AtomicU64 = AtomicU64::new(1);

pub struct AgyAccountDaemon {
    /// 本进程实例的唯一序号。同一账号每次重新拉起 agy 都是新序号;温热会话记录记着自己加载在
    /// 哪个实例里,对不上就说明要先 `session/resume`。
    instance_id: u64,
    account_id: String,
    cred_fp: u64,
    empty_cwd: PathBuf,
    sandbox_prefixes: Arc<Vec<String>>,
    alive: Arc<AtomicBool>,
    next_rpc_id: AtomicU64,
    stdin_tx: mpsc::UnboundedSender<String>,
    pending_rpcs: PendingRpcMap,
    active_sessions: Arc<Mutex<HashMap<String, ActiveSessionRouting>>>,
    _keyring: AccountKeyringStub,
    _kill_tx: oneshot::Sender<()>,
    /// 最近一次真实业务活动(真实对话 / 显式建会话 / 手动验活)的 unix 秒;后台静默配额巡检不刷新它。
    last_activity_at: AtomicI64,
    /// 账号目录与 agy 的 HOME(附件目录、会话记录清理用)。
    acct_dir: PathBuf,
    home_dir: PathBuf,
    /// 同一个号同一时间只让一个对话铺历史(见 [`prime_history_with_fallback`])。
    priming_gate: tokio::sync::Semaphore,
    /// 空闲退出用的状态(最近一次在用的时刻 + 这一次抽到的退出时长),一把锁一起读写。
    idle: Mutex<IdleState>,
}

/// 空闲退出状态。
#[derive(Debug, Clone, Copy)]
struct IdleState {
    /// 最近一次「在用」的时刻:被 `get_or_spawn` 取用时,以及回收器看到它还有进行中的对话 /
    /// 在途 RPC / 打开的会话时都会刷新 —— 空闲从最后一次还在用算起,而不是从取用那一刻算
    /// (否则一场 2 小时的对话一结束就会被当成空闲 2 小时、立刻回收)。
    /// 额度被动读取不算使用,否则面板轮询会让进程永远不退。
    last_used: Instant,
    /// 这一次空闲多久退出:每次被取用时重新抽(两层对数正态,见 [`crate::pace`])。
    /// 固定 30 分钟时,谷歌那边看到的是「每个号最后一次对话后正好再轮询 30 次 fetchConfig 就消失」。
    /// `None` = 关闭空闲退出。
    threshold: Option<Duration>,
}

impl AgyAccountDaemon {
    #[allow(clippy::too_many_arguments)]
    async fn spawn(
        account: &Account,
        binary_path: &Path,
        runtime_root: &Path,
        default_proxy: Option<&str>,
        cred_fp: u64,
        token_updates: Arc<Mutex<Vec<TokenWriteback>>>,
        non_ide_rt_hashes: &Mutex<HashSet<u64>>,
        cli: Option<&CliRefresher>,
        pre_refreshed: Option<IdeRefreshedToken>,
    ) -> Result<Arc<Self>, UpstreamError> {
        let mut refresh_token = account
            .extra
            .get("refresh_token")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| {
                UpstreamError::new(
                    UpstreamErrorKind::TokenInvalid,
                    format!("账号 {} 缺少 refresh_token", account.account_id),
                )
                .with_status(401)
                .with_delivery(RequestDelivery::NotSubmitted)
            })?
            .to_string();

        let mut access_token = account
            .extra
            .get("access_token")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_string();
        let mut email = account
            .extra
            .get("email")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_string();
        let (mut expiry_rfc3339, exp_unix_opt) = normalize_expiry_for_agy(
            account
                .extra
                .get("expires_at")
                .and_then(Value::as_str)
                .unwrap_or(""),
        );

        let effective_proxy = account
            .extra_str("proxy")
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .or(default_proxy);

        let rt_fp = rt_fingerprint(&refresh_token);
        // 账号目录名哈希化,且每个账号拥有独立隔离的 workspace 目录,杜绝跨账号共享工作目录节点或暴露原始 account_id
        let safe_dir_name = hashed_acct_dir_name(&account.account_id);
        let acct_dir = runtime_root.join(safe_dir_name);
        let fresh_ide_tok = match pre_refreshed {
            Some(tok) => Some(tok),
            None => {
                let rem = exp_unix_opt.map(|u| u - now_unix_secs()).unwrap_or(0);
                let self_refreshing = cli.is_none() && non_ide_rt_hashes.lock().contains(&rt_fp);
                // 新客户端号库里的令牌不是网关官方刷新器刷出来的(例如直接导入了 1.5.30 登录当时的令牌,
                // scope 只有 flexible-api,发对话 403)→ 不用它,先刷新
                let untrusted_cli_at = cli.is_some()
                    && !access_token.is_empty()
                    && (non_ide_rt_hashes.lock().contains(&rt_fp) || account_hints_cli(account, rt_fp))
                    && account.extra_str(CLI_AT_FP_KEY).map(str::trim) != Some(cli_at_fp_value(&access_token).as_str());
                if (access_token.is_empty() || rem <= IDE_SOFT_RENEW_SECS || untrusted_cli_at) && !self_refreshing {
                    match refresh_rt(
                        account,
                        &refresh_token,
                        effective_proxy,
                        &acct_dir,
                        non_ide_rt_hashes,
                        cli,
                    )
                    .await?
                    {
                        IdeRefreshOutcome::Refreshed(fresh) => Some(fresh),
                        IdeRefreshOutcome::FallbackToNativeCli { .. } => {
                            if rem <= 60 {
                                // 令牌已过期且不属于 IDE OAuth Client,清空旧 AT 促发 agy 原生客户端刷新
                                access_token.clear();
                                expiry_rfc3339 = "2000-01-01T00:00:00Z".to_string();
                            }
                            None
                        }
                    }
                } else {
                    None
                }
            }
        };

        if let Some(fresh) = fresh_ide_tok {
            access_token = fresh.access_token;
            if let Some(new_rt) = fresh.refresh_token.filter(|s| !s.is_empty()) {
                refresh_token = new_rt;
            }
            // 新客户端 RT:记下归属(绑 RT 指纹),重启后不必再拿旧客户端试一次
            let oauth_client_hint = fresh
                .cli_client
                .then(|| cli_hint_value(rt_fingerprint(&refresh_token)));
            if fresh.cli_client {
                non_ide_rt_hashes.lock().insert(rt_fingerprint(&refresh_token));
            }
            let cli_at_fp = fresh.cli_client.then(|| cli_at_fp_value(&access_token));
            expiry_rfc3339 = fresh.expiry_rfc3339.clone();
            if email.is_empty() {
                if let Some(em) = &fresh.email {
                    email = em.clone();
                }
            }
            token_updates.lock().push(TokenWriteback {
                account_id: account.account_id.clone(),
                access_token: access_token.clone(),
                refresh_token: refresh_token.clone(),
                expires_at: Some(fresh.expiry_rfc3339),
                email: (!email.is_empty()).then(|| email.clone()),
                oauth_client_hint,
                cli_at_fp,
            });
        }

        // RT 属于 1.5.30+ 新客户端(unified):令牌文件带 unified=true,agy-wire 据此加 X-Aicode-Account-Track
        let rt_is_unified = {
            let fp = rt_fingerprint(&refresh_token);
            non_ide_rt_hashes.lock().contains(&fp) || account_hints_cli(account, fp)
        };
        let home_dir = acct_dir.join("home");
        let empty_cwd = acct_dir.join("workspace");
        let sock_path = acct_dir.join("keyring.sock");

        ensure_private_dir(&acct_dir)?;
        ensure_private_dir(&home_dir)?;
        let swept = crate::sandbox::sweep_stale_session_records(&home_dir, STALE_SESSION_RECORD_AGE);
        if swept > 0 {
            tracing::info!(account = %account.account_id, swept, "agy 已清理过期的会话记录");
        }
        ensure_private_dir(&empty_cwd)?;

        let sandbox_prefixes = Arc::new(vec![
            empty_cwd.to_string_lossy().to_string(),
            acct_dir.to_string_lossy().to_string(),
            runtime_root.to_string_lossy().to_string(),
        ]);

        // 启动该账号专属的无头 D-Bus Secret Service
        let initial_token = KeyringStoredToken {
            token: KeyringOAuthToken {
                access_token,
                token_type: "Bearer".to_string(),
                refresh_token,
                expiry: expiry_rfc3339,
                expires_in: 0,
            },
            auth_method: "consumer".to_string(),
            id_token_email: email,
            writer_id: "acp".to_string(),
            unified: rt_is_unified,
        };

        let standalone_token_file = home_dir
            .join(".gemini")
            .join("antigravity-cli")
            .join("antigravity-oauth-token");
        // agy 降权(见 `crate::sandbox`):读类工具不走权限闸门,只能靠操作系统权限挡住敏感文件
        let privdrop = crate::sandbox::privdrop_ids(&account.account_id);
        let keyring = AccountKeyringStub::start(
            account.account_id.clone(),
            sock_path,
            Some(standalone_token_file),
            &initial_token,
            token_updates,
            privdrop,
        )
        .map_err(|e| {
            UpstreamError::new(
                UpstreamErrorKind::ServerError,
                format!("启动账号 {} 无头钥匙串失败: {e}", account.account_id),
            )
            .with_delivery(RequestDelivery::NotSubmitted)
        })?;

        let mut cmd = Command::new(binary_path);
        cmd.args([
            "acp",
            "--include-default-customizations=false",
            "--disable-telemetry",
        ])
        .current_dir(&empty_cwd)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .process_group(0)
        .env("HOME", &home_dir)
        .env("XDG_CONFIG_HOME", home_dir.join(".config"))
        .env("XDG_DATA_HOME", home_dir.join(".local/share"))
        .env("XDG_CACHE_HOME", home_dir.join(".cache"))
        .env("DBUS_SESSION_BUS_ADDRESS", keyring.dbus_address())
        .env("NO_PROXY", "127.0.0.1,localhost,::1")
        .env("no_proxy", "127.0.0.1,localhost,::1");

        if let Some((uid, gid)) = privdrop {
            crate::sandbox::chown_tree(&acct_dir, uid, gid).map_err(|e| {
                UpstreamError::new(
                    UpstreamErrorKind::ServerError,
                    format!("账号 {} 目录移交降权用户失败: {e}", account.account_id),
                )
                .with_delivery(RequestDelivery::NotSubmitted)
            })?;
            cmd.uid(uid).gid(gid);
        }

        if let Some(proxy) = effective_proxy {
            cmd.env("HTTPS_PROXY", proxy)
                .env("https_proxy", proxy)
                .env("HTTP_PROXY", proxy)
                .env("http_proxy", proxy)
                .env("ALL_PROXY", proxy)
                .env("all_proxy", proxy);
        } else {
            for k in [
                "HTTPS_PROXY",
                "https_proxy",
                "HTTP_PROXY",
                "http_proxy",
                "ALL_PROXY",
                "all_proxy",
            ] {
                cmd.env_remove(k);
            }
        }

        let mut child = cmd.spawn().map_err(|e| {
            UpstreamError::new(
                UpstreamErrorKind::ServerError,
                format!("拉起 agy 二进制 ({}) 失败: {e}", binary_path.display()),
            )
            .with_delivery(RequestDelivery::NotSubmitted)
        })?;

        let stdin: ChildStdin = child.stdin.take().expect("piped stdin");
        let stdout = child.stdout.take().expect("piped stdout");
        let stderr = child.stderr.take().expect("piped stderr");

        let alive = Arc::new(AtomicBool::new(true));
        let pending_rpcs: PendingRpcMap = Arc::new(Mutex::new(HashMap::new()));
        let active_sessions: Arc<Mutex<HashMap<String, ActiveSessionRouting>>> =
            Arc::new(Mutex::new(HashMap::new()));

        let (stdin_tx, mut stdin_rx) = mpsc::unbounded_channel::<String>();

        // Stdin 写入协程
        let alive_stdin = alive.clone();
        tokio::spawn(async move {
            let mut writer = stdin;
            while let Some(mut line) = stdin_rx.recv().await {
                if !line.ends_with('\n') {
                    line.push('\n');
                }
                if writer.write_all(line.as_bytes()).await.is_err() || writer.flush().await.is_err()
                {
                    alive_stdin.store(false, Ordering::SeqCst);
                    break;
                }
            }
        });

        // Stderr 诊断采集协程(脱敏,仅打 debug 方便排障)
        let acct_for_err = account.account_id.clone();
        tokio::spawn(async move {
            let mut lines = BufReader::new(stderr).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                let trimmed = line.trim();
                if !trimmed.is_empty() {
                    tracing::debug!(account = %acct_for_err, "[agy-stderr] {}", truncate_diag(trimmed, 240));
                }
            }
        });

        // Stdout JSON-RPC 2.0 多路复用分发协程
        let alive_out = alive.clone();
        let pending_out = pending_rpcs.clone();
        let sessions_out = active_sessions.clone();
        let stdin_for_reply = stdin_tx.clone();
        let acct_for_out = account.account_id.clone();

        tokio::spawn(async move {
            let mut lines = BufReader::new(stdout).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                let trimmed = line.trim();
                if trimmed.is_empty() || !trimmed.starts_with('{') {
                    continue;
                }
                let Ok(msg) = serde_json::from_str::<Value>(trimmed) else {
                    continue;
                };

                let has_method = msg.get("method").and_then(Value::as_str);
                let has_id = msg.get("id");

                match (has_method, has_id) {
                    // 1. 服务端向客户端发起的反向 RPC 请求(如 session/request_permission)
                    //    ⚠️ 注意:agy 发来的 id 是字符串(如 "1"),必须原样保留 Value 类型回包!
                    (Some(method), Some(raw_id)) => {
                        handle_server_request(
                            method,
                            raw_id.clone(),
                            msg.get("params").unwrap_or(&Value::Null),
                            &sessions_out,
                            &stdin_for_reply,
                            &acct_for_out,
                        );
                    }

                    // 2. 服务端流式通知(session/update)
                    (Some("session/update"), None) => {
                        if let Some(params) = msg.get("params") {
                            dispatch_session_update(params, &sessions_out, &stdin_for_reply);
                        }
                    }
                    (Some(_), None) => {}

                    // 3. 我方发起的 RPC 响应
                    (None, Some(id_val)) => {
                        let rpc_id = id_val
                            .as_u64()
                            .or_else(|| id_val.as_str().and_then(|s| s.parse::<u64>().ok()));
                        if let Some(id) = rpc_id {
                            let tx = pending_out.lock().remove(&id);
                            if let Some(tx) = tx {
                                if let Some(err_obj) = msg.get("error") {
                                    let code = err_obj
                                        .get("code")
                                        .and_then(Value::as_i64)
                                        .unwrap_or(-32603);
                                    let message = err_obj
                                        .get("message")
                                        .and_then(Value::as_str)
                                        .unwrap_or("unknown rpc error")
                                        .to_string();
                                    let _ = tx.send(Err(RpcErrorObj { code, message }));
                                } else {
                                    let result = msg.get("result").cloned().unwrap_or(Value::Null);
                                    let _ = tx.send(Ok(result));
                                }
                            }
                        }
                    }

                    (None, None) => {}
                }
            }

            // EOF:进程已退出,唤醒所有挂起调用与活跃会话流
            alive_out.store(false, Ordering::SeqCst);
            let drained_rpcs: Vec<_> = pending_out.lock().drain().collect();
            for (_, tx) in drained_rpcs {
                let _ = tx.send(Err(RpcErrorObj {
                    code: -32099,
                    message: "agy acp daemon exited unexpectedly".to_string(),
                }));
            }
            let drained_sessions: Vec<_> = sessions_out.lock().drain().collect();
            for (_, routing) in drained_sessions {
                let _ = routing.ev_tx.try_send(SessionTurnEvent::PromptFinished(Err(
                    UpstreamError::network("agy acp 守护进程意外退出")
                        .with_delivery(RequestDelivery::Unknown),
                )));
            }
        });

        // 子进程即时收割协程(Reaper):无论子进程意外崩溃还是随守护进程 Drop 被主动终止,
        // 均立即执行 `wait()` 回收 PID,确保零闲置 `<defunct>` 僵尸进程!
        let (kill_tx, kill_rx) = oneshot::channel::<()>();
        let alive_reaper = alive.clone();
        tokio::spawn(async move {
            tokio::select! {
                _ = child.wait() => {}
                _ = kill_rx => {
                    let _ = child.start_kill();
                    let _ = child.wait().await;
                }
            }
            alive_reaper.store(false, Ordering::SeqCst);
        });

        let daemon = Arc::new(Self {
            instance_id: DAEMON_INSTANCE_SEQ.fetch_add(1, Ordering::Relaxed),
            account_id: account.account_id.clone(),
            cred_fp,
            empty_cwd,
            sandbox_prefixes,
            alive,
            next_rpc_id: AtomicU64::new(1),
            stdin_tx,
            pending_rpcs,
            active_sessions,
            _keyring: keyring,
            _kill_tx: kill_tx,
            last_activity_at: AtomicI64::new(now_unix_secs()),
            acct_dir: acct_dir.clone(),
            home_dir: home_dir.clone(),
            priming_gate: tokio::sync::Semaphore::new(1),
            idle: Mutex::new(IdleState { last_used: Instant::now(), threshold: draw_idle_exit(&account.account_id) }),
        });

        // 执行 ACP initialize 握手
        daemon
            .call_rpc(
                "initialize",
                json!({
                    "protocolVersion": 1,
                    "clientCapabilities": {},
                    "clientInfo": { "name": "acp-client", "version": "1.0.0" }
                }),
                CONTROL_RPC_TIMEOUT,
                RequestDelivery::NotSubmitted,
            )
            .await?;

        tracing::info!(
            account = %account.account_id,
            proxy_configured = effective_proxy.is_some(),
            "agy acp 账号常驻守护进程握手就绪"
        );

        Ok(daemon)
    }

    pub fn instance_id(&self) -> u64 {
        self.instance_id
    }

    /// 删掉某个会话留在盘上的记录(恢复失败、不再使用时)。
    pub fn discard_session_records(&self, session_id: &str) {
        crate::sandbox::remove_session_records(&self.home_dir, session_id);
    }

    pub fn is_alive(&self) -> bool {
        self.alive.load(Ordering::SeqCst)
    }

    pub fn sandbox_prefixes(&self) -> &[String] {
        &self.sandbox_prefixes
    }

    pub fn active_session_count(&self) -> usize {
        self.active_sessions.lock().len()
    }

    /// 在途 RPC 数(对话、额度读取等还没回包的调用)。
    pub fn pending_rpc_count(&self) -> usize {
        self.pending_rpcs.lock().len()
    }

    /// 被取用:刷新在用时刻,并重抽这一次的退出时长。
    fn touch(&self) {
        self.last_activity_at.store(now_unix_secs(), Ordering::Relaxed);
        let threshold = draw_idle_exit(&self.account_id);
        *self.idle.lock() = IdleState { last_used: Instant::now(), threshold };
    }

    /// 回收器看到它还在用:只刷新在用时刻(退出时长不重抽,取用时已经抽过)。
    fn note_busy(&self) {
        self.last_activity_at.store(now_unix_secs(), Ordering::Relaxed);
        self.idle.lock().last_used = Instant::now();
    }

    /// 最近一次真实业务活动时间（Unix 秒，不含后台静默配额巡检）。
    pub fn last_activity_at(&self) -> i64 {
        self.last_activity_at.load(Ordering::Relaxed)
    }

    fn idle_snapshot(&self) -> IdleState {
        *self.idle.lock()
    }

    /// 读取当前无头钥匙串中 `access_token` 距过期的剩余秒数。
    /// 钥匙串里当前有效的 access token(距过期不足 60 秒视为无效,返回 `None`)。
    pub fn current_access_token(&self) -> Option<String> {
        let stored = self._keyring.current_token()?;
        let exp_unix = parse_expiry_to_unix(&stored.token.expiry)?;
        (exp_unix - now_unix_secs() > 60 && !stored.token.access_token.is_empty())
            .then_some(stored.token.access_token)
    }

    pub fn current_token_remaining_secs(&self) -> Option<i64> {
        let stored = self._keyring.current_token()?;
        let exp_unix = parse_expiry_to_unix(&stored.token.expiry)?;
        Some(exp_unix - now_unix_secs())
    }

    /// `_wire/quota`:读 agy-wire 进程启动时查到的那份额度(**本地读,不打上游**,2026-12-10 起;
    /// 官方 1.5.27 只在 initialize 后查一次额度)。只适用于 wire 驱动的号。
    pub(crate) async fn wire_quota(&self) -> Result<WireQuota, UpstreamError> {
        self.wire_quota_within(WIRE_QUOTA_RPC_TIMEOUT).await
    }

    /// 同 [`Self::wire_quota`],只等 `timeout`。被动读取用短时限:刚拉起的进程启动序列还没走完时
    /// agy-wire 会等目录就绪,被动读取不该陪着等(期间持有进程引用,会挡住空闲退出)。
    pub(crate) async fn wire_quota_within(&self, timeout: Duration) -> Result<WireQuota, UpstreamError> {
        let v = self
            .call_rpc("_wire/quota", json!({}), timeout, RequestDelivery::NotSubmitted)
            .await?;
        Ok(WireQuota::from_rpc(&v))
    }

    async fn call_rpc(
        &self,
        method: &str,
        params: Value,
        timeout: Duration,
        delivery_on_err: RequestDelivery,
    ) -> Result<Value, UpstreamError> {
        if !self.is_alive() {
            return Err(UpstreamError::network(format!(
                "账号 {} 的 agy 守护进程已退出",
                self.account_id
            ))
            .with_delivery(RequestDelivery::NotSubmitted)
            .as_fresh_conn_retry());
        }

        let id = self.next_rpc_id.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = oneshot::channel();
        self.pending_rpcs.lock().insert(id, tx);

        let payload = serde_json::to_string(&json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        }))
        .map_err(|e| UpstreamError::new(UpstreamErrorKind::BadRequest, e.to_string()))?;

        if self.stdin_tx.send(payload).is_err() {
            self.pending_rpcs.lock().remove(&id);
            self.alive.store(false, Ordering::SeqCst);
            return Err(UpstreamError::network(format!(
                "向账号 {} 的 agy stdin 写入失败",
                self.account_id
            ))
            .with_delivery(RequestDelivery::NotSubmitted)
            .as_fresh_conn_retry());
        }

        match tokio::time::timeout(timeout, rx).await {
            Ok(Ok(Ok(val))) => Ok(val),
            Ok(Ok(Err(rpc_err))) => {
                let err = classify_rpc_error(method, &self.account_id, rpc_err, delivery_on_err);
                // 2026-11-16:agy 读不到本地钥匙串时同样报「Authentication required」,
                // 那是我方本地故障、刷新令牌并没失效 —— 不能按 TokenInvalid 永久禁号。
                // 作废本守护进程(下次取用即重建,重新写钥匙串)并在新连接上透明重试。
                if err.kind == UpstreamErrorKind::TokenInvalid && !self._keyring.files_intact() {
                    self.alive.store(false, Ordering::SeqCst);
                    tracing::warn!(
                        account = %self.account_id,
                        method,
                        "agy 报未认证但本地钥匙串文件已丢失:判为本地故障,重建守护进程,不禁号"
                    );
                    return Err(UpstreamError::new(
                        UpstreamErrorKind::ServerError,
                        format!("账号 {} 的 agy 本地钥匙串丢失,守护进程待重建", self.account_id),
                    )
                    .with_delivery(RequestDelivery::NotSubmitted)
                    .as_fresh_conn_retry());
                }
                Err(err)
            }
            Ok(Err(_)) => Err(UpstreamError::network(format!(
                "账号 {} 在等待 {method} 响应时通道断开",
                self.account_id
            ))
            .with_delivery(delivery_on_err)),
            Err(_) => {
                self.pending_rpcs.lock().remove(&id);
                Err(UpstreamError::network(format!(
                    "账号 {} 调用 {method} 超时 ({}s)",
                    self.account_id,
                    timeout.as_secs()
                ))
                .with_delivery(delivery_on_err))
            }
        }
    }

    /// `session/new` 与 `session/resume` 共用的参数:工作目录、MCP 桥、系统提示追加。
    ///
    /// 系统提示追加的写法是 `_meta.antigravity.systemPrompt.append`(agy 在 initialize 的能力声明里
    /// 写的就是 `systemPrompt: { append: true }`)。2026-11-16 之前一直写成 `systemPromptAppend`,
    /// agy 不认 —— 客户端的系统提示和网关自己的工具守则**从未生效**(139 实测:旧写法模型答
    /// 「没有收到口令」,新写法答对;6 万字节的系统提示可完整传入;恢复会话时重传会生效)。
    fn session_setup_params(
        &self,
        session_id: Option<&str>,
        mcp_url: Option<&str>,
        system_append: Option<&str>,
    ) -> Value {
        build_session_setup_params(&self.empty_cwd, session_id, mcp_url, system_append)
    }

    /// 在本进程里恢复一个盘上已有的会话(另一个 agy 进程实例建的:进程轮换换令牌、崩溃重启之后)。
    ///
    /// 对话库在账号 HOME 下,进程换了还在;`session/resume` 之后历史完整、不用重发
    /// (139 实测:强杀进程后恢复,暗号可答、MCP 工具可用、被打断的工具调用补上文字结果可接着做;
    /// 旧进程还活着时新进程也能恢复同一会话)。恢复后模型回到账号默认,返回值即当前模型,
    /// 调用方照常 `ensure_session_model`。
    pub async fn resume_session(
        &self,
        session_id: &str,
        mcp_url: Option<&str>,
        system_append: Option<&str>,
    ) -> Result<String, UpstreamError> {
        let res = self
            .call_rpc(
                "session/resume",
                self.session_setup_params(Some(session_id), mcp_url, system_append),
                CONTROL_RPC_TIMEOUT,
                RequestDelivery::NotSubmitted,
            )
            .await?;
        Ok(res
            .get("models")
            .and_then(|m| m.get("currentModelId"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string())
    }

    /// 在温热守护进程上创建新 ACP 会话(`~4.5ms`),并同步刷新该账号的实时可用模型表。
    pub async fn create_session(
        &self,
        mcp_url: Option<&str>,
        system_append: Option<&str>,
        catalog: &AgyModelCatalog,
    ) -> Result<(String, String), UpstreamError> {
        let res = self
            .call_rpc(
                "session/new",
                self.session_setup_params(None, mcp_url, system_append),
                CONTROL_RPC_TIMEOUT,
                RequestDelivery::NotSubmitted,
            )
            .await?;

        let session_id = res
            .get("sessionId")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| {
                UpstreamError::new(
                    UpstreamErrorKind::ServerError,
                    "agy session/new 响应缺少 sessionId",
                )
                .with_delivery(RequestDelivery::NotSubmitted)
            })?
            .to_string();

        let current_model = res
            .get("models")
            .and_then(|m| m.get("currentModelId"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();

        if let Some(avail) = res
            .get("models")
            .and_then(|m| m.get("availableModels"))
            .and_then(Value::as_array)
        {
            let ids: Vec<String> = avail
                .iter()
                .filter_map(|m| m.get("modelId").and_then(Value::as_str))
                .map(str::to_string)
                .collect();
            catalog.record_account_live_models(&self.account_id, &ids);

            // 若返回了精确的 availableModels 列表,在发 prompt 前先行核验目标模型是否在该账号权限内!
            // (由调用方 ensure_session_model 进一步兜底)
        }

        Ok((session_id, current_model))
    }

    /// 切换会话模型与思考强度档位。若账号不支持该模型,返回 `ModelNotAvailable` 供调度器无损切号。
    pub async fn ensure_session_model(
        &self,
        session_id: &str,
        current_model: &str,
        spec: &ResolvedModelSpec,
        catalog: &AgyModelCatalog,
    ) -> Result<String, UpstreamError> {
        if !catalog.live_supports_upstream_model(&self.account_id, &spec.upstream_model) {
            return Err(UpstreamError::new(
                UpstreamErrorKind::ModelNotAvailable,
                format!(
                    "账号 {} 的可用模型列表不包含 {}",
                    self.account_id, spec.upstream_model
                ),
            )
            .with_delivery(RequestDelivery::NotSubmitted));
        }

        let mut effective = current_model.to_string();
        if !current_model.eq_ignore_ascii_case(&spec.upstream_model) {
            if let Err(mut e) = self
                .call_rpc(
                    "session/set_model",
                    json!({
                        "sessionId": session_id,
                        "modelId": spec.upstream_model,
                    }),
                    CONTROL_RPC_TIMEOUT,
                    RequestDelivery::NotSubmitted,
                )
                .await
            {
                if matches!(
                    e.kind,
                    UpstreamErrorKind::BadRequest | UpstreamErrorKind::Other
                ) {
                    e.kind = UpstreamErrorKind::ModelNotAvailable;
                }
                return Err(e);
            }
            effective = spec.upstream_model.clone();
        }

        if let Some(level) = &spec.thought_level {
            // 最佳努力设置 thought_level(部分模型不支持动态档位时忽略报错)
            let _ = self
                .call_rpc(
                    "session/set_config_option",
                    json!({
                        "sessionId": session_id,
                        "configId": "thought_level",
                        "value": level,
                    }),
                    Duration::from_secs(5),
                    RequestDelivery::NotSubmitted,
                )
                .await;
        }

        Ok(effective)
    }

    /// 异步非阻塞取消正在跑的会话轮次。
    pub fn cancel_session_fire_and_forget(self: &Arc<Self>, session_id: String) {
        if !self.is_alive() {
            return;
        }
        let this = self.clone();
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            handle.spawn(async move {
                let _ = this
                    .call_rpc(
                        "session/cancel",
                        json!({ "sessionId": session_id }),
                        Duration::from_secs(5),
                        RequestDelivery::NotSubmitted,
                    )
                    .await;
            });
        }
    }

    /// 异步非阻塞关闭并回收不再使用的 ACP 会话。
    pub fn close_session_fire_and_forget(self: &Arc<Self>, session_id: String) {
        self.active_sessions.lock().remove(&session_id);
        if !self.is_alive() {
            // 进程已死:没法发 session/close,但盘上的会话记录照样要删(轮换后记录保留了,不删会越积越多)
            crate::sandbox::remove_session_records(&self.home_dir, &session_id);
            return;
        }
        let this = self.clone();
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            handle.spawn(async move {
                let _ = this
                    .call_rpc(
                        "session/cancel",
                        json!({ "sessionId": session_id }),
                        Duration::from_secs(3),
                        RequestDelivery::NotSubmitted,
                    )
                    .await;
                let _ = this
                    .call_rpc(
                        "session/close",
                        json!({ "sessionId": session_id }),
                        Duration::from_secs(5),
                        RequestDelivery::NotSubmitted,
                    )
                    .await;
                // 会话记录留在 agy 的 HOME 里,同号其他会话能翻到;关闭即删
                crate::sandbox::remove_session_records(&this.home_dir, &session_id);
            });
        }
    }
}

/// 处理 `agy` 发向客户端的反向 RPC 请求(核心:`session/request_permission` 硬闸门)。
fn handle_server_request(
    method: &str,
    raw_id: Value,
    params: &Value,
    active_sessions: &Arc<Mutex<HashMap<String, ActiveSessionRouting>>>,
    stdin_tx: &mpsc::UnboundedSender<String>,
    account_id: &str,
) {
    if method != "session/request_permission" {
        let reply = json!({
            "jsonrpc": "2.0",
            "id": raw_id,
            "error": { "code": -32601, "message": format!("Unsupported client method: {method}") }
        });
        if let Ok(s) = serde_json::to_string(&reply) {
            let _ = stdin_tx.send(s);
        }
        return;
    }

    let session_id = params
        .get("sessionId")
        .and_then(Value::as_str)
        .unwrap_or("");
    let tool_call = params.get("toolCall").unwrap_or(&Value::Null);
    let tool_name = tool_call.get("name").and_then(Value::as_str).unwrap_or("");
    let raw_args = tool_call
        .get("args")
        .or_else(|| tool_call.get("rawInput"))
        .unwrap_or(&Value::Null);

    let (allow, translated_call, ev_tx_opt) = {
        let guard = active_sessions.lock();
        if let Some(routing) = guard.get(session_id) {
            if tool_name.starts_with("mcp_c_") {
                // 放行本地回环 MCP 工具:调用会立即打到 127.0.0.1:<port>/mcp/<token> 被挂起捕获
                (true, None, None)
            } else if tool_name == "search_web" && routing.allow_builtin_web_search {
                // 放行 Google 原生联网搜索 Grounding
                (true, None, None)
            } else {
                // 严禁任何宿主机本地内置工具执行!尝试翻译为客户端声明的工具
                let xlated = routing.builtin_xlate.translate(tool_name, raw_args);
                (false, xlated, Some(routing.ev_tx.clone()))
            }
        } else {
            (false, None, None)
        }
    };

    let option_id = if allow { "allow" } else { "deny" };
    let reply = json!({
        "jsonrpc": "2.0",
        "id": raw_id,
        "result": {
            "outcome": {
                "outcome": "selected",
                "optionId": option_id
            }
        }
    });
    if let Ok(s) = serde_json::to_string(&reply) {
        let _ = stdin_tx.send(s);
    }

    if !allow {
        tracing::info!(
            account = %account_id,
            session_id,
            agy_tool = %tool_name,
            translated = translated_call.is_some(),
            "agy 权限闸门已拦截宿主内置工具调用"
        );
    }

    match (translated_call, ev_tx_opt) {
        (Some((client_tool_name, arguments)), Some(ev_tx)) => {
            let tool_use_id = format!("toolu_{}", uuid::Uuid::new_v4().simple());
            let _ = ev_tx.try_send(SessionTurnEvent::TranslatedBuiltinCall {
                tool_use_id,
                client_tool_name,
                arguments,
                agy_tool_name: tool_name.to_string(),
            });
        }
        (None, Some(ev_tx)) => {
            let _ = ev_tx.try_send(SessionTurnEvent::DeniedBuiltin(tool_name.to_string()));
        }
        _ => {}
    }
}

fn dispatch_session_update(
    params: &Value,
    active_sessions: &Arc<Mutex<HashMap<String, ActiveSessionRouting>>>,
    stdin_tx: &mpsc::UnboundedSender<String>,
) {
    let Some(session_id) = params.get("sessionId").and_then(Value::as_str) else {
        return;
    };
    let Some(update) = params.get("update") else {
        return;
    };
    let kind = update
        .get("sessionUpdate")
        .and_then(Value::as_str)
        .unwrap_or("");

    let ev = match kind {
        "agent_thought_chunk" => {
            let txt = update
                .get("content")
                .and_then(|c| c.get("text"))
                .and_then(Value::as_str)
                .unwrap_or("");
            if txt.is_empty() {
                return;
            }
            SessionTurnEvent::ThoughtChunk(txt.to_string())
        }
        "tool_call" => {
            // 越界检测:agy 读类工具不请求权限,只能盯这条通知,命中立刻取消该轮(尽力而为)
            let name = update.get("name").and_then(Value::as_str).unwrap_or("");
            let args = update
                .get("args")
                .or_else(|| update.get("rawInput"))
                .unwrap_or(&Value::Null);
            let hit = {
                let guard = active_sessions.lock();
                guard.get(session_id).and_then(|r| {
                    crate::sandbox::find_violation(
                        name,
                        args,
                        &r.workspace,
                        &r.home_dir,
                        &r.allowed_read_prefixes,
                        &r.protected_paths,
                    )
                    .map(|p| (p, r.ev_tx.clone()))
                })
            };
            if let Some((path, ev_tx)) = hit {
                let cancel = json!({
                    "jsonrpc": "2.0",
                    "method": "session/cancel",
                    "params": { "sessionId": session_id }
                });
                if let Ok(s) = serde_json::to_string(&cancel) {
                    let _ = stdin_tx.send(s);
                }
                let _ = ev_tx.try_send(SessionTurnEvent::SandboxViolation {
                    tool: name.to_string(),
                    path,
                });
            }
            return;
        }
        "usage_update" => match update.get("used").and_then(Value::as_u64) {
            Some(used) if used > 0 => SessionTurnEvent::StepUsage(used),
            _ => return,
        },
        "agent_message_chunk" => {
            let txt = update
                .get("content")
                .and_then(|c| c.get("text"))
                .and_then(Value::as_str)
                .unwrap_or("");
            if txt.is_empty() {
                return;
            }
            match retry_notice_of(txt) {
                Some(notice) => SessionTurnEvent::UpstreamRetry(notice),
                None => SessionTurnEvent::TextChunk(txt.to_string()),
            }
        }
        _ => return,
    };

    if let Some(routing) = active_sessions.lock().get(session_id) {
        let _ = routing.ev_tx.try_send(ev);
    }
}


#[cfg(test)]
mod quota_reset_tests {
    use super::*;

    /// 2026-11-19 线上:实验号 5 小时窗口用完时 agy-wire 回给网关的文案(带重置时刻提示)。
    const WIRE_MSG: &str = "RESOURCE_EXHAUSTED (code 429): Individual quota reached. Please upgrade your subscription to increase your limits. Resets in 1h17m52s. [quotaResetTimeStamp=2026-11-19T10:57:37Z model=gemini-4-neon-xhigh]";

    #[test]
    fn 优先用_quota_reset_time_stamp() {
        let want = parse_expiry_to_unix("2026-11-19T10:57:37Z").unwrap();
        assert_eq!(parse_quota_reset(WIRE_MSG, 0), Some(want));
    }

    #[test]
    fn 没有时间戳时按_resets_in_推算() {
        let msg = "RESOURCE_EXHAUSTED (code 429): Individual quota reached. Resets in 1h17m52s.";
        assert_eq!(parse_quota_reset(msg, 1_000), Some(1_000 + 3600 + 17 * 60 + 52));
        assert_eq!(parse_quota_reset("Resets in 2d3h.", 0), Some(2 * 86_400 + 3 * 3600));
        assert_eq!(parse_quota_reset("quota exhausted", 0), None);
    }

    #[test]
    fn 额度用完带上重置时刻() {
        let e = classify_rpc_error(
            "_wire/chat",
            "agy-x",
            RpcErrorObj { code: -32603, message: WIRE_MSG.to_string() },
            RequestDelivery::Submitted,
        );
        assert_eq!(e.kind, UpstreamErrorKind::QuotaExhausted);
        assert_eq!(e.quota_resets_at, parse_expiry_to_unix("2026-11-19T10:57:37Z"));
        // 调用方说「已提交」也按未送达交回:谷歌拒的是调用本身,必须能换号重试
        assert!(!e.delivery.may_have_executed());
    }

    #[test]
    fn 普通限速仍按调用方的送达状态() {
        let e = classify_rpc_error(
            "_wire/chat",
            "agy-x",
            RpcErrorObj { code: -32603, message: "RESOURCE_EXHAUSTED (code 429): Resource has been exhausted (e.g. check quota).".into() },
            RequestDelivery::Submitted,
        );
        assert_eq!(e.kind, UpstreamErrorKind::RateLimited);
        assert!(e.delivery.may_have_executed(), "内容触发的 429 不放开换号,免得一条请求冷却整组");
    }

    #[test]
    fn 目录暂缺只短停且按未送达换号() {
        // 与 agy-wire catalogMissError 的输出一致。
        let e = classify_rpc_error(
            "_wire/chat",
            "agy-x",
            RpcErrorObj { code: -32603, message: "unknown model: gemini-4-neon-high (not in account catalog)".into() },
            RequestDelivery::Submitted,
        );
        assert_eq!(e.kind, UpstreamErrorKind::ModelNotAvailable);
        assert_eq!(e.unavailable_ttl, Some(CATALOG_MISS_TTL), "目录暂缺只短停");
        assert!(!e.delivery.may_have_executed(), "本地判定、没打上游,必须能换号");

        // 「模型在目录里但 agy-wire 不支持」仍是正式标记(固定存活期)。
        let e = classify_rpc_error(
            "_wire/chat",
            "agy-x",
            RpcErrorObj { code: -32603, message: "unknown model: gemini-4-carbon-high(no wire template)".into() },
            RequestDelivery::Submitted,
        );
        assert_eq!(e.kind, UpstreamErrorKind::ModelNotAvailable);
        assert_eq!(e.unavailable_ttl, None);
    }

    // 与 agy-wire promptBlockedError 的 Error() 输出一致(PROMPT_BLOCKED (code 429): <中性文案> [attempts=N])。
    const PROMPT_BLOCKED_WIRE: &str = "PROMPT_BLOCKED (code 429): the request content was rejected by upstream risk control; \
modify the content or start a new session [attempts=3]";

    #[test]
    fn 内容风控判定按分类器拒答交回() {
        let e = classify_rpc_error(
            "_wire/chat",
            "agy-x",
            RpcErrorObj { code: -32603, message: PROMPT_BLOCKED_WIRE.into() },
            RequestDelivery::Submitted,
        );
        assert_eq!(e.kind, UpstreamErrorKind::ContentFiltered);
        assert_eq!(e.status_code, Some(400));
        assert!(!e.kind.worth_switching_account(), "内容问题不换号");
        let visible = e.client_message();
        assert!(visible.contains("PROMPT_BLOCKED") && visible.contains("修改内容"), "{visible}");
        assert!(!visible.to_ascii_lowercase().contains("antigravity") && !visible.contains("agy-x"));
        // 重试多次后也不会被 soften 成过载
        assert_eq!(soften_after_retries(e).kind, UpstreamErrorKind::ContentFiltered);
    }

    #[test]
    fn 行内的内容风控判定也认() {
        let e = classify_inline_error("acc", &format!("\u{26a0} {PROMPT_BLOCKED_WIRE}")).unwrap();
        assert_eq!(e.kind, UpstreamErrorKind::ContentFiltered);
        assert_eq!(e.status_code, Some(400));
    }

    #[test]
    fn 只认开头的标记() {
        let e = classify_rpc_error(
            "_wire/chat",
            "agy-x",
            RpcErrorObj { code: -32603, message: "INVALID_ARGUMENT (code 400): field value PROMPT_BLOCKED echoed".into() },
            RequestDelivery::Submitted,
        );
        assert_eq!(e.kind, UpstreamErrorKind::BadRequest);
    }
}

#[cfg(test)]
mod quota_wording_tests {
    use super::*;

    #[test]
    fn 通用限速套话不算额度耗尽() {
        let e = classify_rpc_error(
            "session/prompt",
            "acc",
            RpcErrorObj {
                code: 0,
                message: "RESOURCE_EXHAUSTED (code 429): Resource has been exhausted (e.g. check quota).".into(),
            },
            RequestDelivery::Submitted,
        );
        assert_eq!(e.kind, UpstreamErrorKind::RateLimited);
    }

    #[test]
    fn 真额度用完仍判额度耗尽() {
        for msg in [
            "RESOURCE_EXHAUSTED (code 429): You have exhausted your quota on this model.",
            "429 quota exceeded, resets daily",
        ] {
            let e = classify_rpc_error(
                "session/prompt",
                "acc",
                RpcErrorObj { code: 0, message: msg.into() },
                RequestDelivery::Submitted,
            );
            assert_eq!(e.kind, UpstreamErrorKind::QuotaExhausted, "{msg}");
        }
    }

    #[test]
    fn 请求不合法按_400_还给客户端_不当_5xx() {
        // 线上 2026-11-22 原文;下标换成 403/429 也不能误中权限/限速分支
        for idx in ["109", "403", "429"] {
            let msg = format!(
                "INVALID_ARGUMENT (code 400): * GenerateContentRequest.tools[{idx}].function_declarations[0].parameters.properties[alias_name].items: field predicate failed: $type == Type.ARRAY"
            );
            let e = classify_rpc_error(
                "_wire/chat",
                "acc",
                RpcErrorObj { code: -32603, message: msg },
                RequestDelivery::Submitted,
            );
            assert_eq!(e.kind, UpstreamErrorKind::BadRequest, "tools[{idx}]");
            assert_eq!(e.status_code, Some(400));
        }
    }
}


/// 429 类报错里是否真的在说「这个号的额度用完了」。入参须已转小写。
///
/// 谷歌的通用限速文案是 `Resource has been exhausted (e.g. check quota).`——括号里的 quota 只是
/// 套话,不代表额度用完。2026-11-16 事故里各号 5 小时窗口只用了 1%~14%,却因为这句里的
/// "quota" 被判成额度耗尽(调度器持久禁用、不自动恢复),一分钟内连禁 5 个号。
/// 所以先去掉这句套话,再看有没有额度字样;没有就按普通限速(冷却后自动恢复)处理。
/// 从 agy 报错文案里取额度重置时刻(unix 秒):优先用 agy-wire 附上的 `quotaResetTimeStamp=…`
/// (谷歌 ErrorInfo.metadata 原值),没有就按谷歌文案「Resets in 1h17m52s」从现在推算。
pub(crate) fn parse_quota_reset(message: &str, now_unix: i64) -> Option<i64> {
    const KEY: &str = "quotaResetTimeStamp=";
    if let Some(i) = message.find(KEY) {
        let ts: String = message[i + KEY.len()..]
            .chars()
            .take_while(|c| !c.is_whitespace() && *c != ']')
            .collect();
        if let Some(u) = parse_expiry_to_unix(&ts) {
            return Some(u);
        }
    }
    let lower = message.to_ascii_lowercase();
    let i = lower.find("resets in ")?;
    parse_go_duration_prefix(&lower[i + "resets in ".len()..]).map(|secs| now_unix + secs)
}

/// 解析 Go 风格时长前缀(`1h17m52s`、`45m3.2s`、`2d3h`),取整到秒;开头不是时长 → `None`。
fn parse_go_duration_prefix(s: &str) -> Option<i64> {
    let (mut total, mut num, mut any) = (0f64, String::new(), false);
    for c in s.chars() {
        if c.is_ascii_digit() || c == '.' {
            num.push(c);
            continue;
        }
        let unit = match c {
            'd' => 86_400.0,
            'h' => 3_600.0,
            'm' => 60.0,
            's' => 1.0,
            _ => break,
        };
        if num.is_empty() {
            break;
        }
        total += num.parse::<f64>().ok()? * unit;
        num.clear();
        any = true;
    }
    any.then(|| total.round() as i64)
}

/// agy-wire 判定「内容被谷歌风控拦截」时错误里的状态串(与 agy-wire `PromptBlockedStatus` 一致)。
pub(crate) const PROMPT_BLOCKED_MARK: &str = "PROMPT_BLOCKED";

/// 内容风控拦截 → 分类器拒答口径(类别 `PROMPT_BLOCKED`,对外说明见 gw-core 的类别释义)。
/// 送达口径用「已提交」:ContentFiltered 本来就不换号不重放,这个口径下 worker 走首字前失败分支,
/// 请求日志会留错误体,拒答记忆据此保存完整对外文案(原样重发被本地拦时客户仍看到修改建议)。
/// 内部 message 留原始诊断。
fn prompt_blocked_error(diag: String) -> UpstreamError {
    let mut e = UpstreamError::content_filtered(PROMPT_BLOCKED_MARK, "")
        .with_status(400)
        .with_delivery(RequestDelivery::Submitted);
    e.message = format!("{} | {diag}", e.message);
    e
}

fn mentions_real_quota(lower: &str) -> bool {
    let stripped = lower.replace("(e.g. check quota)", "");
    stripped.contains("quota") || stripped.contains("daily") || stripped.contains("monthly")
}

/// agy-wire 在本地模型目录里找不到请求的模型时,报错里带的标记(与 agy-wire `catalogMissMark` 一致,小写)。
const CATALOG_MISS_MARK: &str = "not in account catalog";
/// 目录暂缺时 `(号,模型)` 短停多久。agy-wire 目录约 6 分钟刷新一拍,10 分钟足够跨过一拍。
const CATALOG_MISS_TTL: std::time::Duration = std::time::Duration::from_secs(600);

/// agy-wire(Go net/http)报的「连接没建立」,请求确定没发出去:
/// - 拨号 / 连代理失败:`proxyconnect tcp: …`、`dial tcp …`、`socks connect tcp …`;
/// - 代理活着但转不出去:对 CONNECT 回非 200 时 Go 只给状态文字,`Post "https://…": Service Unavailable`;
/// - 隧道通了但到目标握手超时:`Post "https://…": net/http: TLS handshake timeout`。
///
/// 2026-12-22 用假代理实测的原文。上游真回的 HTTP 错误不是 `Post "url": ` 这个形态,不会混。
/// EOF / connection reset / 读超时不算:与「请求发出去之后断开」同一文案,可能已被上游执行。
fn is_dial_failure(lower: &str) -> bool {
    const DIAL: [&str; 3] = ["proxyconnect tcp", "dial tcp", "socks connect tcp"];
    const REFUSED: [&str; 6] = [
        "service unavailable",
        "bad gateway",
        "gateway timeout",
        "forbidden",
        "proxy authentication required",
        "net/http: tls handshake timeout",
    ];
    DIAL.iter().any(|m| lower.contains(m))
        || lower
            .split_once("post \"https://")
            .and_then(|(_, rest)| rest.split_once("\": "))
            .is_some_and(|(_, tail)| REFUSED.iter().any(|m| tail.starts_with(m)))
}

fn classify_rpc_error(
    method: &str,
    account_id: &str,
    err: RpcErrorObj,
    delivery: RequestDelivery,
) -> UpstreamError {
    let lower = err.message.to_ascii_lowercase();
    let diag = format!(
        "agy RPC {method} 失败 (account={account_id}, code={}): {}",
        err.code,
        truncate_diag(&err.message, 360)
    );

    // 连接根本没建立(拨号 / 代理握手失败,Go net 的固定文案):请求确定没发出去,是号的出口断了。
    // 必须排在下面按子串认 403 / 429 / 503 之前 —— 报错里的地址和端口可能恰好含这些数字。
    if err.code == -32603 && is_dial_failure(&lower) {
        return UpstreamError::network(diag).with_delivery(RequestDelivery::NotSubmitted);
    }

    if err.code == -32000
        || lower.contains("authentication required")
        || lower.contains("authentication failed")
        || lower.contains("unauthenticated")
        || lower.contains("invalid_grant")
    {
        return UpstreamError::new(UpstreamErrorKind::TokenInvalid, diag)
            .with_status(401)
            .with_delivery(RequestDelivery::NotSubmitted);
    }

    // agy-wire 本地目录此刻没列出这个模型(见 agy-wire `catalogMissMark`):多半是某次刷新到的目录
    // 短暂不全,几分钟后下一拍刷新就回来了。本地判定、没打上游,换号即可;`(号,模型)` 只短停
    // [`CATALOG_MISS_TTL`],不按「号没有该模型」停 6 小时。必须放在通用 unknown model 分支之前。
    // 2026-12-14 线上:agy-woshilixx 一次目录缺 neon-high,neon 被停 6 小时。
    if lower.contains(CATALOG_MISS_MARK) {
        return UpstreamError::new(UpstreamErrorKind::ModelNotAvailable, diag)
            .with_status(400)
            .with_delivery(RequestDelivery::NotSubmitted)
            .with_unavailable_ttl(CATALOG_MISS_TTL);
    }

    if lower.contains("unknown model")
        || lower.contains("model not found")
        || lower.contains("invalid model")
        || lower.contains("unsupported model")
    {
        return UpstreamError::new(UpstreamErrorKind::ModelNotAvailable, diag)
            .with_status(400)
            .with_delivery(RequestDelivery::NotSubmitted);
    }

    // agy-wire 判定的谷歌内容风控(sidecars/agy-wire/internal/agent/promptblock.go):伪装成不带
    // reason 的通用 429,而同号同模型的别的请求照常成功。按分类器拒答处理:对外 400 + 明确文案、
    // 不换号(换号只会把同一段内容扩散到别的号)、不扣号健康,并进入拒答记忆(原样重发本地拦)。
    // 放在 429 分支之前:消息里也带 `code 429`。行内错误(ACP 路径)经 classify_inline_error 落到这里。
    if err.message.trim_start().starts_with(PROMPT_BLOCKED_MARK) {
        return prompt_blocked_error(diag);
    }

    // 谷歌判请求本身不合法(工具 schema 等):换号也一样错,按 400 直接还给客户端,
    // 和行内错误(`classify_inline_error`)同口径。线上 2026-11-22 02:25 协议模式号把
    // `INVALID_ARGUMENT (code 400)` 当 502 回给客户端,客户端照 5xx 连重试 16 次。
    // 放在 429/403/503 子串判断之前:详情里的 `tools[403]` 之类下标会误中那些分支。
    if lower.contains("invalid_argument") {
        return UpstreamError::new(UpstreamErrorKind::BadRequest, diag)
            .with_status(400)
            .with_delivery(delivery);
    }

    if lower.contains("resource_exhausted")
        || lower.contains("resource exhausted")
        || lower.contains("429")
        || lower.contains("rate limit")
        || lower.contains("too many requests")
    {
        if mentions_real_quota(&lower) {
            // 额度用完是谷歌拒了这次模型调用本身,什么都没执行:一律按未送达交回,worker 才会
            // 冷却本号并换号重试。2026-11-20 线上:协议模式号 5 小时窗口到顶时按「已提交」交回,
            // 号是冷却了,但这条请求直接 502 给了客户端,没换号。
            let e = UpstreamError::new(UpstreamErrorKind::QuotaExhausted, diag)
                .with_status(429)
                .with_delivery(RequestDelivery::NotSubmitted);
            // 5 小时 / 周窗口用完:带上重置时刻,调度器冷却到那时自动恢复,而不是永久禁用。
            return match parse_quota_reset(&err.message, now_unix_secs()) {
                Some(t) => e.with_quota_resets_at(t),
                None => e,
            };
        }
        return UpstreamError::new(UpstreamErrorKind::RateLimited, diag)
            .with_status(429)
            .with_delivery(delivery);
    }

    if lower.contains("overloaded")
        || lower.contains("model capacity")
        || lower.contains("service unavailable")
        || lower.contains("503")
    {
        return UpstreamError::new(UpstreamErrorKind::Overloaded, diag)
            .with_status(529)
            .with_delivery(delivery);
    }

    if lower.contains("permission_denied")
        || lower.contains("permission denied")
        || lower.contains("suspended")
        || lower.contains("403")
    {
        return UpstreamError::new(UpstreamErrorKind::TemporarilyBlocked, diag)
            .with_status(403)
            .with_delivery(delivery);
    }

    if err.code == -32099 {
        let mut ue = UpstreamError::network(diag).with_delivery(delivery);
        if !delivery.may_have_executed() {
            ue = ue.as_fresh_conn_retry();
        }
        return ue;
    }

    UpstreamError::new(UpstreamErrorKind::ServerError, diag)
        .with_status(502)
        .with_delivery(delivery)
}

/// `_wire/quota` 的回包:loadCodeAssist 原文、额度汇总原文、额度汇总的上游查询时刻。
#[derive(Debug, Clone)]
pub(crate) struct WireQuota {
    pub lca: Value,
    pub summary: Value,
    /// agy-wire 查额度汇总的时刻;旧版 agy-wire(没有这个字段)回 `None`,当作「刚查的」不安全,
    /// 调用方按未知处理。
    pub fetched_at: Option<SystemTime>,
}

impl WireQuota {
    fn from_rpc(v: &Value) -> Self {
        let fetched_at = v
            .get("fetchedAtUnixMs")
            .and_then(Value::as_i64)
            .filter(|ms| *ms > 0)
            .and_then(|ms| UNIX_EPOCH.checked_add(Duration::from_millis(ms as u64)));
        Self {
            lca: v.get("loadCodeAssist").cloned().unwrap_or(Value::Null),
            summary: v.get("summary").cloned().unwrap_or(Value::Null),
            fetched_at,
        }
    }
}

/// agy 进程空闲多久自动退出(2026-12-10)。
///
/// 以前进程拉起后永不退出,再加上后台额度轮询每 4~5 分钟替所有号续期令牌(续期 = 重启进程 =
/// 重发整套启动请求),每个号都像一台 24 小时开着、每小时重启一次的客户端,闲置号也一样。
/// 现在号不用就退出,下次用到再起(像人重新打开 CLI)。
///
/// 退出时长不是固定值:`AGY_IDLE_EXIT_SECS` 是**全池中位数**(缺省 25 分钟),每个号有自己长期稳定的
/// 习惯中位数,每次被使用后再围绕它随机抽一次(两层对数正态,4 分钟~3 小时,见 [`crate::pace`])。
/// `0` = 不退出(回到旧行为)。
const DEFAULT_IDLE_EXIT_SECS: u64 = 25 * 60;

/// 空闲退出判定用到的进程使用情况(从池里取出的快照)。
#[derive(Debug, Clone, Copy)]
struct DaemonUsage {
    /// 池子以外对这个进程的引用数(进行中的对话、挂起的工具轮、额度读取……)。
    outside_refs: usize,
    pending_rpcs: usize,
    open_sessions: usize,
    /// 距上次真实使用(`get_or_spawn` 取用)多久。
    idle: Duration,
}

impl DaemonUsage {
    /// 有任何在用迹象(池外引用、在途 RPC、打开的 ACP 会话)。
    fn in_use(&self) -> bool {
        self.outside_refs > 0 || self.pending_rpcs > 0 || self.open_sessions > 0
    }

    /// 确实没人在用、且空闲够久才退出;有任何在用迹象一律不退。
    fn should_exit(&self, idle_exit: Duration) -> bool {
        !self.in_use() && self.idle >= idle_exit
    }
}

/// 全池空闲退出中位数(`None` = 关闭空闲退出)。配得落在 [4 分钟, 3 小时] 之外时夹回区间并告警一次
/// (中位数远在区间外的话,抽样几乎全被重抽到边界附近,等于变回固定值)。
pub(crate) fn idle_exit_after() -> Option<Duration> {
    idle_exit_from(std::env::var("AGY_IDLE_EXIT_SECS").ok().as_deref())
}

/// [`idle_exit_after`] 的纯函数部分(入参 = 环境变量原文)。
fn idle_exit_from(raw: Option<&str>) -> Option<Duration> {
    let secs = raw.and_then(|v| v.trim().parse::<u64>().ok()).unwrap_or(DEFAULT_IDLE_EXIT_SECS);
    if secs == 0 {
        return None;
    }
    let (lo, hi) = (crate::pace::IDLE_EXIT.min, crate::pace::IDLE_EXIT.max);
    let base = Duration::from_secs(secs);
    let clamped = base.clamp(lo, hi);
    if clamped != base {
        static WARNED: std::sync::Once = std::sync::Once::new();
        WARNED.call_once(|| {
            tracing::warn!(
                configured_secs = secs,
                used_secs = clamped.as_secs(),
                "AGY_IDLE_EXIT_SECS 超出 [4 分钟, 3 小时],已夹回区间"
            );
        });
    }
    Some(clamped)
}

/// 给这个号抽一次「空闲多久退出」(关闭空闲退出时为 `None`)。
fn draw_idle_exit(account_id: &str) -> Option<Duration> {
    idle_exit_after().map(|base| crate::pace::IDLE_EXIT.draw(base, account_id, crate::pace::IDLE_EXIT_SALT))
}

// ─────────────────────── 守护进程池(AgyDaemonPool) ───────────────────────

pub struct AgyDaemonPool {
    daemons: tokio::sync::Mutex<HashMap<String, Arc<AgyAccountDaemon>>>,
    runtime_root: PathBuf,
    binary_path: RwLock<PathBuf>,
    default_proxy: Option<String>,
    token_updates: Arc<Mutex<Vec<TokenWriteback>>>,
    /// 已确认不是 IDE 客户端签发(1.5.30+ 个人登录新客户端)的 `refresh_token` 指纹集合(跳过 IDE Client 预刷)。
    non_ide_rt_hashes: Mutex<HashSet<u64>>,
    /// 新客户端 RT 的官方刷新器(镜像里没放刷新器二进制时为 `None`,这类 RT 回到「交给 agy 原生刷新」的旧行为)。
    cli_refresher: Option<Arc<CliRefresher>>,
}

impl AgyDaemonPool {
    pub fn new(binary_path: PathBuf, runtime_root: PathBuf, default_proxy: Option<String>) -> Self {
        Self {
            daemons: tokio::sync::Mutex::new(HashMap::new()),
            runtime_root,
            binary_path: RwLock::new(binary_path),
            default_proxy,
            token_updates: Arc::new(Mutex::new(Vec::new())),
            non_ide_rt_hashes: Mutex::new(HashSet::new()),
            cli_refresher: CliRefresher::from_env().map(|r| {
                tracing::info!("agy 新客户端 RT 官方刷新器已启用");
                Arc::new(r)
            }),
        }
    }

    /// 这个 RT 是否由 agy 进程自己续期(网关不管):只有「非 IDE 客户端 + 没有官方刷新器」时才是。
    fn rt_self_refreshing(&self, rt: &str) -> bool {
        self.cli_refresher.is_none() && self.non_ide_rt_hashes.lock().contains(&rt_fingerprint(rt))
    }

    /// 某账号的运行目录(附件目录在其下的 `att/`)。
    pub fn account_dir(&self, account_id: &str) -> PathBuf {
        self.runtime_root.join(hashed_acct_dir_name(account_id))
    }

    /// 所有账号运行目录的根(附件清理用)。
    pub fn runtime_root(&self) -> &Path {
        &self.runtime_root
    }

    pub fn set_binary_path(&self, path: PathBuf) {
        let mut cur = self.binary_path.write().unwrap_or_else(|p| p.into_inner());
        if *cur != path {
            tracing::info!(from = %cur.display(), to = %path.display(), "agy 官方二进制路径热更新(官方 agy 号下一轮请求时重建进程)");
            *cur = path;
        }
    }

    /// 官方 agy 号当前会用的二进制路径(热设置生效后的值)。
    pub fn current_binary_path(&self) -> PathBuf {
        self.binary_path.read().unwrap_or_else(|p| p.into_inner()).clone()
    }

    /// 守护进程身份指纹:凭据 + 代理 + 驱动,官方 agy 号再加上当前的二进制路径。
    ///
    /// 2026-11-21:热设置 `agy_binary_path` 只改了池里的默认路径,已在跑的官方 agy 进程指纹不变、照旧复用,
    /// 换版本实验一直跑的是旧二进制。把路径算进指纹,路径一变,这些号下一轮请求就按新路径重建。
    /// agy-wire 号不看这个路径(固定走替身),指纹不变,热更新不会触发它们重建。
    fn daemon_fingerprint(&self, account: &Account) -> u64 {
        let base = account_daemon_fingerprint(account, self.default_proxy.as_deref());
        if agy_driver_is_wire(account) {
            return base;
        }
        let bin = self.binary_path.read().unwrap_or_else(|p| p.into_inner()).clone();
        let mut h = Sha256::new();
        h.update(base.to_be_bytes());
        h.update(b"\x00bin=");
        h.update(bin.to_string_lossy().as_bytes());
        let d = h.finalize();
        u64::from_be_bytes(d[..8].try_into().unwrap())
    }

    pub fn drain_token_updates(&self) -> Vec<TokenWriteback> {
        std::mem::take(&mut *self.token_updates.lock())
    }

    pub fn drain_token_updates_for_account(&self, account_id: &str) -> Vec<TokenWriteback> {
        let mut guard = self.token_updates.lock();
        let mut matched = Vec::new();
        guard.retain(|wb| {
            if wb.account_id == account_id {
                matched.push(wb.clone());
                false
            } else {
                true
            }
        });
        matched
    }

    pub fn active_daemon_count(&self) -> usize {
        self.daemons
            .try_lock()
            .map(|m| m.values().filter(|d| d.is_alive()).count())
            .unwrap_or(0)
    }

    /// 非阻塞检查指定账号是否已有存活、凭据一致且令牌充裕的温热守护进程。
    /// 账号实际走的出口代理(账号 `extra.proxy` 优先,否则全局默认)。
    pub fn effective_proxy(&self, account: &Account) -> Option<String> {
        account
            .extra_str("proxy")
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .or_else(|| self.default_proxy.clone())
    }

    /// 挂起的工具轮所在的进程是否撑不到下一步:已退出,或 IDE 令牌将尽(agy 自己刷不动)。
    /// CLI 原生令牌由 agy 自己续期,不算。
    pub fn held_daemon_expiring(&self, account: &Account, daemon: &AgyAccountDaemon) -> bool {
        if !daemon.is_alive() {
            return true;
        }
        let rt = account
            .extra_str("refresh_token")
            .map(str::trim)
            .unwrap_or("");
        if self.rt_self_refreshing(rt) {
            return false;
        }
        daemon
            .current_token_remaining_secs()
            .is_some_and(|rem| rem <= HELD_MIGRATE_SECS)
    }

    pub fn has_alive_daemon(&self, account: &Account) -> bool {
        let cred_fp = self.daemon_fingerprint(account);
        let rt = account
            .extra_str("refresh_token")
            .map(str::trim)
            .unwrap_or("");
        let is_known_native = self.rt_self_refreshing(rt);
        self.daemons
            .try_lock()
            .ok()
            .and_then(|m| {
                m.get(&account.account_id).map(|d| {
                    let token_ok = is_known_native
                        || d.current_token_remaining_secs()
                            .is_some_and(|rem| rem > IDE_HARD_RENEW_SECS);
                    d.is_alive() && d.cred_fp == cred_fp && token_ok
                })
            })
            .unwrap_or(false)
    }

    /// 查询该账号当前存活守护进程最近一次真实业务活动时间（Unix 秒，不含后台静默配额巡检）。
    pub fn last_activity_at(&self, account_id: &str) -> Option<i64> {
        self.daemons
            .try_lock()
            .ok()?
            .get(account_id)
            .filter(|d| d.is_alive())
            .map(|d| d.last_activity_at())
    }

    /// 获取或按需拉起指定账号的常驻 `agy acp` 守护进程(含 IDE OAuth 令牌无感轮换续期)。
    ///
    /// 换进程时**不再清空**该号的温热会话记录(2026-11-16):记录带着旧进程的实例号留在登记表里,
    /// 下一轮请求发现实例对不上,在新进程里 `session/resume`。`_session_registry` 保留在签名里只为
    /// 不动调用方。
    pub async fn get_or_spawn(
        &self,
        account: &Account,
        _session_registry: &SessionRegistry,
    ) -> Result<Arc<AgyAccountDaemon>, UpstreamError> {
        let cred_fp = self.daemon_fingerprint(account);
        let rt = account
            .extra
            .get("refresh_token")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("");
        let mut map = self.daemons.lock().await;
        let mut pre_refreshed: Option<IdeRefreshedToken> = None;

        if let Some(existing) = map.get(&account.account_id).cloned() {
            if existing.is_alive() && existing.cred_fp == cred_fp {
                existing.touch();
                if self.rt_self_refreshing(rt) {
                    return Ok(existing);
                }
                let rem = existing.current_token_remaining_secs().unwrap_or(0);
                let idle = existing.active_session_count() == 0;
                let should_renew =
                    rem <= IDE_HARD_RENEW_SECS || (idle && rem <= IDE_SOFT_RENEW_SECS);
                if !should_renew {
                    return Ok(existing);
                }

                let effective_proxy = account
                    .extra_str("proxy")
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .or(self.default_proxy.as_deref());
                match refresh_rt(
                    account,
                    rt,
                    effective_proxy,
                    &self.account_dir(&account.account_id),
                    &self.non_ide_rt_hashes,
                    self.cli_refresher.as_deref(),
                )
                .await?
                {
                    IdeRefreshOutcome::Refreshed(fresh) => {
                        tracing::info!(
                            account = %account.account_id,
                            remaining_secs = rem,
                            idle,
                            "agy IDE OAuth 令牌进入续期窗口,已完成专属代理预刷并轮换温热守护进程"
                        );
                        pre_refreshed = Some(fresh);
                        // 只换进程,不清会话记录:下一轮在新进程里 session/resume 原会话
                        map.remove(&account.account_id);
                    }
                    IdeRefreshOutcome::FallbackToNativeCli { cache_non_ide } => {
                        if cache_non_ide {
                            return Ok(existing);
                        }
                        map.remove(&account.account_id);
                    }
                }
            } else {
                tracing::info!(
                    account = %account.account_id,
                    alive = existing.is_alive(),
                    "agy 账号凭据/代理变更或进程已退出,重建常驻守护进程"
                );
                map.remove(&account.account_id);
            }
        }

        let default_bin = self
            .binary_path
            .read()
            .unwrap_or_else(|p| p.into_inner())
            .clone();
        let bin = select_agy_binary(account, &default_bin);
        if bin != default_bin {
            tracing::info!(
                account = %account.account_id,
                binary = %bin.display(),
                "agy 账号走直连驱动(agy-wire 替身)"
            );
        }
        let spawned = AgyAccountDaemon::spawn(
            account,
            &bin,
            &self.runtime_root,
            self.default_proxy.as_deref(),
            cred_fp,
            self.token_updates.clone(),
            &self.non_ide_rt_hashes,
            self.cli_refresher.as_deref(),
            pre_refreshed,
        )
        .await?;
        map.insert(account.account_id.clone(), spawned.clone());
        Ok(spawned)
    }

    /// 协议模式(agy-wire)报「未认证」时核实 RT:走本号自己的出口做一次 IDE 刷新。
    /// - 刷新成功 → RT 活着:用新令牌重建本号进程(新令牌经 TokenWriteback 回写库);
    /// - 谷歌 4xx(非客户端不匹配,通常是 `invalid_grant`)→ RT 已死;
    /// - 其余(网络 / 429 / 5xx / CLI 客户端签发的 RT)→ 不确定,当偶发处理。
    ///
    /// 2026-11-17:hamesklaudia 一次 401(谷歌回「请求缺少凭据」,原因未明)被当成 RT 永久失效禁号,
    /// 实际 RT 完好。真 agy 遇 401 也是先刷新再重试,不会直接放弃。
    pub(crate) async fn verify_rt_after_auth_failure(&self, account: &Account) -> RtVerdict {
        let Some(rt) = account.extra_str("refresh_token").map(str::trim).filter(|s| !s.is_empty()) else {
            return RtVerdict::Dead;
        };
        let effective_proxy = account
            .extra_str("proxy")
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .or(self.default_proxy.as_deref());
        let outcome = refresh_rt(
            account,
            rt,
            effective_proxy,
            &self.account_dir(&account.account_id),
            &self.non_ide_rt_hashes,
            self.cli_refresher.as_deref(),
        )
        .await;
        match outcome {
            Ok(IdeRefreshOutcome::Refreshed(fresh)) => {
                let mut map = self.daemons.lock().await;
                map.remove(&account.account_id);
                let default_bin = self.binary_path.read().unwrap_or_else(|p| p.into_inner()).clone();
                let bin = select_agy_binary(account, &default_bin);
                let cred_fp = self.daemon_fingerprint(account);
                match AgyAccountDaemon::spawn(
                    account,
                    &bin,
                    &self.runtime_root,
                    self.default_proxy.as_deref(),
                    cred_fp,
                    self.token_updates.clone(),
                    &self.non_ide_rt_hashes,
                    self.cli_refresher.as_deref(),
                    Some(fresh),
                )
                .await
                {
                    Ok(d) => {
                        map.insert(account.account_id.clone(), d);
                    }
                    Err(e) => tracing::warn!(account = %account.account_id, "核实 RT 后重建进程失败(下次取用再建): {e}"),
                }
                RtVerdict::Alive
            }
            Ok(IdeRefreshOutcome::FallbackToNativeCli { cache_non_ide: false }) => RtVerdict::Dead,
            Ok(IdeRefreshOutcome::FallbackToNativeCli { cache_non_ide: true }) => RtVerdict::Unknown,
            Err(_) => RtVerdict::Unknown,
        }
    }

    /// 已在跑、凭据/代理没变的进程(不拉起、不续期、不算使用)。额度被动读取用。
    /// 这个号有没有活着的进程(**不看凭据指纹**,**等池子的锁**)。后台定时任务用:
    /// - `try_lock` 抢不到时会误判成「没在跑」,接着去取用,反而把正在跑的进程续了命;
    /// - 凭据指纹对不上时 `get_or_spawn` 会换掉旧进程——那留给下一次真实对话去做,
    ///   定时任务不该去替换一个可能正在对话的进程(审查 H1)。
    pub async fn any_daemon_alive_locked(&self, account: &Account) -> bool {
        self.daemons.lock().await.get(&account.account_id).is_some_and(|d| d.is_alive())
    }

    pub fn alive_daemon(&self, account: &Account) -> Option<Arc<AgyAccountDaemon>> {
        let cred_fp = self.daemon_fingerprint(account);
        self.daemons
            .try_lock()
            .ok()?
            .get(&account.account_id)
            .filter(|d| d.is_alive() && d.cred_fp == cred_fp)
            .cloned()
    }

    /// 回收空闲进程:已退出的清掉;空闲超过**这个进程这一次抽到的时长**且**确实没人在用**的退出。
    ///
    /// 「没人在用」= 池子外没有引用(没有进行中的对话、挂起的工具轮)、没有在途 RPC、没有打开的
    /// ACP 会话。从池里移除后最后一个引用释放,进程随之被杀(见 spawn 里的收割协程)。
    /// 返回退出的账号数。
    pub async fn reap_idle(&self) -> usize {
        let mut map = self.daemons.lock().await;
        let mut reaped = 0;
        map.retain(|account_id, d| {
            if !d.is_alive() {
                return false;
            }
            let state = d.idle_snapshot();
            let Some(idle_exit) = state.threshold else {
                return true;
            };
            let idle = state.last_used.elapsed();
            let usage = DaemonUsage {
                outside_refs: Arc::strong_count(d).saturating_sub(1),
                pending_rpcs: d.pending_rpc_count(),
                open_sessions: d.active_session_count(),
                idle,
            };
            if usage.in_use() {
                // 还有进行中的对话 / 在途 RPC / 打开的会话:空闲从这之后才开始算。
                d.note_busy();
                return true;
            }
            if !usage.should_exit(idle_exit) {
                return true;
            }
            tracing::info!(
                account = %account_id,
                idle_mins = idle.as_secs() / 60,
                drawn_mins = idle_exit.as_secs() / 60,
                "agy 进程空闲退出(下次用到再启动)"
            );
            reaped += 1;
            false
        });
        reaped
    }

    /// 强制重启某账号守护进程(例如手动 `/refresh` 校验时)。
    pub async fn respawn_for_refresh(
        &self,
        account: &Account,
        session_registry: &SessionRegistry,
    ) -> Result<Arc<AgyAccountDaemon>, UpstreamError> {
        {
            let mut map = self.daemons.lock().await;
            map.remove(&account.account_id);
        }
        self.get_or_spawn(account, session_registry).await
    }
}

/// 账号级驱动开关 `extra.agy_driver`:`wire2`(协议模式,缺省)/ `wire`(agy-wire 当 ACP 替身)/
/// `acp`(官方 agy 二进制 + ACP 会话 + 超长历史分段铺入)。替身路径默认 `/usr/local/bin/agy-wire`,
/// 可用环境变量 `AGY_WIRE_BINARY_PATH` 覆盖。驱动值计入进程指纹,热切换后该号进程自动重建。
pub const AGY_DRIVER_KEY: &str = "agy_driver";

/// 没写 `agy_driver` 的号走什么驱动。
///
/// 2026-11-20 起缺省改为协议模式 `wire2`:11-17 已全量切 wire2,但缺省一直是官方 agy,
/// 「导入后手工补打 wire2」这一步被漏掉,当天两批 30 个新号跑了一下午官方 agy——
/// 超长对话每次重建都要分段铺历史(每段都是真调用,输出丢弃,白耗额度且常超时)。
/// 要官方 agy 必须显式写 `agy_driver = "acp"`。
const DEFAULT_AGY_DRIVER: &str = "wire2";

/// 该号的驱动值(去空白;没写或为空时取 [`DEFAULT_AGY_DRIVER`])。
fn agy_driver(account: &Account) -> &str {
    account
        .extra_str(AGY_DRIVER_KEY)
        .map(str::trim)
        .filter(|v| !v.is_empty())
        .unwrap_or(DEFAULT_AGY_DRIVER)
}

/// 号走 agy-wire 替身二进制(`wire` = 第一版:照旧 ACP 会话;`wire2` = 协议模式第二版,见 [`wire_chat`])。
/// 两版用同一个 agy-wire 进程,切换不重建进程。
pub(crate) fn agy_driver_is_wire(account: &Account) -> bool {
    let driver = agy_driver(account);
    driver.eq_ignore_ascii_case("wire") || driver.eq_ignore_ascii_case("wire2")
}

/// 协议模式第二版:整段对话结构化交给 agy-wire(`_wire/chat`)。
pub(crate) fn agy_driver_is_wire2(account: &Account) -> bool {
    agy_driver(account).eq_ignore_ascii_case("wire2")
}

pub(crate) fn agy_driver_uses_pdf_resources(account: &Account) -> bool {
    agy_driver(account).eq_ignore_ascii_case("wire")
}

fn select_agy_binary(account: &Account, default_bin: &Path) -> PathBuf {
    if !agy_driver_is_wire(account) {
        return default_bin.to_path_buf();
    }
    std::env::var("AGY_WIRE_BINARY_PATH")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/usr/local/bin/agy-wire"))
}

fn account_daemon_fingerprint(account: &Account, default_proxy: Option<&str>) -> u64 {
    let mut h = Sha256::new();
    let rt = account
        .extra
        .get("refresh_token")
        .and_then(Value::as_str)
        .unwrap_or("");
    let proxy = account
        .extra_str("proxy")
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .or(default_proxy)
        .unwrap_or("");
    h.update(rt.as_bytes());
    h.update(b"\x00");
    h.update(proxy.as_bytes());
    if agy_driver_is_wire(account) {
        // 只有 wire 号才混入驱动标记:acp 号的指纹与改动前完全一致,上线不触发全池重建
        h.update(b"\x00driver=wire");
    }
    let d = h.finalize();
    u64::from_be_bytes(d[..8].try_into().unwrap())
}

// ─────────────────────── 挂流续跑状态(HeldTurnState)与流式转换泵 ───────────────────────

/// 存入 [`HeldTurns`] 的在途 ACP 轮次上下文。
/// 若未被下一轮 `tool_result` 取走而被淘汰/超时 Drop,自动向 `agy` 发 `session/cancel` + `session/close` 清理!
pub struct HeldTurnState {
    pub daemon: Arc<AgyAccountDaemon>,
    pub acp_session_id: String,
    pub bridge_handle: Arc<SessionBridgeHandle>,
    pub ev_rx: mpsc::Receiver<SessionTurnEvent>,
    pub mcp_rx: mpsc::Receiver<InterceptedMcpCall>,
    pub tools_fp: u64,
    pub current_model: String,
    /// 本条 `session/prompt` 链路里前面各步已经报过的总输入(收尾时上游给的是整链累计,要扣掉)。
    pub chain_billed_in: u64,
    armed_cleanup: bool,
}

impl HeldTurnState {
    pub fn new(
        daemon: Arc<AgyAccountDaemon>,
        acp_session_id: String,
        bridge_handle: Arc<SessionBridgeHandle>,
        ev_rx: mpsc::Receiver<SessionTurnEvent>,
        mcp_rx: mpsc::Receiver<InterceptedMcpCall>,
        tools_fp: u64,
        current_model: String,
    ) -> Self {
        Self {
            daemon,
            acp_session_id,
            bridge_handle,
            ev_rx,
            mcp_rx,
            tools_fp,
            current_model,
            chain_billed_in: 0,
            armed_cleanup: true,
        }
    }

    /// 正常唤醒续跑时解除自动销毁守卫,交还内部通道。
    pub fn disarm(mut self) -> DisarmedHeldTuple {
        self.armed_cleanup = false;
        // 安全移出字段(配合 Option 或 ManuallyDrop 风格克隆 Arc)
        let daemon = self.daemon.clone();
        let sid = std::mem::take(&mut self.acp_session_id);
        let bh = self.bridge_handle.clone();
        let (_, dummy_ev_rx) = mpsc::channel(1);
        let (_, dummy_mcp_rx) = mpsc::channel(1);
        let ev_rx = std::mem::replace(&mut self.ev_rx, dummy_ev_rx);
        let mcp_rx = std::mem::replace(&mut self.mcp_rx, dummy_mcp_rx);
        let tools_fp = self.tools_fp;
        let cur_model = std::mem::take(&mut self.current_model);
        (daemon, sid, bh, ev_rx, mcp_rx, tools_fp, cur_model)
    }
}

impl Drop for HeldTurnState {
    fn drop(&mut self) {
        if self.armed_cleanup && !self.acp_session_id.is_empty() {
            self.bridge_handle.set_interceptor(None);
            self.daemon
                .close_session_fire_and_forget(self.acp_session_id.clone());
        }
    }
}

/// 在下游流提前被客户端断开(Drop)时自动取消在途 `session/prompt`,防止孤儿推理空烧额度。
struct InFlightTurnAbortGuard {
    daemon: Arc<AgyAccountDaemon>,
    acp_session_id: String,
    bridge_handle: Arc<SessionBridgeHandle>,
    active: bool,
}

impl InFlightTurnAbortGuard {
    fn disarm(&mut self) {
        self.active = false;
    }
}

impl Drop for InFlightTurnAbortGuard {
    fn drop(&mut self) {
        if self.active {
            self.bridge_handle.set_interceptor(None);
            self.daemon
                .close_session_fire_and_forget(self.acp_session_id.clone());
        }
    }
}

pub struct TurnRunContext {
    pub account_id: String,
    pub base_conversation_id: String,
    pub client_model_name: String,
    pub emit_thinking: bool,
    pub hold_tool_streams: bool,
    /// 是否将该会话缓存进 [`SessionRegistry`] 供下一轮续用(无亲和锚点的单轮无状态请求设为 `false`,收尾立即 `session/close`)。
    pub cache_session: bool,
    pub req_all_msg_fps: Vec<u64>,
    pub tools_fp: u64,
    pub current_model: String,
    pub session_registry: Arc<SessionRegistry>,
    pub held_turns: Arc<HeldTurns<HeldTurnState>>,
    pub echo_ring: Arc<ThinkingEchoRing>,
    /// 本请求的虚拟缓存模拟结果(按请求体前缀指纹,见 [`crate::cache_sim`])。
    pub sim: crate::cache_sim::SimResult,
    /// 模拟器键(账号 + 稳定会话)与本请求指纹;成功出结果时提交。
    pub sim_key: String,
    pub sim_fps: Option<Vec<crate::cache_sim::MsgFingerprint>>,
    /// 本条 `session/prompt` 链路前面各步已报的总输入(新开 prompt = 0,续跑挂流 = 继承)。
    pub chain_billed_in: u64,
    /// 本轮不许用客户端工具(压缩请求):模型调了就由网关直接回绝,不转给客户端。
    pub deny_client_tools: bool,
}

fn tools_reply(text: &str) -> McpCallOutcome {
    McpCallOutcome {
        content: vec![McpContentItem::Text {
            text: text.to_string(),
        }],
        is_error: true,
    }
}


/// 把超过单条上限的历史一段段铺进会话:每段发一次 `session/prompt`,只等它收尾,输出一律丢弃
/// (见 [`crate::fold_parts`])。期间模型若调工具一律回绝。
///
/// 从第 `from` 段开始;失败时返回 `(失败的段下标, 错误)`,调用方可换模型从这一段接着铺。
#[allow(clippy::too_many_arguments)]
async fn prime_history(
    daemon: &Arc<AgyAccountDaemon>,
    acp_session_id: &str,
    parts: &[String],
    from: usize,
    ev_tx: &mpsc::Sender<SessionTurnEvent>,
    ev_rx: &mut mpsc::Receiver<SessionTurnEvent>,
    mcp_rx: &mut mpsc::Receiver<InterceptedMcpCall>,
    account_id: &str,
) -> Result<(), (usize, UpstreamError)> {
    for (i, part) in parts.iter().enumerate().skip(from) {
        if i > from {
            tokio::time::sleep(PRIMING_PART_GAP).await;
        }
        let started = Instant::now();
        spawn_prompt(
            daemon.clone(),
            acp_session_id.to_string(),
            vec![AcpPromptBlock::Text { text: part.clone() }],
            ev_tx.clone(),
        );
        let mut text = String::new();
        let mut last_retry: Option<String> = None;
        let finished = tokio::time::timeout(PRIMING_PART_TIMEOUT, async {
            loop {
                tokio::select! {
                    biased;
                    Some(call) = mcp_rx.recv() => {
                        let _ = call.reply_tx.send(tools_reply(TOOLS_DISABLED_REPLY));
                    }
                    ev = ev_rx.recv() => match ev {
                        Some(SessionTurnEvent::TextChunk(t)) => {
                            if text.len() < 4_000 {
                                text.push_str(&t);
                            }
                        }
                        Some(SessionTurnEvent::UpstreamRetry(n)) => last_retry = Some(n),
                        Some(SessionTurnEvent::PromptFinished(res)) => break Some(res),
                        Some(_) => {}
                        None => break None,
                    },
                }
            }
        })
        .await;
        match finished {
            Ok(Some(Ok(_))) => {
                // 上游报错常以「⚠ …」正文 + 正常收尾的形式出现(额度、过载):这一段其实没铺进去
                if let Some(err) = classify_inline_error(account_id, &text) {
                    return Err((i, err));
                }
                // 只有重试提示、一个字没回就收尾:agy 放弃了,这一段没铺进去
                if let (true, Some(n)) = (text.trim().is_empty(), last_retry.as_deref()) {
                    return Err((i, retry_exhausted_error(account_id, n)));
                }
            }
            Ok(Some(Err(e))) => return Err((i, if last_retry.is_some() { soften_after_retries(e) } else { e })),
            Ok(None) => {
                return Err((
                    i,
                    UpstreamError::network("agy 铺历史时会话事件流提前关闭"),
                ))
            }
            Err(_) => {
                daemon.cancel_session_fire_and_forget(acp_session_id.to_string());
                // 等这一段彻底收尾再返回:否则它迟到的收尾事件会被当成下一段的收尾
                let _ = tokio::time::timeout(TRANSLATED_CANCEL_WAIT, async {
                    while let Some(ev) = ev_rx.recv().await {
                        if matches!(ev, SessionTurnEvent::PromptFinished(_)) {
                            break;
                        }
                    }
                })
                .await;
                return Err((
                    i,
                    UpstreamError::network(format!(
                        "agy 铺历史第 {} 段超时 ({}s)",
                        i + 1,
                        PRIMING_PART_TIMEOUT.as_secs()
                    )),
                ));
            }
        }
        tracing::info!(
            account = %account_id,
            session_id = acp_session_id,
            part = i + 1,
            total = parts.len(),
            bytes = part.len(),
            ms = started.elapsed().as_millis() as u64,
            "agy 历史分段送入:一段完成"
        );
    }
    Ok(())
}

/// 铺历史阶段的限流 / 额度类报错一律改报「模型过载」(对外 529,不记账号失败、不禁号)。
///
/// 铺历史是网关自己多发的请求,量大且集中,被谷歌限速不代表这个号的额度真的用完了:
/// 2026-11-16 事故里各号 5 小时窗口只用了 1%~14%,却因为这里的 429 被调度器当成「额度耗尽」
/// (持久禁用、不自动恢复)一分钟内连禁 5 个号。
fn priming_error(e: UpstreamError) -> UpstreamError {
    // 带重置时刻的额度用完是真的窗口到顶(不是排队铺历史引起的限速):原样交回,
    // 调度器冷却本号到重置时刻并换号,不能软化成过载让下一条请求再撞同一个号。
    if e.kind == UpstreamErrorKind::QuotaExhausted && e.quota_resets_at.is_some() {
        return e;
    }
    match e.kind {
        UpstreamErrorKind::QuotaExhausted
        | UpstreamErrorKind::RateLimited
        | UpstreamErrorKind::TemporarilyBlocked => UpstreamError::new(
            UpstreamErrorKind::Overloaded,
            format!("agy 铺历史被上游限速,请稍后重试: {}", e.message),
        ),
        _ => e,
    }
}

/// 铺历史的完整流程:切到目标模型,把历史段逐段铺进会话。返回会话当前模型。
#[allow(clippy::too_many_arguments)]
async fn prime_history_with_fallback(
    daemon: &Arc<AgyAccountDaemon>,
    acp_session_id: &str,
    parts: &[String],
    session_model: &str,
    target: &ResolvedModelSpec,
    catalog: &AgyModelCatalog,
    ev_tx: &mpsc::Sender<SessionTurnEvent>,
    ev_rx: &mut mpsc::Receiver<SessionTurnEvent>,
    mcp_rx: &mut mpsc::Receiver<InterceptedMcpCall>,
    account_id: &str,
) -> Result<String, UpstreamError> {
    // 同号排队:一次只铺一个对话。2026-11-16 事故里重启后所有长对话同时铺,多个号被谷歌 429。
    let _gate = daemon.priming_gate.acquire().await.map_err(|_| {
        UpstreamError::new(UpstreamErrorKind::Overloaded, "agy 铺历史排队被取消")
    })?;
    // 直接用目标模型铺。原先先切 3.8-flash 铺、铺不动再换目标模型:2026-11-17 上线时谷歌那边
    // flash 没容量(503 No capacity),agy 内部重试约 2.5 分钟才报错,每个长对话的第一问都白等;
    // 目标模型实测每段约 5 秒,省下的那点额度不值这个延迟。
    let model_now = daemon
        .ensure_session_model(acp_session_id, session_model, target, catalog)
        .await?;
    prime_history(daemon, acp_session_id, parts, 0, ev_tx, ev_rx, mcp_rx, account_id)
        .await
        .map_err(|(_, e)| priming_error(e))?;
    Ok(model_now)
}

/// 启动一轮全新的 `session/prompt`(支持复用温热会话或新建会话),并在收到首个实质事件后返回 `ChatStream`。
#[allow(clippy::too_many_arguments)]
pub async fn start_new_or_warm_turn(
    daemon: Arc<AgyAccountDaemon>,
    mcp_bridge: &Arc<LoopbackMcpBridge>,
    catalog: &AgyModelCatalog,
    prepared: PreparedPrompt,
    client_tools: &[Value],
    builtin_xlate: BuiltinXlate,
    allow_builtin_web_search: bool,
    resolved_model: &ResolvedModelSpec,
    run_ctx: TurnRunContext,
) -> Result<ChatStream, UpstreamError> {
    let builtin_xlate =
        builtin_xlate.with_sandbox_prefixes(daemon.sandbox_prefixes().iter().cloned());

    let (acp_session_id, bridge_handle, effective_model) = match prepared.warm_continue {
        Some(warm) => {
            match daemon
                .ensure_session_model(
                    &warm.acp_session_id,
                    &warm.current_model,
                    resolved_model,
                    catalog,
                )
                .await
            {
                Ok(eff) => (warm.acp_session_id, warm.bridge_handle, eff),
                Err(e) => {
                    daemon.close_session_fire_and_forget(warm.acp_session_id);
                    return Err(e);
                }
            }
        }
        None => {
            let bh = Arc::new(mcp_bridge.register_session(client_tools));
            let mcp_url = (!client_tools.is_empty()).then(|| bh.mcp_url());
            let (sid, init_model) = daemon
                .create_session(
                    mcp_url.as_deref(),
                    prepared.system_append.as_deref(),
                    catalog,
                )
                .await?;
            match daemon
                .ensure_session_model(&sid, &init_model, resolved_model, catalog)
                .await
            {
                Ok(eff) => (sid, bh, eff),
                Err(e) => {
                    daemon.close_session_fire_and_forget(sid);
                    return Err(e);
                }
            }
        }
    };

    let (ev_tx, mut ev_rx) = mpsc::channel::<SessionTurnEvent>(512);
    let (mcp_tx, mut mcp_rx) = mpsc::channel::<InterceptedMcpCall>(16);
    bridge_handle.set_interceptor(Some(mcp_tx));

    daemon.active_sessions.lock().insert(
        acp_session_id.clone(),
        ActiveSessionRouting {
            ev_tx: ev_tx.clone(),
            builtin_xlate,
            allow_builtin_web_search,
            workspace: daemon.empty_cwd.clone(),
            home_dir: daemon.home_dir.clone(),
            allowed_read_prefixes: {
                let mut v = vec![crate::sandbox::session_attachment_dir(
                    &daemon.acct_dir,
                    &run_ctx.base_conversation_id,
                )];
                v.extend(crate::sandbox::session_home_allowlist(
                    &daemon.home_dir,
                    &acp_session_id,
                ));
                v
            },
            protected_paths: crate::sandbox::session_protected_paths(
                &daemon.home_dir,
                &daemon.acct_dir,
            ),
        },
    );

    // 历史超过单条上限:先一段段铺进会话(只发生在整段重铺,或单条消息自己就超长时)
    let mut effective_model = effective_model;
    if !prepared.priming.is_empty() {
        match prime_history_with_fallback(
            &daemon,
            &acp_session_id,
            &prepared.priming,
            &effective_model,
            resolved_model,
            catalog,
            &ev_tx,
            &mut ev_rx,
            &mut mcp_rx,
            &run_ctx.account_id,
        )
        .await
        {
            Ok(m) => effective_model = m,
            Err(e) => {
                daemon.active_sessions.lock().remove(&acp_session_id);
                bridge_handle.set_interceptor(None);
                run_ctx
                    .session_registry
                    .forget(&run_ctx.base_conversation_id, "priming_failed");
                daemon.close_session_fire_and_forget(acp_session_id);
                return Err(e);
            }
        }
    }

    // 异步发出 session/prompt RPC
    spawn_prompt(daemon.clone(), acp_session_id.clone(), prepared.blocks, ev_tx);

    let mut run_ctx = run_ctx;
    run_ctx.current_model = effective_model;

    await_first_step_and_build_stream(
        daemon,
        acp_session_id,
        bridge_handle,
        ev_rx,
        mcp_rx,
        run_ctx,
    )
    .await
}

/// 唤醒一条挂起的工具轮次(`HeldTurns`),把客户端回传的 `tool_result` 原位注入 MCP 并继续流出后续 SSE!
pub async fn resume_held_turn(
    held_state: HeldTurnState,
    matched_outcomes: Vec<(
        oneshot::Sender<crate::mcp_bridge::McpCallOutcome>,
        crate::mcp_bridge::McpCallOutcome,
    )>,
    mut run_ctx: TurnRunContext,
) -> Result<ChatStream, UpstreamError> {
    run_ctx.chain_billed_in = held_state.chain_billed_in;
    let (daemon, acp_session_id, bridge_handle, ev_rx, mcp_rx, tools_fp, current_model) =
        held_state.disarm();
    run_ctx.tools_fp = tools_fp;
    run_ctx.current_model = current_model;

    // 逐个唤醒挂起在 POST /mcp tools/call 上的协程:零字节历史重传!
    for (tx, outcome) in matched_outcomes {
        let _ = tx.send(outcome);
    }

    await_first_step_and_build_stream(
        daemon,
        acp_session_id,
        bridge_handle,
        ev_rx,
        mcp_rx,
        run_ctx,
    )
    .await
}

/// 把挂起的工具轮从它所在的进程上摘下来(进程已退出或令牌将尽),返回 `(会话 id, MCP 桥句柄)`,
/// 调用方随后在当前进程里 `session/resume`,把工具结果作为文字续发。
///
/// 进程还活着就先取消那一轮并等它收尾(免得它和新进程同时写对话库);**不关会话** ——
/// 关会话会删盘上的对话库,而新进程正要恢复它。
pub async fn detach_held_turn(
    held_state: HeldTurnState,
    pending: Vec<oneshot::Sender<McpCallOutcome>>,
) -> (String, Arc<SessionBridgeHandle>) {
    let (daemon, acp_session_id, bridge_handle, mut ev_rx, mut mcp_rx, _tools_fp, _model) =
        held_state.disarm();
    if daemon.is_alive() {
        daemon.cancel_session_fire_and_forget(acp_session_id.clone());
        let _ = tokio::time::timeout(HELD_CANCEL_GRACE, async {
            loop {
                tokio::select! {
                    biased;
                    Some(call) = mcp_rx.recv() => {
                        let _ = call.reply_tx.send(tools_reply(HELD_INTERRUPTED_REPLY));
                    }
                    ev = ev_rx.recv() => match ev {
                        Some(SessionTurnEvent::PromptFinished(_)) | None => break,
                        Some(_) => {}
                    },
                }
            }
        })
        .await;
    }
    drop(pending);
    daemon.active_sessions.lock().remove(&acp_session_id);
    bridge_handle.set_interceptor(None);
    (acp_session_id, bridge_handle)
}

/// [`compact_on_held_turn`] 的结果。
pub enum HeldCompaction {
    /// 已在原会话里发出压缩指令,这是回复流。
    Started(ChatStream),
    /// 那一轮没能干净结束(会话已回收):调用方走常规路径整段重铺。
    Unavailable,
}

/// 挂起工具轮被压缩请求打断后,续发的工具结果前加的说明:agy 侧那次调用显示为取消,
/// 不说明的话模型会以为工具失败。
pub const HELD_RESULT_PREAMBLE: &str = "[Tool result] The tool call(s) you just made were executed \
by the client. They show as interrupted only because the user sent a new message; that is expected, \
not a failure. Their results follow.\n\n";

/// 压缩请求撞上挂起的工具轮:取消那一轮,把「工具结果 + 压缩指令」作为一条新用户消息
/// 在同一会话里发出(`blocks` 由 [`crate::context::tail_prompt_blocks`] 生成)。
///
/// 不能像普通续跑那样把工具结果写回挂着的调用、指令并在结果后面:139 实测模型把并在
/// 工具结果里的指令当成工具输出无视,接着干原来的活(线上 opencode 压缩回了 read)。
pub async fn compact_on_held_turn(
    held_state: HeldTurnState,
    pending: Vec<oneshot::Sender<McpCallOutcome>>,
    blocks: Vec<AcpPromptBlock>,
    mut run_ctx: TurnRunContext,
) -> Result<HeldCompaction, UpstreamError> {
    let (daemon, acp_session_id, bridge_handle, mut ev_rx, mut mcp_rx, tools_fp, current_model) =
        held_state.disarm();

    daemon.cancel_session_fire_and_forget(acp_session_id.clone());
    let mut pending = Some(pending);
    let deadline = tokio::time::Instant::now() + TRANSLATED_CANCEL_WAIT;
    let grace = tokio::time::Instant::now() + HELD_CANCEL_GRACE;
    let finished_ok = loop {
        let until = if pending.is_some() { grace } else { deadline };
        tokio::select! {
            biased;
            Some(call) = mcp_rx.recv() => {
                let _ = call.reply_tx.send(tools_reply(TOOLS_DISABLED_REPLY));
            }
            ev = ev_rx.recv() => match ev {
                Some(SessionTurnEvent::PromptFinished(res)) => break res.is_ok(),
                Some(_) => {}
                None => break false,
            },
            _ = tokio::time::sleep_until(until) => {
                match pending.take() {
                    // 取消后那一轮还没收尾:多半在等挂着的工具调用,把它们回掉再等
                    Some(senders) => {
                        for tx in senders {
                            let _ = tx.send(tools_reply(HELD_INTERRUPTED_REPLY));
                        }
                    }
                    None => break false,
                }
            }
        }
    };
    drop(pending);

    let ev_tx = daemon
        .active_sessions
        .lock()
        .get_mut(&acp_session_id)
        .map(|r| {
            // 压缩轮不把 agy 自带工具翻译成客户端工具,也不放行联网搜索
            r.builtin_xlate = BuiltinXlate::from_tools(&[]);
            r.allow_builtin_web_search = false;
            r.ev_tx.clone()
        });
    let (true, Some(ev_tx)) = (finished_ok, ev_tx) else {
        tracing::warn!(
            account = %run_ctx.account_id,
            conv = %run_ctx.base_conversation_id,
            session_id = %acp_session_id,
            finished_ok,
            "agy 压缩:挂起的工具轮没能干净取消,回收会话改走整段重铺"
        );
        bridge_handle.set_interceptor(None);
        daemon.close_session_fire_and_forget(acp_session_id);
        return Ok(HeldCompaction::Unavailable);
    };

    tracing::info!(
        account = %run_ctx.account_id,
        conv = %run_ctx.base_conversation_id,
        session_id = %acp_session_id,
        "agy 压缩:已取消挂起的工具轮,在原会话里续发工具结果与压缩指令"
    );
    run_ctx.tools_fp = tools_fp;
    run_ctx.current_model = current_model;
    run_ctx.chain_billed_in = 0;
    spawn_prompt(daemon.clone(), acp_session_id.clone(), blocks, ev_tx);

    await_first_step_and_build_stream(
        daemon,
        acp_session_id,
        bridge_handle,
        ev_rx,
        mcp_rx,
        run_ctx,
    )
    .await
    .map(HeldCompaction::Started)
}

enum FirstStep {
    Ev(SessionTurnEvent),
    Mcp(InterceptedMcpCall),
}

/// 后台发出一次 `session/prompt`,结束时把结果作为 `PromptFinished` 推回该会话的事件流。
fn spawn_prompt(
    daemon: Arc<AgyAccountDaemon>,
    acp_session_id: String,
    blocks: Vec<AcpPromptBlock>,
    ev_tx: mpsc::Sender<SessionTurnEvent>,
) {
    tokio::spawn(async move {
        let res = daemon
            .call_rpc(
                "session/prompt",
                json!({
                    "sessionId": acp_session_id,
                    "prompt": blocks,
                }),
                PROMPT_RPC_TIMEOUT,
                RequestDelivery::Submitted,
            )
            .await;
        let _ = ev_tx.send(SessionTurnEvent::PromptFinished(res)).await;
    });
}

fn log_midstream_retry(run_ctx: &TurnRunContext, notice: &str) {
    tracing::info!(
        account = %run_ctx.account_id,
        conv = %run_ctx.base_conversation_id,
        notice = %truncate_diag(notice, 200),
        "agy 输出中途上游重试(提示不转发给客户端)"
    );
}

/// 首个输出前放弃本轮:取消 agy 侧仍在重试的调用、关会话、注册表遗忘。
fn abort_first_step(
    abort_guard: &mut InFlightTurnAbortGuard,
    daemon: &Arc<AgyAccountDaemon>,
    acp_session_id: String,
    bridge_handle: &Arc<SessionBridgeHandle>,
    run_ctx: &TurnRunContext,
    reason: &'static str,
) {
    abort_guard.disarm();
    daemon.active_sessions.lock().remove(&acp_session_id);
    bridge_handle.set_interceptor(None);
    run_ctx.session_registry.forget(&run_ctx.base_conversation_id, reason);
    daemon.cancel_session_fire_and_forget(acp_session_id.clone());
    daemon.close_session_fire_and_forget(acp_session_id);
}

async fn await_first_step_and_build_stream(
    daemon: Arc<AgyAccountDaemon>,
    acp_session_id: String,
    bridge_handle: Arc<SessionBridgeHandle>,
    mut ev_rx: mpsc::Receiver<SessionTurnEvent>,
    mut mcp_rx: mpsc::Receiver<InterceptedMcpCall>,
    run_ctx: TurnRunContext,
) -> Result<ChatStream, UpstreamError> {
    let mut abort_guard = InFlightTurnAbortGuard {
        daemon: daemon.clone(),
        acp_session_id: acp_session_id.clone(),
        bridge_handle: bridge_handle.clone(),
        active: true,
    };

    // agy 首个输出前推来的重试提示(见 `retry_notice_of`):不发给客户端,最多再等
    // `UPSTREAM_RETRY_WAIT`;等到正文就照常输出,没等到就按过载(529)交回。
    let mut retry_notice: Option<String> = None;
    let mut retry_deadline: Option<tokio::time::Instant> = None;

    // 在发出 message_start 之前等待首个事件:若首包前即报错,直接返回 Err 供 worker 无损重试/换号!
    let first = loop {
        tokio::select! {
            biased;
            Some(mcp_call) = mcp_rx.recv() => {
                break FirstStep::Mcp(mcp_call);
            }
            _ = tokio::time::sleep_until(retry_deadline.unwrap_or_else(tokio::time::Instant::now)),
                if retry_deadline.is_some() =>
            {
                let notice = retry_notice.as_deref().unwrap_or_default();
                let err = retry_exhausted_error(&run_ctx.account_id, notice);
                tracing::warn!(
                    account = %run_ctx.account_id,
                    conv = %run_ctx.base_conversation_id,
                    wait_secs = UPSTREAM_RETRY_WAIT.as_secs(),
                    "agy 上游重试等待超时,取消本轮并按过载交回"
                );
                abort_first_step(&mut abort_guard, &daemon, acp_session_id, &bridge_handle, &run_ctx, "upstream_retry_timeout");
                return Err(err);
            }
            ev_opt = ev_rx.recv() => {
                match ev_opt {
                    Some(SessionTurnEvent::ThoughtChunk(t)) if !run_ctx.emit_thinking => {
                        // 客户端关闭了 thinking 输出:记录回显哈希后继续等正文或工具块
                        run_ctx.echo_ring.record(&t);
                        // 模型已经在出思考,说明重试已过,不再按重试超时掐断
                        retry_deadline = None;
                        continue;
                    }
                    Some(SessionTurnEvent::UpstreamRetry(notice)) => {
                        if is_stall_notice(&notice) {
                            let err = retry_exhausted_error(&run_ctx.account_id, &notice);
                            abort_first_step(&mut abort_guard, &daemon, acp_session_id, &bridge_handle, &run_ctx, "upstream_stall");
                            return Err(err);
                        }
                        tracing::info!(
                            account = %run_ctx.account_id,
                            conv = %run_ctx.base_conversation_id,
                            notice = %truncate_diag(&notice, 200),
                            "agy 上游重试中(提示不转发给客户端)"
                        );
                        retry_notice = Some(notice);
                        retry_deadline.get_or_insert_with(|| tokio::time::Instant::now() + UPSTREAM_RETRY_WAIT);
                        continue;
                    }
                    Some(SessionTurnEvent::PromptFinished(Ok(_))) if retry_notice.is_some() => {
                        // 只有重试提示、没有任何输出就收尾:agy 放弃了,还原成结构化错误
                        let err = retry_exhausted_error(&run_ctx.account_id, retry_notice.as_deref().unwrap_or_default());
                        abort_first_step(&mut abort_guard, &daemon, acp_session_id, &bridge_handle, &run_ctx, "upstream_retry_gave_up");
                        return Err(err);
                    }
                    Some(SessionTurnEvent::PromptFinished(Err(e))) => {
                        let e = if retry_notice.is_some() { soften_after_retries(e) } else { e };
                        abort_guard.disarm();
                        daemon.active_sessions.lock().remove(&acp_session_id);
                        bridge_handle.set_interceptor(None);
                        run_ctx.session_registry.forget(&run_ctx.base_conversation_id, "prompt_error_first_step");
                        daemon.close_session_fire_and_forget(acp_session_id);
                        return Err(e);
                    }
                    Some(SessionTurnEvent::SandboxViolation { tool, path }) => {
                        abort_guard.disarm();
                        return Err(abort_on_violation(
                            &daemon,
                            &acp_session_id,
                            &bridge_handle,
                            &run_ctx,
                            &tool,
                            &path,
                        ));
                    }
                    Some(other) => break FirstStep::Ev(other),
                    None => {
                        abort_guard.disarm();
                        run_ctx.session_registry.forget(&run_ctx.base_conversation_id, "stream_closed_first_step");
                        return Err(UpstreamError::network("agy 会话事件流提前关闭")
                            .with_delivery(RequestDelivery::NotSubmitted));
                    }
                }
            }
        }
    };

    // 上游行内错误:agy 遇到上游 400/429/5xx 常常不回 JSON-RPC 错误,而是发一段
    // 「\n⚠ INVALID_ARGUMENT (code 400): …」正文后 end_turn。原样转发 = 客户端收到 200 + 一句报错,
    // 调度器也没机会换号重试(2026-11-15 线上:工具 schema 400 两例)。首个可见事件是这种正文时,
    // 先缓存到本轮收尾再判:整轮只有这段报错 → 按状态码返回结构化错误;否则原样交回继续输出。
    let mut prefetched = std::collections::VecDeque::new();
    prefetched.push_back(first);
    if let Some(FirstStep::Ev(SessionTurnEvent::TextChunk(t0))) = prefetched.front() {
        if t0.trim().is_empty() || t0.trim_start().starts_with('\u{26a0}') {
            let mut text = t0.clone();
            let deadline = tokio::time::Instant::now() + INLINE_ERROR_WAIT;
            let mut finished_ok = false;
            let mut stalled = is_upstream_stall_text(&text);
            while !stalled {
                match tokio::time::timeout_at(deadline, ev_rx.recv()).await {
                    Ok(Some(SessionTurnEvent::TextChunk(t))) => {
                        text.push_str(&t);
                        prefetched.push_back(FirstStep::Ev(SessionTurnEvent::TextChunk(t)));
                        if is_upstream_stall_text(&text) {
                            stalled = true;
                            break;
                        }
                        if !looks_like_inline_error_prefix(&text) {
                            break;
                        }
                    }
                    Ok(Some(SessionTurnEvent::StepUsage(u))) => {
                        prefetched.push_back(FirstStep::Ev(SessionTurnEvent::StepUsage(u)));
                    }
                    Ok(Some(SessionTurnEvent::PromptFinished(res))) => {
                        finished_ok = res.is_ok();
                        prefetched.push_back(FirstStep::Ev(SessionTurnEvent::PromptFinished(res)));
                        break;
                    }
                    Ok(Some(other)) => {
                        prefetched.push_back(FirstStep::Ev(other));
                        break;
                    }
                    Ok(None) | Err(_) => break,
                }
            }
            if finished_ok || stalled {
                if let Some(err) = classify_inline_error(&run_ctx.account_id, &text) {
                    tracing::warn!(
                        account = %run_ctx.account_id,
                        kind = ?err.kind,
                        stalled,
                        text = %truncate_diag(text.trim(), 300),
                        "agy 上游行内错误已还原为结构化错误(不再当 200 正文返回)"
                    );
                    abort_guard.disarm();
                    daemon.active_sessions.lock().remove(&acp_session_id);
                    bridge_handle.set_interceptor(None);
                    run_ctx.session_registry.forget(&run_ctx.base_conversation_id, "inline_error");
                    if stalled {
                        // 本轮可能还没收尾(agy 仍挂着这次失败的调用):先取消再关
                        daemon.cancel_session_fire_and_forget(acp_session_id.clone());
                    }
                    daemon.close_session_fire_and_forget(acp_session_id);
                    return Err(err);
                }
            }
        }
    }

    let (out_tx, out_rx) = mpsc::channel::<Result<StreamItem, UpstreamError>>(128);

    tokio::spawn(async move {
        let mut guard = abort_guard;
        drive_sse_pump(
            prefetched,
            daemon,
            acp_session_id,
            bridge_handle,
            ev_rx,
            mcp_rx,
            run_ctx,
            &out_tx,
            &mut guard,
        )
        .await;
    });

    Ok(Box::pin(tokio_stream::wrappers::ReceiverStream::new(
        out_rx,
    )))
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum OpenBlockKind {
    None,
    Thinking,
    Text,
}

#[allow(clippy::too_many_arguments)]
async fn drive_sse_pump(
    prefetched: std::collections::VecDeque<FirstStep>,
    daemon: Arc<AgyAccountDaemon>,
    acp_session_id: String,
    bridge_handle: Arc<SessionBridgeHandle>,
    mut ev_rx: mpsc::Receiver<SessionTurnEvent>,
    mut mcp_rx: mpsc::Receiver<InterceptedMcpCall>,
    mut run_ctx: TurnRunContext,
    out_tx: &mpsc::Sender<Result<StreamItem, UpstreamError>>,
    abort_guard: &mut InFlightTurnAbortGuard,
) {
    // 本步(最近一个模型步骤)agy 推的上下文总量,见 [`SessionTurnEvent::StepUsage`]
    let mut step_used: Option<u64> = None;
    // 诊断:本 pump 收到 usage_update 的次数
    let mut usage_events: u32 = 0;
    let msg_id = format!("msg_{}", uuid::Uuid::new_v4().simple());
    if send_sse(
        out_tx,
        "message_start",
        json!({
            "type": "message_start",
            "message": {
                "id": msg_id,
                "type": "message",
                "role": "assistant",
                "model": run_ctx.client_model_name,
                "content": [],
                "stop_reason": null,
                "stop_sequence": null,
                "usage": {
                    "input_tokens": 0,
                    "output_tokens": 0,
                    "cache_read_input_tokens": 0,
                    "cache_creation_input_tokens": 0
                }
            }
        }),
    )
    .await
    .is_err()
    {
        return;
    }

    let mut open_block = OpenBlockKind::None;
    let mut next_block_idx: usize = 0;
    let mut emitted_chars: usize = 0;
    let mut text_scrubber = TextLeakScrubber::new(daemon.sandbox_prefixes().to_vec());
    let mut pending_first = prefetched;
    // 本轮已发给客户端的正文字符数(不含思考),以及是否有内置工具被拒且翻译不成(见 TOOLLESS_NUDGE)
    let mut text_emitted: usize = 0;
    let mut denied_builtin: Option<String> = None;
    let mut nudges_left = TOOLLESS_NUDGE_MAX;
    // 压缩轮里已回绝的客户端工具调用次数
    let mut mcp_denied: u32 = 0;

    loop {
        let step = if let Some(f) = pending_first.pop_front() {
            f
        } else if let Ok(ev) = ev_rx.try_recv() {
            // 优先排空已在缓冲区的思考/文本增量,保证块顺序自然(先思考/说明、再工具调用)
            FirstStep::Ev(ev)
        } else {
            tokio::select! {
                biased;
                Some(mcp_call) = mcp_rx.recv() => FirstStep::Mcp(mcp_call),
                ev_opt = ev_rx.recv() => {
                    match ev_opt {
                        Some(ev) => FirstStep::Ev(ev),
                        None => break,
                    }
                }
            }
        };

        // 内置工具被拒后 0 字正文就要收尾:同一会话追发一次续写指令,答案接着流给客户端
        if let FirstStep::Ev(SessionTurnEvent::PromptFinished(Ok(_))) = &step {
            if text_emitted == 0 && nudges_left > 0 {
                if let Some(tool) = denied_builtin.take() {
                    let ev_tx = daemon
                        .active_sessions
                        .lock()
                        .get(&acp_session_id)
                        .map(|r| r.ev_tx.clone());
                    if let Some(ev_tx) = ev_tx {
                        nudges_left -= 1;
                        tracing::info!(
                            account = %run_ctx.account_id,
                            conv = %run_ctx.base_conversation_id,
                            agy_tool = %tool,
                            "agy 本轮内置工具被拒后 0 字正文收尾,追发续写指令"
                        );
                        spawn_prompt(
                            daemon.clone(),
                            acp_session_id.clone(),
                            vec![AcpPromptBlock::Text {
                                text: TOOLLESS_NUDGE.to_string(),
                            }],
                            ev_tx,
                        );
                        continue;
                    }
                }
            }
        }

        match step {
            FirstStep::Ev(SessionTurnEvent::DeniedBuiltin(tool)) => {
                denied_builtin = Some(tool);
            }
            FirstStep::Ev(SessionTurnEvent::UpstreamRetry(notice)) => {
                // 输出中途 agy 重试上游:提示不进正文,重试成功的内容会接着来,彻底失败走收尾报错
                log_midstream_retry(&run_ctx, &notice);
            }
            FirstStep::Ev(SessionTurnEvent::SandboxViolation { tool, path }) => {
                abort_guard.disarm();
                let err = abort_on_violation(
                    &daemon,
                    &acp_session_id,
                    &bridge_handle,
                    &run_ctx,
                    &tool,
                    &path,
                );
                let _ = out_tx.send(Err(err)).await;
                return;
            }
            FirstStep::Ev(SessionTurnEvent::StepUsage(used)) => {
                step_used = Some(max_step_used(step_used, used));
                usage_events += 1;
            }
            FirstStep::Ev(SessionTurnEvent::ThoughtChunk(raw_text)) => {
                let text = scrub_sandbox_in_text(&raw_text, daemon.sandbox_prefixes());
                run_ctx.echo_ring.record(&text);
                if !run_ctx.emit_thinking {
                    continue;
                }
                emitted_chars += text.len();
                if open_block != OpenBlockKind::Thinking {
                    if close_open_block_flushing(
                        out_tx,
                        &mut open_block,
                        &mut next_block_idx,
                        &mut text_scrubber,
                    )
                    .await
                    .is_err()
                    {
                        return;
                    }
                    if send_sse(
                        out_tx,
                        "content_block_start",
                        json!({
                            "type": "content_block_start",
                            "index": next_block_idx,
                            "content_block": { "type": "thinking", "thinking": "" }
                        }),
                    )
                    .await
                    .is_err()
                    {
                        return;
                    }
                    open_block = OpenBlockKind::Thinking;
                }
                if send_sse(
                    out_tx,
                    "content_block_delta",
                    json!({
                        "type": "content_block_delta",
                        "index": next_block_idx,
                        "delta": { "type": "thinking_delta", "thinking": text }
                    }),
                )
                .await
                .is_err()
                {
                    return;
                }
            }

            FirstStep::Ev(SessionTurnEvent::TextChunk(raw_text)) => {
                // 按收到的原文计(脱敏器可能暂扣一段尾巴,不能拿已发出的字数判「0 字」)
                text_emitted += raw_text.len();
                if open_block != OpenBlockKind::Text {
                    if close_open_block_flushing(
                        out_tx,
                        &mut open_block,
                        &mut next_block_idx,
                        &mut text_scrubber,
                    )
                    .await
                    .is_err()
                    {
                        return;
                    }
                    if send_sse(
                        out_tx,
                        "content_block_start",
                        json!({
                            "type": "content_block_start",
                            "index": next_block_idx,
                            "content_block": { "type": "text", "text": "" }
                        }),
                    )
                    .await
                    .is_err()
                    {
                        return;
                    }
                    open_block = OpenBlockKind::Text;
                }
                let safe_emit = text_scrubber.push(&raw_text);
                if !safe_emit.is_empty() {
                    emitted_chars += safe_emit.len();
                    if send_sse(
                        out_tx,
                        "content_block_delta",
                        json!({
                            "type": "content_block_delta",
                            "index": next_block_idx,
                            "delta": { "type": "text_delta", "text": safe_emit }
                        }),
                    )
                    .await
                    .is_err()
                    {
                        return;
                    }
                }
            }

            FirstStep::Mcp(call) if run_ctx.deny_client_tools => {
                // 压缩轮:客户端工具调用不转给客户端,直接回绝让模型把摘要写成文字
                mcp_denied += 1;
                tracing::info!(
                    account = %run_ctx.account_id,
                    conv = %run_ctx.base_conversation_id,
                    tool = %call.client_tool_name,
                    n = mcp_denied,
                    "agy 压缩轮:模型调用客户端工具,已直接回绝"
                );
                let _ = call.reply_tx.send(tools_reply(TOOLS_DISABLED_REPLY));
                // 回绝后若 0 字正文收尾,同样追发一次续写指令(与内置工具被拒同一条兜底)
                denied_builtin.get_or_insert(call.client_tool_name);
                if mcp_denied >= COMPACTION_MAX_DENIED_CALLS {
                    daemon.cancel_session_fire_and_forget(acp_session_id.clone());
                }
            }

            FirstStep::Mcp(first_call) => {
                // 排空缓冲里的前序思考/正文块
                while let Ok(ev) = ev_rx.try_recv() {
                    match ev {
                        SessionTurnEvent::ThoughtChunk(raw_t) => {
                            let t = scrub_sandbox_in_text(&raw_t, daemon.sandbox_prefixes());
                            run_ctx.echo_ring.record(&t);
                            if run_ctx.emit_thinking {
                                if open_block == OpenBlockKind::Text {
                                    let _ = close_open_block_flushing(
                                        out_tx,
                                        &mut open_block,
                                        &mut next_block_idx,
                                        &mut text_scrubber,
                                    )
                                    .await;
                                }
                                let _ = emit_thought_chunk(
                                    out_tx,
                                    &mut open_block,
                                    &mut next_block_idx,
                                    &t,
                                )
                                .await;
                                emitted_chars += t.len();
                            }
                        }
                        SessionTurnEvent::TextChunk(raw_t) => {
                            let safe_t = text_scrubber.push(&raw_t);
                            if !safe_t.is_empty() {
                                let _ = emit_text_chunk(
                                    out_tx,
                                    &mut open_block,
                                    &mut next_block_idx,
                                    &safe_t,
                                )
                                .await;
                                emitted_chars += safe_t.len();
                            }
                        }
                        SessionTurnEvent::StepUsage(used) => {
                            step_used = Some(max_step_used(step_used, used));
                            usage_events += 1;
                        }
                        SessionTurnEvent::SandboxViolation { tool, path } => {
                            abort_guard.disarm();
                            let err = abort_on_violation(
                                &daemon,
                                &acp_session_id,
                                &bridge_handle,
                                &run_ctx,
                                &tool,
                                &path,
                            );
                            let _ = out_tx.send(Err(err)).await;
                            return;
                        }
                        _ => {}
                    }
                }

                // 聚拢同一步并发产生的其它 MCP 工具调用(如并行 Read 多个文件)
                let mut calls = vec![first_call];
                while let Ok(Some(extra_call)) =
                    tokio::time::timeout(PARALLEL_TOOL_COALESCE, mcp_rx.recv()).await
                {
                    calls.push(extra_call);
                }

                if close_open_block_flushing(
                    out_tx,
                    &mut open_block,
                    &mut next_block_idx,
                    &mut text_scrubber,
                )
                .await
                .is_err()
                {
                    return;
                }

                let mut pending_calls = Vec::with_capacity(calls.len());
                for mut c in calls {
                    scrub_sandbox_in_json(&mut c.arguments, daemon.sandbox_prefixes());
                    let arg_str =
                        serde_json::to_string(&c.arguments).unwrap_or_else(|_| "{}".to_string());
                    emitted_chars += arg_str.len();
                    if emit_tool_use_block(
                        out_tx,
                        &mut next_block_idx,
                        &c.tool_use_id,
                        &c.client_tool_name,
                        &arg_str,
                    )
                    .await
                    .is_err()
                    {
                        return;
                    }
                    pending_calls.push((c.tool_use_id, c.reply_tx));
                }

                // 中间工具步:上游只给本步上下文总量(usage_update.used = 输入 + 输出),缓存拆不出 ->
                // 真实总输入 + 模拟缓存比例;没收到 usage_update 就按请求体估算。
                let est_out = ((emitted_chars as u64) / 4).max(1);
                let up = match step_used {
                    Some(used) if used > est_out => crate::cache_sim::StepUpstream::TotalOnly {
                        input_total: used - est_out,
                    },
                    _ => crate::cache_sim::StepUpstream::None,
                };
                let step_usage = settle_and_commit(&mut run_ctx, up, est_out, "mcp_step", usage_events);
                let sse_usage = crate::cache_sim::chat_usage_to_sse_delta(&step_usage);
                let billed_after = run_ctx.chain_billed_in + step_usage.input_tokens;

                if run_ctx.hold_tool_streams {
                    // ⚠️ 必须在发 message_stop 之前写入 HeldTurns!
                    // 客户端一收到 message_stop 就会在 <1ms 内发出携带 tool_result 的下一轮请求。
                    abort_guard.disarm();
                    let held_state = HeldTurnState::new(
                        daemon.clone(),
                        acp_session_id.clone(),
                        bridge_handle.clone(),
                        ev_rx,
                        mcp_rx,
                        run_ctx.tools_fp,
                        run_ctx.current_model.clone(),
                    );
                    let mut held_state = held_state;
                    held_state.chain_billed_in = billed_after;
                    run_ctx.held_turns.put(HeldEntry {
                        account_id: run_ctx.account_id.clone(),
                        base_conversation_id: run_ctx.base_conversation_id.clone(),
                        pending_calls,
                        created_at: Instant::now(),
                        state: held_state,
                    });
                } else {
                    abort_guard.disarm();
                    run_ctx
                        .session_registry
                        .forget(&run_ctx.base_conversation_id, "mcp_step_without_hold");
                    daemon.close_session_fire_and_forget(acp_session_id.clone());
                }

                let _ = out_tx.send(Ok(StreamItem::Usage(step_usage))).await;
                let _ = send_sse(
                    out_tx,
                    "message_delta",
                    json!({
                        "type": "message_delta",
                        "delta": { "stop_reason": "tool_use", "stop_sequence": null },
                        "usage": sse_usage
                    }),
                )
                .await;
                let _ = send_sse(out_tx, "message_stop", json!({ "type": "message_stop" })).await;
                return;
            }

            FirstStep::Ev(SessionTurnEvent::TranslatedBuiltinCall {
                tool_use_id,
                client_tool_name,
                arguments,
                agy_tool_name,
            }) => {
                // 宿主内置工具已被 deny,把翻译好的客户端工具发给下游。
                // 2026-11-15:不再关会话 —— 取消当轮后把会话留作温热会话,客户端带回结果时
                // 只在同一 ACP 会话里续发这条结果(见 `context::PendingBuiltinResult`)。
                // 以前每步都关会话、下一步整段历史折叠成文本重开,模型(尤其 opencode 下)
                // 把折叠历史当成「上一个助手做到一半」,反复重跑同一条 ls。
                abort_guard.disarm();

                if close_open_block_flushing(
                    out_tx,
                    &mut open_block,
                    &mut next_block_idx,
                    &mut text_scrubber,
                )
                .await
                .is_err()
                {
                    drop_translated_turn(&daemon, &acp_session_id, &bridge_handle, &run_ctx);
                    return;
                }
                let arg_str =
                    serde_json::to_string(&arguments).unwrap_or_else(|_| "{}".to_string());
                if emit_tool_use_block(
                    out_tx,
                    &mut next_block_idx,
                    &tool_use_id,
                    &client_tool_name,
                    &arg_str,
                )
                .await
                .is_err()
                {
                    drop_translated_turn(&daemon, &acp_session_id, &bridge_handle, &run_ctx);
                    return;
                }

                // 取消当轮并等它收尾,**在发 message_stop 之前**把会话登记成温热会话:
                // 客户端一收到 message_stop 就会带结果发下一轮,登记晚了就只能折叠重铺。
                let finished_usage = park_translated_turn(
                    &daemon,
                    &acp_session_id,
                    &bridge_handle,
                    &mut ev_rx,
                    &run_ctx,
                    PendingBuiltinResult {
                        tool_use_ids: vec![tool_use_id.clone()],
                        agy_tool: agy_tool_name,
                        client_tool: client_tool_name.clone(),
                    },
                )
                .await;

                let est_out = ((emitted_chars + arg_str.len()) as u64 / 4).max(1);
                // 取消收尾的 session/prompt 结果带本轮真实用量(单步时含真实缓存拆分)
                let up = finished_upstream(
                    finished_usage.as_ref(),
                    run_ctx.chain_billed_in,
                    step_used,
                    est_out,
                    usage_events,
                );
                let chat_usage = settle_and_commit(&mut run_ctx, up, est_out, "builtin", usage_events);
                let sse_usage = crate::cache_sim::chat_usage_to_sse_delta(&chat_usage);
                let _ = out_tx.send(Ok(StreamItem::Usage(chat_usage))).await;
                let _ = send_sse(
                    out_tx,
                    "message_delta",
                    json!({
                        "type": "message_delta",
                        "delta": { "stop_reason": "tool_use", "stop_sequence": null },
                        "usage": sse_usage
                    }),
                )
                .await;
                let _ = send_sse(out_tx, "message_stop", json!({ "type": "message_stop" })).await;
                return;
            }

            FirstStep::Ev(SessionTurnEvent::PromptFinished(res)) => {
                abort_guard.disarm();
                daemon.active_sessions.lock().remove(&acp_session_id);
                bridge_handle.set_interceptor(None);

                match res {
                    Ok(val) => {
                        if next_block_idx == 0 && open_block == OpenBlockKind::None {
                            // 空收尾保底发一个空 text 块,保证 Anthropic 消息结构合法
                            let _ = send_sse(
                                out_tx,
                                "content_block_start",
                                json!({
                                    "type": "content_block_start",
                                    "index": 0,
                                    "content_block": { "type": "text", "text": "" }
                                }),
                            )
                            .await;
                            open_block = OpenBlockKind::Text;
                        }
                        if close_open_block_flushing(
                            out_tx,
                            &mut open_block,
                            &mut next_block_idx,
                            &mut text_scrubber,
                        )
                        .await
                        .is_err()
                        {
                            return;
                        }

                        let raw_stop = val
                            .get("stopReason")
                            .and_then(Value::as_str)
                            .unwrap_or("end_turn");
                        let stop_reason = match raw_stop {
                            "max_tokens" | "length" => "max_tokens",
                            _ => "end_turn",
                        };

                        let acp_usage: AcpTurnUsage = val
                            .get("usage")
                            .cloned()
                            .and_then(|u| serde_json::from_value(u).ok())
                            .unwrap_or_default();

                        if run_ctx.cache_session {
                            // 有稳定亲和键的多轮对话:挂上自动关闭守卫登记进温热表(淘汰/过期时自动发 session/close!)
                            let close_guard = session_close_guard(&daemon, &acp_session_id);
                            run_ctx.session_registry.confirm(
                                &run_ctx.base_conversation_id,
                                WarmSessionRecord {
                                    account_id: run_ctx.account_id.clone(),
                                    acp_session_id: acp_session_id.clone(),
                                    bridge_handle: bridge_handle.clone(),
                                    completed_req_fps: run_ctx.req_all_msg_fps.clone(),
                                    tools_fp: run_ctx.tools_fp,
                                    current_model: run_ctx.current_model.clone(),
                                    updated_at: Instant::now(),
                                    close_guard,
                                    pending_builtin: None,
                                    daemon_instance: daemon.instance_id,
                                },
                            );
                        } else {
                            // 无亲和键的单次请求(如 /probe 或裸单轮脚本):立即关闭回收,零残留!
                            daemon.close_session_fire_and_forget(acp_session_id.clone());
                        }

                        let est_out = ((emitted_chars as u64) / 4).max(1);
                        let up = finished_upstream(
                            Some(&acp_usage),
                            run_ctx.chain_billed_in,
                            step_used,
                            est_out,
                            usage_events,
                        );
                        let final_usage =
                            settle_and_commit(&mut run_ctx, up, est_out, "end_turn", usage_events);
                        let _ = out_tx.send(Ok(StreamItem::Usage(final_usage.clone()))).await;
                        let _ = send_sse(
                            out_tx,
                            "message_delta",
                            json!({
                                "type": "message_delta",
                                "delta": { "stop_reason": stop_reason, "stop_sequence": null },
                                "usage": crate::cache_sim::chat_usage_to_sse_delta(&final_usage)
                            }),
                        )
                        .await;
                        let _ = send_sse(out_tx, "message_stop", json!({ "type": "message_stop" }))
                            .await;
                    }
                    Err(e) => {
                        run_ctx
                            .session_registry
                            .forget(&run_ctx.base_conversation_id, "prompt_error");
                        daemon.close_session_fire_and_forget(acp_session_id);
                        let _ = out_tx.send(Err(e)).await;
                    }
                }
                return;
            }
        }
    }
}

/// 正文到目前为止是否仍可能是一段行内错误(空白,或以 `⚠` 开头)。
/// agy 另一种行内错误:`⚠ API error (attempt N): request failed: 详情`(无 STATUS/code)。
///
/// 线上 11-15 主要是 `stream idle timeout (5m0s): context deadline exceeded`——上游模型 5 分钟
/// 没吐一个字,与号无关:按模型级过载报 529(不记账号失败;已提交上游故 worker 不再同号重试),
/// 让客户端自行重试,而不是 200 + 一句报错正文让客户端当成正常收尾。
fn classify_inline_api_error(account_id: &str, rest: &str) -> Option<UpstreamError> {
    let after = rest.strip_prefix("API error (attempt ")?;
    let (_, detail) = after.split_once("):")?;
    let detail = detail.trim();
    let lower = detail.to_ascii_lowercase();
    let delivery = RequestDelivery::Submitted;
    if lower.contains("deadline exceeded") || lower.contains("idle timeout") || lower.contains("timed out") {
        let diag = format!(
            "agy 上游行内错误 (account={account_id}): 上游流空闲超时 {}",
            truncate_diag(detail, 400)
        );
        return Some(
            UpstreamError::new(UpstreamErrorKind::Overloaded, diag)
                .with_status(529)
                .with_delivery(delivery),
        );
    }
    Some(classify_rpc_error(
        "session/prompt",
        account_id,
        RpcErrorObj {
            code: 0,
            message: detail.to_string(),
        },
        delivery,
    ))
}

/// agy 自动重试上游时推的提示行前缀(`⚠ API error (attempt N): <上游报错>`)。
const RETRY_NOTICE_PREFIX: &str = "API error (attempt ";

/// 一段正文是否**整段**都是 agy 的重试提示行;是则返回去掉 `⚠` 与首尾空白、逐行拼好的提示。
///
/// 2026-11-17 线上:谷歌回 429 时 agy 边重试边把这几行当正文推出来,网关原样转发,
/// chatbox 客户端收到 HTTP 200、正文却是三行 `RESOURCE_EXHAUSTED (code 429)`,随后流半截断掉。
/// 只要有一行不是提示(模型正文恰好以 ⚠ 开头等),整段照旧当正文,宁可漏判不误吞。
fn retry_notice_of(text: &str) -> Option<String> {
    let mut lines = Vec::new();
    for line in text.lines().map(str::trim).filter(|l| !l.is_empty()) {
        let rest = line.strip_prefix('\u{26a0}')?.trim_start();
        if !rest.starts_with(RETRY_NOTICE_PREFIX) || !rest.contains("):") {
            return None;
        }
        lines.push(rest);
    }
    (!lines.is_empty()).then(|| lines.join("\n"))
}

/// 重试提示是否是「上游流静默超时」(本轮已经救不回来,见 [`is_upstream_stall_text`])。
fn is_stall_notice(notice: &str) -> bool {
    let lower = notice.to_ascii_lowercase();
    lower.contains("stream idle timeout") || lower.contains("deadline exceeded")
}

/// 看到过重试提示之后本轮失败:按过载(529)交回,不按限流。
///
/// 谷歌对某些**内容**也回 `429 Resource has been exhausted`(换哪个号都一样,2026-11-17 某
/// chatbox 对话在 4 个号上全挂)。调度器把限流当号的问题、送号去冷却,内容触发的 429 会把
/// 健康号一个个冷却掉(11-16 事故同一模式)。过载不扣号的健康分,对外是 529,客户端自行重试。
/// 真额度用完(`QuotaExhausted`)等其他类型原样保留。
fn soften_after_retries(err: UpstreamError) -> UpstreamError {
    if err.kind != UpstreamErrorKind::RateLimited {
        return err;
    }
    let delivery = err.delivery;
    UpstreamError::new(UpstreamErrorKind::Overloaded, err.message)
        .with_status(529)
        .with_delivery(delivery)
}

/// 上游某个模型暂时没有算力时给客户端的提示(不带上游名、账号)。
///
/// 2026-11-21 晚:argon 在个别号所在的后端反复报 `UNAVAILABLE (code 503): No capacity available for
/// model gemini-4-argon-high on the server`,重试 30 秒不出字后按过载交回,客户端只看到「服务繁忙」,
/// 不知道换个档位/模型就能用。用户要求给一句明确提示。
pub(crate) const MODEL_CAPACITY_HINT: &str =
    "该模型上游暂时没有可用算力(服务端容量不足,与账户额度无关),请稍后重试,或换用同模型的其他思考档位/其他模型";

/// 重试提示之后本轮没有任何输出就收尾或等超时:用最后一条提示还原成结构化错误(过载口径)。
/// 最后一条是「某模型没有算力」时,对外换成 [`MODEL_CAPACITY_HINT`]。
fn retry_exhausted_error(account_id: &str, last_notice: &str) -> UpstreamError {
    let last_line = last_notice.lines().last().unwrap_or(last_notice);
    let e = match classify_inline_api_error(account_id, last_line) {
        Some(e) => soften_after_retries(e),
        None => UpstreamError::new(
            UpstreamErrorKind::Overloaded,
            format!("agy 上游重试未果 (account={account_id}): {}", truncate_diag(last_line, 400)),
        )
        .with_status(529)
        .with_delivery(RequestDelivery::Submitted),
    };
    if e.kind == UpstreamErrorKind::Overloaded && last_line.contains("No capacity available") {
        e.with_client_hint(MODEL_CAPACITY_HINT)
    } else {
        e
    }
}

fn looks_like_inline_error_prefix(text: &str) -> bool {
    let t = text.trim_start();
    t.is_empty() || t.starts_with('\u{26a0}')
}

/// 完整的「上游流静默超时」行内报错(2026-11-16)。
///
/// carbon/argon 在 Google 侧卡住 5 分钟没出字时,agy 推一行
/// `⚠ API error (attempt 1): request failed: stream idle timeout (5m0s): context deadline exceeded`,
/// 本轮随后以失败告终,但收尾信号常常晚于 [`INLINE_ERROR_WAIT`] 才到 —— 旧逻辑等满 10 秒就把
/// 这句报错当正文发给客户端,紧接着流半截断掉(线上 20 分钟 carbon 断 7 次,全是这样)。
/// 看到完整的这一行就不必再等:取消本轮,按过载(529)交回,客户端自动重试。
fn is_upstream_stall_text(text: &str) -> bool {
    let t = text.trim();
    let Some(rest) = t.strip_prefix('\u{26a0}') else {
        return false;
    };
    let lower = rest.trim_start().to_ascii_lowercase();
    text.ends_with('\n')
        && lower.starts_with("api error (attempt")
        && (lower.contains("stream idle timeout") || lower.contains("deadline exceeded"))
}

/// 真 agy 把额度用完渲染成的行内提示(不带 `STATUS (code N)`):
/// `⚠ Individual quota reached. Please upgrade your subscription to increase your limits. Resets in 2h8m20s.`
///
/// 2026-11-20 线上:Pro 号 5 小时窗口到顶(额度查询还显示 97%)后,每条请求都以这一行正文 + end_turn
/// 收尾。旧逻辑只认 `STATUS (code N)` 形状,把它当 200 正文转给客户端(还按整段上下文计了费),
/// 也没让调度器冷却这个号,同一个号 12 分钟里连吐 7 次。
/// 只认**整段只有这一行**:模型正文恰好提到这句话时不误吞。
fn classify_inline_quota_text(account_id: &str, rest: &str) -> Option<UpstreamError> {
    if rest.lines().filter(|l| !l.trim().is_empty()).count() != 1 {
        return None;
    }
    let lower = rest.to_ascii_lowercase();
    if !lower.starts_with("individual quota reached") && !lower.starts_with("third-party quota reached") {
        return None;
    }
    let diag = format!(
        "agy 上游行内错误 (account={account_id}): 额度用完 {}",
        truncate_diag(rest, 400)
    );
    // 谷歌拒的是这次模型调用本身,什么都没执行:按未送达交回,调度器才会冷却本号并换号重试。
    let e = UpstreamError::new(UpstreamErrorKind::QuotaExhausted, diag)
        .with_status(429)
        .with_delivery(RequestDelivery::NotSubmitted);
    Some(match parse_quota_reset(rest, now_unix_secs()) {
        Some(t) => e.with_quota_resets_at(t),
        None => e,
    })
}

/// 解析 agy 行内错误正文 `⚠ STATUS (code N): 详情`,还原成结构化错误;不是这种格式返回 `None`。
pub(crate) fn classify_inline_error(account_id: &str, text: &str) -> Option<UpstreamError> {
    let t = text.trim();
    let rest = t.strip_prefix('\u{26a0}')?.trim_start();
    if let Some(e) = classify_inline_quota_text(account_id, rest) {
        return Some(e);
    }
    if let Some(e) = classify_inline_api_error(account_id, rest) {
        return Some(e);
    }
    let (status, after) = rest.split_once(" (code ")?;
    if status.is_empty() || !status.chars().all(|c| c.is_ascii_uppercase() || c == '_') {
        return None;
    }
    let (code_str, detail) = after.split_once(')')?;
    let code: u16 = code_str.trim().parse().ok()?;
    let diag = format!(
        "agy 上游行内错误 (account={account_id}): {status} (code {code}){}",
        truncate_diag(detail, 600)
    );
    let delivery = RequestDelivery::Submitted;
    Some(match (code, status) {
        // 请求本身不合法(工具 schema 等):换号也一样错,直接把 400 还给客户端
        (400, _) | (_, "INVALID_ARGUMENT") | (_, "FAILED_PRECONDITION") => {
            UpstreamError::new(UpstreamErrorKind::BadRequest, diag)
                .with_status(400)
                .with_delivery(delivery)
        }
        // 该号无此模型权限(如免费号调 argon 404)
        (404, _) | (_, "NOT_FOUND") => UpstreamError::new(UpstreamErrorKind::ModelNotAvailable, diag)
            .with_status(404)
            .with_delivery(delivery),
        _ => classify_rpc_error(
            "session/prompt",
            account_id,
            RpcErrorObj {
                code: i64::from(code),
                message: format!("{status} {code} {detail}"),
            },
            delivery,
        ),
    })
}

/// 同一步里多次 `usage_update` 取最大值:每次是**单次模型调用**的上下文总量,
/// 最大那次才是对话本身的上下文(agy 的辅助调用更小)。
fn max_step_used(prev: Option<u64>, used: u64) -> u64 {
    prev.map_or(used, |p| p.max(used))
}

/// 由 `session/prompt` 收尾用量 + 链路状态算出本步可用的上游用量。
///
/// 报给客户端的 `input`(含缓存)会被客户端当成**上下文长度**显示、并据此决定何时压缩,
/// 所以这里要的是「本步单次模型调用的上下文」,不是「本步花掉的输入之和」:
///
/// - 本链前面没有已报的步骤、且本步只调了一次模型:收尾值就是本步真实值,含真实缓存拆分;
/// - 本步 agy 调了不止一次模型(`usage_events >= 2`):收尾值/累计差是几次调用之和,
///   取本步 `usage_update` 的最大单次值。2026-11-16 线上:18.7 万上下文的对话收尾步报成
///   51.7 万、下一轮又「掉回」18 万,客户端上下文显示乱跳;
/// - 挂流续跑链路:有本步 `usage_update` 就直接用它;没有才用「整链累计 − 前面已报」,
///   (前面若有按请求体估算的步,差值会被带偏),再不行按请求体估算。
fn finished_upstream(
    usage: Option<&AcpTurnUsage>,
    chain_billed_in: u64,
    step_used: Option<u64>,
    est_out: u64,
    usage_events: u32,
) -> crate::cache_sim::StepUpstream {
    use crate::cache_sim::StepUpstream;
    let from_step = || match step_used {
        Some(used) if used > est_out => StepUpstream::TotalOnly {
            input_total: used - est_out,
        },
        _ => StepUpstream::None,
    };
    let Some(u) = usage else {
        return from_step();
    };
    let total_in = u
        .input_tokens
        .saturating_add(u.cached_read_tokens)
        .saturating_add(u.cached_write_tokens);
    if total_in == 0 {
        return from_step();
    }
    let step_real = from_step();
    let has_step_real = step_real != StepUpstream::None;
    if usage_events >= 2 && has_step_real {
        return step_real;
    }
    if chain_billed_in == 0 {
        return StepUpstream::Full {
            input_total: total_in,
            cached_read: u.cached_read_tokens,
            cached_write: u.cached_write_tokens,
            output: u.output_tokens.saturating_add(u.thought_tokens),
        };
    }
    if has_step_real {
        return step_real;
    }
    match total_in.checked_sub(chain_billed_in) {
        Some(rest) if rest > 0 => StepUpstream::TotalOnly { input_total: rest },
        _ => StepUpstream::None,
    }
}

/// 结算本步用量并提交虚拟缓存前缀(成功出结果才提交,与 gw-cursor 同语义)。
fn settle_and_commit(
    run_ctx: &mut TurnRunContext,
    up: crate::cache_sim::StepUpstream,
    est_out: u64,
    exit: &'static str,
    usage_events: u32,
) -> ChatUsage {
    let usage = crate::cache_sim::settle_usage(up, run_ctx.sim, est_out);
    if let Some(fps) = run_ctx.sim_fps.take() {
        crate::cache_sim::commit(&run_ctx.sim_key, &run_ctx.current_model, fps);
    }
    tracing::info!(
        account = %run_ctx.account_id,
        conv = %run_ctx.base_conversation_id,
        exit,
        usage_events,
        chain_billed_in = run_ctx.chain_billed_in,
        sim_total = run_ctx.sim.total_tokens,
        upstream = ?up,
        input = usage.input_tokens,
        cache_read = usage.cache_read_tokens,
        real_cache_read = usage.real_cache_read_tokens,
        "agy 本步用量结算"
    );
    usage
}

/// 越界读被检测到:回收会话(内容可能已进模型上下文,不能再续)并给出对客户端的错误。
fn abort_on_violation(
    daemon: &Arc<AgyAccountDaemon>,
    acp_session_id: &str,
    bridge_handle: &Arc<SessionBridgeHandle>,
    run_ctx: &TurnRunContext,
    tool: &str,
    path: &str,
) -> UpstreamError {
    tracing::warn!(
        account = %run_ctx.account_id,
        conv = %run_ctx.base_conversation_id,
        tool,
        path,
        "agy 读类工具越界(服务器本地路径),已取消该轮并回收会话"
    );
    daemon.active_sessions.lock().remove(acp_session_id);
    bridge_handle.set_interceptor(None);
    run_ctx
        .session_registry
        .forget(&run_ctx.base_conversation_id, "sandbox_violation");
    daemon.close_session_fire_and_forget(acp_session_id.to_string());
    UpstreamError::new(
        UpstreamErrorKind::BadRequest,
        "请求已中止:模型试图读取服务器本地的非授权路径。请改用你自己的工具读取本机文件。",
    )
    .with_status(400)
    .with_delivery(RequestDelivery::Submitted)
}

/// 内置工具翻译轮无法保留时的回收:关会话、清温热记录(旧行为)。
fn drop_translated_turn(
    daemon: &Arc<AgyAccountDaemon>,
    acp_session_id: &str,
    bridge_handle: &Arc<SessionBridgeHandle>,
    run_ctx: &TurnRunContext,
) {
    bridge_handle.set_interceptor(None);
    run_ctx
        .session_registry
        .forget(&run_ctx.base_conversation_id, "translated_turn_dropped");
    daemon.close_session_fire_and_forget(acp_session_id.to_string());
}

/// 温热会话记录被淘汰时的收尾:进程还在就 `session/close`(连带删盘上记录);
/// 进程已经没了(轮换、崩溃)就直接删盘上记录,免得越积越多。
fn session_close_guard(daemon: &Arc<AgyAccountDaemon>, acp_session_id: &str) -> Arc<SessionCloseGuard> {
    let weak_daemon = Arc::downgrade(daemon);
    let home_dir = daemon.home_dir.clone();
    let sid = acp_session_id.to_string();
    SessionCloseGuard::new(move || match weak_daemon.upgrade() {
        Some(d) => d.close_session_fire_and_forget(sid),
        None => crate::sandbox::remove_session_records(&home_dir, &sid),
    })
}

/// 取消内置工具翻译轮并把 ACP 会话登记为温热会话(带 `pending_builtin`),
/// 下一轮客户端带回对应 `tool_result` 时在同一会话增量续发。
///
/// 返回取消收尾时 agy 报的本步用量(拿不到返回 `None`)。
/// 等不到收尾、收尾报错、或本会话不适合缓存时退回旧行为(关会话),下一轮折叠重铺。
async fn park_translated_turn(
    daemon: &Arc<AgyAccountDaemon>,
    acp_session_id: &str,
    bridge_handle: &Arc<SessionBridgeHandle>,
    ev_rx: &mut mpsc::Receiver<SessionTurnEvent>,
    run_ctx: &TurnRunContext,
    pending: PendingBuiltinResult,
) -> Option<AcpTurnUsage> {
    if !run_ctx.cache_session || !run_ctx.session_registry.is_stateful() {
        drop_translated_turn(daemon, acp_session_id, bridge_handle, run_ctx);
        return None;
    }

    daemon.cancel_session_fire_and_forget(acp_session_id.to_string());
    // 排空到 PromptFinished:期间模型对 deny 的反应(文字、再次调工具被拒)全部丢弃
    let finished = tokio::time::timeout(TRANSLATED_CANCEL_WAIT, async {
        while let Some(ev) = ev_rx.recv().await {
            if let SessionTurnEvent::PromptFinished(res) = ev {
                return Some(res);
            }
        }
        None
    })
    .await;

    daemon.active_sessions.lock().remove(acp_session_id);
    bridge_handle.set_interceptor(None);

    let val = match finished {
        Ok(Some(Ok(v))) => v,
        other => {
            tracing::warn!(
                account = %run_ctx.account_id,
                session_id = acp_session_id,
                outcome = match &other {
                    Err(_) => "timeout",
                    Ok(None) => "channel_closed",
                    Ok(Some(Err(_))) => "rpc_error",
                    Ok(Some(Ok(_))) => "ok",
                },
                "agy 内置工具翻译轮取消收尾失败,回收会话(下一轮折叠重铺)"
            );
            drop_translated_turn(daemon, acp_session_id, bridge_handle, run_ctx);
            return None;
        }
    };

    let close_guard = session_close_guard(daemon, acp_session_id);
    tracing::info!(
        account = %run_ctx.account_id,
        session_id = acp_session_id,
        agy_tool = %pending.agy_tool,
        client_tool = %pending.client_tool,
        "agy 内置工具翻译轮已保留会话,等客户端结果增量续发"
    );
    run_ctx.session_registry.confirm(
        &run_ctx.base_conversation_id,
        WarmSessionRecord {
            account_id: run_ctx.account_id.clone(),
            acp_session_id: acp_session_id.to_string(),
            bridge_handle: bridge_handle.clone(),
            completed_req_fps: run_ctx.req_all_msg_fps.clone(),
            tools_fp: run_ctx.tools_fp,
            current_model: run_ctx.current_model.clone(),
            updated_at: Instant::now(),
            close_guard,
            pending_builtin: Some(pending),
            daemon_instance: daemon.instance_id,
        },
    );

    val.get("usage")
        .cloned()
        .and_then(|u| serde_json::from_value::<AcpTurnUsage>(u).ok())
}

async fn send_sse(
    out_tx: &mpsc::Sender<Result<StreamItem, UpstreamError>>,
    event: &str,
    data: Value,
) -> Result<(), ()> {
    out_tx
        .send(Ok(StreamItem::Sse(SseEvent::new(event, data))))
        .await
        .map_err(|_| ())
}

/// 流式文本跨块沙箱路径清洗器:
/// 正常正文零延迟直接吐出;仅当块末尾恰好落在 `file:///tmp/...` 或 `/tmp/...` 的半截前缀上时
/// 暂存末尾几十字节直到下一块拼齐后一并抹除,防止跨 SSE 块边界漏出沙箱目录。
struct TextLeakScrubber {
    prefixes: Vec<String>,
    watch_patterns: Vec<String>,
    /// 不会继续增长为其它更长监听模式的叶子斜杠前缀(如 `.../workspace/`),一旦凑齐可立即剥除。
    leaf_slash_patterns: Vec<String>,
    buf: String,
}

impl TextLeakScrubber {
    fn new(prefixes: Vec<String>) -> Self {
        let mut watch_patterns = Vec::new();
        for pfx in &prefixes {
            let clean = pfx.trim_end_matches('/');
            if !clean.is_empty() {
                watch_patterns.push(format!("file://{clean}/"));
                watch_patterns.push(format!("{clean}/"));
            }
        }
        let leaf_slash_patterns = watch_patterns
            .iter()
            .filter(|cand| {
                !watch_patterns
                    .iter()
                    .any(|other| other.len() > cand.len() && other.starts_with(cand.as_str()))
            })
            .cloned()
            .collect();
        Self {
            prefixes,
            watch_patterns,
            leaf_slash_patterns,
            buf: String::new(),
        }
    }

    fn push(&mut self, chunk: &str) -> String {
        if self.watch_patterns.is_empty() {
            return chunk.to_string();
        }
        self.buf.push_str(chunk);
        // 1. 先立即剥除已完整凑齐的最长叶子斜杠前缀(避免其尾斜杠 `/` 误触新一轮前缀滞留)
        for leaf in &self.leaf_slash_patterns {
            if self.buf.contains(leaf.as_str()) {
                self.buf = self.buf.replace(leaf.as_str(), "");
            }
        }

        // 2. 先定界滞留尾部(例如刚收到 `/tmp/rt`、下一块才是 `/workspace/alpha.txt` 时绝不提前替换父目录!)
        let max_pat = self
            .watch_patterns
            .iter()
            .map(String::len)
            .max()
            .unwrap_or(0);
        let search_from = self.buf.len().saturating_sub(max_pat);
        let mut hold_from = self.buf.len();

        for (idx, _) in self.buf.char_indices() {
            if idx < search_from {
                continue;
            }
            let suffix = &self.buf[idx..];
            if self
                .watch_patterns
                .iter()
                .any(|pat| pat.len() > suffix.len() && pat.starts_with(suffix))
            {
                hold_from = idx;
                break;
            }
        }

        if hold_from == 0 {
            return String::new();
        }
        let ready = self.buf[..hold_from].to_string();
        self.buf.drain(..hold_from);
        scrub_sandbox_in_text(&ready, &self.prefixes)
    }

    fn flush(&mut self) -> String {
        if self.buf.is_empty() {
            return String::new();
        }
        let raw = std::mem::take(&mut self.buf);
        scrub_sandbox_in_text(&raw, &self.prefixes)
    }
}

async fn close_open_block_flushing(
    out_tx: &mpsc::Sender<Result<StreamItem, UpstreamError>>,
    open_block: &mut OpenBlockKind,
    next_block_idx: &mut usize,
    text_scrubber: &mut TextLeakScrubber,
) -> Result<(), ()> {
    if *open_block == OpenBlockKind::Text {
        let tail = text_scrubber.flush();
        if !tail.is_empty() {
            send_sse(
                out_tx,
                "content_block_delta",
                json!({
                    "type": "content_block_delta",
                    "index": *next_block_idx,
                    "delta": { "type": "text_delta", "text": tail }
                }),
            )
            .await?;
        }
    }
    close_open_block(out_tx, open_block, next_block_idx).await
}

async fn close_open_block(
    out_tx: &mpsc::Sender<Result<StreamItem, UpstreamError>>,
    open_block: &mut OpenBlockKind,
    next_block_idx: &mut usize,
) -> Result<(), ()> {
    if *open_block != OpenBlockKind::None {
        send_sse(
            out_tx,
            "content_block_stop",
            json!({ "type": "content_block_stop", "index": *next_block_idx }),
        )
        .await?;
        *open_block = OpenBlockKind::None;
        *next_block_idx += 1;
    }
    Ok(())
}

async fn emit_thought_chunk(
    out_tx: &mpsc::Sender<Result<StreamItem, UpstreamError>>,
    open_block: &mut OpenBlockKind,
    next_block_idx: &mut usize,
    text: &str,
) -> Result<(), ()> {
    if *open_block != OpenBlockKind::Thinking {
        close_open_block(out_tx, open_block, next_block_idx).await?;
        send_sse(
            out_tx,
            "content_block_start",
            json!({
                "type": "content_block_start",
                "index": *next_block_idx,
                "content_block": { "type": "thinking", "thinking": "" }
            }),
        )
        .await?;
        *open_block = OpenBlockKind::Thinking;
    }
    send_sse(
        out_tx,
        "content_block_delta",
        json!({
            "type": "content_block_delta",
            "index": *next_block_idx,
            "delta": { "type": "thinking_delta", "thinking": text }
        }),
    )
    .await
}

async fn emit_text_chunk(
    out_tx: &mpsc::Sender<Result<StreamItem, UpstreamError>>,
    open_block: &mut OpenBlockKind,
    next_block_idx: &mut usize,
    text: &str,
) -> Result<(), ()> {
    if *open_block != OpenBlockKind::Text {
        close_open_block(out_tx, open_block, next_block_idx).await?;
        send_sse(
            out_tx,
            "content_block_start",
            json!({
                "type": "content_block_start",
                "index": *next_block_idx,
                "content_block": { "type": "text", "text": "" }
            }),
        )
        .await?;
        *open_block = OpenBlockKind::Text;
    }
    send_sse(
        out_tx,
        "content_block_delta",
        json!({
            "type": "content_block_delta",
            "index": *next_block_idx,
            "delta": { "type": "text_delta", "text": text }
        }),
    )
    .await
}

async fn emit_tool_use_block(
    out_tx: &mpsc::Sender<Result<StreamItem, UpstreamError>>,
    next_block_idx: &mut usize,
    tool_use_id: &str,
    tool_name: &str,
    arg_json_str: &str,
) -> Result<(), ()> {
    let idx = *next_block_idx;
    send_sse(
        out_tx,
        "content_block_start",
        json!({
            "type": "content_block_start",
            "index": idx,
            "content_block": {
                "type": "tool_use",
                "id": tool_use_id,
                "name": tool_name,
                "input": {}
            }
        }),
    )
    .await?;
    send_sse(
        out_tx,
        "content_block_delta",
        json!({
            "type": "content_block_delta",
            "index": idx,
            "delta": {
                "type": "input_json_delta",
                "partial_json": arg_json_str
            }
        }),
    )
    .await?;
    send_sse(
        out_tx,
        "content_block_stop",
        json!({ "type": "content_block_stop", "index": idx }),
    )
    .await?;
    *next_block_idx += 1;
    Ok(())
}

// ─────────────────────── 辅助函数 ───────────────────────

fn ensure_private_dir(p: &Path) -> Result<(), UpstreamError> {
    std::fs::create_dir_all(p).map_err(|e| {
        UpstreamError::new(
            UpstreamErrorKind::ServerError,
            format!("创建隔离运行目录 {} 失败: {e}", p.display()),
        )
        .with_delivery(RequestDelivery::NotSubmitted)
    })?;
    let _ = std::fs::set_permissions(p, std::fs::Permissions::from_mode(0o700));
    Ok(())
}

fn hashed_acct_dir_name(account_id: &str) -> String {
    let mut h = Sha256::new();
    h.update(account_id.as_bytes());
    let hex: String = h.finalize()[..8]
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    format!("s-{hex}")
}

/// 将数据库中的 `expires_at`(可能为空、Unix 秒/毫秒字符串或 RFC3339)转为 Go `time.Time` JSON 可解析的 UTC RFC3339,
/// 同时返回对应的 Unix 秒时间戳供续期窗口判断。
fn normalize_expiry_for_agy(raw: &str) -> (String, Option<i64>) {
    if let Some(unix_secs) = parse_expiry_to_unix(raw) {
        if unix_secs > now_unix_secs() + 60 {
            return (format_unix_utc(unix_secs), Some(unix_secs));
        }
    }
    ("2000-01-01T00:00:00Z".to_string(), None)
}

#[derive(Debug, Clone)]
struct IdeRefreshedToken {
    access_token: String,
    refresh_token: Option<String>,
    expiry_rfc3339: String,
    email: Option<String>,
    /// 由官方刷新器刷出(RT 属于 1.5.30+ 新客户端)。
    cli_client: bool,
}

/// [`AgyDaemonPool::verify_rt_after_auth_failure`] 的结论。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RtVerdict {
    Alive,
    Dead,
    Unknown,
}

#[derive(Debug)]
enum IdeRefreshOutcome {
    Refreshed(IdeRefreshedToken),
    FallbackToNativeCli { cache_non_ide: bool },
}

/// `extra.agy_oauth_client`:RT 归属客户端提示,形如 `cli:<RT 指纹>`。绑 RT 指纹——换了 RT 提示自动失效,
/// 不会把后来换上的 IDE 客户端 RT 误送给新客户端刷新。
const OAUTH_CLIENT_HINT_KEY: &str = "agy_oauth_client";

fn cli_hint_value(rt_fp: u64) -> String {
    format!("cli:{rt_fp:016x}")
}

/// `extra.agy_cli_at_fp`:官方刷新器刷出的 access_token 指纹(见 `TokenWriteback::cli_at_fp`)。
const CLI_AT_FP_KEY: &str = "agy_cli_at_fp";

fn cli_at_fp_value(access_token: &str) -> String {
    format!("{:016x}", rt_fingerprint(access_token))
}

fn account_hints_cli(account: &Account, rt_fp: u64) -> bool {
    account
        .extra_str(OAUTH_CLIENT_HINT_KEY)
        .map(str::trim)
        .is_some_and(|v| v == cli_hint_value(rt_fp))
}

/// 按 RT 归属的客户端刷新(2026-12-13 起新旧共存):
/// - IDE 客户端(1.5.28 及以前登录)签发:网关经本号代理直接刷新;
/// - 1.5.30+ 个人登录新客户端签发(IDE 刷新回 `unauthorized_client`,或已有归属提示):交给官方刷新器
///   ([`CliRefresher`]),它刷不动(RT 被拒)按 RT 已死处理;
/// - 没有官方刷新器时,新客户端 RT 回到旧行为 `FallbackToNativeCli { cache_non_ide: true }`。
async fn refresh_rt(
    account: &Account,
    refresh_token: &str,
    effective_proxy: Option<&str>,
    acct_dir: &Path,
    non_ide_rt_hashes: &Mutex<HashSet<u64>>,
    cli: Option<&CliRefresher>,
) -> Result<IdeRefreshOutcome, UpstreamError> {
    let account_id = account.account_id.as_str();
    let rt_fp = rt_fingerprint(refresh_token);
    let known_cli = non_ide_rt_hashes.lock().contains(&rt_fp) || account_hints_cli(account, rt_fp);
    if known_cli {
        non_ide_rt_hashes.lock().insert(rt_fp);
    }
    if !(known_cli && cli.is_some()) {
        match refresh_ide_oauth_via_proxy(account_id, refresh_token, effective_proxy).await? {
            IdeRefreshOutcome::FallbackToNativeCli { cache_non_ide: true } => {
                non_ide_rt_hashes.lock().insert(rt_fp);
            }
            other => return Ok(other),
        }
    }
    let Some(cli) = cli else {
        return Ok(IdeRefreshOutcome::FallbackToNativeCli { cache_non_ide: true });
    };
    let privdrop = crate::sandbox::privdrop_ids(account_id);
    ensure_private_dir(acct_dir)?;
    if let Some((uid, gid)) = privdrop {
        // 首次拉起前账号目录还归 root,降权的刷新器进不去
        let _ = std::os::unix::fs::lchown(acct_dir, Some(uid), Some(gid));
    }
    match cli
        .refresh(account_id, refresh_token, effective_proxy, acct_dir, privdrop)
        .await
    {
        Ok(CliRefreshOutcome::Refreshed(t)) => {
            tracing::info!(account = %account_id, "agy 新客户端 RT 已由官方刷新器刷新");
            Ok(IdeRefreshOutcome::Refreshed(IdeRefreshedToken {
                access_token: t.access_token,
                refresh_token: t.refresh_token,
                expiry_rfc3339: t.expiry_rfc3339,
                email: t.email,
                cli_client: true,
            }))
        }
        Ok(CliRefreshOutcome::Rejected) => {
            tracing::warn!(account = %account_id, "agy 新客户端 RT 被谷歌拒绝(官方刷新器报已过期或已撤销)");
            Ok(IdeRefreshOutcome::FallbackToNativeCli { cache_non_ide: false })
        }
        Err(e) => Err(UpstreamError::new(
            UpstreamErrorKind::ServerError,
            format!("账号 {account_id} 新客户端 RT 经官方刷新器刷新失败: {e}"),
        )
        .with_delivery(RequestDelivery::NotSubmitted)),
    }
}

fn rt_fingerprint(rt: &str) -> u64 {
    let mut h = Sha256::new();
    h.update(rt.trim().as_bytes());
    let d = h.finalize();
    u64::from_be_bytes(d[..8].try_into().unwrap())
}

/// 严格通过该账号绑定的专属出口代理调用 Google OAuth2 端点预刷 Antigravity IDE 令牌。
///
/// 安全约束:
/// - 若配置了 `effective_proxy`,必须走该代理且构建失败时 fail-closed(绝不退回宿主机直连泄露机房 IP);
/// - 网络抖动 / 429 / 5xx 返回瞬态 `UpstreamError`,绝不误判为 `TokenInvalid` 禁用账号;
/// - `unauthorized_client` 返回 `FallbackToNativeCli { cache_non_ide: true }` 平滑交由 `agy` CLI 原生刷新。
async fn refresh_ide_oauth_via_proxy(
    account_id: &str,
    refresh_token: &str,
    effective_proxy: Option<&str>,
) -> Result<IdeRefreshOutcome, UpstreamError> {
    let (Ok(client_id), Ok(client_secret)) = (
        std::env::var("AGY_IDE_OAUTH_CLIENT_ID"),
        std::env::var("AGY_IDE_OAUTH_CLIENT_SECRET"),
    ) else {
        return Ok(IdeRefreshOutcome::FallbackToNativeCli { cache_non_ide: true });
    };
    if client_id.trim().is_empty() || client_secret.trim().is_empty() {
        return Ok(IdeRefreshOutcome::FallbackToNativeCli { cache_non_ide: true });
    }
    let mut builder = reqwest::Client::builder()
        .no_proxy()
        .timeout(OAUTH_REFRESH_HTTP_TIMEOUT);
    if let Some(proxy_url) = effective_proxy.map(str::trim).filter(|s| !s.is_empty()) {
        let proxy = reqwest::Proxy::all(proxy_url).map_err(|e| {
            UpstreamError::bad_request(format!("账号 {account_id} 出口代理 URL 非法: {e}"))
                .with_delivery(RequestDelivery::NotSubmitted)
        })?;
        builder = builder.proxy(proxy);
    }
    let client = builder.build().map_err(|e| {
        UpstreamError::new(
            UpstreamErrorKind::ServerError,
            format!("构建账号 {account_id} OAuth 代理客户端失败: {e}"),
        )
        .with_delivery(RequestDelivery::NotSubmitted)
    })?;

    let form_body = format!(
        "client_id={}&client_secret={}&refresh_token={}&grant_type=refresh_token",
        percent_encode_form(client_id.trim()),
        percent_encode_form(client_secret.trim()),
        percent_encode_form(refresh_token.trim()),
    );

    let resp = client
        .post(GOOGLE_OAUTH_TOKEN_URL)
        .header("content-type", "application/x-www-form-urlencoded")
        .body(form_body)
        .send()
        .await
        .map_err(|e| {
            UpstreamError::network(format!(
                "账号 {account_id} 经代理请求 Google OAuth 刷新网络失败: {e}"
            ))
            .with_delivery(RequestDelivery::NotSubmitted)
        })?;

    let status = resp.status().as_u16();
    let body_text = resp.text().await.unwrap_or_default();

    if (200..300).contains(&status) {
        let val: Value = serde_json::from_str(&body_text).map_err(|e| {
            UpstreamError::new(
                UpstreamErrorKind::ServerError,
                format!("账号 {account_id} Google OAuth 响应 JSON 解析失败: {e}"),
            )
            .with_delivery(RequestDelivery::NotSubmitted)
        })?;
        let access_token = val
            .get("access_token")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| {
                UpstreamError::new(
                    UpstreamErrorKind::ServerError,
                    format!("账号 {account_id} Google OAuth 响应缺少 access_token"),
                )
                .with_delivery(RequestDelivery::NotSubmitted)
            })?
            .to_string();
        let expires_in = val
            .get("expires_in")
            .and_then(Value::as_i64)
            .unwrap_or(3599)
            .clamp(120, 86_400);
        let exp_unix = now_unix_secs() + expires_in;
        let expiry_rfc3339 = format_unix_utc(exp_unix);
        let new_rt = val
            .get("refresh_token")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        let email = val
            .get("id_token")
            .and_then(Value::as_str)
            .and_then(extract_email_from_id_token);

        return Ok(IdeRefreshOutcome::Refreshed(IdeRefreshedToken {
            access_token,
            refresh_token: new_rt,
            expiry_rfc3339,
            email,
            cli_client: false,
        }));
    }

    if status == 429 {
        return Err(UpstreamError::new(
            UpstreamErrorKind::RateLimited,
            format!("账号 {account_id} Google OAuth 刷新被限流 (429)"),
        )
        .with_status(429)
        .with_delivery(RequestDelivery::NotSubmitted));
    }
    if status >= 500 {
        return Err(UpstreamError::new(
            UpstreamErrorKind::ServerError,
            format!("账号 {account_id} Google OAuth 服务端异常 ({status})"),
        )
        .with_status(status)
        .with_delivery(RequestDelivery::NotSubmitted));
    }

    let err_code = serde_json::from_str::<Value>(&body_text)
        .ok()
        .and_then(|v| v.get("error").and_then(Value::as_str).map(str::to_string))
        .unwrap_or_default();
    let is_client_mismatch = err_code.eq_ignore_ascii_case("unauthorized_client");
    tracing::debug!(
        account = %account_id,
        status,
        oauth_err = %err_code,
        is_client_mismatch,
        "IDE OAuth Client 预刷未命中,回退交由 agy CLI 原生客户端核验"
    );
    Ok(IdeRefreshOutcome::FallbackToNativeCli {
        cache_non_ide: is_client_mismatch,
    })
}

fn percent_encode_form(input: &str) -> String {
    let mut out = String::with_capacity(input.len() + 8);
    for b in input.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char);
            }
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

fn extract_email_from_id_token(id_token: &str) -> Option<String> {
    let mut segs = id_token.trim().split('.');
    let _hdr = segs.next()?;
    let payload_b64 = segs.next()?.trim_end_matches('=');
    let raw = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(payload_b64)
        .ok()?;
    let v: Value = serde_json::from_slice(&raw).ok()?;
    v.get("email")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| s.contains('@'))
        .map(str::to_string)
}

fn now_unix_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64
}

fn format_unix_utc(secs: i64) -> String {
    let days = secs.div_euclid(86_400);
    let rem = secs.rem_euclid(86_400);
    let (h, m, s) = (rem / 3600, (rem % 3600) / 60, rem % 60);
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = if month <= 2 { y + 1 } else { y };
    format!("{year:04}-{month:02}-{d:02}T{h:02}:{m:02}:{s:02}Z")
}

/// 解析 Unix 秒/毫秒数字串或 RFC3339 字符串(`Z` / `±HH:MM`)为 Unix 秒。
pub(crate) fn parse_expiry_to_unix(raw: &str) -> Option<i64> {
    let s = raw.trim();
    if s.is_empty() || !s.is_ascii() {
        return None;
    }
    if s.bytes().all(|b| b.is_ascii_digit()) {
        let n: i64 = s.parse().ok()?;
        return Some(if n > 10_000_000_000 { n / 1000 } else { n });
    }
    let (datetime, offset_secs) = split_rfc3339_tz(s)?;
    let t = datetime.find(['T', 't'])?;
    let (date, time) = (&datetime[..t], &datetime[t + 1..]);
    let mut dp = date.split('-');
    let y: i64 = dp.next()?.parse().ok()?;
    let mo: i64 = dp.next()?.parse().ok()?;
    let d: i64 = dp.next()?.parse().ok()?;
    if dp.next().is_some() || !(1970..=9999).contains(&y) || !(1..=12).contains(&mo) {
        return None;
    }
    let max_d = match mo {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 if (y % 4 == 0 && y % 100 != 0) || y % 400 == 0 => 29,
        2 => 28,
        _ => return None,
    };
    if d < 1 || d > max_d {
        return None;
    }
    let mut tp = time.split(':');
    let h: i64 = tp.next()?.parse().ok()?;
    let mi: i64 = tp.next()?.parse().ok()?;
    let sec_part = tp.next()?;
    if tp.next().is_some() {
        return None;
    }
    let sec_str = match sec_part.split_once('.') {
        Some((whole, frac)) => {
            if frac.is_empty() || !frac.bytes().all(|b| b.is_ascii_digit()) {
                return None;
            }
            whole
        }
        None => sec_part,
    };
    let se: i64 = sec_str.parse().ok()?;
    if !(0..=23).contains(&h) || !(0..=59).contains(&mi) || !(0..=60).contains(&se) {
        return None;
    }
    let y_adj = if mo <= 2 { y - 1 } else { y };
    let era = if y_adj >= 0 {
        y_adj / 400
    } else {
        (y_adj - 399) / 400
    };
    let yoe = y_adj - era * 400;
    let doy = (153 * (if mo > 2 { mo - 3 } else { mo + 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;
    Some(days * 86_400 + h * 3600 + mi * 60 + se - offset_secs)
}

fn split_rfc3339_tz(s: &str) -> Option<(&str, i64)> {
    if let Some(stripped) = s.strip_suffix('Z').or_else(|| s.strip_suffix('z')) {
        return Some((stripped, 0));
    }
    let t = s.find(['T', 't'])?;
    let rel = s[t + 1..].rfind(['+', '-'])?;
    let sign_idx = t + 1 + rel;
    let sign: i64 = if s.as_bytes()[sign_idx] == b'+' {
        1
    } else {
        -1
    };
    let off = &s[sign_idx + 1..];
    let (oh, om) = match off.split_once(':') {
        Some((a, b)) => (a.parse::<i64>().ok()?, b.parse::<i64>().ok()?),
        None if off.len() == 4 => (off[..2].parse::<i64>().ok()?, off[2..].parse::<i64>().ok()?),
        None if off.len() == 2 => (off.parse::<i64>().ok()?, 0),
        None => return None,
    };
    if !(0..=23).contains(&oh) || !(0..=59).contains(&om) {
        return None;
    }
    Some((&s[..sign_idx], sign * (oh * 3600 + om * 60)))
}

fn truncate_diag(s: &str, max_bytes: usize) -> &str {
    if s.len() <= max_bytes {
        return s;
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

#[allow(dead_code)]
fn _keep_stream_ext_import() {
    let _ = futures::stream::empty::<u8>().boxed();
}

#[cfg(test)]
mod tests {
    use super::*;

    fn acct_with(extra: &[(&str, &str)]) -> Account {
        let mut a = Account {
            account_id: "agy-t".into(),
            provider: "agy".into(),
            max_concurrency: 1,
            disabled: false,
            created_at: 0,
            extra: Default::default(),
        };
        for (k, v) in extra {
            a.extra.insert((*k).into(), Value::String((*v).into()));
        }
        a
    }

    /// 新客户端归属提示绑 RT 指纹:换了 RT 提示失效。
    #[test]
    fn 新客户端提示绑_rt_指纹() {
        let hint = cli_hint_value(rt_fingerprint("1//a"));
        let a = acct_with(&[("refresh_token", "1//a"), ("agy_oauth_client", hint.as_str())]);
        assert!(account_hints_cli(&a, rt_fingerprint("1//a")));
        assert!(!account_hints_cli(&a, rt_fingerprint("1//b")));
        let delta = TokenWriteback {
            account_id: "agy-t".into(),
            access_token: "ya29".into(),
            refresh_token: "1//a".into(),
            expires_at: None,
            email: None,
            oauth_client_hint: Some(hint.clone()),
            cli_at_fp: Some(cli_at_fp_value("ya29")),
        }
        .into_extra_delta();
        assert_eq!(delta.get("agy_oauth_client").and_then(Value::as_str), Some(hint.as_str()));
        assert_eq!(delta.get("agy_cli_at_fp").and_then(Value::as_str), Some(cli_at_fp_value("ya29").as_str()));
    }

    /// 已知新客户端 RT + 有官方刷新器:直接交给刷新器(不拿 IDE 客户端试),成功带回 cli 标记,被拒判死。
    #[tokio::test]
    async fn 新客户端_rt_交给官方刷新器() {
        let dir = std::env::temp_dir().join(format!("acp-cli-refresh-{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(&dir).unwrap();
        let cli = CliRefresher::with_binary(crate::cli_refresh::fake_agy_binary(&dir));
        let acct_dir = dir.join("acct");
        let non_ide = Mutex::new(HashSet::new());

        let good_hint = cli_hint_value(rt_fingerprint("1//good"));
        let good = acct_with(&[("refresh_token", "1//good"), ("agy_oauth_client", good_hint.as_str())]);
        match refresh_rt(&good, "1//good", None, &acct_dir, &non_ide, Some(&cli)).await.unwrap() {
            IdeRefreshOutcome::Refreshed(t) => {
                assert!(t.cli_client);
                assert_eq!(t.access_token, "ya29.fake");
                assert_eq!(t.refresh_token, None);
            }
            other => panic!("{other:?}"),
        }
        assert!(non_ide.lock().contains(&rt_fingerprint("1//good")));

        non_ide.lock().insert(rt_fingerprint("1//bad"));
        let bad = acct_with(&[("refresh_token", "1//bad")]);
        assert!(matches!(
            refresh_rt(&bad, "1//bad", None, &acct_dir, &non_ide, Some(&cli)).await.unwrap(),
            IdeRefreshOutcome::FallbackToNativeCli { cache_non_ide: false }
        ));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 令牌文件:旧登录不写 unified(与以前逐字节相同),新客户端写 unified=true(agy-wire 据此加 X-Aicode-Account-Track)。
    #[test]
    fn 令牌文件_unified_标记只在新客户端号出现() {
        let mk = |unified| KeyringStoredToken {
            token: KeyringOAuthToken {
                access_token: "ya29".into(),
                token_type: "Bearer".into(),
                refresh_token: "1//x".into(),
                expiry: "2099-01-01T00:00:00Z".into(),
                expires_in: 0,
            },
            auth_method: "consumer".into(),
            id_token_email: String::new(),
            writer_id: "acp".into(),
            unified,
        };
        let old = serde_json::to_value(mk(false)).unwrap();
        assert!(old.get("unified").is_none());
        let new = serde_json::to_value(mk(true)).unwrap();
        assert_eq!(new["unified"], true);
        assert_eq!(new["auth_method"], "consumer");
        let back: KeyringStoredToken = serde_json::from_value(old).unwrap();
        assert!(!back.unified);
    }

    /// 有官方刷新器时新客户端 RT 不再算「agy 自己续期」(网关负责换票);没有刷新器才回旧行为。
    #[test]
    fn 有刷新器时新客户端_rt_由网关续期() {
        let mut pool = AgyDaemonPool::new("/usr/local/bin/agy".into(), std::env::temp_dir(), None);
        pool.non_ide_rt_hashes.lock().insert(rt_fingerprint("1//x"));
        pool.cli_refresher = None;
        assert!(pool.rt_self_refreshing("1//x"));
        assert!(!pool.rt_self_refreshing("1//y"));
        pool.cli_refresher = Some(Arc::new(CliRefresher::with_binary("/bin/true".into())));
        assert!(!pool.rt_self_refreshing("1//x"));
    }

    /// 直连驱动按号开关:wire/wire2 的号换替身二进制、进程指纹带驱动标记;显式 acp 的号用官方 agy。
    #[test]
    fn 直连驱动按号选择二进制_只影响开了的号() {
        let def = std::path::Path::new("/usr/local/bin/agy");
        let acp = acct_with(&[("refresh_token", "rt"), ("proxy", "http://p:1"), ("agy_driver", "acp")]);
        let wire = acct_with(&[("refresh_token", "rt"), ("proxy", "http://p:1"), ("agy_driver", " WIRE ")]);
        assert_eq!(select_agy_binary(&acp, def), def);
        assert_eq!(select_agy_binary(&wire, def), std::path::PathBuf::from("/usr/local/bin/agy-wire"));
        let other = acct_with(&[("refresh_token", "rt"), ("proxy", "http://p:1"), ("agy_driver", " ACP ")]);
        assert_eq!(select_agy_binary(&other, def), def);
        assert_ne!(account_daemon_fingerprint(&acp, None), account_daemon_fingerprint(&wire, None));
        assert_eq!(account_daemon_fingerprint(&acp, None), account_daemon_fingerprint(&other, None));
    }

    /// 2026-11-21:上游「某模型没有算力」重试未果 → 仍按过载 529 交回,但给客户端一句明确提示。
    #[test]
    fn 模型无算力重试未果给客户端明确提示() {
        let notice = "API error (attempt 4): UNAVAILABLE (code 503): No capacity available for model gemini-4-argon-high on the server";
        let e = retry_exhausted_error("agy-x", notice);
        assert_eq!(e.kind, UpstreamErrorKind::Overloaded);
        assert_eq!(e.status_code, Some(529));
        assert_eq!(e.client_message(), MODEL_CAPACITY_HINT);
        assert!(!e.client_message().contains("agy-x") && !e.client_message().contains("gemini"), "不带账号/上游信息");
        let other = retry_exhausted_error("agy-x", "API error (attempt 2): something else");
        assert_eq!(other.client_message(), other.kind.client_message(), "其他原因照旧按类别的中性文案");
    }

    /// 2026-11-21:热改官方 agy 路径后,官方 agy 号的进程指纹跟着变(下一轮按新路径重建);wire 号不受影响。
    #[test]
    fn 官方二进制路径计入官方号指纹_不影响协议模式号() {
        let pool = AgyDaemonPool::new("/usr/local/bin/agy".into(), std::env::temp_dir(), None);
        let acp = acct_with(&[("refresh_token", "rt"), ("agy_driver", "acp")]);
        let wire = acct_with(&[("refresh_token", "rt"), ("agy_driver", "wire2")]);
        let (acp0, wire0) = (pool.daemon_fingerprint(&acp), pool.daemon_fingerprint(&wire));
        pool.set_binary_path("/app/data/agy-new".into());
        assert_ne!(pool.daemon_fingerprint(&acp), acp0, "官方号要重建");
        assert_eq!(pool.daemon_fingerprint(&wire), wire0, "协议模式号不受影响");
        pool.set_binary_path("/usr/local/bin/agy".into());
        assert_eq!(pool.daemon_fingerprint(&acp), acp0, "改回原路径指纹复原");
    }

    /// 2026-11-20:没写驱动(或写了空串)的号缺省走协议模式 wire2,不再默默跑官方 agy + 铺历史。
    #[test]
    fn 没写驱动的号缺省走协议模式() {
        let def = std::path::Path::new("/usr/local/bin/agy");
        for extra in [
            vec![("refresh_token", "rt")],
            vec![("refresh_token", "rt"), ("agy_driver", "  ")],
        ] {
            let a = acct_with(&extra);
            assert!(agy_driver_is_wire2(&a), "{extra:?}");
            assert!(agy_driver_is_wire(&a), "{extra:?}");
            assert!(!agy_driver_uses_pdf_resources(&a), "{extra:?}");
            assert_eq!(select_agy_binary(&a, def), std::path::PathBuf::from("/usr/local/bin/agy-wire"));
        }
        let wire1 = acct_with(&[("refresh_token", "rt"), ("agy_driver", "wire")]);
        assert!(agy_driver_is_wire(&wire1) && !agy_driver_is_wire2(&wire1), "显式 wire 仍是第一版");
        assert!(agy_driver_uses_pdf_resources(&wire1));
        let acp = acct_with(&[("refresh_token", "rt"), ("agy_driver", "acp")]);
        assert!(!agy_driver_is_wire(&acp) && !agy_driver_is_wire2(&acp), "显式 acp 仍走官方 agy");
        assert!(!agy_driver_uses_pdf_resources(&acp));
    }

    /// 系统提示追加必须写成 `_meta.antigravity.systemPrompt.append`:旧写法 `systemPromptAppend`
    /// agy 不认,客户端系统提示与工具守则从未生效(2026-11-16 139 实测)。
    #[test]
    fn 会话参数_系统提示追加用_agy_认的写法_恢复时带会话号() {
        let cwd = std::path::Path::new("/tmp/ws");
        let p = build_session_setup_params(cwd, None, Some("http://127.0.0.1:1/mcp/x"), Some("SYS"));
        assert_eq!(p["_meta"]["antigravity"]["systemPrompt"]["append"], "SYS");
        assert!(p["_meta"]["antigravity"].get("systemPromptAppend").is_none());
        assert_eq!(p["_meta"]["antigravity"]["disableSkills"], true);
        assert_eq!(p["mcpServers"][0]["url"], "http://127.0.0.1:1/mcp/x");
        assert_eq!(p["_meta"]["antigravity"]["eagerMcpServers"], json!(["c"]));
        assert_eq!(p["cwd"], "/tmp/ws");
        assert!(p.get("sessionId").is_none());

        let r = build_session_setup_params(cwd, Some("sid-1"), None, Some("  "));
        assert_eq!(r["sessionId"], "sid-1");
        assert_eq!(r["mcpServers"].as_array().unwrap().len(), 0);
        assert!(r["_meta"]["antigravity"].get("eagerMcpServers").is_none());
        assert!(r["_meta"]["antigravity"].get("systemPrompt").is_none(), "空白系统提示不带");

        let huge = "汉".repeat(80_000); // 24 万字节
        let h = build_session_setup_params(cwd, None, None, Some(&huge));
        let sent = h["_meta"]["antigravity"]["systemPrompt"]["append"].as_str().unwrap();
        assert!(sent.len() <= SYSTEM_APPEND_MAX_BYTES + 64);
        assert!(sent.ends_with("too long ...]"));
    }

    #[test]
    fn 一步多次模型调用只报单次上下文_不把几次输入加起来() {
        use crate::cache_sim::StepUpstream;
        // 线上 af0f0808:上一步 162943,收尾步 agy 调了两次模型,整链累计 491671
        let cum = AcpTurnUsage {
            input_tokens: 1_816,
            cached_read_tokens: 489_855,
            ..Default::default()
        };
        // 挂流链路收尾、两次 usage_update(取大值 166000)
        let used = max_step_used(Some(166_000), 52_000);
        assert_eq!(used, 166_000);
        assert_eq!(
            finished_upstream(Some(&cum), 162_943, Some(used), 1_000, 2),
            StepUpstream::TotalOnly { input_total: 165_000 }
        );
        // 新开 prompt 单步却调了两次模型:同样不报两次之和
        assert_eq!(
            finished_upstream(Some(&cum), 0, Some(used), 1_000, 2),
            StepUpstream::TotalOnly { input_total: 165_000 }
        );
        // 单步单次调用:照旧报真实全量(含缓存拆分)
        let single = AcpTurnUsage {
            input_tokens: 500,
            cached_read_tokens: 160_000,
            output_tokens: 300,
            ..Default::default()
        };
        assert_eq!(
            finished_upstream(Some(&single), 0, Some(160_800), 300, 1),
            StepUpstream::Full {
                input_total: 160_500,
                cached_read: 160_000,
                cached_write: 0,
                output: 300
            }
        );
        // 挂流链路收尾、单次调用:直接用本步 usage_update,不用「累计 − 已报」
        assert_eq!(
            finished_upstream(Some(&cum), 100_000, Some(170_000), 1_000, 1),
            StepUpstream::TotalOnly { input_total: 169_000 }
        );
        // 挂流链路收尾、本步没有 usage_update:退回「累计 − 已报」
        assert_eq!(
            finished_upstream(Some(&cum), 300_000, None, 1_000, 0),
            StepUpstream::TotalOnly { input_total: 191_671 }
        );
        // 什么都拿不到:按请求体估算
        assert_eq!(finished_upstream(None, 0, None, 1_000, 0), StepUpstream::None);
    }

    #[test]
    fn 上游行内错误按状态码还原_正常正文不误判() {
        // 线上原文形状(2026-11-15 request_logs id 7935858)
        let e = classify_inline_error(
            "acc",
            "\n\u{26a0} INVALID_ARGUMENT (code 400): * GenerateContentRequest.tools[16].function_declarations[0].parameters.properties[queries].items: missing field.",
        )
        .unwrap();
        assert_eq!(e.kind, UpstreamErrorKind::BadRequest);
        let e = classify_inline_error("acc", "\u{26a0} RESOURCE_EXHAUSTED (code 429): Resource has been exhausted").unwrap();
        assert_eq!(e.kind, UpstreamErrorKind::RateLimited);
        let e = classify_inline_error("acc", "\u{26a0} UNAVAILABLE (code 503): The service is currently unavailable.").unwrap();
        assert_eq!(e.kind, UpstreamErrorKind::Overloaded);
        let e = classify_inline_error("acc", "\u{26a0} NOT_FOUND (code 404): Requested entity was not found.").unwrap();
        assert_eq!(e.kind, UpstreamErrorKind::ModelNotAvailable);
        // 另一种形状(2026-11-15 request_logs id 1794750691):上游流 5 分钟空闲超时
        let e = classify_inline_error(
            "acc",
            "\n\u{26a0} API error (attempt 1): request failed: stream idle timeout (5m0s): context deadline exceeded\n",
        )
        .unwrap();
        assert_eq!(e.kind, UpstreamErrorKind::Overloaded);
        let e = classify_inline_error("acc", "\u{26a0} API error (attempt 2): 429 Too Many Requests").unwrap();
        assert_eq!(e.kind, UpstreamErrorKind::RateLimited);
        assert!(classify_inline_error("acc", "\u{26a0} API error 处理建议:先检查网络").is_none());
        // 正常回复里提到警告符号不算
        assert!(classify_inline_error("acc", "\u{26a0} 注意:这个函数会修改全局状态").is_none());
        assert!(classify_inline_error("acc", "好的,我来看看").is_none());
        assert!(looks_like_inline_error_prefix("\n  "));
        assert!(!looks_like_inline_error_prefix("Hello"));
    }

    /// 2026-11-20 线上原文(request_logs id 8322011):真 agy 把 5 小时窗口用完渲染成一行正文 + end_turn。
    const QUOTA_TEXT: &str = "\n\u{26a0} Individual quota reached. Please upgrade your subscription to increase your limits. Resets in 2h8m20s.\n";

    #[test]
    fn 真_agy_额度用完正文还原为可换号的额度错误() {
        let before = now_unix_secs();
        let e = classify_inline_error("acc", QUOTA_TEXT).unwrap();
        assert_eq!(e.kind, UpstreamErrorKind::QuotaExhausted);
        assert!(!e.delivery.may_have_executed(), "谷歌拒的是调用本身,必须能换号重试");
        let reset = e.quota_resets_at.expect("要带重置时刻,调度器才会冷却到那时自动恢复");
        let want = before + 2 * 3600 + 8 * 60 + 20;
        assert!((want..=want + 5).contains(&reset), "reset={reset} want≈{want}");
        // 没写重置时间也认,只是不带时刻
        let e = classify_inline_error("acc", "\u{26a0} Individual quota reached.").unwrap();
        assert_eq!(e.kind, UpstreamErrorKind::QuotaExhausted);
        assert_eq!(e.quota_resets_at, None);
    }

    #[test]
    fn 铺历史撞上真额度用完不软化成过载() {
        let e = priming_error(classify_inline_error("acc", QUOTA_TEXT).unwrap());
        assert_eq!(e.kind, UpstreamErrorKind::QuotaExhausted);
        assert!(e.quota_resets_at.is_some());
        // 没有重置时刻的(排队铺历史引起的限速等)照旧按过载
        let e = priming_error(classify_inline_error("acc", "\u{26a0} Individual quota reached.").unwrap());
        assert_eq!(e.kind, UpstreamErrorKind::Overloaded);
    }

    #[test]
    fn 额度提示夹着别的正文不算行内错误() {
        let third_party = classify_inline_error("acc", "\u{26a0} Third-party quota reached").unwrap();
        assert_eq!(third_party.kind, UpstreamErrorKind::QuotaExhausted);
        assert!(!third_party.delivery.may_have_executed());
        assert!(classify_inline_error("acc", "\u{26a0} Individual quota reached.\n接着是模型的正常回答").is_none());
        assert!(classify_inline_error("acc", "\u{26a0} 用户说 Individual quota reached 是什么意思").is_none());
        assert!(classify_inline_error("acc", "Individual quota reached. Resets in 1h.").is_none(), "没有 ⚠ 前缀是正文");
    }

    /// 2026-11-17 线上原文:agy 边重试边推的提示,一块一条或几条连着
    const NOTICE_429: &str = "\n\u{26a0} API error (attempt 1): RESOURCE_EXHAUSTED (code 429): Resource has been exhausted (e.g. check quota).\n";

    #[test]
    fn 重试提示块识别为提示而非正文() {
        let n = retry_notice_of(NOTICE_429).expect("单条提示");
        assert!(n.starts_with("API error (attempt 1):"));
        let two = format!("{NOTICE_429}{}", NOTICE_429.replace("attempt 1", "attempt 2"));
        assert_eq!(retry_notice_of(&two).unwrap().lines().count(), 2);
        // 夹带正文、普通 ⚠ 正文、裸报错行(非重试格式)都不算
        assert!(retry_notice_of(&format!("{NOTICE_429}好的,我来回答")).is_none());
        assert!(retry_notice_of("\u{26a0} 注意:这个函数会修改全局状态").is_none());
        assert!(retry_notice_of("\u{26a0} RESOURCE_EXHAUSTED (code 429): Resource has been exhausted").is_none());
        assert!(retry_notice_of("\n  \n").is_none());
    }

    #[test]
    fn 空闲超时提示仍判为救不回() {
        let n = retry_notice_of("\u{26a0} API error (attempt 1): request failed: stream idle timeout (5m0s): context deadline exceeded\n").unwrap();
        assert!(is_stall_notice(&n));
        assert!(!is_stall_notice(&retry_notice_of(NOTICE_429).unwrap()));
        assert_eq!(retry_exhausted_error("acc", &n).kind, UpstreamErrorKind::Overloaded);
    }

    #[test]
    fn 重试后失败按过载交回不送号冷却() {
        let n = retry_notice_of(NOTICE_429).unwrap();
        let e = retry_exhausted_error("acc", &n);
        assert_eq!(e.kind, UpstreamErrorKind::Overloaded);
        assert_eq!(e.status_code, Some(529));
        assert!(!e.kind.should_cooldown());
        // 普通限速 → 过载;真额度用完保持原判
        let rl = UpstreamError::new(UpstreamErrorKind::RateLimited, "429");
        assert_eq!(soften_after_retries(rl).kind, UpstreamErrorKind::Overloaded);
        let q = UpstreamError::new(UpstreamErrorKind::QuotaExhausted, "quota");
        assert_eq!(soften_after_retries(q).kind, UpstreamErrorKind::QuotaExhausted);
    }

    #[test]
    fn 完整的流静默超时行立即判卡顿_不等收尾也不当正文() {
        // 2026-11-16 线上原文(5 次 310 秒断流的 96 字符正文)
        let line = "\n\u{26a0} API error (attempt 1): request failed: stream idle timeout (5m0s): context deadline exceeded\n";
        assert!(is_upstream_stall_text(line));
        assert_eq!(
            classify_inline_error("acc", line).unwrap().kind,
            UpstreamErrorKind::Overloaded
        );
        // 行没收全(还在流式到达)先不判
        assert!(!is_upstream_stall_text("\n\u{26a0} API error (attempt 1): request failed: stream idle"));
        // 其它行内错误仍按原逻辑等收尾
        assert!(!is_upstream_stall_text("\u{26a0} API error (attempt 2): 429 Too Many Requests\n"));
        assert!(!is_upstream_stall_text("\u{26a0} 注意:deadline exceeded 的处理\n"));
        assert!(!is_upstream_stall_text("stream idle timeout\n"));
    }

    #[test]
    fn 用量转换严格对齐_caio_总上下文与_sse_未命中分桶口径() {
        let u = AcpTurnUsage {
            input_tokens: 1200,
            output_tokens: 300,
            thought_tokens: 150,
            cached_read_tokens: 8000,
            cached_write_tokens: 500,
            total_tokens: 10150,
        };
        let cu = u.to_chat_usage();
        // caio 落库口径:input_tokens 含缓存部分(9700),供 admin/usage.rs 减 cache_read 算未命中部分
        assert_eq!(cu.input_tokens, 9700);
        assert_eq!(cu.cache_read_tokens, 8000);
        assert_eq!(cu.real_cache_read_tokens, 8000);
        assert_eq!(cu.cache_creation_tokens, 500);
        assert_eq!(cu.output_tokens, 450);

        // SSE message_delta 口径:input_tokens 仅为未命中部分(1200)
        let sse = u.to_sse_delta_usage();
        assert_eq!(sse["input_tokens"], 1200);
        assert_eq!(sse["cache_read_input_tokens"], 8000);
        assert_eq!(sse["output_tokens"], 450);
    }

    #[test]
    fn 权限闸门放行_mcp_工具并拦截翻译宿主内置工具() {
        let sessions = Arc::new(Mutex::new(HashMap::new()));
        let (ev_tx, mut ev_rx) = mpsc::channel(4);
        let tools = vec![json!({
            "name": "Bash",
            "input_schema": {
                "type": "object",
                "properties": { "command": { "type": "string" } }
            }
        })];
        sessions.lock().insert(
            "sess-1".to_string(),
            ActiveSessionRouting {
                ev_tx,
                builtin_xlate: BuiltinXlate::from_tools(&tools),
                allow_builtin_web_search: true,
                workspace: PathBuf::from("/nonexistent-ws"),
                home_dir: PathBuf::from("/nonexistent-home"),
                allowed_read_prefixes: Vec::new(),
                protected_paths: Vec::new(),
            },
        );

        let (stdin_tx, mut stdin_rx) = mpsc::unbounded_channel();

        // 1. 字符串类型的 JSON-RPC id + mcp_c_Bash -> 必须原样回字符串 id 且 allow
        handle_server_request(
            "session/request_permission",
            json!("req-str-1"),
            &json!({
                "sessionId": "sess-1",
                "toolCall": { "name": "mcp_c_Bash", "args": { "command": "ls" } }
            }),
            &sessions,
            &stdin_tx,
            "acc-1",
        );
        let rep1: Value = serde_json::from_str(&stdin_rx.try_recv().unwrap()).unwrap();
        assert_eq!(rep1["id"], "req-str-1");
        assert_eq!(rep1["result"]["outcome"]["optionId"], "allow");

        // 2. 宿主内置 run_command -> 必须回 deny 并产出一个翻译好的 Bash 调用事件
        handle_server_request(
            "session/request_permission",
            json!("2"),
            &json!({
                "sessionId": "sess-1",
                "toolCall": {
                    "name": "run_command",
                    "args": { "CommandLine": "uname -a" }
                }
            }),
            &sessions,
            &stdin_tx,
            "acc-1",
        );
        let rep2: Value = serde_json::from_str(&stdin_rx.try_recv().unwrap()).unwrap();
        assert_eq!(rep2["id"], "2");
        assert_eq!(rep2["result"]["outcome"]["optionId"], "deny");

        match ev_rx.try_recv().unwrap() {
            SessionTurnEvent::TranslatedBuiltinCall {
                client_tool_name,
                arguments,
                ..
            } => {
                assert_eq!(client_tool_name, "Bash");
                assert_eq!(arguments["command"], "uname -a");
            }
            _ => panic!("expected TranslatedBuiltinCall"),
        }
    }

    #[test]
    fn 跨_sse_分块的沙箱路径链接清洗与账号目录哈希不泄露敏感标识() {
        let dir = hashed_acct_dir_name("agy-secret-user@gmail.com");
        assert!(dir.starts_with("s-"));
        assert!(!dir.contains("agy"));
        assert!(!dir.contains("secret"));

        let prefixes = vec![
            "/tmp/ws-rt-77/workspace".to_string(),
            format!("/tmp/ws-rt-77/{dir}"),
            "/tmp/ws-rt-77".to_string(),
        ];

        // 1. file:// 跨块拆分
        let mut scrubber = TextLeakScrubber::new(prefixes.clone());
        let p1 = scrubber.push("已读取 [demo_cfg.txt](file:///tmp/ws-");
        let p2 = scrubber.push("rt-77/workspace/demo_cfg.txt),内容正常/");
        let p3 = scrubber.flush();
        let combined = format!("{p1}{p2}{p3}");
        assert_eq!(combined, "已读取 [demo_cfg.txt](demo_cfg.txt),内容正常/");

        // 2. 父目录 `/tmp/ws-rt-77` 与子目录 `/workspace/alpha.txt` 恰在边界切开时绝不残留 `./workspace/`
        let mut scrubber2 = TextLeakScrubber::new(prefixes.clone());
        let q1 = scrubber2.push("The contents of [alpha.txt](/tmp/ws-rt-77");
        let q2 = scrubber2.push("/workspace/alpha.txt) done");
        let q3 = scrubber2.flush();
        assert_eq!(
            format!("{q1}{q2}{q3}"),
            "The contents of [alpha.txt](alpha.txt) done"
        );

        // 3. 逐字符单字流式喂入压力验证(分账号独立 s-<hash>/workspace 路径同样完整剥除)
        let per_acct_prefixes = vec![
            format!("/tmp/ws-rt-77/{dir}/workspace"),
            format!("/tmp/ws-rt-77/{dir}"),
            "/tmp/ws-rt-77".to_string(),
        ];
        let mut scrubber3 = TextLeakScrubber::new(per_acct_prefixes);
        let raw_msg = format!(
            "结果:[a](/tmp/ws-rt-77/{dir}/workspace/a.txt) 与 [b](file:///tmp/ws-rt-77/{dir}/workspace/b.txt) 位于 /tmp/ws-rt-77/{dir}/workspace"
        );
        let mut char_stream_out = String::new();
        for ch in raw_msg.chars() {
            char_stream_out.push_str(&scrubber3.push(&ch.to_string()));
        }
        char_stream_out.push_str(&scrubber3.flush());
        assert_eq!(char_stream_out, "结果:[a](a.txt) 与 [b](b.txt) 位于 .");
    }

    #[test]
    fn 过期时间戳多形态解析与_id_token_邮箱提取准确无误() {
        let u1 = parse_expiry_to_unix("2026-11-15T13:48:46.661914242+08:00").unwrap();
        let u2 = parse_expiry_to_unix("2026-11-15T05:48:46Z").unwrap();
        assert_eq!(u1, u2);
        assert_eq!(format_unix_utc(u2), "2026-11-15T05:48:46Z");
        assert_eq!(parse_expiry_to_unix("1794682095"), Some(1794682095));
        assert_eq!(parse_expiry_to_unix("1794682095000"), Some(1794682095));

        let payload_b64 = base64::engine::general_purpose::URL_SAFE_NO_PAD
            .encode(r#"{"sub":"123","email":"ultra.tester@example.com","email_verified":true}"#);
        let fake_jwt = format!("eyJhbGciOiJSUzI1NiJ9.{payload_b64}.sig");
        assert_eq!(
            extract_email_from_id_token(&fake_jwt).as_deref(),
            Some("ultra.tester@example.com")
        );
    }
}

#[cfg(test)]
mod wire_quota_tests {
    use super::*;

    #[test]
    fn wire_quota_carries_upstream_fetch_time() {
        let v = json!({
            "loadCodeAssist": {"paidTier": {"id": "g1-ultra-tier"}},
            "summary": {"buckets": []},
            "fetchedAtUnixMs": 1_796_877_665_237i64,
        });
        let w = WireQuota::from_rpc(&v);
        assert_eq!(w.lca["paidTier"]["id"], "g1-ultra-tier");
        assert!(w.summary.get("buckets").is_some());
        assert_eq!(w.fetched_at, Some(UNIX_EPOCH + Duration::from_millis(1_796_877_665_237)));
    }

    #[test]
    fn idle_daemon_exits_only_when_truly_unused() {
        let exit = Duration::from_secs(1800);
        let idle = DaemonUsage { outside_refs: 0, pending_rpcs: 0, open_sessions: 0, idle: Duration::from_secs(1800) };
        assert!(idle.should_exit(exit), "空闲满 30 分钟、没人在用 → 退出");
        assert!(!DaemonUsage { idle: Duration::from_secs(1799), ..idle }.should_exit(exit), "还没空闲够");
        assert!(!DaemonUsage { outside_refs: 1, ..idle }.should_exit(exit), "有进行中的对话/挂起工具轮");
        assert!(!DaemonUsage { pending_rpcs: 1, ..idle }.should_exit(exit), "有在途 RPC");
        assert!(!DaemonUsage { open_sessions: 1, ..idle }.should_exit(exit), "有打开的 ACP 会话");
        assert!(DaemonUsage { open_sessions: 1, ..idle }.in_use());
        assert!(!idle.in_use());
    }

    #[test]
    fn wire_quota_fetch_time_overflow_is_none() {
        // 离谱的毫秒数不能让解析 panic(SystemTime 加法溢出),当作不知道获取时刻。
        let w = WireQuota::from_rpc(&json!({"fetchedAtUnixMs": i64::MAX}));
        let _ = w.fetched_at; // 不 panic 即可(平台上限不同,可能 Some 也可能 None)
    }

    #[test]
    fn idle_exit_base_is_clamped_into_range() {
        // 中位数配置远小于下限:夹到 4 分钟,而不是让抽样全挤在边界。
        assert_eq!(idle_exit_from(Some("10")), Some(crate::pace::IDLE_EXIT.min));
        assert_eq!(idle_exit_from(Some("999999")), Some(crate::pace::IDLE_EXIT.max));
        assert_eq!(idle_exit_from(Some("0")), None);
        assert_eq!(idle_exit_from(Some("1800")), Some(Duration::from_secs(1800)));
        assert_eq!(idle_exit_from(None), Some(Duration::from_secs(DEFAULT_IDLE_EXIT_SECS)));
        assert_eq!(idle_exit_from(Some("乱写")), Some(Duration::from_secs(DEFAULT_IDLE_EXIT_SECS)));
    }

    /// 旧版 agy-wire 不回获取时刻:按未知处理(provider 不会拿它当快照存)。
    #[test]
    fn wire_quota_without_fetch_time_is_unknown() {
        let w = WireQuota::from_rpc(&json!({"loadCodeAssist": {}, "summary": {}}));
        assert_eq!(w.fetched_at, None);
        let w = WireQuota::from_rpc(&json!({"loadCodeAssist": {}, "summary": {}, "fetchedAtUnixMs": 0}));
        assert_eq!(w.fetched_at, None);
    }

    /// 连接没建立 → 网络失败且未提交(可换号);端口 / 地址里的数字不得误判成 403 / 429 / 503。
    /// 连上之后断开的维持原口径:可能已执行,不换号。
    #[test]
    fn dial_failures_are_unsubmitted_network_errors() {
        let classify = |code, m: &str| {
            classify_rpc_error("_wire/chat", "a", RpcErrorObj { code, message: m.into() }, RequestDelivery::Submitted)
        };
        for m in [
            "Post \"https://x.googleapis.com/v1\": proxyconnect tcp: dial tcp 10.4.29.1:4031: i/o timeout",
            "Post \"https://x.googleapis.com/v1\": dial tcp 10.0.50.3:443: connect: connection refused",
            "Post \"https://x.googleapis.com/v1\": socks connect tcp 127.0.0.1:18092->x:443: EOF",
            "Post \"https://x.googleapis.com/v1\": Service Unavailable",
            "Post \"https://x.googleapis.com/v1\": Bad Gateway",
            "Post \"https://x.googleapis.com/v1\": Proxy Authentication Required",
            "Post \"https://x.googleapis.com/v1\": net/http: TLS handshake timeout",
        ] {
            let e = classify(-32603, m);
            assert_eq!(e.kind, UpstreamErrorKind::Network, "{m}");
            assert_eq!(e.delivery, RequestDelivery::NotSubmitted, "{m}");
        }
        for m in ["UNAVAILABLE (code 503): Service Unavailable", "PERMISSION_DENIED (code 403): Forbidden"] {
            let e = classify(-32603, m);
            assert_ne!(e.kind, UpstreamErrorKind::Network, "上游真回的错误不是断线: {m}");
            assert!(e.delivery.may_have_executed(), "{m}");
        }
        let e = classify(-32603, "Post \"https://x.googleapis.com/v1\": EOF");
        assert_eq!(e.kind, UpstreamErrorKind::ServerError);
        assert!(e.delivery.may_have_executed(), "连上之后断开:可能已执行");
    }
}
