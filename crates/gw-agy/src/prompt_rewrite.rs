//! agy 渠道客户端系统提示的身份句固定替换(热设置 `agy_prompt_rewrites`)。
//!
//! 2026-11-22 对照实验:Codex 桌面版系统提示首句 `You are Codex, a coding agent based on GPT-5.`
//! 让 `gemini-4-carbon` 一律回 429 `RESOURCE_EXHAUSTED`(额度充足);只把这一句换成
//! `You are a coding agent.`、其余 6.9 万字符原样就成功;砍工具不管用。所以只替换**身份声明句**,
//! 不做全文关键词抹除(正文里的 Codex/Claude 字样、工具说明一概不动)。
//!
//! 缓存要求(用户硬性要求):改写是纯函数 f(文本, 规则表),规则按顺序执行、替换串是字面量
//! (原样拼接,不展开 `$1`),不看时间/随机数/账号;默认规则的替换结果不会再被任何规则命中(幂等)。
//! 每个请求取一次规则表快照([`std::sync::Arc`]),热更新不会让同一请求半新半旧。
//! 规则表变化时各会话首轮必然换一次前缀(一次缓存未命中),此后稳定。

use std::sync::{Arc, OnceLock};

use gw_core::config::agy_prompt::{self, PromptRewriteSetting};
use gw_core::prompt_rewrite::RuleSet;

/// 改写引擎已上收到 [`gw_core::prompt_rewrite`](2026-12-17,gw-kiro 也要用);结果类型原样转出。
pub use gw_core::prompt_rewrite::Rewritten;

/// 内置默认规则:`(名字, 正则, 字面替换)`。样本取自 2026-11-22 agy 真实流量里客户端系统提示首句统计。
/// Claude Code 的 `x-anthropic-billing-header` 行不在这里:`context::strip_billing_header` 早已整行剥掉。
const DEFAULT_RULES: &[(&str, &str, &str)] = &[
    // `You are Codex, a coding agent.` / `... based on GPT-5.` / `GPT-5.1-Codex.` 等版本变体
    (
        "codex",
        r"You are Codex, an? coding agent(?: based on GPT-[0-9]+(?:\.[0-9]+)*(?:-[A-Za-z0-9]+)*)?\.",
        "You are a coding agent.",
    ),
    // 老版 Codex CLI:`You are Codex, based on GPT-5. You are running as a coding agent ...`
    (
        "codex_based_on",
        r"You are Codex, based on GPT-[0-9]+(?:\.[0-9]+)*(?:-[A-Za-z0-9]+)*\.",
        "You are a coding agent.",
    ),
    (
        "claude_code",
        r"You are Claude Code, Anthropic['’]s official CLI for Claude(?:, running within the Claude Agent SDK)?\.",
        "You are a coding agent.",
    ),
    (
        "claude_agent_sdk",
        r"You are a Claude agent, built on Anthropic['’]s Claude Agent SDK\.",
        "You are a coding agent.",
    ),
    (
        "opencode_harness",
        r"You are an AI agent running in OpenCode, a coding agent harness\.",
        "You are an AI agent running in a coding agent harness.",
    ),
    (
        "opencode_cli",
        r"You are (?:opencode|OpenCode), an interactive CLI",
        "You are an interactive CLI",
    ),
    (
        "deepseek_harness",
        r"You are an AI agent powered by DeepSeek Harness\.",
        "You are an AI agent.",
    ),
    ("zcode", r"You are ZCode, an interactive", "You are an interactive"),
    ("codebuddy", r"You are CodeBuddy Code\.", "You are a coding agent."),
    // omp(oh-my-pi)主模板的开头;正文里的 `.omp/` 路径、`omp` 命令是功能性引用,不动。
    (
        "omp",
        r"You are omp['’]s trusted coding assistant\.",
        "You are a trusted coding assistant.",
    ),
];

/// 编译好的规则表(不可变;热更新时整体换一个新的 `Arc`)。引擎在 gw-core,本类型只绑定 agy 的规则来源。
pub struct PromptRewriter {
    inner: RuleSet,
}

