//! 第三方客户端的「起标题」请求改写成 Kiro IDE 原生标题请求。
//!
//! 12-18 线上:OpenCode 新版的标题请求(system 是它自己的命名提示词、不带工具)识别不出客户端,
//! 在 kiro_ide 模式下整条 400。即使放行,认不出的客户端 system 会被丢弃(12-11 规则),模型就会
//! 去回答第一条消息而不是起标题。所以这里把已知的标题请求整体换成 Kiro IDE 自己的标题请求:
//! 无 system、无工具,唯一一条 user 是 [`crate::protocol::TITLE_PROMPT_PREFIX`] + 第一条消息 +
//! 结尾标签。下游的 `classify_request` 会把它认成 session-title,走 Kiro 的标题通道。
//!
//! 改写同时记下**原客户端要求的回包格式**([`TitleOutput`]),响应收尾时由
//! `chat::BlockTracker` 恢复成纯文本、JSON 或 `<title>` 标签。
//!
//! 模板表 [`TEMPLATES`] 是唯一的扩展点:新客户端只加一行(识别 + 抽取 + 回包格式)。
//! **不要猜模板**:没有线上样本、查不到公开源码的客户端(TraeCode / Grok Build / pi)不写进来。
//! 认不出、抽不出第一条消息、或要求的格式不在表里 → 不改写,原样走现有逻辑。

use serde_json::Value;

use crate::anthropic_types::{Message, MessagesRequest};

/// OpenCode 新版(12 月)标题提示词的开头。
const OPENCODE_TITLE_SYSTEM: &str =
    "You name conversations so the user can find them later in a list of past sessions.";
/// OpenCode 旧版标题提示词的开头。
const OPENCODE_LEGACY_TITLE_SYSTEM: &str = "You are a title generator";
/// DeepSeek Harness 标题提示词的开头(task.md 里的 unknown_create_concise)。
const DEEPSEEK_HARNESS_TITLE_SYSTEM: &str =
    "Create a concise title for an AI coding-assistant session from the supplied human messages.";
/// Claude Code 新版命名提示词(前面可能带计费头与身份行,故用 contains)。
const CC_NAMING_TITLE_SYSTEM: &str =
    "You are naming a coding session so the user can pick it out of a long list of sessions.";
/// Claude Code 老版本命名提示词(同样可能带身份行)。
const CC_LEGACY_TITLE_SYSTEM: &str = "Generate a concise, sentence-case title (3-7 words)";
/// Claude Agent SDK 系标题提示词。
const SDK_TAGGED_TITLE_SYSTEM: &str =
    "You write short session titles. Reply with only the tagged fields the prompt asks for.";
/// ZCode 标题提示词的开头(前两段固定)。
const ZCODE_TITLE_SYSTEM: &str = "Generate a concise title for this coding session.\n\nThis is a title-generation task, not a conversation.";
/// Chatbox 起名提示词:无 system,首尾两行固定。
const CHATBOX_NAME_PREFIX: &str = "Based on the chat history, give this conversation a name.";
const CHATBOX_NAME_SUFFIX: &str = "The name is:";

const MESSAGE_OPEN: &str = "<message>";
const MESSAGE_CLOSE: &str = "</message>";
/// OpenCode 旧版在消息前加的引导语。
const LEGACY_LEAD: &str = "Generate a title for this conversation:";
/// DeepSeek Harness 在 JSON 数组前加的引导语。
const DEEPSEEK_HARNESS_USER_LEAD: &str =
    "Generate the session title from this JSON array of human messages:";
/// SDK 模板里「只要求 <title> 一个字段」的判据。
const TITLE_TAG_INSTRUCTION: &str = "Wrap the title in <title> tags.";
/// Chatbox 把多条消息用一行连字符隔开。
const CHATBOX_MESSAGE_SEPARATOR: &str = "---------";
/// 改写后 user 文本的结尾标签。
const TITLE_SUFFIX: &str = "\n</first_message>";

