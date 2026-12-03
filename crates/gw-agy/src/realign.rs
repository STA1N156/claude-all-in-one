//! 按消息内容把请求接回已有的温热会话(参照 cursor 的内容寻址)。
//!
//! 会话键默认 = 哈希(system + 第一条用户消息)。第三方 chatbox 常见两种行为让它每轮都变:
//! - **滑动窗口**:只发最近 N 条,最早的消息被丢掉(2026-11-17 线上:同一对话上一条 25 条、
//!   下一条 9 条,丢了前 16 条);
//! - **系统提示带变量**(时间等):每轮 system 都不同。
//!
//! 键一变网关就开新会话、整段折叠重铺,又贵又容易撞上游 429。这里做两件事:
//! 1. [`AnchorIndex`] 记下「每条请求最后两条消息」→ 当时的原始亲和键;下一轮请求里
//!    「最后一条 assistant 之前的两条」正好是它,就沿用旧键(选号与会话 ID 都回到原处);
//! 2. [`realign_offset`] 在续轮判定时允许本次请求是上一轮请求「丢掉开头若干条」后的样子。
//!
//! 安全:索引只给出**原始**亲和键,worker 还会再套一层客户 key 才派生会话 ID;别的客户即使
//! 指纹撞上,会话 ID 也不同,只会落成新会话,不会串进别人的会话。

use std::collections::HashMap;
use std::time::{Duration, Instant};

use parking_lot::Mutex;
use serde_json::Value;
use sha2::{Digest, Sha256};

/// 对齐续接要求的最少重叠消息数(重叠里还必须含一条 assistant,见 [`realign_offset`])。
pub const MIN_REALIGN_OVERLAP: usize = 2;
/// 索引条目寿命(与温热会话 TTL 一致,过期的条目指向的会话也早已回收)。
const ANCHOR_TTL: Duration = crate::context::SESSION_TTL;
/// 索引超过这么多条时顺手清一次过期条目。
const ANCHOR_PRUNE_AT: usize = 20_000;

/// 一条消息的轻量指纹:不加盐、不依赖账号,选号前就能算。
///
/// 只取影响语义的部分:文字、工具调用的 id/名/参数、工具结果文字、图片的大小与开头。
/// `cache_control` 这类每轮挪位置的标记不参与(Claude Code 每轮把它挪到最后一条)。
fn raw_msg_fp(m: &Value) -> u64 {
    let mut h = Sha256::new();
    h.update(m.get("role").and_then(Value::as_str).unwrap_or("user").as_bytes());
    h.update(b"\x00");
    match m.get("content") {
        Some(Value::String(s)) => h.update(s.as_bytes()),
        Some(Value::Array(blocks)) => {
            for b in blocks {
                hash_block(&mut h, b);
                h.update(b"\x01");
            }
        }
        _ => {}
    }
    u64::from_be_bytes(h.finalize()[..8].try_into().unwrap_or([0; 8]))
}

fn hash_block(h: &mut Sha256, b: &Value) {
    let ty = b.get("type").and_then(Value::as_str).unwrap_or("");
    h.update(ty.as_bytes());
    h.update(b"\x00");
    match ty {
        "text" => h.update(b.get("text").and_then(Value::as_str).unwrap_or("").as_bytes()),
        "image" => {
            let data = b.pointer("/source/data").and_then(Value::as_str).unwrap_or("");
            h.update((data.len() as u64).to_be_bytes());
            h.update(&data.as_bytes()[..data.len().min(64)]);
        }
        "tool_use" => {
            for k in ["id", "name"] {
                h.update(b.get(k).and_then(Value::as_str).unwrap_or("").as_bytes());
            }
            h.update(b.get("input").map(Value::to_string).unwrap_or_default().as_bytes());
        }
        "tool_result" => {
            h.update(b.get("tool_use_id").and_then(Value::as_str).unwrap_or("").as_bytes());
            match b.get("content") {
                Some(Value::String(s)) => h.update(s.as_bytes()),
                Some(Value::Array(inner)) => inner.iter().for_each(|x| hash_block(h, x)),
                _ => {}
            }
        }
        // thinking 等:签名与正文足以区分
        _ => {
            for k in ["thinking", "signature", "data"] {
                h.update(b.get(k).and_then(Value::as_str).unwrap_or("").as_bytes());
            }
        }
    }
}

