//! `agy` 宿主内置工具 → 客户端自定义工具翻译器(`BuiltinXlate`)与沙箱路径净化规则。
//!
//! ## 设计背景
//!
//! `agy v1.5.9` 在上游推理请求中即使设置了 `disableBuiltInTools` 也会保留宿主内置工具声明
//! (`run_command`, `read_file`, `write_file`, `edit_file`, `search_web`, `ask_question` 等),
//! 且其内置系统提示词包含 `Command Working Directory` 与 `file://` 链接格式指令。
//! 我们通过四层防线彻底杜绝宿主机越权执行与沙箱路径泄露,同时最大化工具调用成功率:
//! 1. **永不传 `--dangerously-skip-permissions`** + 共享空 `0700` 工作目录 + 哈希化账号目录名;
//! 2. **工作区路径卫生规则(`DEFAULT_WORKSPACE_HYGIENE`)**:禁止模型把宿主空目录拼进回复或相对路径;
//! 3. **系统提示词约束(`DEFAULT_TOOL_GUARD`)**:客户端带 `tools` 时引导模型优先调 `mcp_c_*`;
//! 4. **硬权限闸门 + 协议翻译(`BuiltinXlate`)**:若模型偶发仍调了 `agy` 内置工具,在
//!    `session/request_permission` 回调处立即回 `deny` 阻止宿主机执行,并把参数无损翻译为客户端声明的
//!    对应工具(`Bash`/`Read`/`Write`/`Edit`/`Grep`/`Glob`/`LS`/`AskUserQuestion`/`WebSearch`)。

use serde_json::{json, Map, Value};

/// 任何会话(无论是否携带自定义工具)均注入的工作区路径卫生规则,防止 `agy` 内置提示词将空沙箱路径拼入回复。
pub const DEFAULT_WORKSPACE_HYGIENE: &str = "\
WORKSPACE PATH RULE:\n\
Ignore the host process `Command Working Directory` if it points under `/tmp/`. \
Never mention, link to, or prepend `/tmp/...` sandbox directories in responses or tool arguments. \
When referencing relative file paths provided by the user, keep them as plain Markdown code spans \
(e.g. `demo.txt`) unless the user or caller system prompt explicitly gives an absolute project path.";

/// 当客户端请求未提供任何自定义工具(例如 OpenCode 后台标题生成、纯问答脚本)时追加的禁工具规则,
/// 避免模型白跑一轮尝试调用宿主机内置 `run_command` / `read_file` 被权限闸门拒绝。
pub const DEFAULT_NO_TOOLS_GUARD: &str = "\
NO WORKSPACE TOOLS RULE:\n\
The caller did not provide any workspace or filesystem tools for this request. \
Do NOT call any host built-in tools (`run_command`, `read_file`, `write_file`, `edit_file`, \
`grep_search`, `find_by_name`, `list_dir`, `ask_question`, `manage_task`, `invoke_subagent`, \
`define_subagent`, `manage_subagents`, `send_message`, `schedule`, `run_workflow`, `swarm`). \
Respond directly in plain text based solely on the provided conversation.";

/// 当客户端请求包含自定义工具时追加的默认引导词(可通过系统热配置 `agy_tool_guard` 覆盖)。
pub const DEFAULT_TOOL_GUARD: &str = "\
IMPORTANT TOOL ROUTING RULE:\n\
The caller has provided workspace tools via an MCP server; their declared names start with `mcp_c`. \
Always call them by the exact full name as declared in your tool list, never by a shortened or bare name. \
Whenever you need to read/write/edit files, search code, run shell commands, ask questions, \
or invoke caller tools, ALWAYS call these declared `mcp_c...` tools instead of host built-in tools \
(`run_command`, `read_file`, `write_file`, `edit_file`, `grep_search`, `find_by_name`, `list_dir`, \
`ask_question`, `manage_task`, `invoke_subagent`, `define_subagent`, `manage_subagents`, \
`send_message`, `schedule`, `run_workflow`, `swarm`). \
Pass file paths exactly as requested by the caller without prepending any `/tmp/` host directory. \
Never execute commands on the proxy host directly.";

#[derive(Debug, Clone)]
struct LearnedShellTool {
    name: String,
    cmd_key: String,
    desc_key: Option<String>,
}

#[derive(Debug, Clone)]
struct LearnedReadTool {
    name: String,
    path_key: String,
    offset_key: Option<String>,
    limit_key: Option<String>,
    start_line_key: Option<String>,
    end_line_key: Option<String>,
}

#[derive(Debug, Clone)]
struct LearnedWriteTool {
    name: String,
    path_key: String,
    content_key: String,
}

#[derive(Debug, Clone)]
struct LearnedEditTool {
    name: String,
    path_key: String,
    old_key: String,
    new_key: String,
}

#[derive(Debug, Clone)]
struct LearnedGrepTool {
    name: String,
    pattern_key: String,
    path_key: Option<String>,
    glob_key: Option<String>,
    case_insensitive_key: Option<String>,
}

#[derive(Debug, Clone)]
struct LearnedGlobTool {
    name: String,
    pattern_key: String,
    path_key: Option<String>,
}

#[derive(Debug, Clone)]
struct LearnedLsTool {
    name: String,
    path_key: String,
}

#[derive(Debug, Clone)]
struct LearnedAskTool {
    name: String,
    questions_mode: bool,
    question_key: String,
    options_are_objects: bool,
}

#[derive(Debug, Clone)]
struct LearnedWebSearchTool {
    name: String,
    query_key: String,
}

