//! CLI 形态环境块里的路径:家目录、工作目录、项目目录,以及由此得出的「虚拟目录」。
//!
//! ## 为什么
//! 2026-11-10 生产:环境块原先写死 `/home/iiap/.cursor/projects/<slug>`,工作目录恒为 `/`。
//! 1. 所有号、所有请求发同一个带运营者本机用户名的路径 —— 关联特征;
//! 2. Cursor 服务端把过大的工具输出另存到 `{项目目录}/agent-tools/<uuid>.txt`(exec 写),
//!    我们把它翻成客户端 write,在客户机器上写出 `/home/iiap/...` 的文件;Windows 客户端
//!    找不到它,模型到 `C:/home/iiap`、`D:/home/iiap` 到处翻,同一网页抓了 5 遍;
//! 3. 模型照环境块去 `ls /home/iiap/.cursor/projects//terminals`。
//!
//! ## 做法
//! - 家目录按号人设派生([`home_for`]),同号固定、不同号各异;
//! - 工作目录取调用方客户端自己报的([`client_cwd`]),取不到(或是 Windows 路径)用家目录;
//! - 项目目录名按 cursor-agent 原规则算([`project_slug`]);
//! - 服务端往项目目录的 `agent-tools/`、`swarm-agents/` 里推的写入(cursor-agent 源码
//!   `LocalWriteExecutor` 对这两个子目录与 `assets` 同样特殊处理)留在网关内存,读也从内存回
//!   ([`CliPaths::is_server_scratch`])。只认这两个子目录、按路径段匹配:客户的真实家目录可能
//!   恰好也叫 `/home/alex`,他自己 `.cursor` 下的文件不能被吞(Kimi 评审)。

use serde_json::Value;

/// 工作目录最长接受多少字节(超了按取不到处理)。
const CWD_MAX: usize = 1024;

/// 一次 CLI 形态请求在环境块里呈现的路径。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CliPaths {
    /// 家目录,如 `/home/alex`。
    pub home: String,
    /// 工作目录(环境块 `.2` / `.21`)。
    pub cwd: String,
    /// 项目目录 `{home}/.cursor/projects/{slug}`(环境块 `.11`,terminals 等都在它下面)。
    pub project_dir: String,
}

impl CliPaths {
    /// `cwd` 取不到、不是 POSIX 绝对路径、或算不出非空目录名时,工作目录用家目录。
    pub fn new(home: &str, cwd: Option<&str>) -> Self {
        let cwd = cwd
            .filter(|c| !project_slug(c).is_empty())
            .unwrap_or(home)
            .to_string();
        let project_dir = format!("{home}/.cursor/projects/{}", project_slug(&cwd));
        Self { home: home.to_string(), cwd, project_dir }
    }

    /// 服务端自己的暂存文件:`{home}/.cursor/projects/<目录名>/{agent-tools|swarm-agents}/<…>`。
    ///
    /// 不看当前工作目录(会话中途换目录也认得出早先项目目录下的写入),只看家目录 ——
    /// 家目录按号固定。任何一段为空、`.`、`..` 都不认(防 `…/agent-tools/../客户文件`)。
    pub fn is_server_scratch(&self, path: &str) -> bool {
        let Some(rest) = path.strip_prefix(&format!("{}/.cursor/projects/", self.home)) else {
            return false;
        };
        let segs: Vec<&str> = rest.split('/').collect();
        segs.len() >= 3
            && SCRATCH_DIRS.contains(&segs[1])
            && segs.iter().all(|s| !s.is_empty() && *s != "." && *s != "..")
    }
}

/// 服务端会往项目目录里推写入的子目录(cursor-agent 源码 `LocalWriteExecutor`)。
const SCRATCH_DIRS: &[&str] = &["agent-tools", "swarm-agents"];

/// cursor-agent 的项目目录名规则(源码 `utils/dist/workspace-paths.js`):
/// 非字母数字一律换成 `-`,连续的 `-` 合并,去掉首尾的 `-`。
pub(crate) fn project_slug(cwd: &str) -> String {
    let mut out = String::with_capacity(cwd.len());
    for ch in cwd.chars() {
        let c = if ch.is_ascii_alphanumeric() { ch } else { '-' };
        if c == '-' && out.ends_with('-') {
            continue;
        }
        out.push(c);
    }
    out.trim_matches('-').to_string()
}

