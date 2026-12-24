//! 识别上游以**正文形态**发来的两类提示:「号被限制使用模型」与「分类器拒答原话」。
//!
//! 2026-12-03 实测:号因拒答过多被 Kiro 限制后,上游不再只走 `metadataEvent` 拒答,而是把
//! `Your access to this model is restricted. You can continue using other available models.
//! Contact support if you believe this is a mistake.` 当成**普通回答正文**流下来(输出约
//! 41~53 token,同号 opus-5-5 / opus-5 / haiku-4-5 都这样)。网关原样转发并计费,客户看到的
//! 是一句莫名其妙的「成功」回复,号也一直被派单。
//!
//! 2026-12-06 实测:普通分类器拒答也改成了这种形态 —— 先把拒答原话
//! `The selected model cannot continue this conversation. ...` 当正文流下来,再给
//! `metadataEvent{stopReason:CONTENT_FILTERED}`(不带 stopDetails / explanation)。网关以为
//! 「已经答了一段」,按 `stop_reason=refusal` 正常收尾,客户拿到 200 + 一句拒答话、照常计费。
//!
//! 做法:在号还没给出任何正文前(推理不算正文),扣住开头的文字;扣住的内容只要仍可能是上述
//! 某句提示的开头(或已经以它开头且很短)就继续扣,一旦对不上立刻原样放行。流结束时:
//! - 扣住的是限制提示 → 不下发,改报模型不可用(标记号+模型、换号);
//! - 扣住的是拒答原话且上游给了 CONTENT_FILTERED → 不下发,改报拒答错误(原话作说明);
//! - 其余情况原样放行。
//! 正常回答最多被延迟到第一段与提示对不上的那一刻(通常是第一个 chunk),不会改动任何内容。

/// 「号被限制使用此模型」提示开头(大小写严格匹配上游原文)。
pub const RESTRICTION_MARKERS: &[&str] = &[
    "Your access to this model is restricted",
    // 11-29 拒答说明里见过的说法;正文形态出现时同样按号被限制处理。
    "Your access to this model has been temporarily restricted",
];
/// 分类器拒答原话开头(12-06 正文形态)。
pub const REFUSAL_MARKERS: &[&str] = &["The selected model cannot continue this conversation"];
/// 扣住的上限:最长的提示全文约 240 字节,留余量;超过就肯定不是它。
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
        // 已经以完整的拒答原话开头:一直扣到流结束(不设上限)。正常回答不会以这句话开头;
        // 万一是,也只是推迟到收尾整段下发,不丢不改。输出总量受 max_tokens 约束。
        if starts_with_any(&self.buf, REFUSAL_MARKERS) {
            return None;
        }
        if self.buf.len() <= HOLD_MAX_BYTES && could_be_marker(&self.buf) {
            return None;
        }
        self.done = true;
        Some(std::mem::take(&mut self.buf))
    }

    /// 见到工具调用或要收尾:结束扣留,交出扣住的文字(可能为空)。
    pub fn release(&mut self) -> String {
        self.done = true;
        std::mem::take(&mut self.buf)
    }

    /// 见到推理:推理不是正文。还没扣住任何文字时**继续等**正文开头(拒答原话常跟在推理后面);
    /// 已扣住一部分文字时(正文已开始、又插进推理)结束扣留并交出。
    pub fn on_reasoning(&mut self) -> String {
        if self.done || self.buf.is_empty() {
            return String::new();
        }
        self.release()
    }

    /// 扣住的内容是否就是限制提示(收尾时判)。
    pub fn is_restriction(&self) -> bool {
        !self.done && starts_with_any(&self.buf, RESTRICTION_MARKERS)
    }

    /// 固定提示配合上游拒答事件，用于区分模型权限受限与普通回答正文。
    pub fn is_full_restriction_notice(&self) -> bool {
        self.is_restriction()
            && matches!(
                self.buf.trim(),
                "Your access to this model is restricted. You can continue using other available models. Contact support if you believe this is a mistake."
                    | "Your access to this model has been temporarily restricted due to excessive content refusals."
                    | "Your access to this model has been temporarily restricted due to too many content refusals."
            )
    }

    /// 扣住的内容若是分类器拒答原话(全句,或拒答信号到达时只到了一部分),返回它(去首尾空白);
    /// 否则 None。
    pub fn refusal_text(&self) -> Option<&str> {
        if self.done {
            return None;
        }
        let t = self.buf.trim();
        (!t.is_empty() && REFUSAL_MARKERS.iter().any(|m| t.starts_with(m) || m.starts_with(t))).then_some(t)
    }

    /// 扣住的原文(日志用,已截断)。
    pub fn held_preview(&self) -> String {
        self.buf.chars().take(200).collect()
    }
}

