//! Cursor 内建工具调用 → 调用方声明工具的翻译(终端/读写文件/搜索/列目录/抓取/子代理)。
//!
//! 2026-11-10 由 chat.rs 拆出(只搬不改行为)。

use super::*;

/// 内建调用 → 调用方声明工具的兼容转换表(2026-08-13)。
///
/// 收口的替代:模型抓了无前缀的内建工具(`Bash` 而不是 `gwtools-Bash`)时,
/// 把这次调用翻译成调用方**声明过的**同义工具的标准 `tool_use` 下发 ——
/// 客户端照常执行并在下一轮回传 tool_result,「半截回答 + 静默截断」变成
/// 无感成功。生产 12h 内建收口 302 次,终端/读文件是绝对大头。
///
/// 表在请求开头按本次声明的 `tools` 生成一次:
/// - 工具名复用 [`capability_redirects`] 的保守匹配(全等 > 去符号全等 > 前缀);
/// - **参数键名从该工具的 `input_schema.properties` 里认**(Claude Code 是
///   `command`/`file_path`,opencode 是 `command`/`filePath`),候选键都不在
///   schema 里就放弃翻译 —— 猜键名的后果是客户端执行一个参数张冠李戴的调用,
///   比收口糟得多。翻译失败一律落回收口 + 纠偏,风险单向。
#[derive(Debug, Clone, Default)]
pub(super) struct BuiltinXlate {
    /// 终端命令 → `(声明工具裸名, 参数键名)`,如 `("Bash", "command")`。
    pub(super) terminal: Option<(String, String)>,
    /// 终端工具的工作目录参数键(opencode `workdir`);`None` = 该工具没有这个参数,
    /// 翻译时改在命令前补切目录(POSIX `cd '<目录>' &&`,PowerShell `Set-Location …;`)。
    pub(super) terminal_cwd_key: Option<String>,
    /// 调用方终端是 PowerShell(工具名或说明里写着 powershell,如新版 OpenCode 的
    /// 「Commands run on Windows using powershell」)。我方替模型拼的命令(grep 退化、
    /// 列目录、切目录)要按它的语法拼:PowerShell 没有 grep、`ls -la`,5.x 也不认 `&&`。
    pub(super) terminal_powershell: bool,
    /// 内建搜文件内容 → 调用方自己的搜索工具(见 [`GrepTarget`]);`None` 才退化成终端命令。
    pub(super) grep: Option<GrepTarget>,
    /// 读文件 → 同上,如 `("Read", "file_path")`。
    pub(super) read_file: Option<(String, String)>,
    /// 读文件工具的行范围参数键 `(offset 键, limit 键)`,从同一工具的 schema 认
    /// (2026-11-09 线上 5 种读工具 schema:Claude Code / OpenCode / 另两个客户端都叫
    /// `offset`/`limit`,说明全是从 1 起的行号,与 Cursor 同义);schema 里没有就是 `None`,
    /// 不传范围(客户端读整文件,旧行为)。offset 说明写明按字节的不认。
    pub(super) read_range_keys: (Option<String>, Option<String>),
    /// 调用方 offset 从 0 起(说明里写 0-based / 0-indexed / zero-based)→ 传之前减 1。
    pub(super) read_offset_zero_based: bool,
    /// write 别名:调用方只声明了编辑类工具时的补位(见 [`WriteAlias`])。
    pub(super) write_alias: Option<WriteAlias>,
    /// 内建写文件(exec `write_args`,带服务端算好的完整内容)的落点。
    pub(super) write_file: Option<WriteFileTarget>,
    /// 调用方的局部编辑工具裸名(OpenCode `edit`、Claude Code `Edit`)。
    /// 模型调 Cursor 内建 StrReplace 时,拒绝理由里点名让它改用这个(见 [`edit_reject_reason`])。
    pub(super) edit_tool: Option<String>,
    /// 内建网页抓取(`.37`)→ `(声明工具裸名, URL 键名)`,如 `("webfetch", "url")`。
    pub(super) web_fetch: Option<(String, String)>,
    /// 内建找文件(`.4` glob)→ 调用方自己的 glob 工具。
    pub(super) glob: Option<GlobTarget>,
    /// 内建子代理(exec `28`)→ 调用方自己的子代理工具。
    pub(super) task: Option<TaskTarget>,
    /// 本请求环境块里的路径:用来认出服务端暂存文件(`agent-tools/…`,见
    /// [`crate::workspace::CliPaths::is_server_scratch`]),它们留在网关内存,不翻成客户端读写。
    pub(super) scratch: Option<crate::workspace::CliPaths>,
}

/// 内建子代理的翻译落点(2026-11-07 生产:fable 派「只读审查者」子代理,我们认不出就截断)。
///
/// 只认**名字就是子代理类**的工具(OpenCode `task`、Claude Code `Task`),键名从 schema 认;
/// 子代理类型取 schema 里列出的 general 类(Claude Code `general-purpose`、OpenCode `general`),
/// 认不出就不传 —— 客户端若要求必填会回错,模型看到错误会改用别的办法。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct TaskTarget {
    pub(super) name: String,
    pub(super) prompt_key: String,
    pub(super) desc_key: Option<String>,
    pub(super) type_key: Option<String>,
    pub(super) type_value: Option<String>,
}

