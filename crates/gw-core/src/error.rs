//! 上游错误分类
//!
//! 调度层(gw-app)结合错误类别、上游送达事实与客户端输出状态决定是否恢复。
//! 借鉴 ALLinOne `errors.py` 与 static_flow kiro_dispatch 的状态码映射。
//!
//! 上游已提交或送达未知时，即使尚未向客户端输出，也不能透明重放。
//! 错误携带 provider 观察到的事实，客户端输出状态及最终重试决策仍归 gw-app。

use std::fmt;

/// 上游错误种类 —— 决定调度动作的唯一依据。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UpstreamErrorKind {
    /// 凭据失效 / 被撤销(401/403 刷新后仍失败,或 invalid_grant)。
    /// 动作:标记账号 invalid,切号。
    TokenInvalid,
    /// 限流(429,或 402 月度额度)。动作:冷却该号一段时间,切号。
    RateLimited,
    /// 临时封禁 / 上游主动拒绝服务。动作:较长冷却,切号。
    TemporarilyBlocked,
    /// 配额耗尽(日/月)。动作:标记该号配额耗尽,切号。
    QuotaExhausted,
    /// 网络错误(连接失败/超时/重置)。动作:瞬时重试或切号。
    Network,
    /// 上游 5xx。动作:瞬时重试或切号。
    ServerError,
    /// **模型级**过载(上游明确告知容量不足,如 Kiro 5xx + `MODEL_TEMPORARILY_UNAVAILABLE`)。
    /// **非账号健康问题**——上游是在说"这个模型现在没容量",与用哪个号无关。
    ///
    /// 动作:**不惩罚账号**(不计失败/不禁用)+ **不换号**(容量是模型级的,换号打的还是同一个
    /// 模型端点,纯粹扩散错误、白烧另一个号的配额、还丢掉会话 cache 亲和)+ 由调用方做
    /// **同号退避重试**(见 `messages()` 的 `overload_backoff`)。对外映射 529 `overloaded_error`。
    ///
    /// 与 `ServerError` 拆开的理由(2026-07-25 opus-5 实测):上游容量抖动被记进账号连续失败
    /// 计数,35 秒内把 7 个健康号禁光并触发全灭自愈;而换号重试对它毫无用处——177 次上游
    /// 500 只救回 19 次(19%)。
    Overloaded,
    /// 请求本身非法(400 Improperly formed / schema 错误)。
    /// 动作:**不换号**(换号也一样错),直接返回客户端。
    BadRequest,
    /// 该账号不支持所请求的模型(400 `INVALID_MODEL_ID`):模型在该号的区域/订阅档
    /// 未上线(如 eu-central-1 号点 claude-sonnet-5)。**非账号健康问题**。
    /// 动作:**不惩罚账号**(不计失败/不禁用)+ 换号到有该模型的号重试;调度层还会记
    /// `(账号,模型)` 不可用(见 scheduler `mark_model_unavailable`),后续选号直接跳过该号,
    /// 避免亲和反复选中同一不支持的号死循环。
    ModelNotAvailable,
    /// 上游 200 空流(Kiro 首包截断等)。动作:见 empty-fallback 策略。
    EmptyResponse,
    /// 上游**内容安全分类器拒答**:Kiro `metadataEvent` 带 `stopReason=CONTENT_FILTERED`
    /// 与 `stopDetails.refusal{category, explanation}`,且模型零产出。
    ///
    /// 2026-09-29 之前它被笼统归进 `EmptyResponse`,客户只看到一句「可能触发了审核」,
    /// 且会累加账号的空响应计数、把健康号冷却掉。实测(真号直放同一报文):
    /// Claude Code 自动模式第二段安全分类器(要求「先写 `<thinking>` 再给结论」)被
    /// opus-5.5 以 `REASONING_EXTRACTION` 拒答,同一报文确定性复现。
    ///
    /// 动作:**不换号**(内容级确定性,换号一样拒)+ **不惩罚账号**(不是号的问题)+
    /// 对外 400,文案带上游给的类别与说明(见 [`UpstreamError::content_filtered`])。
    ContentFiltered,
    /// **运行时协议守卫临时拦截**(如上游发生未核对协议漂移):
    /// 仅表示本通道此刻不能安全按预期报文发出,不代表该号不支持此模型,也不是账号健康故障。
    ///
    /// 动作:**不惩罚账号**(不计失败/不禁用)+ **不写 6h `ModelNotAvailable` 负缓存** +
    /// 首包未送达(`NotSubmitted`)时换轨/换号重试、全组命中对外回 503。
    GuardBlocked,
    /// 历史里客户端回传的**思考签名被上游判无效**(400 `THINKING_SIGNATURE_INVALID`):
    /// 签名不是该上游签发、或配套内容被改过 —— 即伪造/篡改的签名。
    ///
    /// 2026-12-06 用户定「假签名直接报错、拦截会话」:以前的做法是剥掉全历史思考静默重试一次,
    /// 客户无感;实测有终端用户拿真签名配改过的思考批量探测,重试后再被分类器拒答,拒答记在号上。
    /// 动作:**不换号**(换号一样无效,只会把探测摊到更多号上)+ **不惩罚账号**(号没问题)+
    /// 对外 400 + 会话级拦截(见 gw-app `gates::refusal_guard_record`)。
    SignatureInvalid,
    /// 其他未分类。动作:保守切号一次。
    Other,
}

