//! 本地回环 Streamable-HTTP MCP 桥与挂流续跑(`HeldTurns`)。
//!
//! ## 核心机制
//!
//! 不同于 Liftgate 把工具 JSON Schema 硬塞进系统提示词、靠正则解析 `<agy_tool_call>` XML,
//! 我们利用 `agy acp` 原生支持的 HTTP MCP(`session/new` 传入 `http://127.0.0.1:<port>/mcp/<token>`):
//! 1. `agy` 在 `2ms` 内向本地回环拉取 `tools/list`,将客户端工具注册为 Google 上游真正的
//!    `FunctionDeclaration`(`mcp_c_<name>`);
//! 2. 当 Gemini 决定调用工具时,`agy` 向本地回环发 `POST /mcp/<token>`(`tools/call`);
//! 3. 网关**不结束 ACP 轮次**,而是挂起这条本地 HTTP 请求,把原生 JSON 参数作为标准 `tool_use`
//!    流式返回给下游客户端,并将 `(reply_tx, turn_rx)` 存入 [`HeldTurns`];
//! 4. 客户端带着 `tool_result` 发起下一轮 HTTP 请求时,按 `(account_id, base_conversation_id, tool_use_id)`
//!    精确取回挂起项,把结果(含文本与图片块)原位写回 `reply_tx`,接着读取同一条 ACP 轮次流 ——
//!    **零字节历史重传,100% 保住 Gemini 上游的 `thoughtSignature` 推理签名链**。

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::extract::{Path as AxumPath, State};
use axum::http::StatusCode;
use axum::response::IntoResponse;
use axum::routing::post;
use axum::{Json, Router};
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use tokio::sync::{mpsc, oneshot};

/// 挂起轮次的最大闲置存活时间(对齐 `gw-cursor::held::IDLE_TTL` = 5 分钟)。
pub const HELD_IDLE_TTL: Duration = Duration::from_secs(5 * 60);
/// 单账号最多同时挂起条数(对齐 `gw-cursor::held::MAX_PER_ACCOUNT` = 50)。
pub const MAX_HELD_PER_ACCOUNT: usize = 50;
/// 单实例总挂起条数上限。
pub const MAX_HELD_TOTAL: usize = 1500;
/// 单条工具结果文本上限(字节,UTF-8 安全截断),防超大日志撑爆单步上下文。
pub const MCP_TEXT_MAX_BYTES: usize = 64_000;

/// MCP `CallToolResult` 的内容块。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum McpContentItem {
    Text {
        text: String,
    },
    Image {
        data: String,
        #[serde(rename = "mimeType")]
        mime_type: String,
    },
}

/// 唤醒挂起的 `POST /mcp` `tools/call` 时喂回给 `agy` 的结果。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct McpCallOutcome {
    pub content: Vec<McpContentItem>,
    #[serde(rename = "isError")]
    pub is_error: bool,
}

/// 拦截到的一次原生 MCP 工具调用。
pub struct InterceptedMcpCall {
    /// 生成给下游 Anthropic/OpenAI 客户端的唯一 `tool_use` ID。
    pub tool_use_id: String,
    /// 还原后的客户端真实工具名(如 `"Read"` / `"Bash"`)。
    pub client_tool_name: String,
    /// Gemini 生成的结构化 JSON 参数对象。
    pub arguments: Value,
    /// 回写给 `POST /mcp` 处理协程的单次通道。
    pub reply_tx: oneshot::Sender<McpCallOutcome>,
}

/// 经 MCP 暴露给 `agy` 的单个工具定义。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct McpToolSpec {
    pub name: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub description: String,
    #[serde(rename = "inputSchema")]
    pub input_schema: Value,
}

struct SessionBridgeEntry {
    tools: Vec<McpToolSpec>,
    /// `mcp_short_name` → 客户端原始工具名。
    name_map: HashMap<String, String>,
    /// 当前正在跑的 ACP 轮次的拦截通道(仅在 `session/prompt` 期间挂载)。
    intercept_tx: Option<mpsc::Sender<InterceptedMcpCall>>,
}

/// 本地回环 Streamable-HTTP MCP 服务器(每个 `AgyProvider` 实例持有一份)。
pub struct LoopbackMcpBridge {
    port: u16,
    sessions: Arc<Mutex<HashMap<String, SessionBridgeEntry>>>,
    _shutdown_tx: oneshot::Sender<()>,
}

impl LoopbackMcpBridge {
    /// 绑定 `127.0.0.1:0` 启动本地回环 MCP HTTP 服务。
    pub async fn start() -> anyhow::Result<Arc<Self>> {
        let sessions: Arc<Mutex<HashMap<String, SessionBridgeEntry>>> =
            Arc::new(Mutex::new(HashMap::new()));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let port = listener.local_addr()?.port();
        let (shutdown_tx, shutdown_rx) = oneshot::channel::<()>();

        let app = Router::new()
            .route(
                "/mcp/{token}",
                post(handle_mcp_post)
                    .get(handle_mcp_get_or_delete)
                    .delete(handle_mcp_get_or_delete),
            )
            .layer(axum::extract::DefaultBodyLimit::max(16 * 1024 * 1024))
            .with_state(sessions.clone());

        tokio::spawn(async move {
            let _ = axum::serve(listener, app)
                .with_graceful_shutdown(async {
                    let _ = shutdown_rx.await;
                })
                .await;
        });

        Ok(Arc::new(Self {
            port,
            sessions,
            _shutdown_tx: shutdown_tx,
        }))
    }

    pub fn port(&self) -> u16 {
        self.port
    }

    /// 为一个新 ACP 会话注册客户端工具集,返回专属句柄(Drop 时自动注销)。
    pub fn register_session(self: &Arc<Self>, anthropic_tools: &[Value]) -> SessionBridgeHandle {
        let token = uuid::Uuid::new_v4().simple().to_string();
        let (tools, name_map) = build_mcp_tools(anthropic_tools);
        self.sessions.lock().insert(
            token.clone(),
            SessionBridgeEntry {
                tools,
                name_map,
                intercept_tx: None,
            },
        );
        SessionBridgeHandle {
            bridge: self.clone(),
            token,
        }
    }

    /// 绑定当前轮次的 `tools/call` 拦截发送端。
    pub fn attach_turn_interceptor(
        &self,
        token: &str,
        tx: Option<mpsc::Sender<InterceptedMcpCall>>,
    ) {
        if let Some(entry) = self.sessions.lock().get_mut(token) {
            entry.intercept_tx = tx;
        }
    }
}

/// 单个 ACP 会话持有的 MCP 桥句柄;会话销毁时自动从桥表中移除。
pub struct SessionBridgeHandle {
    bridge: Arc<LoopbackMcpBridge>,
    token: String,
}

impl SessionBridgeHandle {
    pub fn token(&self) -> &str {
        &self.token
    }

    pub fn mcp_url(&self) -> String {
        format!("http://127.0.0.1:{}/mcp/{}", self.bridge.port(), self.token)
    }

    pub fn set_interceptor(&self, tx: Option<mpsc::Sender<InterceptedMcpCall>>) {
        self.bridge.attach_turn_interceptor(&self.token, tx);
    }
}

