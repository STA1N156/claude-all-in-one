//! 客户端搜索工具的文字结果 → Cursor `agent.v1.GrepResult`(挂流续跑回传用)。
//!
//! # 为什么
//!
//! 2026-11-11 生产:Claude Code 的工具叫 Grep / Glob,与 Cursor 自带工具同名,模型常调 Cursor
//! 自带的那个。自带 grep / glob 不能挂流续跑,每次都让下一轮整段重铺;超长会话一重铺 Cursor
//! 就服务端总结 1~2 分钟,模型只剩摘要、每轮重新规划。30 分钟 262 次总结里 132 次是这个原因。
//!
//! # 协议(2026-11-11 实号探针 `examples/probe_builtin.rs` 核实)
//!
//! - 自带 grep 与自带 glob **都**走 exec `grep_args`(5);glob 是 `output_mode=files_with_matches`
//!   + `glob` 字段。结果回 `grep_result`(5)。
//! - `GrepResult{1 success: GrepSuccess{1 pattern, 2 path, 3 output_mode,
//!   4 workspace_results: map<string, GrepUnionResult>}, 2 error: GrepError{1 error}}`;
//!   `GrepUnionResult` 三选一:`1 count` / `2 files` / `3 content`。
//! - **`output_mode` 必须与结果形态一致**:探针里给 `content` 却回文件列表,服务端回模型
//!   「Unknown output mode」。所以按请求的模式解析,解析不了就返回 `None`(调用方退回整段重铺),
//!   不硬塞一个形态不对的结果。
//!
//! 客户端的结果是文字(Claude Code `Grep` / `Glob`、OpenCode `grep` / `glob`、或终端跑的 rg/grep),
//! 这里按常见格式解析:
//! - 文件:每行一个路径,去掉「Found N files」之类的标题与截断提示。
//! - 计数:`路径:N`。
//! - 内容:`路径:行号:内容`(上下文行 `路径-行号-内容`)、只搜一个文件时的 `行号:内容`、
//!   OpenCode 的「`路径:` 标题 + `  Line N: 内容`」。

use crate::protobuf::Writer;

/// 结构化结果里正文的总字节上限(与 MCP 结果同一上限,超出截断并标 `client_truncated`)。
const MAX_BYTES: usize = crate::held::MCP_TEXT_MAX_BYTES;

const MODE_CONTENT: &str = "content";
const MODE_FILES: &str = "files_with_matches";
const MODE_COUNT: &str = "count";

/// 客户端文字结果 → `GrepResult`(未加 exec 外壳)。解析不了返回 `None`。
pub(crate) fn encode(pattern: &str, path: &str, output_mode: &str, text: &str, is_error: bool) -> Option<Writer> {
    let mut result = Writer::new();
    if is_error {
        let mut err = Writer::new();
        err.string(1, &crate::held::fit_tool_output(text, MAX_BYTES));
        result.message(2, &err);
        return Some(result);
    }
    let lines = Lines::of(text);
    let (mode, union) = match output_mode.trim() {
        MODE_CONTENT => (MODE_CONTENT, content_union(&lines, path)?),
        MODE_FILES => (MODE_FILES, files_union(&lines, path)?),
        MODE_COUNT => (MODE_COUNT, count_union(&lines)?),
        // 没指定:有确凿的匹配行且整段能按行解析就当内容,否则当文件列表。
        "" => match content_union(&lines, path).filter(|_| has_match_rows(&lines)) {
            Some(u) => (MODE_CONTENT, u),
            None => (MODE_FILES, files_union(&lines, path)?),
        },
        _ => return None,
    };
    let root = if path.trim().is_empty() { "." } else { path };
    let mut entry = Writer::new();
    entry.string(1, root);
    entry.message(2, &union);
    let mut success = Writer::new();
    success.string(1, pattern);
    success.string(2, root);
    success.string(3, mode);
    success.message(4, &entry);
    result.message(1, &success);
    Some(result)
}