impl UpstreamErrorKind {
    /// 该错误是否意味着"换个账号可能成功"——调度层据此决定是否换号重试。
    ///
    /// 返回 `false` 的四类**绝不换号**(否则把同一请求扩散到健康号 → 雪崩封号,
    /// 2026-06 大面积封号根因):
    /// - `BadRequest`:请求本身非法,换号一样错。
    /// - `EmptyResponse`:上游对该**内容**的确定性空流(疑 guardrail);换号救不回且放大
    ///   成多条 error 招封号(实战已证,见 caio-empty-response-not-fixable)。
    /// - `ContentFiltered`:上游分类器对该**内容**确定性拒答,换号一样拒。
    /// - `TemporarilyBlocked`:账号被上游封禁/暂停;封禁号自身冷却自愈即可,把同一(被封
    ///   内容/高频)请求喂给健康号正是雪崩根因。
    /// - `Overloaded`:模型级容量不足,与账号无关。换号打的还是同一个模型端点,纯扩散;
    ///   有效手段是**同号退避重试**(见 [`Self::worth_same_account_backoff`])。
    ///
    /// 其余(RateLimited/QuotaExhausted/TokenInvalid/ServerError/Network/Other)仍可换号,
    /// 但受 `messages()` 的 `max_switch_attempts` 硬上限约束(默认 2,不再走遍全组)。
    pub fn worth_switching_account(&self) -> bool {
        !matches!(
            self,
            UpstreamErrorKind::BadRequest
                | UpstreamErrorKind::EmptyResponse
                | UpstreamErrorKind::ContentFiltered
                | UpstreamErrorKind::SignatureInvalid
                | UpstreamErrorKind::TemporarilyBlocked
                | UpstreamErrorKind::Overloaded
        )
    }

    /// 该错误是否值得**在同一个号上**退避后重试(而非换号)。
    ///
    /// 只有 `Overloaded`:上游容量抖动是秒级自愈的,等一下再打同一个号即可,而且
    /// 保住会话 cache 亲和(实测一次请求 `cache_read` 可达 10.7 万 token,换号全部重算)。
    ///
    /// **爆炸半径 = 1 个号**,比换号重试(默认 2 个号)更小,故与 2026-06 防雪崩的
    /// `max_switch_attempts` 硬上限**不冲突**,无需放开后者。
    pub fn worth_same_account_backoff(&self) -> bool {
        matches!(self, UpstreamErrorKind::Overloaded)
    }

    /// 该错误是否**不应记入账号健康**(不计连续失败、不触发 `TooManyFailures` 禁用)。
    ///
    /// - `BadRequest`:请求本身非法,不是账号的错。
    /// - `ModelNotAvailable`:该号只是没上线这个模型,它仍能服务其它模型。
    /// - `Overloaded`:上游模型没容量,与账号无关。**2026-07-25 opus-5 事故正是漏了这条**——
    ///   上游 5xx 记进 `failure_count`,35 秒内禁光 7 个健康号(禁用对**所有模型**生效,
    ///   连带 opus-4-6/sonnet-5 一起挂)。
    /// - `ContentFiltered`:上游分类器拒的是**内容**,号本身健康;记进空响应计数会让
    ///   同一会话反复触发时把健康号冷却掉。
    pub fn spares_account_health(&self) -> bool {
        matches!(
            self,
            UpstreamErrorKind::BadRequest
                | UpstreamErrorKind::ModelNotAvailable
                | UpstreamErrorKind::Overloaded
                | UpstreamErrorKind::ContentFiltered
                | UpstreamErrorKind::GuardBlocked
                | UpstreamErrorKind::SignatureInvalid
        )
    }

    /// 该错误是否应让账号进入冷却。
    pub fn should_cooldown(&self) -> bool {
        matches!(
            self,
            UpstreamErrorKind::RateLimited
                | UpstreamErrorKind::TemporarilyBlocked
                | UpstreamErrorKind::QuotaExhausted
        )
    }

    /// **对外**中性文案 —— 按类别给客户端一句可操作的话,不含任何上游厂商 / 接口名 /
    /// 原始报文 / 账号线索。
    ///
    /// 为什么要有这层:上游报错里带着强指纹(接口名 `generateAssistantResponse`、
    /// reason 码 `USER_REQUEST_RATE_EXCEEDED` 等),原样透传等于把渠道来源告诉客户,
    /// 定价与渠道选择就没得谈了。诊断信息一条不少地留在 [`UpstreamError::message`],
    /// 只进日志。
    ///
    /// 措辞刻意只区分**客户能做什么**(重试 / 改请求 / 找管理员),不泄露我方内部状态。
    pub fn client_message(&self) -> &'static str {
        match self {
            // 客户改请求即可解。
            UpstreamErrorKind::BadRequest => "请求无效,请检查请求体后重试",
            UpstreamErrorKind::ModelNotAvailable => "当前模型不可用,请更换模型后重试",
            // 稍后重试可能恢复。
            UpstreamErrorKind::RateLimited => "请求过于频繁,请稍后重试",
            UpstreamErrorKind::Overloaded => "服务繁忙,请稍后重试",
            UpstreamErrorKind::Network
            | UpstreamErrorKind::ServerError
            | UpstreamErrorKind::GuardBlocked => {
                "服务暂时不可用,请稍后重试"
            }
            UpstreamErrorKind::TemporarilyBlocked => "服务暂时不可用,请稍后重试",
            // 内部定性就是"对该内容的确定性空流(疑 guardrail)"——对外要给用户
            // 可操作的信息(改内容/换模型),而不是一句看不出所以然的"重试"
            // (2026-08-24 用户报障:opus-5 被封控时用户只看到裸断流)。覆盖两种
            // 真实成因:内容安全审核(kiro)+ 不支持的输入(cursor 图片附件)。
            UpstreamErrorKind::EmptyResponse => {
                "请求未通过上游的安全审核，请调整内容后重试。"
            }
            // 兜底文案;正常路径走 UpstreamError::content_filtered 带上游类别与说明。
            UpstreamErrorKind::ContentFiltered => {
                "请求被模型的内容安全分类器拒绝。请调整内容后重试"
            }
            UpstreamErrorKind::SignatureInvalid => {
                "历史消息里的思考签名无效(不是本服务签发,或配套的思考内容被改动过),该会话已暂停。请开启新会话后重试"
            }
            // 要人介入。
            UpstreamErrorKind::QuotaExhausted => "服务额度已用尽,请联系管理员",
            UpstreamErrorKind::TokenInvalid => "服务鉴权异常,请联系管理员",
            UpstreamErrorKind::Other => "服务异常,请稍后重试",
        }
    }
}

