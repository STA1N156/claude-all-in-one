//! 账号与字段 schema。
//!
//! [`FieldSpec`] 由 [`crate::provider::Provider::account_schema`] 返回,
//! 同时驱动:① admin 前端动态渲染表单;② accounts.yaml 字段校验。
//! 借鉴 ALLinOne `base.py::account_schema`,但用强类型 struct 替代裸 dict。

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// 挂载在 AGY 账号 extra 中的 Google Plan (3P) 凭据与配置键前缀。
pub const GOOGLE_PLAN_EXTRA_PREFIX: &str = "google_plan_";

/// Google Plan (3P) 绑定修订号键：每次绑定、续签、3P 导入合并或解绑时单调推进，
/// 用于阻断在解绑/并发更新之前发起的旧 OAuth 会话反写复活旧凭据。
/// 解绑时故意保留并推进该键（不放入 `GOOGLE_PLAN_ALL_EXTRA_KEYS`）。
pub const GOOGLE_PLAN_REV_KEY: &str = "google_plan_rev";

/// 短生命周期访问令牌键（常规每小时 AT 刷新时变更，不代表账号换绑或根凭据轮换）。
/// 用于将 `at_gen`（仅过滤旧 AT 迟到 `TokenInvalid`）与 `root_cred_gen`（隔离额度/冷却与租约有效性）拆开。
pub const ACCESS_TOKEN_EXTRA_KEYS: &[&str] = &[
    "access_token",
    "expires_at",
];

/// 主通道根凭据与注册上下文键（不含短生命周期 `access_token` / `expires_at`，7 项）；
/// 变更代表刷新令牌、设备密钥或客户端凭据等根级身份变化，应推进 `root_cred_gen`。
pub const ROOT_CREDENTIAL_EXTRA_KEYS: &[&str] = &[
    "refresh_token",
    "client_id",
    "client_secret",
    "auth_region",
    "auth_method",
    "dpop_key",
    "auth_issued_at",
];

/// 宿主/主通道的认证链及其注册上下文键（`ROOT_CREDENTIAL_EXTRA_KEYS ∪ ACCESS_TOKEN_EXTRA_KEYS`，9 项）；
/// 与 3P 凭据链严格隔离。
pub const PRIMARY_CREDENTIAL_EXTRA_KEYS: &[&str] = &[
    "access_token",
    "refresh_token",
    "expires_at",
    "client_id",
    "client_secret",
    "auth_region",
    "auth_method",
    "dpop_key",
    "auth_issued_at",
];

/// 挂载在 AGY 账号 extra 中的 Google Plan (3P) 短生命周期访问令牌键（2 项）。
pub const GOOGLE_PLAN_ACCESS_TOKEN_EXTRA_KEYS: &[&str] = &[
    "google_plan_access_token",
    "google_plan_expires_at",
];

/// 挂载在 AGY 账号 extra 中的 Google Plan (3P) 根凭据键（不含短生命周期 AT，3 项）。
pub const GOOGLE_PLAN_ROOT_CREDENTIAL_EXTRA_KEYS: &[&str] = &[
    "google_plan_refresh_token",
    "google_plan_dpop_key",
    "google_plan_auth_issued_at",
];

/// 挂载在 AGY 账号 extra 中的 Google Plan (3P) 认证链键（`google_plan_*` 前缀，5 项）。
pub const GOOGLE_PLAN_CREDENTIAL_EXTRA_KEYS: &[&str] = &[
    "google_plan_refresh_token",
    "google_plan_access_token",
    "google_plan_expires_at",
    "google_plan_dpop_key",
    "google_plan_auth_issued_at",
];

/// 是否为主通道短生命周期访问令牌键（`access_token` / `expires_at`）。
pub fn is_access_token_extra_key(key: &str) -> bool {
    ACCESS_TOKEN_EXTRA_KEYS.contains(&key)
}

/// 是否为主通道根凭据/注册上下文键（不含 `access_token` / `expires_at`）。
pub fn is_root_credential_extra_key(key: &str) -> bool {
    ROOT_CREDENTIAL_EXTRA_KEYS.contains(&key)
}

/// 是否为主通道任一认证链键（`ROOT_CREDENTIAL_EXTRA_KEYS ∪ ACCESS_TOKEN_EXTRA_KEYS`）。
pub fn is_primary_credential_extra_key(key: &str) -> bool {
    PRIMARY_CREDENTIAL_EXTRA_KEYS.contains(&key)
}

/// 将缺失键与 `Value::Null` 视为等价空值，避免 `Value::Null` 语义不一致误触发凭据变更判定。
fn extra_non_null<'a>(
    map: &'a BTreeMap<String, serde_json::Value>,
    key: &str,
) -> Option<&'a serde_json::Value> {
    map.get(key).filter(|v| !v.is_null())
}

/// 比较两份 `extra` 的根凭据键（[`ROOT_CREDENTIAL_EXTRA_KEYS`]）是否发生变化（忽略短生命周期 AT）。
pub fn root_credentials_differ(
    a: &BTreeMap<String, serde_json::Value>,
    b: &BTreeMap<String, serde_json::Value>,
) -> bool {
    ROOT_CREDENTIAL_EXTRA_KEYS
        .iter()
        .any(|k| extra_non_null(a, k) != extra_non_null(b, k))
}