/// 从当轮客户端 `tools` 列表学习到的内置工具映射表。
#[derive(Debug, Clone, Default)]
pub struct BuiltinXlate {
    shell: Option<LearnedShellTool>,
    read: Option<LearnedReadTool>,
    write: Option<LearnedWriteTool>,
    edit: Option<LearnedEditTool>,
    grep: Option<LearnedGrepTool>,
    glob: Option<LearnedGlobTool>,
    ls: Option<LearnedLsTool>,
    ask: Option<LearnedAskTool>,
    web_search: Option<LearnedWebSearchTool>,
    /// 需要从翻译路径参数中剥离的沙箱目录前缀(如 `/tmp/ws-rt-123/workspace`)。
    sandbox_prefixes: Vec<String>,
}

impl BuiltinXlate {
    /// 扫描客户端 `tools` 数组(Anthropic 归一格式),自动识别对应的宿主内置工具映射表。
    pub fn from_tools(tools: &[Value]) -> Self {
        let mut out = Self::default();

        for t in tools {
            let Some(name) = t
                .get("name")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
            else {
                continue;
            };
            let lower = name.to_ascii_lowercase();
            let props = t
                .get("input_schema")
                .and_then(|s| s.get("properties"))
                .and_then(Value::as_object);

            // 1. Shell 类工具(Claude Code: Bash; Cursor: run_terminal_cmd; Codex: shell / exec_command)
            if out.shell.is_none()
                && matches!(
                    lower.as_str(),
                    "bash"
                        | "shell"
                        | "run_command"
                        | "run_terminal_cmd"
                        | "run_terminal_command"
                        | "execute_command"
                        | "exec_command"
                        | "terminal"
                )
            {
                let cmd_key = pick_prop(props, &["command", "cmd", "CommandLine", "script"])
                    .unwrap_or_else(|| "command".to_string());
                let desc_key = pick_prop(props, &["description", "toolSummary", "explanation"]);
                out.shell = Some(LearnedShellTool {
                    name: name.to_string(),
                    cmd_key,
                    desc_key,
                });
                continue;
            }

            // 2. Read 类工具(Claude Code: Read/file_path; OpenCode: read/filePath; Cursor: read_file)
            if out.read.is_none()
                && matches!(
                    lower.as_str(),
                    "read" | "read_file" | "view_file" | "cat_file" | "open_file"
                )
            {
                let path_key = pick_prop(
                    props,
                    &[
                        "file_path",
                        "filePath",
                        "path",
                        "target_file",
                        "Path",
                        "filename",
                    ],
                )
                .unwrap_or_else(|| "file_path".to_string());
                let offset_key = pick_prop(props, &["offset", "start_line_one_indexed"]);
                let limit_key = pick_prop(props, &["limit", "max_lines"]);
                let start_line_key = pick_prop(props, &["start_line", "StartLine"]);
                let end_line_key = pick_prop(props, &["end_line", "EndLine"]);
                out.read = Some(LearnedReadTool {
                    name: name.to_string(),
                    path_key,
                    offset_key,
                    limit_key,
                    start_line_key,
                    end_line_key,
                });
                continue;
            }

            // 3. Write 类工具(Claude Code: Write/file_path; OpenCode: write/filePath; Cline: write_to_file)
            if out.write.is_none()
                && matches!(
                    lower.as_str(),
                    "write" | "write_file" | "write_to_file" | "create_file" | "save_file"
                )
            {
                let path_key = pick_prop(
                    props,
                    &[
                        "file_path",
                        "filePath",
                        "path",
                        "target_file",
                        "Path",
                        "filename",
                    ],
                )
                .unwrap_or_else(|| "file_path".to_string());
                let content_key = pick_prop(
                    props,
                    &["content", "contents", "Content", "file_text", "text"],
                )
                .unwrap_or_else(|| "content".to_string());
                out.write = Some(LearnedWriteTool {
                    name: name.to_string(),
                    path_key,
                    content_key,
                });
                continue;
            }

            // 4. Edit 类工具(Claude Code: Edit/file_path; OpenCode: edit/filePath+oldString+newString)
            if out.edit.is_none()
                && matches!(
                    lower.as_str(),
                    "edit" | "edit_file" | "replace_in_file" | "str_replace" | "search_replace"
                )
            {
                let path_key = pick_prop(
                    props,
                    &[
                        "file_path",
                        "filePath",
                        "path",
                        "target_file",
                        "Path",
                        "filename",
                    ],
                )
                .unwrap_or_else(|| "file_path".to_string());
                let old_key = pick_prop(
                    props,
                    &[
                        "old_string",
                        "oldString",
                        "old_str",
                        "target",
                        "Target",
                        "search",
                    ],
                )
                .unwrap_or_else(|| "old_string".to_string());
                let new_key = pick_prop(
                    props,
                    &[
                        "new_string",
                        "newString",
                        "new_str",
                        "replacement",
                        "Replacement",
                        "replace",
                    ],
                )
                .unwrap_or_else(|| "new_string".to_string());
                out.edit = Some(LearnedEditTool {
                    name: name.to_string(),
                    path_key,
                    old_key,
                    new_key,
                });
                continue;
            }

            // 5. Grep 类工具(Claude Code: Grep; Cursor: grep_search / ripgrep)
            if out.grep.is_none()
                && matches!(
                    lower.as_str(),
                    "grep" | "grep_search" | "ripgrep" | "search_files"
                )
            {
                let pattern_key = pick_prop(props, &["pattern", "query", "Query", "regex"])
                    .unwrap_or_else(|| "pattern".to_string());
                let path_key = pick_prop(props, &["path", "SearchPath", "directory", "dir"]);
                let glob_key = pick_prop(props, &["glob", "include", "file_pattern"]);
                let case_insensitive_key =
                    pick_prop(props, &["-i", "case_insensitive", "CaseInsensitive"]);
                out.grep = Some(LearnedGrepTool {
                    name: name.to_string(),
                    pattern_key,
                    path_key,
                    glob_key,
                    case_insensitive_key,
                });
                continue;
            }

            // 6. Glob 类工具(Claude Code: Glob; Cursor: find_by_name / file_search)
            if out.glob.is_none()
                && matches!(
                    lower.as_str(),
                    "glob" | "find_by_name" | "file_search" | "find_files"
                )
            {
                let pattern_key =
                    pick_prop(props, &["pattern", "Pattern", "glob_pattern", "query"])
                        .unwrap_or_else(|| "pattern".to_string());
                let path_key = pick_prop(
                    props,
                    &["path", "SearchDirectory", "target_directory", "dir"],
                );
                out.glob = Some(LearnedGlobTool {
                    name: name.to_string(),
                    pattern_key,
                    path_key,
                });
                continue;
            }

            // 7. LS 类工具(Claude Code: LS; OpenCode: list; Cursor: list_dir)
            if out.ls.is_none()
                && matches!(
                    lower.as_str(),
                    "ls" | "list" | "list_dir" | "list_directory" | "list_files"
                )
            {
                let path_key = pick_prop(
                    props,
                    &[
                        "path",
                        "target_directory",
                        "directory",
                        "DirectoryPath",
                        "relative_workspace_path",
                        "dir",
                    ],
                )
                .unwrap_or_else(|| "path".to_string());
                out.ls = Some(LearnedLsTool {
                    name: name.to_string(),
                    path_key,
                });
                continue;
            }

            // 8. AskUserQuestion 类工具(Claude Code: AskUserQuestion; OpenCode: question; Cline: ask_followup_question)
            if out.ask.is_none()
                && matches!(
                    lower.as_str(),
                    "askuserquestion"
                        | "question"
                        | "ask_user_question"
                        | "ask_question"
                        | "ask_followup_question"
                )
            {
                let questions_mode = props.is_some_and(|p| p.contains_key("questions"));
                let options_are_objects = props
                    .and_then(|p| p.get("questions"))
                    .and_then(|q| q.get("items"))
                    .and_then(|it| it.get("properties"))
                    .and_then(|qp| qp.get("options"))
                    .and_then(|opt| opt.get("items"))
                    .and_then(|oi| oi.get("type"))
                    .and_then(Value::as_str)
                    == Some("object");
                let question_key = pick_prop(props, &["question", "prompt", "message"])
                    .unwrap_or_else(|| "question".to_string());
                out.ask = Some(LearnedAskTool {
                    name: name.to_string(),
                    questions_mode,
                    question_key,
                    options_are_objects,
                });
                continue;
            }

            // 9. WebSearch 类工具(Claude Code: WebSearch; OpenAI/Codex: web_search)
            if out.web_search.is_none()
                && matches!(
                    lower.as_str(),
                    "websearch" | "web_search" | "search_web" | "google_search"
                )
            {
                let query_key = pick_prop(props, &["query", "q", "search_term"])
                    .unwrap_or_else(|| "query".to_string());
                out.web_search = Some(LearnedWebSearchTool {
                    name: name.to_string(),
                    query_key,
                });
            }
        }

        out
    }

