//! 按「工具形状」识别来源客户端：system 认不出时的第二层识别。
//!
//! 系统提示缺少特征时，用内置工具的「工具名 + 参数名集合」识别，便于选用专用适配。
//!
//! - 只在现有识别结果为 Unknown 时才用（本模块只给判据，用不用由调用方决定）；
//! - 命中数 >= 3、严格大于第二名，这两条必须满足；
//! - 另外还要满足下面两条之一：
//!   1. 占比：hits * 2 >= 非 MCP 工具总数；
//!   2. 强签名：命中的签名项里参数不少于 3 个的达到 4 个。
//! - 客户端自己声明了「必须命中」的工具名（`ClientTranslator::tool_shape_required`）时，
//!   这些名字还得全部在命中里（2026-12-21 补，pi 用：它的 read / bash / write 太通用）。
//!
//! 第 2 条是 2026-12-19 补的。只有 Claude Code 的 MCP 工具带 `mcp__` 前缀、能从分母里剔掉；
//! OpenCode 的插件工具和 MCP 工具都是普通名字，装几个插件分母就翻倍，内置工具全部对得上
//! （线上实例：命中 10 个、第二名 0）也过不了占比这条。插件工具列举不完，所以改成看证据强度：
//! 名字和参数集合都对得上、且参数不少于 3 个的签名项，别家客户端凑巧撞上 4 个的可能性可以忽略；
//! 只有一两个参数的签名项（skill / question / execute 之类）谁都可能同名同参，不算强证据。

use std::collections::HashSet;

use serde_json::Value;

use super::clients::Signature;
use super::AdapterClient;
use crate::anthropic_types::Tool;

/// Jaccard 相似度阈值 0.8，用整数比较（交集 × 5 ≥ 并集 × 4）避免浮点误差。
const JACCARD_NUM: usize = 5;
const JACCARD_DEN: usize = 4;
/// 至少命中这么多个签名工具。
const MIN_HITS: usize = 3;
/// 「强签名」：参数不少于这么多个的签名项。
const STRONG_SIGNATURE_PARAMS: usize = 3;
/// 强签名命中达到这个数时，不再要求命中数占非 MCP 工具总数的一半。
const MIN_STRONG_HITS: usize = 4;

/// 一次工具形状识别的结果（只给日志用，不带任何工具定义 / system 内容）。
pub(super) struct ToolShapeMatch {
    pub client: AdapterClient,
    /// 命中数。
    pub hits: usize,
    /// 其中强签名（参数不少于 [`STRONG_SIGNATURE_PARAMS`] 个）的命中数。
    pub strong_hits: usize,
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

    // 按客户端聚合（OpenCode 两代合并成一家），命中数按客户端算；
    // 聚合顺序 = clients::TOOL_SHAPE_TRANSLATORS（与改动前的 SIGNATURE_TABLE 一致）。
    let mut groups: Vec<(AdapterClient, Vec<&'static Signature>, &'static [&'static str])> = Vec::new();
    for translator in super::clients::TOOL_SHAPE_TRANSLATORS {
        let mut entries: Vec<&'static Signature> = Vec::new();
        for generation in translator.tool_signatures() {
            entries.extend(generation.iter());
        }
        groups.push((translator.client(), entries, translator.tool_shape_required()));
    }

    // (客户端, 命中数, 强签名命中数, 这家声明的必须命中项是否齐了)
    let mut ranked: Vec<(AdapterClient, usize, usize, bool)> = Vec::with_capacity(groups.len());
    for (client, entries, required) in groups {
        let mut hit_names: HashSet<&'static str> = HashSet::new();
        let mut used_entries: HashSet<usize> = HashSet::new();
        let mut used_tools: HashSet<usize> = HashSet::new();
        let mut hits = 0usize;
        let mut strong_hits = 0usize;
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
                hit_names.insert(entry.name);
                hits += 1;
                if entry.params.len() >= STRONG_SIGNATURE_PARAMS {
                    strong_hits += 1;
                }
                break;
            }
        }
        let required_met = required.iter().all(|name| hit_names.contains(name));
        ranked.push((client, hits, strong_hits, required_met));
    }

    ranked.sort_by_key(|entry| std::cmp::Reverse(entry.1));
    let (client, hits, strong_hits, required_met) = *ranked.first()?;
    let second = ranked.get(1).map_or(0, |(_, hits, _, _)| *hits);
    // 命中数够、严格领先第二名，这两条必须满足。
    if hits < MIN_HITS || hits <= second {
        return None;
    }
    // 再满足其一：占非 MCP 工具总数的一半以上，或强签名命中够数（内置工具被插件工具稀释的情形）。
    let majority = hits * 2 >= total;
    let strong_enough = strong_hits >= MIN_STRONG_HITS;
    if !majority && !strong_enough {
        return None;
    }
    // 这家声明了必须命中的工具形状，缺一个就不认（只收紧，不影响排名与平局判定）。
    if !required_met {
        return None;
    }
    Some(ToolShapeMatch {
        client,
        hits,
        strong_hits,
        total,
    })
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
    fn 强签名命中够数时不要求占比过半() {
        // 4 个强签名命中（参数 >= 3），另有 9 个不认识的工具：4 * 2 < 13，仍认。
        let mut tools = vec![
            tool("edit", &["newString", "oldString", "path", "replaceAll"]),
            tool("glob", &["hidden", "limit", "path", "pattern"]),
            tool("shell", &["background", "command", "timeout", "workdir"]),
            tool("read", &["limit", "offset", "path"]),
        ];
        for index in 0..9 {
            tools.push(tool(&format!("plugin_{index}"), &["input"]));
        }
        let matched = score_by_tool_shape(&tools).expect("应认出 OpenCode");
        assert_eq!(matched.client, AdapterClient::OpenCode);
        assert_eq!((matched.hits, matched.strong_hits, matched.total), (4, 4, 13));

        // 少一个强签名命中（换成弱签名 write）：命中数仍是 4，强签名只有 3，占比不足 → 不认。
        tools[3] = tool("write", &["content", "path"]);
        assert!(score_by_tool_shape(&tools).is_none());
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