impl TaskTarget {
    pub(super) fn from_tools(tools: &[run::ToolDef]) -> Option<Self> {
        const NAMES: &[&str] = &["task", "agent", "dispatch_agent", "subagent"];
        let def = tools
            .iter()
            .find(|t| NAMES.contains(&t.name.to_ascii_lowercase().as_str()))?;
        let schema: Value = serde_json::from_str(&def.schema).ok()?;
        let props = schema.get("properties")?.as_object()?;
        let pick = |keys: &[&str]| {
            keys.iter()
                .find(|k| props.contains_key(**k))
                .map(|k| (*k).to_string())
        };
        let type_key = pick(&["subagent_type", "agent_type", "agent"]);
        let type_value = type_key.as_ref().and_then(|k| {
            let prop = &props[k];
            // 优先 enum 里的 general 类;没有 enum 就在 schema 描述里找写明的名字。
            if let Some(list) = prop.get("enum").and_then(Value::as_array) {
                let names: Vec<&str> = list.iter().filter_map(Value::as_str).collect();
                return names
                    .iter()
                    .find(|n| n.to_ascii_lowercase().starts_with("general"))
                    .or(names.first())
                    .map(|n| (*n).to_string());
            }
            let text = format!("{} {}", def.description, prop);
            ["general-purpose", "general"]
                .iter()
                .find(|n| text.contains(*n))
                .map(|n| (*n).to_string())
        });
        Some(TaskTarget {
            name: def.name.clone(),
            prompt_key: pick(&["prompt", "task", "instructions"])?,
            desc_key: pick(&["description", "title"]),
            type_key,
            type_value,
        })
    }
}

/// 内建 glob 的翻译落点:`(工具名, 模式键, 目录键)`。目录键可缺 ——
/// 缺了就只传模式,由客户端在自己的工作目录里找。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct GlobTarget {
    pub(super) name: String,
    pub(super) pattern_key: String,
    pub(super) dir_key: Option<String>,
}

impl GlobTarget {
    /// 只认**名字就是 glob 类**的工具。「搜代码/找文件」那一档的 grep/search
    /// 参数语义不同(搜内容不是找文件名),塞过去等于参数张冠李戴。
    pub(super) fn from_tools(tools: &[run::ToolDef]) -> Option<Self> {
        const NAMES: &[&str] = &["glob", "glob_file_search", "globfilesearch", "find_files"];
        let def = tools
            .iter()
            .find(|t| NAMES.contains(&t.name.to_ascii_lowercase().as_str()))?;
        let schema: Value = serde_json::from_str(&def.schema).ok()?;
        let props = schema.get("properties")?.as_object()?;
        let pick = |keys: &[&str]| {
            keys.iter()
                .find(|k| props.contains_key(**k))
                .map(|k| (*k).to_string())
        };
        Some(GlobTarget {
            name: def.name.clone(),
            pattern_key: pick(&["pattern", "glob_pattern", "glob"])?,
            dir_key: pick(&["path", "target_directory", "directory", "dir", "cwd"]),
        })
    }
}

/// 内建搜文件内容的翻译落点:调用方自己的 grep 类工具。
///
/// 2026-11-09 线上 5 种 schema:`pattern` 都必填、`path` 都可选;文件过滤 Claude Code 叫
/// `glob`、OpenCode 叫 `include`。只认名字就是 grep 类的工具 —— glob/find 搜的是文件名,
/// 塞内容模式过去是参数张冠李戴。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct GrepTarget {
    pub(super) name: String,
    pub(super) pattern_key: String,
    pub(super) path_key: Option<String>,
    pub(super) glob_key: Option<String>,
    /// 工具 schema 里的全部参数名(其余 grep 选项只传工具认识的,见 [`Self::option_args`])。
    pub(super) props: std::collections::BTreeSet<String>,
}

impl GrepTarget {
    pub(super) fn from_tools(tools: &[run::ToolDef]) -> Option<Self> {
        const NAMES: &[&str] = &["grep", "grep_search", "grepsearch", "rg", "ripgrep"];
        let def = tools
            .iter()
            .find(|t| NAMES.contains(&t.name.to_ascii_lowercase().as_str()))?;
        let schema: Value = serde_json::from_str(&def.schema).ok()?;
        let props = schema.get("properties")?.as_object()?;
        let pick = |keys: &[&str]| {
            keys.iter()
                .find(|k| props.contains_key(**k))
                .map(|k| (*k).to_string())
        };
        Some(GrepTarget {
            name: def.name.clone(),
            pattern_key: pick(&["pattern", "regex", "query"])?,
            path_key: pick(&["path", "directory", "dir", "cwd"]),
            glob_key: pick(&["glob", "include", "file_pattern", "filePattern"]),
            props: props.keys().cloned().collect(),
        })
    }

    /// 内建 grep 的其余选项 → 调用方搜索工具的参数(只传它 schema 里有的键;Claude Code 的
    /// Grep 是 `output_mode` / `-B` / `-A` / `-C` / `-i` / `type` / `head_limit` / `multiline` /
    /// `offset`,与 Cursor 的 `GrepArgs` 一一对应)。内容模式顺带要行号(`-n`),与 Cursor 内建
    /// grep 的输出一致。
    pub(super) fn option_args(&self, o: &run::GrepOpts) -> Vec<(String, Value)> {
        let mut out = Vec::new();
        let mut put = |keys: &[&str], v: Value| {
            if let Some(k) = keys.iter().find(|k| self.props.contains(**k)) {
                out.push(((*k).to_string(), v));
            }
        };
        if let Some(m) = &o.output_mode {
            put(&["output_mode"], json!(m));
        }
        if let Some(n) = o.context_before {
            put(&["-B", "context_before"], json!(n));
        }
        if let Some(n) = o.context_after {
            put(&["-A", "context_after"], json!(n));
        }
        if let Some(n) = o.context {
            put(&["-C", "context"], json!(n));
        }
        if let Some(b) = o.case_insensitive {
            put(&["-i", "case_insensitive", "ignore_case"], json!(b));
        }
        if let Some(t) = &o.file_type {
            put(&["type"], json!(t));
        }
        if let Some(n) = o.head_limit {
            put(&["head_limit"], json!(n));
        }
        if let Some(b) = o.multiline {
            put(&["multiline"], json!(b));
        }
        if let Some(n) = o.offset {
            put(&["offset"], json!(n));
        }
        if o.output_mode.as_deref() == Some("content") {
            put(&["-n"], json!(true));
        }
        out
    }
}