/// 比较两份 `extra` 的短生命周期访问令牌键（[`ACCESS_TOKEN_EXTRA_KEYS`]）是否发生变化。
pub fn access_token_differs(
    a: &BTreeMap<String, serde_json::Value>,
    b: &BTreeMap<String, serde_json::Value>,
) -> bool {
    ACCESS_TOKEN_EXTRA_KEYS
        .iter()
        .any(|k| extra_non_null(a, k) != extra_non_null(b, k))
}

/// 认证链及其注册上下文全部键（主通道 + Google Plan 3P 并集）；普通运行时字段独立处理。
pub const CREDENTIAL_EXTRA_KEYS: &[&str] = &[
    "access_token", "refresh_token", "expires_at", "client_id", "client_secret",
    "auth_region", "auth_method", "dpop_key", "auth_issued_at",
    "google_plan_refresh_token", "google_plan_access_token", "google_plan_expires_at",
    "google_plan_dpop_key", "google_plan_auth_issued_at",
];

/// 解绑 Google Plan (3P) 时需要从账号 extra 中原子移除的全部键。
pub const GOOGLE_PLAN_ALL_EXTRA_KEYS: &[&str] = &[
    "google_plan_refresh_token",
    "google_plan_dpop_key",
    "google_plan_access_token",
    "google_plan_expires_at",
    "google_plan_auth_issued_at",
    "google_plan_client_profile",
    "google_plan_email",
    "google_plan_sub",
    "google_plan_enabled",
    "google_plan_priority",
    "google_plan_proxy",
    "google_plan_egress_lease_id",
    "google_plan_egress_proxy_id",
    "google_plan_egress_geo",
];

/// 由服务端 `gw-egress` 集成独占维护的账号 `extra` 字段，严禁外部管理面请求直接伪造或篡改。
pub const SERVER_MANAGED_EGRESS_EXTRA_KEYS: &[&str] = &[
    "egress_lease_id",
    "egress_proxy_id",
    "egress_geo",
    "google_plan_egress_lease_id",
    "google_plan_egress_proxy_id",
    "google_plan_egress_geo",
];

/// 待写字段的比较基准与目标值。None 表示字段缺失，不等同于 JSON null。
#[derive(Clone, PartialEq)]
pub struct ExtraChange {
    pub previous: Option<serde_json::Value>,
    pub value: Option<serde_json::Value>,
    /// worker 内存版本，仅用于确认对应待写项，不作为数据库全局时钟。
    pub revision: u64,
    /// 该发现结果依赖查询时的认证身份；身份冲突时与凭据一起丢弃。
    pub requires_credentials: bool,
}

pub type ExtraChanges = BTreeMap<String, ExtraChange>;

/// 账号字段类型(决定前端控件 + 校验)。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FieldType {
    String,
    Password,
    Int,
    Bool,
}

/// 单个账号字段定义。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FieldSpec {
    /// 字段名(也是写入 accounts.yaml 的 key)。
    pub name: &'static str,
    /// 显示名。
    pub label: &'static str,
    #[serde(rename = "type")]
    pub field_type: FieldType,
    pub required: bool,
    /// 可选提示文本。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub help: Option<&'static str>,
}

impl FieldSpec {
    pub const fn new(
        name: &'static str,
        label: &'static str,
        field_type: FieldType,
        required: bool,
    ) -> Self {
        Self {
            name,
            label,
            field_type,
            required,
            help: None,
        }
    }

    /// 链式附加提示文本(const,可用于 static schema 表)。
    pub const fn with_help(mut self, help: &'static str) -> Self {
        self.help = Some(help);
        self
    }
}

/// 一个账号实例。
///
/// 公共字段是所有 provider 共有的;provider 专属字段(refresh_token /
/// proxy / region 等)放进 `extra`,由各 provider 自己解读
/// (对应 ALLinOne 的 `AccountConfig.extra`,但保留为 JSON 而非 Any)。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Account {
    /// 唯一标识。
    pub account_id: String,
    /// 所属 provider 家族(如 "kiro")。
    ///
    /// 在 accounts.yaml 的分组格式里,provider 写在组级别(`AccountGroup.provider`),
    /// 账号级省略,由加载层从组传播下来,故此处 `serde(default)`。
    #[serde(default)]
    pub provider: String,
    /// 最大并发(本账号同时在途请求数上限)。
    #[serde(default = "default_max_concurrency")]
    pub max_concurrency: u32,
    /// 是否禁用。
    #[serde(default)]
    pub disabled: bool,
    /// 建档时刻(Unix 秒,来自 accounts.created_at;对 restock 补货号≈上游激活时间)。
    /// 低优先新号暖机按它算号龄。**0 = 未知**(accounts.yaml 降级加载/手工构造):
    /// 未知号龄按「已毕业」处理、不暖机 —— fail-open 到引入暖机前的既有行为,
    /// 绝不因元数据缺失把老号误判成新号限流。
    #[serde(default)]
    pub created_at: i64,
    /// provider 专属字段(原样保留,provider 负责反序列化为自身类型)。
    #[serde(flatten, default)]
    pub extra: BTreeMap<String, serde_json::Value>,
}

fn default_max_concurrency() -> u32 {
    // 对齐 kiro.rs 生产默认(credential.maxConcurrency=2):单号串行会让同会话的
    // 并行 tool-call / 子代理请求排队。DB 中已有显式值的存量账号不受影响。
    2
}

impl Account {
    /// 读取 extra 中的字符串字段。
    pub fn extra_str(&self, key: &str) -> Option<&str> {
        self.extra.get(key).and_then(|v| v.as_str())
    }
}

