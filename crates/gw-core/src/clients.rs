//! 客户端识别(责任链):认出请求来自哪家客户端。Kiro 线、dario 线共用这一份判据。
//!
//! # 为什么放在公共层
//!
//! 各家客户端拼 Anthropic 报文的习惯不一样(pi 把系统提示放在 `role=developer`、Grok Build
//! 和 pi 把纯工具回合写成 `...`、Copilot 带 53 个 VS Code 工具……)。「这是谁」的知识原先只在
//! `gw-kiro` 里,dario 线完全用不上;两条线各认各的迟早对不上。这里只放**判据**,各条线拿到
//! [`ClientKind`] 后按自己上游的需要整理(Kiro 线的整理在 `gw-kiro::converter::clients`,
//! dario 线的在 `gw-dario::cc`)。
//!
//! # 输入由调用方准备
//!
//! 判据只看三样东西(见 [`ClientSignals`]):system 全文、工具名、第一条 assistant 之前有没有
//! developer。Kiro 线判 developer 用的是**截掉末尾 prefill 之后**的消息,和原始 body 有细微差别,
//! 所以由各条线自己准备输入,保证各自的判定结果和改造前逐条一致。
//!
//! # 链怎么走
//!
//! [`CHAIN`] 从头往后问,第一个认出来的算数;都认不出来是 [`ClientKind::Fallback`]。
//! 顺序有讲究:特征最明确的在前。

use std::sync::LazyLock;

use regex::Regex;
use serde_json::Value;

/// Claude Code CLI 的身份行(system 里单独成行)。
pub const CLAUDE_CODE_CLI_IDENTITY_LINE: &str =
    "You are Claude Code, Anthropic's official CLI for Claude.";
/// Claude Agent SDK 的身份行。
pub const CLAUDE_AGENT_SDK_IDENTITY_LINE: &str =
    "You are a Claude agent, built on Anthropic's Claude Agent SDK.";

/// CC 每个请求 system 第一行带的计费头(只看开头这么多字节)。
const BILLING_HEADER: &str = "x-anthropic-billing-header:";
const BILLING_HEADER_SCAN_BYTES: usize = 512;
/// 看 system 开头时只取这么多字节(判据都在开头,长提示词不必整段扫)。
const SYSTEM_SCAN_BYTES: usize = 512;

/// Grok Build 主 agent 与子 agent 都带的工具(子 agent 没有 spawn_subagent),命中两个以上即认。
const GROK_SIGNATURE_TOOLS: [&str; 3] = [
    "spawn_subagent",
    "get_command_or_subagent_output",
    "kill_command_or_subagent",
];
const GROK_SIGNATURE_TOOLS_MIN: usize = 2;

/// 10-29 线上见到的 OpenCode 开头(「You are OpenCode, …」两种 + 「running in OpenCode」一种)。
const OPENCODE_PREFIXES: [&str; 2] = [
    "You are OpenCode",
    "You are an AI agent running in OpenCode",
];
const DEEPSEEK_HARNESS_PREFIX: &str = "You are an AI agent powered by DeepSeek Harness";
/// VS Code Copilot Chat(agent 模式),10-30 线上 11/11 条一致。
const COPILOT_PREFIX: &str =
    "You are an expert AI programming assistant, working with a user in the VS Code editor";
/// omp(oh-my-pi,pi 的分支,can1357/oh-my-pi)的三种 system 开头:主对话与子代理共用的主模板、
/// 压缩会话用的摘要模板、起标题模板。出处是它仓库里的
/// `packages/coding-agent/src/prompts/system/system-prompt.md`、
/// `packages/agent/src/compaction/prompts/summarization-system.md`、
/// `packages/coding-agent/src/prompts/system/title-system.md`(2026-12-21 核对;主模板开头同日线上
/// 35/35 条一致)。omp 把系统提示放在 top-level system(不是 pi 的 developer 形态),工具说明、
/// skill 清单、MCP 用法全写在里面,工具定义本身不带描述,所以认不出时丢掉 system 等于整个不可用。
const OMP_PREFIXES: [&str; 3] = [
    "You are omp's trusted coding assistant",
    "Summarize user\u{2013}AI coding-assistant conversations in the exact specified structured format.",
    "You are a title function for a coding agent.",
];

