//! 主推理上游端点选择 —— 按账号决定「发往哪个域名、用哪种报文形态」。
//!
//! 线上启用的号只有两类:
//!
//! - 普通号(非 ksk_):一律 `Wire::Responses` + `runtime.{region}.kiro.dev` 的
//!   `POST /v1/responses`。账号字段 `extra.kiro_endpoint` **不再决定协议**:没写、空、
//!   responses、以及任何旧取值(runtime / q / q-rest / auto / generate / 认不出的值)
//!   都按 Responses 处理;遇到非空且不是 responses 的值,每个号只打一条 warn 日志
//!   说明「该取值已不再支持,按 responses 处理」。全局开关 `q_endpoint` 不再被本 crate 读取。
//! - ksk_ API Key 号(`crate::machine_id::is_api_key_credential`):端点由
//!   `build_cli_api_key` 决定,没写端点时默认走 Generate(`Wire::KiroRuntime`),
//!   上游 feature 开关都是 create_response 才走 Responses。**这条路的全部现有行为逐字节不变。**
//!
//! env 整串覆盖(`KIRO_RUNTIME_UPSTREAM_BASE_URL` / `KIRO_UPSTREAM_BASE_URL`,见
//! `crate::headers::env_base_override`)只换 base URL:普通号仍走 Responses 形态,
//! ksk_ 仍按自己的协议选择走。
//!
//! 认不出的取值**不报错、不拒发**(fail-safe,手滑写错不会把号打死,只是不生效)。
//!
//! 区域:q.{region}.amazonaws.com 已不再被任何启用中的号使用;现实中的 Kiro 账号只有
//! us-east-1 / eu-central-1。

use gw_core::account::Account;

/// 账号级端点字段名。
pub const ENDPOINT_KEY: &str = "kiro_endpoint";

/// 账号字段可写的取值(小写规范形)。管理面写侧校验与本模块读侧解析共用这一份,
/// 新增取值只改这里和 [`parse_choice`],测试会检查两边对得上。
///
/// auto / generate 只对 ksk_ 号有意义;普通号一律按 responses 处理。
pub const ENDPOINT_CHOICES: [&str; 3] = ["responses", "auto", "generate"];

/// 报文形态。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Wire {
    /// 1.6.42 KiroRuntime awsJson：`POST /` + `KiroRuntimeService.GenerateAssistantResponse`。
    KiroRuntime,
    /// `POST /v1/responses` + `application/json`，1.6.42 CreateResponse。
    Responses,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CallPath {
    Main,
    Auxiliary,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum FeatureEndpoint {
    Auto,
    Generate,
    Responses,
}

/// 一次主推理请求的落点。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Endpoint {
    /// 形如 `https://runtime.us-east-1.kiro.dev`(无尾斜杠)。
    pub base_url: String,
    pub wire: Wire,
}

impl Endpoint {
    /// 请求 URL。
    pub(crate) fn url(&self) -> String {
        match self.wire {
            Wire::KiroRuntime => format!("{}/", self.base_url),
            Wire::Responses => format!("{}/v1/responses", self.base_url),
        }
    }

}

/// 账号字段的解析结果(只影响 ksk_ 号;普通号不看它)。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Choice {
    /// 缺失 / 空 / 认不出:ksk_ 走默认 Generate。
    Inherit,
    Runtime,
    QRest,
    Q,
    Auto,
    Generate,
    Responses,
}

fn parse_choice(raw: Option<&str>) -> (Choice, bool) {
    let Some(v) = raw.map(str::trim).filter(|v| !v.is_empty()) else {
        return (Choice::Inherit, true);
    };
    match v.to_ascii_lowercase().as_str() {
        "runtime" => (Choice::Runtime, true),
        "q-rest" => (Choice::QRest, true),
        "q" => (Choice::Q, true),
        "auto" => (Choice::Auto, true),
        "generate" => (Choice::Generate, true),
        "responses" => (Choice::Responses, true),
        _ => (Choice::Inherit, false),
    }
}