impl fmt::Display for UpstreamErrorKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let s = match self {
            UpstreamErrorKind::TokenInvalid => "token_invalid",
            UpstreamErrorKind::RateLimited => "rate_limited",
            UpstreamErrorKind::TemporarilyBlocked => "temporarily_blocked",
            UpstreamErrorKind::QuotaExhausted => "quota_exhausted",
            UpstreamErrorKind::Network => "network",
            UpstreamErrorKind::ServerError => "server_error",
            UpstreamErrorKind::Overloaded => "overloaded",
            UpstreamErrorKind::BadRequest => "bad_request",
            UpstreamErrorKind::ModelNotAvailable => "model_not_available",
            UpstreamErrorKind::EmptyResponse => "empty_response",
            UpstreamErrorKind::ContentFiltered => "content_filtered",
            UpstreamErrorKind::GuardBlocked => "guard_blocked",
            UpstreamErrorKind::SignatureInvalid => "signature_invalid",
            UpstreamErrorKind::Other => "other",
        };
        f.write_str(s)
    }
}

/// provider 观察到的推理提交状态，不包含客户端是否已经收到内容。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum RequestDelivery {
    /// 旧驱动尚未标注；保留原恢复规则，不代表已证明未送达。
    #[default]
    Untracked,
    /// 确定推理尚未提交，或服务端明确拒绝接纳。
    NotSubmitted,
    /// 推理已经被接纳或产生内容。
    Submitted,
    /// 提交确认丢失，无法证明是否已执行。
    Unknown,
}

impl RequestDelivery {
    pub fn may_have_executed(self) -> bool {
        matches!(self, Self::Submitted | Self::Unknown)
    }
}

/// 明确的账号处置事实，独立于普通请求错误和重试分类。
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AccountIssue {
    Suspended,
    CredentialInvalid,
}

/// 上游错误。
///
/// 只描述上游事实；是否重试由 gw-app 结合输出状态与预算判断。
#[derive(Debug, Clone)]
pub struct UpstreamError {
    pub kind: UpstreamErrorKind,
    /// **内部**诊断文本:含上游原始报文、接口名、账号线索。只进日志与 admin,
    /// **绝不**直接发给客户端 —— 对外一律走 [`Self::client_message`]。
    pub message: String,
    /// 上游 HTTP 状态码(若有)。
    pub status_code: Option<u16>,
    pub delivery: RequestDelivery,
    /// 允许对外展示的详情。`None` = 用 [`UpstreamErrorKind::client_message`] 的中性兜底。
    ///
    /// **私有,只有三个入口:** [`Self::bad_request_visible`](我方本地文案)、
    /// [`Self::bad_request_with_hint`](上游拒绝 + 我方编译期字面量提示)与
    /// [`Self::content_filtered`](上游分类器拒答,只取结构化字段并清洗)。对抗评审三个镜头
    /// 一致指出:只要留一个「把任意 String 登记为对外文案」的公开 API,迟早有人顺手把上游
    /// 响应体传进去,fail-closed 就退化成靠自觉。任何新的对外展示需求都得显式改这里 ——
    /// 改动可见,才评审得动。
    client_detail: Option<String>,
    /// **本机容量**不足(我方进程/资源排满,请求根本没发出去),与上游模型无关。
    /// 只经 [`Self::local_capacity`] 置位。
    pub local_capacity: bool,
    /// 这次失败是**同一故障的连带回声**,provider 已就地处置了根因:不计入账号健康
    /// (不上报调度器、不累加连续失败)。kind、对外文案、状态码都不变。
    /// 只经 [`Self::as_collateral_failure`] 置位;默认 false,不设置的 provider 行为不变。
    pub collateral_failure: bool,
    /// **连接级故障、且这次请求还没向下游输出过任何内容**:worker 可以同号同租约
    /// 透明重试一次(provider 已丢弃坏连接,重试会走新连接),客户端无感。
    /// 只经 [`Self::as_fresh_conn_retry`] 置位;默认 false,不设置的 provider 行为不变。
    pub fresh_conn_retry: bool,
    /// 上游给出的**额度重置时刻**(unix 秒)。只经 [`Self::with_quota_resets_at`] 置位。
    /// - [`UpstreamErrorKind::QuotaExhausted`]:有值 = 5 小时 / 周这类**窗口额度**用完,调度器把
    ///   整个号冷却到这个时刻后自动恢复;没有 = 按永久耗尽处理(Kiro 月度积分等)。
    /// - [`UpstreamErrorKind::ModelNotAvailable`]:有值 = 用完的是**独立额度池**(号还能服务别的
    ///   模型),`(号,模型)` 不可用标记到这个时刻到期;没有 = 标记按固定存活期到期。
    pub quota_resets_at: Option<i64>,
    /// [`UpstreamErrorKind::ModelNotAvailable`] 连带停掉的**模型名前缀**(小写)。空 = 只停请求的
    /// 那个模型。独立额度池用完时用:同一个池里的模型一起停(如 Claude / GPT-OSS 共用一个池),
    /// 不必每个模型名各撞一次上游。只经 [`Self::with_unavailable_scope`] 置位。
    pub unavailable_scope: Vec<String>,
    /// 上游明说**这个号被限制使用该模型**(Kiro:拒答过多 → 暂时/长期收回模型,见 gw-kiro
    /// `restriction_text` / `is_model_restriction`)。区别于「该号本来就没有这个模型」
    /// (INVALID_MODEL_ID):它是号受罚的信号,号池熔断要计数。只经
    /// [`Self::as_model_restriction`] 置位;默认 false,不设置的 provider 行为不变。
    pub model_restriction: bool,
    /// Kiro 的上游拒答事件确认了模型权限受限，可用于持久停用账号。
    pub confirmed_model_restriction: bool,
    /// 永久性账号/工作区拒绝（如 Codex 402 账单/工作区禁用或 403 `deactivated_workspace`），
    /// 刷新 access_token 无法恢复，worker 不得再对 `/oauth/token` 做无意义刷新。
    /// 只经 [`Self::as_non_refreshable`] 置位；默认 `false`。
    pub non_refreshable: bool,
    /// 上游返回的短窗口 429/突发现流建议退避时长（如 `Retry-After`）。
    pub quota_retry_after: Option<std::time::Duration>,
    /// 明确的账号处置事实（如封号/凭据彻底失效），供号池熔断记录。
    pub account_issue: Option<AccountIssue>,
    /// 账号处置事实首次观测到的 Unix 毫秒时间戳。
    pub account_issue_observed_at_ms: Option<i64>,
    /// [`UpstreamErrorKind::ModelNotAvailable`] 的**短暂**存活期:有值 = 这次只是号的模型目录此刻
    /// 暂时没列出该模型(很快可能恢复),`(号,模型)` 标记只停这么久,而不是固定存活期(默认 6 小时)。
    /// 只经 [`Self::with_unavailable_ttl`] 置位;默认 `None`,不设置的 provider 行为不变。
    ///
    /// 2026-12-14 线上:agy-wire 在某号一次刷新到的目录里短暂缺了 `gemini-4-neon-high`,只报了一次
    /// `unknown model`,该号 neon 就被停了 6 小时(目录 6 分钟后就会再刷)。
    pub unavailable_ttl: Option<std::time::Duration>,
}