fn starts_with_any(buf: &str, markers: &[&str]) -> bool {
    let t = buf.trim_start();
    markers.iter().any(|m| t.starts_with(m))
}

fn could_be_marker(buf: &str) -> bool {
    let t = buf.trim_start();
    RESTRICTION_MARKERS.iter().chain(REFUSAL_MARKERS).any(|m| {
        if t.len() <= m.len() {
            m.starts_with(t)
        } else {
            t.starts_with(m)
        }
    })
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

    const REFUSAL: &str = "The selected model cannot continue this conversation. Please select a different model, or start a new conversation, or rewind the current conversation to an earlier point and try a different approach.";

    #[test]
    fn 拒答原话分片到达_全程扣住_收尾认出() {
        let mut h = OpeningHold::new();
        for chunk in ["The", " selected model", REFUSAL.split_at("The selected model".len()).1] {
            assert_eq!(h.push(chunk), None);
        }
        assert!(!h.is_restriction());
        assert_eq!(h.refusal_text(), Some(REFUSAL));
    }

    #[test]
    fn 拒答原话开头_不论多长都扣到收尾() {
        let mut h = OpeningHold::new();
        let huge = format!("{REFUSAL} {}", "y".repeat(50_000));
        assert_eq!(h.push(&huge), None);
        assert_eq!(h.push(" more"), None);
        assert!(h.refusal_text().is_some());
        // 没有拒答信号时收尾整段交出,不丢不改
        assert_eq!(h.release(), format!("{huge} more"));
        // 普通文字的上限不变
        let mut h = OpeningHold::new();
        let long = format!("{} {}", "Your access to this model is restricted.", "z".repeat(700));
        assert_eq!(h.push(&long).as_deref(), Some(long.as_str()));
    }

    #[test]
    fn 拒答原话只到一部分_也认得() {
        let mut h = OpeningHold::new();
        assert_eq!(h.push("The selected model can"), None);
        assert_eq!(h.refusal_text(), Some("The selected model can"));
    }

    #[test]
    fn 以the开头的正常回答_对不上时放行() {
        let mut h = OpeningHold::new();
        assert_eq!(h.push("The"), None);
        assert_eq!(h.push(" fix is ready.").as_deref(), Some("The fix is ready."));
        assert_eq!(h.refusal_text(), None);
    }

    #[test]
    fn 推理在前_继续等正文开头() {
        let mut h = OpeningHold::new();
        assert_eq!(h.on_reasoning(), "");
        assert_eq!(h.push(REFUSAL), None);
        assert_eq!(h.refusal_text(), Some(REFUSAL));
        // 正文已开始扣、又插进推理:结束扣留,交出已扣部分
        let mut h = OpeningHold::new();
        assert_eq!(h.push("The sel"), None);
        assert_eq!(h.on_reasoning(), "The sel");
        assert_eq!(h.push("x").as_deref(), Some("x"));
        assert_eq!(h.refusal_text(), None);
    }

    #[test]
    fn 限制提示第二种说法() {
        let mut h = OpeningHold::new();
        assert_eq!(h.push("Your access to this model has been temporarily restricted due to too many content refusals."), None);
        assert!(h.is_restriction());
        assert_eq!(h.refusal_text(), None);
    }
}