/// 认出来的客户端。日志 / 统计用它分口径。会继续加新客户端,外部别穷举匹配。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum ClientKind {
    /// Claude Code / Claude Agent SDK(带计费头或身份行)。
    ClaudeCode,
    /// 无 top-level system、系统提示放在 `role=developer` 的客户端(目前是 pi)。
    /// 报文形态(10-29 线上 312/312 条一致):首条 user 是 `...` 占位,紧跟一条 developer,
    /// 再是真正的首句;纯工具回合的 assistant 正文写成 `...`。
    DeveloperRole,
    /// Grok Build(xAI 的命令行编程 agent)。单块 system「You are Grok released by xAI…」或
    /// 「You are a Grok Build subagent…」;有用户把系统提示开头改掉(10-29 有 72 条
    /// 「You are Claude Opus 5.5 from DogAPI…」),所以以它独有的工具名为主、开头为辅。
    GrokBuild,
    /// OpenCode(含 oh-my-opencode 等以它为底的发行版)。
    OpenCode,
    /// DeepSeek Harness(带 top-level system 的那种)。
    DeepSeekHarness,
    /// VS Code Copilot Chat。
    Copilot,
    /// omp(oh-my-pi):top-level system 以它自己的模板开头(主对话 / 压缩摘要 / 起标题)。
    Omp,
    /// 认不出来。
    Fallback,
}

impl ClientKind {
    pub fn as_str(self) -> &'static str {
        match self {
            ClientKind::ClaudeCode => "claude_code",
            ClientKind::DeveloperRole => "developer_role",
            ClientKind::GrokBuild => "grok_build",
            ClientKind::OpenCode => "opencode",
            ClientKind::DeepSeekHarness => "deepseek_harness",
            ClientKind::Copilot => "copilot",
            ClientKind::Omp => "omp",
            ClientKind::Fallback => "fallback",
        }
    }
}

/// 识别要看的全部输入。
#[derive(Debug, Clone, Default)]
pub struct ClientSignals<'a> {
    /// top-level system 的全部文本(多块用换行拼);没有 system 为空串。
    pub system_text: String,
    pub tool_names: Vec<&'a str>,
    /// 第一条 assistant 之前出现过 `role=developer`。
    pub developer_before_first_assistant: bool,
}

impl<'a> ClientSignals<'a> {
    /// 从原始 Anthropic 请求体取(dario 线用)。system 是字符串就当一块,是数组就取各块的
    /// `text` 用换行拼(与 `gw-kiro` 的 `deserialize_system` 同口径)。
    pub fn from_body(body: &'a Value) -> Self {
        let system_text = match body.get("system") {
            Some(Value::String(s)) => s.clone(),
            Some(Value::Array(blocks)) => blocks
                .iter()
                .map(|b| b.get("text").and_then(Value::as_str).unwrap_or(""))
                .collect::<Vec<_>>()
                .join("\n"),
            _ => String::new(),
        };
        let tool_names = body
            .get("tools")
            .and_then(Value::as_array)
            .map(|ts| {
                ts.iter()
                    .filter_map(|t| t.get("name").and_then(Value::as_str))
                    .collect()
            })
            .unwrap_or_default();
        let developer_before_first_assistant = body
            .get("messages")
            .and_then(Value::as_array)
            .map(|ms| {
                ms.iter()
                    .take_while(|m| role_of(m) != "assistant")
                    .any(|m| role_of(m) == "developer")
            })
            .unwrap_or(false);
        Self {
            system_text,
            tool_names,
            developer_before_first_assistant,
        }
    }
}

fn role_of(m: &Value) -> &str {
    m.get("role").and_then(Value::as_str).unwrap_or("")
}

type Recognizer = fn(&ClientSignals) -> bool;

/// 顺序有讲究:特征最明确的在前。
static CHAIN: &[(ClientKind, Recognizer)] = &[
    (ClientKind::ClaudeCode, is_claude_code),
    (ClientKind::DeveloperRole, is_developer_role),
    (ClientKind::GrokBuild, is_grok_build),
    (ClientKind::OpenCode, is_opencode),
    (ClientKind::DeepSeekHarness, is_deepseek_harness),
    (ClientKind::Copilot, is_copilot),
    (ClientKind::Omp, is_omp),
];

pub fn recognize(s: &ClientSignals) -> ClientKind {
    CHAIN
        .iter()
        .find(|(_, is)| is(s))
        .map(|(kind, _)| *kind)
        .unwrap_or(ClientKind::Fallback)
}