/// POSIX 单引号转义(`'` → `'\''`)。
pub(super) fn posix_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', r"'\''"))
}

/// PowerShell 单引号字符串(内部引号写成 `''`;单引号内不展开变量与转义)。
///
/// PowerShell 把弯单引号 U+2018/2019/201A/201B 也当单引号,只转 ASCII `'` 的话,模式里
/// 一个 `’` 就能跳出字符串注入命令(审查指出)。五种一律换成 `''`。
pub(super) fn ps_quote(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('\'');
    for c in s.chars() {
        if matches!(c, '\'' | '\u{2018}' | '\u{2019}' | '\u{201A}' | '\u{201B}') {
            out.push_str("''");
        } else {
            out.push(c);
        }
    }
    out.push('\'');
    out
}

/// 终端是 PowerShell 吗:工具名就是 powershell/pwsh,或说明里明确说「用/在 PowerShell 里跑」
/// (新版 OpenCode:「Commands run on Windows using powershell」)。
///
/// 不按子串 `powershell` 判:「runs in Git Bash, not PowerShell」「don't use PowerShell
/// syntax」这类 bash 客户端会被误判,收到 PowerShell 命令照样失败(审查指出)。
pub(super) fn terminal_is_powershell(tools: &[run::ToolDef], name: &str) -> bool {
    const SAYS: &[&str] = &["using powershell", "using pwsh", "in powershell", "in pwsh", "on powershell"];
    tools.iter().find(|t| t.name == name).is_some_and(|t| {
        let n = t.name.to_ascii_lowercase();
        let d = t.description.to_ascii_lowercase();
        n == "powershell" || n == "pwsh" || SAYS.iter().any(|w| d.contains(w))
    })
}

/// 没有搜索工具时把内建 grep 退化成终端命令(按终端类型)。
///
/// Cursor 内建 grep 是 **ripgrep 语义**,终端命令必须对齐,否则同一个搜索永远空手而归、
/// 模型换个说法再调还是被翻成同一条命令,原样死循环(2026-11-10 生产:Claude Code 用户
/// `--include='*.{py,md,sh,service}'` + `'KEYWORD|宣讲|keyword'`,文件里明明有,连续 4 次空输出):
/// - 模式里的 `|`、`+`、`?`、`()` 是正则语法 → grep 要 `-E`(基本正则里 `|` 是普通字符);
/// - glob 的 `{a,b}` 是 ripgrep 语法,grep 的 `--include` 不认 → 展开成多个 `--include`;
///   `--include` 只比文件名,带目录的 glob(`src/**/*.rs`)取最后一段;`!` 开头 = 排除;
/// - 没搜到时 grep 什么都不输出,模型分不清「没有」和「命令坏了」→ 补一句 `No matches found`
///   (ripgrep 工具的原话);grep 出错(退出码 2)不补,照常报错。
pub(super) fn grep_command(
    pattern: &str,
    path: Option<&str>,
    glob: Option<&str>,
    opts: &run::GrepOpts,
    powershell: bool,
) -> String {
    let path = path.unwrap_or(".");
    let mode = opts.output_mode.as_deref().unwrap_or("content");
    let ignore_case = opts.case_insensitive == Some(true);
    // 上下文行:单独给的前后行优先,其次两边同值的 context。
    let before = opts.context_before.or(opts.context);
    let after = opts.context_after.or(opts.context);
    // 只剩目录、没有文件名部分的 glob(`src/`)按文件名过滤不了,丢掉(= 不过滤)。
    let globs: Vec<String> = glob
        .map(expand_braces)
        .unwrap_or_default()
        .into_iter()
        .filter(|g| !file_name_glob(g.trim_start_matches('!')).is_empty())
        .collect();
    if powershell {
        let (inc, exc): (Vec<_>, Vec<_>) = globs.iter().partition(|g| !g.starts_with('!'));
        let list = |v: &[&String]| {
            v.iter()
                .map(|g| ps_quote(file_name_glob(g.trim_start_matches('!'))))
                .collect::<Vec<_>>()
                .join(",")
        };
        let include = if inc.is_empty() { String::new() } else { format!(" -Include {}", list(&inc)) };
        let exclude = if exc.is_empty() { String::new() } else { format!(" -Exclude {}", list(&exc)) };
        // Select-String 默认不分大小写,ripgrep 默认区分 → 没要求忽略大小写就加 -CaseSensitive。
        let case = if ignore_case { "" } else { " -CaseSensitive" };
        // 上下文行只在内容模式下有意义(文件名 / 计数模式不带)。
        let context = match (before, after) {
            (None, None) => String::new(),
            _ if matches!(mode, "files_with_matches" | "count") => String::new(),
            (b, a) => format!(" -Context {},{}", b.unwrap_or(0), a.unwrap_or(0)),
        };
        let tail = if mode == "files_with_matches" { " -List | Select-Object -ExpandProperty Path" } else { "" };
        format!(
            "$r = Get-ChildItem -LiteralPath {} -Recurse -File{include}{exclude} -ErrorAction SilentlyContinue | Select-String -Pattern {}{case}{context}{tail}; if ($r) {{ $r }} else {{ 'No matches found' }}",
            ps_quote(path),
            ps_quote(pattern)
        )
    } else {
        let mut filters = String::new();
        for g in &globs {
            let (flag, g) = match g.strip_prefix('!') {
                Some(rest) => ("--exclude", rest),
                None => ("--include", g.as_str()),
            };
            filters.push_str(&format!(" {flag}={}", posix_quote(file_name_glob(g))));
        }
        // 输出模式:files_with_matches → -l,count → -c,其余(content)带行号。
        let m = match mode {
            "files_with_matches" => "l",
            "count" => "c",
            _ => "n",
        };
        let i = if ignore_case { "i" } else { "" };
        let flags = format!("-r{m}{i}E");
        let mut context = String::new();
        if m == "n" {
            if let Some(n) = before {
                context.push_str(&format!(" -B {n}"));
            }
            if let Some(n) = after {
                context.push_str(&format!(" -A {n}"));
            }
        }
        format!(
            "grep {flags}{context}{filters} -- {} {} || {{ [ $? -eq 1 ] && echo 'No matches found'; }}",
            posix_quote(pattern),
            posix_quote(path)
        )
    }
}