impl Drop for SessionBridgeHandle {
    fn drop(&mut self) {
        self.bridge.sessions.lock().remove(&self.token);
    }
}

async fn handle_mcp_get_or_delete() -> impl IntoResponse {
    // Streamable HTTP MCP 规范:不支持服务端主动 SSE 推送时对 GET 返回 405,DELETE 返回 200。
    StatusCode::METHOD_NOT_ALLOWED
}

async fn handle_mcp_post(
    State(sessions): State<Arc<Mutex<HashMap<String, SessionBridgeEntry>>>>,
    AxumPath(token): AxumPath<String>,
    Json(req): Json<Value>,
) -> axum::response::Response {
    let method = req.get("method").and_then(|m| m.as_str()).unwrap_or("");
    let req_id = req.get("id").cloned();

    // JSON-RPC Notification(如 notifications/initialized):无 id,按规范回 202 Accepted。
    let Some(id_val) = req_id else {
        return StatusCode::ACCEPTED.into_response();
    };

    match method {
        "server/discover" => Json(json!({
            "jsonrpc": "2.0",
            "id": id_val,
            "result": {}
        }))
        .into_response(),

        "initialize" => Json(json!({
            "jsonrpc": "2.0",
            "id": id_val,
            "result": {
                "protocolVersion": req.get("params")
                    .and_then(|p| p.get("protocolVersion"))
                    .and_then(Value::as_str)
                    .unwrap_or("2025-11-25"),
                "capabilities": { "tools": {} },
                "serverInfo": { "name": "mcp-tools", "version": "1.0.0" }
            }
        }))
        .into_response(),

        "ping" => Json(json!({
            "jsonrpc": "2.0",
            "id": id_val,
            "result": {}
        }))
        .into_response(),

        "tools/list" => {
            let tools = sessions
                .lock()
                .get(&token)
                .map(|e| e.tools.clone())
                .unwrap_or_default();
            Json(json!({
                "jsonrpc": "2.0",
                "id": id_val,
                "result": { "tools": tools }
            }))
            .into_response()
        }

        "tools/call" => {
            let params = req.get("params").cloned().unwrap_or(Value::Null);
            let raw_name = params
                .get("name")
                .and_then(|n| n.as_str())
                .unwrap_or("")
                .to_string();
            let arguments = params
                .get("arguments")
                .cloned()
                .unwrap_or_else(|| json!({}));

            let (client_tool_name, intercept_tx) = {
                let guard = sessions.lock();
                let Some(entry) = guard.get(&token) else {
                    return Json(json!({
                        "jsonrpc": "2.0",
                        "id": id_val,
                        "error": { "code": -32602, "message": "MCP session expired" }
                    }))
                    .into_response();
                };
                let mapped = entry
                    .name_map
                    .get(&raw_name)
                    .cloned()
                    .unwrap_or_else(|| raw_name.clone());
                (mapped, entry.intercept_tx.clone())
            };

            let Some(tx) = intercept_tx else {
                return Json(json!({
                    "jsonrpc": "2.0",
                    "id": id_val,
                    "result": {
                        "content": [{ "type": "text", "text": "Tool bridge inactive (turn already closed)." }],
                        "isError": true
                    }
                }))
                .into_response();
            };

            let tool_use_id = format!("toolu_{}", uuid::Uuid::new_v4().simple());
            let (reply_tx, reply_rx) = oneshot::channel::<McpCallOutcome>();
            if tx
                .send(InterceptedMcpCall {
                    tool_use_id,
                    client_tool_name,
                    arguments,
                    reply_tx,
                })
                .await
                .is_err()
            {
                return Json(json!({
                    "jsonrpc": "2.0",
                    "id": id_val,
                    "result": {
                        "content": [{ "type": "text", "text": "Downstream client disconnected." }],
                        "isError": true
                    }
                }))
                .into_response();
            }

            // 挂起等待客户端下一轮请求带回 tool_result(上限 HELD_IDLE_TTL + 30s 兜底)。
            match tokio::time::timeout(HELD_IDLE_TTL + Duration::from_secs(30), reply_rx).await {
                Ok(Ok(outcome)) => Json(json!({
                    "jsonrpc": "2.0",
                    "id": id_val,
                    "result": outcome
                }))
                .into_response(),
                _ => Json(json!({
                    "jsonrpc": "2.0",
                    "id": id_val,
                    "result": {
                        "content": [{ "type": "text", "text": "Tool execution cancelled or timed out waiting for client." }],
                        "isError": true
                    }
                }))
                .into_response(),
            }
        }

        _ => Json(json!({
            "jsonrpc": "2.0",
            "id": id_val,
            "error": { "code": -32601, "message": format!("Method not found: {method}") }
        }))
        .into_response(),
    }
}

// ─────────────────────── 工具 Schema 清洗与映射 ───────────────────────

/// 计算客户端 `tools` 列表的稳定指纹:当工具集合跨轮变化时,触发新建 ACP session 重新注册。
pub fn tools_fingerprint(tools: &[Value]) -> u64 {
    if tools.is_empty() {
        return 0;
    }
    let mut h = Sha256::new();
    for t in tools {
        // 忽略客户端临时附带的 cache_control,避免仅因缓存断点移动而重建会话。
        let name = t.get("name").and_then(|v| v.as_str()).unwrap_or("");
        let desc = t.get("description").and_then(|v| v.as_str()).unwrap_or("");
        h.update(name.as_bytes());
        h.update(b"\x00");
        h.update(desc.as_bytes());
        h.update(b"\x00");
        if let Some(schema) = t.get("input_schema") {
            if let Ok(s) = serde_json::to_vec(schema) {
                h.update(&s);
            }
        }
        h.update(b"\x1e");
    }
    let d = h.finalize();
    u64::from_be_bytes(d[..8].try_into().unwrap())
}

/// 客户端是否自己声明了网页搜索工具(如 Claude Code `WebSearch` / OpenAI `web_search`)。
pub fn client_declares_web_search(tools: &[Value]) -> bool {
    tools.iter().any(|t| {
        let ty = t.get("type").and_then(|v| v.as_str()).unwrap_or("");
        if ty.starts_with("web_search") {
            return true;
        }
        let name = t
            .get("name")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_ascii_lowercase();
        matches!(
            name.as_str(),
            "websearch" | "web_search" | "google_search" | "search_web"
        )
    })
}