/// 账号级模型白名单的 extra 键名。它是**通用路由策略**(不是某个 provider 私有),
/// 规范存储为 JSON 字符串数组;写侧(admin PATCH)负责校验与归一。
pub const MODEL_ALLOWLIST_KEY: &str = "model_allowlist";

/// 账号是否允许服务 `model`。`model` 应是**上游侧**模型名 —— 调用方先过自己
/// 真正发包用的那个映射函数再来问(cursor 是 `resolve_cursor_model`),否则
/// 白名单写的上游名对不上客户端发来的别名/带日期后缀名。
///
/// 语义(gpt-5.6-sol 评审定稿,fail-open **只给「未配置」**):
/// - 键缺失或为 `null` → 不限。写侧用 `null` 表达「清除白名单」
///   (`merge_account_extra` 是读-合-写,写 null 不删键,两者必须同义);
///   配置缺失绝不能把健康号从池里摘掉。
/// - 合法非空列表 → 按列表限制。条目大小写不敏感;`前缀*`(星号仅限末尾,
///   写侧校验)做前缀匹配,其余全等 —— `grok-4.5` 不顺带放行 `grok-4.6`。
/// - 空数组 / 空串 / 类型错 → **全禁**(fail-closed)。写侧拒绝这些形态,
///   能出现只可能是手改 DB/YAML —— 运维写空值的本意多半是「全禁」,
///   解释成「全放」是要出事的。
/// - 兼容:值为字符串时按逗号/分号/空白分隔解析(手写 accounts.yaml 的自然写法)。
///
/// 性能契约:调度器在锁内对每个候选账号调用(kiro 组 370 号规模),
/// 本函数只读 `extra`、零分配(大小写比较用 `eq_ignore_ascii_case`)。
pub fn model_allowlist_allows(account: &Account, model: &str) -> bool {
    let Some(raw) = account.extra.get(MODEL_ALLOWLIST_KEY) else {
        return true;
    };
    match raw {
        serde_json::Value::Null => true,
        // 空数组 / 全垃圾条目(非字符串、空串)→ any = false = 全禁,不是全放。
        serde_json::Value::Array(items) => items.iter().any(|it| {
            it.as_str()
                .map(str::trim)
                .filter(|p| !p.is_empty())
                .is_some_and(|p| allowlist_pattern_matches(p, model))
        }),
        serde_json::Value::String(s) => s
            .split([',', ';'])
            .flat_map(str::split_whitespace)
            .any(|p| allowlist_pattern_matches(p, model)),
        // 数字 / 布尔 / 对象:类型错 —— fail-closed(见上)。
        _ => false,
    }
}

/// `前缀*`(星号仅限末尾)做大小写不敏感前缀匹配,其余全等。
/// 星号在中间的非法条目(只能出自手改)按字面比较 —— 模型名里没有 `*`,
/// 等效于该条目匹配不到任何东西,不放大也不缩小其它条目的语义。
fn allowlist_pattern_matches(pat: &str, model: &str) -> bool {
    match pat.strip_suffix('*') {
        Some(prefix) => {
            model.len() >= prefix.len()
                && model.as_bytes()[..prefix.len()].eq_ignore_ascii_case(prefix.as_bytes())
        }
        None => pat.eq_ignore_ascii_case(model),
    }
}

/// 账号级第三方通道（Google Plan / 3P）额度优先级策略。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ThirdPartyPriority {
    Inherit,
    ThirdPartyFirst,
    AgyFirst,
}

/// 全局第三方通道（Google Plan / 3P）默认额度优先级。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GlobalThirdPartyPriority {
    ThirdPartyFirst,
    AgyFirst,
}

impl GlobalThirdPartyPriority {
    pub fn parse(s: &str) -> Result<Self, &'static str> {
        match s.trim().to_ascii_lowercase().as_str() {
            "third_party_first" => Ok(Self::ThirdPartyFirst),
            "agy_first" => Ok(Self::AgyFirst),
            _ => Err("agy_third_party_priority 只能是 third_party_first 或 agy_first"),
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::ThirdPartyFirst => "third_party_first",
            Self::AgyFirst => "agy_first",
        }
    }
}

impl ThirdPartyPriority {
    pub fn from_account(account: &Account) -> Self {
        account
            .extra_str("google_plan_priority")
            .and_then(|s| Self::parse(s).ok())
            .unwrap_or(Self::Inherit)
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Inherit => "inherit",
            Self::ThirdPartyFirst => "third_party_first",
            Self::AgyFirst => "agy_first",
        }
    }

    pub fn parse(s: &str) -> Result<Self, &'static str> {
        match s.trim().to_ascii_lowercase().as_str() {
            "inherit" => Ok(Self::Inherit),
            "third_party_first" => Ok(Self::ThirdPartyFirst),
            "agy_first" => Ok(Self::AgyFirst),
            _ => Err("google_plan_priority 只能是 inherit、third_party_first 或 agy_first"),
        }
    }

    pub fn resolve(self, global: GlobalThirdPartyPriority) -> GlobalThirdPartyPriority {
        match self {
            Self::Inherit => global,
            Self::ThirdPartyFirst => GlobalThirdPartyPriority::ThirdPartyFirst,
            Self::AgyFirst => GlobalThirdPartyPriority::AgyFirst,
        }
    }
}