/// glob 展开花括号(`*.{py,md}` → `*.py`、`*.md`;可嵌套)。没有花括号或括号不配对 → 原样一个。
/// 展开结果封顶 [`MAX_GLOB_EXPANSION`] 个,防止病态输入撑爆命令行。
fn expand_braces(glob: &str) -> Vec<String> {
    let mut out = Vec::new();
    expand_into(glob, &mut out);
    out.truncate(MAX_GLOB_EXPANSION);
    out
}

const MAX_GLOB_EXPANSION: usize = 32;

fn expand_into(glob: &str, out: &mut Vec<String>) {
    if out.len() >= MAX_GLOB_EXPANSION {
        return;
    }
    let Some((open, close)) = first_brace_group(glob) else {
        out.push(glob.to_string());
        return;
    };
    let (head, inner, tail) = (&glob[..open], &glob[open + 1..close], &glob[close + 1..]);
    for alt in split_top_level_commas(inner) {
        expand_into(&format!("{head}{alt}{tail}"), out);
    }
}

/// 第一个配对的 `{...}`(字节下标)。`{` 与 `,`/`}` 都是 ASCII,按字节扫不会切坏 UTF-8。
fn first_brace_group(s: &str) -> Option<(usize, usize)> {
    let open = s.find('{')?;
    let mut depth = 0usize;
    for (i, b) in s.bytes().enumerate().skip(open) {
        match b {
            b'{' => depth += 1,
            b'}' => {
                depth -= 1;
                if depth == 0 {
                    return Some((open, i));
                }
            }
            _ => {}
        }
    }
    None
}

fn split_top_level_commas(s: &str) -> Vec<&str> {
    let (mut parts, mut depth, mut start) = (Vec::new(), 0usize, 0usize);
    for (i, b) in s.bytes().enumerate() {
        match b {
            b'{' => depth += 1,
            b'}' => depth = depth.saturating_sub(1),
            b',' if depth == 0 => {
                parts.push(&s[start..i]);
                start = i + 1;
            }
            _ => {}
        }
    }
    parts.push(&s[start..]);
    parts
}

/// grep 的 `--include` / PowerShell 的 `-Include` 只比**文件名**:带目录的 glob 取最后一段。
fn file_name_glob(g: &str) -> &str {
    g.rsplit('/').next().unwrap_or(g)
}

/// 内建写文件调用的翻译落点。
///
/// 与终端/读文件的单参数不同,写文件是**双参数**(路径 + 完整内容),所以
/// 单列一档:
/// - 调用方有写文件工具(write/Write/write_file…)→ 直接映射,键名从其
///   schema 认(opencode 是 `filePath`/`content`,Claude Code 是 `file_path`/`content`);
/// - 调用方只有编辑类工具 → 借 [`WriteAlias`] 的旧串置空语义(= 整文件覆写),
///   与广告侧的 `write` 补位同一逻辑。
#[derive(Debug, Clone)]
pub(super) enum WriteFileTarget {
    /// `(工具裸名, 路径键, 内容键)`。
    Direct {
        name: String,
        path_key: String,
        content_key: String,
    },
    Alias(WriteAlias),
}

/// write 别名(2026-09-04 生产+本地多次实证)。
///
/// grok 系模型**创建文件**时执念调用 `write` —— 调用方(典型:opencode,
/// 写文件归 `edit` 管)清单里没有这个名字,模型调一个未注册名,Cursor 上游
/// **一个帧都不回**,只剩心跳到停滞闸(「出字后卡死」的根因)。护栏文案说了
/// 闭集也不听 —— 那就让清单里**真的有** `write`:广告侧补位(见
/// [`write_alias_tooldef`]),回调时翻译成编辑工具(opencode 的 `edit`
/// 实测支持空 oldString 创建新文件)。
#[derive(Debug, Clone)]
pub(super) struct WriteAlias {
    /// 目标编辑工具裸名(如 `"edit"`)。
    pub(super) target: String,
    /// 目标工具 schema 里的路径键 / 旧串键 / 新串键(键名从 schema 认,不猜)。
    pub(super) path_key: String,
    pub(super) old_key: String,
    pub(super) new_key: String,
}