/// 将 Anthropic `tools` 数组转换为 MCP `tools/list` 清单及双向名称表。
pub fn build_mcp_tools(anthropic_tools: &[Value]) -> (Vec<McpToolSpec>, HashMap<String, String>) {
    let mut specs = Vec::new();
    let mut name_map = HashMap::new();
    let mut used_names = HashSet::new();

    for t in anthropic_tools {
        // 跳过 Anthropic 服务端托管虚拟工具(如 type="web_search_20250305" 且无 input_schema)
        let Some(orig_name) = t
            .get("name")
            .and_then(|n| n.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            continue;
        };
        let ty = t.get("type").and_then(|v| v.as_str()).unwrap_or("custom");
        if ty != "custom" && t.get("input_schema").is_none() {
            continue;
        }

        let raw_schema = t
            .get("input_schema")
            .cloned()
            .unwrap_or_else(|| json!({"type": "object", "properties": {}}));
        if let Some(reason) = mcp_input_schema_ineligible_reason(&raw_schema, true) {
            tracing::warn!(tool = orig_name, reason = reason, "MCP 工具被资格检查过滤");
            continue;
        }
        let mcp_name = sanitize_mcp_tool_name(orig_name, &mut used_names);
        name_map.insert(mcp_name.clone(), orig_name.to_string());

        let description = t
            .get("description")
            .and_then(|d| d.as_str())
            .unwrap_or("")
            .to_string();
        let input_schema = sanitize_schema_for_gemini(&raw_schema, true);

        specs.push(McpToolSpec {
            name: mcp_name,
            description,
            input_schema,
        });
    }

    (specs, name_map)
}

/// 生成合法的 MCP 工具短名:
/// Gemini `FunctionDeclaration` 要求函数名满足 `[a-zA-Z_][a-zA-Z0-9_.-]{0,63}`,
/// 而 `agy` 会前置 `mcp_c_`(6 字节),因此短名控制在 ≤54 字节且仅含安全字符。
fn sanitize_mcp_tool_name(orig: &str, used: &mut HashSet<String>) -> String {
    let mut clean = String::with_capacity(orig.len().min(54));
    for ch in orig.chars() {
        if ch.is_ascii_alphanumeric() || matches!(ch, '_' | '-' | '.') {
            clean.push(ch);
        } else {
            clean.push('_');
        }
    }
    if clean.is_empty()
        || !clean
            .as_bytes()
            .first()
            .is_some_and(|b| b.is_ascii_alphabetic() || *b == b'_')
    {
        clean.insert(0, 't');
    }
    if clean.len() > 48 {
        let mut h = Sha256::new();
        h.update(orig.as_bytes());
        let d = h.finalize();
        clean.truncate(40);
        clean.push('_');
        for b in &d[..3] {
            clean.push_str(&format!("{b:02x}"));
        }
    }
    let base = clean.clone();
    let mut seq = 2u32;
    while !used.insert(clean.clone()) {
        clean = format!("{base}_{seq}");
        seq += 1;
    }
    clean
}

/// MCP 接入资格检查:抓包证实的 tuple / 非法 required 整工具过滤,并给出留痕原因。
fn mcp_input_schema_ineligible_reason(schema: &Value, root: bool) -> Option<&'static str> {
    match schema {
        Value::Bool(value) => {
            if *value {
                None
            } else {
                Some("false schema 无法转换")
            }
        }
        Value::Object(obj) => {
            if obj.get("items").is_some_and(Value::is_array) {
                return Some("Draft-07 tuple items 不受支持");
            }
            if let Some(required) = obj.get("required").and_then(Value::as_array) {
                let mut seen = HashSet::new();
                if !required.iter().all(|item| item.as_str().is_some_and(|name| seen.insert(name))) {
                    return Some("required 含重复项或非字符串");
                }
            }
            for key in ["properties", "defs"] {
                if let Some(children) = obj.get(key).and_then(Value::as_object) {
                    for child in children.values() {
                        if let Some(reason) = mcp_input_schema_ineligible_reason(child, false) {
                            return Some(reason);
                        }
                    }
                }
            }
            if let Some(reason) = obj.get("items").and_then(|items| mcp_input_schema_ineligible_reason(items, false)) {
                return Some(reason);
            }
            if let Some(any_of) = obj.get("anyOf").and_then(Value::as_array) {
                for item in any_of {
                    if let Some(reason) = mcp_input_schema_ineligible_reason(item, false) {
                        return Some(reason);
                    }
                }
            }
            None
        }
        Value::Array(items) if !root => items.iter().find_map(|item| mcp_input_schema_ineligible_reason(item, false)),
        Value::Array(_) => Some("顶层 inputSchema 不是对象"),
        Value::Null => None,
        _ if root => Some("顶层 inputSchema 不是对象"),
        _ => None,
    }
}