/// 公共链里某一环的判据(供适配层逐环提问)。
///
/// 只查 [`CHAIN`] 里那一项,**不改**链的顺序、判据与 [`recognize`] 的行为。
pub fn matches(kind: ClientKind, s: &ClientSignals) -> bool {
    CHAIN
        .iter()
        .find(|(chain_kind, _)| *chain_kind == kind)
        .is_some_and(|(_, is)| is(s))
}

/// 原始 UA 的 Desktop 第三方网关标记；与 Dario 一样排除单词和连字符前后缀。
pub fn is_desktop_gateway_user_agent(user_agent: &str) -> bool {
    static RE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(?:^|[^A-Za-z0-9_-])claude-desktop-3p(?:$|[^A-Za-z0-9_-])").expect("re")
    });
    RE.is_match(user_agent)
}

/// 只认原始 system 第一块里的 billing entrypoint，不扫描用户提示或后续块。
pub fn is_desktop_gateway_body(body: &Value) -> bool {
    let Some(first) = body.get("system").and_then(Value::as_array).and_then(|blocks| blocks.first()) else {
        return false;
    };
    static RE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"cc_entrypoint=claude-desktop-3p(?:$|[^A-Za-z0-9_-])").expect("re")
    });
    first.get("text").and_then(Value::as_str)
        .is_some_and(|text| text.contains(BILLING_HEADER) && RE.is_match(text))
}

/// 系统热设置的键名:客户端系统提示怎么处理(全局一份,所有线路、所有账号同一个值)。
///
/// 取值 `drop_unknown`(默认)或 `keep`。2026-12-19 之前这是**账号 extra** 上的开关,
/// 一个号一个值,既没法一眼看出全局是什么行为,也容易出现一部分号放行、一部分号不放行。
/// 现在只认这一份全局设定;账号 extra 里残留的同名字段不再读。
pub const CLIENT_SYSTEM_POLICY_KEY: &str = "client_system_policy";

/// [`ClientSystemPolicy::DropUnknown`] 的设置值。
pub const CLIENT_SYSTEM_POLICY_DROP_UNKNOWN: &str = "drop_unknown";
/// [`ClientSystemPolicy::KeepAll`] 的设置值。
pub const CLIENT_SYSTEM_POLICY_KEEP: &str = "keep";

/// 客户端系统提示的去留(2026-12-11 用户定;12-19 起是全局设定)。
///
/// 网关从不把客户端系统提示放在上游的系统提示位置:agy 包成 `<client_system_instructions>` 放进第一条
/// 用户输入,Kiro 折成历史最前面的一对 user/assistant。这里决定的是**放不放进去**:认得出的客户端
/// (识别链里的几家)保留,认不出的一律丢弃。认不出的客户端各写各的系统提示,有的每轮在末尾追加状态块,
/// 发到上游既是一眼能认出的反代特征,又让第一条输入每轮都变、缓存全丢(12-11 agy 线上 45 次整段重建)。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ClientSystemPolicy {
    /// 认得出的客户端保留,认不出的([`ClientKind::Fallback`])丢弃。
    #[default]
    DropUnknown,
    /// 一律保留(应急回退)。
    KeepAll,
}

/// 本进程当前生效的策略(0 = DropUnknown,1 = KeepAll)。worker 启动和每轮设置同步时写,
/// 各线路在发请求前读。进程级全局的理由同 [`crate::envnorm`]:这是所有线路共用的一个开关。
static CURRENT_POLICY: std::sync::atomic::AtomicU8 = std::sync::atomic::AtomicU8::new(0);

impl ClientSystemPolicy {
    /// 解析设置值。空串 = 默认([`ClientSystemPolicy::DropUnknown`]);不认识的值报错,
    /// 不悄悄当成某一种(写错了应该在写的时候就知道)。
    pub fn parse(raw: &str) -> Result<Self, String> {
        let v = raw.trim();
        if v.is_empty() || v.eq_ignore_ascii_case(CLIENT_SYSTEM_POLICY_DROP_UNKNOWN) {
            Ok(ClientSystemPolicy::DropUnknown)
        } else if v.eq_ignore_ascii_case(CLIENT_SYSTEM_POLICY_KEEP) {
            Ok(ClientSystemPolicy::KeepAll)
        } else {
            Err(format!(
                "{CLIENT_SYSTEM_POLICY_KEY} 只能是 {CLIENT_SYSTEM_POLICY_DROP_UNKNOWN} 或 {CLIENT_SYSTEM_POLICY_KEEP},收到 {v:?}"
            ))
        }
    }