/// 别名广告的注册名。取最朴素的 `write`:模型执念的就是它。
pub(crate) const WRITE_ALIAS_NAME: &str = "write";

/// MCP 工具的「全名」前缀(2026-09-04 实证)。
///
/// Cursor 服务端在转录里把我们的 MCP 工具称作 `mcp_claude-local_<name>`
/// (outerToolName:`mcp_<provider_identifier>_<tool>`,provider 是我方广告的
/// `claude-local`)。模型从历史/思考里学到这个全名就会直接调它 —— 未注册
/// 则上游静默挂起(「出字后卡死」的又一形态,本地 e2e 抓思考实证:
/// 「实际可用的工具是 mcp_claude-local_write」)。mcpalias 探针证实
/// 全名本身可注册、可路由,故 CLI 形态对每个工具双注册(见帧0 构造处),
/// 回调在工具臂按此前缀归一回裸名。
pub(crate) const MCP_FULL_PREFIX: &str = "mcp_claude-local_";

impl WriteAlias {
    /// 把一次 `write` 回调翻译成目标编辑工具的调用:
    /// `content` → 新串键,旧串键置空(= 创建/整文件写入),路径同键。
    pub(super) fn translate(&self, tc: run::ToolCall) -> run::ToolCall {
        let pick = |keys: &[&str]| {
            tc.args
                .iter()
                .find(|(k, _)| keys.contains(&k.as_str()))
                .map(|(_, v)| v.clone())
        };
        let path = pick(&[&self.path_key, "filePath", "file_path", "path"]).unwrap_or(Value::Null);
        let content =
            pick(&["content", &self.new_key, "newString", "new_string"]).unwrap_or(Value::Null);
        run::ToolCall {
            id: tc.id,
            name: self.target.clone(),
            args: vec![
                (self.path_key.clone(), path),
                (self.old_key.clone(), Value::String(String::new())),
                (self.new_key.clone(), content),
            ],
        }
    }
}

/// 别名广告的 [`run::ToolDef`](CLI 形态进 mcp_tools,IDE 形态自动带 `gwtools-` 前缀)。
pub(super) fn write_alias_tooldef(a: &WriteAlias) -> run::ToolDef {
    let mut props = serde_json::Map::new();
    props.insert(
        a.path_key.clone(),
        json!({"type":"string","description":"文件的绝对路径"}),
    );
    props.insert(
        "content".to_string(),
        json!({"type":"string","description":"要写入的完整内容"}),
    );
    run::ToolDef {
        name: WRITE_ALIAS_NAME.to_string(),
        description: "创建新文件并写入全部内容(只用于文件尚不存在;修改已有文件请用编辑工具做局部替换)"
            .to_string(),
        schema: json!({
            "type":"object",
            "properties": Value::Object(props),
            "required":[a.path_key, "content"]
        })
        .to_string(),
    }
}

impl BuiltinXlate {
    pub(super) fn with_scratch(mut self, paths: crate::workspace::CliPaths) -> Self {
        self.scratch = Some(paths);
        self
    }

    /// 服务端暂存文件(客户磁盘上没有;见 [`Self::scratch`])。
    pub(super) fn is_server_scratch(&self, path: &str) -> bool {
        self.scratch.as_ref().is_some_and(|p| p.is_server_scratch(path))
    }