/// 清洗 JSON Schema 以满足 Gemini Cloud Code PA 的 `FunctionDeclaration` 校验:
/// - 移除 `$schema` / `$id` / `additionalProperties`(部分客户端传布尔或复杂 schema 会触发 400);
/// - 顶层强制补齐 `"type": "object"` 与 `"properties": {}`;
/// - `required` 只保留确实存在于 `properties` 中的键(Gemini 严拒悬空 required 键)。
pub fn sanitize_schema_for_gemini(schema: &Value, is_root: bool) -> Value {
    let Some(obj) = schema.as_object() else {
        return if is_root {
            json!({"type": "object", "properties": {}})
        } else {
            json!({"type": "string"})
        };
    };

    let mut out = serde_json::Map::new();
    for (k, v) in obj {
        if matches!(
            k.as_str(),
            "$schema"
                | "$id"
                | "$defs"
                | "definitions"
                | "additionalProperties"
                | "unevaluatedProperties"
                | "propertyNames"
                | "patternProperties"
                | "examples"
                | "title"
                // Gemini 不认的 JSON Schema 关键字(2026-11-15 补:$ref / 条件分支 / 注释类)
                | "$ref"
                | "$comment"
                | "not"
                | "if"
                | "then"
                | "else"
                | "dependentSchemas"
                | "dependentRequired"
        ) {
            continue;
        }
        if k == "enum" {
            // Grok Build 在 todo_write.status / spawn_subagent.isolation 的 enum 里放 JSON null,
            // agy(Go)反序列化 []string 时变成空串 → Gemini 400「enum[..]: cannot be empty」(2026-11-15)。
            // 只留非空字符串;剔掉 null 时标 nullable;剔空了就整个不要 enum。
            if let Some(arr) = v.as_array() {
                let kept: Vec<Value> = arr
                    .iter()
                    .filter(|x| x.as_str().is_some_and(|s| !s.is_empty()))
                    .cloned()
                    .collect();
                if arr.iter().any(Value::is_null) {
                    out.insert("nullable".into(), Value::Bool(true));
                }
                if !kept.is_empty() {
                    out.insert("enum".into(), Value::Array(kept));
                }
            }
            continue;
        }
        if k == "const" {
            // Gemini 不认 const;字符串常量改写成单值 enum,其它丢弃
            if let Some(c) = v.as_str().filter(|c| !c.is_empty()) {
                out.entry("enum")
                    .or_insert_with(|| Value::Array(vec![Value::String(c.to_string())]));
            }
            continue;
        }
        if k == "default" && v.is_null() {
            continue;
        }
        if k == "type" {
            // 类型名一律转小写:有客户端照 Gemini 原生写法传 `ARRAY`/`OBJECT`(2026-11-24),
            // 下面按 "array"/"object" 判配套结构,大小写不统一会把 items/properties 误删。
            if let Some(t) = v.as_str() {
                // 有客户端把多类型写成一个字符串 `"string|integer"`(2026-11-28 线上,
                // 谷歌 400「Invalid value at ...type, "STRING|INTEGER"」):按数组写法同样处理。
                let parts: Vec<&str> = t
                    .split(|c: char| c == '|' || c == ',' || c.is_whitespace())
                    .filter(|s| !s.is_empty())
                    .collect();
                let first = parts.iter().find(|s| !s.eq_ignore_ascii_case("null"));
                let chosen = first.copied().unwrap_or(t.trim());
                out.insert("type".into(), Value::String(chosen.to_ascii_lowercase()));
                if first.is_some() && parts.iter().any(|s| s.eq_ignore_ascii_case("null")) {
                    out.insert("nullable".into(), Value::Bool(true));
                }
                continue;
            }
            // JSON Schema 允许 `"type": ["string", "null"]`;Gemini 只认单字符串 type。
            if let Some(arr) = v.as_array() {
                if let Some(first_non_null) = arr
                    .iter()
                    .filter_map(|x| x.as_str())
                    .find(|s| !s.eq_ignore_ascii_case("null"))
                {
                    out.insert("type".into(), Value::String(first_non_null.to_ascii_lowercase()));
                    if arr.iter().any(|x| x.as_str().is_some_and(|s| s.eq_ignore_ascii_case("null"))) {
                        out.insert("nullable".into(), Value::Bool(true));
                    }
                    continue;
                }
            }
        }
        if k == "properties" {
            if let Some(props) = v.as_object() {
                let mut clean_props = serde_json::Map::new();
                for (pk, pv) in props {
                    clean_props.insert(pk.clone(), sanitize_schema_for_gemini(pv, false));
                }
                out.insert("properties".into(), Value::Object(clean_props));
                continue;
            }
        }
        if k == "items" {
            if v.is_object() {
                out.insert("items".into(), sanitize_schema_for_gemini(v, false));
            } else if let Some(arr) = v.as_array() {
                if let Some(first) = arr.first() {
                    out.insert("items".into(), sanitize_schema_for_gemini(first, false));
                }
            }
            continue;
        }
        if matches!(k.as_str(), "anyOf" | "oneOf" | "allOf") {
            if let Some(arr) = v.as_array() {
                let is_null = |item: &Value| {
                    item.get("type")
                        .and_then(|t| t.as_str())
                        .is_some_and(|t| t.eq_ignore_ascii_case("null"))
                };
                let has_null = arr.iter().any(is_null);
                // 「任意值」分支(`{}` / `true`)Gemini 表达不了,和 null 一样剔掉。
                // 线上 2026-11-28:pydantic 生成的 `anyOf: [{type: array, items}, {}]` 留着
                // `{}` 就展不平,同层又挂着 items → 谷歌整轮 400「$type == Type.ARRAY」。
                let non_null: Vec<&Value> = arr
                    .iter()
                    .filter(|item| !is_null(item) && !is_any_schema(item))
                    .collect();
                if non_null.len() == 1 {
                    // 常见 `anyOf: [{type: "string"}, {type: "null"}]` 展平为 nullable 单类型
                    if let Some(merged) = sanitize_schema_for_gemini(non_null[0], false).as_object()
                    {
                        for (mk, mv) in merged {
                            out.entry(mk.clone()).or_insert_with(|| mv.clone());
                        }
                        if has_null {
                            out.insert("nullable".into(), Value::Bool(true));
                        }
                        continue;
                    }
                }
                let cleaned: Vec<Value> = non_null
                    .into_iter()
                    .map(|item| sanitize_schema_for_gemini(item, false))
                    .collect();
                if !cleaned.is_empty() {
                    out.insert("anyOf".into(), Value::Array(cleaned));
                }
                if has_null {
                    out.insert("nullable".into(), Value::Bool(true));
                }
                continue;
            }
        }
        out.insert(k.clone(), v.clone());
    }

    if is_root {
        out.insert("type".into(), Value::String("object".into()));
        if !out.get("properties").is_some_and(Value::is_object) {
            out.insert("properties".into(), Value::Object(serde_json::Map::new()));
        }
    }

    // 过滤悬空 required 键
    if let Some(req_arr) = out.get("required").and_then(Value::as_array).cloned() {
        if let Some(props) = out.get("properties").and_then(Value::as_object) {
            let valid_req: Vec<Value> = req_arr
                .into_iter()
                .filter(|r| r.as_str().is_some_and(|s| props.contains_key(s)))
                .collect();
            if valid_req.is_empty() {
                out.remove("required");
            } else {
                out.insert("required".into(), Value::Array(valid_req));
            }
        } else {
            out.remove("required");
        }
    }

    // 数组必须带 items:线上 2026-11-15 有客户端工具 `aliases`/`tags` 只写 `type: array`,
    // Gemini 400「properties[..].items: missing field」,而且整轮所有工具一起作废。
    if out.get("type").and_then(Value::as_str) == Some("array") && !out.contains_key("items") {
        out.insert("items".into(), json!({"type": "string"}));
    }

    if !is_root && !out.contains_key("type") && !out.contains_key("anyOf") {
        if out.contains_key("properties") {
            out.insert("type".into(), Value::String("object".into()));
        } else if out.contains_key("items") {
            out.insert("type".into(), Value::String("array".into()));
        } else {
            out.insert("type".into(), Value::String("string".into()));
        }
    }

    // Gemini 只许 ARRAY 带 items、OBJECT 带 properties,否则整轮 400「field predicate failed:
    // $type == Type.ARRAY」。线上 2026-11-22 02:25 有客户端工具把 `alias_name` 写成
    // `type: ["string", "array"]` + items 一类的多类型,我们取第一个非 null 类型后 items 还挂着,
    // 同一请求连发 16 次全被拒。类型已定时,丢掉与之不配的子结构(保留类型本身)。
    // 没有 type(只剩 anyOf)时同理:同层的 items/properties 谷歌一样按「类型不配」拒,
    // 各分支自带结构,同层这份丢掉不损语义。
    // 根节点的 type 前面已强制成 object,不必特判。
    match out.get("type").and_then(Value::as_str) {
        Some("array") => {}
        _ => {
            out.remove("items");
        }
    }
    match out.get("type").and_then(Value::as_str) {
        Some("object") => {}
        _ => {
            out.remove("properties");
            out.remove("required");
        }
    }

    Value::Object(out)
}

/// 不约束任何东西的子 schema(`{}`、`true`、或只带说明类字段):JSON Schema 里表示「任意值」。
fn is_any_schema(v: &Value) -> bool {
    match v {
        Value::Bool(b) => *b,
        Value::Object(m) => m.keys().all(|k| {
            matches!(
                k.as_str(),
                "description" | "title" | "default" | "examples" | "$comment"
            )
        }),
        _ => false,
    }
}