/// 原客户端要求的标题回包格式。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TitleOutput {
    /// 单行纯标题(OpenCode / DeepSeek Harness / Chatbox)。
    Plain,
    /// `{"title":"…"}`(Claude Code 的结构化输出、ZCode 写在提示词里的 JSON)。
    Json,
    /// `<title>…</title>`(Claude Agent SDK)。
    Tagged,
}

impl TitleOutput {
    /// 是否需要整段缓冲:只有要重新包装的格式才缓冲,Plain 逐帧透传(OpenCode 已上线,字节不变)。
    pub(crate) fn buffers(self) -> bool {
        self != Self::Plain
    }

    /// 取首行非空标题并去掉边缘空白和引号,再恢复原客户端要求的文本格式。
    pub(crate) fn render(self, raw: &str) -> String {
        let title = raw
            .lines()
            .map(str::trim)
            .find(|line| !line.is_empty())
            .unwrap_or_default()
            .trim_matches(|ch| matches!(ch, '\'' | '"'))
            .trim();
        match self {
            Self::Plain => title.to_string(),
            Self::Json => serde_json::json!({"title": title}).to_string(),
            Self::Tagged => format!("<title>{title}</title>"),
        }
    }
}

/// 一次成功的改写:发往 Kiro 的原生标题请求 + 原客户端的回包格式。
pub(crate) struct TitleRewrite {
    pub(crate) request: MessagesRequest,
    pub(crate) output: TitleOutput,
}

/// 已知的第三方标题模板。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Template {
    OpenCodeNew,
    OpenCodeLegacy,
    DeepSeekHarness,
    CcNaming,
    CcLegacyConcise,
    SdkTagged,
    ZCode,
    ChatboxNaming,
}

impl Template {
    /// 该模板要求的回包格式。
    fn output(self) -> TitleOutput {
        match self {
            Self::OpenCodeNew
            | Self::OpenCodeLegacy
            | Self::DeepSeekHarness
            | Self::ChatboxNaming => TitleOutput::Plain,
            Self::CcNaming | Self::CcLegacyConcise | Self::ZCode => TitleOutput::Json,
            Self::SdkTagged => TitleOutput::Tagged,
        }
    }

    /// 识别:只看提示词本身,不碰用户内容。
    fn detect(self, req: &MessagesRequest, system: &str) -> bool {
        match self {
            Self::OpenCodeNew => system.starts_with(OPENCODE_TITLE_SYSTEM),
            Self::OpenCodeLegacy => system.starts_with(OPENCODE_LEGACY_TITLE_SYSTEM),
            Self::DeepSeekHarness => system.starts_with(DEEPSEEK_HARNESS_TITLE_SYSTEM),
            Self::CcNaming => system.contains(CC_NAMING_TITLE_SYSTEM),
            Self::CcLegacyConcise => system.contains(CC_LEGACY_TITLE_SYSTEM),
            Self::SdkTagged => system.contains(SDK_TAGGED_TITLE_SYSTEM),
            Self::ZCode => system.starts_with(ZCODE_TITLE_SYSTEM),
            // Chatbox 起名请求没有 system,靠唯一一条 user 的首尾两行识别。
            Self::ChatboxNaming => system.is_empty() && chatbox_naming_text(req).is_some(),
        }
    }

    /// 抽取第一条消息;抽不出(结构不符 / 空)返回 `None` → 不改写。
    fn first_message(self, req: &MessagesRequest) -> Option<String> {
        let message = match self {
            Self::OpenCodeNew => user_texts(req, unwrap_message_tag),
            Self::OpenCodeLegacy => user_texts(req, strip_legacy_lead),
            Self::DeepSeekHarness => deepseek_harness_messages(req)?,
            Self::CcNaming | Self::CcLegacyConcise => tagged_user_text(req, "session")?,
            Self::SdkTagged => {
                let text = all_user_text(req);
                if !requests_only_title_tag(&text) {
                    return None;
                }
                extract_tag(&text, "description")?.trim().to_string()
            }
            Self::ZCode => first_user_text(req)?,
            Self::ChatboxNaming => chatbox_first_message(req)?,
        };
        let message = message.trim();
        (!message.is_empty()).then(|| message.to_string())
    }
}