/// 去掉标题 / 提示 / 分隔行后的结果行,以及有没有截断提示。
struct Lines<'a> {
    rows: Vec<&'a str>,
    truncated: bool,
}

impl<'a> Lines<'a> {
    fn of(text: &'a str) -> Self {
        let mut rows = Vec::new();
        let mut truncated = false;
        for raw in text.lines() {
            let line = raw.trim_end();
            let t = line.trim();
            if t.is_empty() || t == "--" || is_no_match(t) || is_header(t) || is_pagination_note(t) {
                continue;
            }
            if is_truncation_note(t) {
                truncated = true;
                continue;
            }
            rows.push(line);
        }
        Lines { rows, truncated }
    }
}

/// 「没搜到」类提示(各家客户端与我方终端退化命令的写法)。
fn is_no_match(t: &str) -> bool {
    let l = t.to_ascii_lowercase();
    l.starts_with("no files found") || l.starts_with("no matches found") || l == "no matches" || l == "no files"
}

/// 「Found 3 files」「Found 12 matches」「Found 5 total occurrences across 2 files.」之类的标题。
fn is_header(t: &str) -> bool {
    let Some(rest) = t.strip_prefix("Found ") else { return false };
    let mut parts = rest.splitn(2, ' ');
    let n_ok = parts.next().is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()));
    let tail = parts.next().unwrap_or("").to_ascii_lowercase();
    n_ok && ["file", "match", "occurrence", "total", "result", "line"].iter().any(|w| tail.starts_with(w))
}

/// Claude Code Grep 带 head_limit 时附的分页说明(不代表真被截断)。
fn is_pagination_note(t: &str) -> bool {
    t.starts_with("[Showing results with pagination")
}

/// 截断提示:「(Results are truncated. …)」之类括号说明。只认含 truncat 的,别的括号行当数据。
fn is_truncation_note(t: &str) -> bool {
    (t.starts_with('(') || t.starts_with('[')) && t.to_ascii_lowercase().contains("truncat")
}

/// 在 `line` 里找第一个「`:` 数字 `:`」:返回 (前缀, 行号, 后缀)。
/// Windows 盘符 `D:\…` 里的冒号后面不是数字,会被跳过。
fn split_colon(line: &str) -> Option<(&str, u64, &str)> {
    let bytes = line.as_bytes();
    for (i, c) in line.char_indices() {
        if c != ':' || i == 0 {
            continue;
        }
        let digits = bytes[i + 1..].iter().take_while(|b| b.is_ascii_digit()).count();
        let end = i + 1 + digits;
        if digits > 0 && line[end..].starts_with(':') {
            let n = line[i + 1..end].parse().ok()?;
            return Some((&line[..i], n, &line[end + 1..]));
        }
    }
    None
}

/// `rest` 以「-数字-」开头:返回 (行号, 内容)。
fn dash_num(rest: &str) -> Option<(u64, &str)> {
    let r = rest.strip_prefix('-')?;
    let digits = r.bytes().take_while(|b| b.is_ascii_digit()).count();
    if digits == 0 || !r[digits..].starts_with('-') {
        return None;
    }
    Some((r[..digits].parse().ok()?, &r[digits + 1..]))
}

/// 搜索路径看起来是单个文件(rg/grep 只搜一个文件时不打文件名)。
fn looks_like_file(path: &str) -> bool {
    let name = path.trim_end_matches(['/', '\\']).rsplit(['/', '\\']).next().unwrap_or("");
    name.contains('.') && !name.starts_with('.') && !name.ends_with('.')
}

/// OpenCode 内容格式里的匹配行 `  Line 12: 内容`。
fn opencode_line(row: &str) -> Option<(u64, &str)> {
    let rest = row.trim_start().strip_prefix("Line ")?;
    let (n, content) = rest.split_once(':')?;
    Some((n.trim().parse().ok()?, content.strip_prefix(' ').unwrap_or(content)))
}

/// OpenCode 内容格式里的文件标题行 `/路径/文件.rs:`。
fn opencode_header(row: &str) -> Option<&str> {
    (!row.starts_with(char::is_whitespace) && row.ends_with(':') && split_colon(row).is_none())
        .then(|| row.trim_end_matches(':'))
        .filter(|f| !f.is_empty())
}

