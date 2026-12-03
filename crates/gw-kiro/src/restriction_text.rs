//! 识别「号被限制使用模型」的**正文形态**提示。
//!
//! 2026-12-03 实测:号因拒答过多被 Kiro 限制后,上游不再只走 `metadataEvent` 拒答,而是把
//! `Your access to this model is restricted. You can continue using other available models.
//! Contact support if you believe this is a mistake.` 当成**普通回答正文**流下来(输出约
//! 41~53 token,同号 opus-5-5 / opus-5 / haiku-4-5 都这样)。网关原样转发并计费,客户看到的
//! 是一句莫名其妙的「成功」回复,号也一直被派单。
//!
//! 做法:在号还没给出任何正文前,扣住开头的文字;扣住的内容只要仍可能是这句提示的开头
//! (或已经以它开头且很短)就继续扣,一旦对不上立刻原样放行。流结束时若扣住的就是这句
//! 提示 → 不下发,改报模型不可用(标记号+模型、换号)。正常回答最多被延迟到第一段与提示
//! 对不上的那一刻(通常是第一个 chunk),不会改动任何内容。

/// 提示开头(大小写严格匹配上游原文)。
pub const RESTRICTION_MARKER: &str = "Your access to this model is restricted";
/// 扣住的上限:提示全文约 140 字节,留余量;超过就肯定不是它。
const HOLD_MAX_BYTES: usize = 600;

/// 开头文字扣留器。
#[derive(Debug, Default)]
pub struct OpeningHold {
    buf: String,
    /// true = 已结束扣留(放行过 / 见过别的内容),之后的文字直接透传。
    done: bool,
}

impl OpeningHold {
    pub fn new() -> Self {
        Self::default()
    }

    /// 收到一段正文。返回 `Some(要下发的文字)`(可能含之前扣住的部分),`None` = 继续扣。
    pub fn push(&mut self, text: &str) -> Option<String> {
        if self.done {
            return Some(text.to_owned());
        }
        self.buf.push_str(text);
        if self.buf.len() <= HOLD_MAX_BYTES && could_be_restriction(&self.buf) {
            return None;
        }
        self.done = true;
        Some(std::mem::take(&mut self.buf))
    }

    /// 见到非正文内容(推理/工具调用)或要收尾:结束扣留,交出扣住的文字(可能为空)。
    pub fn release(&mut self) -> String {
        self.done = true;
        std::mem::take(&mut self.buf)
    }

    /// 扣住的内容是否就是限制提示(收尾时判)。
    pub fn is_restriction(&self) -> bool {
        !self.done && self.buf.trim_start().starts_with(RESTRICTION_MARKER)
    }

    /// 扣住的原文(日志用,已截断)。
    pub fn held_preview(&self) -> String {
        self.buf.chars().take(200).collect()
    }
}

fn could_be_restriction(buf: &str) -> bool {
    let t = buf.trim_start();
    if t.len() <= RESTRICTION_MARKER.len() {
        RESTRICTION_MARKER.starts_with(t)
    } else {
        t.starts_with(RESTRICTION_MARKER)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const FULL: &str = "Your access to this model is restricted. You can continue using other available models. Contact support if you believe this is a mistake.";

    #[test]
    fn 整句分片到达_全程扣住_收尾判中() {
        let mut h = OpeningHold::new();
        for chunk in ["Your", " access to this", " model is restricted.", " You can continue using other available models.", " Contact support if you believe this is a mistake."] {
            assert_eq!(h.push(chunk), None);
        }
        assert!(h.is_restriction());
    }

    #[test]
    fn 整句一次到达() {
        let mut h = OpeningHold::new();
        assert_eq!(h.push(FULL), None);
        assert!(h.is_restriction());
    }

    #[test]
    fn 正常回答第一段就放行_内容不变() {
        let mut h = OpeningHold::new();
        assert_eq!(h.push("Hello").as_deref(), Some("Hello"));
        assert_eq!(h.push(" world").as_deref(), Some(" world"));
        assert!(!h.is_restriction());
    }

    #[test]
    fn 以同样单词开头的正常回答_对不上时连同扣住部分一起放行() {
        let mut h = OpeningHold::new();
        assert_eq!(h.push("Your"), None);
        assert_eq!(h.push(" code looks fine").as_deref(), Some("Your code looks fine"));
        assert_eq!(h.push(".").as_deref(), Some("."));
        assert!(!h.is_restriction());
    }

    #[test]
    fn 以提示开头但后面很长_超上限放行() {
        let mut h = OpeningHold::new();
        let long = format!("{FULL} {}", "x".repeat(700));
        assert_eq!(h.push(&long).as_deref(), Some(long.as_str()));
        assert!(!h.is_restriction());
    }

    #[test]
    fn 先有推理或工具_结束扣留() {
        let mut h = OpeningHold::new();
        assert_eq!(h.push("Your acc"), None);
        assert_eq!(h.release(), "Your acc");
        assert_eq!(h.push("ess").as_deref(), Some("ess"));
        assert!(!h.is_restriction());
    }

    #[test]
    fn 开头空白不影响判定() {
        let mut h = OpeningHold::new();
        assert_eq!(h.push("\n "), None);
        assert_eq!(h.push(FULL), None);
        assert!(h.is_restriction());
    }
}
