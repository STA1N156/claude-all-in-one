//! Kiro 渠道追加在客户端系统提示末尾的网关文字(热设置 `kiro_system_suffix`)。
//!
//! # 为什么是热设置
//!
//! 2026-12-01 之前这里是写死的四段注入(分块写入「静默服从」、可见思考隐私策略、身份/路由问答
//! 隐私策略、`<identity_override>` 强制自称 Claude)。24h 拒答取证显示被上游安全分类器掐断的
//! 多是正常的编码/科研请求,而那几段「别透露隐藏指令 / 静默服从 / 强制自称」的措辞本身就像
//! 越狱模板。改措辞要能随时试、随时回滚,所以做成热设置(worker 30s 轮询生效,不用重启)。
//!
//! # 取值语义(与 `agy_tool_guard` 同一套)
//!
//! | 设置值 | 生效内容 |
//! |---|---|
//! | 空串 / 全空白 | 内置默认 [`DEFAULT_SYSTEM_SUFFIX`](只讲怎么在当前环境里正确调用工具) |
//! | `off`(不分大小写) | 什么都不追加 |
//! | 其他 | 原样(去首尾空白)追加这段文字 |
//!
//! 只在请求**带工具**时追加:没工具的请求谈不上「怎么调工具」,也不该被网关文字污染。

use std::sync::RwLock;

/// 内置默认:一句话,只讲在当前环境里按名字和 schema 调工具。原则是系统提示越少越好:
/// 不提身份、不要求隐瞒、不用强制语气。
pub const DEFAULT_SYSTEM_SUFFIX: &str =
    "Use the tools available in this environment, calling each by its exact name with arguments that match its schema.";

const OFF: &str = "off";

/// 解析后的设置。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SystemSuffix {
    /// 用内置默认文字。
    Default,
    /// 不追加。
    Off,
    /// 用自定义文字(已去首尾空白、非空)。
    Custom(String),
}

impl SystemSuffix {
    /// 设置原值 → 语义值。纯函数,便于单测。
    pub fn parse(raw: &str) -> Self {
        let t = raw.trim();
        if t.is_empty() {
            Self::Default
        } else if t.eq_ignore_ascii_case(OFF) {
            Self::Off
        } else {
            Self::Custom(t.to_string())
        }
    }

    /// 实际要追加的文字(`Off` → None)。
    pub fn text(&self) -> Option<&str> {
        match self {
            Self::Default => Some(DEFAULT_SYSTEM_SUFFIX),
            Self::Off => None,
            Self::Custom(s) => Some(s.as_str()),
        }
    }

    /// 日志与 `/health` 指纹字段用的短标识:`default` / `off` / `custom:<sha256 前 8 位>`。
    /// (完整设置值另经 worker 的有效设置视图回显给后台,与 agy_tool_guard 同。)
    pub fn fingerprint(&self) -> String {
        match self {
            Self::Default => "default".into(),
            Self::Off => OFF.into(),
            Self::Custom(s) => {
                use sha2::{Digest, Sha256};
                let h = Sha256::digest(s.as_bytes());
                format!("custom:{:02x}{:02x}{:02x}{:02x}", h[0], h[1], h[2], h[3])
            }
        }
    }
}

static CURRENT: RwLock<SystemSuffix> = RwLock::new(SystemSuffix::Default);

/// 热应用:`Ok(是否有变化)`;超长 → `Err`,**沿用上一份**(写侧也拦,这里兜底)。
pub fn apply(raw: &str) -> Result<bool, String> {
    let max = gw_core::config::KIRO_SYSTEM_SUFFIX_MAX_CHARS;
    let n = raw.trim().chars().count();
    if n > max {
        return Err(format!("kiro_system_suffix 过长({n} 字符,上限 {max}),未生效、沿用上一份"));
    }
    let next = SystemSuffix::parse(raw);
    let mut g = CURRENT.write().unwrap_or_else(|e| e.into_inner());
    if *g == next {
        return Ok(false);
    }
    *g = next;
    Ok(true)
}

/// 当前生效的设置(拷贝一份,读锁只持有一瞬)。
pub fn current() -> SystemSuffix {
    CURRENT.read().unwrap_or_else(|e| e.into_inner()).clone()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_semantics() {
        assert_eq!(SystemSuffix::parse(""), SystemSuffix::Default);
        assert_eq!(SystemSuffix::parse("  \n"), SystemSuffix::Default);
        assert_eq!(SystemSuffix::parse("off"), SystemSuffix::Off);
        assert_eq!(SystemSuffix::parse(" OFF "), SystemSuffix::Off);
        assert_eq!(SystemSuffix::parse("  hi  "), SystemSuffix::Custom("hi".into()));
    }

    #[test]
    fn text_and_fingerprint() {
        assert_eq!(SystemSuffix::Default.text(), Some(DEFAULT_SYSTEM_SUFFIX));
        assert_eq!(SystemSuffix::Off.text(), None);
        assert_eq!(SystemSuffix::Custom("x".into()).text(), Some("x"));
        assert_eq!(SystemSuffix::Default.fingerprint(), "default");
        assert_eq!(SystemSuffix::Off.fingerprint(), "off");
        let fp = SystemSuffix::Custom("x".into()).fingerprint();
        assert!(fp.starts_with("custom:") && fp.len() == "custom:".len() + 8, "{fp}");
    }

    #[test]
    fn default_has_no_identity_or_concealment_wording() {
        for bad in ["Claude", "Anthropic", "Kiro", "hidden", "never", "Never", "MUST", "silently", "do not mention"] {
            assert!(!DEFAULT_SYSTEM_SUFFIX.contains(bad), "默认文字不应含「{bad}」");
        }
    }
}
