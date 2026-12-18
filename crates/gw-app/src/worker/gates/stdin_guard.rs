//! 已复现的 CLI stdin 污染：单轮参数提示词后混入输出检查、密钥审计和清理脚本。
//! 只识别这组组合，不修改正文，也不按某一个 Shell 关键字拦截。

use serde_json::Value;

pub const LOG_KIND_BLOCKED: &str = "StdinContaminationBlocked";
pub const REJECT_MESSAGE: &str =
    "检测到提示词后混入 CLI 调用脚本，请检查标准输入。使用参数传入提示词时，请在调用行添加 </dev/null>；使用管道传入提示词时，请与执行脚本分开。请求未发送到上游。";

pub fn is_contaminated(body: &Value) -> bool {
    let Some(messages) = body.get("messages").and_then(Value::as_array) else { return false };
    if messages.len() != 1 || messages[0].get("role").and_then(Value::as_str) != Some("user") {
        return false;
    }
    if body.get("tools").and_then(Value::as_array).is_some_and(|tools| tools.iter().any(|tool| {
        !tool.get("name").and_then(Value::as_str).is_some_and(|name| name.eq_ignore_ascii_case("skill"))
    })) {
        return false;
    }
    let content = &messages[0]["content"];
    let text = match content {
        Value::String(text) => text.as_str(),
        Value::Array(blocks) if blocks.len() == 1 && blocks[0]["type"] == "text" => {
            let Some(text) = blocks[0].get("text").and_then(Value::as_str) else { return false };
            text
        }
        _ => return false,
    };
    let Some((first, tail)) = text.trim_start().split_once('\n') else { return false };
    let first = first.trim();
    let quoted = first.strip_prefix('"').and_then(|s| s.strip_suffix('"'))
        .or_else(|| first.strip_prefix('\'').and_then(|s| s.strip_suffix('\'')));
    if !quoted.is_some_and(|prompt| !prompt.trim().is_empty()) {
        return false;
    }
    let mut output_checks = 0;
    let mut cleanup = false;
    let mut key_audit = false;
    for line in tail.lines().map(str::trim) {
        // 显式引用的代码样例不是这次 stdin 污染的形态。
        if line.starts_with("```") || line.starts_with("~~~") {
            return false;
        }
        if line.starts_with("grep -o ") && line.contains(".json") {
            output_checks += 1;
        }
        cleanup |= line.starts_with("rm -f ");
        if let Some((name, value)) = line.split_once('=') {
            let assignment = !name.is_empty() && name.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'_');
            let value = value.trim_start_matches('"');
            key_audit |= assignment && (value.starts_with("$(sed ") || value.starts_with("$(cat "))
                && value.contains("keys.sh") && value.contains("_KEY");
        }
    }
    output_checks >= 2 && cleanup && key_audit
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn body(text: &str) -> Value {
        json!({"tools":[{"name":"skill"}],"messages":[{"role":"user","content":text}]})
    }

    const POLLUTED: &str = "\"Read the synthetic marker file if a tool is available.\"\n\
grep -o '\"type\":\"[a-z_-]*\"' sample.json | sort | uniq -c\n\
grep -o '\"text\":\"[^\"]*\"' sample.json | head -2\n\
K=\"$(sed 's/^export TEST_API_KEY=//' /synthetic/keys.sh)\"\n\
rm -f sample.*\n";

    #[test]
    fn stdin_guard_requires_the_combined_stdin_signature() {
        assert!(is_contaminated(&body(POLLUTED)));
        assert!(is_contaminated(&body(&POLLUTED.replace('\n', "\r\n"))));
        assert!(is_contaminated(&body(&POLLUTED.replacen(
            "\"Read the synthetic marker file if a tool is available.\"",
            "'读取测试文件。'", 1))));
        for remove in [
            "grep -o '\"type\":\"[a-z_-]*\"' sample.json | sort | uniq -c\n",
            "K=\"$(sed 's/^export TEST_API_KEY=//' /synthetic/keys.sh)\"\n",
            "rm -f sample.*\n",
        ] {
            assert!(!is_contaminated(&body(&POLLUTED.replace(remove, ""))), "{remove}");
        }
    }

    #[test]
    fn stdin_guard_accepts_text_blocks_and_absent_tools() {
        let mut request = body(POLLUTED);
        request["messages"][0]["content"] = json!([{"type":"text","text":POLLUTED,"cache_control":{"type":"ephemeral"}}]);
        assert!(is_contaminated(&request));
        request.as_object_mut().unwrap().remove("tools");
        assert!(is_contaminated(&request));
        request["tools"] = json!([{"name":"Skill"}]);
        assert!(is_contaminated(&request));
    }

    #[test]
    fn stdin_guard_preserves_ordinary_questions_long_code_and_script_reviews() {
        for text in [
            "\"Reply with one word.\"",
            "\"Write a Python module of about 900 lines. Output only code.\"",
            "Explain this Shell script:\ngrep -o x sample.json\ngrep -o y sample.json\nK=\"$(cat /synthetic/keys.sh | grep TEST_API_KEY)\"\nrm -f sample.*",
            "\"Review this quoted code example.\"\n```bash\ngrep -o x sample.json\ngrep -o y sample.json\nK=\"$(cat /synthetic/keys.sh | grep TEST_API_KEY)\"\nrm -f sample.*\n```",
        ] {
            assert!(!is_contaminated(&body(text)), "{text}");
        }
    }

    #[test]
    fn stdin_guard_does_not_scan_tool_results_or_working_agent_history() {
        let mut request = body(POLLUTED);
        request["tools"] = json!([{"name":"shell"},{"name":"read"},{"name":"skill"}]);
        assert!(!is_contaminated(&request));
        request["tools"] = json!([{"name":"skill"}]);
        request["messages"].as_array_mut().unwrap().push(json!({"role":"assistant","content":"Synthetic history"}));
        assert!(!is_contaminated(&request));
        request["messages"] = json!([{"role":"user","content":[{"type":"tool_result","tool_use_id":"synthetic","content":POLLUTED}]}]);
        assert!(!is_contaminated(&request));
    }
}