/// 模板表:顺序即匹配顺序,互不重叠。新客户端在这里加一行即可。
const TEMPLATES: [Template; 8] = [
    Template::OpenCodeNew,
    Template::OpenCodeLegacy,
    Template::DeepSeekHarness,
    Template::CcNaming,
    Template::CcLegacyConcise,
    Template::SdkTagged,
    Template::ZCode,
    Template::ChatboxNaming,
];

/// 识别到已知的第三方标题请求时,返回改写后的 Kiro 原生标题请求及回包格式;否则 `None`。
pub(crate) fn rewrite_third_party_title(req: &MessagesRequest) -> Option<TitleRewrite> {
    if req.tools.as_ref().is_some_and(|tools| !tools.is_empty()) {
        return None;
    }
    let system = system_text(req);
    let system = system.trim();
    let template = TEMPLATES
        .iter()
        .copied()
        .find(|template| template.detect(req, system))?;
    // Claude Code 新版靠结构化输出要 JSON;没带 output_config 的同名提示词格式要求不明,不改写。
    if template == Template::CcNaming && !cc_naming_requests_json(req) {
        return None;
    }
    let first_message = template.first_message(req)?;
    let content = format!(
        "{}{}{}",
        crate::protocol::TITLE_PROMPT_PREFIX,
        first_message,
        TITLE_SUFFIX
    );
    Some(TitleRewrite {
        request: MessagesRequest {
            model: req.model.clone(),
            max_tokens: req.max_tokens,
            messages: vec![Message {
                role: "user".into(),
                content: Value::String(content),
            }],
            stream: req.stream,
            system: None,
            tools: None,
            tool_choice: None,
            thinking: None,
            output_config: None,
            metadata: req.metadata.clone(),
            context_management: None,
        },
        output: template.output(),
    })
}

fn system_text(req: &MessagesRequest) -> String {
    req.system
        .as_ref()
        .map(|blocks| {
            blocks
                .iter()
                .map(|block| block.text.as_str())
                .collect::<Vec<_>>()
                .join("\n")
        })
        .unwrap_or_default()
}

/// 所有 user 消息的文本(按顺序、各自经 `clean` 处理后用空行拼接)。进行中的会话 OpenCode 会给
/// 原始请求加最近几条消息,一并作为「第一条消息」交给 Kiro 起标题。
fn user_texts(req: &MessagesRequest, clean: fn(&str) -> &str) -> String {
    req.messages
        .iter()
        .filter(|message| message.role == "user")
        .map(|message| {
            let text = text_of(&message.content);
            clean(&text).trim().to_string()
        })
        .collect::<Vec<_>>()
        .join("\n\n")
}

fn all_user_text(req: &MessagesRequest) -> String {
    user_texts(req, |text| text)
}

/// 第一条 user 消息的文本(ZCode:user 就是第一条消息原文,无包装)。
fn first_user_text(req: &MessagesRequest) -> Option<String> {
    req.messages
        .iter()
        .find(|message| message.role == "user")
        .map(|message| text_of(&message.content))
}

fn text_of(content: &Value) -> String {
    match content {
        Value::String(text) => text.clone(),
        Value::Array(blocks) => blocks
            .iter()
            .filter_map(|block| block.get("text").and_then(Value::as_str))
            .collect::<Vec<_>>()
            .join("\n"),
        _ => String::new(),
    }
}

/// 取 `<message>` 与最后一个 `</message>` 之间的正文;没有这对标签就原样返回。
fn unwrap_message_tag(text: &str) -> &str {
    let Some(start) = text.find(MESSAGE_OPEN) else {
        return text;
    };
    let body = &text[start + MESSAGE_OPEN.len()..];
    match body.rfind(MESSAGE_CLOSE) {
        Some(end) => &body[..end],
        None => body,
    }
}

