//! 块1a:system 净化升级 —— 精确 billing strip + model identity 规范化。
//!
//! 🟢 借鉴 static_flow `converter/{identity,system,normalize}.rs`,但**保留我方既有优势**:
//! - top-level `system` 字段仍折叠进 history[0](我方稳定 conversationId 依赖此口径,不动)。
//! - conversationId 锚点继续走 [`super::session::normalized_client_system`](pre-routing),
//!   本模块的路由/identity 规范化**不参与**身份哈希,保证 conversationId 跨轮稳定、零迁移。
//!
//! 本模块只做一件事:billing strip 收窄到真正的 CC 滚动指纹行(误伤更小)。
//!
//! messages 数组里 `role=="system"` / `developer` 消息的分流已搬到按客户端翻译的
//! [`super::clients`](`clients/steps.rs`)。

pub(super) use gw_core::clients::{CLAUDE_AGENT_SDK_IDENTITY_LINE, CLAUDE_CODE_CLI_IDENTITY_LINE};

/// 删除 system 文本里的 CC 滚动 billing 指纹行(保留其余内容与换行结构)。
///
/// **实现已上收到 [`gw_core::normalize`]**,本函数是薄委托:cursor 通道也需要同一道处理
/// (它此前没有,后果是会话键每请求都变 —— 见 `gw-cursor` 的 `extract_system`),
/// 两边各留一份必然漂移。行为逐字节不变,本模块的既有测试原样守住。
pub(super) fn strip_rolling_fingerprints(s: &str) -> String {
    gw_core::normalize::strip_rolling_fingerprints(s)
}

// === model identity 规范化 ===

#[cfg(test)]
mod tests {
    use super::*;

    // === billing 指纹剥离(放宽判据后的回归保护) ===

    /// 当前已知格式的 billing 指纹行必须被剥,正文保留(回归保护)。
    #[test]
    fn strips_current_billing_fingerprint_line() {
        let sys = "x-anthropic-billing-header: cc_version=2.1.63.a43; cc_entrypoint=cli; cch=ea527;\n\
                   You are Claude Code, Anthropic's official CLI for Claude.\n";
        let out = strip_rolling_fingerprints(sys);
        assert!(!out.contains("cch="), "当前格式 billing 行应被剥");
        assert!(out.contains("You are Claude Code"), "billing 行之后的正文应保留");
    }

    /// CC 版本漂移:billing 头改了字段名/结构(不含 cc_version/cc_entrypoint/cch)也必须被剥,
    /// 否则每请求变化的随机量重新泄进前缀、上游 prefix cache 再次归零。
    /// 旧收窄判据(要求含 cc_* 字段)在此 case 会漏 —— 本测试锁死放宽后的行为。
    #[test]
    fn strips_billing_header_with_drifted_fields() {
        let sys = "x-anthropic-billing-header: ccv=2.2.0; entry=cli; h=abcde;\nrest of system\n";
        let out = strip_rolling_fingerprints(sys);
        assert!(
            !out.contains("x-anthropic-billing-header:"),
            "字段漂移的 billing 行也应被剥(否则随机量泄漏)"
        );
        assert!(out.contains("rest of system"), "正文应保留");
    }

    /// 不误伤:仅碰巧含 `x-anthropic` 但非 `x-anthropic-billing-header:` 前缀的用户正文行保留。
    #[test]
    fn preserves_non_billing_anthropic_lines() {
        let sys = "see header x-anthropic-foo: bar\nx-anthropic-version: 1\n";
        let out = strip_rolling_fingerprints(sys);
        assert_eq!(out, sys, "非 billing-header 前缀行不应被动(零误伤)");
    }

    /// 判据对大小写与前导空白不敏感;普通正文行不命中。
    ///
    /// 实现已上收到 `gw_core::normalize`,这里改为断言**经委托后的公开行为** ——
    /// 委托若被换成别的实现(或漂移),这条仍然会响。
    #[test]
    fn billing_match_is_case_and_indent_insensitive() {
        assert_eq!(strip_rolling_fingerprints("  X-Anthropic-Billing-Header: cch=1;\n"), "");
        assert_eq!(strip_rolling_fingerprints("x-anthropic-billing-header:\n"), "");
        assert_eq!(strip_rolling_fingerprints("hello world\n"), "hello world\n");
    }
}
