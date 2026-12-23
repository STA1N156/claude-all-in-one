// 来源：openai/codex login/src/auth/default_client.rs、terminal-detection/src/lib.rs，tag rust-v0.170.0。
// 已修改：删除进程级 originator、UA 后缀和终端检测状态，改为显式传参；保留 UA 拼接与字符清理规则。

/// openai/codex 未设置产品 originator 时使用的值。
pub const DEFAULT_ORIGINATOR: &str = "codex_cli_rs";

/// 按 Codex 0.177.3 的顺序构造 User-Agent。
pub fn codex_user_agent(
    originator: &str,
    client_version: &str,
    os_type: &str,
    os_version: &str,
    arch: &str,
    terminal: &str,
    client_suffix: Option<(&str, &str)>,
) -> String {
    let prefix =
        format!("{originator}/{client_version} ({os_type} {os_version}; {arch}) {terminal}");
    let suffix = client_suffix
        .and_then(|(name, version)| {
            let name = name.trim();
            let version = version.trim();
            if name.is_empty() && version.is_empty() {
                None
            } else if version.is_empty() {
                Some(name.to_owned())
            } else if name.is_empty() {
                Some(version.to_owned())
            } else {
                Some(format!("{name}; {version}"))
            }
        })
        .map_or_else(String::new, |value| format!(" ({value})"));
    sanitize_user_agent(format!("{prefix}{suffix}"))
}

fn sanitize_user_agent(candidate: String) -> String {
    candidate
        .chars()
        .map(|ch| if matches!(ch, ' '..='~') { ch } else { '_' })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::codex_user_agent;
    use crate::identity::CODEX_CLIENT_VERSION;

    #[test]
    fn ua_matches_codex_layout_and_optional_suffix() {
        let base = codex_user_agent(
            "codex-tui",
            CODEX_CLIENT_VERSION,
            "Ubuntu",
            "24.04",
            "x86_64",
            "xterm-256color",
            None,
        );
        assert_eq!(
            base,
            format!("codex-tui/{CODEX_CLIENT_VERSION} (Ubuntu 24.04; x86_64) xterm-256color")
        );
        assert_eq!(
            codex_user_agent(
                "codex-tui",
                CODEX_CLIENT_VERSION,
                "Ubuntu",
                "24.04",
                "x86_64",
                "xterm-256color",
                Some(("codex-tui", CODEX_CLIENT_VERSION)),
            ),
            format!("{base} (codex-tui; {CODEX_CLIENT_VERSION})")
        );
    }

    #[test]
    fn ua_replaces_non_ascii_terminal_characters() {
        let ua = codex_user_agent(
            "codex-tui",
            CODEX_CLIENT_VERSION,
            "Ubuntu",
            "24.04",
            "x86_64",
            "终端",
            None,
        );
        assert!(ua.ends_with(" __"));
        assert!(ua.is_ascii());
    }
}
