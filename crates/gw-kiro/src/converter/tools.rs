//! 工具转换：官方有限 schema 清洗、硬限制名称映射与既有上游兼容护栏。

use std::collections::HashMap;

use sha2::{Digest, Sha256};

use crate::kiro_types::conversation::Message;
use crate::kiro_types::tool::{InputSchema, Tool, ToolSpecification};

/// 仅超出上游 63 字节名称硬限制时，生成确定性短名并记录 short → original。
pub(super) fn shorten_tool_name(name: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(name.as_bytes());
    let hash_hex = format!("{:x}", hasher.finalize());
    let hash_suffix = &hash_hex[..8];
    let prefix_max = TOOL_NAME_MAX_LEN - 1 - 8;
    let prefix = if name.len() <= prefix_max {
        name
    } else {
        let mut boundary = prefix_max;
        while !name.is_char_boundary(boundary) {
            boundary -= 1;
        }
        &name[..boundary]
    };
    let short = format!("{}_{}", prefix, hash_suffix);
    assert!(short.len() <= TOOL_NAME_MAX_LEN, "工具短名超过 63 字节");
    short
}

pub(super) fn map_tool_name(name: &str, tool_name_map: &mut HashMap<String, String>) -> String {
    if name.len() <= TOOL_NAME_MAX_LEN {
        return name.to_string();
    }
    let short = shorten_tool_name(name);
    tool_name_map.insert(short.clone(), name.to_string());
    short
}

pub(super) fn create_placeholder_tool(name: &str) -> Tool {
    Tool {
        tool_specification: ToolSpecification {
            name: name.to_string(),
            description: "Tool used in conversation history".to_string(),
            input_schema: InputSchema::from_json(serde_json::json!({
                "$schema": "http://json-schema.org/draft-07/schema#",
                "type": "object",
                "properties": {},
                "required": [],
                "additionalProperties": true
            })),
        },
    }
}

pub(super) fn collect_history_tool_names(history: &[Message]) -> Vec<String> {
    let mut tool_names = Vec::new();
    for message in history {
        if let Message::Assistant(assistant) = message {
            if let Some(tool_uses) = &assistant.assistant_response_message.tool_uses {
                for tool_use in tool_uses {
                    if !tool_names.contains(&tool_use.name) {
                        tool_names.push(tool_use.name.clone());
                    }
                }
            }
        }
    }
    tool_names
}

pub(super) const TOOL_NAME_MAX_LEN: usize = 63;


#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unicode长名按utf8字节截断且可回映() {
        let names = vec![
            "汉".repeat(22),
            format!("mcp__工具_{}{}", "ab".repeat(20), "🙂".repeat(20)),
        ];
        for name in names {
            assert!(name.len() > TOOL_NAME_MAX_LEN);
            let mut map = HashMap::new();
            let short = map_tool_name(&name, &mut map);
            assert!(short.len() <= TOOL_NAME_MAX_LEN, "{short} 超过 63 字节");
            assert_eq!(map.get(&short), Some(&name), "short → original 回映");
        }
        let chinese = map_tool_name(&"汉".repeat(22), &mut HashMap::new());
        assert_eq!(chinese.len(), TOOL_NAME_MAX_LEN, "18 个汉字 + 9 字节后缀");
    }

}
