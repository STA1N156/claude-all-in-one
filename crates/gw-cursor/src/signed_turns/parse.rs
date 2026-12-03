//! 服务端 KV blob 分类:哪些是可成组的步骤、哪些是查说明的结果、哪些要让挂着的组作废
//! (见上级模块文档「收哪些 blob」)。

use serde_json::Value;

use super::{contains, tool_key, DYNAMIC_TOOL, LOOKUP_TOOL};

/// 查说明时没指明工具名(列出全部):收尾那步调什么工具都算查过。
pub(super) const ANY_TOOL: &str = "*";

pub(super) enum Blob {
    /// 与成组无关:user / system / 非 JSON / 客户端工具的结果 / 既没签名也不涉中转工具的节。
    Irrelevant,
    /// assistant 但不能复用(服务端自带工具、查说明与调用混在同一步):挂着的组作废。
    Breaker,
    /// 查说明的结果(role = tool,全是 `GetDynamicTools`):原始调用 id。
    LookupResult(Vec<String>),
    Step(Step),
}

pub(super) struct Step {
    pub texts: Vec<String>,
    pub thinking: Vec<String>,
    pub signed: bool,
    pub kind: StepKind,
}

pub(super) enum StepKind {
    /// 只调了 `GetDynamicTools`:原始调用 id + 查的工具名(裸名;没指明 = [`ANY_TOOL`])。
    Lookup { ids: Vec<String>, tools: Vec<String> },
    /// 收尾:只有正文/思考,或只调了客户端工具(`CallDynamicTool`)。
    /// `ids` = 进指纹的工具键;`tools` = 工具裸名;`raw_ids` 见 `Entry::raw_ids`。
    Final { ids: Vec<String>, tools: Vec<String>, raw_ids: Vec<(String, String)> },
}

/// `has_pending`:这个 Run 有挂着的组 —— 此时每个 JSON 节都要解析(没签名的纯文字收尾要提交、
/// 没签名的自带工具步骤要作废,实物里不思考的步骤**没有** `signature` 键)。
pub(super) fn classify(data: &[u8], has_pending: bool) -> Blob {
    // 便宜的前置筛:没有挂着的组时,只有带签名或涉及中转工具(两个名字都含 `DynamicTool`)的节
    // 才可能有用;别的(用户节、系统节、大段工具输出)不整段解析。
    if !data.starts_with(b"{")
        || !(has_pending || contains(data, b"\"signature\"") || contains(data, b"DynamicTool"))
    {
        return Blob::Irrelevant;
    }
    let Ok(v) = serde_json::from_slice::<Value>(data) else {
        return Blob::Irrelevant;
    };
    match v.get("role").and_then(Value::as_str) {
        Some("assistant") => assistant(&v),
        Some("tool") => tool(&v),
        _ => Blob::Irrelevant,
    }
}

fn bare(name: &str) -> String {
    name.strip_prefix(crate::chat::MCP_FULL_PREFIX).unwrap_or(name).to_string()
}

fn assistant(v: &Value) -> Blob {
    let Some(parts) = v.get("content").and_then(Value::as_array) else {
        return Blob::Irrelevant;
    };
    let (mut texts, mut thinking, mut signed) = (Vec::new(), Vec::new(), false);
    let (mut lookup_ids, mut lookup_tools) = (Vec::new(), Vec::new());
    let (mut ids, mut tools, mut raw_ids) = (Vec::new(), Vec::new(), Vec::new());
    for p in parts {
        match p.get("type").and_then(Value::as_str).unwrap_or("") {
            "reasoning" => {
                if p.get("signature").and_then(Value::as_str).is_some_and(|s| !s.trim().is_empty()) {
                    signed = true;
                }
                if let Some(t) = p.get("text").and_then(Value::as_str).filter(|t| !t.is_empty()) {
                    thinking.push(t.to_string());
                }
            }
            "text" => {
                if let Some(t) = p.get("text").and_then(Value::as_str) {
                    texts.push(t.to_string());
                }
            }
            "tool-call" => {
                let Some(raw) = p.get("toolCallId").and_then(Value::as_str) else {
                    return Blob::Breaker;
                };
                let tool = p.pointer("/args/toolName").and_then(Value::as_str);
                match p.get("toolName").and_then(Value::as_str) {
                    Some(LOOKUP_TOOL) => {
                        lookup_ids.push(raw.to_string());
                        lookup_tools.push(tool.map_or_else(|| ANY_TOOL.to_string(), bare));
                    }
                    Some(DYNAMIC_TOOL) => {
                        let client = crate::chat::client_tool_id(raw);
                        if client.is_empty() {
                            return Blob::Breaker;
                        }
                        let name = tool.unwrap_or("");
                        ids.push(tool_key(&client, name));
                        tools.push(bare(name));
                        if client != raw {
                            raw_ids.push((client, raw.to_string()));
                        }
                    }
                    // 服务端自带工具:客户端那边被翻成了别的工具,原样复用对不上。
                    _ => return Blob::Breaker,
                }
            }
            _ => {}
        }
    }
    let kind = match (lookup_ids.is_empty(), ids.is_empty()) {
        (false, false) => return Blob::Breaker,
        (false, true) => StepKind::Lookup { ids: lookup_ids, tools: lookup_tools },
        (true, _) => StepKind::Final { ids, tools, raw_ids },
    };
    Blob::Step(Step { texts, thinking, signed, kind })
}

fn tool(v: &Value) -> Blob {
    let Some(parts) = v.get("content").and_then(Value::as_array) else {
        return Blob::Irrelevant;
    };
    let mut ids = Vec::new();
    for p in parts {
        let is_lookup = p.get("type").and_then(Value::as_str) == Some("tool-result")
            && p.get("toolName").and_then(Value::as_str) == Some(LOOKUP_TOOL);
        match p.get("toolCallId").and_then(Value::as_str) {
            Some(id) if is_lookup => ids.push(id.to_string()),
            _ => return Blob::Irrelevant,
        }
    }
    if ids.is_empty() {
        Blob::Irrelevant
    } else {
        Blob::LookupResult(ids)
    }
}
