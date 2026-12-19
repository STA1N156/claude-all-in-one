//! 按「工具形状」识别来源客户端：system 认不出时的第二层识别。
//!
//! 客户端一换 system（子代理、辅助请求、用户自定义提示词），公共识别链与适配层的前缀判据
//! 就全部失效，请求落进「认不出且带工具」被拒。客户端内置工具的「工具名 + 参数名集合」
//! 非常稳定，可以当指纹用。
//!
//! 口径（防批量不放松）：
//! - 只在现有识别结果为 Unknown 时才用（本模块只给判据，用不用由调用方决定）；
//! - 命中数 >= 3、严格大于第二名、且 hits * 2 >= 非 MCP 工具总数，三条同时满足才认。

use std::collections::HashSet;

use serde_json::Value;

use super::AdapterClient;
use crate::anthropic_types::Tool;

/// 一个签名项：工具名 + 参数名集合（input_schema.properties 的键）。
struct Signature {
    name: &'static str,
    params: &'static [&'static str],
}

const fn sig(name: &'static str, params: &'static [&'static str]) -> Signature {
    Signature { name, params }
}

/// OpenCode 2.x（→ OpenCode）。
static OPENCODE_2X: &[Signature] = &[
    sig("edit", &["newString", "oldString", "path", "replaceAll"]),
    sig("glob", &["hidden", "limit", "path", "pattern"]),
    sig(
        "grep",
        &["caseSensitive", "include", "limit", "literal", "path", "pattern"],
    ),
    sig("question", &["questions"]),
    sig("read", &["limit", "offset", "path"]),
    sig("shell", &["background", "command", "timeout", "workdir"]),
    sig("skill", &["id"]),
    sig("webfetch", &["format", "timeout", "url"]),
    sig("websearch", &["query"]),
    sig("write", &["content", "path"]),
    sig("execute", &["code"]),
    sig(
        "subagent",
        &["agent", "description", "model", "prompt", "sessionID"],
    ),
    sig("todowrite", &["todos"]),
];

/// OpenCode 1.x（→ OpenCode）。
static OPENCODE_1X: &[Signature] = &[
    sig("bash", &["command", "timeout", "workdir"]),
    sig("edit", &["filePath", "newString", "oldString", "replaceAll"]),
    sig("read", &["filePath", "limit", "offset"]),
    sig("write", &["content", "filePath"]),
    sig("glob", &["path", "pattern"]),
    sig("grep", &["include", "path", "pattern"]),
    sig("skill", &["name"]),
    sig(
        "task",
        &["command", "description", "prompt", "subagent_type", "task_id"],
    ),
    sig("todowrite", &["todos"]),
    sig("webfetch", &["format", "timeout", "url"]),
    sig("question", &["questions"]),
];

/// Claude Code / Agent SDK（→ ClaudeCode；Agent SDK 工具与它完全相同，方言表也共用）。
static CLAUDE_CODE: &[Signature] = &[
    sig("Read", &["allow_large", "file_path", "limit", "offset", "pages"]),
    sig("Edit", &["file_path", "new_string", "old_string", "replace_all"]),
    sig("Write", &["content", "file_path"]),
    sig(
        "Bash",
        &[
            "command",
            "dangerouslyDisableSandbox",
            "description",
            "run_in_background",
            "timeout",
        ],
    ),
    sig("Glob", &["path", "pattern"]),
    sig(
        "Grep",
        &[
            "-A", "-B", "-C", "-i", "-n", "-o", "context", "glob", "head_limit",
            "multiline", "offset", "output_mode", "path", "pattern", "type",
        ],
    ),
    sig("Skill", &["args", "skill"]),
    sig(
        "AskUserQuestion",
        &["annotations", "answers", "metadata", "questions"],
    ),
    sig(
        "Agent",
        &[
            "description",
            "effort",
            "isolation",
            "model",
            "prompt",
            "subagent_type",
        ],
    ),
    sig("WebFetch", &["offset", "prompt", "url"]),
    sig("WebSearch", &["allowed_domains", "blocked_domains", "query"]),
    sig("ToolSearch", &["max_results", "query"]),
    // 审查补充(yapi 语料 40~45 个终端用户一致):Claude Code 主对话常带 30 个上下的工具,
    // 只靠上面这些签名「占一半」容易不达标(如自定义 system 的 Agent SDK 应用)。
    sig("ReportFindings", &["findings", "level"]),
    sig(
        "Workflow",
        &["args", "description", "name", "resumeFromRunId", "script", "scriptPath", "title"],
    ),
    sig("ScheduleWakeup", &["delaySeconds", "noop", "prompt", "reason", "stop"]),
    sig("ListAgents", &["channel", "cursor", "q"]),
    sig("TaskStop", &["shell_id", "task_id"]),
    sig("Monitor", &["command", "description", "timeout_ms", "ws"]),
    sig("ExitPlanMode", &["allowedPrompts"]),
    // 空参数签名：计入分母、不计入命中数（证据太弱）。
    sig("EnterPlanMode", &[]),
];

/// DeepSeek Harness（→ DeepSeekHarness）。
static DEEPSEEK_HARNESS: &[Signature] = &[
    sig("read", &["file_path", "limit", "offset"]),
    sig(
        "edit",
        &[
            "file_path",
            "justification",
            "new_string",
            "old_string",
            "replace_all",
            "sandbox_permissions",
        ],
    ),
    sig(
        "write",
        &["content", "file_path", "justification", "sandbox_permissions"],
    ),
    sig(
        "pwsh",
        &[
            "command",
            "description",
            "justification",
            "run_in_background",
            "sandbox_permissions",
            "timeoutMs",
            "workdir",
        ],
    ),
    sig("glob", &["path", "pattern"]),
    sig("grep", &["include", "path", "pattern"]),
    sig("job_kill", &["job_id", "reason"]),
    // 空参数签名：计入分母、不计入命中数（证据太弱）。
    sig("job_list", &[]),
    sig("job_output", &["job_id", "timeout_ms", "wait"]),
    sig("present", &["files"]),
    sig("read_image", &["file_path"]),
    sig("create_goal", &["max_goal_rounds", "objective"]),
    // 空参数签名：计入分母、不计入命中数（证据太弱）。
    sig("get_goal", &[]),
    sig(
        "update_goal",
        &[
            "action",
            "blocked_reason",
            "goal_id",
            "max_goal_rounds",
            "objective",
            "revision",
        ],
    ),
    sig("ask_user_question", &["questions"]),
    sig("skill", &["name"]),
    sig("web_fetch", &["url"]),
    sig("web_search", &["queries"]),
    sig("workflow", &["args", "meta", "run_in_background", "script"]),
    sig("todo_write", &["todos"]),
    // 空参数签名：计入分母、不计入命中数（证据太弱）。
    sig("list_agents", &[]),
    sig("list_subagent_models", &["model", "provider"]),
];

/// 签名表：来源为线上 request_logs 24h 采样 + yapi 语料（均为 ≥3 个不同终端用户一致出现的形状）。
/// 同一客户端可以有多代（OpenCode 1.x / 2.x），命中数按客户端合并。
static SIGNATURE_TABLE: &[(AdapterClient, &[Signature])] = &[
    (AdapterClient::OpenCode, OPENCODE_2X),
    (AdapterClient::OpenCode, OPENCODE_1X),
    (AdapterClient::ClaudeCode, CLAUDE_CODE),
    (AdapterClient::DeepSeekHarness, DEEPSEEK_HARNESS),
];

/// Jaccard 相似度阈值 0.8，用整数比较（交集 × 5 ≥ 并集 × 4）避免浮点误差。
const JACCARD_NUM: usize = 5;
const JACCARD_DEN: usize = 4;
/// 至少命中这么多个签名工具。
const MIN_HITS: usize = 3;

/// 一次工具形状识别的结果（只给日志用，不带任何工具定义 / system 内容）。
pub(super) struct ToolShapeMatch {
    pub client: AdapterClient,
    /// 命中数。
    pub hits: usize,
    /// 分母 = 非 MCP 工具总数。
    pub total: usize,
}

/// 只给判据：满足全部规则才返回客户端，否则 None。
/// 线上路径走带命中数的 [`score_by_tool_shape`]（要打观测日志），本入口只给判据本身用。
#[allow(dead_code)]
pub(super) fn recognize_by_tool_shape(tools: &[Tool]) -> Option<AdapterClient> {
    score_by_tool_shape(tools).map(|matched| matched.client)
}

/// 同 recognize_by_tool_shape，额外带回命中数与分母供观测日志使用。
pub(super) fn score_by_tool_shape(tools: &[Tool]) -> Option<ToolShapeMatch> {
    // MCP 工具既不计入分子也不计入分母。
    let request_tools: Vec<(&Tool, HashSet<&str>)> = tools
        .iter()
        .filter(|tool| !tool.name.starts_with("mcp__"))
        .map(|tool| (tool, property_names(tool)))
        .collect();
    let total = request_tools.len();
    if total == 0 {
        return None;
    }

    // 按客户端聚合（OpenCode 两代合并成一家），命中数按客户端算。
    let mut groups: Vec<(AdapterClient, Vec<&'static Signature>)> = Vec::new();
    for (client, entries) in SIGNATURE_TABLE {
        match groups.iter_mut().find(|(group, _)| group == client) {
            Some((_, list)) => list.extend(entries.iter()),
            None => groups.push((*client, entries.iter().collect())),
        }
    }

    let mut ranked: Vec<(AdapterClient, usize)> = Vec::with_capacity(groups.len());
    for (client, entries) in groups {
        let mut used_entries: HashSet<usize> = HashSet::new();
        let mut used_tools: HashSet<usize> = HashSet::new();
        let mut hits = 0usize;
        for (tool_index, (tool, params)) in request_tools.iter().enumerate() {
            // 同一请求工具对同一客户端最多算一次命中。
            if used_tools.contains(&tool_index) {
                continue;
            }
            for (entry_index, entry) in entries.iter().enumerate() {
                // 同一签名项最多被命中一次。
                if used_entries.contains(&entry_index) {
                    continue;
                }
                // 参数集合为空的签名项证据太弱，不计入命中数（请求工具仍计入分母）。
                if entry.params.is_empty() {
                    continue;
                }
                // 工具名完全相等（大小写敏感）。
                if entry.name != tool.name {
                    continue;
                }
                if !jaccard_at_least_threshold(params, entry.params) {
                    continue;
                }
                used_entries.insert(entry_index);
                used_tools.insert(tool_index);
                hits += 1;
                break;
            }
        }
        ranked.push((client, hits));
    }

    ranked.sort_by_key(|entry| std::cmp::Reverse(entry.1));
    let (client, hits) = *ranked.first()?;
    let second = ranked.get(1).map_or(0, |(_, hits)| *hits);
    // 三条同时满足才认：命中数够、严格领先第二名、且占非 MCP 工具总数的一半以上。
    if hits < MIN_HITS || hits <= second || hits * 2 < total {
        return None;
    }
    Some(ToolShapeMatch { client, hits, total })
}

/// 工具的 input_schema.properties 键集合；没有 properties 视为空集。
fn property_names(tool: &Tool) -> HashSet<&str> {
    tool.input_schema
        .get("properties")
        .and_then(Value::as_object)
        .map(|properties| properties.keys().map(String::as_str).collect())
        .unwrap_or_default()
}

/// Jaccard 相似度 ≥ 0.8（签名参数集合非空，由调用方保证）。
fn jaccard_at_least_threshold(request: &HashSet<&str>, signature: &[&str]) -> bool {
    let signature: HashSet<&str> = signature.iter().copied().collect();
    let intersection = request.iter().filter(|name| signature.contains(*name)).count();
    let union = request.len() + signature.len() - intersection;
    union > 0 && intersection * JACCARD_NUM >= union * JACCARD_DEN
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn tool(name: &str, params: &[&str]) -> Tool {
        let properties: serde_json::Map<String, Value> = params
            .iter()
            .map(|name| ((*name).to_string(), json!({"type": "string"})))
            .collect();
        serde_json::from_value(json!({
            "name": name,
            "description": "d",
            "input_schema": {"type": "object", "properties": properties},
        }))
        .unwrap()
    }

    #[test]
    fn 空参数签名不计入命中但计入分母() {
        // get_goal / job_list 是空参数签名：只命中 pwsh / job_output / read_image 三个，仍满足规则。
        let tools = vec![
            tool(
                "pwsh",
                &[
                    "command",
                    "description",
                    "justification",
                    "run_in_background",
                    "sandbox_permissions",
                    "timeoutMs",
                    "workdir",
                ],
            ),
            tool("job_output", &["job_id", "timeout_ms", "wait"]),
            tool("read_image", &["file_path"]),
            tool("get_goal", &[]),
            tool("job_list", &[]),
        ];
        let matched = score_by_tool_shape(&tools).expect("应认出 DeepSeek Harness");
        assert_eq!(matched.client, AdapterClient::DeepSeekHarness);
        assert_eq!((matched.hits, matched.total), (3, 5));
        // 空参数签名本身不算命中：只有它时认不出。
        assert!(recognize_by_tool_shape(&[tool("get_goal", &[]), tool("job_list", &[])]).is_none());
    }

    #[test]
    fn mcp工具既不计分子也不计分母() {
        let tools = vec![
            tool("Read", &["allow_large", "file_path", "limit", "offset", "pages"]),
            tool("Edit", &["file_path", "new_string", "old_string", "replace_all"]),
            tool(
                "Bash",
                &[
                    "command",
                    "dangerouslyDisableSandbox",
                    "description",
                    "run_in_background",
                    "timeout",
                ],
            ),
            tool("mcp__x__y", &["whatever"]),
            tool("mcp__z__w", &[]),
        ];
        let matched = score_by_tool_shape(&tools).expect("应认出 Claude Code");
        assert_eq!(matched.client, AdapterClient::ClaudeCode);
        assert_eq!((matched.hits, matched.total), (3, 3));
    }

    #[test]
    fn 同一签名项与同一请求工具都不重复计数() {
        // 同一个 read 重复定义两次，只算一次命中。
        let tools = vec![
            tool("read", &["limit", "offset", "path"]),
            tool("read", &["limit", "offset", "path"]),
            tool("glob", &["hidden", "limit", "path", "pattern"]),
        ];
        assert!(recognize_by_tool_shape(&tools).is_none());
    }

    #[test]
    fn jaccard阈值按整数比较() {
        let request: HashSet<&str> = ["file_path", "limit", "offset", "pages"].into_iter().collect();
        // 少一个 allow_large：4/5 = 0.8，命中。
        assert!(jaccard_at_least_threshold(
            &request,
            &["allow_large", "file_path", "limit", "offset", "pages"]
        ));
        // 再少一个：3/5 = 0.6，不命中。
        let smaller: HashSet<&str> = ["file_path", "limit", "offset"].into_iter().collect();
        assert!(!jaccard_at_least_threshold(
            &smaller,
            &["allow_large", "file_path", "limit", "offset", "pages"]
        ));
        // 空集合不命中。
        assert!(!jaccard_at_least_threshold(&HashSet::new(), &["path"]));
    }
}