/// 稳定的 `refresh_token` 摘要指纹（FNV-1a 64-bit，去首尾空白），跨 crate 核对凭据代际用。
pub fn credential_refresh_token_fp(rt: &str) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for &b in rt.trim().as_bytes() {
        hash ^= b as u64;
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash
}

impl UpstreamError {
    pub fn new(kind: UpstreamErrorKind, message: impl Into<String>) -> Self {
        Self {
            kind,
            message: message.into(),
            status_code: None,
            delivery: RequestDelivery::Untracked,
            client_detail: None,
            local_capacity: false,
            collateral_failure: false,
            fresh_conn_retry: false,
            quota_resets_at: None,
            unavailable_scope: Vec::new(),
            model_restriction: false,
            confirmed_model_restriction: false,
            non_refreshable: false,
            quota_retry_after: None,
            account_issue: None,
            account_issue_observed_at_ms: None,
            unavailable_ttl: None,
        }
    }

    /// 标记明确的账号处置事实（见 [`AccountIssue`]）。
    pub fn with_account_issue(mut self, issue: AccountIssue) -> Self {
        self.account_issue = Some(issue);
        self
    }

    /// 记录账号处置事实观测时间（Unix 毫秒）。
    pub fn with_account_issue_observed_at_ms(mut self, observed_at_ms: i64) -> Self {
        self.account_issue_observed_at_ms = Some(observed_at_ms);
        self
    }

    /// 标记为「不可通过刷新 token 恢复的永久账号/工作区拒绝」(见 [`Self::non_refreshable`])。
    pub fn as_non_refreshable(mut self) -> Self {
        self.non_refreshable = true;
        self
    }

    /// 是否为可通过单锁刷新 OAuth access_token 恢复的 `TokenInvalid` 错误。
    pub fn is_refreshable_token_error(&self) -> bool {
        self.kind == UpstreamErrorKind::TokenInvalid && !self.non_refreshable
    }

    /// 标记为「号被上游限制使用该模型」(见 [`Self::model_restriction`])。
    pub fn as_model_restriction(mut self) -> Self {
        self.model_restriction = true;
        self
    }

    pub fn with_model_restriction_confirmation(mut self, confirmed: bool) -> Self {
        self.confirmed_model_restriction = confirmed;
        self
    }

    /// 标记为「连接级故障,本请求尚未输出任何内容,可在新连接上透明重试」。
    ///
    /// **只给 provider 能确认两件事的情形用**:① 故障在连接(卡死 / 被关),不在请求内容;
    /// ② 下游一个内容事件都还没收到(重试不会让客户看到两份开头)。worker 每个请求最多
    /// 据此重试一次(见 gw-app `worker::response`)。2026-11-12 cursor:12 小时 330 次
    /// 连接卡死、每次带走约 12 个请求,4000 次「连接没收到任何字节」报错都直接到了客户手里。
    pub fn as_fresh_conn_retry(mut self) -> Self {
        self.fresh_conn_retry = true;
        self
    }

    /// 标记为「已处置故障的连带回声」,worker 不再拿它扣账号健康。
    ///
    /// 只给**同一个根因的第二次及以后**的报错用,第一次照常上报:根因一直不好时,
    /// 账号仍要靠连续失败被禁用。2026-11-10 cursor:一条 HTTP/2 连接卡死时,上面
    /// 3~9 个并发流在几秒内各自超时;第一个流丢弃坏连接(下个请求重建),其余流的报错
    /// 不该再凑成「连续失败 3 次」把号禁掉。
    pub fn as_collateral_failure(mut self) -> Self {
        self.collateral_failure = true;
        self
    }

    /// 标记为本机容量不足(如 cursor CLI 进程名额排队超时)。
    ///
    /// worker 据此**不开**模型级过载窗口(见 gw-app `chat_once_corrected`):那个窗口按
    /// 模型名在整个 worker 内共享,开了之后 60s 内别的号在这个模型上的普通 5xx 也会被
    /// 改判成过载、只同号退避不换号 —— 本机排满会被误当成「这个模型全局没容量」
    /// (2026-10-09 代码审查高危)。同号退避、对外 529 照旧。
    pub fn local_capacity(mut self) -> Self {
        self.local_capacity = true;
        self.delivery = RequestDelivery::NotSubmitted;
        self
    }

    pub fn with_status(mut self, status: u16) -> Self {
        self.status_code = Some(status);
        self
    }

    pub fn with_delivery(mut self, delivery: RequestDelivery) -> Self {
        self.delivery = delivery;
        self
    }

    /// 标注额度重置时刻(unix 秒),见 [`Self::quota_resets_at`]。
    /// 2026-11-19:agy 号 5 小时窗口用完被当成永久耗尽(谷歌其实给了 quotaResetTimeStamp)。
    pub fn with_quota_resets_at(mut self, resets_at_unix: i64) -> Self {
        self.quota_resets_at = Some(resets_at_unix);
        self
    }