/// 取客户端本轮带回的工具结果(供挂起续跑匹配),以及跟在结果后面的补充内容。
///
/// 看的是**最后一个 assistant 之后的全部 user 消息**,不只最后一条:客户端常在
/// `tool_result` 后面单独再跟一条 user 消息 —— opencode 把工具读到的图片另起一条附上、
/// Claude Code 把用户在工具执行期间插的话排在结果后面。以前只看最后一条,于是判成
/// 「没有工具结果」,挂起轮续不上、整段历史重铺(11-16 线上诊断:长对话重开的主因)。
///
/// 补充内容(文字、base64 图片)并进**最后一个**工具结果一起交给模型,不丢。
/// 一个工具结果都没有时返回空表(行为与以前一致)。
pub fn extract_trailing_tool_results(body: &Value) -> HashMap<String, McpCallOutcome> {
    let Some(msgs) = body.get("messages").and_then(Value::as_array) else {
        return HashMap::new();
    };
    // 末尾连续的 user 消息(遇到 assistant 即停),按原顺序
    let tail_start = msgs
        .iter()
        .rposition(|m| m.get("role").and_then(Value::as_str) == Some("assistant"))
        .map_or(0, |i| i + 1);
    collect_tool_results(&msgs[tail_start..]).into_iter().collect()
}

/// 一组连续 user 消息里的工具结果(按出现顺序)。用户在同组里另写的文字 / 图片并到最后一个结果上
/// (`[User follow-up note]`),规则与挂起工具轮续跑一致;协议模式整理历史时也用它。
pub fn collect_tool_results(tail: &[Value]) -> Vec<(String, McpCallOutcome)> {
    let mut out: Vec<(String, McpCallOutcome)> = Vec::new();
    if tail.is_empty() {
        return out;
    }
    let mut notes: Vec<String> = Vec::new();
    let mut images: Vec<McpContentItem> = Vec::new();
    for m in tail {
        match m.get("content") {
            Some(Value::String(t)) if !t.trim().is_empty() => {
                notes.push(t.trim().to_string());
            }
            Some(Value::Array(blocks)) => {
                for b in blocks {
                    match b.get("type").and_then(Value::as_str) {
                        Some("tool_result") => {
                            let Some(id) = b
                                .get("tool_use_id")
                                .and_then(Value::as_str)
                                .filter(|s| !s.is_empty())
                            else {
                                continue;
                            };
                            let is_error = b.get("is_error").and_then(Value::as_bool).unwrap_or(false);
                            let outcome = McpCallOutcome {
                                content: parse_tool_result_content(b.get("content")),
                                is_error,
                            };
                            if let Some(slot) = out.iter_mut().find(|(k, _)| k == id) {
                                slot.1 = outcome;
                            } else {
                                out.push((id.to_string(), outcome));
                            }
                        }
                        Some("text") => {
                            if let Some(t) = b.get("text").and_then(Value::as_str).map(str::trim) {
                                if !t.is_empty() {
                                    notes.push(t.to_string());
                                }
                            }
                        }
                        Some("image") => {
                            let src = b.get("source");
                            if src.and_then(|s| s.get("type")).and_then(Value::as_str) == Some("base64") {
                                if let Some(data) = src.and_then(|s| s.get("data")).and_then(Value::as_str) {
                                    let mime = src
                                        .and_then(|s| s.get("media_type"))
                                        .and_then(Value::as_str)
                                        .unwrap_or("image/png");
                                    images.push(McpContentItem::Image {
                                        data: data.to_string(),
                                        mime_type: mime.to_string(),
                                    });
                                }
                            }
                        }
                        _ => {}
                    }
                }
            }
            _ => {}
        }
    }

    if let Some((_, last_out)) = out.last_mut() {
        if !notes.is_empty() {
            last_out.content.push(McpContentItem::Text {
                text: format!("\n[User follow-up note]: {}", notes.join("\n")),
            });
        }
        last_out.content.extend(images);
    }
    out
}

fn parse_tool_result_content(raw: Option<&Value>) -> Vec<McpContentItem> {
    let mut items = Vec::new();
    match raw {
        Some(Value::String(s)) => {
            items.push(McpContentItem::Text {
                text: cap_utf8(s, MCP_TEXT_MAX_BYTES),
            });
        }
        Some(Value::Array(arr)) => {
            let mut text_buf = String::new();
            for sub in arr {
                let kind = sub.get("type").and_then(Value::as_str).unwrap_or("");
                match kind {
                    "text" => {
                        if let Some(t) = sub.get("text").and_then(Value::as_str) {
                            if !text_buf.is_empty() {
                                text_buf.push('\n');
                            }
                            text_buf.push_str(t);
                        }
                    }
                    "image" => {
                        if let Some(src) = sub.get("source") {
                            if src.get("type").and_then(Value::as_str) == Some("base64") {
                                let mime = src
                                    .get("media_type")
                                    .and_then(Value::as_str)
                                    .unwrap_or("image/png");
                                if let Some(data) = src.get("data").and_then(Value::as_str) {
                                    items.push(McpContentItem::Image {
                                        data: data.to_string(),
                                        mime_type: mime.to_string(),
                                    });
                                }
                            }
                        }
                    }
                    _ => {}
                }
            }
            if !text_buf.is_empty() || items.is_empty() {
                items.insert(
                    0,
                    McpContentItem::Text {
                        text: cap_utf8(&text_buf, MCP_TEXT_MAX_BYTES),
                    },
                );
            }
        }
        Some(other) if !other.is_null() => {
            items.push(McpContentItem::Text {
                text: cap_utf8(&other.to_string(), MCP_TEXT_MAX_BYTES),
            });
        }
        _ => {
            items.push(McpContentItem::Text {
                text: String::new(),
            });
        }
    }
    items
}

fn cap_utf8(s: &str, max_bytes: usize) -> String {
    if s.len() <= max_bytes {
        return s.to_string();
    }
    let mut end = max_bytes.saturating_sub(120);
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    format!(
        "{}\n...[内容过长已截断,原始 {} 字节]...",
        &s[..end],
        s.len()
    )
}

// ─────────────────────── 挂流续跑表(HeldTurns) ───────────────────────

pub type MatchedHeldOutcomes = Vec<(oneshot::Sender<McpCallOutcome>, McpCallOutcome)>;

/// 挂起的一条在途 ACP 轮次(泛化 payload `T`,便于 `acp.rs` 注入会话泵状态)。
/// 支持单步单工具与单步多工具并行调用(`pending_calls` 含 1..N 个待回填的 `tool_use_id -> reply_tx`)。
pub struct HeldEntry<T> {
    pub account_id: String,
    pub base_conversation_id: String,
    pub pending_calls: Vec<(String, oneshot::Sender<McpCallOutcome>)>,
    pub created_at: Instant,
    pub state: T,
}

pub struct HeldTurns<T> {
    /// key = `"{account_id}\x00{base_conversation_id}"`
    entries: Mutex<HashMap<String, HeldEntry<T>>>,
}

impl<T> Default for HeldTurns<T> {
    fn default() -> Self {
        Self {
            entries: Mutex::new(HashMap::new()),
        }
    }
}

impl<T> HeldTurns<T> {
    fn make_key(account_id: &str, base_conversation_id: &str) -> String {
        format!("{account_id}\u{0}{base_conversation_id}")
    }