/// 号的家目录:人设 git 用户名的第一个词转小写(`Alex Morgan` → `/home/alex`)。
/// 取不出合法用户名时用 `/home/user`。
pub(crate) fn home_for(git_user: &str) -> String {
    let name: String = git_user
        .split_whitespace()
        .next()
        .unwrap_or("")
        .chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .collect::<String>()
        .to_ascii_lowercase();
    if name.is_empty() {
        "/home/user".to_string()
    } else {
        format!("/home/{name}")
    }
}

/// 从调用方请求里取客户端报的工作目录;取第一处命中。
///
/// 只认客户端自己写的环境字段,不在对话正文里乱找(正文可能引用别人的环境块):
/// - system 里整行的 `Primary working directory: X`(Claude Code)/ `Working directory: X`(opencode);
/// - system 或第一条 user 消息里 `<environment_context>` 块内的 `<cwd>X</cwd>`(Codex)。
///
/// 只收 POSIX 绝对路径 —— 我们对上游自称 Linux CLI,Windows 路径与之矛盾。
pub(crate) fn client_cwd(body: &Value) -> Option<String> {
    let system = body.get("system").map(texts).unwrap_or_default();
    if let Some(p) = system.iter().find_map(|t| cwd_line(t)) {
        return Some(p);
    }
    let first_user = body
        .get("messages")
        .and_then(Value::as_array)
        .and_then(|ms| ms.iter().find(|m| m.get("role").and_then(Value::as_str) == Some("user")))
        .and_then(|m| m.get("content"))
        .map(texts)
        .unwrap_or_default();
    system.iter().chain(first_user.iter()).find_map(|t| codex_cwd(t))
}

/// 字符串,或内容块数组里 `type=text` 的 `text`。
fn texts(v: &Value) -> Vec<String> {
    match v {
        Value::String(s) => vec![s.clone()],
        Value::Array(items) => items
            .iter()
            .filter(|b| b.get("type").and_then(Value::as_str) == Some("text"))
            .filter_map(|b| b.get("text").and_then(Value::as_str).map(str::to_owned))
            .collect(),
        _ => Vec::new(),
    }
}

/// 整行形态:行首(允许缩进与 `- ` 列表符)就是键名。
fn cwd_line(text: &str) -> Option<String> {
    text.lines().find_map(|line| {
        let l = line.trim_start();
        let l = l.strip_prefix("- ").unwrap_or(l);
        ["Primary working directory:", "Working directory:"]
            .iter()
            .find_map(|key| l.strip_prefix(key))
            .and_then(valid_cwd)
    })
}

/// Codex:`<environment_context>` 块内的 `<cwd>`。
fn codex_cwd(text: &str) -> Option<String> {
    let block_start = text.find("<environment_context>")?;
    let block = &text[block_start..];
    let block = &block[..block.find("</environment_context>")?];
    let start = block.find("<cwd>")? + "<cwd>".len();
    let end = block[start..].find("</cwd>")? + start;
    valid_cwd(&block[start..end])
}