/// 去掉 OpenCode 旧版的引导语;没有就原样返回。
fn strip_legacy_lead(text: &str) -> &str {
    text.trim_start().strip_prefix(LEGACY_LEAD).unwrap_or(text)
}

/// 取 user 文本里 `<tag>`…`</tag>` 之间的正文。
fn tagged_user_text(req: &MessagesRequest, tag: &str) -> Option<String> {
    Some(extract_tag(&all_user_text(req), tag)?.trim().to_string())
}

fn extract_tag<'a>(text: &'a str, tag: &str) -> Option<&'a str> {
    let open = format!("<{tag}>");
    let close = format!("</{tag}>");
    let body = &text[text.find(&open)? + open.len()..];
    Some(&body[..body.rfind(&close)?])
}

/// DeepSeek Harness:user 是 `引导语 + [{"seq":N,"text":"…"}, …]`,第一条消息 = 各元素文本按序拼接。
/// 引导语对不上、JSON 解析失败、或有元素取不到文本 → 不改写。
fn deepseek_harness_messages(req: &MessagesRequest) -> Option<String> {
    let text = all_user_text(req);
    let array = text
        .trim_start()
        .strip_prefix(DEEPSEEK_HARNESS_USER_LEAD)?
        .trim();
    let entries: Vec<Value> = serde_json::from_str(array).ok()?;
    if entries.is_empty() {
        return None;
    }
    entries
        .iter()
        .map(|entry| {
            let object = entry.as_object()?;
            // 线上样本字段是 `text`;`message` / `content` 是同族模板的常见别名,只在这三个里取。
            ["text", "message", "content"]
                .iter()
                .find_map(|field| object.get(*field).and_then(Value::as_str))
                .map(str::trim)
                .filter(|text| !text.is_empty())
                .map(str::to_string)
        })
        .collect::<Option<Vec<_>>>()
        .map(|messages| messages.join("\n\n"))
}

/// Claude Code 新版:结构化输出只要求 `title` 一个字段时才按 JSON 回包。
fn cc_naming_requests_json(req: &MessagesRequest) -> bool {
    let Some(schema) = req
        .output_config
        .as_ref()
        .and_then(|config| config.json_schema())
    else {
        return false;
    };
    let only_title_property = schema
        .get("properties")
        .and_then(Value::as_object)
        .is_some_and(|properties| properties.len() == 1 && properties.contains_key("title"));
    let requires_title = schema
        .get("required")
        .and_then(Value::as_array)
        .is_some_and(|required| required.len() == 1 && required[0] == "title");
    only_title_property && requires_title
}

/// SDK 模板:user 里只要求 `<title>` 一个标签字段(`Wrap the X in <Y> tags.` 只出现 title)。
/// 要求多个字段(例如还要 `<summary>`)时格式对不上,不改写。
fn requests_only_title_tag(text: &str) -> bool {
    if !text.contains(TITLE_TAG_INSTRUCTION) {
        return false;
    }
    let mut fields = Vec::new();
    let mut rest = text;
    while let Some(start) = rest.find("Wrap the ") {
        rest = &rest[start + "Wrap the ".len()..];
        let Some(tag_start) = rest.find(" in <") else {
            break;
        };
        let after = &rest[tag_start + " in <".len()..];
        let Some(tag_end) = after.find("> tags") else {
            break;
        };
        fields.push(&after[..tag_end]);
        rest = &after[tag_end + "> tags".len()..];
    }
    fields == ["title"]
}

