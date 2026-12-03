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

use std::borrow::Cow;
use std::sync::{Arc, OnceLock};

use gw_core::config::agy_prompt::{self, PromptRewriteRule, PromptRewriteSetting};
use regex::Regex;
use sha2::{Digest, Sha256};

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
];

struct CompiledRule {
    name: String,
    re: Regex,
    replace: String,
}

/// 编译好的规则表(不可变;热更新时整体换一个新的 `Arc`)。
pub struct PromptRewriter {
    rules: Vec<CompiledRule>,
    rev: String,
}

/// 一次改写的结果。
pub struct Rewritten<'a> {
    pub text: Cow<'a, str>,
    /// 命中的规则名(按执行顺序),只用于日志。
    pub hits: Vec<String>,
}

impl PromptRewriter {
    /// 内置默认规则(进程内只编译一次)。
    pub fn defaults() -> Arc<Self> {
        static DEFAULTS: OnceLock<Arc<PromptRewriter>> = OnceLock::new();
        DEFAULTS
            .get_or_init(|| {
                let rules: Vec<PromptRewriteRule> = DEFAULT_RULES
                    .iter()
                    .map(|(name, pattern, replace)| PromptRewriteRule {
                        name: (*name).to_string(),
                        pattern: (*pattern).to_string(),
                        replace: (*replace).to_string(),
                        enabled: true,
                    })
                    .collect();
                // 内置常量由单测保证可编译;万一失败宁可不改写,也不能让 worker 起不来。
                Arc::new(Self::compile(&rules, "default").unwrap_or_else(|e| {
                    tracing::error!("agy 内置提示词改写规则编译失败,改写已关闭: {e}");
                    Self::empty("default-broken")
                }))
            })
            .clone()
    }

    /// 由热设置字符串构造(空串 = 内置默认;`off`/`[]` = 关闭)。非法设置返回错误,调用方保留旧规则。
    pub fn from_setting(raw: &str) -> Result<Arc<Self>, String> {
        match agy_prompt::parse(raw)? {
            PromptRewriteSetting::Defaults => Ok(Self::defaults()),
            PromptRewriteSetting::Rules(rules) => Self::compile(&rules, "custom").map(Arc::new),
        }
    }

    fn empty(tag: &str) -> Self {
        Self { rules: Vec::new(), rev: format!("{tag}-off") }
    }

    fn compile(rules: &[PromptRewriteRule], tag: &str) -> Result<Self, String> {
        let compiled = rules
            .iter()
            .filter(|r| r.enabled)
            .map(|r| {
                agy_prompt::compile_pattern(&r.pattern)
                    .map(|re| CompiledRule { name: r.name.trim().to_string(), re, replace: r.replace.clone() })
                    .map_err(|e| format!("规则 `{}`: {e}", r.name.trim()))
            })
            .collect::<Result<Vec<_>, _>>()?;
        if compiled.is_empty() {
            return Ok(Self::empty(tag));
        }
        let rev = format!("{tag}-{}", rules_digest(&compiled));
        Ok(Self { rules: compiled, rev })
    }

    /// 规则表指纹(admin 设置面用来确认 worker 已热应用)。
    pub fn rev(&self) -> &str {
        &self.rev
    }

    /// 按顺序执行全部规则。没有命中时零拷贝返回原文。
    ///
    /// 结果比原文多出 [`MAX_REWRITE_GROWTH_BYTES`] 以上时整段放弃改写、原样返回(见该常量)。
    pub fn rewrite<'a>(&self, text: &'a str) -> Rewritten<'a> {
        let limit = text.len().saturating_add(MAX_REWRITE_GROWTH_BYTES);
        let mut cur: Cow<'a, str> = Cow::Borrowed(text);
        let mut hits = Vec::new();
        for rule in &self.rules {
            match replace_bounded(&rule.re, &cur, &rule.replace, limit) {
                Ok(None) => {}
                Ok(Some(next)) => {
                    cur = Cow::Owned(next);
                    hits.push(rule.name.clone());
                }
                Err(Oversize) => {
                    tracing::warn!(
                        rule = %rule.name,
                        rev = %self.rev,
                        input_len = text.len(),
                        "agy 提示词改写结果超出长度上限,本次整段原样发送"
                    );
                    return Rewritten { text: Cow::Borrowed(text), hits: Vec::new() };
                }
            }
        }
        Rewritten { text: cur, hits }
    }
}

/// 改写结果最多比原文多出的字节数。
///
/// 默认规则只会把文本变短;这道闸防的是自定义规则(短模式 + 长替换串、多条规则叠加)
/// 把系统提示放大到吃光内存或撑爆上游上下文。超限时整段放弃改写、原样发送:
/// 仍是「同一输入 + 同一规则表 → 同一输出」的纯函数,不影响缓存稳定。
const MAX_REWRITE_GROWTH_BYTES: usize = 64 * 1024;