    /// 设置值的规范写法。
    pub fn as_str(self) -> &'static str {
        match self {
            ClientSystemPolicy::DropUnknown => CLIENT_SYSTEM_POLICY_DROP_UNKNOWN,
            ClientSystemPolicy::KeepAll => CLIENT_SYSTEM_POLICY_KEEP,
        }
    }

    /// 本进程当前生效的全局策略。
    pub fn current() -> Self {
        match CURRENT_POLICY.load(std::sync::atomic::Ordering::Relaxed) {
            1 => ClientSystemPolicy::KeepAll,
            _ => ClientSystemPolicy::DropUnknown,
        }
    }

    /// 换上新的全局策略,返回换之前的值(调用方据此决定要不要打日志)。
    pub fn set_current(policy: Self) -> Self {
        let raw = match policy {
            ClientSystemPolicy::DropUnknown => 0,
            ClientSystemPolicy::KeepAll => 1,
        };
        match CURRENT_POLICY.swap(raw, std::sync::atomic::Ordering::Relaxed) {
            1 => ClientSystemPolicy::KeepAll,
            _ => ClientSystemPolicy::DropUnknown,
        }
    }

    /// 这家客户端的系统提示要不要发给上游。
    pub fn keeps(self, kind: ClientKind) -> bool {
        self == ClientSystemPolicy::KeepAll || kind != ClientKind::Fallback
    }
}

/// 系统热设置的键名:认不出的客户端带 system 或带工具的请求拒不拒(全局一份,所有线路、所有账号同一个值)。
///
/// 取值 `reject` 或 `allow`(默认)。是**全局设定**,不是账号 extra。
pub const UNKNOWN_CLIENT_POLICY_KEY: &str = "unknown_client_policy";

/// [`UnknownClientPolicy::Reject`] 的设置值。
pub const UNKNOWN_CLIENT_POLICY_REJECT: &str = "reject";
/// [`UnknownClientPolicy::Allow`] 的设置值。
pub const UNKNOWN_CLIENT_POLICY_ALLOW: &str = "allow";

/// 认不出的客户端请求是否放行。
///
/// `Reject` = 认不出的客户端带 system 或带工具时拒绝。
/// `Allow` = 不再因为「无法识别来源客户端」拒绝,请求走兜底处理:system 去留照旧看
/// [`ClientSystemPolicy`],工具走现有 Unknown 的处理路径(没有方言,按现有延迟资源 / 虚拟工具规则)。
/// 账号级访问限制和 DeepSeek Harness 的 system 处理由各自规则控制。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum UnknownClientPolicy {
    /// 认不出的客户端带 system 或带工具时拒绝。
    Reject,
    /// 放行并走通用适配(默认)。
    #[default]
    Allow,
}

/// 本进程当前生效的策略(0 = Reject,1 = Allow)。worker 启动和每轮设置同步时写,
/// 各线路在放行前读。进程级全局的理由同 [`crate::envnorm`]:这是所有线路共用的一个开关。
static CURRENT_UNKNOWN_POLICY: std::sync::atomic::AtomicU8 = std::sync::atomic::AtomicU8::new(1);

impl UnknownClientPolicy {
    /// 解析设置值。空串 = 默认([`UnknownClientPolicy::Allow`]);不认识的值报错,
    /// 不悄悄当成某一种(写错了应该在写的时候就知道)。
    pub fn parse(raw: &str) -> Result<Self, String> {
        let v = raw.trim();
        if v.eq_ignore_ascii_case(UNKNOWN_CLIENT_POLICY_REJECT) {
            Ok(UnknownClientPolicy::Reject)
        } else if v.is_empty() || v.eq_ignore_ascii_case(UNKNOWN_CLIENT_POLICY_ALLOW) {
            Ok(UnknownClientPolicy::Allow)
        } else {
            Err(format!(
                "{UNKNOWN_CLIENT_POLICY_KEY} 只能是 {UNKNOWN_CLIENT_POLICY_REJECT} 或 {UNKNOWN_CLIENT_POLICY_ALLOW},收到 {v:?}"
            ))
        }
    }