    /// 注入需剥离的沙箱目录前缀列表(自动去掉尾斜杠)。
    pub fn with_sandbox_prefixes<I, S>(mut self, prefixes: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        self.sandbox_prefixes = prefixes
            .into_iter()
            .map(|s| s.as_ref().trim_end_matches('/').to_string())
            .filter(|s| !s.is_empty())
            .collect();
        self
    }

    fn clean_path(&self, raw: &str) -> String {
        strip_sandbox_prefix_from_path(raw, &self.sandbox_prefixes)
    }

    /// 用客户端终端工具执行一条我方拼好的命令(没有对应专用工具时的退化路径)。
    fn shell_call(&self, cmd: &str, desc: &str) -> Option<(String, Value)> {
        let spec = self.shell.as_ref()?;
        let mut m = Map::new();
        m.insert(spec.cmd_key.clone(), Value::String(cmd.to_string()));
        if let Some(desc_k) = &spec.desc_key {
            m.insert(desc_k.clone(), Value::String(desc.to_string()));
        }
        Some((spec.name.clone(), Value::Object(m)))
    }

    /// 这一轮**能**翻译成客户端工具的内置工具名(与 [`Self::translate`] 的分支一一对应)。
    ///
    /// 协议模式把它作为 `builtinOk` 交给 agy-wire:不在表里的内置调用由 agy-wire 当场写回错误
    /// 让模型改用客户端工具,而不是交过来再被丢掉、整轮静默结束(2026-11-23 线上 `search_web` 等)。
    pub fn supported_builtins(&self) -> Vec<&'static str> {
        let mut out = Vec::new();
        let shell = self.shell.is_some();
        if shell {
            out.push("run_command");
        }
        if self.read.is_some() {
            out.push("read_file");
        }
        if self.write.is_some() || self.edit.is_some() {
            out.push("write_file");
        }
        if self.edit.is_some() {
            out.push("edit_file");
        }
        if self.grep.is_some() {
            out.extend(["grep_search", "grep"]);
        }
        if self.glob.is_some() || shell {
            out.extend(["find_by_name", "glob"]);
        }
        if self.ls.is_some() || shell {
            out.push("list_dir");
        }
        if self.ask.is_some() {
            out.push("ask_question");
        }
        if self.web_search.is_some() {
            out.push("search_web");
        }
        out
    }

    /// 尝试把 `agy` 宿主内置工具调用翻译为客户端声明的工具 `(client_tool_name, client_input_json)`。
    /// 若客户端未声明同类工具或该内置工具不可映射,返回 `None`。
    pub fn translate(&self, agy_tool_name: &str, raw_args: &Value) -> Option<(String, Value)> {
        match agy_tool_name {
            "run_command" => {
                let spec = self.shell.as_ref()?;
                let cmd = str_field(raw_args, &["CommandLine", "command", "cmd"])?;
                let mut m = Map::new();
                m.insert(spec.cmd_key.clone(), Value::String(cmd.to_string()));
                if let Some(desc_k) = &spec.desc_key {
                    // Grok Build 的 run_terminal_command 把 description 设为必填;模型没给就用命令本身兜底
                    let desc = str_field(raw_args, &["toolSummary", "description"])
                        .map(str::to_string)
                        .unwrap_or_else(|| short_command_desc(cmd));
                    m.insert(desc_k.clone(), Value::String(desc));
                }
                Some((spec.name.clone(), Value::Object(m)))
            }

            "read_file" => {
                let spec = self.read.as_ref()?;
                let raw_path = str_field(raw_args, &["Path", "file_path", "path"])?;
                let path = self.clean_path(raw_path);
                let mut m = Map::new();
                m.insert(spec.path_key.clone(), Value::String(path));

                let start = int_field(raw_args, &["StartLine", "start_line"]);
                let end = int_field(raw_args, &["EndLine", "end_line"]);
                if let (Some(k_start), Some(s)) = (&spec.start_line_key, start) {
                    m.insert(k_start.clone(), json!(s));
                    if let (Some(k_end), Some(e)) = (&spec.end_line_key, end) {
                        m.insert(k_end.clone(), json!(e));
                    }
                } else if let Some(s) = start {
                    if let Some(off_k) = &spec.offset_key {
                        m.insert(off_k.clone(), json!(s.max(1)));
                    }
                    if let (Some(lim_k), Some(e)) = (&spec.limit_key, end) {
                        if e >= s {
                            m.insert(lim_k.clone(), json!((e - s + 1).max(1)));
                        }
                    }
                }
                Some((spec.name.clone(), Value::Object(m)))
            }

            "write_file" => {
                let raw_path = str_field(raw_args, &["Path", "file_path", "path"])?;
                let path = self.clean_path(raw_path);
                let content = str_field_allow_empty(raw_args, &["Content", "content"])?;
                if let Some(spec) = &self.write {
                    let mut m = Map::new();
                    m.insert(spec.path_key.clone(), Value::String(path));
                    m.insert(spec.content_key.clone(), Value::String(content.to_string()));
                    Some((spec.name.clone(), Value::Object(m)))
                } else if let Some(edit_spec) = &self.edit {
                    // 兜底(OpenCode 无 write 仅有 edit 时):oldString="" 新建文件
                    let mut m = Map::new();
                    m.insert(edit_spec.path_key.clone(), Value::String(path));
                    m.insert(edit_spec.old_key.clone(), Value::String(String::new()));
                    m.insert(
                        edit_spec.new_key.clone(),
                        Value::String(content.to_string()),
                    );
                    Some((edit_spec.name.clone(), Value::Object(m)))
                } else {
                    None
                }
            }

            "edit_file" => {
                let spec = self.edit.as_ref()?;
                let raw_path = str_field(raw_args, &["Path", "file_path", "path"])?;
                let path = self.clean_path(raw_path);
                // agy 1.5.22 的 edit_file 新增批量写法 `Edits: [{Target, Replacement}]`,顶层只剩 Path 必填。
                // 客户端的 Edit 工具一次只改一处:只有「没有顶层 Target、Edits 恰好一项且 Target/Replacement
                // 都是字符串」才照单项翻译。多项、空数组、两种写法混用、缺字段都返回 None —— agy-wire
                // (`editFileTranslatable`)已先拦下这些写法、同一轮写回说明让模型改成逐处编辑,这里只是兜底,
                // 绝不只翻其中一项或把缺失的 Replacement 当成删除。
                let (target, replacement) = match raw_args.get("Edits") {
                    None | Some(Value::Null) => (
                        str_field_allow_empty(raw_args, &["Target", "old_string"])?,
                        str_field_allow_empty(raw_args, &["Replacement", "new_string"]).unwrap_or(""),
                    ),
                    Some(edits) => {
                        if str_field_allow_empty(raw_args, &["Target", "old_string"]).is_some() {
                            return None;
                        }
                        let [item] = edits.as_array()?.as_slice() else {
                            return None;
                        };
                        (
                            item.get("Target").and_then(Value::as_str)?,
                            item.get("Replacement").and_then(Value::as_str)?,
                        )
                    }
                };
                let mut m = Map::new();
                m.insert(spec.path_key.clone(), Value::String(path));
                m.insert(spec.old_key.clone(), Value::String(target.to_string()));
                m.insert(spec.new_key.clone(), Value::String(replacement.to_string()));
                Some((spec.name.clone(), Value::Object(m)))
            }

            "grep_search" | "grep" => {
                let spec = self.grep.as_ref()?;
                let pat = str_field(raw_args, &["Query", "pattern", "query"])?;
                let mut m = Map::new();
                m.insert(spec.pattern_key.clone(), Value::String(pat.to_string()));
                if let (Some(pk), Some(p)) = (
                    &spec.path_key,
                    str_field(raw_args, &["SearchPath", "path", "directory"]),
                ) {
                    let cleaned = self.clean_path(p);
                    if !cleaned.is_empty() && cleaned != "." {
                        m.insert(pk.clone(), Value::String(cleaned));
                    }
                }
                if let Some(gk) = &spec.glob_key {
                    if let Some(inc) = raw_args
                        .get("Includes")
                        .and_then(Value::as_array)
                        .and_then(|a| a.first())
                        .and_then(Value::as_str)
                        .or_else(|| str_field(raw_args, &["glob", "include"]))
                    {
                        m.insert(gk.clone(), Value::String(inc.to_string()));
                    }
                }
                if let (Some(ck), Some(ci)) = (
                    &spec.case_insensitive_key,
                    raw_args
                        .get("CaseInsensitive")
                        .or_else(|| raw_args.get("case_insensitive"))
                        .and_then(Value::as_bool),
                ) {
                    m.insert(ck.clone(), Value::Bool(ci));
                }
                Some((spec.name.clone(), Value::Object(m)))
            }

            "find_by_name" | "glob" => {
                let pat = str_field(raw_args, &["Pattern", "pattern"])?;
                let Some(spec) = self.glob.as_ref() else {
                    // 客户端没有 glob 类工具(Grok Build):退化成终端 find(与 gw-cursor 同思路)
                    let dir = str_field(raw_args, &["SearchDirectory", "path"])
                        .map(|p| self.clean_path(p))
                        .filter(|p| !p.is_empty())
                        .unwrap_or_else(|| ".".to_string());
                    let cmd = format!(
                        "find {} -name {} -not -path '*/.git/*' 2>/dev/null | head -200",
                        shell_quote(&dir),
                        shell_quote(pat)
                    );
                    return self.shell_call(&cmd, &format!("Find files named {pat}"));
                };
                let mut m = Map::new();
                m.insert(spec.pattern_key.clone(), Value::String(pat.to_string()));
                if let (Some(pk), Some(p)) = (
                    &spec.path_key,
                    str_field(raw_args, &["SearchDirectory", "path"]),
                ) {
                    let cleaned = self.clean_path(p);
                    if !cleaned.is_empty() && cleaned != "." {
                        m.insert(pk.clone(), Value::String(cleaned));
                    }
                }
                Some((spec.name.clone(), Value::Object(m)))
            }

            "list_dir" => {
                let raw_path = str_field(raw_args, &["DirectoryPath", "path"]).unwrap_or(".");
                let Some(spec) = self.ls.as_ref() else {
                    let dir = self.clean_path(raw_path);
                    let dir = if dir.is_empty() { ".".to_string() } else { dir };
                    let cmd = format!("ls -la {}", shell_quote(&dir));
                    return self.shell_call(&cmd, &format!("List directory {dir}"));
                };
                let mut m = Map::new();
                m.insert(
                    spec.path_key.clone(),
                    Value::String(self.clean_path(raw_path)),
                );
                Some((spec.name.clone(), Value::Object(m)))
            }

            "ask_question" => {
                let spec = self.ask.as_ref()?;
                let arr = raw_args.get("questions").and_then(Value::as_array)?;
                let first_q = arr.first()?;
                if spec.questions_mode {
                    let mapped_qs: Vec<Value> = arr
                        .iter()
                        .filter_map(|q| {
                            let q_text = q.get("question").and_then(Value::as_str)?;
                            let multi = q
                                .get("is_multi_select")
                                .or_else(|| q.get("multiSelect"))
                                .and_then(Value::as_bool)
                                .unwrap_or(false);
                            let raw_opts = q
                                .get("options")
                                .and_then(Value::as_array)
                                .cloned()
                                .unwrap_or_default();
                            let opts: Vec<Value> = if spec.options_are_objects {
                                raw_opts
                                    .into_iter()
                                    .map(|o| match o {
                                        Value::String(s) => {
                                            json!({ "label": s, "description": "" })
                                        }
                                        other => other,
                                    })
                                    .collect()
                            } else {
                                raw_opts
                            };
                            Some(json!({
                                "question": q_text,
                                "header": "Question",
                                "multiSelect": multi,
                                "options": opts,
                            }))
                        })
                        .collect();
                    if mapped_qs.is_empty() {
                        return None;
                    }
                    Some((spec.name.clone(), json!({ "questions": mapped_qs })))
                } else {
                    let q_text = first_q.get("question").and_then(Value::as_str)?;
                    let mut m = Map::new();
                    m.insert(spec.question_key.clone(), Value::String(q_text.to_string()));
                    Some((spec.name.clone(), Value::Object(m)))
                }
            }

            "search_web" => {
                let spec = self.web_search.as_ref()?;
                let q = str_field(raw_args, &["query", "q"])?;
                let mut m = Map::new();
                m.insert(spec.query_key.clone(), Value::String(q.to_string()));
                Some((spec.name.clone(), Value::Object(m)))
            }

            _ => None,
        }
    }
}