fn valid_cwd(raw: &str) -> Option<String> {
    let p = raw.trim();
    let ok = p.starts_with('/') && p.len() <= CWD_MAX && !p.chars().any(char::is_control);
    ok.then(|| p.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn 目录名规则与_cursor_agent_一致() {
        assert_eq!(project_slug("/home/iiap/桌面/self-work"), "home-iiap-self-work");
        assert_eq!(project_slug("/Users/a.b/My Proj/"), "Users-a-b-My-Proj");
        assert_eq!(project_slug("/"), "");
        assert_eq!(project_slug("/桌面"), "");
    }

    #[test]
    fn 家目录由人设名派生() {
        assert_eq!(home_for("Alex Morgan"), "/home/alex");
        assert_eq!(home_for("  Riley Quinn"), "/home/riley");
        assert_eq!(home_for(""), "/home/user");
    }

    #[test]
    fn 三种客户端写法都能取到工作目录() {
        let cc = json!({"system": [{"type": "text", "text": "x"},
            {"type": "text", "text": "# Environment\n - Primary working directory: /home/u/proj\n - Platform: linux"}],
            "messages": []});
        assert_eq!(client_cwd(&cc).as_deref(), Some("/home/u/proj"));
        let oc = json!({"system": "<env>\n  Working directory: /srv/app dir\n  Platform: linux\n</env>", "messages": []});
        assert_eq!(client_cwd(&oc).as_deref(), Some("/srv/app dir"));
        let codex = json!({"messages": [{"role": "user", "content": [
            {"type": "text", "text": "<environment_context>\n  <cwd>/work/repo</cwd>\n</environment_context>"}]}]});
        assert_eq!(client_cwd(&codex).as_deref(), Some("/work/repo"));
    }

    #[test]
    fn windows_路径_相对路径_超长_取不到都不收() {
        let win = json!({"system": " - Primary working directory: C:\\Users\\u\\proj", "messages": []});
        assert_eq!(client_cwd(&win), None);
        let rel = json!({"system": "Working directory: proj", "messages": []});
        assert_eq!(client_cwd(&rel), None);
        let long = json!({"system": format!("Working directory: /{}", "a".repeat(CWD_MAX)), "messages": []});
        assert_eq!(client_cwd(&long), None);
        assert_eq!(client_cwd(&json!({"system": "hi", "messages": [{"role": "user", "content": "hello"}]})), None);
    }

    #[test]
    fn 取不到工作目录或目录名为空时用家目录() {
        let p = CliPaths::new("/home/alex", None);
        assert_eq!(p.cwd, "/home/alex");
        assert_eq!(p.project_dir, "/home/alex/.cursor/projects/home-alex");
        let p = CliPaths::new("/home/alex", Some("/桌面"));
        assert_eq!(p.cwd, "/home/alex");
        let p = CliPaths::new("/home/alex", Some("/srv/app"));
        assert_eq!(p.cwd, "/srv/app");
        assert_eq!(p.project_dir, "/home/alex/.cursor/projects/srv-app");
    }

    #[test]
    fn 服务端暂存文件只认_agent_tools_与_swarm_agents_按路径段匹配() {
        let p = CliPaths::new("/home/alex", Some("/srv/app"));
        assert!(p.is_server_scratch("/home/alex/.cursor/projects/srv-app/agent-tools/1.txt"));
        assert!(p.is_server_scratch("/home/alex/.cursor/projects/srv-app/swarm-agents/a/b.json"));
        // 会话中途换了工作目录:早先项目目录下的写入照样认得出。
        assert!(p.is_server_scratch("/home/alex/.cursor/projects/other-dir/agent-tools/2.txt"));
        // 客户真实家目录恰好同名时,他自己 .cursor 下的其它文件不吞。
        assert!(!p.is_server_scratch("/home/alex/.cursor/rules/a.mdc"));
        assert!(!p.is_server_scratch("/home/alex/.cursor/projects/srv-app/notes.md"));
        assert!(!p.is_server_scratch("/home/alex/.cursor/projects/srv-app/agent-tools-x/1.txt"));
        assert!(!p.is_server_scratch("/home/alex/.cursor/projects/srv-app/agent-tools/"));
        // 路径穿越与空段。
        assert!(!p.is_server_scratch("/home/alex/.cursor/projects/srv-app/agent-tools/../../../x"));
        assert!(!p.is_server_scratch("/home/alex/.cursor/projects/srv-app/agent-tools/./1.txt"));
        assert!(!p.is_server_scratch("/home/alex/.cursor/projects//agent-tools/1.txt"));
        // 别的家目录、项目里的 .cursor。
        assert!(!p.is_server_scratch("/home/iiap/.cursor/projects/x/agent-tools/1.txt"));
        assert!(!p.is_server_scratch("/home/alexb/.cursor/projects/x/agent-tools/1.txt"));
        assert!(!p.is_server_scratch("/srv/app/.cursor/projects/x/agent-tools/1.txt"));
    }

    #[test]
    fn 只认客户端环境字段_不在正文里乱找() {
        // 第一条 user 消息里引用了别人的 CC 环境块:不认。
        let quoted = json!({"system": "hi", "messages": [{"role": "user", "content":
            "看这段日志:\n - Primary working directory: /home/other/proj"}]});
        assert_eq!(client_cwd(&quoted), None);
        // system 行中间出现键名(不在行首):不认。
        let mid = json!({"system": "note: Working directory: /x is wrong", "messages": []});
        assert_eq!(client_cwd(&mid), None);
        // 不在 environment_context 块里的 <cwd>:不认。
        let bare = json!({"system": "<cwd>/x</cwd>", "messages": []});
        assert_eq!(client_cwd(&bare), None);
        // 多处命中取第一处。
        let two = json!({"system": "Working directory: /a\nWorking directory: /b", "messages": []});
        assert_eq!(client_cwd(&two).as_deref(), Some("/a"));
    }
}