    /// 标注「模型不可用」连带的模型名前缀,见 [`Self::unavailable_scope`]。
    /// 2026-12-06:agy 的 Claude 额度池用完时按请求的模型名逐个打标记,opus 撞一次、sonnet 再撞一次。
    pub fn with_unavailable_scope<I, S>(mut self, prefixes: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.unavailable_scope = prefixes.into_iter().map(Into::into).collect();
        self
    }

    /// 标注「模型不可用」只是短暂的(号的模型目录此刻暂缺),见 [`Self::unavailable_ttl`]。
    pub fn with_unavailable_ttl(mut self, ttl: std::time::Duration) -> Self {
        self.unavailable_ttl = Some(ttl);
        self
    }

    /// 便捷构造:网络错误。
    pub fn network(message: impl Into<String>) -> Self {
        Self::new(UpstreamErrorKind::Network, message)
    }

    /// 便捷构造:非法请求(不换号)。文案仅进日志;要对外可见用
    /// [`Self::bad_request_visible`]。
    pub fn bad_request(message: impl Into<String>) -> Self {
        Self::new(UpstreamErrorKind::BadRequest, message)
    }

    /// 便捷构造:**我方本地**判定的非法请求,同一句话既进日志也发客户端。
    ///
    /// **这是把文案送到客户端的唯一入口。** 只用于「客户改请求就能解」且文案由我方完全
    /// 掌控的场景(体积超限、报文解析失败、模型不支持……)。凡是引用了上游响应体、
    /// 上游接口名、账号标识的,一律用 [`Self::bad_request`] —— 那条路只进日志。
    pub fn bad_request_visible(message: impl Into<String>) -> Self {
        let m = message.into();
        let mut e = Self::bad_request(m.clone());
        e.client_detail = Some(m);
        e
    }

    /// 便捷构造:**上游**判定的非法请求,内部 `message` 留上游原文排障,对外只给我方提示语。
    ///
    /// `hint` 限定为 `&'static str`:调用方只能顺手传字面量,运行时拿到的上游响应体直接传不进来
    /// (硬要 `Box::leak` 绕过就是故意的,评审拦)。
    /// 用于上游 reason 明确、客户改请求就能解的 400(如媒体数量/体积超限)。
    pub fn bad_request_with_hint(message: impl Into<String>, hint: &'static str) -> Self {
        let mut e = Self::bad_request(message);
        e.client_detail = Some(hint.to_string());
        e
    }

    /// 给任意类别挂一句**我方写死**的对外提示(类别、状态码、换号/重试语义都不变)。
    ///
    /// 和 [`Self::bad_request_with_hint`] 一样只收 `&'static str`:上游响应体传不进来。
    /// 用于类别的中性兜底文案说不清、但我方能确定原因的场景(如上游某模型暂时没有算力)。
    pub fn with_client_hint(mut self, hint: &'static str) -> Self {
        self.client_detail = Some(hint.to_string());
        self
    }

    /// 便捷构造:上游内容安全分类器拒答,**完整**告诉客户是哪个分类器、上游怎么说
    /// (2026-09-29 用户要求:分类器导致的失败要把原因原样给到用户,不再用模糊文案)。
    ///
    /// 只接两个**结构化字段**,不接整段响应体:`category` 只留 `[A-Za-z0-9_]`(上游是
    /// `REASONING_EXTRACTION` 这类常量),`explanation` 去控制字符、封顶
    /// [`MAX_REFUSAL_EXPLANATION_CHARS`]。实测说明文本是通用英文句子,不含上游厂商名。
    pub fn content_filtered(category: &str, explanation: &str) -> Self {
        let raw_category = sanitize_refusal_category(category);
        let raw_explanation = flatten_refusal_explanation(explanation);
        // 对外版本:类别/说明带上游厂商/接口指纹就不发(类别退回 UNKNOWN、说明整段省略);
        // 内部 message 永远留原文(排障要看)。
        let category = if contains_vendor_fingerprint(&raw_category) {
            "UNKNOWN".to_string()
        } else {
            raw_category.clone()
        };
        let explanation = if contains_vendor_fingerprint(&raw_explanation) {
            String::new()
        } else {
            raw_explanation.clone()
        };
        let label = match refusal_category_gloss(&category) {
            Some(gloss) => format!("类别:{category},{gloss}"),
            None => format!("类别:{category}"),
        };
        let visible = if explanation.is_empty() {
            format!("请求被模型的内容安全分类器拒绝({label})。请调整内容后重试")
        } else {
            format!("请求被模型的内容安全分类器拒绝({label})。上游说明:{explanation}")
        };
        let mut e = Self::new(
            UpstreamErrorKind::ContentFiltered,
            format!("上游分类器拒答 category={raw_category} explanation={raw_explanation}"),
        );
        e.client_detail = Some(visible);
        e
    }

    /// 发给客户端的消息 —— 唯一对外出口。
    ///
    /// 没登记 `client_detail` 就退回按类别的中性文案:宁可少说,不可说漏。
    pub fn client_message(&self) -> String {
        self.client_detail
            .clone()
            .unwrap_or_else(|| self.kind.client_message().to_string())
    }
}

/// 分类器说明文本的对外长度上限(字符)。实测说明约 200 字符,留余量防上游塞长文。
pub const MAX_REFUSAL_EXPLANATION_CHARS: usize = 600;

/// 类别只留 `[A-Za-z0-9_]`、最长 64;清空了就记 `UNKNOWN`。
fn sanitize_refusal_category(raw: &str) -> String {
    let s: String = raw
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '_')
        .take(64)
        .collect();
    if s.is_empty() {
        "UNKNOWN".to_string()
    } else {
        s
    }
}

