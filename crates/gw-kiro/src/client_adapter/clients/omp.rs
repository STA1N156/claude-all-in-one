//! omp(oh-my-pi,pi 的分支)的翻译器。
//!
//! omp 和别家有三点不同,决定了这里的写法:
//! - 系统提示放在 top-level system(不是 pi 的 developer 形态),开头是它自己的模板
//!   (判据在公共链 `ClientKind::Omp`);
//! - 几乎每个工具都带一个必填的意图参数 `i`,Kiro 原生工具没有对应字段。直接映射到原生工具会在
//!   回程丢掉它、客户端校验不过,所以 omp 的工具**全部**走延迟资源、参数原样往返(方言一个都不认);
//! - 工具定义不带描述,用法、skill 清单、MCP 调用方式全写在系统提示里,而且用的是它自己的工具名。
//!   所以延迟资源的名字直接用客户端工具名,模型才能把系统提示里的说明和资源对上;
//!   描述为空时补一句指向系统提示的说明。

use gw_core::clients::{ClientKind, ClientSignals};
use gw_core::prompt_rewrite::StaticRule;

use super::{sig, AdapterClient, Capability, ClientTranslator, Signature};
use crate::anthropic_types::MessagesRequest;

pub(crate) struct Omp;

impl ClientTranslator for Omp {
    fn client(&self) -> AdapterClient {
        AdapterClient::Omp
    }

    fn name(&self) -> &'static str {
        "omp"
    }

    fn tool_signatures(&self) -> &'static [&'static [Signature]] {
        SIGNATURES
    }

    /// 一个都不直接映射:见模块文档(必填的 `i` 在原生工具里没有位置)。
    fn dialect(&self, _tool_name: &str) -> Option<Capability> {
        None
    }

    fn direct_tool_priority(&self) -> &'static [&'static str] {
        &[]
    }

    fn system_rules(&self) -> Option<(&'static [StaticRule], &'static str)> {
        Some((OMP_RULES, "omp"))
    }

    fn deferred_tool_name(&self, tool_name: &str) -> Option<String> {
        is_plain_tool_name(tool_name).then(|| tool_name.to_string())
    }

    fn fallback_tool_description(&self, tool_name: &str) -> Option<String> {
        Some(format!(
            "Client tool `{tool_name}`. Its usage is documented in the client instructions."
        ))
    }
}

/// omp 专属的 system 清理规则:只去掉开头的自我介绍。正文里的 `.omp/` 路径、`omp` 命令是功能性
/// 引用,去掉会让模型找不到配置和 skill,不动。
const OMP_RULES: &[StaticRule] = &[(
    "omp_identity",
    r"(?m)^You are omp['’]s trusted coding assistant\.?(?:[ \t]+|\n|$)",
    "",
)];

/// 识别链上的一环:公共链的 omp 判据(system 以它的主模板 / 压缩摘要模板 / 起标题模板开头)。
pub(super) fn ring(_req: &MessagesRequest, signals: &ClientSignals) -> bool {
    gw_core::clients::matches(ClientKind::Omp, signals)
}

/// 延迟资源名直接用客户端工具名的前提:小写字母开头,只含小写字母、数字、下划线,不超过 48 个字符。
/// 不满足的(用户自己接的怪名字工具)退回公共规则的哈希名。
fn is_plain_tool_name(name: &str) -> bool {
    const MAX_LEN: usize = 48;
    let mut chars = name.chars();
    chars.next().is_some_and(|first| first.is_ascii_lowercase())
        && name.len() <= MAX_LEN
        && chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_')
}

/// 工具形状签名(2026-12-21 线上 35/35 条一致的 12 个内置工具里的 11 个)。
/// 用户关掉意图参数 `i` 时,参数不少于 5 个的那几项仍过 0.8 的相似度线,够强签名的数。
static SIGNATURES: &[&[Signature]] = &[&[
    sig(
        "bash",
        &["async", "command", "cwd", "i", "name", "notify", "pty", "ready", "timeout"],
    ),
    sig("grep", &["case", "gitignore", "i", "path", "pattern", "skip"]),
    sig("glob", &["gitignore", "hidden", "i", "limit", "path"]),
    sig("todo", &["i", "items", "list", "op", "phase", "task"]),
    sig(
        "web_search",
        &["i", "limit", "max_tokens", "num_search_results", "query", "recency", "temperature"],
    ),
    sig("eval", &["code", "language", "reset", "timeout", "title"]),
    sig("write", &["content", "i", "path"]),
    sig("task", &["context", "i", "tasks"]),
    sig("read", &["i", "path"]),
    sig("edit", &["i", "input"]),
    sig("ask", &["html", "i"]),
    // `wait` 只有一个参数 `i`,证据太弱(用户关掉 `i` 后更是空参数),不放进签名。
]];

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn 延迟资源名只接受朴素的工具名() {
        for name in ["read", "bash", "web_search", "eval", "a1_b2"] {
            assert_eq!(Omp.deferred_tool_name(name).as_deref(), Some(name));
        }
        for name in ["", "Read", "1st", "my-tool", "a b", "工具", &"x".repeat(49)] {
            assert_eq!(Omp.deferred_tool_name(name), None, "{name}");
        }
    }

    #[test]
    fn 身份句只去开头那一句_正文里的omp引用保留() {
        let (rules, tag) = Omp.system_rules().expect("omp 有专属规则");
        assert_eq!(tag, "omp");
        let set = gw_core::prompt_rewrite::RuleSet::from_static(rules, tag, "test").expect("规则可编译");
        let system = "You are omp's trusted coding assistant.\n\n# Engineering\nSkills live under ~/.omp/skills; run `omp --help`.";
        let cleaned = set.rewrite(system).text;
        assert!(cleaned.starts_with("\n# Engineering"), "{cleaned}");
        assert!(cleaned.contains("~/.omp/skills") && cleaned.contains("`omp --help`"));
    }
}