/// 测试辅助：显式注入 env 覆盖，不碰进程全局状态。
#[cfg(test)]
pub(crate) fn resolve_with(
    account: &Account,
    region: &str,
    env_override: Option<String>,
) -> Endpoint {
    resolve_with_protocol(account, region, env_override, None)
}

/// `auto_responses` 只用于 ksk_ 的 auto；generate/responses 的强制语义不受它影响。
pub(crate) fn resolve_with_protocol(
    account: &Account,
    region: &str,
    env_override: Option<String>,
    auto_responses: Option<bool>,
) -> Endpoint {
    let raw = account.extra_str(ENDPOINT_KEY);
    let (choice, recognised) = parse_choice(raw);
    if crate::machine_id::is_api_key_credential(account) {
        let endpoint = build_cli_api_key(choice, region, env_override, auto_responses);
        if !recognised {
            if let Some(v) = raw {
                warn_unknown_once(&account.account_id, v);
            }
        } else if choice == Choice::Responses && endpoint.wire == Wire::Responses {
            note_responses_once(&account.account_id);
        }
        return endpoint;
    }
    // 普通号:恒走 Responses + kiro_ide,账号字段只用于告警。
    if let Some(v) = raw.map(str::trim).filter(|v| !v.is_empty()) {
        if !v.eq_ignore_ascii_case("responses") {
            warn_unsupported_once(&account.account_id, v);
        } else {
            note_responses_once(&account.account_id);
        }
    }
    Endpoint {
        base_url: env_override.unwrap_or_else(|| format!("https://runtime.{region}.kiro.dev")),
        wire: Wire::Responses,
    }
}

fn build_cli_api_key(
    choice: Choice,
    region: &str,
    env_override: Option<String>,
    auto_responses: Option<bool>,
) -> Endpoint {
    let wire = match choice {
        Choice::Generate => Wire::KiroRuntime,
        Choice::Responses => Wire::Responses,
        Choice::Auto | Choice::Inherit if auto_responses == Some(true) => Wire::Responses,
        _ => Wire::KiroRuntime,
    };
    Endpoint {
        base_url: env_override.unwrap_or_else(|| format!("https://runtime.{region}.kiro.dev")),
        wire,
    }
}

/// 记录走 /v1/responses 的号(不逐请求刷屏)。
fn note_responses_once(account_id: &str) {
    if first_seen(&SEEN, format!("responses\u{0}{account_id}"), SEEN_CAP) {
        tracing::info!(account = %account_id, "账号走 /v1/responses(IDE 1.6.42 形态)");
    }
}

/// 普通号写了已不再支持的端点取值:每个号只告警一次,按 responses 处理。
fn warn_unsupported_once(account_id: &str, value: &str) {
    if first_seen(&SEEN, format!("unsupported\u{0}{account_id}"), SEEN_CAP) {
        tracing::warn!(
            account = %account_id,
            value,
            "extra.kiro_endpoint 该取值已不再支持,按 responses 处理(普通号一律走 /v1/responses)"
        );
    }
}

fn warn_unknown_once(account_id: &str, value: &str) {
    if first_seen(
        &UNKNOWN_SEEN,
        format!("{account_id}\u{0}{value}"),
        UNKNOWN_SEEN_CAP,
    ) {
        tracing::warn!(
            account = %account_id,
            value,
            "extra.kiro_endpoint 取值认不出(可用 responses / auto / generate),已按缺失处理(ksk_ 默认走 Generate)"
        );
    }
}

/// 需要按 1.6.42 拉 feature 的账号。
///
/// 普通号恒走 Responses,所以恒为 Some(FeatureEndpoint::Responses);ksk_ 按自己的取值表。
pub(crate) fn feature_endpoint(account: &Account) -> Option<FeatureEndpoint> {
    if crate::machine_id::is_api_key_credential(account) {
        return match parse_choice(account.extra_str(ENDPOINT_KEY)).0 {
            Choice::Generate => Some(FeatureEndpoint::Generate),
            Choice::Responses => Some(FeatureEndpoint::Responses),
            Choice::Auto | Choice::Inherit => Some(FeatureEndpoint::Auto),
            Choice::Runtime | Choice::QRest | Choice::Q => None,
        };
    }
    Some(FeatureEndpoint::Responses)
}