/// 冒号形态的匹配行:`路径:行号:内容`,PowerShell Select-String 带上下文时匹配行前缀 `> `、
/// 上下文行前缀两个空格(上下文行也用冒号)。返回 (文件, 行号, 内容, 是不是上下文行)。
fn colon_hit(row: &str) -> Option<(&str, u64, &str, bool)> {
    let (body, ctx) = match row.strip_prefix("> ") {
        Some(b) => (b, false),
        None => match row.strip_prefix("  ") {
            Some(b) if !b.starts_with(' ') => (b, true),
            _ => (row, false),
        },
    };
    if body.starts_with(char::is_whitespace) {
        return None;
    }
    let (file, n, content) = split_colon(body)?;
    (!file.trim().is_empty()).then_some((file, n, content, ctx))
}

/// 一行内容结果:(文件, 行号, 内容, 是不是上下文行)。
type Hit<'a> = (String, u64, &'a str, bool);

/// 按行解析内容结果。任何一行认不出 → `None`。
///
/// 两遍:先从冒号形态的匹配行收集文件名,再解析全部行 —— 上下文行 `路径-行号-内容` 只认
/// 「已知文件 + -数字-」(路径里的日期 / 版本号 `2026-11-11` 也是「-数字-」,不先认文件会切错)。
fn parse_content<'a>(lines: &Lines<'a>, search_path: &str) -> Option<Vec<Hit<'a>>> {
    let single_file = looks_like_file(search_path);
    let mut known: Vec<&str> = lines.rows.iter().filter_map(|r| colon_hit(r).map(|h| h.0)).collect();
    if single_file {
        known.push(search_path);
    }
    known.sort_by_key(|f| std::cmp::Reverse(f.len()));
    known.dedup();
    let mut hits = Vec::new();
    let mut current: Option<String> = None;
    for row in &lines.rows {
        if let Some((n, content)) = opencode_line(row) {
            hits.push((current.clone()?, n, content, false));
        } else if let Some(h) = opencode_header(row) {
            current = Some(h.to_string());
        } else if let Some((file, n, content, ctx)) = colon_hit(row) {
            hits.push((file.to_string(), n, content, ctx));
        } else if let Some((file, (n, content))) =
            known.iter().find_map(|f| Some((*f, dash_num(row.strip_prefix(f)?)?)))
        {
            hits.push((file.to_string(), n, content, true));
        } else if single_file {
            // 只搜一个文件:`12:内容` / `12-内容`。
            let digits = row.bytes().take_while(|b| b.is_ascii_digit()).count();
            let sep = row.get(digits..)?.chars().next()?;
            if digits == 0 || !(sep == ':' || sep == '-') {
                return None;
            }
            hits.push((search_path.to_string(), row[..digits].parse().ok()?, &row[digits + 1..], sep == '-'));
        } else {
            return None;
        }
    }
    Some(hits)
}

/// 内容结果里有没有「确凿的匹配行」(冒号形态 / OpenCode 行)。只有上下文行认不出内容形态。
fn has_match_rows(lines: &Lines) -> bool {
    lines.rows.iter().any(|r| opencode_line(r).is_some() || colon_hit(r).is_some_and(|h| !h.3))
}

