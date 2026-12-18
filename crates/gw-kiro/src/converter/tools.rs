//! 工具转换：官方有限 schema 清洗、硬限制名称映射与既有上游兼容护栏。

use std::collections::HashMap;

use sha2::{Digest, Sha256};

use super::tools_schema::clean_tool_schema;
use crate::kiro_types::conversation::Message;
use crate::kiro_types::tool::{InputSchema, Tool, ToolSpecification};

/// 请求含图片时,Kiro 会拒绝带这些 JSON-schema 关键字的工具 schema(返回 400
/// "Improperly formed request")。该既有兼容护栏不随官方普通 schema 清洗改变。
const MULTIMODAL_UNSUPPORTED_SCHEMA_KEYWORDS: &[&str] = &[
    "anyOf",
    "oneOf",
    "allOf",
    "contains",
    "dependentSchemas",
    "patternProperties",
    "$defs",
    "definitions",
    "prefixItems",
    "unevaluatedProperties",
];

fn schema_contains_multimodal_unsupported_keywords(value: &serde_json::Value) -> bool {
    match value {
        serde_json::Value::Object(map) => map.iter().any(|(key, child)| {
            MULTIMODAL_UNSUPPORTED_SCHEMA_KEYWORDS.contains(&key.as_str())
                || schema_contains_multimodal_unsupported_keywords(child)
        }),
        serde_json::Value::Array(items) => items
            .iter()
            .any(schema_contains_multimodal_unsupported_keywords),
        _ => false,
    }
}

pub(super) fn apply_multimodal_tool_schema_compatibility(tools: &mut [Tool], has_images: bool) {
    if !has_images {
        return;
    }
    for tool in tools.iter_mut() {
        if schema_contains_multimodal_unsupported_keywords(
            &tool.tool_specification.input_schema.json,
        ) {
            tool.tool_specification.input_schema = InputSchema::from_json(serde_json::json!({
                "type": "object",
                "properties": {},
                "required": [],
                "additionalProperties": true
            }));
        }
    }
}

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

pub(super) fn convert_tools(
    tools: &Option<Vec<crate::anthropic_types::Tool>>,
    tool_name_map: &mut HashMap<String, String>,
    tool_repair_fields: &mut HashMap<String, std::collections::HashSet<String>>,
    modern: bool,
) -> Vec<Tool> {
    let Some(tools) = tools else {
        return Vec::new();
    };

    tools
        .iter()
        .map(|tool| {
            let mut description = tool.description.clone();
            if modern {
                // 官方 `description || name || "tool"`；空白串在 JS 中为 truthy，不另改。
                if description.is_empty() {
                    description = if tool.name.is_empty() {
                        "tool".to_string()
                    } else {
                        tool.name.clone()
                    };
                }
            } else {
                let suffix = match tool.name.as_str() {
                    "Write" => WRITE_TOOL_DESCRIPTION_SUFFIX,
                    "Edit" => EDIT_TOOL_DESCRIPTION_SUFFIX,
                    _ => "",
                };
                if !suffix.is_empty() {
                    description.push('\n');
                    description.push_str(suffix);
                }
                if description.trim().is_empty() {
                    description = format!("Client-provided tool '{}'", tool.name);
                }
            }
            if let Some((index, _)) = description.char_indices().nth(TOOL_DESCRIPTION_MAX_LEN) {
                description.truncate(index);
            }

            let wire_name = map_tool_name(&tool.name, tool_name_map);
            let repair = crate::tool_repair::array_object_fields(&tool.input_schema);
            if !repair.is_empty() {
                tool_repair_fields.insert(wire_name.clone(), repair);
            }
            let raw_schema = serde_json::to_value(&tool.input_schema).unwrap_or_else(|error| {
                tracing::warn!(tool = %tool.name, %error, "工具 schema 序列化失败，按空 schema 处理");
                serde_json::Value::Null
            });
            let schema = if modern {
                clean_tool_schema(&raw_schema)
            } else {
                super::tools_schema_legacy::normalize_json_schema(
                    super::tools_schema_legacy::strip_union_keywords(&raw_schema),
                )
            };
            let converted = Tool {
                tool_specification: ToolSpecification {
                    name: wire_name,
                    description,
                    input_schema: InputSchema::from_json(schema),
                },
            };
            stub_oversize_tool(converted)
        })
        .collect()
}

/// 单工具序列化体积上限(字节)。线上实测 38291B 被确定性 400，31KiB 留余量。
const TOOL_SPEC_MAX_BYTES: usize = 31 * 1024;