impl PromptRewriter {
    /// 内置默认规则(进程内只编译一次)。
    pub fn defaults() -> Arc<Self> {
        static DEFAULTS: OnceLock<Arc<PromptRewriter>> = OnceLock::new();
        DEFAULTS
            .get_or_init(|| {
                // 内置常量由单测保证可编译;万一失败宁可不改写,也不能让 worker 起不来。
                let inner = RuleSet::from_static(DEFAULT_RULES, "default", "agy").unwrap_or_else(|e| {
                    tracing::error!("agy 内置提示词改写规则编译失败,改写已关闭: {e}");
                    RuleSet::empty("default-broken", "agy")
                });
                Arc::new(Self { inner })
            })
            .clone()
    }

    /// 由热设置字符串构造(空串 = 内置默认;`off`/`[]` = 关闭)。非法设置返回错误,调用方保留旧规则。
    pub fn from_setting(raw: &str) -> Result<Arc<Self>, String> {
        match agy_prompt::parse(raw)? {
            PromptRewriteSetting::Defaults => Ok(Self::defaults()),
            PromptRewriteSetting::Rules(rules) => {
                RuleSet::compile(&rules, "custom", "agy").map(|inner| Arc::new(Self { inner }))
            }
        }
    }

    /// 规则表指纹(admin 设置面用来确认 worker 已热应用)。
    pub fn rev(&self) -> &str {
        self.inner.rev()
    }