    pub(super) fn from_tools(tools: &[run::ToolDef]) -> Self {
        let redirects = capability_redirects(tools);
        let find = |cap: &str, keys: &[&str]| -> Option<(String, String)> {
            let tool = redirects
                .iter()
                .find(|(c, _)| *c == cap)
                .map(|(_, t)| t.clone())?;
            let def = tools.iter().find(|t| t.name == tool)?;
            let schema: Value = serde_json::from_str(&def.schema).ok()?;
            let props = schema.get("properties")?.as_object()?;
            let key = keys.iter().find(|k| props.contains_key(**k))?;
            Some((tool, (*key).to_string()))
        };
        // write 别名:调用方**没有**写文件工具(write/write_file/writefile)、
        // 但有编辑类工具时补位。键名从编辑工具的 schema 认,认不齐就不补
        // (猜键名 = 参数张冠李戴,比不补糟)。
        const WRITE_FAMILY: &[&str] = &["write", "write_file", "writefile"];
        let write_tool = tools
            .iter()
            .find(|t| WRITE_FAMILY.contains(&t.name.to_ascii_lowercase().as_str()));
        let write_alias = if write_tool.is_some() {
            None
        } else {
            redirects
                .iter()
                .find(|(c, _)| *c == "写/改文件")
                .and_then(|(_, tool)| {
                    let def = tools.iter().find(|t| &t.name == tool)?;
                    let schema: Value = serde_json::from_str(&def.schema).ok()?;
                    let props = schema.get("properties")?.as_object()?;
                    let pick = |keys: &[&str]| {
                        keys.iter()
                            .find(|k| props.contains_key(**k))
                            .map(|k| (*k).to_string())
                    };
                    Some(WriteAlias {
                        target: tool.clone(),
                        path_key: pick(&[
                            "filePath",
                            "file_path",
                            "path",
                            "target_file",
                            "absolute_path",
                        ])?,
                        old_key: pick(&["oldString", "old_string", "old_str"])?,
                        new_key: pick(&["newString", "new_string", "new_str"])?,
                    })
                })
        };
        // 内建写文件(exec `write_args`)的落点:优先直译到调用方自己的写文件工具
        // (键名从它的 schema 认,认不齐就放弃直译);没有写工具时借别名。
        let write_file = match write_tool {
            Some(def) => {
                let schema: Option<Value> = serde_json::from_str(&def.schema).ok();
                let props = schema
                    .as_ref()
                    .and_then(|s| s.get("properties"))
                    .and_then(Value::as_object);
                let pick = |keys: &[&str]| {
                    props.and_then(|p| {
                        keys.iter()
                            .find(|k| p.contains_key(**k))
                            .map(|k| (*k).to_string())
                    })
                };
                match (
                    pick(&["filePath", "file_path", "path", "target_file", "absolute_path"]),
                    pick(&["content", "newString", "new_string", "text", "contents"]),
                ) {
                    (Some(path_key), Some(content_key)) => Some(WriteFileTarget::Direct {
                        name: def.name.clone(),
                        path_key,
                        content_key,
                    }),
                    // schema 认不齐键名:不猜,内建写维持收口(单向失败)。
                    _ => None,
                }
            }
            None => write_alias.clone().map(WriteFileTarget::Alias),
        };
        let terminal = find("跑命令/终端", &["command", "cmd", "script"]);
        let terminal_cwd_key = terminal.as_ref().and_then(|(name, _)| {
            let def = tools.iter().find(|t| &t.name == name)?;
            let schema: Value = serde_json::from_str(&def.schema).ok()?;
            let props = schema.get("properties")?.as_object()?;
            ["workdir", "cwd", "working_directory", "workingDirectory"]
                .iter()
                .find(|k| props.contains_key(**k))
                .map(|k| (*k).to_string())
        });
        let read_props = read_file_props(tools, &redirects);
        let prop_desc = |k: &str| -> Option<String> {
            let p = read_props.as_ref()?.get(k)?;
            Some(p.get("description").and_then(Value::as_str).unwrap_or("").to_ascii_lowercase())
        };
        let offset_desc = prop_desc("offset");
        let read_range_keys = (
            offset_desc
                .as_ref()
                .filter(|d| !d.contains("byte"))
                .map(|_| "offset".to_string()),
            prop_desc("limit").map(|_| "limit".to_string()),
        );
        let read_offset_zero_based = offset_desc.as_ref().is_some_and(|d| {
            d.contains("0-based") || d.contains("0-indexed") || d.contains("zero-based")
        });
        let terminal_powershell = terminal
            .as_ref()
            .is_some_and(|(name, _)| terminal_is_powershell(tools, name));
        BuiltinXlate {
            terminal,
            terminal_cwd_key,
            terminal_powershell,
            grep: GrepTarget::from_tools(tools),
            read_range_keys,
            read_offset_zero_based,
            read_file: find(
                "读文件",
                &[
                    "file_path",
                    "filePath",
                    "path",
                    "target_file",
                    "absolute_path",
                ],
            ),
            write_alias,
            write_file,
            web_fetch: find("查网页", &["url", "uri", "link", "href"]),
            glob: GlobTarget::from_tools(tools),
            task: TaskTarget::from_tools(tools),
            // 环境块路径由调用方另行设置(见 [`Self::with_scratch`])。
            scratch: None,
            edit_tool: edit_tool_name(tools),
        }
    }
}

