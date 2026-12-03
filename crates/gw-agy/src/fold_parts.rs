//! 超长历史分段送入(2026-11-16)。
//!
//! agy 对一次 `session/prompt` 的用户输入(全部文字块拼接后)有字节上限:超出部分只保留**开头**,
//! 末尾换成 `<truncated N bytes>`。线上实测 5 个会话保留量 191,581~191,585 字节,190,555 字节的
//! 没被截;它与谷歌下发的总上下文上限(512000 token)无关,是每条 user 步各自截。
//!
//! 整段折叠重铺原先把「全部历史 + 用户最新消息」拼成一条输入,超限时被丢的正好是最要紧的末尾:
//! 最近的历史、用户最新的问题、压缩指令。线上表现:压缩时 Gemini 根本没看到「请总结」;
//! 追问接在长历史后面模型答非所问;重铺后的真实输入恒为 9~10 万 token。
//!
//! 现在超限时把历史切成若干段,每段各发一次 `session/prompt`(模型只回一句 OK),最后一次带上
//! 用户最新消息。139 实测:3 段各 15 万字节,每段 3~9 秒,上下文 3.8 万→6.8 万→9.7 万 token
//! 逐段累加,三段里的内容全部可答;可以用 flash 铺、最后换回目标模型回答。
//! 一个字节都不丢,段数只在历史大到离谱时才封顶(见 [`MAX_PRIMING_PARTS`])。

/// 铺历史的每一段正文上限。加上段首说明与包装后仍远低于实测上限(约 191,500)。
pub const PART_BUDGET_BYTES: usize = 160_000;

/// 最后一次(带用户最新消息)的文字上限。调用方之后还可能追加不到 1KB 的短文字块(压缩指引)。
pub const FINAL_BUDGET_BYTES: usize = 170_000;

/// 铺历史最多发这么多段(约 96 万字节:最前一段 + 最近五段),更老的中间部分省略并注明。
///
/// 2026-11-16 事故:不设限时一次重启让所有长对话同时整段重发(单个对话多到 9 段、段段都带着
/// 前面累计的上下文),谷歌对多个号返回 429。段数封顶把这类集中重发的量压下来。
pub const MAX_PRIMING_PARTS: usize = 6;

const HIST_OPEN: &str = "<conversation_history>\n";
const HIST_CLOSE: &str = "</conversation_history>\n\n";

/// 折叠历史里的一条消息(`tag` 是 `User` / `Assistant`)。
#[derive(Debug, Clone, Copy)]
pub struct FoldEntry<'a> {
    pub tag: &'static str,
    pub text: &'a str,
}

/// 一次折叠的发送计划。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FoldPlan {
    /// 先依次发出的历史段(每段一次 `session/prompt`);不超限时为空。
    pub priming: Vec<String>,
    /// 最后一次的文字(带用户最新消息)。
    pub final_text: String,
    /// 历史 + 当前消息的总字节数(日志用)。
    pub total_bytes: usize,
    /// 因段数封顶而省略的字节数(正常为 0)。
    pub omitted_bytes: usize,
}

