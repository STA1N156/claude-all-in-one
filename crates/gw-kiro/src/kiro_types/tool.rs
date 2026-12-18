//! 工具类型定义
//!
//! 定义 Kiro API 中工具相关的类型

use serde::{Deserialize, Serialize};

/// 工具定义
///
/// 用于在请求中定义可用的工具
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Tool {
    /// 工具规范
    pub tool_specification: ToolSpecification,
}

/// 工具规范
///
/// 定义工具的名称、描述和输入模式
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ToolSpecification {
    /// 工具名称
    pub name: String,
    /// 工具描述
    pub description: String,
    /// 输入模式（JSON Schema）
    pub input_schema: InputSchema,
}

/// 输入模式
///
/// 包装 JSON Schema 定义。当 `raw_json` 存在时（R23 原生工具档案），序列化直接写出原始
/// JSON 片段以严格保留抓包键序；反序列化或 legacy 路径下 `raw_json` 为 `None`，行为不变。
#[derive(Debug, Clone, Deserialize)]
pub struct InputSchema {
    /// JSON Schema 定义
    pub json: serde_json::Value,
    /// 可选保序原文（合法 JSON 对象字符串），仅用于保序序列化。
    #[serde(skip)]
    pub raw_json: Option<String>,
}

impl Serialize for InputSchema {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeStruct;
        let mut state = serializer.serialize_struct("InputSchema", 1)?;
        if let Some(raw) = &self.raw_json {
            if let Ok(raw_value) = serde_json::value::RawValue::from_string(raw.clone()) {
                state.serialize_field("json", &raw_value)?;
                return state.end();
            }
        }
        state.serialize_field("json", &self.json)?;
        state.end()
    }
}

impl Default for InputSchema {
    fn default() -> Self {
        Self {
            json: serde_json::json!({
                "type": "object",
                "properties": {}
            }),
            raw_json: None,
        }
    }
}

impl InputSchema {
    /// 从 JSON 值创建
    pub fn from_json(json: serde_json::Value) -> Self {
        Self {
            json,
            raw_json: None,
        }
    }

    /// 从抓包保序原文与解析值共同创建，序列化时严格保持原始键序。
    pub fn from_raw_and_json(raw_json: String, json: serde_json::Value) -> Self {
        Self {
            json,
            raw_json: Some(raw_json),
        }
    }
}

/// 工具执行结果
///
/// 用于返回工具执行的结果
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ToolResult {
    /// 工具使用 ID（与请求中的 tool_use_id 对应）
    pub tool_use_id: String,
    /// 结果内容（数组格式）
    pub content: Vec<serde_json::Map<String, serde_json::Value>>,
    /// 执行状态（"success" 或 "error"）
    #[serde(skip_serializing_if = "Option::is_none")]
    pub status: Option<String>,
    /// 是否为错误。**永不序列化上 wire**(🟢 对齐 static_flow `wire.rs:362` `skip_serializing`):
    /// 真 Kiro 客户端不发 `isError` 字段,错误信号只走 `status:"error"`。保留本字段仅供内部
    /// 按需派生 status(见 content.rs)。曾用 `skip_serializing_if=is_false` 会在出错时多发
    /// `"isError":true`——真客户端没有的字段,既是检测面也与金标准报文不一致。
    #[serde(default, skip_serializing)]
    pub is_error: bool,
}

impl ToolResult {
    /// 创建成功的工具结果
    pub fn success(tool_use_id: impl Into<String>, content: impl Into<String>) -> Self {
        let mut map = serde_json::Map::new();
        map.insert(
            "text".to_string(),
            serde_json::Value::String(content.into()),
        );

        Self {
            tool_use_id: tool_use_id.into(),
            content: vec![map],
            status: Some("success".to_string()),
            is_error: false,
        }
    }

    /// 创建错误的工具结果
    pub fn error(tool_use_id: impl Into<String>, error_message: impl Into<String>) -> Self {
        let mut map = serde_json::Map::new();
        map.insert(
            "text".to_string(),
            serde_json::Value::String(error_message.into()),
        );

        Self {
            tool_use_id: tool_use_id.into(),
            content: vec![map],
            status: Some("error".to_string()),
            is_error: true,
        }
    }
}

/// 工具使用条目
///
/// 用于历史消息中记录工具调用
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ToolUseEntry {
    /// 工具使用 ID
    pub tool_use_id: String,
    /// 工具名称
    pub name: String,
    /// 工具输入参数
    pub input: serde_json::Value,
}

impl ToolUseEntry {
    /// 创建新的工具使用条目
    pub fn new(tool_use_id: impl Into<String>, name: impl Into<String>) -> Self {
        Self {
            tool_use_id: tool_use_id.into(),
            name: name.into(),
            input: serde_json::json!({}),
        }
    }

    /// 设置输入参数
    pub fn with_input(mut self, input: serde_json::Value) -> Self {
        self.input = input;
        self
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_tool_result_success() {
        let result = ToolResult::success("tool-123", "Operation completed");

        assert!(!result.is_error);
        assert_eq!(result.status, Some("success".to_string()));
    }

    #[test]
    fn test_tool_result_error() {
        let result = ToolResult::error("tool-456", "File not found");

        assert!(result.is_error);
        assert_eq!(result.status, Some("error".to_string()));
    }

    #[test]
    fn test_tool_result_serialize() {
        let result = ToolResult::success("tool-789", "Done");
        let json = serde_json::to_string(&result).unwrap();

        assert!(json.contains("\"toolUseId\":\"tool-789\""));
        assert!(json.contains("\"status\":\"success\""));
        // is_error = false 应该被跳过
        assert!(!json.contains("isError"));
    }

    #[test]
    fn test_tool_result_error_does_not_serialize_is_error() {
        // 🟢 对齐 static_flow:即使 is_error=true 也绝不上 wire,错误只走 status:"error"。
        let result = ToolResult::error("tool-err", "boom");
        let json = serde_json::to_string(&result).unwrap();
        assert!(json.contains("\"status\":\"error\""), "错误信号应走 status");
        assert!(!json.contains("isError"), "isError 字段绝不序列化(真客户端没有)");
    }

    #[test]
    fn test_tool_use_entry() {
        let entry = ToolUseEntry::new("use-123", "read_file")
            .with_input(serde_json::json!({"path": "/test.txt"}));

        let json = serde_json::to_string(&entry).unwrap();
        assert!(json.contains("\"toolUseId\":\"use-123\""));
        assert!(json.contains("\"name\":\"read_file\""));
        assert!(json.contains("\"path\":\"/test.txt\""));
    }

    #[test]
    fn test_input_schema_default() {
        let schema = InputSchema::default();
        assert_eq!(schema.json["type"], "object");
    }
}