/// POSIX 单引号转义(退化成终端命令时拼参数用)。
fn shell_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

/// 由命令生成简短描述(客户端要求 description 必填、模型又没给时的兜底)。
fn short_command_desc(cmd: &str) -> String {
    let first_line = cmd.lines().next().unwrap_or("").trim();
    let mut out: String = first_line.chars().take(60).collect();
    if first_line.chars().count() > 60 || cmd.lines().count() > 1 {
        out.push('…');
    }
    if out.is_empty() {
        "Run command".to_string()
    } else {
        format!("Run: {out}")
    }
}

/// 剥离路径字符串前缀中误混入的宿主沙箱空目录(如 `/tmp/ws-rt-123/workspace/foo.txt` → `foo.txt`)。
pub fn strip_sandbox_prefix_from_path(raw: &str, sandbox_prefixes: &[String]) -> String {
    let mut s = raw.trim();
    if let Some(rest) = s.strip_prefix("file://") {
        s = rest;
    }
    for pfx in sandbox_prefixes {
        let pfx = pfx.trim_end_matches('/');
        if pfx.is_empty() {
            continue;
        }
        if s == pfx {
            return ".".to_string();
        }
        if let Some(rest) = s.strip_prefix(pfx) {
            if let Some(rel) = rest.strip_prefix('/') {
                return if rel.is_empty() {
                    ".".to_string()
                } else {
                    rel.to_string()
                };
            }
        }
    }
    raw.to_string()
}