/// 对外文案里不许出现的上游厂商 / 接口指纹(小写),与 `no_kind_leaks_vendor_fingerprint` 同表。
const VENDOR_FINGERPRINTS: &[&str] = &[
    "kiro",
    "codewhisperer",
    "amazon",
    "aws",
    "generateassistantresponse",
    // Cursor 通道(2026-11-09 起拒答说明经 Cursor trailer 原样外露,防它改文案带出通道名)
    "cursor",
    "anysphere",
    // Antigravity 通道(防上游报错携带内部代号外露)
    "antigravity",
    "jetski",
    "openai",
    "chatgpt",
    "codex",
    // Google / Google Plan 3P 通道(防上游拒答或报错带出渠道/产品/接口指纹)
    "google",
    "googleapis",
    "gemini",
    "vertex",
    "model_armor",
    "opencode",
    "interactions",
    "peruserquota",
    "createperuserquota",
    // Kilo Gateway 通道(防上游拒答或 Enkrypt 护栏报错带出渠道/厂商指纹)
    "kilo",
    "kilocode",
    "kiloapps",
    "enkrypt",
];

/// 说明里是否带上游厂商 / 接口指纹。按**单词**比对(词以指纹开头即算,如 `KiroIDE`、
/// `aws-sdk` 拆出的 `aws`),不做子串匹配 —— 否则 `laws` / `flaws` 这类普通英文会误伤,
/// 把本该完整返回的拒答原因整段吞掉。含 `_` 的多词指纹(如 `model_armor`)按相邻词序
/// (`MODEL_ARMOR` / `Model Armor` / `model-armor`)或拼合词(`modelarmor`)匹配,不误伤单独的
/// `model` 或 `armor`。实测说明是通用英文句子,这条只是防上游改文案的兜底。
fn contains_vendor_fingerprint(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    let words: Vec<&str> = lower
        .split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|w| !w.is_empty())
        .collect();
    VENDOR_FINGERPRINTS.iter().any(|&f| {
        if f.contains('_') {
            let parts: Vec<&str> = f.split('_').filter(|p| !p.is_empty()).collect();
            if parts.is_empty() {
                return false;
            }
            let joined = parts.concat();
            words.iter().any(|w| w.starts_with(joined.as_str()))
                || words.windows(parts.len()).any(|win| {
                    win.iter()
                        .zip(parts.iter())
                        .enumerate()
                        .all(|(idx, (w, p))| {
                            if idx + 1 == parts.len() {
                                w.starts_with(p)
                            } else {
                                *w == *p
                            }
                        })
                })
        } else {
            words.iter().any(|w| w.starts_with(f))
        }
    })
}

/// 控制字符(含换行)换成空格、压掉连续空白、按字符封顶。
fn flatten_refusal_explanation(raw: &str) -> String {
    let flat: String = raw
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    let words: Vec<&str> = flat.split_whitespace().collect();
    let joined = words.join(" ");
    if joined.chars().count() <= MAX_REFUSAL_EXPLANATION_CHARS {
        return joined;
    }
    let mut cut: String = joined.chars().take(MAX_REFUSAL_EXPLANATION_CHARS).collect();
    cut.push('…');
    cut
}

/// 已实测过的类别给一句中文释义;没见过的类别只报原名,不瞎猜。
fn refusal_category_gloss(category: &str) -> Option<&'static str> {
    match category {
        "REASONING_EXTRACTION" => Some("上游判定该请求在索取模型的内部推理过程"),
        // Anthropic 用量政策的网络安全分类器(经 Cursor 通道,2026-11-09 实物)。
        // 实测长对话里的论文/比赛资料也会被判,对外要说明可能误判和怎么绕开。
        "CYBER_POLICY_REVIEW" => Some(
            "上游的网络安全策略判定对话内容涉及网络安全风险,也可能是误判;请勿原样反复重发,确认内容与网络安全无关时可开新会话重试",
        ),
        "USAGE_POLICY" => Some("上游的用量政策拦截了该请求"),
        // agy 通道(2026-11-27):上游内容风控伪装成限流(网关判定:同号同模型别的请求被接受、只有这条反复被拒)。
        // 线上实测重试从不恢复,原样重发只会继续被拒,所以要让客户改内容而不是等。
        "PROMPT_BLOCKED" => Some(
            "上游内容风控拦截了这次请求,通常是系统提示词或对话中的某些内容触发;请修改内容(尤其是系统提示词)或开新会话后重试,原样重发会继续被拒",
        ),
        _ => None,
    }
}

impl fmt::Display for UpstreamError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.status_code {
            Some(code) => write!(f, "[{}|{}] {}", self.kind, code, self.message),
            None => write!(f, "[{}] {}", self.kind, self.message),
        }
    }
}

impl std::error::Error for UpstreamError {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bad_request_not_worth_switching() {
        assert!(!UpstreamErrorKind::BadRequest.worth_switching_account());
        assert!(UpstreamErrorKind::RateLimited.worth_switching_account());
    }

    #[test]
    fn content_and_ban_kinds_not_worth_switching() {
        // 内容/封禁确定性 → 绝不换号(2026-06 雪崩防护)。
        assert!(!UpstreamErrorKind::EmptyResponse.worth_switching_account());
        assert!(!UpstreamErrorKind::TemporarilyBlocked.worth_switching_account());
        // 这些换个号可能成功 → 仍可换号(但受 max_switch_attempts 硬上限约束)。
        assert!(UpstreamErrorKind::TokenInvalid.worth_switching_account());
        assert!(UpstreamErrorKind::QuotaExhausted.worth_switching_account());
        assert!(UpstreamErrorKind::ServerError.worth_switching_account());
        assert!(UpstreamErrorKind::Network.worth_switching_account());
        assert!(UpstreamErrorKind::Other.worth_switching_account());
        // ModelNotAvailable 换号到有该模型的号(非 BadRequest 直接返回)。
        assert!(UpstreamErrorKind::ModelNotAvailable.worth_switching_account());
    }

    #[test]
    fn cooldown_kinds() {
        assert!(UpstreamErrorKind::QuotaExhausted.should_cooldown());
        assert!(!UpstreamErrorKind::Network.should_cooldown());
    }

    #[test]
    fn display_includes_status() {
        let e = UpstreamError::new(UpstreamErrorKind::ServerError, "boom").with_status(503);
        assert_eq!(e.to_string(), "[server_error|503] boom");
    }