/// 服务端独占维护的已失效 `refresh_token` 指纹（sha256 前 16 位十六进制），
/// 由 worker 在上游确认 RT 永久失效或账号永久停用时落盘，用于重启重水合与防止未换凭据反复撞上游；
/// 管理面写入接口忽略外部传入值，由 Store 在未换 RT 时保留、换绑新 RT 时自动清除。
pub const RT_DEAD_FP_KEY: &str = "rt_dead_fp";

/// AGY 主通道是否已关闭（显式置 `agy_disabled=true`，或缺少 AGY `refresh_token`）。
pub fn is_agy_channel_disabled(account: &Account) -> bool {
    account
        .extra
        .get("agy_disabled")
        .and_then(|v| v.as_bool())
        == Some(true)
        || account
            .extra_str("refresh_token")
            .map(str::trim)
            .unwrap_or("")
            .is_empty()
}

/// 账号是否已绑定 Google Plan (3P) 凭据（`google_plan_refresh_token` 与 `google_plan_dpop_key` 均非空）。
pub fn has_google_plan_binding(account: &Account) -> bool {
    let rt_ok = account
        .extra_str("google_plan_refresh_token")
        .map(str::trim)
        .is_some_and(|s| !s.is_empty());
    let dpop_ok = account
        .extra_str("google_plan_dpop_key")
        .map(str::trim)
        .is_some_and(|s| !s.is_empty());
    rt_ok && dpop_ok
}

/// 账号的 Google Plan (3P) 通道是否启用（缺省 `true`）。
pub fn is_google_plan_enabled(account: &Account) -> bool {
    account
        .extra
        .get("google_plan_enabled")
        .and_then(|v| v.as_bool())
        .unwrap_or(true)
}

/// 校验并解析 AGY 宿主账号 3P 通道出口代理（admin 写侧校验、store 事务与 worker 投影共用同一口径）：
/// - `agy_channel_disabled == true`（显式关闭 AGY 或无 AGY `refresh_token` 的纯 3P 号）：
///   仅单轨生效，允许独立 `google_plan_proxy`（优先于 `host_proxy`）；
/// - `agy_channel_disabled == false`（同 Google 账号双轨同时启用）：
///   禁止 `google_plan_proxy` 偏离 `host_proxy`（避免同号双 IP 分裂触发风控），偏离则返回 `Err`。
pub fn validate_google_plan_proxy_alignment<'a>(
    agy_channel_disabled: bool,
    host_proxy: Option<&'a str>,
    gp_proxy: Option<&'a str>,
) -> Result<Option<&'a str>, &'static str> {
    let host = host_proxy.map(str::trim).filter(|s| !s.is_empty());
    let gp = gp_proxy.map(str::trim).filter(|s| !s.is_empty());
    if agy_channel_disabled {
        return Ok(gp.or(host));
    }
    if gp.is_some() && gp != host {
        return Err("AGY 主通道未关闭时，google_plan_proxy 不得偏离宿主 proxy（避免同号双 IP 分裂）；请先置 agy_disabled=true 或保持与宿主 proxy 一致");
    }
    Ok(host)
}

/// 判定宿主 AGY 账号的 3P 独立代理是否与活跃 AGY 主通道发生双 IP 分裂。
pub fn has_google_plan_proxy_mismatch(account: &Account) -> bool {
    validate_google_plan_proxy_alignment(
        is_agy_channel_disabled(account),
        account.extra_str("proxy"),
        account.extra_str("google_plan_proxy"),
    )
    .is_err()
}

/// 解析宿主 AGY 账号在 3P (`google-plan`) 通道上的有效出口代理：
/// - `is_agy_channel_disabled(account) == true`：`google_plan_proxy` 优先，回落宿主 `proxy`；
/// - `is_agy_channel_disabled(account) == false`：**强制对齐宿主 `proxy`**，绝不静默放行双 IP 分裂。
pub fn effective_google_plan_proxy(account: &Account) -> Option<&str> {
    let host_proxy = account
        .extra_str("proxy")
        .map(str::trim)
        .filter(|s| !s.is_empty());
    if is_agy_channel_disabled(account) {
        account
            .extra_str("google_plan_proxy")
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .or(host_proxy)
    } else {
        host_proxy
    }
}