fn pair_key(a: u64, b: u64) -> u64 {
    let mut h = Sha256::new();
    h.update(a.to_be_bytes());
    h.update(b.to_be_bytes());
    u64::from_be_bytes(h.finalize()[..8].try_into().unwrap_or([0; 8]))
}

/// 一条请求的两个索引键(system / developer 消息不参与,两处算法一致即可)。
#[derive(Debug, Default, PartialEq, Eq, Clone, Copy)]
pub struct AnchorKeys {
    /// 本请求最后两条消息:本轮做完后,下一轮请求里「最后一条 assistant 之前」就是它们。
    pub own_tail: Option<u64>,
    /// 本请求「最后一条 assistant 之前的两条」:拿去索引里找上一轮请求。
    pub probe: Option<u64>,
}

pub fn anchor_keys(body: &Value) -> AnchorKeys {
    let Some(msgs) = body.get("messages").and_then(Value::as_array) else {
        return AnchorKeys::default();
    };
    let convo: Vec<(&str, u64)> = msgs
        .iter()
        .filter_map(|m| {
            let role = m.get("role").and_then(Value::as_str).unwrap_or("user");
            (role != "system" && role != "developer").then(|| (role, raw_msg_fp(m)))
        })
        .collect();
    let n = convo.len();
    let own_tail = (n >= 2).then(|| pair_key(convo[n - 2].1, convo[n - 1].1));
    let probe = convo
        .iter()
        .rposition(|(r, _)| *r == "assistant")
        .filter(|&a| a >= MIN_REALIGN_OVERLAP)
        .map(|a| pair_key(convo[a - 2].1, convo[a - 1].1));
    AnchorKeys { own_tail, probe }
}

/// 「请求尾巴 → 原始亲和键」索引。条目过期或被覆盖都无害:最坏是落成新会话(现状)。
#[derive(Default)]
pub struct AnchorIndex {
    map: Mutex<HashMap<u64, (String, Instant)>>,
}

impl AnchorIndex {
    pub fn note(&self, own_tail: u64, affinity_raw: &str) {
        let mut map = self.map.lock();
        if map.len() >= ANCHOR_PRUNE_AT {
            map.retain(|_, (_, at)| at.elapsed() < ANCHOR_TTL);
        }
        map.insert(own_tail, (affinity_raw.to_string(), Instant::now()));
    }

    pub fn find(&self, probe: u64) -> Option<String> {
        let map = self.map.lock();
        map.get(&probe)
            .filter(|(_, at)| at.elapsed() < ANCHOR_TTL)
            .map(|(k, _)| k.clone())
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        self.map.lock().len()
    }
}