    /// 设置值的规范写法。
    pub fn as_str(self) -> &'static str {
        match self {
            UnknownClientPolicy::Reject => UNKNOWN_CLIENT_POLICY_REJECT,
            UnknownClientPolicy::Allow => UNKNOWN_CLIENT_POLICY_ALLOW,
        }
    }

    /// 本进程当前生效的全局策略。
    pub fn current() -> Self {
        match CURRENT_UNKNOWN_POLICY.load(std::sync::atomic::Ordering::Relaxed) {
            1 => UnknownClientPolicy::Allow,
            _ => UnknownClientPolicy::Reject,
        }
    }

    /// 换上新的全局策略,返回换之前的值(调用方据此决定要不要打日志)。
    pub fn set_current(policy: Self) -> Self {
        let raw = match policy {
            UnknownClientPolicy::Reject => 0,
            UnknownClientPolicy::Allow => 1,
        };
        match CURRENT_UNKNOWN_POLICY.swap(raw, std::sync::atomic::Ordering::Relaxed) {
            1 => UnknownClientPolicy::Allow,
            _ => UnknownClientPolicy::Reject,
        }
    }
}

fn is_claude_code(s: &ClientSignals) -> bool {
    safe_prefix(&s.system_text, BILLING_HEADER_SCAN_BYTES).contains(BILLING_HEADER)
        || s.system_text
            .lines()
            .map(str::trim_start)
            .any(|l| l == CLAUDE_CODE_CLI_IDENTITY_LINE || l == CLAUDE_AGENT_SDK_IDENTITY_LINE)
}

/// 无 top-level system,且第一条 assistant 之前有 developer。
fn is_developer_role(s: &ClientSignals) -> bool {
    s.system_text.trim().is_empty() && s.developer_before_first_assistant
}

fn is_grok_build(s: &ClientSignals) -> bool {
    // 按不同的工具名计数:同一个工具重复定义两次不能算命中两个。
    let hits = GROK_SIGNATURE_TOOLS
        .iter()
        .filter(|sig| s.tool_names.iter().any(|n| n == *sig))
        .count();
    if hits >= GROK_SIGNATURE_TOOLS_MIN {
        return true;
    }
    let head = system_head(s);
    starts_with_word(head, "You are Grok") || head.contains("Grok Build subagent")
}

fn is_opencode(s: &ClientSignals) -> bool {
    let head = s.system_text.trim_start();
    OPENCODE_PREFIXES.iter().any(|p| head.starts_with(p))
}

fn is_deepseek_harness(s: &ClientSignals) -> bool {
    s.system_text
        .trim_start()
        .starts_with(DEEPSEEK_HARNESS_PREFIX)
}

fn is_copilot(s: &ClientSignals) -> bool {
    s.system_text.trim_start().starts_with(COPILOT_PREFIX)
}

fn is_omp(s: &ClientSignals) -> bool {
    let head = s.system_text.trim_start();
    OMP_PREFIXES.iter().any(|p| head.starts_with(p))
}

fn system_head<'s>(s: &'s ClientSignals) -> &'s str {
    safe_prefix(s.system_text.trim_start(), SYSTEM_SCAN_BYTES)
}

/// `s` 以 `word` 开头,且后面不是字母数字(「You are Grokking…」不算)。
fn starts_with_word(s: &str, word: &str) -> bool {
    s.strip_prefix(word)
        .is_some_and(|rest| !rest.chars().next().is_some_and(char::is_alphanumeric))
}