/// 调用方「读文件」工具 schema 的 `properties`(认不出工具或 schema 解不开 = `None`)。
pub(super) fn read_file_props(
    tools: &[run::ToolDef],
    redirects: &[(&'static str, String)],
) -> Option<serde_json::Map<String, Value>> {
    let tool = redirects.iter().find(|(c, _)| *c == "读文件").map(|(_, t)| t)?;
    let def = tools.iter().find(|t| &t.name == tool)?;
    let schema: Value = serde_json::from_str(&def.schema).ok()?;
    schema.get("properties")?.as_object().cloned()
}

/// 调用方的局部编辑工具(按名字全等认,大小写不敏感;认不出 = `None`)。
pub(super) fn edit_tool_name(tools: &[run::ToolDef]) -> Option<String> {
    const EDIT_NAMES: &[&str] = &["edit", "str_replace", "strreplace", "edit_file", "replace"];
    EDIT_NAMES.iter().find_map(|want| {
        tools
            .iter()
            .find(|t| t.name.eq_ignore_ascii_case(want))
            .map(|t| t.name.clone())
    })
}

/// 模型调了 Cursor 内建的局部替换(StrReplace)/ 写文件(Write)时的拒绝理由。
///
/// 内建编辑的流程是:界面帧 `.12` → exec 读原文件 → 服务端改完后 exec 写全文。我们拿不到客户
/// 磁盘上的原文件,读只能拒绝;理由里点名调用方自己的工具,模型在**同一轮**里改用它。
///
/// 要同时点名写文件工具:模型也用内建编辑**新建**文件(2026-11-10 生产:fable 建新模块被拒,
/// 理由只指向编辑工具,而编辑工具改不了不存在的文件)。
///
/// **CLI 形态要写明真实调用方式**(2026-11-10 生产):模型的函数清单里只有 Cursor 自带工具和
/// `GetDynamicTools` / `CallDynamicTool`,我们的工具是 `claude-local` 命名空间下的动态工具。
/// 只说「call `write`」,模型以为 write 在别处、先去调 GetDynamicTools 查,绕一圈(还撞上过
/// 排水段误判,掐成空回复)。所以直接给出 CallDynamicTool 的写法与写文件的参数名。
/// IDE 形态的注册名是 `gwtools-<name>`,维持原说法。
pub(super) fn edit_reject_reason(x: &BuiltinXlate, cli: bool) -> String {
    let mut out = String::from(
        "The built-in Write/StrReplace/edit tools cannot access files in this environment, so the file was NOT modified.",
    );
    let write = write_call(x);
    let edit = x.edit_tool.as_deref();
    if write.is_none() && edit.is_none() {
        out.push_str(" Use the provided tools to edit the file.");
        return out;
    }
    if cli {
        let dynamic = |name: &str| {
            format!("`CallDynamicTool` with namespace `{MCP_NAMESPACE}` and toolName `{name}`")
        };
        if let Some((name, path_key, content_key)) = &write {
            out.push_str(&format!(
                " To create a new file or replace a whole file, call {} with arguments `{path_key}` (absolute path) and `{content_key}` (the full file content).",
                dynamic(name)
            ));
        }
        if let Some(e) = edit {
            out.push_str(&format!(
                " To change part of an existing file, call {} with the file path, the exact old text and the new text. \
                 Never rewrite a whole existing file with only the changed lines.",
                dynamic(e)
            ));
        }
        out.push_str(" You do not need to call GetDynamicTools first.");
    } else {
        let qualify = |t: &str| format!("{}-{t}", run::TOOL_NS);
        if let Some((name, ..)) = &write {
            out.push_str(&format!(
                " To create a new file or replace a whole file, call `{}` with the full content.",
                qualify(name)
            ));
        }
        if let Some(e) = edit {
            out.push_str(&format!(
                " To change part of an existing file, call `{}` with the exact old text and the new text. \
                 Never rewrite a whole existing file with only the changed lines.",
                qualify(e)
            ));
        }
    }
    out
}

/// 动态工具的命名空间(CLI 形态 mcp_tools 目录里的 provider,见 `cli::MCP_PROVIDER_CLAUDE_LOCAL`)。
const MCP_NAMESPACE: &str = crate::cli::MCP_PROVIDER_CLAUDE_LOCAL;

/// 调用方写文件工具在模型那边的 `(名字, 路径参数名, 内容参数名)`:有写文件工具用它,
/// 只有编辑工具时是补位的 `write` 别名(别名的内容参数固定叫 `content`)。
fn write_call(x: &BuiltinXlate) -> Option<(String, String, String)> {
    match x.write_file.as_ref()? {
        WriteFileTarget::Direct { name, path_key, content_key } => {
            Some((name.clone(), path_key.clone(), content_key.clone()))
        }
        WriteFileTarget::Alias(a) => {
            Some((WRITE_ALIAS_NAME.to_string(), a.path_key.clone(), "content".to_string()))
        }
    }
}

/// 一个要下发给客户端的调用,参数里提到了服务端暂存目录(`{home}/.cursor/projects/`)。
pub(super) fn mentions_scratch(tc: &run::ToolCall, x: &BuiltinXlate) -> bool {
    let Some(p) = &x.scratch else { return false };
    let prefix = format!("{}/.cursor/projects/", p.home);
    tc.args.iter().any(|(_, v)| match v {
        Value::String(s) => s.contains(&prefix),
        other => other.to_string().contains(&prefix),
    })
}


/// 把一次已解出参数的内建调用翻译成调用方工具的 [`run::ToolCall`]。
/// 转换表里没有对应工具 → `None`(调用方落回收口 + 纠偏)。
pub(super) fn translate_builtin(bc: run::BuiltinCall, x: &BuiltinXlate) -> Option<run::ToolCall> {
    // 空 id 兜底与 parse_tool_call 同款:我方从不把 call id 发回上游
    // (每轮都是全新的 Opening 请求),合成是安全的。
    let mkid = |id: String| {
        if id.trim().is_empty() {
            format!("call_{}", uuid::Uuid::new_v4().simple())
        } else {
            id
        }
    };
    match bc {
        // 内建终端:工作目录能当参数传就传;传不了就在命令前 cd 过去,
        // 否则命令会在客户端的默认目录里跑,与模型的意图不符。
        run::BuiltinCall::Terminal { id, command, cwd } => {
            let (name, key) = x.terminal.clone()?;
            let args = match (cwd, &x.terminal_cwd_key) {
                (Some(d), Some(k)) => vec![
                    (key, Value::String(command)),
                    (k.clone(), Value::String(d)),
                ],
                (Some(d), None) => {
                    let cmd = if x.terminal_powershell {
                        format!("Set-Location -LiteralPath {}; {command}", ps_quote(&d))
                    } else {
                        format!("cd {} && {command}", posix_quote(&d))
                    };
                    vec![(key, Value::String(cmd))]
                }
                (None, _) => vec![(key, Value::String(command))],
            };
            Some(run::ToolCall {
                id: mkid(id),
                name,
                args,
            })
        }
        // 内建搜内容:调用方有自己的搜索工具就翻到它上面(参数键认自 schema);
        // 没有才退化成终端命令,按终端类型拼。
        run::BuiltinCall::Grep { id, pattern, path, glob, opts } => {
            if let Some(g) = &x.grep {
                let mut args = vec![(g.pattern_key.clone(), Value::String(pattern))];
                if let (Some(k), Some(p)) = (&g.path_key, path) {
                    args.push((k.clone(), Value::String(p)));
                }
                if let (Some(k), Some(gl)) = (&g.glob_key, glob) {
                    args.push((k.clone(), Value::String(gl)));
                }
                args.extend(g.option_args(&opts));
                return Some(run::ToolCall { id: mkid(id), name: g.name.clone(), args });
            }
            let command = grep_command(&pattern, path.as_deref(), glob.as_deref(), &opts, x.terminal_powershell);
            translate_builtin(run::BuiltinCall::Terminal { id, command, cwd: None }, x)
        }
        // 内建列目录:按终端类型拼命令。
        run::BuiltinCall::ListDir { id, path } => {
            let path = if path.trim().is_empty() { ".".to_string() } else { path };
            let command = if x.terminal_powershell {
                format!("Get-ChildItem -Force -LiteralPath {}", ps_quote(&path))
            } else {
                format!("ls -la {}", posix_quote(&path))
            };
            translate_builtin(run::BuiltinCall::Terminal { id, command, cwd: None }, x)
        }
        run::BuiltinCall::ReadFile { id, path, offset, limit } => {
            // `/assets/` 是服务端推来的附件(见 AssetStore),客户端磁盘上没有:
            // 翻成客户端 Read 只会得到「文件不存在」。留给随后的 exec 读帧从资产库回图。
            // 服务端暂存文件(agent-tools/…)同理:在网关内存里,不在客户磁盘上。
            if path.starts_with("/assets/") || x.is_server_scratch(&path) {
                return None;
            }
            let (name, key) = x.read_file.clone()?;
            let mut args = vec![(key, Value::String(path))];
            // 行范围:offset 从 1 起(与 Claude Code / OpenCode 同义)。负 offset 是「从末尾
            // 倒数」,客户端工具没有这种语义 → 整段范围都不传(读整文件,旧行为)。
            if offset.is_none_or(|o| o > 0) {
                let (ok, lk) = &x.read_range_keys;
                if let (Some(k), Some(o)) = (ok, offset) {
                    let o = if x.read_offset_zero_based { o - 1 } else { o };
                    args.push((k.clone(), json!(o)));
                }
                if let (Some(k), Some(l)) = (lk, limit.filter(|l| *l > 0)) {
                    args.push((k.clone(), json!(l)));
                }
            }
            Some(run::ToolCall {
                id: mkid(id),
                name,
                args,
            })
        }
        // 内建找文件(`.4` glob):模式必传,目录有键才传。
        run::BuiltinCall::Glob { id, dir, pattern } => {
            let g = x.glob.as_ref()?;
            let mut args = vec![(g.pattern_key.clone(), Value::String(pattern))];
            if let (Some(k), Some(d)) = (&g.dir_key, dir) {
                args.push((k.clone(), Value::String(d)));
            }
            Some(run::ToolCall {
                id: mkid(id),
                name: g.name.clone(),
                args,
            })
        }
        // 内建子代理:prompt 必传;描述取 prompt 首行前 40 字;类型认得出才传。
        run::BuiltinCall::Task { id, prompt, subagent_type: _ } => {
            let t = x.task.as_ref()?;
            let mut args = Vec::new();
            if let Some(k) = &t.desc_key {
                let first: String = prompt
                    .lines()
                    .find(|l| !l.trim().is_empty())
                    .unwrap_or("子任务")
                    .trim()
                    .chars()
                    .take(40)
                    .collect();
                args.push((k.clone(), Value::String(first)));
            }
            args.push((t.prompt_key.clone(), Value::String(prompt)));
            if let (Some(k), Some(v)) = (&t.type_key, &t.type_value) {
                args.push((k.clone(), Value::String(v.clone())));
            }
            Some(run::ToolCall {
                id: mkid(id),
                name: t.name.clone(),
                args,
            })
        }
        // 内建网页抓取(`.37`):单 URL 参数。
        run::BuiltinCall::WebFetch { id, url } => {
            let (name, key) = x.web_fetch.clone()?;
            Some(run::ToolCall {
                id: mkid(id),
                name,
                args: vec![(key, Value::String(url))],
            })
        }
        // 内建写文件(exec `write_args`):双参数(路径 + 服务端算好的完整内容),整文件覆写。
        // ⚠️ 界面帧 `.12` 不走这里:那是编辑帧,局部替换时内容只是片段(见 `run::edit_call_path`)。
        // 服务端往暂存目录推的写入绝不能落到客户机器上(2026-11-10 生产:写出了
        // `/home/iiap/.cursor/projects/agent-tools/*.txt`)。流里先按暂存写入存内存;
        // 存不了(无请求流可回执)时走到这里也不翻译,落回拒绝/收口。
        run::BuiltinCall::WriteFile { ref path, .. } if x.is_server_scratch(path) => None,
        run::BuiltinCall::WriteFile { id, path, content } => match x.write_file.as_ref()? {
            WriteFileTarget::Direct {
                name,
                path_key,
                content_key,
            } => Some(run::ToolCall {
                id: mkid(id),
                name: name.clone(),
                args: vec![
                    (path_key.clone(), Value::String(path)),
                    (content_key.clone(), Value::String(content)),
                ],
            }),
            // 借别名的旧串置空翻译:喂给它约定的 `path`/`content` 键,
            // 由它折成目标编辑工具的 (path_key, old="", new=content)。
            WriteFileTarget::Alias(a) => Some(a.translate(run::ToolCall {
                id: mkid(id),
                name: WRITE_ALIAS_NAME.to_string(),
                args: vec![
                    ("path".to_string(), Value::String(path)),
                    ("content".to_string(), Value::String(content)),
                ],
            })),
        },
    }
}