/// 本次请求能否作为上一轮请求「丢掉开头 k 条」后的续轮;能则返回 k(k ≥ 1)。
///
/// 设上一轮请求 = `prev`(长 p),本次 = `cur`,`cur` 里最后一条 assistant 在位置 a:
/// - `cur[..a]` 必须恰好是 `prev` 的末尾 a 条(`prev[p-a..]`);
/// - `cur[a]` 是上一轮的回复(assistant),之后全是新的 user 消息;
/// - 重叠至少 [`MIN_REALIGN_OVERLAP`] 条且含一条 assistant(两条一样的「你好」不算);
/// - 末尾带工具结果的不走这条路(工具续轮有自己的严格判定)。
pub fn realign_offset(
    prev: &[u64],
    cur: &[u64],
    roles: &[&str],
    last_user_has_tool_result: bool,
) -> Option<usize> {
    if last_user_has_tool_result || cur.len() != roles.len() {
        return None;
    }
    let a = roles.iter().rposition(|r| *r == "assistant")?;
    if a < MIN_REALIGN_OVERLAP || a >= prev.len() || cur.len() < a + 2 {
        return None;
    }
    if !roles[a + 1..].iter().all(|r| *r == "user") || !roles[..a].contains(&"assistant") {
        return None;
    }
    let k = prev.len() - a;
    (cur[..a] == prev[k..]).then_some(k)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn msgs(texts: &[(&str, &str)]) -> Value {
        json!({ "messages": texts.iter().map(|(r, t)| json!({"role": r, "content": t})).collect::<Vec<_>>() })
    }

    #[test]
    fn 下一轮的探针等于上一轮的尾巴() {
        let r1 = msgs(&[("user", "u1"), ("assistant", "a1"), ("user", "u2")]);
        // 下一轮:滑窗丢掉 u1,带回 a2 与新问题 u3
        let r2 = msgs(&[("assistant", "a1"), ("user", "u2"), ("assistant", "a2"), ("user", "u3")]);
        assert_eq!(anchor_keys(&r1).own_tail, anchor_keys(&r2).probe);
        assert!(anchor_keys(&r2).probe.is_some());
    }

    #[test]
    fn 系统消息与cache_control不影响指纹() {
        let a = json!({"messages": [
            {"role": "system", "content": "now=1"},
            {"role": "user", "content": [{"type": "text", "text": "q", "cache_control": {"type": "ephemeral"}}]},
            {"role": "assistant", "content": "r"}]});
        let b = json!({"messages": [
            {"role": "user", "content": [{"type": "text", "text": "q"}]},
            {"role": "assistant", "content": "r"}]});
        assert_eq!(anchor_keys(&a).own_tail, anchor_keys(&b).own_tail);
    }

    #[test]
    fn 太短的请求没有探针() {
        let r = msgs(&[("user", "u1"), ("assistant", "a1"), ("user", "u2")]);
        assert!(anchor_keys(&r).probe.is_none());
        assert!(anchor_keys(&msgs(&[("user", "hi")])).own_tail.is_none());
    }

    #[test]
    fn 索引记了能找回_过期前有效() {
        let idx = AnchorIndex::default();
        idx.note(7, "agy-conv:abc");
        assert_eq!(idx.find(7).as_deref(), Some("agy-conv:abc"));
        assert!(idx.find(8).is_none());
        idx.note(7, "agy-conv:def");
        assert_eq!(idx.find(7).as_deref(), Some("agy-conv:def"));
        assert_eq!(idx.len(), 1);
    }

    // prev = [u1 a1 u2 a2 u3](上一轮请求),回复 a3
    const PREV: [u64; 5] = [1, 2, 3, 4, 5];

    #[test]
    fn 滑窗丢前两条可以接上() {
        let cur = [3, 4, 5, 6, 7]; // u2 a2 u3 a3 u4
        let roles = ["user", "assistant", "user", "assistant", "user"];
        assert_eq!(realign_offset(&PREV, &cur, &roles, false), Some(2));
    }

    #[test]
    fn 滑窗后带多条新用户消息也能接上() {
        let cur = [4, 5, 6, 7, 8]; // a2 u3 a3 u4 u5
        let roles = ["assistant", "user", "assistant", "user", "user"];
        assert_eq!(realign_offset(&PREV, &cur, &roles, false), Some(3));
    }

    #[test]
    fn 重叠里没有assistant不接() {
        let cur = [5, 6, 7]; // u3 a3 u4:重叠只有 1 条
        assert_eq!(realign_offset(&PREV, &cur, &["user", "assistant", "user"], false), None);
        // 重叠 2 条但全是 user
        let prev = [1, 2, 3, 4];
        let cur = [3, 4, 9, 10];
        assert_eq!(realign_offset(&prev, &cur, &["user", "user", "assistant", "user"], false), None);
    }

    #[test]
    fn 内容对不上或带工具结果不接() {
        let roles = ["user", "assistant", "user", "assistant", "user"];
        assert_eq!(realign_offset(&PREV, &[3, 9, 5, 6, 7], &roles, false), None);
        assert_eq!(realign_offset(&PREV, &[3, 4, 5, 6, 7], &roles, true), None);
        // 完整前缀(k=0)归严格判定管,这里不处理
        let full = [1, 2, 3, 4, 5, 6, 7];
        let full_roles = ["user", "assistant", "user", "assistant", "user", "assistant", "user"];
        assert_eq!(realign_offset(&PREV, &full, &full_roles, false), None);
    }

    #[test]
    fn 连续多轮滑窗偏移累计正确() {
        // 网关登记的是虚拟全量序列:S[..k] ++ 本次
        let mut stored: Vec<u64> = PREV.to_vec();
        let mut next = 6u64;
        for _ in 0..3 {
            // 客户端只发最近 5 条 + 新回复 + 新问题
            let tail: Vec<u64> = stored[stored.len() - 3..].to_vec();
            let cur: Vec<u64> = tail.iter().copied().chain([next, next + 1]).collect();
            let roles = ["user", "assistant", "user", "assistant", "user"];
            let k = realign_offset(&stored, &cur, &roles, false).expect("应能接上");
            stored = stored[..k].iter().copied().chain(cur).collect();
            next += 2;
        }
        assert_eq!(stored.len(), 5 + 6);
    }
}