pub(crate) fn account_uses_1_6_42(account: &Account) -> bool {
    feature_endpoint(account).is_some()
}

/// 去重集合的容量上限:`extra` 由 admin / 导入写入,取值与账号数都不可信,不能让
/// 「只记一次」的备忘集合随垃圾输入无界增长。满了就不再记录(宁可少打一条日志)。
const SEEN_CAP: usize = 4096;
const UNKNOWN_SEEN_CAP: usize = 64;

type SeenSet = std::sync::OnceLock<std::sync::Mutex<std::collections::HashSet<String>>>;
static SEEN: SeenSet = std::sync::OnceLock::new();
static UNKNOWN_SEEN: SeenSet = std::sync::OnceLock::new();

/// 集合里没有且未满则插入并返回 true。先 `contains` 再 `insert`:热路径上绝大多数调用
/// 是「已见过」,不该为此分配 String 的键。告警路径不该因为一次 poison 就哑掉。
fn first_seen(cell: &'static SeenSet, key: String, cap: usize) -> bool {
    let set = cell.get_or_init(Default::default);
    let mut g = match set.lock() {
        Ok(g) => g,
        Err(p) => p.into_inner(),
    };
    if g.contains(&key) || g.len() >= cap {
        return false;
    }
    g.insert(key)
}

#[cfg(test)]
mod tests {
    #[test]
    fn every_writable_choice_is_recognised_by_reader() {
        for v in super::ENDPOINT_CHOICES {
            let (_, ok) = super::parse_choice(Some(v));
            assert!(ok, "{v} 写侧收下了,读侧却不认");
        }
    }

    use super::*;
    use serde_json::json;

    fn account_with(extra: serde_json::Value) -> Account {
        let mut acc = Account {
            account_id: "t@example.com".into(),
            provider: "kiro".into(),
            max_concurrency: 1,
            disabled: false,
            created_at: 0,
            extra: Default::default(),
        };
        if let serde_json::Value::Object(map) = extra {
            for (k, v) in map {
                acc.extra.insert(k, v);
            }
        }
        acc
    }

    /// 带 ksk_ 凭据的号。
    fn api_key_account_with(extra: serde_json::Value) -> Account {
        let mut acc = account_with(extra);
        acc.extra.insert(
            "kiro_api_key".into(),
            serde_json::Value::String("ksk_test".into()),
        );
        acc
    }

    fn account_of(raw: Option<&str>) -> Account {
        match raw {
            Some(v) => account_with(json!({"kiro_endpoint": v})),
            None => account_with(json!({})),
        }
    }

    const R: &str = "https://runtime.us-east-1.kiro.dev";

    fn responses(base_url: &str) -> Endpoint {
        Endpoint {
            base_url: base_url.to_string(),
            wire: Wire::Responses,
        }
    }

    /// 目标行为 1:普通号一律 Responses + runtime 域名,任何取值都一样。
    #[test]
    fn 普通号任何取值都走responses() {
        for raw in [
            None,
            Some(""),
            Some("  "),
            Some("responses"),
            Some(" Responses "),
            Some("runtime"),
            Some("q"),
            Some("q-rest"),
            Some("auto"),
            Some("generate"),
            Some("junk"),
        ] {
            let acc = account_of(raw);
            let e = resolve_with(&acc, "us-east-1", None);
            assert_eq!(e, responses(R), "raw={raw:?}");
            assert_eq!(e.url(), format!("{R}/v1/responses"));
            // 区域跟随账号,不写死 us-east-1。
            let eu = resolve_with(&acc, "eu-central-1", None);
            assert_eq!(eu.url(), "https://runtime.eu-central-1.kiro.dev/v1/responses");
        }
        // 非字符串类型(布尔 / 数字)读不到字符串 → 同缺失。
        assert_eq!(
            resolve_with(&account_with(json!({"kiro_endpoint": true})), "us-east-1", None),
            responses(R)
        );
    }