/// 将宿主（通常为 `agy`）账号投影为可供 `GooglePlanProvider` 直接消费的虚拟 `google-plan` 账号。
///
/// 出口代理遵循 [`effective_google_plan_proxy`]：当宿主 AGY 主通道启用（`is_agy_channel_disabled == false`）时，
/// 强制与宿主 `proxy` 对齐并在检测到 `google_plan_proxy` 偏离时记 warn，防止同一 Google 账号双轨双 IP 分裂。
pub fn project_google_plan_account(parent: &Account) -> Option<Account> {
    if !has_google_plan_binding(parent) {
        return None;
    }

    let mut extra = BTreeMap::new();
    const MAPPED_KEYS: &[(&str, &str)] = &[
        ("google_plan_refresh_token", "refresh_token"),
        ("google_plan_dpop_key", "dpop_key"),
        ("google_plan_access_token", "access_token"),
        ("google_plan_expires_at", "expires_at"),
        ("google_plan_auth_issued_at", "auth_issued_at"),
        ("google_plan_client_profile", "client_profile"),
        ("google_plan_email", "email"),
        ("google_plan_sub", "sub"),
    ];
    for &(src, dst) in MAPPED_KEYS {
        if let Some(val) = parent.extra.get(src) {
            if !val.is_null() {
                extra.insert(dst.to_string(), val.clone());
            }
        }
    }

    if has_google_plan_proxy_mismatch(parent) {
        tracing::warn!(
            account = %parent.account_id,
            "AGY 主通道启用时 google_plan_proxy 偏离宿主 proxy，3P 投影强制对齐宿主 proxy（若需独立代理请先设置 agy_disabled=true）"
        );
    }
    if let Some(p) = effective_google_plan_proxy(parent) {
        extra.insert("proxy".to_string(), serde_json::Value::String(p.to_string()));
    }

    for key in [
        "priority",
        MODEL_ALLOWLIST_KEY,
        "queue_enabled",
        "google_plan_priority",
        "rpm_limit",
        "preferred_load",
        "timezone",
        "env_persona",
    ] {
        if let Some(val) = parent.extra.get(key) {
            if !val.is_null() {
                extra.insert(key.to_string(), val.clone());
            }
        }
    }

    Some(Account {
        account_id: parent.account_id.clone(),
        provider: "google-plan".to_string(),
        max_concurrency: parent.max_concurrency,
        disabled: parent.disabled || !is_google_plan_enabled(parent),
        created_at: parent.created_at,
        extra,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn field_spec_serializes_type_key() {
        let f = FieldSpec::new("account_id", "账号ID", FieldType::String, true);
        let j = serde_json::to_value(&f).unwrap();
        assert_eq!(j["type"], "string");
        assert_eq!(j["name"], "account_id");
        // help 为 None 时不出现
        assert!(j.get("help").is_none());
    }

    #[test]
    fn account_extra_captures_unknown_fields() {
        let yaml = r#"
account_id: k1
provider: kiro
refresh_token: tok123
region: us-east-1
"#;
        let acct: Account = serde_yaml::from_str(yaml).unwrap();
        assert_eq!(acct.account_id, "k1");
        assert_eq!(acct.max_concurrency, 2); // default(对齐 kiro.rs)
        assert_eq!(acct.extra_str("refresh_token"), Some("tok123"));
        assert_eq!(acct.extra_str("region"), Some("us-east-1"));
    }

    #[test]
    fn account_explicit_fields_not_in_extra() {
        let yaml = r#"
account_id: k1
provider: kiro
max_concurrency: 4
disabled: true
"#;
        let acct: Account = serde_yaml::from_str(yaml).unwrap();
        assert_eq!(acct.max_concurrency, 4);
        assert!(acct.disabled);
        assert!(acct.extra.is_empty());
    }

    fn allowlist_acct(v: Option<serde_json::Value>) -> Account {
        let mut extra = BTreeMap::new();
        if let Some(v) = v {
            extra.insert(MODEL_ALLOWLIST_KEY.to_string(), v);
        }
        Account {
            account_id: "a".into(),
            provider: "cursor".into(),
            max_concurrency: 1,
            disabled: false,
            created_at: 0,
            extra,
        }
    }

    #[test]
    fn model_allowlist_缺失与_null_等于不限() {
        // fail-open 只给「未配置」;写侧用 null 表达清除(merge_account_extra
        // 是读-合-写,写 null 不删键,两者必须同义)。
        assert!(model_allowlist_allows(&allowlist_acct(None), "claude-opus-5"));
        assert!(model_allowlist_allows(
            &allowlist_acct(Some(serde_json::Value::Null)),
            "claude-opus-5"
        ));
    }

    #[test]
    fn model_allowlist_列表限制与末尾通配() {
        let a = allowlist_acct(Some(serde_json::json!(["default", "composer*", "grok*"])));
        assert!(model_allowlist_allows(&a, "default"));
        assert!(model_allowlist_allows(&a, "composer-2.5"));
        assert!(model_allowlist_allows(&a, "grok-4.6"), "末尾通配放行未来型号");
        assert!(!model_allowlist_allows(&a, "claude-opus-5"));
        // 大小写不敏感;全等不吃前缀(grok-4.5 不顺带放行 grok-4.6)。
        assert!(model_allowlist_allows(
            &allowlist_acct(Some(serde_json::json!(["GROK-4.5"]))),
            "grok-4.5"
        ));
        assert!(!model_allowlist_allows(
            &allowlist_acct(Some(serde_json::json!(["grok-4.5"]))),
            "grok-4.6"
        ));
        // CSV 字符串写法(手写 accounts.yaml 的自然形态)也收。
        let s = allowlist_acct(Some(serde_json::json!("default, composer* ;grok*")));
        assert!(model_allowlist_allows(&s, "grok-4.5"));
        assert!(!model_allowlist_allows(&s, "gpt-5.6-sol"));
    }

    #[test]
    fn model_allowlist_空表与类型错全禁() {
        // 写侧拒绝这些形态,能出现只可能是手改 DB/YAML —— 按「全禁」而不是
        // 「全放」:运维写空值的本意多半是全禁(gpt-5.6-sol 评审定稿)。
        assert!(!model_allowlist_allows(&allowlist_acct(Some(serde_json::json!([]))), "default"));
        assert!(!model_allowlist_allows(&allowlist_acct(Some(serde_json::json!(""))), "default"));
        assert!(!model_allowlist_allows(&allowlist_acct(Some(serde_json::json!(123))), "default"));
        assert!(!model_allowlist_allows(
            &allowlist_acct(Some(serde_json::json!({"a": 1}))),
            "default"
        ));
        // 星号在中间(非法,写侧拒绝)按字面比较 = 该条目匹配不到任何模型,
        // 不放大也不缩小其它条目的语义。
        assert!(!model_allowlist_allows(
            &allowlist_acct(Some(serde_json::json!(["gr*k"]))),
            "grok-4.5"
        ));
    }

    #[test]
    fn credential_extra_keys_include_google_plan_dpop_and_issued_at() {
        assert_eq!(PRIMARY_CREDENTIAL_EXTRA_KEYS.len(), 9);
        assert_eq!(GOOGLE_PLAN_CREDENTIAL_EXTRA_KEYS.len(), 5);
        assert_eq!(
            CREDENTIAL_EXTRA_KEYS.len(),
            PRIMARY_CREDENTIAL_EXTRA_KEYS.len() + GOOGLE_PLAN_CREDENTIAL_EXTRA_KEYS.len()
        );
        for k in PRIMARY_CREDENTIAL_EXTRA_KEYS {
            assert!(!k.starts_with(GOOGLE_PLAN_EXTRA_PREFIX));
            assert!(!GOOGLE_PLAN_CREDENTIAL_EXTRA_KEYS.contains(k));
            assert!(CREDENTIAL_EXTRA_KEYS.contains(k));
        }
        for k in GOOGLE_PLAN_CREDENTIAL_EXTRA_KEYS {
            assert!(k.starts_with(GOOGLE_PLAN_EXTRA_PREFIX));
            assert!(!PRIMARY_CREDENTIAL_EXTRA_KEYS.contains(k));
            assert!(CREDENTIAL_EXTRA_KEYS.contains(k));
        }
        assert!(PRIMARY_CREDENTIAL_EXTRA_KEYS.contains(&"dpop_key"));
        assert!(PRIMARY_CREDENTIAL_EXTRA_KEYS.contains(&"auth_issued_at"));
        assert!(PRIMARY_CREDENTIAL_EXTRA_KEYS.contains(&"refresh_token"));
        assert!(PRIMARY_CREDENTIAL_EXTRA_KEYS.contains(&"access_token"));
        assert!(GOOGLE_PLAN_CREDENTIAL_EXTRA_KEYS.contains(&"google_plan_refresh_token"));
        assert!(GOOGLE_PLAN_CREDENTIAL_EXTRA_KEYS.contains(&"google_plan_access_token"));
        assert!(GOOGLE_PLAN_CREDENTIAL_EXTRA_KEYS.contains(&"google_plan_expires_at"));
        assert!(GOOGLE_PLAN_CREDENTIAL_EXTRA_KEYS.contains(&"google_plan_dpop_key"));
        assert!(GOOGLE_PLAN_CREDENTIAL_EXTRA_KEYS.contains(&"google_plan_auth_issued_at"));
        assert_eq!(GOOGLE_PLAN_EXTRA_PREFIX, "google_plan_");
        assert!(GOOGLE_PLAN_ALL_EXTRA_KEYS
            .iter()
            .all(|k| k.starts_with(GOOGLE_PLAN_EXTRA_PREFIX)));

        // H3: ROOT_CREDENTIAL_EXTRA_KEYS 与 ACCESS_TOKEN_EXTRA_KEYS 互斥且并集等于 PRIMARY_CREDENTIAL_EXTRA_KEYS
        assert_eq!(ACCESS_TOKEN_EXTRA_KEYS, &["access_token", "expires_at"]);
        assert_eq!(
            ROOT_CREDENTIAL_EXTRA_KEYS.len() + ACCESS_TOKEN_EXTRA_KEYS.len(),
            PRIMARY_CREDENTIAL_EXTRA_KEYS.len()
        );
        for k in ACCESS_TOKEN_EXTRA_KEYS {
            assert!(is_access_token_extra_key(k));
            assert!(!is_root_credential_extra_key(k));
            assert!(is_primary_credential_extra_key(k));
        }
        for k in ROOT_CREDENTIAL_EXTRA_KEYS {
            assert!(is_root_credential_extra_key(k));
            assert!(!is_access_token_extra_key(k));
            assert!(is_primary_credential_extra_key(k));
        }
        assert_eq!(
            GOOGLE_PLAN_ROOT_CREDENTIAL_EXTRA_KEYS.len() + GOOGLE_PLAN_ACCESS_TOKEN_EXTRA_KEYS.len(),
            GOOGLE_PLAN_CREDENTIAL_EXTRA_KEYS.len()
        );

        let mut a = BTreeMap::new();
        a.insert("refresh_token".into(), serde_json::json!("rt-1"));
        a.insert("access_token".into(), serde_json::json!("at-1"));
        a.insert("expires_at".into(), serde_json::json!("2026-12-12T01:00:00Z"));
        let mut b = a.clone();
        b.insert("access_token".into(), serde_json::json!("at-2"));
        b.insert("expires_at".into(), serde_json::json!("2026-12-12T02:00:00Z"));
        assert!(!root_credentials_differ(&a, &b), "常规 AT 刷新不得判为根凭据变更");
        assert!(access_token_differs(&a, &b));

        // Null vs 缺失等价，防 M1 误触发
        let mut c = a.clone();
        c.insert("dpop_key".into(), serde_json::Value::Null);
        assert!(!root_credentials_differ(&a, &c));

        let mut d = a.clone();
        d.insert("refresh_token".into(), serde_json::json!("rt-2"));
        assert!(root_credentials_differ(&a, &d));
    }

    #[test]
    fn third_party_priority_parse_resolve_and_from_account() {
        assert_eq!(
            GlobalThirdPartyPriority::parse("third_party_first"),
            Ok(GlobalThirdPartyPriority::ThirdPartyFirst)
        );
        assert_eq!(
            GlobalThirdPartyPriority::parse("agy_first"),
            Ok(GlobalThirdPartyPriority::AgyFirst)
        );
        assert!(GlobalThirdPartyPriority::parse("inherit").is_err());
        assert_eq!(GlobalThirdPartyPriority::ThirdPartyFirst.as_str(), "third_party_first");
        assert_eq!(GlobalThirdPartyPriority::AgyFirst.as_str(), "agy_first");

        assert_eq!(ThirdPartyPriority::parse("inherit"), Ok(ThirdPartyPriority::Inherit));
        assert_eq!(
            ThirdPartyPriority::parse("third_party_first"),
            Ok(ThirdPartyPriority::ThirdPartyFirst)
        );
        assert_eq!(ThirdPartyPriority::parse("agy_first"), Ok(ThirdPartyPriority::AgyFirst));
        assert!(ThirdPartyPriority::parse("invalid").is_err());

        assert_eq!(ThirdPartyPriority::Inherit.as_str(), "inherit");
        assert_eq!(ThirdPartyPriority::ThirdPartyFirst.as_str(), "third_party_first");
        assert_eq!(ThirdPartyPriority::AgyFirst.as_str(), "agy_first");

        assert_eq!(
            ThirdPartyPriority::Inherit.resolve(GlobalThirdPartyPriority::AgyFirst),
            GlobalThirdPartyPriority::AgyFirst
        );
        assert_eq!(
            ThirdPartyPriority::ThirdPartyFirst.resolve(GlobalThirdPartyPriority::AgyFirst),
            GlobalThirdPartyPriority::ThirdPartyFirst
        );
        assert_eq!(
            ThirdPartyPriority::AgyFirst.resolve(GlobalThirdPartyPriority::ThirdPartyFirst),
            GlobalThirdPartyPriority::AgyFirst
        );

        let mut acct = allowlist_acct(None);
        assert_eq!(ThirdPartyPriority::from_account(&acct), ThirdPartyPriority::Inherit);
        acct.extra
            .insert("google_plan_priority".into(), serde_json::json!("agy_first"));
        assert_eq!(ThirdPartyPriority::from_account(&acct), ThirdPartyPriority::AgyFirst);
        acct.extra
            .insert("google_plan_priority".into(), serde_json::json!("bogus"));
        assert_eq!(ThirdPartyPriority::from_account(&acct), ThirdPartyPriority::Inherit);
    }

    #[test]
    fn agy_channel_disabled_and_google_plan_projection() {
        let mut parent = Account {
            account_id: "agy-1".into(),
            provider: "agy".into(),
            max_concurrency: 3,
            disabled: false,
            created_at: 1_700_000_000,
            extra: BTreeMap::new(),
        };
        assert!(is_agy_channel_disabled(&parent), "无 refresh_token 视为 AGY 通道禁用");
        assert!(!has_google_plan_binding(&parent));
        assert!(is_google_plan_enabled(&parent));
        assert!(project_google_plan_account(&parent).is_none());

        parent.extra.insert("refresh_token".into(), serde_json::json!("agy-rt"));
        assert!(!is_agy_channel_disabled(&parent));
        parent.extra.insert("agy_disabled".into(), serde_json::json!(true));
        assert!(is_agy_channel_disabled(&parent));

        parent.extra.insert("google_plan_refresh_token".into(), serde_json::json!("gp-rt"));
        assert!(!has_google_plan_binding(&parent), "缺少 dpop_key 不算已绑定");
        parent.extra.insert("google_plan_dpop_key".into(), serde_json::json!("gp-dpop"));
        parent.extra.insert("google_plan_access_token".into(), serde_json::json!("gp-at"));
        parent.extra.insert("google_plan_expires_at".into(), serde_json::json!("2026-12-12T00:00:00Z"));
        parent.extra.insert("google_plan_auth_issued_at".into(), serde_json::json!("2026-12-11T00:00:00Z"));
        parent.extra.insert("google_plan_client_profile".into(), serde_json::json!("opencode"));
        parent.extra.insert("google_plan_email".into(), serde_json::json!("u@gmail.com"));
        parent.extra.insert("google_plan_sub".into(), serde_json::json!("sub-1"));
        parent.extra.insert("proxy".into(), serde_json::json!("http://parent-proxy:8080"));
        parent.extra.insert("priority".into(), serde_json::json!(10));
        parent.extra.insert("model_allowlist".into(), serde_json::json!(["gemini-4-*"]));
        parent.extra.insert("queue_enabled".into(), serde_json::json!(true));
        parent.extra.insert("google_plan_priority".into(), serde_json::json!("third_party_first"));
        parent.extra.insert("rpm_limit".into(), serde_json::json!(12));
        parent.extra.insert("preferred_load".into(), serde_json::json!(2));

        assert!(has_google_plan_binding(&parent));
        let proj = project_google_plan_account(&parent).expect("should project");
        assert_eq!(proj.account_id, "agy-1");
        assert_eq!(proj.provider, "google-plan");
        assert_eq!(proj.max_concurrency, 3);
        assert_eq!(proj.created_at, 1_700_000_000);
        assert!(!proj.disabled);
        assert_eq!(proj.extra_str("refresh_token"), Some("gp-rt"));
        assert_eq!(proj.extra_str("dpop_key"), Some("gp-dpop"));
        assert_eq!(proj.extra_str("access_token"), Some("gp-at"));
        assert_eq!(proj.extra_str("expires_at"), Some("2026-12-12T00:00:00Z"));
        assert_eq!(proj.extra_str("auth_issued_at"), Some("2026-12-11T00:00:00Z"));
        assert_eq!(proj.extra_str("client_profile"), Some("opencode"));
        assert_eq!(proj.extra_str("email"), Some("u@gmail.com"));
        assert_eq!(proj.extra_str("sub"), Some("sub-1"));
        assert_eq!(proj.extra_str("proxy"), Some("http://parent-proxy:8080"));
        assert_eq!(proj.extra.get("priority"), Some(&serde_json::json!(10)));
        assert_eq!(proj.extra.get("model_allowlist"), Some(&serde_json::json!(["gemini-4-*"])));
        assert_eq!(proj.extra.get("queue_enabled"), Some(&serde_json::json!(true)));
        assert_eq!(proj.extra_str("google_plan_priority"), Some("third_party_first"));
        assert_eq!(proj.extra.get("rpm_limit"), Some(&serde_json::json!(12)));
        assert_eq!(proj.extra.get("preferred_load"), Some(&serde_json::json!(2)));

        // google_plan_proxy 优先于 parent proxy（当 agy_disabled=true 时）；google_plan_enabled=false 使投影账号 disabled=true
        parent.extra.insert("google_plan_proxy".into(), serde_json::json!("http://gp-proxy:9090"));
        parent.extra.insert("google_plan_enabled".into(), serde_json::json!(false));
        assert!(!is_google_plan_enabled(&parent));
        assert!(!has_google_plan_proxy_mismatch(&parent), "agy_disabled=true 允许独立 google_plan_proxy");
        let proj2 = project_google_plan_account(&parent).expect("should project when disabled");
        assert!(proj2.disabled);
        assert_eq!(proj2.extra_str("proxy"), Some("http://gp-proxy:9090"));
    }

    #[test]
    fn google_plan_projection_enforces_proxy_alignment_when_agy_active() {
        let mut parent = Account {
            account_id: "agy-dual".into(),
            provider: "agy".into(),
            max_concurrency: 2,
            disabled: false,
            created_at: 1_700_000_000,
            extra: BTreeMap::new(),
        };
        parent.extra.insert("refresh_token".into(), serde_json::json!("agy-rt"));
        parent.extra.insert("proxy".into(), serde_json::json!("http://host-proxy:8080"));
        parent.extra.insert("google_plan_refresh_token".into(), serde_json::json!("gp-rt"));
        parent.extra.insert("google_plan_dpop_key".into(), serde_json::json!("gp-dk"));
        parent.extra.insert("google_plan_proxy".into(), serde_json::json!("http://split-proxy:9090"));
        parent.extra.insert("timezone".into(), serde_json::json!("America/New_York"));
        parent.extra.insert("env_persona".into(), serde_json::json!("p3"));

        // AGY 主通道启用（agy_disabled=false）且 google_plan_proxy != proxy -> 标记失配并强制对齐宿主 proxy
        assert!(!is_agy_channel_disabled(&parent));
        assert!(has_google_plan_proxy_mismatch(&parent));
        assert!(validate_google_plan_proxy_alignment(
            false,
            Some("http://host-proxy:8080"),
            Some("http://split-proxy:9090"),
        )
        .is_err());
        assert_eq!(effective_google_plan_proxy(&parent), Some("http://host-proxy:8080"));

        let proj = project_google_plan_account(&parent).expect("projected");
        assert_eq!(
            proj.extra_str("proxy"),
            Some("http://host-proxy:8080"),
            "双轨同号不得静默使用偏离的 google_plan_proxy 造成双 IP 分裂"
        );
        assert_eq!(proj.extra_str("timezone"), Some("America/New_York"));
        assert_eq!(proj.extra_str("env_persona"), Some("p3"));

        // google_plan_proxy 与宿主 proxy 一致时合法且无失配
        parent.extra.insert("google_plan_proxy".into(), serde_json::json!("http://host-proxy:8080"));
        assert!(!has_google_plan_proxy_mismatch(&parent));
        assert_eq!(
            validate_google_plan_proxy_alignment(
                false,
                Some("http://host-proxy:8080"),
                Some("http://host-proxy:8080"),
            ),
            Ok(Some("http://host-proxy:8080"))
        );

        // 显式关闭 AGY 主通道（agy_disabled=true）后允许使用独立 google_plan_proxy
        parent.extra.insert("agy_disabled".into(), serde_json::json!(true));
        parent.extra.insert("google_plan_proxy".into(), serde_json::json!("http://split-proxy:9090"));
        assert!(!has_google_plan_proxy_mismatch(&parent));
        assert_eq!(
            validate_google_plan_proxy_alignment(
                true,
                Some("http://host-proxy:8080"),
                Some("http://split-proxy:9090"),
            ),
            Ok(Some("http://split-proxy:9090"))
        );
        let proj_solo = project_google_plan_account(&parent).expect("projected");
        assert_eq!(proj_solo.extra_str("proxy"), Some("http://split-proxy:9090"));
    }
}