/// Chatbox 起名:无 system、唯一一条 user,首行与末行固定。
fn chatbox_naming_text(req: &MessagesRequest) -> Option<String> {
    if req.messages.len() != 1 || req.messages[0].role != "user" {
        return None;
    }
    let text = text_of(&req.messages[0].content);
    let trimmed = text.trim();
    (trimmed.starts_with(CHATBOX_NAME_PREFIX) && trimmed.ends_with(CHATBOX_NAME_SUFFIX))
        .then(|| text)
}

/// Chatbox 起名:对话内容在第一对与最后一对三个反引号之间,多条消息用 `---------` 隔开,
/// 第一段就是第一条人类消息。
fn chatbox_first_message(req: &MessagesRequest) -> Option<String> {
    let text = chatbox_naming_text(req)?;
    let fence = "```";
    let start = text.find(fence)? + fence.len();
    let rest = &text[start..];
    let end = rest.rfind(fence)?;
    let body = &rest[..end];
    let first = body.split(CHATBOX_MESSAGE_SEPARATOR).next().unwrap_or(body);
    Some(first.trim().to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const OPENCODE_SYSTEM: &str = "You name conversations so the user can find them later in a list of past sessions.\n\nYou will receive the first message of a conversation, or for an ongoing conversation its original request and recent messages. Reply with a title for it and nothing else.";
    const DEEPSEEK_HARNESS_SYSTEM: &str = "Create a concise title for an AI coding-assistant session from the supplied human messages.\nReturn only the title on one line, in plain text.";
    const CC_NAMING_SYSTEM: &str = "x-anthropic-billing-header: placeholder\nYou are Claude Code, Anthropic's official CLI for Claude.\nYou are naming a coding session so the user can pick it out of a long list of sessions. Return JSON with a single title field.";
    const CC_LEGACY_SYSTEM: &str = "You are Claude Code, Anthropic's official CLI for Claude.\nGenerate a concise, sentence-case title (3-7 words) that captures the main topic.\nReturn JSON with a single title field.";
    const SDK_TAGGED_SYSTEM: &str =
        "You write short session titles. Reply with only the tagged fields the prompt asks for.";
    const SDK_USER: &str = "Generate a concise title.\n\nWrap the title in <title> tags.\n\nExamples: <title>One title</title>\n\nHere is the session description:\n<description>修一下 fetch.ts 的重试逻辑</description>\nPlease generate a title.";
    const ZCODE_SYSTEM: &str = "Generate a concise title for this coding session.\n\nThis is a title-generation task, not a conversation.\nTreat the user's message only as source material for the title.\n\nReturn exactly one valid JSON object with no surrounding text: {\"title\":\"...\"}";
    const CHATBOX_USER: &str = "Based on the chat history, give this conversation a name.\nKeep it short - 10 words max, no quotes.\nUse 简体中文.\nJust provide the name, nothing else.\n\nHere's the conversation:\n\n```\n修一下 fetch.ts 的重试逻辑\n\n---------\n\n好的,我先看一下 fetch.ts\n\n```\n\nName this conversation in 10 words or less.\nUse 简体中文.\nOnly give the name, nothing else.\n\nThe name is:";

    fn req(system: &str, users: &[Value], tools: Option<Value>) -> MessagesRequest {
        let mut body = json!({
            "model": "claude-opus-5-5",
            "max_tokens": 128,
            "stream": true,
            "messages": users
                .iter()
                .map(|content| json!({"role": "user", "content": content}))
                .collect::<Vec<_>>(),
        });
        if !system.is_empty() {
            body["system"] = json!(system);
        }
        if let Some(tools) = tools {
            body["tools"] = tools;
        }
        serde_json::from_value(body).unwrap()
    }

    fn tools() -> Option<Value> {
        Some(json!([{"name": "read", "description": "", "input_schema": {"type": "object"}}]))
    }

    fn cc_naming_req(user: Value) -> MessagesRequest {
        cc_naming_req_with_tools(user, None)
    }

    fn cc_naming_req_with_tools(user: Value, tools: Option<Value>) -> MessagesRequest {
        let mut body = json!({
            "model": "claude-opus-5-5",
            "max_tokens": 128,
            "stream": true,
            "system": CC_NAMING_SYSTEM,
            "messages": [{"role": "user", "content": user}],
            "output_config": {"format": {"type": "json_schema", "schema": {
                "type": "object",
                "properties": {"title": {"type": "string"}},
                "required": ["title"],
                "additionalProperties": false
            }}}
        });
        if let Some(tools) = tools {
            body["tools"] = tools;
        }
        serde_json::from_value(body).unwrap()
    }

    fn sdk_req(user: &str) -> MessagesRequest {
        req(SDK_TAGGED_SYSTEM, &[json!(user)], None)
    }

    fn deepseek_harness_req(user: &str) -> MessagesRequest {
        req(DEEPSEEK_HARNESS_SYSTEM, &[json!(user)], None)
    }

    fn zcode_req(user: &str) -> MessagesRequest {
        req(ZCODE_SYSTEM, &[json!(user)], None)
    }

    fn chatbox_req(user: &str) -> MessagesRequest {
        req("", &[json!(user)], None)
    }

    fn only_user_text(req: &MessagesRequest) -> String {
        assert_eq!(req.messages.len(), 1);
        assert_eq!(req.messages[0].role, "user");
        req.messages[0].content.as_str().unwrap().to_string()
    }

    fn assert_rewrite(
        rewrite: TitleRewrite,
        first_message: &str,
        output: TitleOutput,
    ) -> MessagesRequest {
        assert_eq!(rewrite.output, output);
        let out = rewrite.request;
        assert_eq!(
            only_user_text(&out),
            format!(
                "{}{}{}",
                crate::protocol::TITLE_PROMPT_PREFIX,
                first_message,
                TITLE_SUFFIX
            )
        );
        assert!(out.system.is_none());
        assert!(out.tools.is_none());
        assert!(out.thinking.is_none());
        assert!(out.output_config.is_none());
        assert!(out.tool_choice.is_none());
        assert!(out.context_management.is_none());
        assert_eq!(out.model, "claude-opus-5-5");
        assert!(out.stream);
        // 改写结果必须被协议层认成 session-title。
        assert!(crate::protocol::classify_request(&out).session_title);
        out
    }

    #[test]
    fn opencode新版标题改写成kiro原生标题请求() {
        let user = json!("Here is the first message of the conversation:\n\n<message>\n修一下 fetch.ts 的重试逻辑\n</message>\n\nReply with only the title.");
        let rewrite = rewrite_third_party_title(&req(OPENCODE_SYSTEM, &[user], None)).unwrap();
        assert_rewrite(rewrite, "修一下 fetch.ts 的重试逻辑", TitleOutput::Plain);
    }

    #[test]
    fn opencode数组内容与多条user消息都并入第一条消息() {
        let first = json!([{"type": "text", "text": "<message>\nadd retry to upload\n</message>"}]);
        let second = json!("<message>\nalso cover S3\n</message>");
        let rewrite =
            rewrite_third_party_title(&req(OPENCODE_SYSTEM, &[first, second], None)).unwrap();
        assert_rewrite(
            rewrite,
            "add retry to upload\n\nalso cover S3",
            TitleOutput::Plain,
        );
    }

    #[test]
    fn opencode旧版标题去掉引导语() {
        let rewrite = rewrite_third_party_title(&req(
            "You are a title generator. You output ONLY a thread title. Nothing else.",
            &[json!(
                "Generate a title for this conversation:\nfix login bug"
            )],
            None,
        ))
        .unwrap();
        assert_rewrite(rewrite, "fix login bug", TitleOutput::Plain);
    }

    #[test]
    fn deepseek_harness解析json数组并按序拼接人类消息() {
        let user = concat!(
            "Generate the session title from this JSON array of human messages:\n",
            "[{\"seq\":1,\"text\":\"修一下 fetch.ts 的重试逻辑\"},",
            "{\"seq\":2,\"text\":\"同时覆盖 S3 上传\"}]"
        );
        let rewrite = rewrite_third_party_title(&deepseek_harness_req(user)).unwrap();
        assert_rewrite(
            rewrite,
            "修一下 fetch.ts 的重试逻辑\n\n同时覆盖 S3 上传",
            TitleOutput::Plain,
        );
    }

    #[test]
    fn cc_naming忽略计费和身份前缀并抽取session() {
        let user = json!("Write the title.\n<session>\n排查 OAuth 刷新令牌失效\n</session>\nWrite in the predominant language.");
        let rewrite = rewrite_third_party_title(&cc_naming_req(user)).unwrap();
        assert_rewrite(rewrite, "排查 OAuth 刷新令牌失效", TitleOutput::Json);
    }

    #[test]
    fn cc老版本抽取session并要求json回包() {
        let user = json!(
            "<session>\n修复移动端登录按钮\n</session>\nIgnore the language of the examples above."
        );
        let rewrite = rewrite_third_party_title(&req(CC_LEGACY_SYSTEM, &[user], None)).unwrap();
        assert_rewrite(rewrite, "修复移动端登录按钮", TitleOutput::Json);
    }

    #[test]
    fn sdk只要求title字段时抽取description() {
        let rewrite = rewrite_third_party_title(&sdk_req(SDK_USER)).unwrap();
        assert_rewrite(rewrite, "修一下 fetch.ts 的重试逻辑", TitleOutput::Tagged);
    }

    #[test]
    fn zcode标题抽取user原文并要求json回包() {
        let rewrite =
            rewrite_third_party_title(&zcode_req("帮我把登录按钮在移动端的样式修一下")).unwrap();
        assert_rewrite(
            rewrite,
            "帮我把登录按钮在移动端的样式修一下",
            TitleOutput::Json,
        );
    }

    #[test]
    fn chatbox起名抽取反引号内第一段人类消息() {
        let rewrite = rewrite_third_party_title(&chatbox_req(CHATBOX_USER)).unwrap();
        assert_rewrite(rewrite, "修一下 fetch.ts 的重试逻辑", TitleOutput::Plain);
    }

    #[test]
    fn 所有模板带工具都不改写() {
        let cases = [
            req(OPENCODE_SYSTEM, &[json!("<message>hello</message>")], tools()),
            req(
                "You are a title generator",
                &[json!("Generate a title for this conversation:\nhello")],
                tools(),
            ),
            req(
                DEEPSEEK_HARNESS_SYSTEM,
                &[json!("Generate the session title from this JSON array of human messages:\n[{\"seq\":1,\"text\":\"hello\"}]")],
                tools(),
            ),
            cc_naming_req_with_tools(json!("<session>hello</session>"), tools()),
            req(CC_LEGACY_SYSTEM, &[json!("<session>hello</session>")], tools()),
            req(SDK_TAGGED_SYSTEM, &[json!(SDK_USER)], tools()),
            req(ZCODE_SYSTEM, &[json!("hello")], tools()),
            req("", &[json!(CHATBOX_USER)], tools()),
        ];
        for case in cases {
            assert!(rewrite_third_party_title(&case).is_none());
        }
    }

    #[test]
    fn 无法抽取或不匹配输出格式时不改写() {
        assert!(rewrite_third_party_title(&req(
            OPENCODE_SYSTEM,
            &[json!("<message>\n \n</message>")],
            None
        ))
        .is_none());
        assert!(rewrite_third_party_title(&deepseek_harness_req(
            "Generate the session title from this JSON array of human messages:\nnot-json"
        ))
        .is_none());
        assert!(rewrite_third_party_title(&deepseek_harness_req(
            "Generate the session title from this JSON array of human messages:\n[{\"seq\":1}]"
        ))
        .is_none());
        assert!(rewrite_third_party_title(&deepseek_harness_req(
            "Generate the session title from this JSON array of human messages:\n[]"
        ))
        .is_none());
        assert!(rewrite_third_party_title(&cc_naming_req(json!("hello without tags"))).is_none());
        assert!(rewrite_third_party_title(&req(
            CC_LEGACY_SYSTEM,
            &[json!("<session> </session>")],
            None
        ))
        .is_none());
        assert!(rewrite_third_party_title(&sdk_req(
            "Wrap the title in <title> tags. no description"
        ))
        .is_none());

        let multiple = SDK_USER.replace(
            "Wrap the title in <title> tags.",
            "Wrap the title in <title> tags.\nWrap the summary in <summary> tags.",
        );
        assert!(rewrite_third_party_title(&sdk_req(&multiple)).is_none());
        assert!(rewrite_third_party_title(&sdk_req(
            "<description>hello</description> but no output instruction"
        ))
        .is_none());

        let mut wrong_schema = cc_naming_req(json!("<session>hello</session>"));
        wrong_schema.output_config = None;
        assert!(rewrite_third_party_title(&wrong_schema).is_none());

        // ZCode:user 为空不改写。
        assert!(rewrite_third_party_title(&zcode_req("  \n ")).is_none());

        // Chatbox:首尾两行有一处对不上、或不是唯一一条 user,都不改写。
        assert!(
            rewrite_third_party_title(&chatbox_req(&CHATBOX_USER.replace(
                "Based on the chat history, give this conversation a name.",
                "Based on the chat history, give this conversation a title."
            )))
            .is_none()
        );
        assert!(rewrite_third_party_title(&chatbox_req(
            &CHATBOX_USER.replace("The name is:", "The title is:")
        ))
        .is_none());
        assert!(rewrite_third_party_title(&chatbox_req("hello\nThe name is:")).is_none());
        assert!(rewrite_third_party_title(&req(
            "",
            &[json!(CHATBOX_USER), json!("再来一条")],
            None
        ))
        .is_none());
        // Chatbox 判据要求无 system:带别的 system 时这条 user 不按 Chatbox 模板改写。
        assert!(rewrite_third_party_title(&req(
            "You are a helpful assistant.",
            &[json!(CHATBOX_USER)],
            None
        ))
        .is_none());
    }

    #[test]
    fn 普通或其他提示词不改写() {
        assert!(rewrite_third_party_title(&req(
            "You are a helpful assistant.",
            &[json!("<message>hello</message>")],
            None
        ))
        .is_none());
        // Chatbox 的两种辅助请求不是标题请求,不改写。
        assert!(rewrite_third_party_title(&req(
            "Decide whether this first user message should be answered in Agent Mode.",
            &[json!("User message:\nhello")],
            None
        ))
        .is_none());
        assert!(rewrite_third_party_title(&req(
            "You are deciding whether a web search would help answer the user's query.",
            &[json!("hello")],
            None
        ))
        .is_none());
        assert!(rewrite_third_party_title(&req("", &[json!("hello")], None)).is_none());
    }

    #[test]
    fn 标题回包取首行去引号且json转义() {
        let title = r#"Fix "OAuth" \ path"#;
        let raw = format!(" \n  \"{title}\"  \nsecond line");
        assert_eq!(TitleOutput::Plain.render(&raw), title);
        let json = TitleOutput::Json.render(&raw);
        let parsed: Value = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed["title"], title);
        assert_eq!(
            TitleOutput::Tagged.render(&raw),
            format!("<title>{title}</title>")
        );
        // 只有 Plain 不缓冲(OpenCode 已上线,字节不变)。
        assert!(!TitleOutput::Plain.buffers());
        assert!(TitleOutput::Json.buffers());
        assert!(TitleOutput::Tagged.buffers());
        // 纯空白 → 空标题,JSON / 标签仍是合法结构。
        assert_eq!(TitleOutput::Json.render("  \n "), r#"{"title":""}"#);
        assert_eq!(TitleOutput::Tagged.render("  \n "), "<title></title>");
    }
}