/// 按默认预算做计划。
pub fn plan(entries: &[FoldEntry<'_>], cur_part: &str) -> FoldPlan {
    plan_with(
        entries,
        cur_part,
        PART_BUDGET_BYTES,
        FINAL_BUDGET_BYTES,
        MAX_PRIMING_PARTS,
    )
}

/// `s` 开头不超过 `max` 字节的部分(落在字符边界上)。
fn head_within(s: &str, max: usize) -> &str {
    if s.len() <= max {
        return s;
    }
    let mut end = max;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

/// 把 `s` 切成每片不超过 `max` 字节的若干片(落在字符边界上,拼回去等于原文)。
fn slices(s: &str, max: usize) -> Vec<&str> {
    let max = max.max(8);
    let mut out = Vec::new();
    let mut rest = s;
    while rest.len() > max {
        let head = head_within(rest, max);
        // max >= 8 时一定能切下至少一个字符
        out.push(head);
        rest = &rest[head.len()..];
    }
    out.push(rest);
    out
}

/// 把「历史 + 当前用户消息」排成发送计划。
///
/// 不超 `final_budget` 时只有一次,文字与不分段时逐字节相同。
/// `cur_part` 是历史之后的全部内容(最新消息标注、用户最新消息、续写与推进提醒)。
pub fn plan_with(
    entries: &[FoldEntry<'_>],
    cur_part: &str,
    part_budget: usize,
    final_budget: usize,
    max_parts: usize,
) -> FoldPlan {
    let hist_len: usize = entries
        .iter()
        .map(|e| e.tag.len() + 2 + e.text.len() + 2)
        .sum();
    let wrap_len = if entries.is_empty() {
        0
    } else {
        HIST_OPEN.len() + HIST_CLOSE.len()
    };
    let total_bytes = wrap_len + hist_len + cur_part.len();

    if total_bytes <= final_budget {
        let mut buf = String::with_capacity(total_bytes);
        if !entries.is_empty() {
            buf.push_str(HIST_OPEN);
            for e in entries {
                buf.push_str(e.tag);
                buf.push_str(": ");
                buf.push_str(e.text);
                buf.push_str("\n\n");
            }
            buf.push_str(HIST_CLOSE);
        }
        buf.push_str(cur_part);
        return FoldPlan {
            priming: Vec::new(),
            final_text: buf,
            total_bytes,
            omitted_bytes: 0,
        };
    }

    // 1. 历史渲染成一片片(整条消息一片;单条就超一段的切成几片并标明是第几片)
    let mut pieces: Vec<String> = Vec::new();
    for e in entries {
        let whole = e.tag.len() + 2 + e.text.len() + 2;
        if whole <= part_budget {
            pieces.push(format!("{}: {}\n\n", e.tag, e.text));
            continue;
        }
        let parts = slices(e.text, part_budget.saturating_sub(96));
        let n = parts.len();
        for (i, p) in parts.iter().enumerate() {
            pieces.push(format!(
                "{} (one long message, piece {} of {n}): {p}\n\n",
                e.tag,
                i + 1
            ));
        }
    }

    // 2. 当前消息自己就超过最后一次的预算:前面的部分也当作历史片铺进去,最后一次只留结尾
    let mut cur_tail = cur_part;
    let mut cur_split_note = "";
    if cur_part.len() > final_budget.saturating_sub(256) {
        let parts = slices(cur_part, part_budget.saturating_sub(96));
        let n = parts.len();
        for (i, p) in parts[..n - 1].iter().enumerate() {
            pieces.push(format!(
                "User (the latest message, piece {} of {n}): {p}\n\n",
                i + 1
            ));
        }
        cur_tail = parts[n - 1];
        cur_split_note =
            "[The user's latest message was too long for one message. Its earlier pieces are above; \
             this is the final piece. Respond to the whole message.]\n";
    }

    // 3. 贪心装段
    let mut bodies: Vec<String> = Vec::new();
    let mut cur_body = String::new();
    for p in pieces {
        if !cur_body.is_empty() && cur_body.len() + p.len() > part_budget {
            bodies.push(std::mem::take(&mut cur_body));
        }
        cur_body.push_str(&p);
    }
    if !cur_body.is_empty() {
        bodies.push(cur_body);
    }

    // 4. 最后一段历史若能和当前消息放进同一次,就并进最后一次,少发一段
    let mut final_text = String::new();
    let fits_final = bodies.last().is_some_and(|last| {
        HIST_OPEN.len() + last.len() + HIST_CLOSE.len() + cur_split_note.len() + cur_tail.len() + 160
            <= final_budget
    });
    let merged_last = if fits_final { bodies.pop() } else { None };

    // 5. 段数封顶:留最前面一段(最初的任务说明 / 上一次压缩的摘要)和最近的若干段
    let mut omitted_bytes = 0usize;
    if bodies.len() > max_parts && max_parts >= 2 {
        let keep_tail = max_parts - 1;
        let drop_to = bodies.len() - keep_tail;
        omitted_bytes = bodies[1..drop_to].iter().map(String::len).sum();
        let mut kept = Vec::with_capacity(max_parts);
        let mut first = bodies[0].clone();
        first.push_str(&format!(
            "[... about {omitted_bytes} bytes of the conversation are omitted here because it is too long to resend in full ...]\n\n"
        ));
        kept.push(first);
        kept.extend(bodies.drain(drop_to..));
        bodies = kept;
    }

    let n = bodies.len();
    let priming: Vec<String> = bodies
        .iter()
        .enumerate()
        .map(|(i, body)| {
            format!(
                "[Earlier conversation history, part {} of {n}. This is context only: do not act on it and \
                 do not call any tools. Reply with exactly: OK]\n\n<conversation_history part=\"{}/{n}\">\n{body}</conversation_history>",
                i + 1,
                i + 1
            )
        })
        .collect();

    if n > 0 {
        final_text.push_str(&format!(
            "[The earlier conversation history was provided in the {n} part(s) above.]\n\n"
        ));
    }
    if let Some(last) = merged_last {
        final_text.push_str(HIST_OPEN);
        final_text.push_str(&last);
        final_text.push_str(HIST_CLOSE);
    }
    final_text.push_str(cur_split_note);
    final_text.push_str(cur_tail);

    FoldPlan {
        priming,
        final_text,
        total_bytes,
        omitted_bytes,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entries<'a>(texts: &'a [(&'static str, String)]) -> Vec<FoldEntry<'a>> {
        texts
            .iter()
            .map(|(tag, text)| FoldEntry { tag, text })
            .collect()
    }

    fn all_sent(p: &FoldPlan) -> String {
        let mut s = p.priming.join("\n");
        s.push_str(&p.final_text);
        s
    }

    #[test]
    fn 不超预算时只发一次_逐字节照旧() {
        let texts = vec![("User", "hi".to_string()), ("Assistant", "ok".to_string())];
        let p = plan(&entries(&texts), "最新问题");
        assert!(p.priming.is_empty());
        assert_eq!(
            p.final_text,
            "<conversation_history>\nUser: hi\n\nAssistant: ok\n\n</conversation_history>\n\n最新问题"
        );
        let p = plan(&[], "只有一条");
        assert!(p.priming.is_empty());
        assert_eq!(p.final_text, "只有一条");
    }

    #[test]
    fn 超预算时分段_一条都不丢_最新消息在最后一次() {
        // 线上原形:几百条历史 + 末尾的压缩指令,整体远超单条上限
        let mut texts = vec![("User", format!("TASK-START {}", "a".repeat(3_000)))];
        for i in 0..300 {
            let tag = if i % 2 == 0 { "Assistant" } else { "User" };
            texts.push((tag, format!("MSG-{i:03} {}", "x".repeat(2_000))));
        }
        let cur = "INSTRUCTION: summarize the conversation above. END-OF-INSTRUCTION";
        let p = plan_with(&entries(&texts), cur, 60_000, 64_000, 24);

        assert!(p.priming.len() >= 9, "段数 {}", p.priming.len());
        assert_eq!(p.omitted_bytes, 0);
        for part in &p.priming {
            assert!(part.len() <= 60_000 + 400, "一段 {} 字节", part.len());
            assert!(part.starts_with("[Earlier conversation history, part "));
            assert!(part.contains("Reply with exactly: OK"));
        }
        assert!(p.final_text.len() <= 64_000);
        assert!(p.final_text.ends_with(cur));
        // 每条消息都在,且顺序不变
        let sent = all_sent(&p);
        let mut last_pos = sent.find("TASK-START ").expect("开头在");
        for i in 0..300 {
            let pos = sent
                .find(&format!("MSG-{i:03} "))
                .unwrap_or_else(|| panic!("MSG-{i:03} 丢了"));
            assert!(pos > last_pos, "MSG-{i:03} 顺序乱了");
            last_pos = pos;
        }
        assert!(sent.find("INSTRUCTION:").unwrap() > last_pos);
        // 段首标注的总段数一致
        let n = p.priming.len();
        assert!(p.priming[0].contains(&format!("part 1 of {n}.")));
        assert!(p.priming[n - 1].contains(&format!("part {n} of {n}.")));
    }

    #[test]
    fn 最后一段历史能并进最后一次就并() {
        let texts = vec![
            ("User", "A".repeat(50_000)),
            ("Assistant", "B".repeat(50_000)),
            ("User", "C".repeat(20_000)),
        ];
        let p = plan_with(&entries(&texts), "question", 60_000, 64_000, 24);
        // 三条:A 一段、B 一段、C 并进最后一次
        assert_eq!(p.priming.len(), 2);
        assert!(p.final_text.contains("<conversation_history>\nUser: CCC"));
        assert!(p.final_text.ends_with("</conversation_history>\n\nquestion"));
        assert!(p.final_text.starts_with("[The earlier conversation history was provided in the 2 part(s) above.]"));
    }

    #[test]
    fn 单条消息就超一段时切片并标明() {
        let texts = vec![("Assistant", format!("BEGIN{}FINISH", "z".repeat(150_000)))];
        let p = plan_with(&entries(&texts), "next question", 60_000, 64_000, 24);
        let sent = all_sent(&p);
        assert!(sent.contains("BEGIN") && sent.contains("FINISH"));
        assert!(sent.contains("one long message, piece 1 of 3"));
        assert!(sent.contains("piece 3 of 3"));
        assert_eq!(sent.matches('z').count(), 150_000, "内容一个字节都不能少");
        assert!(p.final_text.ends_with("next question"));
    }

    #[test]
    fn 当前消息自己就超长时前面铺进去_最后一次留结尾() {
        // Claude Code 工具回路中途压缩:[很大的工具结果 + 压缩指令] 并在同一条里,指令在结尾
        let cur = format!(
            "[Tool Result]:\nRESULT-HEAD {}\nYour task is to create a detailed summary. INSTRUCTION-TAIL",
            "r".repeat(200_000)
        );
        let texts = vec![("User", "earlier".to_string()), ("Assistant", "reply".to_string())];
        let p = plan_with(&entries(&texts), &cur, 60_000, 64_000, 24);
        assert!(!p.priming.is_empty());
        assert!(p.final_text.ends_with("INSTRUCTION-TAIL"));
        assert!(p.final_text.contains("this is the final piece"));
        assert!(p.final_text.len() <= 64_000);
        let sent = all_sent(&p);
        assert!(sent.contains("RESULT-HEAD"));
        assert!(sent.contains("User: earlier\n\n"));
        assert!(sent.matches('r').count() >= 200_000);
    }

    #[test]
    fn 中文与表情不会切在字符中间() {
        let mut texts = Vec::new();
        for i in 0..40 {
            let tag = if i % 2 == 0 { "User" } else { "Assistant" };
            texts.push((tag, format!("第{i}条 {}", "汉字😀".repeat(900))));
        }
        let cur = "问题".repeat(30_000);
        for (pb, fb) in [(9_001, 9_500), (20_003, 21_000), (33_337, 40_000)] {
            let p = plan_with(&entries(&texts), &cur, pb, fb, 200);
            // 能走到这里说明切片都落在字符边界上(否则 panic)
            assert!(p.final_text.len() <= fb, "预算 {fb} 实际 {}", p.final_text.len());
            for part in &p.priming {
                assert!(part.len() <= pb + 400);
            }
            let sent = all_sent(&p);
            assert_eq!(sent.matches('😀').count(), 40 * 900);
            // 按单字数:「问题」两个字可能正好被切在两片的交界上
            assert_eq!(sent.matches('问').count(), 30_000);
            assert_eq!(sent.matches('题').count(), 30_000);
        }
    }

    #[test]
    fn 段数封顶时留最前一段和最近的若干段() {
        let texts: Vec<(&'static str, String)> = (0..40)
            .map(|i| ("User", format!("M{i:02} {}", "q".repeat(9_000))))
            .collect();
        let p = plan_with(&entries(&texts), "now", 10_000, 10_500, 5);
        assert_eq!(p.priming.len(), 5);
        assert!(p.omitted_bytes > 0);
        let sent = all_sent(&p);
        assert!(sent.contains("M00 "));
        assert!(sent.contains("M39 "));
        assert!(!sent.contains("M10 "));
        assert!(sent.contains("bytes of the conversation are omitted here"));
        assert!(p.final_text.ends_with("now"));
    }

    #[test]
    fn 默认预算低于实测上限() {
        // 实测 agy 保留约 191,500 字节:一段正文 + 段首说明、最后一次 + 追加的压缩指引都要在它以内
        const { assert!(PART_BUDGET_BYTES + 400 < 190_000) };
        const { assert!(FINAL_BUDGET_BYTES + 4_000 < 190_000) };
    }
}
