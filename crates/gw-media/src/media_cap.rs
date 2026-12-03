//! 单请求图片 + 文档总数封顶:超上限时从**最老的历史**开始按步长剔除,原位留一句说明。
//!
//! ## 为什么
//!
//! 截图型会话(Claude Code 读截图、浏览器自动化每步截图)每轮把整段历史连同全部图片重发,
//! 图越攒越多。2026-11-11 cursor 线生产:3.5 小时里单请求最多 119 张图、100 张以上 54 次;
//! 图越多越慢、越容易卡死(按图片数分桶,0 张失败 7.5%、6~20 张 13.1%、51~100 张 25%;
//! 耗时中位 4.5s → 16.5s),自造历史重建时整段图片要再交一遍(见过 22MB 的历史)。
//! kiro 上游更是硬限 100 个(超了每轮 400,见 gw-kiro `converter::media_limits`)。
//!
//! ## 做法(与 kiro 的 `enforce_request_media_count` 同一套口径)
//!
//! - 计数 = 全部消息里的 `image` / `document` 块,含 `tool_result.content` 里内嵌的。
//! - **当轮不动**(最后一条 user 消息起:当轮用户输入 / 刚回来的工具结果,含其后的 assistant 预填);
//!   只从更早的历史里剔。
//! - 剔除数按步长向上取整,而不是刚好压到上限:截图型会话每轮都新增图片,刚好压到上限的话
//!   剔除边界每多一张图就后移一张,上游前缀缓存从那里起每轮全失效;按步长剔,边界每
//!   `step` 张新图才移动一次。代价是最多多剔 `step-1` 个最老的附件(早已被之前的回合消化过)。
//! - 被剔的块原位换成一句文字说明(模型能看出这里曾有附件、需要时可重新读取),不静默删。

use serde_json::{json, Value};

/// 单请求附件(图片 + 文档)总数上限。与 kiro 上游实测上限一致。
pub const DEFAULT_MAX_MEDIA: usize = 100;
/// 超限时历史附件按此步长整批剔除。
pub const DEFAULT_SHED_STEP: usize = 20;

const IMAGE_PLACEHOLDER: &str =
    "[earlier image omitted: this request carried too many attachments; re-open the file if you still need it]";
const DOCUMENT_PLACEHOLDER: &str =
    "[earlier document omitted: this request carried too many attachments; re-open the file if you still need it]";

/// 封顶结果。
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct CapReport {
    /// 封顶前的附件总数。
    pub total: usize,
    /// 剔掉的图片数。
    pub dropped_images: usize,
    /// 剔掉的文档数。
    pub dropped_documents: usize,
}

impl CapReport {
    pub fn dropped(&self) -> usize {
        self.dropped_images + self.dropped_documents
    }
}

fn media_kind(v: &Value) -> Option<&'static str> {
    match v.get("type").and_then(Value::as_str) {
        Some("image") => Some("image"),
        Some("document") => Some("document"),
        _ => None,
    }
}

/// 一个附件的位置:(消息下标, 块下标, tool_result 内嵌下标)。
type Slot = (usize, usize, Option<usize>);

fn collect(messages: &[Value]) -> Vec<(Slot, &'static str)> {
    let mut out = Vec::new();
    for (mi, m) in messages.iter().enumerate() {
        let Some(blocks) = m.get("content").and_then(Value::as_array) else {
            continue;
        };
        for (bi, b) in blocks.iter().enumerate() {
            if let Some(k) = media_kind(b) {
                out.push(((mi, bi, None), k));
                continue;
            }
            if b.get("type").and_then(Value::as_str) != Some("tool_result") {
                continue;
            }
            if let Some(inner) = b.get("content").and_then(Value::as_array) {
                for (ni, n) in inner.iter().enumerate() {
                    if let Some(k) = media_kind(n) {
                        out.push(((mi, bi, Some(ni)), k));
                    }
                }
            }
        }
    }
    out
}

/// 对请求体就地封顶。`max == 0` 视为不限。返回统计(没超限时 `dropped() == 0`)。
pub fn cap_body_media(body: &mut Value, max: usize, step: usize) -> CapReport {
    let Some(messages) = body.get_mut("messages").and_then(Value::as_array_mut) else {
        return CapReport::default();
    };
    let all = collect(messages);
    let mut report = CapReport { total: all.len(), ..Default::default() };
    if max == 0 || all.len() <= max {
        return report;
    }
    // 当轮 = 最后一条 user 消息起往后(请求可能以 assistant 预填结尾,代码审查);它的附件一律不动。
    let current = messages
        .iter()
        .rposition(|m| m.get("role").and_then(Value::as_str) == Some("user"))
        .unwrap_or(messages.len().saturating_sub(1));
    let history: Vec<_> = all.into_iter().filter(|((mi, _, _), _)| *mi < current).collect();
    let excess = report.total - max;
    let step = step.max(1);
    let drop = (excess.div_ceil(step) * step).min(history.len());
    for ((mi, bi, ni), kind) in history.into_iter().take(drop) {
        let text = if kind == "image" { IMAGE_PLACEHOLDER } else { DOCUMENT_PLACEHOLDER };
        let placeholder = json!({"type": "text", "text": text});
        let block = &mut messages[mi]["content"][bi];
        match ni {
            None => *block = placeholder,
            Some(ni) => block["content"][ni] = placeholder,
        }
        if kind == "image" {
            report.dropped_images += 1;
        } else {
            report.dropped_documents += 1;
        }
    }
    report
}