    #[test]
    fn model_restriction_defaults_off_and_changes_nothing_else() {
        let base = UpstreamError::new(UpstreamErrorKind::ModelNotAvailable, "x").with_status(400);
        assert!(!base.model_restriction);
        let flagged = base.clone().as_model_restriction();
        assert!(flagged.model_restriction);
        assert_eq!((flagged.kind, flagged.status_code, flagged.to_string()), (base.kind, base.status_code, base.to_string()));
    }

    /// 连带回声标记默认关;打上之后只多这一个标记,kind / 对外文案 / 状态码 / 投递状态都不变
    /// (客户端照样收到同一个错误、照样会重试)。
    #[test]
    fn collateral_failure_defaults_off_and_changes_nothing_else() {
        let base = UpstreamError::new(UpstreamErrorKind::ServerError, "连接卡死").with_status(502);
        assert!(!base.collateral_failure);
        let spared = base.clone().as_collateral_failure();
        assert!(spared.collateral_failure);
        assert_eq!(spared.kind, base.kind);
        assert_eq!(spared.status_code, base.status_code);
        assert_eq!(spared.delivery, base.delivery);
        assert_eq!(spared.client_message(), base.client_message());
        assert_eq!(spared.to_string(), base.to_string());
    }

    /// 透明重试标记默认关(Kiro / dario 等不设置的 provider 行为不变);打上之后只多这一个
    /// 标记,与连带回声标记互不影响。
    #[test]
    fn fresh_conn_retry_defaults_off_and_changes_nothing_else() {
        let base = UpstreamError::new(UpstreamErrorKind::ServerError, "连接卡死").with_status(502);
        assert!(!base.fresh_conn_retry);
        let r = base.clone().as_fresh_conn_retry();
        assert!(r.fresh_conn_retry);
        assert!(!r.collateral_failure);
        assert_eq!(r.kind, base.kind);
        assert_eq!(r.status_code, base.status_code);
        assert_eq!(r.delivery, base.delivery);
        assert_eq!(r.client_message(), base.client_message());
        let both = r.as_collateral_failure();
        assert!(both.fresh_conn_retry && both.collateral_failure);
        assert!(!UpstreamError::network("x").fresh_conn_retry);
    }

    /// 对外文案 **fail-closed**:没显式登记就退回中性文案,内部诊断一个字都不外泄。
    #[test]
    fn client_message_defaults_to_neutral_and_hides_internal_detail() {
        let e = UpstreamError::new(
            UpstreamErrorKind::ServerError,
            r#"kiro generateAssistantResponse 失败: 503 {"reason":"MODEL_TEMPORARILY_UNAVAILABLE"}"#,
        )
        .with_status(503);
        let out = e.client_message();
        assert_eq!(out, "服务暂时不可用,请稍后重试");
        // 反向断言:内部 message 必须原样保留,否则日志排查就瞎了。
        assert!(e.message.contains("generateAssistantResponse"), "内部诊断不该被抹掉");
    }

    /// 登记过的本地文案照发 —— 客户能据此自己改请求,这类信息不该被中性文案吃掉。
    #[test]
    fn client_hint_keeps_kind_and_replaces_neutral_text() {
        let e = UpstreamError::new(UpstreamErrorKind::Overloaded, "内部原文 account=x").with_status(529).with_client_hint("提示");
        assert_eq!(e.kind, UpstreamErrorKind::Overloaded);
        assert_eq!(e.status_code, Some(529));
        assert_eq!(e.client_message(), "提示");
        assert!(e.message.contains("account=x"), "内部原文照留");
    }

    #[test]
    fn registered_client_detail_is_passed_through() {
        let e = UpstreamError::bad_request_visible("请求体 12 字节超出上限 10 字节");
        assert_eq!(e.client_message(), "请求体 12 字节超出上限 10 字节");
        assert_eq!(e.message, e.client_message(), "本地文案两边同源");
        // 反向:同 kind 但没登记的,仍是中性文案(证明不是按 kind 放行的)。
        let hidden = UpstreamError::bad_request("Kiro 账号 'foo@bar' 缺少凭据");
        assert_eq!(hidden.client_message(), "请求无效,请检查请求体后重试");
        assert!(!hidden.client_message().contains("foo@bar"), "账号标识绝不能外泄");
    }

    /// 全类别扫一遍:任何 kind 的中性文案都不许带厂商 / 接口指纹。
    #[test]
    fn no_kind_leaks_vendor_fingerprint() {
        use UpstreamErrorKind as K;
        const KINDS: [K; 12] = [
            K::TokenInvalid,
            K::RateLimited,
            K::TemporarilyBlocked,
            K::QuotaExhausted,
            K::Network,
            K::ServerError,
            K::Overloaded,
            K::BadRequest,
            K::ModelNotAvailable,
            K::EmptyResponse,
            K::ContentFiltered,
            K::Other,
        ];
        for k in KINDS {
            let m = k.client_message().to_ascii_lowercase();
            for bad in VENDOR_FINGERPRINTS {
                assert!(!m.contains(bad), "{k} 的对外文案泄露了 `{bad}`: {m}");
            }
            assert!(!k.client_message().is_empty(), "{k} 缺对外文案");
        }
    }

    /// 分类器拒答:类别与上游说明完整给到客户(2026-09-29 用户要求),内部 message 同样留底。
    #[test]
    fn content_filtered_passes_category_and_explanation() {
        let expl = "The selected model cannot continue this conversation. Please select a different model, or start a new conversation, or rewind the current conversation to an earlier point and try a different approach.";
        let e = UpstreamError::content_filtered("REASONING_EXTRACTION", expl);
        assert_eq!(e.kind, UpstreamErrorKind::ContentFiltered);
        let out = e.client_message();
        assert!(out.contains("REASONING_EXTRACTION"), "{out}");
        assert!(out.contains("内部推理"), "已知类别带中文释义: {out}");
        assert!(out.contains(expl), "上游说明必须完整透出: {out}");
        assert!(e.message.contains("REASONING_EXTRACTION") && e.message.contains(expl));
    }