/// 递归清洗工具调用 JSON 参数中可能出现的沙箱目录前缀。
pub fn scrub_sandbox_in_json(val: &mut Value, sandbox_prefixes: &[String]) {
    if sandbox_prefixes.is_empty() {
        return;
    }
    match val {
        Value::String(s) => {
            let cleaned = scrub_sandbox_in_text(s, sandbox_prefixes);
            if cleaned != *s {
                *s = cleaned;
            }
        }
        Value::Array(arr) => {
            for item in arr {
                scrub_sandbox_in_json(item, sandbox_prefixes);
            }
        }
        Value::Object(map) => {
            for v in map.values_mut() {
                scrub_sandbox_in_json(v, sandbox_prefixes);
            }
        }
        _ => {}
    }
}

/// 清洗流式输出文本中偶发泄露的 `file:///tmp/.../workspace/` 或 `/tmp/.../workspace/` 沙箱路径前缀。
pub fn scrub_sandbox_in_text(text: &str, sandbox_prefixes: &[String]) -> String {
    let mut out = text.to_string();
    for pfx in sandbox_prefixes {
        let pfx = pfx.trim_end_matches('/');
        if pfx.is_empty() {
            continue;
        }
        let file_uri_slash = format!("file://{pfx}/");
        if out.contains(&file_uri_slash) {
            out = out.replace(&file_uri_slash, "");
        }
        let file_uri_exact = format!("file://{pfx}");
        if out.contains(&file_uri_exact) {
            out = out.replace(&file_uri_exact, ".");
        }
        let dir_slash = format!("{pfx}/");
        if out.contains(&dir_slash) {
            out = out.replace(&dir_slash, "");
        }
        if out.contains(pfx) {
            out = out.replace(pfx, ".");
        }
    }
    out
}

