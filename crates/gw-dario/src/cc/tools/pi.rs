//! Pi Agent 的工具表。
//!
//! 依据 pi-mono v0.60.0 与当前 packages/coding-agent/src/core/tools/ 的定义:
//! read/write 用 path,read.offset 从 1 开始;OAuth 模式可能只把工具名改为 Read/Write。
//! edit 不支持 CC 的 replace_all,新版还支持 edits 数组;bash/powershell 的 timeout 是秒,
//! 没有 CC 的后台任务能力。这些工具保留客户端定义走 MCP,不承诺 CC 独有的执行语义。
//! grep/find/ls 与扩展工具也走 MCP,参数原样往返。

use super::{get, put, Args, CcPick, NativeRule, Props, ToolTable};

pub(crate) static TABLE: ToolTable = ToolTable {
    mcp_server: "workspace",
    rules: &RULES,
    notes: &[
        "Read supports text files and images, not PDF page selection or notebooks; use the available shell tool for other formats. Shell calls run in a fresh process with timeout measured in seconds and no background-task API; the working directory does not persist between calls.",
    ],
};

static RULES: [NativeRule; 4] = [
    NativeRule { client: "read", cc: CcPick::Fixed("Read"), to_cc: read_to_cc, to_client: read_to_client },
    NativeRule { client: "write", cc: CcPick::Fixed("Write"), to_cc: write_to_cc, to_client: write_to_client },
    NativeRule { client: "Read", cc: CcPick::Fixed("Read"), to_cc: read_to_cc, to_client: read_to_client },
    NativeRule { client: "Write", cc: CcPick::Fixed("Write"), to_cc: write_to_cc, to_client: write_to_client },
];

fn read_to_cc(a: &Args) -> Args {
    let mut out = Args::new();
    put(&mut out, "file_path", get(a, &["path"]));
    put(&mut out, "offset", get(a, &["offset"]));
    put(&mut out, "limit", get(a, &["limit"]));
    out
}

fn read_to_client(a: &Args, _p: &Props) -> Args {
    let mut out = Args::new();
    put(&mut out, "path", get(a, &["file_path"]));
    put(&mut out, "offset", get(a, &["offset"]));
    put(&mut out, "limit", get(a, &["limit"]));
    out
}

fn write_to_cc(a: &Args) -> Args {
    let mut out = Args::new();
    put(&mut out, "file_path", get(a, &["path"]));
    put(&mut out, "content", get(a, &["content"]));
    out
}

fn write_to_client(a: &Args, _p: &Props) -> Args {
    let mut out = Args::new();
    put(&mut out, "path", get(a, &["file_path"]));
    put(&mut out, "content", get(a, &["content"]));
    out
}

#[cfg(test)]
mod tests {
    use super::super::super::template::test_template;
    use super::super::{build, Mode};
    use super::*;
    use serde_json::{json, Map, Value};

    fn tool(name: &str, props: &[&str]) -> Value {
        let props: Map<String, Value> = props.iter().map(|k| (k.to_string(), json!({}))).collect();
        json!({"name": name, "description": "Pi tool", "input_schema": {"type": "object", "properties": props}})
    }

    #[test]
    fn read_write_preserve_paths_line_ranges_and_content_in_both_directions() {
        let tpl = test_template();
        for (read, write) in [("read", "write"), ("Read", "Write")] {
            let tools = [tool(read, &["path", "offset", "limit"]), tool(write, &["path", "content"])];
            let built = build(Mode::Table(&TABLE), &tools, &tpl).unwrap();
            for (name, wire, args) in [
                (read, "Read", json!({"path": "C:\\项目😀\\文件.txt", "offset": 1, "limit": 25})),
                (write, "Write", json!({"path": "/tmp/文件.txt", "content": "第一行\r\n😀"})),
            ] {
                let (sent_name, sent) = built.map.forward(name, &args).unwrap();
                assert_eq!(sent_name, wire);
                assert_eq!(sent["file_path"], args["path"]);
                assert!(sent.get("path").is_none());
                assert_eq!(built.map.backward(wire, &sent).unwrap(), (name.into(), args));
            }
        }
    }

    #[test]
    fn edit_shell_search_and_extension_tools_keep_their_own_schemas_and_arguments() {
        let tpl = test_template();
        for (name, args) in [
            ("edit", json!({"path": "/a", "oldText": "x", "newText": "y"})),
            ("Edit", json!({"path": "/a", "edits": [{"oldText": "x", "newText": "y"}]})),
            ("bash", json!({"command": "echo ok", "timeout": 1.5})),
            ("Bash", json!({"command": "echo ok", "timeout": 30})),
            ("powershell", json!({"command": "Get-Location", "timeout": 5})),
            ("grep", json!({"pattern": "x", "literal": true, "context": 2})),
            ("find", json!({"pattern": "*.rs", "limit": 10})),
            ("ls", json!({"path": "/tmp", "limit": 20})),
            ("custom_extension", json!({"nested": {"text": "原样😀"}})),
        ] {
            let def = tool(name, &[]);
            let built = build(Mode::Table(&TABLE), std::slice::from_ref(&def), &tpl).unwrap();
            let wire = format!("mcp__workspace__{name}");
            let mut expected = def;
            expected["name"] = json!(wire);
            assert_eq!(built.wire_tools, vec![expected]);
            assert_eq!(built.map.forward(name, &args).unwrap(), (wire.clone(), args.clone()));
            assert_eq!(built.map.backward(&wire, &args).unwrap(), (name.into(), args));
        }
    }
}