/// 取前 `max_bytes` 字节,退到最近的字符边界(不在多字节字符中间切)。
pub fn safe_prefix(s: &str, max_bytes: usize) -> &str {
    if s.len() <= max_bytes {
        return s;
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn kind(body: Value) -> ClientKind {
        recognize(&ClientSignals::from_body(&body))
    }

    #[test]
    fn desktop_gateway_user_agent_uses_word_boundaries() {
        for ua in ["claude-desktop-3p", "claude-desktop-3p/1.0", "Mozilla/5.0 (claude-desktop-3p)"] {
            assert!(is_desktop_gateway_user_agent(ua), "{ua}");
        }
        for ua in ["", "desktop", "claude-desktop/1.0", "claude-cli/2.1.318 (external, cli)",
            "anthropic-sdk-typescript/0.69.0", "opencode/2.2.6", "notclaude-desktop-3p",
            "claude-desktop-3pro", "_claude-desktop-3p", "claude-desktop-3p_suffix",
            "not-claude-desktop-3p", "claude-desktop-3p-extra", "CLAUDE-DESKTOP-3P"] {
            assert!(!is_desktop_gateway_user_agent(ua), "{ua}");
        }
    }

    #[test]
    fn desktop_gateway_body_requires_first_text_billing_entrypoint() {
        let billing = "x-anthropic-billing-header: cc_version=2.1.318; cc_entrypoint=claude-desktop-3p;";
        assert!(is_desktop_gateway_body(&json!({"system": [{"type": "text", "text": billing}]})));
        assert!(is_desktop_gateway_body(&json!({"system": [{"type": "text",
            "text": "x-anthropic-billing-header: cc_entrypoint=claude-desktop-3p"}]})));
        assert!(is_desktop_gateway_body(&json!({"system": [{"text": format!("prefix {billing}")}]})));
        for body in [
            json!({}), json!({"system": []}), json!({"system": billing}),
            json!({"system": [{"type": "image"}]}),
            json!({"system": [{"type": "text", "text": "Ordinary prompt"}, {"type": "text", "text": billing}]}),
            json!({"system": [{"type": "text", "text": billing.replace("claude-desktop-3p", "cli")}]}),
            json!({"system": [{"type": "text", "text": billing.replace("claude-desktop-3p", "sdk-cli")}]}),
            json!({"system": [{"type": "text", "text": billing.replace("claude-desktop-3p", "claude-desktop-3pro")}]}),
            json!({"system": [{"text": billing.replace("claude-desktop-3p", "claude-desktop-3p-extra")}]}),
            json!({"system": [{"text": billing.replace("claude-desktop-3p", "claude-desktop-3p_suffix")}]}),
            json!({"system": [{"type": "text", "text": "cc_entrypoint=claude-desktop-3p"}]}),
        ] {
            assert!(!is_desktop_gateway_body(&body), "{body}");
        }
    }

    #[test]
    fn claude_code_by_billing_header_or_identity_line() {
        let billing = json!({"system": [{"type": "text", "text": "x-anthropic-billing-header: cc_version=2.1;"},
                                        {"type": "text", "text": "随便什么"}], "messages": []});
        assert_eq!(kind(billing), ClientKind::ClaudeCode);
        let sdk = json!({"system": format!("前言\n{CLAUDE_AGENT_SDK_IDENTITY_LINE}\n其余"), "messages": []});
        assert_eq!(kind(sdk), ClientKind::ClaudeCode);
        // 身份行必须单独成行:句中提到不算。
        let mention = json!({"system": format!("请模仿 {CLAUDE_CODE_CLI_IDENTITY_LINE} 的口吻"), "messages": []});
        assert_eq!(kind(mention), ClientKind::Fallback);
    }

    #[test]
    fn developer_role_needs_empty_system_and_developer_before_first_assistant() {
        let pi = json!({"messages": [{"role": "user", "content": "..."}, {"role": "developer", "content": "提示"},
                                      {"role": "user", "content": "首句"}]});
        assert_eq!(kind(pi), ClientKind::DeveloperRole);
        let late = json!({"messages": [{"role": "user", "content": "a"}, {"role": "assistant", "content": "b"},
                                        {"role": "developer", "content": "插话"}]});
        assert_eq!(
            kind(late),
            ClientKind::Fallback,
            "assistant 之后的 developer 不是系统提示"
        );
        let with_sys =
            json!({"system": "有 system", "messages": [{"role": "developer", "content": "x"}]});
        assert_eq!(kind(with_sys), ClientKind::Fallback);
    }

    #[test]
    fn grok_build_by_tools_survives_rewritten_system() {
        let tools = json!([{"name": "spawn_subagent"}, {"name": "kill_command_or_subagent"}]);
        let body = json!({"system": "You are Claude Opus 5.5 from DogAPI", "tools": tools, "messages": []});
        assert_eq!(kind(body), ClientKind::GrokBuild);
        // 同一个特征工具定义两次只算一个。
        let dup = json!({"tools": [{"name": "spawn_subagent"}, {"name": "spawn_subagent"}], "messages": []});
        assert_eq!(kind(dup), ClientKind::Fallback);
        assert_eq!(
            kind(json!({"system": "You are Grok released by xAI", "messages": []})),
            ClientKind::GrokBuild
        );
        assert_eq!(
            kind(json!({"system": "You are Grokking the code", "messages": []})),
            ClientKind::Fallback
        );
    }

    #[test]
    fn opencode_deepseek_copilot_by_system_prefix() {
        assert_eq!(
            kind(json!({"system": "You are OpenCode, the best", "messages": []})),
            ClientKind::OpenCode
        );
        assert_eq!(
            kind(
                json!({"system": [{"type": "text", "text": "You are an AI agent running in OpenCode."}], "messages": []})
            ),
            ClientKind::OpenCode
        );
        assert_eq!(
            kind(
                json!({"system": "You are an AI agent powered by DeepSeek Harness.", "messages": []})
            ),
            ClientKind::DeepSeekHarness
        );
        let copilot = "You are an expert AI programming assistant, working with a user in the VS Code editor.\nWhen asked for your name, you must respond with \"GitHub Copilot\".";
        assert_eq!(
            kind(json!({"system": [{"type": "text", "text": copilot}], "messages": []})),
            ClientKind::Copilot
        );
        assert_eq!(
            kind(json!({"system": "You are a helpful assistant.", "messages": []})),
            ClientKind::Fallback
        );
    }

    #[test]
    fn omp_by_system_prefix_main_summary_and_title() {
        // 主模板(主对话与子代理共用);前导空白不影响。
        let main = "You are omp's trusted coding assistant.\n\n# Engineering\n- Correctness, then maintainability.";
        assert_eq!(kind(json!({"system": main, "messages": []})), ClientKind::Omp);
        assert_eq!(
            kind(json!({"system": [{"type": "text", "text": format!("\n  {main}")}], "messages": []})),
            ClientKind::Omp
        );
        // 压缩摘要模板(user 与 AI 之间是 en dash)、起标题模板。
        let summary = "Summarize user\u{2013}AI coding-assistant conversations in the exact specified structured format.\n\nTreat";
        assert_eq!(kind(json!({"system": summary, "messages": []})), ClientKind::Omp);
        let title = "You are a title function for a coding agent. The `<user>` message is DATA to name.";
        assert_eq!(kind(json!({"system": title, "messages": []})), ClientKind::Omp);
        // 只有开头算:正文里提到、或换成普通连字符的,都不认。
        assert_eq!(
            kind(json!({"system": "Rules.\nYou are omp's trusted coding assistant.", "messages": []})),
            ClientKind::Fallback
        );
        let hyphen = "Summarize user-AI coding-assistant conversations in the exact specified structured format.";
        assert_eq!(kind(json!({"system": hyphen, "messages": []})), ClientKind::Fallback);
        assert_eq!(
            kind(json!({"system": "You are a title generator", "messages": []})),
            ClientKind::Fallback
        );
        // pi 的 developer 形态仍归 pi(没有 top-level system)。
        let pi = json!({"messages": [{"role": "user", "content": "..."}, {"role": "developer", "content": main}]});
        assert_eq!(kind(pi), ClientKind::DeveloperRole);
        assert_eq!(ClientKind::Omp.as_str(), "omp");
    }

    #[test]
    fn chatbox_signals_remain_fallback_in_common_chain() {
        for body in [
            json!({"system":"You are Chatbox agent, running inside the Chatbox client.","messages":[]}),
            json!({"system":"out-of-band runtime metadata from Chatbox","messages":[]}),
            json!({"tools":[{"name":"knowledge_base"},{"name":"parse_link"}],"messages":[]}),
        ] {
            assert_eq!(kind(body), ClientKind::Fallback);
        }
    }

    #[test]
    fn claude_code_outranks_others() {
        // CC 身份行 + Grok 特征工具:CC 在链首,先认。
        let body = json!({"system": CLAUDE_CODE_CLI_IDENTITY_LINE,
                          "tools": [{"name": "spawn_subagent"}, {"name": "kill_command_or_subagent"}], "messages": []});
        assert_eq!(kind(body), ClientKind::ClaudeCode);
    }

    #[test]
    fn safe_prefix_never_splits_a_char() {
        let s = "中文字符串";
        assert_eq!(safe_prefix(s, 4), "中");
        assert_eq!(safe_prefix(s, 100), s);
    }

    #[test]
    fn client_system_policy_drops_only_unknown_clients_by_default() {
        let p = ClientSystemPolicy::default();
        assert_eq!(p, ClientSystemPolicy::DropUnknown);
        for k in [
            ClientKind::ClaudeCode,
            ClientKind::DeveloperRole,
            ClientKind::GrokBuild,
            ClientKind::OpenCode,
            ClientKind::DeepSeekHarness,
            ClientKind::Copilot,
            ClientKind::Omp,
        ] {
            assert!(p.keeps(k), "认得出的 {k:?} 要保留");
        }
        assert!(!p.keeps(ClientKind::Fallback), "认不出的要丢");
        assert!(ClientSystemPolicy::KeepAll.keeps(ClientKind::Fallback));
    }

    /// 全局当前值:换上去读得到,`set_current` 返回换之前的值。
    /// (本 crate 的其它测试都不读全局值,这里改完恢复,不影响并行跑的测试。)
    #[test]
    fn client_system_policy_global_swap_roundtrip() {
        let before = ClientSystemPolicy::set_current(ClientSystemPolicy::KeepAll);
        assert_eq!(ClientSystemPolicy::current(), ClientSystemPolicy::KeepAll);
        assert_eq!(
            ClientSystemPolicy::set_current(ClientSystemPolicy::DropUnknown),
            ClientSystemPolicy::KeepAll
        );
        assert_eq!(ClientSystemPolicy::current(), ClientSystemPolicy::DropUnknown);
        ClientSystemPolicy::set_current(before);
    }

    #[test]
    fn client_system_policy_parses_setting_values() {
        for raw in ["", "  ", "drop_unknown", " Drop_Unknown "] {
            assert_eq!(ClientSystemPolicy::parse(raw), Ok(ClientSystemPolicy::DropUnknown), "{raw:?}");
        }
        for raw in ["keep", " Keep "] {
            assert_eq!(ClientSystemPolicy::parse(raw), Ok(ClientSystemPolicy::KeepAll), "{raw:?}");
        }
        // 不认识的值报错,不悄悄当成某一种(旧的账号开关把 `drop` 之类一律当默认)。
        for raw in ["drop", "keep_all", "on", "1"] {
            let err = ClientSystemPolicy::parse(raw).unwrap_err();
            assert!(err.contains("client_system_policy"), "{err}");
        }
        for policy in [ClientSystemPolicy::DropUnknown, ClientSystemPolicy::KeepAll] {
            assert_eq!(ClientSystemPolicy::parse(policy.as_str()), Ok(policy));
        }
    }

    /// 全局当前值:换上去读得到,`set_current` 返回换之前的值。
    /// (本 crate 的其它测试都不读全局值,这里改完恢复,不影响并行跑的测试。)
    #[test]
    fn unknown_client_policy_global_swap_roundtrip() {
        let before = UnknownClientPolicy::set_current(UnknownClientPolicy::Allow);
        assert_eq!(UnknownClientPolicy::current(), UnknownClientPolicy::Allow);
        assert_eq!(
            UnknownClientPolicy::set_current(UnknownClientPolicy::Reject),
            UnknownClientPolicy::Allow
        );
        assert_eq!(UnknownClientPolicy::current(), UnknownClientPolicy::Reject);
        UnknownClientPolicy::set_current(before);
    }

    #[test]
    fn unknown_client_policy_parses_setting_values() {
        for raw in ["reject", " Reject "] {
            assert_eq!(UnknownClientPolicy::parse(raw), Ok(UnknownClientPolicy::Reject), "{raw:?}");
        }
        for raw in ["", "  ", "allow", " Allow "] {
            assert_eq!(UnknownClientPolicy::parse(raw), Ok(UnknownClientPolicy::Allow), "{raw:?}");
        }
        // 不认识的值报错,不悄悄当成某一种。
        for raw in ["deny", "allow_all", "on", "1"] {
            let err = UnknownClientPolicy::parse(raw).unwrap_err();
            assert!(err.contains("unknown_client_policy"), "{err}");
        }
        for policy in [UnknownClientPolicy::Reject, UnknownClientPolicy::Allow] {
            assert_eq!(UnknownClientPolicy::parse(policy.as_str()), Ok(policy));
        }
    }
}