/// 文件列表形态。客户端搜索工具不认输出模式时(OpenCode `grep` 没有这个参数,恒回内容格式)
/// 从内容结果里取文件名;否则每行一个路径,行首有空白的不像路径 → `None`。
fn files_union(lines: &Lines, search_path: &str) -> Option<Writer> {
    let derived: Option<Vec<String>> = if has_match_rows(lines) {
        let hits = parse_content(lines, search_path)?;
        let mut files: Vec<String> = Vec::new();
        for (f, ..) in hits {
            if !files.contains(&f) {
                files.push(f);
            }
        }
        Some(files)
    } else {
        None
    };
    let rows: Vec<String> = match derived {
        Some(f) => f,
        None => {
            if lines.rows.iter().any(|r| r.starts_with(char::is_whitespace)) {
                return None;
            }
            lines.rows.iter().map(|r| r.to_string()).collect()
        }
    };
    let mut files = Writer::new();
    let mut used = 0usize;
    let mut n = 0u64;
    let mut truncated = lines.truncated;
    for f in &rows {
        if used + f.len() > MAX_BYTES {
            truncated = true;
            break;
        }
        used += f.len();
        files.string(1, f);
        n += 1;
    }
    if n > 0 {
        files.uint(2, n);
    }
    if truncated {
        files.bool(3, true);
    }
    let mut union = Writer::new();
    union.message(2, &files);
    Some(union)
}

fn count_union(lines: &Lines) -> Option<Writer> {
    let mut counts = Writer::new();
    let (mut files, mut total) = (0u64, 0u64);
    for row in &lines.rows {
        let (file, n) = row.trim().rsplit_once(':')?;
        let n: u64 = n.trim().parse().ok()?;
        if file.is_empty() {
            return None;
        }
        let mut c = Writer::new();
        c.string(1, file);
        c.uint(2, n);
        counts.message(1, &c);
        files += 1;
        total += n;
    }
    if files > 0 {
        counts.uint(2, files);
        counts.uint(3, total);
    }
    if lines.truncated {
        counts.bool(4, true);
    }
    let mut union = Writer::new();
    union.message(1, &counts);
    Some(union)
}