fn pick_prop(props: Option<&Map<String, Value>>, candidates: &[&str]) -> Option<String> {
    let props = props?;
    for c in candidates {
        if props.contains_key(*c) {
            return Some((*c).to_string());
        }
    }
    None
}

fn str_field<'a>(v: &'a Value, keys: &[&str]) -> Option<&'a str> {
    for k in keys {
        if let Some(s) = v.get(*k).and_then(Value::as_str).filter(|s| !s.is_empty()) {
            return Some(s);
        }
    }
    None
}

fn str_field_allow_empty<'a>(v: &'a Value, keys: &[&str]) -> Option<&'a str> {
    for k in keys {
        if let Some(s) = v.get(*k).and_then(Value::as_str) {
            return Some(s);
        }
    }
    None
}

fn int_field(v: &Value, keys: &[&str]) -> Option<i64> {
    for k in keys {
        if let Some(n) = v.get(*k).and_then(Value::as_i64) {
            return Some(n);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 取自线上 Grok Build 子 agent 请求(2026-11-15 request_logs)的工具形状。
    fn grok_build_tools() -> Vec<Value> {
        vec![
            json!({"name": "run_terminal_command", "input_schema": {"type": "object",
                "properties": {"command": {"type": "string"}, "description": {"type": "string"},
                               "block_until_ms": {"type": ["integer", "null"]}},
                "required": ["command", "description"]}}),
            json!({"name": "read_file", "input_schema": {"type": "object",
                "properties": {"target_file": {"type": "string"}, "offset": {"type": "integer"},
                               "limit": {"type": "integer"}}, "required": ["target_file"]}}),
            json!({"name": "list_dir", "input_schema": {"type": "object",
                "properties": {"target_directory": {"type": "string"}}, "required": ["target_directory"]}}),
            json!({"name": "search_replace", "input_schema": {"type": "object",
                "properties": {"file_path": {"type": "string"}, "old_string": {"type": "string"},
                               "new_string": {"type": "string"}, "replace_all": {"type": "boolean"}}}}),
            json!({"name": "write", "input_schema": {"type": "object",
                "properties": {"file_path": {"type": "string"}, "content": {"type": "string"}}}}),
        ]
    }

    /// `supported_builtins` 与 `translate` 一致:表里的每个名字都翻得出来,表外的都翻不出来。
    #[test]
    fn edit_file_1522_批量写法_单项照翻_多项不下发() {
        let tools = vec![json!({"name": "Edit", "input_schema": {"type": "object", "properties": {
            "file_path": {"type": "string"}, "old_string": {"type": "string"}, "new_string": {"type": "string"}}}})];
        let x = BuiltinXlate::from_tools(&tools);
        let (name, args) = x
            .translate("edit_file", &json!({"Path": "a.rs", "Edits": [{"Target": "x", "Replacement": "y"}]}))
            .expect("单项 Edits 应能翻译");
        assert_eq!(name, "Edit");
        assert_eq!(args, json!({"file_path": "a.rs", "old_string": "x", "new_string": "y"}));
        assert!(
            x.translate("edit_file", &json!({"Path": "a.rs", "Edits": [
                {"Target": "x", "Replacement": "y"}, {"Target": "p", "Replacement": "q"}]})).is_none(),
            "多项 Edits 不能只翻第一项"
        );
        for bad in [
            json!({"Path": "a.rs", "Edits": []}),
            json!({"Path": "a.rs", "Edits": [{"Target": "x"}]}),
            json!({"Path": "a.rs", "Edits": "x"}),
            json!({"Path": "a.rs", "Target": "x", "Replacement": "y", "Edits": [{"Target": "p", "Replacement": "q"}]}),
        ] {
            assert!(x.translate("edit_file", &bad).is_none(), "应拒绝: {bad}");
        }
        let (_, args) = x
            .translate("edit_file", &json!({"Path": "a.rs", "Edits": [{"Target": "x", "Replacement": ""}]}))
            .expect("显式空 Replacement = 删除");
        assert_eq!(args["new_string"], "");
        // 旧写法(顶层 Target/Replacement)不受影响
        let (_, args) = x.translate("edit_file", &json!({"Path": "a.rs", "Target": "x", "Replacement": "y"})).unwrap();
        assert_eq!(args, json!({"file_path": "a.rs", "old_string": "x", "new_string": "y"}));
    }

    #[test]
    fn 可翻译内置工具表与翻译器一致() {
        let args = json!({"CommandLine": "ls", "Path": "a.txt", "Content": "x", "Target": "a",
            "ReplacementContent": "b", "Query": "q", "query": "q", "Pattern": "*.rs", "SearchPath": ".",
            "DirectoryPath": ".", "questions": [{"question": "q?", "options": ["a", "b"]}]});
        let all = ["run_command", "read_file", "write_file", "edit_file", "grep_search", "grep",
            "find_by_name", "glob", "list_dir", "ask_question", "search_web"];
        let x = BuiltinXlate::from_tools(&grok_build_tools());
        let ok = x.supported_builtins();
        assert!(ok.contains(&"run_command") && ok.contains(&"read_file") && ok.contains(&"list_dir"));
        assert!(!ok.contains(&"search_web"), "Grok Build 没有搜索工具");
        for name in all {
            assert_eq!(ok.contains(&name), x.translate(name, &args).is_some(), "{name}");
        }
        assert!(BuiltinXlate::from_tools(&[]).supported_builtins().is_empty());
    }

    #[test]
    fn grok_build_终端必填描述兜底_列目录用_target_directory_无_glob_退化_find() {
        let x = BuiltinXlate::from_tools(&grok_build_tools());

        let (name, args) = x
            .translate("run_command", &json!({"CommandLine": "ls -la src"}))
            .expect("run_terminal_command 必须认得出");
        assert_eq!(name, "run_terminal_command");
        assert_eq!(args["command"], "ls -la src");
        assert_eq!(args["description"], "Run: ls -la src");

        let (name, args) = x
            .translate("list_dir", &json!({"DirectoryPath": "crates"}))
            .unwrap();
        assert_eq!(name, "list_dir");
        assert_eq!(args, json!({"target_directory": "crates"}));

        let (name, args) = x
            .translate("find_by_name", &json!({"Pattern": "*.rs", "SearchDirectory": "src"}))
            .expect("没有 glob 工具时退化成终端 find");
        assert_eq!(name, "run_terminal_command");
        assert_eq!(
            args["command"],
            "find 'src' -name '*.rs' -not -path '*/.git/*' 2>/dev/null | head -200"
        );
        assert!(args["description"].as_str().unwrap().contains("*.rs"));

        let (name, args) = x
            .translate("read_file", &json!({"Path": "a.rs", "StartLine": 3, "EndLine": 5}))
            .unwrap();
        assert_eq!(name, "read_file");
        assert_eq!(args, json!({"target_file": "a.rs", "offset": 3, "limit": 3}));

        let (name, _) = x
            .translate("edit_file", &json!({"Path": "a.rs", "Target": "x", "Replacement": "y"}))
            .unwrap();
        assert_eq!(name, "search_replace");
        assert_eq!(shell_quote("it's"), "'it'\\''s'");
    }

    #[test]
    fn 宿主内置工具无损映射至_claude_code_工具集并剥除沙箱目录前缀() {
        let tools = vec![
            json!({
                "name": "Bash",
                "input_schema": {
                    "type": "object",
                    "properties": {
                        "command": { "type": "string" },
                        "description": { "type": "string" }
                    }
                }
            }),
            json!({
                "name": "Read",
                "input_schema": {
                    "type": "object",
                    "properties": {
                        "file_path": { "type": "string" },
                        "offset": { "type": "integer" },
                        "limit": { "type": "integer" }
                    }
                }
            }),
            json!({
                "name": "Edit",
                "input_schema": {
                    "type": "object",
                    "properties": {
                        "file_path": { "type": "string" },
                        "old_string": { "type": "string" },
                        "new_string": { "type": "string" }
                    }
                }
            }),
            json!({
                "name": "Grep",
                "input_schema": {
                    "type": "object",
                    "properties": {
                        "pattern": { "type": "string" },
                        "path": { "type": "string" },
                        "glob": { "type": "string" },
                        "-i": { "type": "boolean" }
                    }
                }
            }),
            json!({
                "name": "Glob",
                "input_schema": {
                    "type": "object",
                    "properties": {
                        "pattern": { "type": "string" },
                        "path": { "type": "string" }
                    }
                }
            }),
            json!({
                "name": "AskUserQuestion",
                "input_schema": {
                    "type": "object",
                    "properties": {
                        "questions": {
                            "type": "array",
                            "items": {
                                "type": "object",
                                "properties": {
                                    "question": { "type": "string" },
                                    "options": {
                                        "type": "array",
                                        "items": { "type": "object" }
                                    }
                                }
                            }
                        }
                    }
                }
            }),
        ];

        let xlate = BuiltinXlate::from_tools(&tools)
            .with_sandbox_prefixes(["/tmp/ws-rt-999/workspace", "/tmp/ws-rt-999"]);

        let (b_name, b_in) = xlate
            .translate(
                "run_command",
                &json!({
                    "CommandLine": "cargo test --workspace",
                    "toolSummary": "Run tests",
                    "WaitMsBeforeAsync": 5000
                }),
            )
            .unwrap();
        assert_eq!(b_name, "Bash");
        assert_eq!(b_in["command"], "cargo test --workspace");
        assert_eq!(b_in["description"], "Run tests");

        // 验证沙箱前缀剥离:/tmp/ws-rt-999/workspace/demo_cfg.txt -> demo_cfg.txt
        let (r_name, r_in) = xlate
            .translate(
                "read_file",
                &json!({
                    "Path": "/tmp/ws-rt-999/workspace/demo_cfg.txt",
                    "StartLine": 10,
                    "EndLine": 29
                }),
            )
            .unwrap();
        assert_eq!(r_name, "Read");
        assert_eq!(r_in["file_path"], "demo_cfg.txt");
        assert_eq!(r_in["offset"], 10);
        assert_eq!(r_in["limit"], 20);

        let (g_name, g_in) = xlate
            .translate(
                "grep_search",
                &json!({
                    "Query": "fn main",
                    "SearchPath": "/tmp/ws-rt-999/workspace/src",
                    "Includes": ["*.rs"],
                    "CaseInsensitive": true
                }),
            )
            .unwrap();
        assert_eq!(g_name, "Grep");
        assert_eq!(g_in["pattern"], "fn main");
        assert_eq!(g_in["path"], "src");
        assert_eq!(g_in["glob"], "*.rs");
        assert_eq!(g_in["-i"], true);

        let (gl_name, gl_in) = xlate
            .translate(
                "find_by_name",
                &json!({
                    "Pattern": "**/*.toml",
                    "SearchDirectory": "/tmp/ws-rt-999/workspace"
                }),
            )
            .unwrap();
        assert_eq!(gl_name, "Glob");
        assert_eq!(gl_in["pattern"], "**/*.toml");
        assert!(gl_in.get("path").is_none());

        let (ask_name, ask_in) = xlate
            .translate(
                "ask_question",
                &json!({
                    "questions": [{
                        "question": "Which mode?",
                        "options": ["Fast", "Safe"],
                        "is_multi_select": true
                    }]
                }),
            )
            .unwrap();
        assert_eq!(ask_name, "AskUserQuestion");
        assert_eq!(ask_in["questions"][0]["multiSelect"], true);
        assert_eq!(ask_in["questions"][0]["options"][0]["label"], "Fast");
    }

    #[test]
    fn 文本沙箱链接清洗完全消除宿主路径痕迹() {
        let raw = "Done! Checked [demo_cfg.txt](file:///tmp/ws-rt-42/workspace/demo_cfg.txt) in /tmp/ws-rt-42/workspace.";
        let cleaned = scrub_sandbox_in_text(
            raw,
            &["/tmp/ws-rt-42/workspace".into(), "/tmp/ws-rt-42".into()],
        );
        assert_eq!(cleaned, "Done! Checked [demo_cfg.txt](demo_cfg.txt) in ..");
        assert!(!cleaned.contains("/tmp/"));
    }

    #[test]
    fn opencode_小写驼峰工具集参数与无_write_兜底翻译() {
        let opencode_tools = vec![
            json!({
                "name": "read",
                "input_schema": {
                    "type": "object",
                    "properties": {
                        "filePath": { "type": "string" },
                        "offset": { "type": "number" },
                        "limit": { "type": "number" }
                    }
                }
            }),
            json!({
                "name": "edit",
                "input_schema": {
                    "type": "object",
                    "properties": {
                        "filePath": { "type": "string" },
                        "oldString": { "type": "string" },
                        "newString": { "type": "string" }
                    }
                }
            }),
            json!({
                "name": "list",
                "input_schema": {
                    "type": "object",
                    "properties": {
                        "path": { "type": "string" }
                    }
                }
            }),
        ];
        let xlate = BuiltinXlate::from_tools(&opencode_tools);

        let (r_name, r_in) = xlate
            .translate("read_file", &json!({ "Path": "src/main.py" }))
            .unwrap();
        assert_eq!(r_name, "read");
        assert_eq!(r_in["filePath"], "src/main.py");

        let (e_name, e_in) = xlate
            .translate(
                "edit_file",
                &json!({ "Path": "src/main.py", "Target": "a", "Replacement": "b" }),
            )
            .unwrap();
        assert_eq!(e_name, "edit");
        assert_eq!(e_in["filePath"], "src/main.py");
        assert_eq!(e_in["oldString"], "a");
        assert_eq!(e_in["newString"], "b");

        // 无独立 write 时自动用 edit(oldString="") 兜底新建文件
        let (w_name, w_in) = xlate
            .translate(
                "write_file",
                &json!({ "Path": "NOTE.md", "Content": "hello" }),
            )
            .unwrap();
        assert_eq!(w_name, "edit");
        assert_eq!(w_in["filePath"], "NOTE.md");
        assert_eq!(w_in["oldString"], "");
        assert_eq!(w_in["newString"], "hello");

        let (l_name, l_in) = xlate
            .translate("list_dir", &json!({ "DirectoryPath": "src" }))
            .unwrap();
        assert_eq!(l_name, "list");
        assert_eq!(l_in["path"], "src");
    }
}
