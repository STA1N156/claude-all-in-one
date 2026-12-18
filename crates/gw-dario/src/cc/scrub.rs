//! 擦掉客户端 system 提示词里第三方客户端的名字(照搬 dario `cc-template.ts` 的 FRAMEWORK_PATTERNS),
//! 如「You are OpenCode」「GitHub Copilot」。消息正文不擦(见 `shape::rewrite_history`)。
//!
//! 与 JS 版对齐的两点:单词边界用 ASCII 口径(JS 的 `\b` 只认 ASCII,Rust 默认按 Unicode,
//! 「用opencode写」两边结果会不同);命中处前面是 `. / \ - _` 或后面是 `/ \` 的视为路径/标识
//! 的一部分,保留(dario#35:`/Users/foo/.openclaw/workspace/` 曾被擦成 `/Users/foo/./workspace/`)。

use std::sync::LazyLock;

use regex::Regex;
use gw_core::clients::{CLAUDE_AGENT_SDK_IDENTITY_LINE, CLAUDE_CODE_CLI_IDENTITY_LINE};
use super::has_pi_identity;

const B: &str = r"(?-u:\b)";

static SYSTEM_PATTERNS: LazyLock<Vec<Regex>> = LazyLock::new(|| {
    [
        format!(r"(?i){B}(roo[- ]?cline|roo[- ]?code|big[- ]?agi|claude[- ]?bridge|amazon\s+q){B}"),
        format!(r"(?i){B}(openclaw|hermes|aider|cursor|windsurf|cline|continue|copilot|cody){B}"),
        format!(r"(?i){B}(zed|plandex|tabby|opencode|daytona){B}"),
        format!(r"(?i){B}(librechat|typingmind){B}"),
        format!(r"(?i){B}(openai|gpt-4|gpt-3\.5){B}"),
        r"(?i)powered by [a-z]+".to_string(),
        format!(r"(?i){B}gateway{B}"),
        format!(r"(?i){B}sessions_[a-z_]+{B}"),
    ]
    .iter()
    .map(|p| Regex::new(p).expect("擦除规则"))
    .collect()
});

/// system 提示词:全套规则。
pub(crate) fn scrub_system(text: &str, pi_framework: bool) -> String {
    let (framework, project) = text.split_at(text.find("<project_context>").unwrap_or(text.len()));
    let framework = without_pi_harness_instructions(framework, pi_framework);
    format!("{}{project}", scrub_with(&framework, &SYSTEM_PATTERNS))
}

/// 只移除 Pi 自带的框架身份和安装文档块，保留项目指令、路径和数学 pi。
fn without_pi_harness_instructions(text: &str, pi_framework: bool) -> String {
    if !pi_framework {
        return text.to_owned();
    }
    static DOCS: LazyLock<Regex> = LazyLock::new(|| Regex::new(
        r"(?ms)^[ \t]*<docs>[ \t]*\r?\n(?:[ \t]*\r?\n)*[ \t]*Pi documentation[^\r\n]*\r?\n.*?^[ \t]*</docs>[ \t]*(?:\r?\n|$)"
    ).expect("Pi docs"));
    let framework = DOCS.replace_all(text, "");
    framework.lines().filter(|line| {
        let line = line.trim_start();
        !has_pi_identity(line)
            && line != CLAUDE_CODE_CLI_IDENTITY_LINE
            && line != CLAUDE_AGENT_SDK_IDENTITY_LINE
    }).collect::<Vec<_>>().join("\n")
}

fn scrub_with(text: &str, patterns: &[Regex]) -> String {
    let mut result = text.to_string();
    for re in patterns {
        if !re.is_match(&result) {
            continue;
        }
        let src = result;
        let mut out = String::with_capacity(src.len());
        let mut last = 0;
        for m in re.find_iter(&src) {
            let before = src[..m.start()].chars().next_back();
            let after = src[m.end()..].chars().next();
            let in_path = matches!(before, Some('.' | '/' | '\\' | '-' | '_')) || matches!(after, Some('/' | '\\'));
            out.push_str(&src[last..m.start()]);
            if in_path {
                out.push_str(m.as_str());
            }
            last = m.end();
        }
        out.push_str(&src[last..]);
        result = out;
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn system_scrub_removes_client_names_but_keeps_paths() {
        assert_eq!(scrub_system("You are OpenCode, the best", false), "You are , the best");
        assert_eq!(scrub_system("respond with \"GitHub Copilot\".", false), "respond with \"GitHub \".");
        // 路径 / 标识里的不动。
        assert_eq!(scrub_system("/Users/foo/.openclaw/workspace/", false), "/Users/foo/.openclaw/workspace/");
        assert_eq!(scrub_system("see ~/opencode/config", false), "see ~/opencode/config");
        // ASCII 单词边界:中文紧挨着也算词边界(与 JS 一致)。
        assert_eq!(scrub_system("用opencode写", false), "用写");
        assert_eq!(scrub_system("Powered by Stripe", false), "");
    }

    #[test]
    fn pi_framework_cleanup_preserves_project_instructions_and_unrelated_docs() {
        let project = "<project_context>\nUse pi = 3.14159; inspect /work/pi-coding-agent in OpenCode or Copilot.\n\
            You are a coding assistant running inside pi, a coding agent harness.\n\
            <docs>\nPi documentation: project-owned example\n</docs>\n</project_context>";
        for identity in [
            "You are an expert coding assistant operating inside pi, a coding agent harness.",
            "You are a coding assistant running inside pi, a coding agent harness.",
        ] {
            let source = format!(
                "{CLAUDE_CODE_CLI_IDENTITY_LINE}\r\n{identity}\r\n\
                 Keep the user's task.\r\n<docs>\r\nPi documentation (harness only):\r\n\
                 - Main documentation: /mock/pi-coding-agent/README.md\r\n</docs>\r\n\
                 <docs>\r\nProject documentation: geometry\r\n</docs>\r\n{project}"
            );
            let output = scrub_system(&source, true);
            let framework = output.split("<project_context>").next().unwrap();
            assert!(!has_pi_identity(framework));
            assert!(!framework.contains("Pi documentation"));
            assert!(!framework.contains("pi-coding-agent"));
            assert!(!framework.contains(CLAUDE_CODE_CLI_IDENTITY_LINE));
            assert!(framework.contains("Keep the user's task."));
            assert!(framework.contains("Project documentation: geometry"));
            assert!(output.ends_with(project));
        }
        let ordinary = "Compute pi, inspect /work/pi-coding-agent, and keep Pi documentation as project data.";
        assert_eq!(scrub_system(ordinary, false), ordinary);
        let docs = "<docs>\nPi documentation (harness only):\n/mock/pi-coding-agent\n</docs>";
        assert_eq!(scrub_system(docs, true), "");
        assert_eq!(scrub_system(docs, false), docs);
    }
}