fn content_union(lines: &Lines, search_path: &str) -> Option<Writer> {
    // 按文件归组,保持首次出现的顺序。
    let mut groups: Vec<(String, Vec<(u64, &str, bool)>)> = Vec::new();
    for (file, n, content, ctx) in parse_content(lines, search_path)? {
        match groups.iter_mut().find(|(f, _)| *f == file) {
            Some((_, v)) => v.push((n, content, ctx)),
            None => groups.push((file, vec![(n, content, ctx)])),
        }
    }
    let mut result = Writer::new();
    let (mut used, mut total, mut matched) = (0usize, 0u64, 0u64);
    let mut truncated = lines.truncated;
    'files: for (file, hits) in &groups {
        let mut fm = Writer::new();
        fm.string(1, file);
        let mut any = false;
        for (n, content, ctx) in hits {
            if used + content.len() + file.len() > MAX_BYTES {
                truncated = true;
                if any {
                    result.message(1, &fm);
                }
                break 'files;
            }
            used += content.len();
            let mut m = Writer::new();
            m.uint(1, *n);
            m.string(2, content);
            if *ctx {
                m.bool(4, true);
            }
            fm.message(2, &m);
            any = true;
            total += 1;
            matched += u64::from(!*ctx);
        }
        used += file.len();
        result.message(1, &fm);
    }
    if total > 0 {
        result.uint(2, total);
        result.uint(3, matched);
    }
    if truncated {
        result.bool(4, true);
    }
    let mut union = Writer::new();
    union.message(3, &result);
    Some(union)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protobuf::{Reader, Value as PbValue};

    fn sub(b: &[u8], field: u32) -> Option<&[u8]> {
        Reader::new(b).find_map(|(f, v)| match (f, v) {
            (ff, PbValue::Len(s)) if ff == field => Some(s),
            _ => None,
        })
    }
    fn all(b: &[u8], field: u32) -> Vec<&[u8]> {
        Reader::new(b)
            .filter_map(|(f, v)| match (f, v) {
                (ff, PbValue::Len(s)) if ff == field => Some(s),
                _ => None,
            })
            .collect()
    }
    fn varint(b: &[u8], field: u32) -> Option<u64> {
        Reader::new(b).find_map(|(f, v)| match (f, v) {
            (ff, PbValue::Varint(n)) if ff == field => Some(n),
            _ => None,
        })
    }
    fn s(b: &[u8]) -> &str {
        std::str::from_utf8(b).unwrap()
    }
    /// GrepResult → (success, union)。
    fn open(w: Writer) -> (Vec<u8>, Vec<u8>) {
        let bytes = w.into_bytes();
        let success = sub(&bytes, 1).expect("1 = success").to_vec();
        let entry = sub(&success, 4).expect("4 = workspace_results 条目").to_vec();
        let union = sub(&entry, 2).expect("map 值").to_vec();
        (success, union)
    }

    /// Claude Code Glob / Grep(files_with_matches):每行一个路径,标题与截断提示去掉。
    #[test]
    fn 文件形态_去标题与截断提示() {
        let text = "Found 2 files\n/w/Cargo.toml\n/w/sub/Cargo.toml\n(Results are truncated. Consider using a more specific path or pattern.)";
        let (success, union) = open(encode("", "/w", "files_with_matches", text, false).unwrap());
        assert_eq!(s(sub(&success, 3).unwrap()), "files_with_matches", "output_mode 与形态一致");
        assert_eq!(s(sub(&success, 2).unwrap()), "/w");
        let files = sub(&union, 2).expect("2 = files");
        let list: Vec<&str> = all(files, 1).into_iter().map(s).collect();
        assert_eq!(list, ["/w/Cargo.toml", "/w/sub/Cargo.toml"]);
        assert_eq!(varint(files, 2), Some(2));
        assert_eq!(varint(files, 3), Some(1), "截断提示 → client_truncated");
    }

    /// 没搜到:空结果(不是错误)。
    #[test]
    fn 没搜到给空结果() {
        for text in ["No files found", "No matches found", ""] {
            let (_, union) = open(encode("x", "", "files_with_matches", text, false).unwrap());
            assert!(all(sub(&union, 2).unwrap(), 1).is_empty(), "{text}");
        }
        let (success, union) = open(encode("x", "", "content", "No matches found", false).unwrap());
        assert_eq!(s(sub(&success, 2).unwrap()), ".", "没给路径用 .");
        assert!(all(sub(&union, 3).unwrap(), 1).is_empty());
    }

    /// 内容形态:`路径:行号:内容`,Windows 盘符的冒号不误切;上下文行与 `--` 分隔。
    #[test]
    fn 内容形态_按文件归组() {
        let text = "D:\\proj\\a.cs:12:int x = 1;\nD:\\proj\\a.cs-13-// ctx\n--\n/w/b.rs:3:fn main() {}\nD:\\proj\\a.cs:40:x += 2;";
        let (success, union) = open(encode("x", "D:\\proj", "content", text, false).unwrap());
        assert_eq!(s(sub(&success, 3).unwrap()), "content");
        let content = sub(&union, 3).expect("3 = content");
        let files = all(content, 1);
        assert_eq!(files.len(), 2, "两个文件");
        assert_eq!(s(sub(files[0], 1).unwrap()), "D:\\proj\\a.cs");
        let hits = all(files[0], 2);
        assert_eq!(hits.len(), 3, "同一文件后出现的行也归进来");
        assert_eq!(varint(hits[0], 1), Some(12));
        assert_eq!(s(sub(hits[0], 2).unwrap()), "int x = 1;");
        assert_eq!(varint(hits[1], 4), Some(1), "上下文行");
        assert_eq!(varint(content, 2), Some(4), "总行数");
        assert_eq!(varint(content, 3), Some(3), "匹配行数(不含上下文)");
    }

    /// OpenCode grep:`路径:` 标题 + `  Line N: 内容`。
    #[test]
    fn 内容形态_opencode() {
        let text = "Found 2 matches\n/w/src/main.rs:\n  Line 42: let secret = 1;\n  Line 50: secret += 1;\n";
        let (_, union) = open(encode("secret", "/w", "content", text, false).unwrap());
        let files = all(sub(&union, 3).unwrap(), 1);
        assert_eq!(files.len(), 1);
        assert_eq!(s(sub(files[0], 1).unwrap()), "/w/src/main.rs");
        let hits = all(files[0], 2);
        assert_eq!((varint(hits[1], 1), s(sub(hits[1], 2).unwrap())), (Some(50), "secret += 1;"));
    }

    /// 只搜一个文件时 rg 不打文件名:`行号:内容` 归到搜索路径。
    #[test]
    fn 内容形态_单文件无文件名() {
        let (_, union) = open(encode("x", "/w/a.py", "content", "3:import x\n4-# ctx", false).unwrap());
        let files = all(sub(&union, 3).unwrap(), 1);
        assert_eq!(s(sub(files[0], 1).unwrap()), "/w/a.py");
        assert_eq!(all(files[0], 2).len(), 2);
        // 搜的是目录时同样的行解析不了 → None(退回重铺,不硬塞)。
        assert!(encode("x", "/w/src", "content", "3:import x", false).is_none());
    }

    /// 内容形态解析不了(格式认不出)→ None;没指定模式时退回文件形态。
    #[test]
    fn 解析不了返回none_未指定模式退文件形态() {
        let text = "some free text\nthat is not grep output";
        assert!(encode("x", "/w", "content", text, false).is_none());
        let (success, union) = open(encode("x", "/w", "", text, false).unwrap());
        assert_eq!(s(sub(&success, 3).unwrap()), "files_with_matches");
        assert_eq!(all(sub(&union, 2).unwrap(), 1).len(), 2);
        // 未指定且是标准内容行 → 内容形态。
        let (success, _) = open(encode("x", "/w", "", "/w/a.rs:1:x", false).unwrap());
        assert_eq!(s(sub(&success, 3).unwrap()), "content");
        // 不认识的模式 → None。
        assert!(encode("x", "/w", "weird", "/w/a.rs", false).is_none());
    }

    /// 计数形态:`路径:N`;有一行不是这个格式 → None。
    #[test]
    fn 计数形态() {
        let text = "/w/a.rs:3\nD:\\x\\b.rs:10\nFound 13 total occurrences across 2 files.";
        let (_, union) = open(encode("x", "/w", "count", text, false).unwrap());
        let counts = sub(&union, 1).expect("1 = count");
        let rows = all(counts, 1);
        assert_eq!(s(sub(rows[1], 1).unwrap()), "D:\\x\\b.rs");
        assert_eq!(varint(rows[1], 2), Some(10));
        assert_eq!((varint(counts, 2), varint(counts, 3)), (Some(2), Some(13)));
        assert!(encode("x", "/w", "count", "/w/a.rs: three", false).is_none());
    }

    /// 出错:GrepError(2) 带原文。
    #[test]
    fn 出错走_grep_error() {
        let bytes = encode("x", "/w", "content", "rg: /w/nope: No such file", true).unwrap().into_bytes();
        assert!(sub(&bytes, 1).is_none());
        assert_eq!(s(sub(sub(&bytes, 2).unwrap(), 1).unwrap()), "rg: /w/nope: No such file");
    }

    /// 超长截断并标 client_truncated,不超过上限。
    #[test]
    fn 超长截断() {
        let line = format!("/w/a.rs:1:{}", "x".repeat(1000));
        let text = vec![line; 100].join("\n");
        let (_, union) = open(encode("x", "/w", "content", &text, false).unwrap());
        let content = sub(&union, 3).unwrap();
        assert_eq!(varint(content, 4), Some(1));
        assert!(union.len() < MAX_BYTES + 4096);
        let files = "/w/f.rs\n".repeat(20_000);
        let (_, union) = open(encode("", "/w", "files_with_matches", &files, false).unwrap());
        assert_eq!(varint(sub(&union, 2).unwrap(), 3), Some(1));
    }

    /// 审查意见 1:要文件列表时客户端回了内容格式(OpenCode grep 没有输出模式参数),
    /// 从内容里取文件名,不能把「Line N:」当成文件。
    #[test]
    fn 文件形态_客户端回内容格式时取文件名() {
        let oc = "Found 3 matches\n/w/src/main.rs:\n  Line 42: let x\n  Line 50: y\n/w/b.rs:\n  Line 1: z";
        let (_, union) = open(encode("x", "/w", "files_with_matches", oc, false).unwrap());
        let list: Vec<&str> = all(sub(&union, 2).unwrap(), 1).into_iter().map(s).collect();
        assert_eq!(list, ["/w/src/main.rs", "/w/b.rs"]);
        let cc = "/w/a.rs:3:x\n/w/a.rs:9:y\nD:\\p\\b.cs:1:z";
        let (_, union) = open(encode("x", "/w", "files_with_matches", cc, false).unwrap());
        let list: Vec<&str> = all(sub(&union, 2).unwrap(), 1).into_iter().map(s).collect();
        assert_eq!(list, ["/w/a.rs", "D:\\p\\b.cs"], "去重、保序");
        // 行首有空白又不是认得的内容格式 → 不像路径,退回重铺。
        assert!(encode("x", "/w", "files_with_matches", "/w/a.rs\n   something odd", false).is_none());
    }

    /// 审查意见 4:路径里的日期「-数字-」不能被当成上下文行的行号;未指定模式时日期命名的
    /// 文件列表仍是文件列表。
    #[test]
    fn 路径带日期不误切() {
        let text = "/w/logs/2026-11-11/a.rs:12:hit\n/w/logs/2026-11-11/a.rs-13-ctx";
        let (_, union) = open(encode("x", "/w", "content", text, false).unwrap());
        let files = all(sub(&union, 3).unwrap(), 1);
        assert_eq!(files.len(), 1);
        assert_eq!(s(sub(files[0], 1).unwrap()), "/w/logs/2026-11-11/a.rs");
        let hits = all(files[0], 2);
        assert_eq!((varint(hits[1], 1), varint(hits[1], 4)), (Some(13), Some(1)));
        assert_eq!(s(sub(hits[1], 2).unwrap()), "ctx");
        // 只有上下文形态、没有已知文件 → 认不出,内容模式返回 None。
        assert!(encode("x", "/w", "content", "/w/2026-11-11.log-3-x", false).is_none());
        let (success, union) = open(encode("x", "/w", "", "/w/2026-11-11.log\n/w/v1-2-3/x.txt", false).unwrap());
        assert_eq!(s(sub(&success, 3).unwrap()), "files_with_matches");
        assert_eq!(all(sub(&union, 2).unwrap(), 1).len(), 2);
    }

    /// 审查意见 6:分页说明不算截断;括号开头的普通结果行不丢。
    #[test]
    fn 分页说明不算截断() {
        let text = "/w/a.rs\n[Showing results with pagination = limit: 100, offset: 0]";
        let (_, union) = open(encode("", "/w", "files_with_matches", text, false).unwrap());
        let files = sub(&union, 2).unwrap();
        assert_eq!(all(files, 1).len(), 1);
        assert_eq!(varint(files, 3), None, "没截断");
        let (_, union) = open(encode("x", "/w/a.ts", "content", "3:(limit) => x", false).unwrap());
        assert_eq!(all(sub(&union, 3).unwrap(), 1).len(), 1, "括号开头的匹配行保留");
    }

    /// 审查意见 7:PowerShell Select-String 带上下文:匹配行 `> `、上下文行两个空格。
    #[test]
    fn powershell上下文() {
        let text = "  D:\\p\\a.cs:11:before\n> D:\\p\\a.cs:12:hit\n  D:\\p\\a.cs:13:after";
        let (_, union) = open(encode("x", "D:\\p", "content", text, false).unwrap());
        let content = sub(&union, 3).unwrap();
        let files = all(content, 1);
        assert_eq!(files.len(), 1, "前缀不进文件名");
        assert_eq!(s(sub(files[0], 1).unwrap()), "D:\\p\\a.cs");
        let hits = all(files[0], 2);
        assert_eq!(varint(hits[0], 4), Some(1), "两个空格 = 上下文");
        assert_eq!(varint(hits[1], 4), None, "`> ` = 匹配");
        assert_eq!((varint(content, 2), varint(content, 3)), (Some(3), Some(1)));
    }
}