    /// 目标行为 4:env 覆盖只换 base URL,形态仍是 Responses。
    #[test]
    fn env覆盖只换base_url仍走responses() {
        let custom = "https://custom.example.com";
        for raw in [None, Some("runtime"), Some("q"), Some("responses"), Some("junk")] {
            let e = resolve_with(&account_of(raw), "us-east-1", Some(custom.to_string()));
            assert_eq!(e, responses(custom), "raw={raw:?}");
            assert_eq!(e.url(), format!("{custom}/v1/responses"));
        }
    }

    /// 普通号恒按 1.6.42 画像拉 feature。
    #[test]
    fn 普通号恒为1_6_42() {
        for raw in [None, Some("responses"), Some("q"), Some("junk")] {
            let acc = account_of(raw);
            assert!(account_uses_1_6_42(&acc), "raw={raw:?}");
            assert_eq!(feature_endpoint(&acc), Some(FeatureEndpoint::Responses));
        }
    }

    /// 目标行为 3:ksk_ 的端点语义逐字节不变。
    #[test]
    fn ksk端点语义不变() {
        let ksk = |v: Option<&str>| match v {
            Some(v) => api_key_account_with(json!({"kiro_endpoint": v})),
            None => api_key_account_with(json!({})),
        };
        let plain = |v: Option<&str>| resolve_with(&ksk(v), "us-east-1", None);
        // 没写 / 空 → 默认 Generate。
        assert_eq!(plain(None).wire, Wire::KiroRuntime);
        assert_eq!(plain(Some("")).wire, Wire::KiroRuntime);
        assert_eq!(plain(Some("generate")).wire, Wire::KiroRuntime);
        assert_eq!(plain(Some("responses")).wire, Wire::Responses);
        // auto 跟当次 feature 就绪结果,不钉会话。
        assert_eq!(
            resolve_with_protocol(&ksk(Some("auto")), "us-east-1", None, Some(false)).wire,
            Wire::KiroRuntime
        );
        assert_eq!(
            resolve_with_protocol(&ksk(Some("auto")), "us-east-1", None, Some(true)).wire,
            Wire::Responses
        );
        // 旧取值 / 认不出的值 → 默认 Generate。
        for v in ["runtime", "q", "q-rest", "junk"] {
            assert_eq!(plain(Some(v)).wire, Wire::KiroRuntime, "{v}");
        }
        // env 覆盖只换 base URL。
        let e = resolve_with(
            &ksk(Some("responses")),
            "us-east-1",
            Some("https://mock.local".into()),
        );
        assert_eq!(e, responses("https://mock.local"));
        // feature 分组口径不变。
        assert_eq!(feature_endpoint(&ksk(None)), Some(FeatureEndpoint::Auto));
        assert_eq!(feature_endpoint(&ksk(Some("auto"))), Some(FeatureEndpoint::Auto));
        assert_eq!(feature_endpoint(&ksk(Some("generate"))), Some(FeatureEndpoint::Generate));
        assert_eq!(feature_endpoint(&ksk(Some("responses"))), Some(FeatureEndpoint::Responses));
        for v in ["runtime", "q", "q-rest"] {
            assert_eq!(feature_endpoint(&ksk(Some(v))), None, "{v}");
        }
    }

    #[test]
    fn seen_sets_are_bounded_and_deduplicated() {
        static CELL: SeenSet = std::sync::OnceLock::new();
        assert!(first_seen(&CELL, "a".into(), 2), "首次见到 → true");
        assert!(!first_seen(&CELL, "a".into(), 2), "重复 → false");
        assert!(first_seen(&CELL, "b".into(), 2));
        // 容量满了:新键不再记录(也不再触发日志),旧键仍视为已见过。
        assert!(!first_seen(&CELL, "c".into(), 2), "满额后不再收录");
        assert!(!first_seen(&CELL, "a".into(), 2));
    }
}