/// 改写结果超出长度上限。
struct Oversize;

/// 与 `Regex::replace_all(hay, NoExpand(rep))` 结果逐字节相同(同样逐个 `find_iter` 匹配拼接),
/// 但边拼边检查长度:最终结果超过 `limit` 才放弃 —— 已拼部分本身超限时最终结果必然超限,
/// 立即停;不拿「已拼部分 + 剩余原文」预判,因为后面的匹配可能把剩余原文缩短(审查指出的误杀)。
/// 已拼部分最多比 `limit` 多一段原文加一个替换串,`String` 扩容后内存约在上限两倍以内。
/// 没有匹配时返回 `Ok(None)`(调用方零拷贝沿用原文)。
fn replace_bounded(re: &Regex, hay: &str, rep: &str, limit: usize) -> Result<Option<String>, Oversize> {
    let mut out: Option<String> = None;
    let mut last = 0;
    for m in re.find_iter(hay) {
        let buf = out.get_or_insert_with(|| String::with_capacity(hay.len()));
        buf.push_str(&hay[last..m.start()]);
        buf.push_str(rep);
        last = m.end();
        if buf.len() > limit {
            return Err(Oversize);
        }
    }
    match out {
        None => Ok(None),
        Some(mut buf) => {
            buf.push_str(&hay[last..]);
            if buf.len() > limit { Err(Oversize) } else { Ok(Some(buf)) }
        }
    }
}

fn rules_digest(rules: &[CompiledRule]) -> String {
    let mut h = Sha256::new();
    for r in rules {
        for part in [r.name.as_str(), r.re.as_str(), r.replace.as_str()] {
            h.update(part.as_bytes());
            h.update(b"\x00");
        }
        h.update(b"\x01");
    }
    h.finalize()[..4].iter().map(|b| format!("{b:02x}")).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use regex::NoExpand;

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
    ];

    #[test]
    fn default_rules_rewrite_every_sample() {
        let rw = PromptRewriter::defaults();
        assert_eq!(rw.rules.len(), DEFAULT_RULES.len(), "内置规则必须全部编译通过");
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
        assert!(PromptRewriter::from_setting("[]").unwrap().rules.is_empty());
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
    fn bounded_replace_matches_regex_replace_all() {
        // 与 regex 自带 replace_all(NoExpand)逐字节一致,含空匹配、相邻匹配、多字节字符。
        let cases: &[(&str, &str, &str)] = &[
            (r"\b", "ab cd", "|"),
            (r"o", "foo boo", "0"),
            (r"x+", "xx-x-xxx", "Y"),
            (r"你", "你好你好", "您"),
            (r"zz", "no match here", "q"),
        ];
        for (pat, hay, rep) in cases {
            let re = Regex::new(pat).unwrap();
            let want = re.replace_all(hay, NoExpand(rep));
            let got = replace_bounded(&re, hay, rep, usize::MAX).ok().unwrap();
            match want {
                Cow::Borrowed(_) => assert!(got.is_none(), "{pat} on {hay}: 不应有改动"),
                Cow::Owned(w) => assert_eq!(got.as_deref(), Some(w.as_str()), "{pat} on {hay}"),
            }
        }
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
    fn bounded_replace_judges_final_length_not_prefix_projection() {
        // 审查用例:前面的短匹配先膨胀,后面一个长匹配把剩余原文大幅缩短,最终结果在上限内,不能误杀。
        let re = Regex::new("a|b+").unwrap();
        let rep = "x".repeat(1000);
        let hay = format!("{}{}", "a".repeat(70), "b".repeat(70_000));
        let limit = hay.len() + MAX_REWRITE_GROWTH_BYTES;
        let got = replace_bounded(&re, &hay, &rep, limit).ok().unwrap().unwrap();
        assert_eq!(got.len(), 71 * 1000);
        // 上限卡在最终长度上:刚好等于放行,少 1 字节就放弃
        assert!(replace_bounded(&re, &hay, &rep, 71 * 1000).ok().unwrap().is_some());
        assert!(replace_bounded(&re, &hay, &rep, 71 * 1000 - 1).is_err());
        // 尾部原文把结果推过上限也要拦
        let re2 = Regex::new("q").unwrap();
        assert!(replace_bounded(&re2, "qzzzz", "", 3).is_err());
        assert_eq!(replace_bounded(&re2, "qzzzz", "", 4).ok().unwrap().as_deref(), Some("zzzz"));
    }

    #[test]
    fn defaults_rev_is_stable() {
        let a = PromptRewriter::defaults();
        let b = PromptRewriter::defaults();
        assert!(Arc::ptr_eq(&a, &b), "进程内只编译一次");
        assert!(a.rev().starts_with("default-"));
    }
}