fn stub_oversize_tool(tool: Tool) -> Tool {
    let bytes = serde_json::to_string(&tool).map(|s| s.len()).unwrap_or(0);
    if bytes <= TOOL_SPEC_MAX_BYTES {
        return tool;
    }
    let name = tool.tool_specification.name;
    tracing::warn!(
        tool = %name,
        bytes,
        "单工具 schema 体积超上游限制({TOOL_SPEC_MAX_BYTES}B),已替换为同名 stub"
    );
    Tool {
        tool_specification: ToolSpecification {
            name: name.clone(),
            description: format!(
                "[参数 schema 体积({bytes}B)超上游限制已省略;请按工具名 '{name}' 的语义给出最简参数]"
            ),
            input_schema: InputSchema::from_json(serde_json::json!({
                "type": "object",
                "properties": {}
            })),
        },
    }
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
pub(super) const TOOL_DESCRIPTION_MAX_LEN: usize = 10000;

/// 仅历史端点保留的 Write/Edit 分块策略后缀。
const WRITE_TOOL_DESCRIPTION_SUFFIX: &str = "- IMPORTANT: If the content to write exceeds 150 lines, you MUST only write the first 50 lines using this tool, then use `Edit` tool to append the remaining content in chunks of no more than 50 lines each. If needed, leave a unique placeholder to help append content. Do NOT attempt to write all content at once.";
const EDIT_TOOL_DESCRIPTION_SUFFIX: &str = "- IMPORTANT: If the `new_string` content exceeds 50 lines, you MUST split it into multiple Edit calls, each replacing no more than 50 lines at a time. If used to append content, leave a unique placeholder to help append content. On the final chunk, do NOT include the placeholder.";

#[cfg(test)]
mod tests {
    use super::*;

    fn atool(name: &str, description: &str) -> crate::anthropic_types::Tool {
        crate::anthropic_types::Tool {
            tool_type: None,
            name: name.to_string(),
            description: description.to_string(),
            input_schema: HashMap::new(),
            max_uses: None,
        }
    }

    #[test]
    fn 空描述按官方回退工具名或tool() {
        let tools = Some(vec![atool("my_tool", ""), atool("", "")]);
        let mut map = HashMap::new();
        let mut repair = HashMap::new();
        let out = convert_tools(&tools, &mut map, &mut repair, true);
        assert_eq!(out[0].tool_specification.description, "my_tool");
        assert_eq!(out[1].tool_specification.description, "tool");
        let whitespace = Some(vec![atool("my_tool", "   ")]);
        let out = convert_tools(&whitespace, &mut map, &mut repair, true);
        assert_eq!(out[0].tool_specification.description, "   ");
    }

    #[test]
    fn 非空描述与write_edit均不追加私有后缀() {
        let tools = Some(vec![atool("Write", "write"), atool("Edit", "edit")]);
        let mut map = HashMap::new();
        let mut repair = HashMap::new();
        let out = convert_tools(&tools, &mut map, &mut repair, true);
        assert_eq!(out[0].tool_specification.description, "write");
        assert_eq!(out[1].tool_specification.description, "edit");
    }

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

    #[test]
    fn 历史工具路径保留旧后缀与旧联合清洗() {
        let mut tool = atool("Write", "write");
        tool.input_schema.insert(
            "properties".into(),
            serde_json::json!({"x":{"anyOf":[{"type":"string"},{"type":"number"}]}}),
        );
        let tools = Some(vec![tool]);
        let mut map = HashMap::new();
        let mut repair = HashMap::new();
        let out = convert_tools(&tools, &mut map, &mut repair, false);
        assert!(out[0].tool_specification.description.contains("IMPORTANT"));
        assert_eq!(
            out[0].tool_specification.input_schema.json["properties"]["x"]["type"],
            "string"
        );
    }

    #[test]
    fn 超体积工具保留同名stub硬护栏() {
        let mut tool = atool("mcp__lark__docx_big", "big tool");
        tool.input_schema.insert(
            "huge".to_string(),
            serde_json::Value::String("x".repeat(64 * 1024)),
        );
        let tools = Some(vec![tool]);
        let mut map = HashMap::new();
        let mut repair = HashMap::new();
        let out = convert_tools(&tools, &mut map, &mut repair, true);
        assert_eq!(out[0].tool_specification.name, "mcp__lark__docx_big");
        assert!(serde_json::to_string(&out[0]).unwrap().len() <= TOOL_SPEC_MAX_BYTES);
        assert_eq!(
            out[0].tool_specification.input_schema.json["type"],
            "object"
        );
    }

    #[test]
    fn 正常schema不进入超体积stub() {
        let mut tool = atool("Artifact", "normal desc");
        tool.input_schema.insert(
            "properties".to_string(),
            serde_json::json!({"path":{"type":"string"},"content":{"type":"string"}}),
        );
        let tools = Some(vec![tool]);
        let mut map = HashMap::new();
        let mut repair = HashMap::new();
        let out = convert_tools(&tools, &mut map, &mut repair, true);
        assert_eq!(out[0].tool_specification.description, "normal desc");
        assert_eq!(
            out[0].tool_specification.input_schema.json["properties"]["path"]["type"],
            "string"
        );
    }
}