    /// 按顺序执行全部规则。没有命中时零拷贝返回原文。
    ///
    /// 结果比原文多出 [`gw_core::prompt_rewrite::MAX_REWRITE_GROWTH_BYTES`] 以上时整段放弃改写、原样返回。
    pub fn rewrite<'a>(&self, text: &'a str) -> Rewritten<'a> {
        self.inner.rewrite(text)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::borrow::Cow;

    /// 真实流量样本 → 期望结果。
    const SAMPLES: &[(&str, &str)] = &[
        ("You are Codex, a coding agent based on GPT-5. You and the user share one workspace.",
         "You are a coding agent. You and the user share one workspace."),
        ("You are Codex, a coding agent.\n\n{{ personality }}", "You are a coding agent.\n\n{{ personality }}"),
        ("You are Codex, a coding agent based on GPT-5.1. Rest", "You are a coding agent. Rest"),
        ("You are Codex, a coding agent based on GPT-5.1-Codex. Rest", "You are a coding agent. Rest"),
        ("You are Codex, based on GPT-5. You are running as a coding agent in the Codex CLI.",
         "You are a coding agent. You are running as a coding agent in the Codex CLI."),
        ("You are Claude Code, Anthropic's official CLI for Claude.\nYou are an interactive CLI tool",
         "You are a coding agent.\nYou are an interactive CLI tool"),
        ("You are Claude Code, Anthropic’s official CLI for Claude, running within the Claude Agent SDK.",
         "You are a coding agent."),
        ("You are a Claude agent, built on Anthropic's Claude Agent SDK.", "You are a coding agent."),
        ("You are an AI agent running in OpenCode, a coding agent harness.",
         "You are an AI agent running in a coding agent harness."),
        ("You are opencode, an interactive CLI agent specializing in software engineering tasks.",
         "You are an interactive CLI agent specializing in software engineering tasks."),
        ("You are an AI agent powered by DeepSeek Harness.", "You are an AI agent."),
        ("You are ZCode, an interactive coding agent", "You are an interactive coding agent"),
        ("You are ZCode, an interactive agent", "You are an interactive agent"),
        ("You are CodeBuddy Code.", "You are a coding agent."),
        ("You are omp's trusted coding assistant.\n\n# Engineering", "You are a trusted coding assistant.\n\n# Engineering"),
    ];

    #[test]
    fn default_rules_rewrite_every_sample() {
        let rw = PromptRewriter::defaults();
        assert_eq!(rw.inner.len(), DEFAULT_RULES.len(), "内置规则必须全部编译通过");
        for (input, want) in SAMPLES {
            let out = rw.rewrite(input);
            assert_eq!(out.text, *want, "输入: {input}");
            assert!(!out.hits.is_empty(), "应命中规则: {input}");
        }
    }

    #[test]
    fn rewrite_is_idempotent() {
        let rw = PromptRewriter::defaults();
        for (input, _) in SAMPLES {
            let once = rw.rewrite(input).text.into_owned();
            let twice = rw.rewrite(&once);
            assert_eq!(twice.text, once, "改写结果不能再被规则命中: {input}");
            assert!(twice.hits.is_empty());
        }
    }

    #[test]
    fn rewrite_is_deterministic() {
        let rw = PromptRewriter::defaults();
        let input = SAMPLES.iter().map(|(i, _)| *i).collect::<Vec<_>>().join("\n\n");
        let first = rw.rewrite(&input).text.into_owned();
        for _ in 0..1000 {
            assert_eq!(rw.rewrite(&input).text, first);
        }
    }

    #[test]
    fn unrelated_text_and_body_mentions_untouched() {
        let rw = PromptRewriter::defaults();
        for text in [
            "",
            "You are a coding agent.",
            "Use the Codex CLI and Claude Code docs when asked.",
            "## 反防御性编程（用户 11-08 定）",
            "You are Codex",
            "You are Claude Code.",
        ] {
            let out = rw.rewrite(text);
            assert!(matches!(out.text, Cow::Borrowed(_)), "未命中应零拷贝: {text}");
            assert!(out.hits.is_empty());
        }
    }

    #[test]
    fn settings_shapes() {
        assert_eq!(PromptRewriter::from_setting("").unwrap().rev(), PromptRewriter::defaults().rev());
        let off = PromptRewriter::from_setting("off").unwrap();
        assert_eq!(off.rewrite(SAMPLES[0].0).text, SAMPLES[0].0, "关闭后原样");
        assert!(PromptRewriter::from_setting("[]").unwrap().inner.is_empty());
        assert!(PromptRewriter::from_setting(r#"[{"name":"a","pattern":"("}]"#).is_err());

        let custom = PromptRewriter::from_setting(
            r#"[{"name":"x","pattern":"Foo (\\w+)","replace":"Bar $1"},{"name":"y","pattern":"zz","replace":"q","enabled":false}]"#,
        )
        .unwrap();
        let out = custom.rewrite("Foo baz zz");
        assert_eq!(out.text, "Bar $1 zz", "替换串是字面量,不展开分组;停用规则不执行");
        assert_eq!(out.hits, vec!["x".to_string()]);
        assert!(custom.rev().starts_with("custom-"));
    }

    #[test]
    fn oversize_rewrite_falls_back_to_original() {
        // 单字符模式 + 1000 字节替换串:7 万字符的提示会膨胀到几十 MB,必须原样放行。
        let rule = format!(
            r#"[{{"name":"boom","pattern":"a","replace":"{}"}},{{"name":"later","pattern":"b","replace":"c"}}]"#,
            "x".repeat(1000)
        );
        let rw = PromptRewriter::from_setting(&rule).unwrap();
        let input = format!("You are Codex, a coding agent. {}b", "a".repeat(70_000));
        let out = rw.rewrite(&input);
        assert!(matches!(out.text, Cow::Borrowed(_)), "超限应零拷贝返回原文");
        assert_eq!(out.text, input);
        assert!(out.hits.is_empty(), "超限时不报告任何命中");
        // 刚好不超限的膨胀照常执行
        let small = "a".repeat(60);
        let out = rw.rewrite(&small);
        assert_eq!(out.text.len(), 60 * 1000);
        assert_eq!(out.hits, vec!["boom".to_string()]);
    }

    #[test]
    fn defaults_rev_is_stable() {
        let a = PromptRewriter::defaults();
        let b = PromptRewriter::defaults();
        assert!(Arc::ptr_eq(&a, &b), "进程内只编译一次");
        assert!(a.rev().starts_with("default-"));
    }
}