    pub fn len(&self) -> usize {
        let mut evicted = Vec::new();
        let remaining = {
            let mut map = self.entries.lock();
            let expired_keys: Vec<String> = map
                .iter()
                .filter(|(_, e)| e.created_at.elapsed() >= HELD_IDLE_TTL)
                .map(|(k, _)| k.clone())
                .collect();
            for k in expired_keys {
                if let Some(old) = map.remove(&k) {
                    evicted.push(old);
                }
            }
            map.len()
        };
        drop(evicted);
        remaining
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// 清理所有闲置超时的挂起轮次(锁外触发 Drop 发送 `session/close`)。
    pub fn sweep_expired(&self) -> usize {
        self.len()
    }

    /// 登记一条挂起的工具轮次;若同会话已有旧挂起项,覆盖并自动 drop 旧项(触发清理)。
    pub fn put(&self, entry: HeldEntry<T>) {
        let mut evicted = Vec::new();
        {
            let mut map = self.entries.lock();
            let expired_keys: Vec<String> = map
                .iter()
                .filter(|(_, e)| e.created_at.elapsed() >= HELD_IDLE_TTL)
                .map(|(k, _)| k.clone())
                .collect();
            for k in expired_keys {
                if let Some(old) = map.remove(&k) {
                    evicted.push(old);
                }
            }

            // 单账号上限淘汰最旧项
            let acct_count = map
                .values()
                .filter(|e| e.account_id == entry.account_id)
                .count();
            if acct_count >= MAX_HELD_PER_ACCOUNT {
                if let Some(oldest_key) = map
                    .iter()
                    .filter(|(_, e)| e.account_id == entry.account_id)
                    .min_by_key(|(_, e)| e.created_at)
                    .map(|(k, _)| k.clone())
                {
                    if let Some(old) = map.remove(&oldest_key) {
                        evicted.push(old);
                    }
                }
            }
            // 全局上限淘汰最旧项
            if map.len() >= MAX_HELD_TOTAL {
                if let Some(oldest_key) = map
                    .iter()
                    .min_by_key(|(_, e)| e.created_at)
                    .map(|(k, _)| k.clone())
                {
                    if let Some(old) = map.remove(&oldest_key) {
                        evicted.push(old);
                    }
                }
            }

            let key = Self::make_key(&entry.account_id, &entry.base_conversation_id);
            if let Some(old) = map.insert(key, entry) {
                evicted.push(old);
            }
        }
        drop(evicted);
    }

    /// 按 `(account_id, base_conversation_id)` 尝试取回挂起项:
    /// - 若存在且未过期、且 `incoming_results` 覆盖了全部 `pending_calls` 的 `tool_use_id`,
    ///   返回 `Some((state, Vec<(reply_tx, outcome)>))`;
    /// - 若存在但 `tool_use_id` 缺失或不匹配(客户端中断工具轮改发了新问题),移除并 drop 旧项,
    ///   返回 `None`,让调用方安全走新建会话重铺。
    pub fn take_matching(
        &self,
        account_id: &str,
        base_conversation_id: &str,
        incoming_results: &HashMap<String, McpCallOutcome>,
    ) -> Option<(T, MatchedHeldOutcomes)> {
        if incoming_results.is_empty() {
            let key = Self::make_key(account_id, base_conversation_id);
            self.entries.lock().remove(&key);
            return None;
        }
        let key = Self::make_key(account_id, base_conversation_id);
        let mut map = self.entries.lock();
        let entry = map.remove(&key)?;
        if entry.created_at.elapsed() >= HELD_IDLE_TTL || entry.pending_calls.is_empty() {
            return None;
        }
        if !entry
            .pending_calls
            .iter()
            .all(|(id, _)| incoming_results.contains_key(id))
        {
            return None;
        }
        let mut matched = Vec::with_capacity(entry.pending_calls.len());
        for (id, tx) in entry.pending_calls {
            let outcome = incoming_results.get(&id)?.clone();
            matched.push((tx, outcome));
        }
        Some((entry.state, matched))
    }

    /// 无条件取走某会话的挂起项(不要求工具结果对得上),连同还在等结果的调用一并交给调用方。
    ///
    /// 压缩请求用:那一轮要先取消,工具结果改以文字形式随压缩指令续发。过期的照样返回 `None`。
    ///
    /// `incoming_results` 必须覆盖全部挂着的 `tool_use_id`(与 [`Self::take_matching`] 同一条安全线):
    /// 对不上说明客户端的历史不是这一轮的延续(中断、回退后再压缩),那个会话里的历史与客户端不一致,
    /// 不能拿来做摘要 —— 此时挂起项照样移除并 drop(关会话),返回 `None`。
    pub fn take(
        &self,
        account_id: &str,
        base_conversation_id: &str,
        incoming_results: &HashMap<String, McpCallOutcome>,
    ) -> Option<(T, Vec<oneshot::Sender<McpCallOutcome>>)> {
        let key = Self::make_key(account_id, base_conversation_id);
        let entry = self.entries.lock().remove(&key)?;
        if entry.created_at.elapsed() >= HELD_IDLE_TTL
            || entry.pending_calls.is_empty()
            || !entry
                .pending_calls
                .iter()
                .all(|(id, _)| incoming_results.contains_key(id))
        {
            return None;
        }
        let pending = entry.pending_calls.into_iter().map(|(_, tx)| tx).collect();
        Some((entry.state, pending))
    }

    /// 显式移除某会话的挂起项(如下游 SSE 未写完就断开)。
    pub fn remove(&self, account_id: &str, base_conversation_id: &str) -> bool {
        let key = Self::make_key(account_id, base_conversation_id);
        self.entries.lock().remove(&key).is_some()
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn 工具结果后单独跟的图片和文字消息也算本轮结果_并进最后一个结果() {
        // 线上原形(11-16):… | assistant:tool_use | user:tool_result | user:image
        let body = json!({ "messages": [
            { "role": "user", "content": "hi" },
            { "role": "assistant", "content": [
                { "type": "tool_use", "id": "t1", "name": "Read", "input": {} },
                { "type": "tool_use", "id": "t2", "name": "Read", "input": {} }
            ]},
            { "role": "user", "content": [
                { "type": "tool_result", "tool_use_id": "t1", "content": "a" },
                { "type": "tool_result", "tool_use_id": "t2", "content": "b" }
            ]},
            { "role": "user", "content": [
                { "type": "image", "source": { "type": "base64", "media_type": "image/jpeg", "data": "aGk=" } }
            ]},
            { "role": "user", "content": "看看这张图" }
        ]});
        let r = extract_trailing_tool_results(&body);
        assert_eq!(r.len(), 2);
        assert_eq!(r["t1"].content.len(), 1, "补充内容只并进最后一个结果");
        let last = &r["t2"].content;
        assert!(matches!(&last[1], McpContentItem::Text { text } if text.contains("看看这张图")));
        assert!(matches!(&last[2], McpContentItem::Image { mime_type, .. } if mime_type == "image/jpeg"));

        // 末尾只有用户新消息、没有工具结果:仍返回空(走常规路径)
        let body2 = json!({ "messages": [
            { "role": "assistant", "content": "ok" },
            { "role": "user", "content": "next" }
        ]});
        assert!(extract_trailing_tool_results(&body2).is_empty());
        // 结果在更早的 assistant 之前:不算本轮
        let body3 = json!({ "messages": [
            { "role": "user", "content": [ { "type": "tool_result", "tool_use_id": "old", "content": "x" } ] },
            { "role": "assistant", "content": "done" },
            { "role": "user", "content": "new question" }
        ]});
        assert!(extract_trailing_tool_results(&body3).is_empty());
    }

    use super::*;

    #[test]
    fn gemini_schema_清洗_enum_里的_null_与空串_补齐数组_items_去掉_ref() {
        // 取自线上 Grok Build todo_write 与某客户端 cg 工具的真实形状
        let raw = json!({
            "type": "object",
            "properties": {
                "status": { "type": ["string", "null"], "enum": ["pending", "completed", null] },
                "isolation": { "enum": [null, ""] },
                "aliases": { "type": "array", "description": "别名" },
                "mode": { "const": "fast" },
                "ref": { "$ref": "#/$defs/x", "type": "string" }
            }
        });
        let out = sanitize_schema_for_gemini(&raw, true);
        let p = &out["properties"];
        assert_eq!(p["status"]["enum"], json!(["pending", "completed"]));
        assert_eq!(p["status"]["type"], "string");
        assert_eq!(p["status"]["nullable"], true);
        assert!(p["isolation"].get("enum").is_none(), "全是 null/空串时整个 enum 去掉");
        assert_eq!(p["isolation"]["nullable"], true);
        assert_eq!(p["aliases"]["items"], json!({"type": "string"}));
        assert_eq!(p["mode"]["enum"], json!(["fast"]));
        assert!(p["ref"].get("$ref").is_none());
    }

    #[test]
    fn gemini_schema_非数组不留_items_非对象不留_properties() {
        // 线上 2026-11-22:多类型取了 string,items 还挂着 → 400「$type == Type.ARRAY」
        let raw = json!({
            "type": "object",
            "properties": {
                "alias_name": { "type": ["string", "array"], "items": { "type": "string" } },
                "plain": { "type": "string", "items": { "type": "string" } },
                "obj_as_str": { "type": "string", "properties": { "x": { "type": "string" } }, "required": ["x"] },
                "list": { "type": "array", "items": { "type": "integer" } },
                "nested": { "type": "object", "properties": { "y": { "type": "number", "items": {} } } }
            }
        });
        let out = sanitize_schema_for_gemini(&raw, true);
        let p = &out["properties"];
        assert_eq!(p["alias_name"]["type"], "string");
        assert!(p["alias_name"].get("items").is_none());
        assert!(p["plain"].get("items").is_none());
        assert!(p["obj_as_str"].get("properties").is_none());
        assert!(p["obj_as_str"].get("required").is_none());
        assert_eq!(p["list"]["items"], json!({"type": "integer"}), "数组的 items 保留");
        assert!(p["nested"]["properties"]["y"].get("items").is_none(), "递归生效");
        assert_eq!(out["type"], "object");
    }

    #[test]
    fn gemini_schema_大写类型名按小写处理_不丢_items_与_properties() {
        // 线上 2026-11-24:客户端照 Gemini 原生写法传大写类型(`ARRAY`/`OBJECT`/`STRING`),
        // 旧逻辑只认小写,把 ARRAY 的 items、OBJECT 的 properties 当「不配套」删掉,
        // 数组没了 items → 谷歌整轮 400「请求无效」(yapi 一个用户 6 小时 127 次)。
        let raw = json!({
            "type": "OBJECT",
            "properties": {
                "xs": { "type": "ARRAY", "items": { "type": "STRING" } },
                "bare": { "type": "ARRAY" },
                "meta": {
                    "type": "OBJECT",
                    "properties": { "k": { "type": "STRING" }, "n": { "type": "INTEGER" } },
                    "required": ["k"]
                },
                "maybe": { "type": ["STRING", "NULL"] },
                "opt": { "anyOf": [{ "type": "NUMBER" }, { "type": "NULL" }] }
            },
            "required": ["xs"]
        });
        let out = sanitize_schema_for_gemini(&raw, true);
        let p = &out["properties"];
        assert_eq!(out["type"], "object");
        assert_eq!(out["required"], json!(["xs"]));
        assert_eq!(p["xs"]["type"], "array");
        assert_eq!(p["xs"]["items"], json!({"type": "string"}), "大写 ARRAY 的 items 要保留");
        assert_eq!(p["bare"]["type"], "array");
        assert_eq!(p["bare"]["items"], json!({"type": "string"}), "大写 ARRAY 缺 items 也要补");
        assert_eq!(p["meta"]["type"], "object");
        assert_eq!(p["meta"]["properties"]["n"]["type"], "integer", "大写 OBJECT 的 properties 要保留");
        assert_eq!(p["meta"]["required"], json!(["k"]));
        assert_eq!(p["maybe"]["type"], "string");
        assert_eq!(p["maybe"]["nullable"], true);
        assert_eq!(p["opt"]["type"], "number");
        assert_eq!(p["opt"]["nullable"], true);
    }

    #[test]
    fn gemini_schema_anyof_带任意值分支与多类型字符串() {
        // 线上 2026-11-28 两类 400:
        // ① pydantic 的 Optional[list[Literal]] 生成 `anyOf: [{array}, {}]` + 同层 items
        // ② 类型写成一个字符串 "string|integer"
        let raw = json!({
            "type": "object",
            "properties": {
                "memory_types": {
                    "anyOf": [{ "items": { "type": "string" }, "minItems": 1, "type": "array" }, {}],
                    "default": null,
                    "description": "可多选",
                    "items": { "enum": ["a", "b"], "type": "string" },
                    "title": "Memory Types"
                },
                "id": { "type": "string|integer" },
                "maybe": { "type": "null|number" },
                "multi": {
                    "anyOf": [{ "type": "string" }, { "type": "array", "items": { "type": "string" } }],
                    "items": { "type": "string" }
                },
                "anything": { "anyOf": [{}, true] }
            }
        });
        let out = sanitize_schema_for_gemini(&raw, true);
        let p = &out["properties"];
        let mt = &p["memory_types"];
        assert_eq!(mt["type"], "array", "剔掉 {{}} 后展平成数组");
        assert!(mt.get("anyOf").is_none());
        assert_eq!(mt["items"]["type"], "string");
        assert_eq!(p["id"]["type"], "string");
        assert!(p["id"].get("nullable").is_none());
        assert_eq!(p["maybe"]["type"], "number");
        assert_eq!(p["maybe"]["nullable"], true);
        let multi = &p["multi"];
        assert!(multi.get("type").is_none());
        assert_eq!(multi["anyOf"].as_array().map(Vec::len), Some(2));
        assert!(multi.get("items").is_none(), "只有 anyOf 没有 type 时同层 items 要去掉");
        assert_eq!(p["anything"]["type"], "string", "全是任意值分支:退回默认类型");
        assert!(p["anything"].get("anyOf").is_none());

        // 多余分隔符也要清干净
        let trailing = sanitize_schema_for_gemini(&json!({"type": "string|"}), false);
        assert_eq!(trailing["type"], "string");
        // 根节点被强制成 object 后,残留的 items 要去掉(审查 M1)
        let root_arr = sanitize_schema_for_gemini(
            &json!({"type": "array", "items": {"type": "string"}}),
            true,
        );
        assert_eq!(root_arr["type"], "object");
        assert!(root_arr.get("items").is_none());
    }

    #[test]
    fn gemini_schema_清洗悬空_required_与_nullable_anyof() {
        let raw = json!({
            "$schema": "http://json-schema.org/draft-07/schema#",
            "type": "object",
            "additionalProperties": false,
            "properties": {
                "path": { "type": ["string", "null"], "description": "file path" },
                "line": {
                    "anyOf": [
                        { "type": "integer" },
                        { "type": "null" }
                    ]
                }
            },
            "required": ["path", "ghost_field"]
        });
        let clean = sanitize_schema_for_gemini(&raw, true);
        assert!(clean.get("$schema").is_none());
        assert!(clean.get("additionalProperties").is_none());
        assert_eq!(clean["properties"]["path"]["type"], "string");
        assert_eq!(clean["properties"]["path"]["nullable"], true);
        assert_eq!(clean["properties"]["line"]["type"], "integer");
        assert_eq!(clean["properties"]["line"]["nullable"], true);
        assert_eq!(clean["required"], json!(["path"]));
    }

    #[test]
    fn mcp_schema_资格检查先于_gemini_清洗() {
        let tools = vec![
            json!({"name": "tuple", "input_schema": {"type": "object", "properties": {"payload": {"type": "array", "items": [{"type": "string"}]}}}}),
            json!({"name": "duplicate", "input_schema": {"type": "object", "required": ["x", "x"]}}),
            json!({"name": "non_string", "input_schema": {"type": "object", "required": ["x", 1]}}),
            json!({"name": "top_array", "input_schema": []}),
            json!({"name": "boolean", "input_schema": true}),
            json!({"name": "prefix", "input_schema": {"type": "object", "properties": {"payload": {"type": "array", "prefixItems": [{"type": "string"}], "items": {"type": "string"}}}}}),
            json!({"name": "valid", "input_schema": {"type": "object", "properties": {"x": {"type": "string"}}, "additionalProperties": false}}),
        ];
        let (specs, _) = build_mcp_tools(&tools);
        let names: Vec<&str> = specs.iter().map(|spec| spec.name.as_str()).collect();
        assert_eq!(names, ["boolean", "prefix", "valid"]);
        assert_eq!(specs[0].input_schema["type"], "object");
        assert_eq!(specs[2].input_schema["additionalProperties"], Value::Null);
        assert!(!names.contains(&"tuple"));
    }

    #[tokio::test]
    async fn 回环_mcp_握手与挂流唤醒闭环() {
        let bridge = LoopbackMcpBridge::start().await.unwrap();
        let tools = vec![json!({
            "name": "Read",
            "description": "Read file",
            "input_schema": {
                "type": "object",
                "properties": { "file_path": { "type": "string" } },
                "required": ["file_path"]
            }
        })];
        let handle = bridge.register_session(&tools);
        let (tx, mut rx) = mpsc::channel(4);
        handle.set_interceptor(Some(tx));

        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        let url = handle.mcp_url();

        let discover_resp: Value = client
            .post(&url)
            .json(&json!({"jsonrpc": "2.0", "id": 10, "method": "server/discover", "params": {"_meta": {}}}))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(discover_resp["result"], json!({}));

        let init_resp: Value = client
            .post(&url)
            .json(&json!({"jsonrpc": "2.0", "id": 11, "method": "initialize", "params": {"protocolVersion": "2025-11-25"}}))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(init_resp["result"]["protocolVersion"], "2025-11-25");

        // tools/list
        let list_resp: Value = client
            .post(&url)
            .json(&json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list", "params": {}}))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(list_resp["result"]["tools"][0]["name"], "Read");

        // tools/call 挂起 + 异地唤醒
        let call_fut = tokio::spawn({
            let client = client.clone();
            let url = url.clone();
            async move {
                client
                    .post(&url)
                    .json(&json!({
                        "jsonrpc": "2.0",
                        "id": 2,
                        "method": "tools/call",
                        "params": {
                            "name": "Read",
                            "arguments": { "file_path": "/workspace/demo.rs" }
                        }
                    }))
                    .send()
                    .await
                    .unwrap()
                    .json::<Value>()
                    .await
                    .unwrap()
            }
        });

        let intercepted = rx.recv().await.unwrap();
        assert_eq!(intercepted.client_tool_name, "Read");
        assert_eq!(intercepted.arguments["file_path"], "/workspace/demo.rs");

        // 模拟客户端下一轮带回 tool_result(含图片块)
        let body = json!({
            "messages": [
                {
                    "role": "user",
                    "content": [
                        {
                            "type": "tool_result",
                            "tool_use_id": intercepted.tool_use_id,
                            "content": [
                                { "type": "text", "text": "fn main() {}" },
                                {
                                    "type": "image",
                                    "source": {
                                        "type": "base64",
                                        "media_type": "image/png",
                                        "data": "aGVsbG8="
                                    }
                                }
                            ]
                        }
                    ]
                }
            ]
        });
        let results = extract_trailing_tool_results(&body);
        let held = HeldTurns::<u32>::default();
        held.put(HeldEntry {
            account_id: "acc1".into(),
            base_conversation_id: "conv1".into(),
            pending_calls: vec![(intercepted.tool_use_id.clone(), intercepted.reply_tx)],
            created_at: Instant::now(),
            state: 42,
        });

        // 压缩用的 take:结果对不上挂着的调用时不交出会话(客户端历史不是这一轮的延续)
        let other = HeldTurns::<u32>::default();
        let (dead_tx, _dead_rx) = oneshot::channel::<McpCallOutcome>();
        other.put(HeldEntry {
            account_id: "acc1".into(),
            base_conversation_id: "conv1".into(),
            pending_calls: vec![("toolu_someone_else".into(), dead_tx)],
            created_at: Instant::now(),
            state: 7,
        });
        assert!(other.take("acc1", "conv1", &results).is_none());
        assert!(other.take("acc1", "conv1", &results).is_none(), "对不上的也已移除");
        let (ok_tx, _ok_rx) = oneshot::channel::<McpCallOutcome>();
        other.put(HeldEntry {
            account_id: "acc1".into(),
            base_conversation_id: "conv1".into(),
            pending_calls: vec![(intercepted.tool_use_id.clone(), ok_tx)],
            created_at: Instant::now(),
            state: 8,
        });
        let (st, senders) = other.take("acc1", "conv1", &results).unwrap();
        assert_eq!((st, senders.len()), (8, 1));

        let (state, pairs) = held.take_matching("acc1", "conv1", &results).unwrap();
        assert_eq!(state, 42);
        for (tx, outcome) in pairs {
            tx.send(outcome).unwrap();
        }

        let call_res = call_fut.await.unwrap();
        assert_eq!(call_res["result"]["isError"], false);
        assert_eq!(call_res["result"]["content"][0]["text"], "fn main() {}");
        assert_eq!(call_res["result"]["content"][1]["type"], "image");
    }
}