#[cfg(test)]
mod tests {
    use super::*;

    fn img() -> Value {
        json!({"type": "image", "source": {"type": "base64", "media_type": "image/png", "data": "AAAA"}})
    }
    fn doc() -> Value {
        json!({"type": "document", "source": {"type": "base64", "media_type": "application/pdf", "data": "BBBB"}})
    }
    /// n 轮工具调用,每轮的工具结果里带 k 张图;最后一条是带 `last` 张图的用户消息。
    fn body(rounds: usize, k: usize, last: usize) -> Value {
        let mut msgs = vec![json!({"role": "user", "content": "go"})];
        for i in 0..rounds {
            msgs.push(json!({"role": "assistant", "content": [{"type": "tool_use", "id": format!("t{i}"), "name": "Read", "input": {}}]}));
            let mut inner = vec![json!({"type": "text", "text": "ok"})];
            inner.extend((0..k).map(|_| img()));
            msgs.push(json!({"role": "user", "content": [{"type": "tool_result", "tool_use_id": format!("t{i}"), "content": inner}]}));
        }
        let mut cur: Vec<Value> = (0..last).map(|_| img()).collect();
        cur.push(json!({"type": "text", "text": "看看"}));
        msgs.push(json!({"role": "user", "content": cur}));
        json!({"messages": msgs})
    }
    fn count(b: &Value) -> usize {
        collect(b["messages"].as_array().unwrap()).len()
    }

    #[test]
    fn 未超限不动() {
        let mut b = body(10, 2, 1);
        let before = b.clone();
        let r = cap_body_media(&mut b, 100, 20);
        assert_eq!((r.total, r.dropped()), (21, 0));
        assert_eq!(b, before);
    }

    #[test]
    fn 超限从最老的历史按步长剔并留说明_最后一条不动() {
        // 历史 110 张 + 当轮 5 张 = 115,超 15 → 按步长剔 20。
        let mut b = body(55, 2, 5);
        let r = cap_body_media(&mut b, 100, 20);
        assert_eq!((r.total, r.dropped_images, r.dropped_documents), (115, 20, 0));
        assert_eq!(count(&b), 95);
        let msgs = b["messages"].as_array().unwrap();
        // 最老的 10 轮(每轮 2 张)全被换成说明,第 11 轮起原样。
        let first = &msgs[2]["content"][0]["content"];
        assert_eq!(first[1]["type"], "text");
        assert!(first[1]["text"].as_str().unwrap().contains("omitted"));
        assert_eq!(msgs[22]["content"][0]["content"][1]["type"], "image");
        // 当轮 5 张一张不动。
        let cur = msgs.last().unwrap()["content"].as_array().unwrap();
        assert_eq!(cur.iter().filter(|x| x["type"] == "image").count(), 5);
    }

    #[test]
    fn 边界按步长移动_新增一张图不改已剔集合() {
        // 115 张时剔 20;再多 1 张(116)仍剔 20,前缀不变,缓存不断。
        let mut a = body(55, 2, 5);
        let mut b = body(55, 2, 6);
        cap_body_media(&mut a, 100, 20);
        cap_body_media(&mut b, 100, 20);
        let n = a["messages"].as_array().unwrap().len() - 1;
        assert_eq!(a["messages"].as_array().unwrap()[..n], b["messages"].as_array().unwrap()[..n]);
    }

    #[test]
    fn 文档也计数_顶层块原位换说明() {
        let mut b = json!({"messages": [
            {"role": "user", "content": [doc(), img(), {"type": "text", "text": "读这些"}]},
            {"role": "assistant", "content": "好"},
            {"role": "user", "content": [img(), img(), {"type": "text", "text": "还有这些"}]}
        ]});
        let r = cap_body_media(&mut b, 3, 1);
        assert_eq!((r.total, r.dropped_documents, r.dropped_images), (4, 1, 0));
        assert!(b["messages"][0]["content"][0]["text"].as_str().unwrap().contains("document omitted"));
        assert_eq!(b["messages"][0]["content"][1]["type"], "image");
    }

    #[test]
    fn 历史不够剔时只剔历史_当轮超限也不碰() {
        let mut b = body(1, 3, 10);
        let r = cap_body_media(&mut b, 5, 20);
        assert_eq!((r.total, r.dropped_images), (13, 3), "只能剔历史里的 3 张");
        let cur = b["messages"].as_array().unwrap().last().unwrap()["content"].as_array().unwrap().clone();
        assert_eq!(cur.iter().filter(|x| x["type"] == "image").count(), 10);
    }

    #[test]
    fn 以assistant预填结尾时当轮的图也不动() {
        let mut b = body(2, 3, 3);
        b["messages"].as_array_mut().unwrap().push(json!({"role": "assistant", "content": "好的,我看到"}));
        let r = cap_body_media(&mut b, 5, 20);
        assert_eq!((r.total, r.dropped_images), (9, 6), "只剔历史的 6 张");
        let msgs = b["messages"].as_array().unwrap();
        let cur = msgs[msgs.len() - 2]["content"].as_array().unwrap();
        assert_eq!(cur.iter().filter(|x| x["type"] == "image").count(), 3, "当轮用户刚发的图不能被剔");
    }

    #[test]
    fn 上限为零视为不限_没有消息不报错() {
        let mut b = body(60, 2, 0);
        assert_eq!(cap_body_media(&mut b, 0, 20).dropped(), 0);
        let mut empty = json!({"model": "x"});
        assert_eq!(cap_body_media(&mut empty, 100, 20), CapReport::default());
    }
}
