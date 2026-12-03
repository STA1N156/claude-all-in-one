//! 单条上行消息的 64KB 上限与溢出附件。
//!
//! Quick 拒收超过 64KB 的 user_message(`FrameTooLarge`)。11-26/27 本地 184 次发送:
//! text + custom_prompt 合计 ≤62KB 全部成功,86KB 全部被拒;附件走带外上传不算
//! (689KB 图片照常)。所以超出的部分改成文本附件:消息里留节选 + 指引,完整内容作为
//! `.md` 附件挂到本轮。
//!
//! 附件里的文字**不会**自动进模型上下文:模型要用 Quick 云端的文件工具去读
//! (12-03 实测:`file_read` 只给前 5000 字,再用 `ripgrep` 搜整份)。所以只溢出
//! 「需要时再查」的内容(较早的历史、超长工具输出),系统提示和工具说明必须留在消息里。

use serde_json::Value;
use sha2::{Digest, Sha256};

/// text + custom_prompt 按 JSON 转义后的合计预算(字节)。实测 62KB 成功,留出信封、
/// 附件元数据的余量。
pub const FRAME_TEXT_BUDGET: usize = 56_000;
/// 整条 user_message 序列化后的硬上限:超过就不发(发了也是 FrameTooLarge)。
pub const FRAME_HARD_CAP: usize = 63_000;
/// 消息正文至少要留这么多给本轮输入,否则说明系统提示 + 工具说明本身就太大。
pub const MIN_TEXT_BUDGET: usize = 2_000;

/// 溢出到附件的一段文字。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SpillFile {
    pub name: String,
    pub content: String,
}

impl SpillFile {
    pub fn new(prefix: &str, content: String) -> Self {
        let digest = Sha256::digest(content.as_bytes());
        let hex: String = digest.iter().take(6).map(|b| format!("{b:02x}")).collect();
        Self {
            name: format!("{prefix}-{hex}.md"),
            content,
        }
    }

    pub fn sha256(&self) -> String {
        Sha256::digest(self.content.as_bytes())
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect()
    }
}

/// 字符串作为 JSON 字符串值序列化后的字节数(含引号与转义)。
pub fn wire_len(text: &str) -> usize {
    serde_json::to_string(text).map_or(text.len() * 2, |s| s.len())
}

/// 消息正文里的溢出说明(放在节选前面,模型先看到)。
pub fn message_spill_note(name: &str) -> String {
    format!(
        "[本轮内容超过 Quick 单条消息 64KB 上限，以下为节选；完整内容已作为附件 {name} 提供。\
需要被截断的部分时用文件工具读取（附件较长，按关键词搜索比从头读快）。]"
    )
}

/// custom_prompt 里的历史溢出说明。
pub fn history_spill_note(name: &str) -> String {
    format!(
        "[较早的历史条目因 Quick 单条消息 64KB 上限在上面被省略；完整历史已作为附件 {name} 提供，\
需要细节时用文件工具读取（按关键词搜索比从头读快）。]"
    )
}

/// 重建历史 → 可读的 markdown(附件用)。
pub fn transcript_markdown(history: &[Value]) -> String {
    let mut out = String::from("# 完整对话历史(按时间顺序)\n");
    for entry in history {
        let role = entry.get("role").and_then(Value::as_str).unwrap_or("user");
        if let Some(call) = entry.get("tool_call") {
            let name = call.get("name").and_then(Value::as_str).unwrap_or("?");
            let input = call.get("input").map(Value::to_string).unwrap_or_default();
            out.push_str(&format!("\n## assistant 调用工具 {name}\n```json\n{input}\n```\n"));
        } else if let Some(result) = entry.get("result").and_then(Value::as_str) {
            let name = entry.get("name").and_then(Value::as_str).unwrap_or("?");
            out.push_str(&format!("\n## 工具结果 {name}\n{result}\n"));
        } else {
            let text = entry.get("text").and_then(Value::as_str).unwrap_or_default();
            out.push_str(&format!("\n## {role}\n{text}\n"));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn 转义长度() {
        assert_eq!(wire_len("ab"), 4);
        assert_eq!(wire_len("a\"b\n"), 8);
        assert_eq!(wire_len("中"), 5);
    }

    #[test]
    fn 附件名按内容哈希稳定() {
        let a = SpillFile::new("history", "x".into());
        let b = SpillFile::new("history", "x".into());
        assert_eq!(a.name, b.name);
        assert!(a.name.starts_with("history-") && a.name.ends_with(".md"));
        assert_ne!(a.name, SpillFile::new("history", "y".into()).name);
    }

    #[test]
    fn 历史转markdown() {
        let md = transcript_markdown(&[
            json!({"role":"user","text":"找 x"}),
            json!({"role":"assistant","tool_call":{"name":"grep","input":{"pattern":"x"}}}),
            json!({"role":"tool","name":"grep","result":"a.rs:1"}),
        ]);
        assert!(md.contains("## user\n找 x"));
        assert!(md.contains("## assistant 调用工具 grep"));
        assert!(md.contains("## 工具结果 grep\na.rs:1"));
    }
}
