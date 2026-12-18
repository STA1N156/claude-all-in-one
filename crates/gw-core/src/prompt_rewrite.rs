//! 客户端系统提示「身份句」改写引擎(通用层,agy 与 kiro 共用)。
//!
//! 由 `gw-agy/src/prompt_rewrite.rs` 上收而来(2026-12-17):引擎逐字节照搬,规则表各线路自带。
//! - agy:热设置 `agy_prompt_rewrites` + 内置默认规则(见 gw-agy);
//! - kiro:内置默认规则(见 gw-kiro `converter::identity_rewrite`),只在 `kiro_ide` 布局下生效。
//!
//! 缓存要求(用户硬性要求):改写是纯函数 f(文本, 规则表),规则按顺序执行、替换串是字面量
//! (原样拼接,不展开 `$1`),不看时间/随机数/账号;各线路默认规则的替换结果不会再被任何规则命中(幂等)。
//! rev 指纹算法与上收前完全一致(`{tag}-{sha8}`),agy 的热设置指纹不因上收而变。

use std::borrow::Cow;

use regex::Regex;
use sha2::{Digest, Sha256};

use crate::config::agy_prompt::{compile_pattern, PromptRewriteRule};

/// 内置规则写法:`(名字, 正则, 字面替换)`。
pub type StaticRule = (&'static str, &'static str, &'static str);

struct CompiledRule {
    name: String,
    re: Regex,
    replace: String,
}

/// 编译好的规则表(不可变;热更新时整体换一个新的)。
pub struct RuleSet {
    rules: Vec<CompiledRule>,
    rev: String,
    /// 线路名,只用于日志(`agy` / `kiro`)。
    channel: &'static str,
}

/// 一次改写的结果。
pub struct Rewritten<'a> {
    pub text: Cow<'a, str>,
    /// 命中的规则名(按执行顺序),只用于日志。
    pub hits: Vec<String>,
}

impl RuleSet {
    /// 空规则表(改写关闭),rev = `{tag}-off`。
    pub fn empty(tag: &str, channel: &'static str) -> Self {
        Self { rules: Vec::new(), rev: format!("{tag}-off"), channel }
    }

    /// 编译规则(停用的跳过)。全部停用 / 空表 = [`Self::empty`]。任一条编译失败整体报错。
    pub fn compile(rules: &[PromptRewriteRule], tag: &str, channel: &'static str) -> Result<Self, String> {
        let compiled = rules
            .iter()
            .filter(|r| r.enabled)
            .map(|r| {
                compile_pattern(&r.pattern)
                    .map(|re| CompiledRule { name: r.name.trim().to_string(), re, replace: r.replace.clone() })
                    .map_err(|e| format!("规则 `{}`: {e}", r.name.trim()))
            })
            .collect::<Result<Vec<_>, _>>()?;
        if compiled.is_empty() {
            return Ok(Self::empty(tag, channel));
        }
        let rev = format!("{tag}-{}", rules_digest(&compiled));
        Ok(Self { rules: compiled, rev, channel })
    }

    /// 由内置常量表编译。
    pub fn from_static(rules: &[StaticRule], tag: &str, channel: &'static str) -> Result<Self, String> {
        let rules: Vec<PromptRewriteRule> = rules
            .iter()
            .map(|(name, pattern, replace)| PromptRewriteRule {
                name: (*name).to_string(),
                pattern: (*pattern).to_string(),
                replace: (*replace).to_string(),
                enabled: true,
            })
            .collect();
        Self::compile(&rules, tag, channel)
    }

    /// 规则表指纹(admin 设置面用来确认 worker 已热应用)。
    pub fn rev(&self) -> &str {
        &self.rev
    }

    /// 生效规则条数。
    pub fn len(&self) -> usize {
        self.rules.len()
    }

    pub fn is_empty(&self) -> bool {
        self.rules.is_empty()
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
                        channel = self.channel,
                        rule = %rule.name,
                        rev = %self.rev,
                        input_len = text.len(),
                        "{} 提示词改写结果超出长度上限,本次整段原样发送",
                        self.channel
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
pub const MAX_REWRITE_GROWTH_BYTES: usize = 64 * 1024;

/// 改写结果超出长度上限。
#[derive(Debug)]
pub struct Oversize;

/// 与 `Regex::replace_all(hay, NoExpand(rep))` 结果逐字节相同(同样逐个 `find_iter` 匹配拼接),
/// 但边拼边检查长度:最终结果超过 `limit` 才放弃 —— 已拼部分本身超限时最终结果必然超限,
/// 立即停;不拿「已拼部分 + 剩余原文」预判,因为后面的匹配可能把剩余原文缩短(审查指出的误杀)。
/// 已拼部分最多比 `limit` 多一段原文加一个替换串,`String` 扩容后内存约在上限两倍以内。
/// 没有匹配时返回 `Ok(None)`(调用方零拷贝沿用原文)。
pub fn replace_bounded(re: &Regex, hay: &str, rep: &str, limit: usize) -> Result<Option<String>, Oversize> {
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
    fn empty_and_disabled_rules_yield_off_rev() {
        let off = RuleSet::compile(&[], "custom", "test").unwrap();
        assert_eq!(off.rev(), "custom-off");
        assert!(off.is_empty());
        let disabled = vec![PromptRewriteRule {
            name: "a".into(),
            pattern: "x".into(),
            replace: "y".into(),
            enabled: false,
        }];
        assert_eq!(RuleSet::compile(&disabled, "custom", "test").unwrap().rev(), "custom-off");
    }

    #[test]
    fn from_static_compiles_and_rewrites() {
        let rs = RuleSet::from_static(&[("a", "Foo", "Bar")], "default", "test").unwrap();
        assert_eq!(rs.len(), 1);
        assert!(rs.rev().starts_with("default-"));
        let out = rs.rewrite("Foo!");
        assert_eq!(out.text, "Bar!");
        assert_eq!(out.hits, vec!["a".to_string()]);
    }
}