    #[test]
    fn content_filtered_sanitizes_inputs() {
        // 类别只留 [A-Za-z0-9_];说明去控制字符、压空白。
        let e = UpstreamError::content_filtered("BAD<script>\n", "line1\n\tline2\u{0007}");
        let out = e.client_message();
        assert!(out.contains("类别:BADscript"), "{out}");
        assert!(out.contains("上游说明:line1 line2"), "{out}");
        // 空类别 → UNKNOWN;空说明 → 可操作的兜底提示。
        let e = UpstreamError::content_filtered("", "");
        let out = e.client_message();
        assert!(out.contains("类别:UNKNOWN") && out.contains("更换模型"), "{out}");
        // 超长说明按字符封顶(不会切坏 UTF-8)。
        let long = "拒".repeat(MAX_REFUSAL_EXPLANATION_CHARS + 50);
        let out = UpstreamError::content_filtered("X", &long).client_message();
        assert!(out.ends_with('…'));
        let shown = out.split_once("上游说明:").map(|(_, x)| x).unwrap_or_default();
        assert_eq!(shown.matches('拒').count(), MAX_REFUSAL_EXPLANATION_CHARS);
    }

    #[test]
    fn content_filtered_drops_explanation_with_vendor_fingerprint() {
        let e = UpstreamError::content_filtered("X", "Blocked by Kiro guardrail on AWS");
        let out = e.client_message();
        assert!(!out.to_ascii_lowercase().contains("kiro"), "{out}");
        assert!(out.contains("类别:X") && out.contains("更换模型"), "{out}");
        // 内部诊断保留原文。
        assert!(e.message.contains("Blocked by Kiro guardrail on AWS"), "{}", e.message);
        // 类别同样过指纹(`_` 是分词符,AWS_GUARDRAIL 拆出 aws),内部照留原文。
        let e = UpstreamError::content_filtered("AWS_GUARDRAIL", "Request blocked.");
        assert!(e.client_message().contains("类别:UNKNOWN"), "{}", e.client_message());
        assert!(!e.client_message().to_ascii_lowercase().contains("aws"));
        assert!(e.message.contains("AWS_GUARDRAIL"));
        // 按单词比对:普通英文里含 aws 子串的词不算指纹,说明照常完整返回。
        let e = UpstreamError::content_filtered("X", "This request violates applicable laws and has flaws.");
        assert!(e.client_message().contains("violates applicable laws and has flaws."));
    }

    #[test]
    fn content_filtered_drops_google_and_3p_vendor_fingerprints() {
        for (cat, expl, leaked_needle) in [
            ("MODEL_ARMOR", "Blocked by safety filter.", "model_armor"),
            ("SAFETY", "Blocked by Google Model Armor policy.", "google"),
            ("SAFETY", "Blocked by Model Armor.", "armor"),
            ("SAFETY", "Endpoint oauth2.googleapis.com rejected request.", "googleapis"),
            ("SAFETY", "Gemini safety policy blocked this turn.", "gemini"),
            ("SAFETY", "Vertex AI guardrail triggered.", "vertex"),
            ("SAFETY", "Unsupported opencode client header.", "opencode"),
            ("SAFETY", "Interactions API refused content.", "interactions"),
            ("SAFETY", "Missing generative-language.peruserquota scope.", "peruserquota"),
            ("SAFETY", "Failed RPC createPerUserQuota for project.", "createperuserquota"),
        ] {
            let e = UpstreamError::content_filtered(cat, expl);
            let out = e.client_message();
            let low = out.to_ascii_lowercase();
            assert!(
                !low.contains(leaked_needle),
                "cat={cat} expl={expl:?} 仍泄露 `{leaked_needle}`: {out}"
            );
            assert!(
                e.message.contains(cat) && e.message.contains(expl),
                "内部诊断必须保留原文: {}",
                e.message
            );
        }

        // 含单独的 "model" 或 "armor"（非相邻 model_armor）不应误杀正常英文拒答说明。
        let benign = UpstreamError::content_filtered(
            "SAFETY",
            "The selected model refused to generate medieval armor blueprints.",
        );
        assert!(
            benign
                .client_message()
                .contains("The selected model refused to generate medieval armor blueprints."),
            "良性说明不应被 model_armor 误伤: {}",
            benign.client_message()
        );
    }

    #[test]
    fn content_filtered_is_content_level() {
        let k = UpstreamErrorKind::ContentFiltered;
        assert!(!k.worth_switching_account(), "内容级确定性拒答,换号一样拒");
        assert!(k.spares_account_health(), "拒的是内容,不扣号的健康");
        assert!(!k.should_cooldown());
        assert_eq!(k.to_string(), "content_filtered");
    }

    #[test]
    fn guard_blocked_spares_health_and_allows_account_switch() {
        let k = UpstreamErrorKind::GuardBlocked;
        assert!(k.worth_switching_account());
        assert!(k.spares_account_health());
        assert!(!k.should_cooldown());
        assert!(!k.worth_same_account_backoff());
        assert_eq!(k.to_string(), "guard_blocked");
    }

    #[test]
    fn kilo_and_enkrypt_vendor_fingerprints_are_redacted() {
        for sample in [
            "Blocked by Kilo Gateway policy",
            "KiloCode workspace rejected request",
            "Auth rejected by uts.kiloapps.io",
            "Enkrypt guardrail blocked this prompt",
        ] {
            assert!(
                contains_vendor_fingerprint(sample),
                "应识别并屏蔽厂商指纹: {sample}"
            );
            let err = UpstreamError::content_filtered("SAFETY", sample);
            let msg = err.client_message();
            let lower = msg.to_ascii_lowercase();
            assert!(!lower.contains("kilo"), "对外文案不得泄露 kilo: {msg}");
            assert!(!lower.contains("enkrypt"), "对外文案不得泄露 enkrypt: {msg}");
        }
        assert!(!contains_vendor_fingerprint("Request blocked due to unsafe content."));
    }
}
