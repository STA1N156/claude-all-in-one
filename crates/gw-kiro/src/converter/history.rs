//! 历史构建、user/assistant 合并、thinking 前缀与结构化输出指令。

use super::{
    ContentBlock, ConversionError, EMPTY_CONTENT_PLACEHOLDER, EMPTY_USER_CONTENT_PLACEHOLDER,
    MEDIA_ONLY_PLACEHOLDER, MessagesRequest,
};
use std::collections::HashMap;
use std::sync::{OnceLock, RwLock};
// 跨子模块调用(经 mod.rs 的 `use <sub>::*` 提升到 converter 根,故走 super::)
use super::{map_tool_name, normalized_client_system, process_message_content};
use crate::kiro_types::conversation::{
    AssistantMessage, HistoryAssistantMessage, HistoryUserMessage, Message, ReasoningContent,
    ReasoningText, UserInputMessageContext, UserMessage,
};
use crate::kiro_types::tool::{ToolResult, ToolUseEntry};

/// 生成 thinking 标签前缀 —— **已随 Kiro 1.0.212 退役,默认不再注入**。
///
/// 2026-07-28 拆包 1.0.212(`extensions/kiro.kiro-agent/dist/extension.js`):
/// `thinking_mode` / `thinking_effort` / `max_thinking_length` **全 app 树零命中**,
/// 真实客户端已改用 `additionalModelRequestFields`(见 `thinking_policy`)。继续发这些
/// 文本标签 = 发一串真客户端不会发的东西,是明确的指纹。
///
/// **服务端目前仍然认旧标签**(同日实测:旧标签 xhigh 出 2651 个 reasoning 帧,比新字段的
/// 1406 还深),但对齐客户端形态优先于那点深度差 —— 长期不同步的封号代价更大。
///
/// 两条恢复路径(任一即开):
/// - `KIRO_LEGACY_THINKING_TAGS=1` —— 只恢复标签(新字段照发,实测两者同发 2052 帧,
///   介于两者之间,不会互相顶掉)。混搭形态,仅作应急。
/// - `KIRO_LEGACY_WIRE=1`(推荐,见 wire_profile)—— 整体回退旧线缆形态:
///   标签恢复 + 结构化字段停发 + UA/端点/其余字段一起回到 0.12.155 时代。
///
/// ⚠️ **关掉它不是无代价的**:当 `KIRO_THINKING_IN_HISTORY0` 同时开着时,标签落在
/// `history[0]` —— 那是缓存前缀的**第一块**。从"有标签"切到"无标签"会让所有在途会话
/// 下一轮从第一个 token 起全部 miss(500k 上下文约 5-6 积分 vs 命中 2-3)。
/// 所以这个切换必须**低峰单独做**,见 [`warn_if_prefix_breaking`]。反向切换
/// (无标签 → 有标签,例如打开 legacy 总开关)同理,也是一次性全量 miss。
pub(super) fn generate_thinking_prefix(
    req: &MessagesRequest,
    wire: super::ConvertWire,
) -> Option<String> {
    // 走 /v1/responses 的号是 1.6.42 形态:思考强度只走结构化 `reasoning` 字段,
    // 真客户端正文里没有这段标签。
    if wire == super::ConvertWire::Responses {
        return None;
    }
    let legacy = crate::wire_profile::legacy_wire();
    if !legacy && !gw_core::env_flag("KIRO_LEGACY_THINKING_TAGS") {
        return None;
    }
    // 旧标签词表只有随 legacy 总开关整体回退时才启用(max→xhigh);
    // 单独开 KIRO_LEGACY_THINKING_TAGS 的混搭形态保持 58b6f27 以来的既有行为(max 原样)。
    build_thinking_prefix(req, legacy)
}

/// 启动/首次转换时对**会击穿缓存前缀的 env 组合**大声告警一次。
///
/// 危险组合:`KIRO_THINKING_IN_HISTORY0` 开着(标签写进 history[0])但
/// 标签生成关着(两个开关都没开)—— 等于把前缀第一块改了。
/// 这个组合在升级时**极容易被无声触发**(镜像换了、env 没跟着改),而后果是
/// 全量会话下一轮缓存未命中,直接体现在积分账单上。宁可日志吵一次。
fn warn_if_prefix_breaking() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        if gw_core::env_flag("KIRO_THINKING_IN_HISTORY0")
            && !gw_core::env_flag("KIRO_LEGACY_THINKING_TAGS")
            && !crate::wire_profile::legacy_wire()
        {
            tracing::warn!(
                "KIRO_THINKING_IN_HISTORY0 已开但 KIRO_LEGACY_THINKING_TAGS 未开：\
                 history[0] 将不再含 thinking 标签，与升级前字节不同 —— \
                 所有在途会话下一轮 prompt 缓存全部 miss。若非低峰刻意切换，\
                 请设置 KIRO_LEGACY_THINKING_TAGS=1 保持前缀不变。"
            );
        }
    });
}

/// 旧标签的**纯**构造(不读 env)。拆出来是为了让回退路径仍可被测试直接覆盖 ——
/// 用 env 开关的测试会与并行用例互相污染。
///
/// `legacy_vocab`:是否启用旧词表(max→xhigh)。只随 `KIRO_LEGACY_WIRE` 总开关开;
/// 单独开 `KIRO_LEGACY_THINKING_TAGS` 的混搭形态传 false,保持既有字节不变。
fn build_thinking_prefix(req: &MessagesRequest, legacy_vocab: bool) -> Option<String> {
    // 非 Anthropic 系(effort 走 `reasoning` 路径的模型,如 kimi-k3)一律不发这段文本标签:
    // 它们只认结构化字段,标签纯属噪声;而 legacy 词表还会把 max 改写成 xhigh,
    // 那个档位根本不在它们的 enum 里。(对抗评审 M1)
    //
    // 判据用 `effort_schema_for` 而**不是** `requires_structured_effort`:后者对
    // opus-5.5 / sonnet-5.5 也是 true,按它判会改掉这两个模型的 history[0] 字节 ——
    // 那是缓存前缀的第一块,改了会让所有在途会话下一轮全量 miss(见本文件头部说明)。
    if matches!(
        super::effort_schema_for(&req.model),
        super::EffortSchema::Reasoning
    ) {
        return None;
    }
    if let Some(t) = &req.thinking {
        if t.thinking_type == "enabled" {
            return Some(format!(
                "<thinking_mode>enabled</thinking_mode><max_thinking_length>{}</max_thinking_length>",
                t.budget_tokens
            ));
        } else if t.thinking_type == "adaptive" {
            // wire 注入唯一出口:把客户端原始 effort 归一到白名单档位,非法值回退 xhigh 并告警,
            // 避免脏 effort 串打到 Kiro 触发 400(见 anthropic_types::normalize_effort)。
            let raw = req.output_config.as_ref().and_then(|c| c.effort.as_deref());
            let (effort, fell_back) = crate::anthropic_types::normalize_effort(raw);
            if fell_back {
                tracing::warn!(
                    requested = ?raw,
                    valid = ?crate::anthropic_types::VALID_EFFORTS,
                    fallback = effort,
                    "非法 thinking effort，已回退默认档位"
                );
            }
            // 旧标签词表没有 `max` —— 它是 1.0.212 才出现在 enum 里的档位,旧客户端
            // 时代(caio 07-28 前)在线缆上只发过 low/medium/high/xhigh,`max` 被当作
            // xhigh 的同义词映射。整体回退旧形态时词表也回到那个时代(结构化字段路径
            // 不受影响,仍发真 max)。
            let effort = if legacy_vocab && effort == "max" {
                tracing::debug!("legacy 文本标签词表无 max,已按旧行为写作 xhigh");
                "xhigh"
            } else {
                effort
            };
            return Some(format!(
                "<thinking_mode>adaptive</thinking_mode><thinking_effort>{}</thinking_effort>",
                effort
            ));
        }
    }
    None
}

/// 检查内容是否已包含thinking标签
pub(super) fn has_thinking_tags(content: &str) -> bool {
    content.contains("<thinking_mode>")
        || content.contains("<max_thinking_length>")
        || content.contains("<thinking_effort>")
}

/// 历史 user 文本里需剥离的「临时提醒块」标签名。
///
/// Claude Code 等客户端把这些块注入 user 轮,再随对话推进**逐轮增删**(把旧轮的提醒删掉)。
/// 原样透传给 Kiro,则同一条历史消息跨轮从"带提醒"变"不带",**内容字节抖动 → 打断 Kiro
/// prefix cache → 该点之后全部命中失效**(与历史 thinking 丢弃同理,见 `convert_assistant_message`;
/// 实测 opus-4-8 因此每请求多烧 ~42% 积分)。默认剥 `system-reminder` / `internal_reminder`
/// (实测真凶);可经 `KIRO_STRIP_HISTORY_TAGS`(逗号分隔)追加更多漂移标签。
fn ephemeral_history_tags() -> &'static [String] {
    static V: OnceLock<Vec<String>> = OnceLock::new();
    V.get_or_init(|| {
        let mut tags = vec![
            "system-reminder".to_string(),
            "internal_reminder".to_string(),
        ];
        if let Ok(extra) = std::env::var("KIRO_STRIP_HISTORY_TAGS") {
            for t in extra.split(',').map(|s| s.trim()).filter(|s| !s.is_empty()) {
                if !tags.iter().any(|x| x == t) {
                    tags.push(t.to_string());
                }
            }
        }
        tags
    })
}

/// 从**历史** user 文本剥离所有临时提醒块,稳定跨轮前缀字节。**纯手写扫描(无 regex 依赖)**,
/// 确定性:同输入恒同输出。只用于历史(`merge_user_messages`),当前轮原样保留(模型仍看得到本轮提醒)。
pub(crate) fn strip_ephemeral_blocks(text: &str) -> String {
    let mut s = text.to_string();
    let mut changed = false;
    for tag in ephemeral_history_tags() {
        let stripped = strip_one_tag(&s, tag);
        if stripped != s {
            changed = true;
            s = stripped;
        }
    }
    // 仅当确有剥离时才 trim:抹平提醒被删后残留的首尾空白(如 `正文\n` → `正文`),使
    // "带提醒"与"不带提醒"两版同一轮逐字节相等。无提醒的历史**原样返回**(零改动,不引入
    // cold-start;它本就跨轮稳定)。
    if changed { s.trim().to_string() } else { s }
}

/// 历史 **tool_result** 内容也剥临时提醒块。实测(线上 log 2099)Claude Code 把
/// `<internal_reminder>` 追加在工具输出后面,落在
/// `toolResults[].content[].text`,且同样逐轮增删 → 前缀抖动打断缓存(主文本之外的第二个真凶)。
/// 就地修改每个 tool_result 的 content 数组里的 `text` 字段。**仅历史**(`merge_user_messages` 调)。
pub(super) fn strip_ephemeral_from_tool_results(results: &mut [ToolResult]) {
    for tr in results.iter_mut() {
        for block in tr.content.iter_mut() {
            if let Some(serde_json::Value::String(t)) = block.get_mut("text") {
                let stripped = strip_ephemeral_blocks(t);
                if stripped != *t {
                    *t = stripped;
                }
            }
        }
    }
}

/// 剥离单个标签的所有 `<tag ...>...</tag>` 块(不嵌套;无闭合则整段保留,绝不破坏正文)。
fn strip_one_tag(text: &str, tag: &str) -> String {
    let open = format!("<{tag}");
    let close = format!("</{tag}>");
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    loop {
        let Some(pos) = rest.find(&open) else {
            out.push_str(rest);
            break;
        };
        // 边界:标签名后必须是 '>' / 空白 / '/',否则是误匹配(如 `<system-reminderX>`),
        // 原样保留到该位置之后再继续找。
        let after = rest[pos + open.len()..].chars().next();
        let boundary_ok = matches!(
            after,
            Some('>') | Some(' ') | Some('\t') | Some('\n') | Some('\r') | Some('/')
        );
        if !boundary_ok {
            let keep = pos + open.len();
            out.push_str(&rest[..keep]);
            rest = &rest[keep..];
            continue;
        }
        // 从开标签处向后找闭合标签;无闭合 → 整段原样保留(宁可不剥,不破坏内容)。
        let Some(close_rel) = rest[pos..].find(&close) else {
            out.push_str(rest);
            break;
        };
        let close_end = pos + close_rel + close.len();
        out.push_str(&rest[..pos]);
        rest = &rest[close_end..];
        // 顺带吃掉块后紧跟的一个换行,避免留下空行(确定性、更干净)。
        if let Some(stripped) = rest.strip_prefix("\r\n") {
            rest = stripped;
        } else if let Some(stripped) = rest.strip_prefix('\n') {
            rest = stripped;
        }
    }
    out
}

/// 块2b:把 thinking 前缀注入**当前轮** user content 前面(不进 system/history)。
///
/// 🟢 借鉴 static_flow `thinking.rs:apply_thinking_prefix_to_current_turn` + 🔵 我方注入模板。
/// 动机:thinking 的 budget/effort 是高波动参数,放进 system 折叠块(history[0])会让
/// 缓存前缀随每轮 thinking 配置抖动 → 毒化 Kiro prefix cache。只注入当前轮则前缀恒定。
/// 我方 conversationId 锚点本就只取 client_system(不含 thinking),与此一致(零锚点抖动)。
///
/// `has_thinking_tags` 守卫:content 已含标签则不重复注入。空 content 直接用前缀。
pub(super) fn apply_thinking_prefix_to_current_turn(
    req: &MessagesRequest,
    content: &mut String,
    wire: super::ConvertWire,
) {
    let Some(prefix) = generate_thinking_prefix(req, wire) else {
        return;
    };
    if has_thinking_tags(content) {
        return;
    }
    *content = if content.is_empty() {
        prefix
    } else {
        format!("{prefix}\n{content}")
    };
}

/// 生成结构化输出指令（当客户端请求 json_schema 输出时）。
///
/// Kiro 上游无原生 response_format 字段，改用 system 指令约束模型只输出
/// 严格符合 schema 的 JSON。强模型（Opus）遵从度高。该指令仅在 thinking
/// 未启用时注入（与 thinking 互斥，已在 handlers 层保证）。
pub(super) fn structured_output_instruction(req: &MessagesRequest) -> Option<String> {
    let schema = req.output_config.as_ref()?.json_schema()?;
    let schema_str = serde_json::to_string(schema).ok()?;
    Some(format!(
        "You must respond with ONLY a single JSON value that strictly conforms to this JSON Schema. \
         Do not include any explanatory text, markdown code fences, or prose before or after the JSON. \
         Output the raw JSON object only.\n\nJSON Schema:\n{}",
        schema_str
    ))
}

// ───────────────────── 历史 thinking 保留轮数(进程级热配置) ─────────────────────

/// 运行期「历史 thinking 保留轮数」。设置面板改 → DB overlay → worker 30s 轮询 →
/// [`crate::KiroProvider::apply_hot_settings`] → [`set_history_thinking_turns`],**无需重启**。
///
/// 与 `anthropic_types` 的 `default_thinking_effort` 同款进程级全局。为什么不用依赖注入:
/// 转换层(`build_history` / `convert_assistant_message`)是一组自由函数,`chat_stream`
/// 与 `render_kiro_payload` 都不持有 provider 句柄,把参数一路穿下去要改到 gw-app 的请求
/// 日志路径。窗口判定需要「距末尾第几段」的位置信息,全局只提供轮数 N,位置由
/// `build_history` 预扫描结算后以 `keep_thinking` 显式传参 —— 转换函数本体保持纯函数。
///
/// 初值读 env `KIRO_HISTORY_THINKING_TURNS`(解析失败按 0 = 全丢,即 v49 以来现状)。
/// `gw_core::config::ThinkingConfig::history_thinking_turns` 的基线默认读的是**同一个
/// env**,所以 worker 首轮设置同步拿到的有效值与这里一致:env 是真正的启动默认,
/// 之后由 DB overlay 热覆盖。
fn runtime_history_thinking_turns() -> &'static RwLock<i64> {
    static G: OnceLock<RwLock<i64>> = OnceLock::new();
    G.get_or_init(|| {
        let from_env = std::env::var("KIRO_HISTORY_THINKING_TURNS")
            .ok()
            .and_then(|s| s.trim().parse::<i64>().ok())
            .unwrap_or(0);
        RwLock::new(from_env)
    })
}

/// 当前生效的保留轮数。锁中毒时回退 0(保守:维持全丢的出厂行为)。
pub(crate) fn history_thinking_turns() -> i64 {
    runtime_history_thinking_turns()
        .read()
        .map(|g| *g)
        .unwrap_or(0)
}

/// 热改保留轮数。任意 i64 都合法(0=全丢/默认;>0=保留倒数最近 N 个 assistant 合并单元;
/// <0=全量保留),无需校验;非法**类型**由调用方(apply_hot_settings)告警拒绝。
pub(crate) fn set_history_thinking_turns(turns: i64) {
    if let Ok(mut g) = runtime_history_thinking_turns().write() {
        *g = turns;
    }
}

/// 统计 assistant **合并单元**(极大连续 assistant 段)个数。
/// 口径必须与 `build_history` 的 user_buffer/assistant_buffer flush 完全一致,
/// 否则「距末尾第几段」会算错,保留窗口落错位置。
pub(super) fn count_assistant_units(messages: &[crate::anthropic_types::Message]) -> i64 {
    let mut n = 0i64;
    let mut prev_assistant = false;
    for m in messages {
        if m.role == "user" {
            // user 才断段(与 build_history 的 assistant_buffer flush 对应)。
            prev_assistant = false;
            continue;
        }
        if m.role != "assistant" {
            // 第三种角色在 build_history 里两个分支都不进 —— 既不 flush 也**不断段**。
            // 这里必须同样跳过且保持 prev_assistant 不变,否则 `[asst, 其它, asst]`
            // 会被数成 2 段而 build_history 只产出 1 段,`from_end` 整体偏移、窗口落错位。
            continue;
        }
        if !prev_assistant {
            n += 1;
        }
        prev_assistant = true;
    }
    n
}

/// 某个合并单元是否落在保留窗口内(纯函数,不读全局,便于单测)。
/// `from_end`:该段距末尾第几段(末段 = 1)。`turns`:保留轮数
/// (0=全丢 —— 任何 from_end ≥ 1 都 > 0;>0=最近 N 段;<0=全保留)。
pub(super) fn keep_thinking_for_unit(turns: i64, from_end: i64) -> bool {
    turns < 0 || from_end <= turns
}

/// 构建历史消息
///
/// # Arguments
/// * `req` - 原始请求，用于读取 `system`、`thinking` 等配置字段
/// * `messages` - **当前轮之前**的历史消息切片(由 convert_request 经
///   `current_user_message_range` 切出,即 `messages[..current_range.start]`)。
///   注意:本切片**不含**当前轮,故下方整段迭代、不再截掉末尾。
/// * `model_id` - 已映射的 Kiro 模型 ID
/// * `promoted_system` - 块1a 三级分流从 messages 数组提升上来的稳定 system 文本,
///   追加到 top-level system 之后一起折叠进 history[0]。
/// * `keep_client_system` - false = 不折进客户端系统提示(认不出的客户端,见 `ClientSystemPolicy`);
///   网关自己的追加文字与结构化输出指令照常。
pub(super) fn build_history(
    req: &MessagesRequest,
    messages: &[crate::anthropic_types::Message],
    model_id: &str,
    promoted_system: &[String],
    keep_client_system: bool,
    tool_name_map: &mut HashMap<String, String>,
    wire: super::ConvertWire,
) -> Result<Vec<Message>, ConversionError> {
    // 保留轮数在此读一次进程级全局,本体拆成显式传参的 build_history_with_turns ——
    // 与 normalize_effort/normalize_effort_with 同款拆分:测试可以直接钉死轮数,
    // 不碰进程级全局(lib 单测同进程并行,改全局会污染其它用例)。
    let thinking_turns = history_thinking_turns();
    let promoted_system: &[String] = if keep_client_system {
        promoted_system
    } else {
        &[]
    };
    build_history_with_turns(
        req,
        messages,
        model_id,
        promoted_system,
        keep_client_system,
        tool_name_map,
        thinking_turns,
        wire,
    )
}

/// [`build_history`] 的显式传参本体。`thinking_turns`:历史 thinking 保留轮数
/// (0=全丢;N>0=保留倒数最近 N 个 assistant 合并单元;<0=全保留)。
#[allow(clippy::too_many_arguments)]
pub(super) fn build_history_with_turns(
    req: &MessagesRequest,
    messages: &[crate::anthropic_types::Message],
    model_id: &str,
    promoted_system: &[String],
    keep_client_system: bool,
    tool_name_map: &mut HashMap<String, String>,
    thinking_turns: i64,
    wire: super::ConvertWire,
) -> Result<Vec<Message>, ConversionError> {
    build_history_inner(
        req,
        messages,
        model_id,
        promoted_system,
        keep_client_system,
        tool_name_map,
        thinking_turns,
        wire,
        None,
    )
    .map(|built| built.history)
}

/// 新模式的历史构建结果。
pub(super) struct AdaptedHistory {
    pub history: Vec<Message>,
    pub client_system_prefix: Option<String>,
}

/// 新模式历史布局上下文（主对话 / 标题 / 子代理）。
pub(super) struct AdaptedHistoryLayout<'a> {
    pub profile: &'a crate::client_adapter::ProfileRender,
    pub client: crate::client_adapter::AdapterClient,
    pub session_title: bool,
    pub subagent: bool,
}

#[allow(clippy::too_many_arguments)]
pub(super) fn build_history_adapted(
    req: &MessagesRequest,
    messages: &[crate::anthropic_types::Message],
    model_id: &str,
    promoted_system: &[String],
    keep_client_system: bool,
    tool_name_map: &mut HashMap<String, String>,
    wire: super::ConvertWire,
    layout: AdaptedHistoryLayout<'_>,
) -> Result<AdaptedHistory, ConversionError> {
    let promoted_system: &[String] = if keep_client_system {
        promoted_system
    } else {
        &[]
    };
    let mut built = build_history_inner(
        req,
        messages,
        model_id,
        promoted_system,
        keep_client_system,
        tool_name_map,
        history_thinking_turns(),
        wire,
        Some(layout),
    )?;
    for assistant in built
        .history
        .iter_mut()
        .filter_map(|message| match message {
            Message::Assistant(assistant) => Some(assistant),
            Message::User(_) => None,
        })
    {
        let message = &mut assistant.assistant_response_message;
        if message.content == super::EMPTY_CONTENT_PLACEHOLDER
            && message
                .tool_uses
                .as_ref()
                .is_some_and(|uses| !uses.is_empty())
        {
            message.content.clear();
        }
    }
    Ok(built)
}

#[allow(clippy::too_many_arguments)]
fn build_history_inner(
    req: &MessagesRequest,
    messages: &[crate::anthropic_types::Message],
    model_id: &str,
    promoted_system: &[String],
    keep_client_system: bool,
    tool_name_map: &mut HashMap<String, String>,
    thinking_turns: i64,
    wire: super::ConvertWire,
    adapted: Option<AdaptedHistoryLayout<'_>>,
) -> Result<AdaptedHistory, ConversionError> {
    let mut history = Vec::new();

    // 结构化输出指令（客户端请求 json_schema 时；与 thinking 互斥）
    // 注意(块2b):thinking 前缀**不再**在此注入 system 折叠块,改为注入当前轮 user content
    // (见 convert_request 调 apply_thinking_prefix_to_current_turn),避免高波动的
    // budget/effort 放进 history[0] 毒化 prefix cache。
    let structured_instruction = structured_output_instruction(req);

    // 1. 处理系统消息
    // 先归一化出客户端系统提示文本（无 system 或空 system 都视为空串）。
    // 注意：deserialize_system 会把 `"system":""` 解析成 Some([""]), 故这里统一用
    // is_empty 判断，避免"空 system 但有结构化指令"时整块被跳过（漏注入）。
    // v55：抽成 normalized_client_system，与 conversationId 身份哈希同口径复用。
    // 块1a:追加三级分流提升上来的稳定 system 文本(SessionStart/身份行),再做 model identity 规范化。
    let mut client_system = if keep_client_system {
        normalized_client_system(req)
    } else {
        String::new()
    };
    for promoted in promoted_system {
        client_system = if client_system.is_empty() {
            promoted.clone()
        } else {
            format!("{}\n{}", client_system, promoted)
        };
    }
    if adapted.is_none() && !client_system.is_empty() {
        client_system = super::normalize::normalize_model_identity(client_system, &req.model);
    }

    let adapted_mode = adapted.is_some();
    let adapted_client = adapted.as_ref().map(|layout| layout.client);
    let mut client_system_prefix = None;
    if let Some(layout) = adapted {
        let mut content = crate::client_adapter::rewrite_client_system_for_client(
            &client_system,
            layout.client,
            layout.profile.drop_system_on_identity_leak,
        );
        if let Some(instruction) = &structured_instruction {
            content = if content.is_empty() {
                instruction.clone()
            } else {
                format!("{content}\n\n{instruction}")
            };
        }
        if !layout.session_title {
            let system_block = if layout.subagent {
                layout.profile.subagent_system_block()
            } else {
                layout.profile.system_block().to_string()
            };
            history.push(Message::User(HistoryUserMessage::new(
                &system_block,
                model_id,
            )));
            history.push(Message::Assistant(HistoryAssistantMessage::new(
                "I will follow these instructions.",
            )));
            client_system_prefix = (!content.trim().is_empty()).then_some(content);
        }
    } else {
        // legacy 的系统消息块保持原有构造顺序与字节。
        let mut system_content = client_system;
        warn_if_prefix_breaking();
        if gw_core::env_flag("KIRO_THINKING_IN_HISTORY0") {
            if let Some(prefix) = generate_thinking_prefix(req, wire) {
                if !has_thinking_tags(&system_content) {
                    system_content = if system_content.is_empty() {
                        prefix
                    } else {
                        format!("{}\n{}", prefix, system_content)
                    };
                }
            }
        }
        if req.tools.as_ref().is_some_and(|t| !t.is_empty()) {
            if let Some(sfx) = super::system_suffix::current().text() {
                system_content = if system_content.is_empty() {
                    sfx.to_string()
                } else {
                    format!("{system_content}\n{sfx}")
                };
            }
        }
        let final_content = match (&structured_instruction, system_content.is_empty()) {
            (Some(instr), true) => instr.clone(),
            (Some(instr), false) => format!("{}\n\n{}", system_content, instr),
            (None, _) => system_content,
        };
        if !final_content.trim().is_empty() {
            let user_msg = HistoryUserMessage::new(final_content, model_id);
            history.push(Message::User(user_msg));

            let assistant_msg = HistoryAssistantMessage::new("I will follow these instructions.");
            history.push(Message::Assistant(assistant_msg));
        }
    }

    // 2. 处理常规消息历史
    // messages 已由调用方切掉当前轮(尾部连续 user),此处整段迭代,不再截尾。
    // 收集并配对消息
    //
    // 历史 thinking 保留窗口:先预扫描合并单元总数,循环里给每段结算
    // 「距末尾第几段」——保留与否**只取决于段序**,与客户端本轮实际给没给 thinking 无关
    // (客户端滚动裁剪给的轮次不稳定,照透会字节抖动打断 prefix cache,v49 根因)。
    let total_assistant_units = count_assistant_units(messages);
    let mut assistant_unit_idx: i64 = 0;
    // 当前累积段的保留标记,段首(assistant_buffer 为空时推入第一条)结算一次。
    let mut keep_unit_thinking = false;
    let mut user_buffer: Vec<&crate::anthropic_types::Message> = Vec::new();
    let mut assistant_buffer: Vec<&crate::anthropic_types::Message> = Vec::new();

    for msg in messages {
        if msg.role == "user" {
            // 先处理累积的 assistant 消息
            if !assistant_buffer.is_empty() {
                let merged = merge_assistant_messages(
                    &assistant_buffer,
                    tool_name_map,
                    keep_unit_thinking,
                    model_id,
                )?;
                history.push(Message::Assistant(merged));
                assistant_buffer.clear();
            }
            user_buffer.push(msg);
        } else if msg.role == "assistant" {
            // 先处理累积的 user 消息
            if !user_buffer.is_empty() {
                let suppress_placeholder = adapted_mode
                    && client_system_prefix.is_some()
                    && !history
                        .iter()
                        .skip(2)
                        .any(|message| matches!(message, Message::User(_)));
                let merged_user = merge_user_messages_with_policy(
                    &user_buffer,
                    model_id,
                    adapted_client,
                    suppress_placeholder,
                )?;
                history.push(Message::User(merged_user));
                user_buffer.clear();
            }
            // 新合并单元的段首:结算本段是否落在保留窗口内。
            // 距末尾第几段 = 总数 - 序号 + 1(末段 = 1);keep = 全保留(<0) || 距末尾 ≤ N。
            if assistant_buffer.is_empty() {
                assistant_unit_idx += 1;
                let from_end = total_assistant_units - assistant_unit_idx + 1;
                keep_unit_thinking = keep_thinking_for_unit(thinking_turns, from_end);
            }
            // 累积 assistant 消息（支持连续多条）
            assistant_buffer.push(msg);
        }
    }

    // 处理末尾累积的 assistant 消息
    if !assistant_buffer.is_empty() {
        let merged = merge_assistant_messages(
            &assistant_buffer,
            tool_name_map,
            keep_unit_thinking,
            model_id,
        )?;
        history.push(Message::Assistant(merged));
    }

    // 处理结尾的孤立 user 消息
    if !user_buffer.is_empty() {
        let suppress_placeholder = adapted_mode
            && client_system_prefix.is_some()
            && !history
                .iter()
                .skip(2)
                .any(|message| matches!(message, Message::User(_)));
        let merged_user = merge_user_messages_with_policy(
            &user_buffer,
            model_id,
            adapted_client,
            suppress_placeholder,
        )?;
        history.push(Message::User(merged_user));

        // 自动配对一个 "OK" 的 assistant 响应
        let auto_assistant = HistoryAssistantMessage::new("OK");
        history.push(Message::Assistant(auto_assistant));
    }

    Ok(AdaptedHistory {
        history,
        client_system_prefix,
    })
}

/// 合并多个 user 消息
#[cfg(test)]
pub(super) fn merge_user_messages(
    messages: &[&crate::anthropic_types::Message],
    model_id: &str,
) -> Result<HistoryUserMessage, ConversionError> {
    merge_user_messages_with_policy(messages, model_id, None, false)
}

fn merge_user_messages_with_policy(
    messages: &[&crate::anthropic_types::Message],
    model_id: &str,
    adapted_client: Option<crate::client_adapter::AdapterClient>,
    suppress_placeholder: bool,
) -> Result<HistoryUserMessage, ConversionError> {
    let mut content_parts = Vec::new();
    let mut all_images = Vec::new();
    let mut all_documents = Vec::new();
    let mut all_tool_results = Vec::new();

    for msg in messages {
        let (text, images, documents, tool_results) = process_message_content(&msg.content)?;
        // 历史专用:剥掉客户端逐轮增删的临时提醒块(system-reminder/internal_reminder),
        // 让历史前缀跨轮字节恒定 → Kiro prefix cache 命中(降积分)。当前轮不经本函数,保留提醒。
        let text = strip_ephemeral_blocks(&text);
        let text = if let Some(client) = adapted_client {
            crate::client_adapter::sanitize_user_reminders_for_client(&text, client)
        } else {
            text
        };
        if !text.trim().is_empty() {
            content_parts.push(text);
        }
        all_images.extend(images);
        all_documents.extend(documents);
        all_tool_results.extend(tool_results);
    }

    let content = content_parts.join("\n");
    // 归一:纯空白文本视同无文本(否则「空白文本+tool_result」会被原样放行,
    // 而纯空白 user content 被 Kiro 确定性 400,2026-08-19 实测)。
    let content = if content.trim().is_empty() {
        String::new()
    } else {
        content
    };
    // 兜底（与当前消息同规则）：带 image/document 无文本必须补引导语（Kiro 400）；
    // 全空补 user 专用占位符(纯空白 user content 会被 Kiro 确定性 400,见
    // EMPTY_USER_CONTENT_PLACEHOLDER)；仅 tool_results（无媒体）保留空文本。
    let content = if !content.is_empty() || suppress_placeholder {
        content
    } else if !all_images.is_empty() || !all_documents.is_empty() {
        tracing::warn!(
            "历史 user 消息带媒体（image/document）但无文本，已补引导语占位以避免 Kiro 400"
        );
        MEDIA_ONLY_PLACEHOLDER.to_string()
    } else if all_tool_results.is_empty() {
        tracing::warn!(
            "历史 user 消息为空（无 text/tool_result/image/document），已用占位符兜底以避免 Kiro 400"
        );
        EMPTY_USER_CONTENT_PLACEHOLDER.to_string()
    } else {
        content
    };
    let mut user_msg = UserMessage::new(&content, model_id);

    if !all_images.is_empty() {
        user_msg = user_msg.with_images(all_images);
    }

    if !all_documents.is_empty() {
        user_msg = user_msg.with_documents(all_documents);
    }

    if !all_tool_results.is_empty() {
        // 历史 tool_result 内容也剥临时提醒(主文本外的第二处漂移源,见上)。
        strip_ephemeral_from_tool_results(&mut all_tool_results);
        let mut ctx = UserInputMessageContext::new();
        ctx = ctx.with_tool_results(all_tool_results);
        user_msg = user_msg.with_context(ctx);
    }

    Ok(HistoryUserMessage {
        user_input_message: user_msg,
    })
}

/// 转换 assistant 消息
///
/// `keep_thinking`:是否把该消息的 thinking 以结构化 `reasoningContent` 形式上传。
/// 由 `build_history` 按「本合并单元距末尾第几段 ≤ 保留轮数」结算后传入 —— 本函数不读
/// 进程级全局,它拿不到位置信息(显式传参的纯函数,与 `normalize_effort`/
/// `normalize_effort_with` 的拆分同理)。
/// `model_id`:当前请求的**上游** Kiro 模型 id(门控与签名归属判定用)。
pub(super) fn convert_assistant_message(
    msg: &crate::anthropic_types::Message,
    tool_name_map: &mut HashMap<String, String>,
    keep_thinking: bool,
    model_id: &str,
) -> Result<HistoryAssistantMessage, ConversionError> {
    // 注意：本函数仅用于**历史** assistant 消息（build_history 调用），不触及当前轮。
    //
    // 历史 thinking 的上行通道(2026-08-19 起):**只有结构化 reasoningContent 一条**。
    // 依据(拆包 kiro.kiro-agent@1.0.212 + 线上探针 + Amazon Q CLI 源码三方互证):
    // - 官方历史上传形态 = assistantResponseMessage.reasoningContent:
    //   {reasoningText:{text,signature}} 或 {redactedContent},且只上传带签名的;
    // - 上游验签(THINKING_SIGNATURE_INVALID),签名本身是推理内容的加密载体
    //   (空 text + 真签名,模型仍能还原推理);
    // - **无原生签名的模型(opus-4.6 / sonnet-4.6 / 4.5 系 / haiku):官方客户端在两个
    //   时代(0.12.155 / 1.0.212)都从不回传 thinking**(bundle 全树 `<thinking>` 零命中,
    //   Q CLI 定义了字段但从不赋值)——这些模型的服务端会话形态就是"历史无思考"。
    //   2026-08-20 用户决策:对齐官方,不回传(嵌入回传是同日循环事故的温床:
    //   嵌进正文 = 推理降格成文体范例,自我放大)。客户端侧 thinking 显示不受影响。
    // 【对抗评审 r2 #6】按 content **数组顺序**取最后一段推理,后来者覆盖前者。
    //
    // 原实现为 thinking / redacted 各留一个槽位,再无条件优先 redacted(引官方 `oe12`)。
    // 但 `oe12` 证明的只是官方 Kiro 客户端如何把**一个回合**的推理压进单个
    // `lastSealedReasoning` 槽位,**不证明它与 Anthropic 的多块消息等价** ——
    // Anthropic 侧一条 assistant 消息里 thinking 与 redacted_thinking 可表示
    // **不同的**推理片段。原策略下 `[redacted R1, thinking T2]` 会上传较早的 R1、
    // 完全忽略较后的 T2。
    //
    // Kiro 只有一个 `reasoningContent` 槽位,精确表示不可能 —— 所以必须**明确选择**
    // 一个有损策略。选"顺序最后一个":离当前轮最近、与官方"后写覆盖"方向一致、
    // 且不依赖类型优先级这个无依据的假设。
    let mut last_reasoning: Option<LastReasoning> = None;
    let mut text_content = String::new();
    let mut tool_uses = Vec::new();

    match &msg.content {
        serde_json::Value::String(s) => {
            text_content = s.clone();
        }
        serde_json::Value::Array(arr) => {
            for item in arr {
                if let Ok(block) = serde_json::from_value::<ContentBlock>(item.clone()) {
                    match block.block_type.as_str() {
                        "thinking" => {
                            // 只要求签名非空:上游忽略 reasoningText.text(空文本+真签名
                            // 仍可回放,2026-08-19 探针 E2 实测),空文本不是丢弃理由。
                            if let (Some(t), Some(sig)) = (block.thinking, block.signature) {
                                if !sig.is_empty() {
                                    last_reasoning = Some(LastReasoning::Signed(t, sig));
                                }
                            }
                        }
                        "redacted_thinking" => {
                            if let Some(d) = block.data {
                                if !d.is_empty() {
                                    last_reasoning = Some(LastReasoning::Redacted(d));
                                }
                            }
                        }
                        "text" => {
                            if let Some(text) = block.text {
                                text_content.push_str(&text);
                            }
                        }
                        "tool_use" => {
                            if let (Some(id), Some(name)) = (block.id, block.name) {
                                let input = block.input.unwrap_or(serde_json::json!({}));
                                let mapped_name = map_tool_name(&name, tool_name_map);
                                tool_uses
                                    .push(ToolUseEntry::new(id, mapped_name).with_input(input));
                            }
                        }
                        _ => {}
                    }
                }
            }
        }
        _ => {}
    }

    // 历史 assistant 内容构建。
    //
    // 保留窗口(`history_thinking_turns` 热配置)语义不变;窗口内由
    // [`build_reasoning_content`] 按官方门控决定挂不挂结构化 reasoningContent
    // (带真签名且模型匹配才挂;挂不上即丢,不做正文嵌入)。
    //
    // ⚠️ 前缀稳定性纪律不变: reasoningContent 的挂/摘同样改变历史字节 ——
    // 窗口语义或签名形态的改动会让在途会话下一轮缓存 miss 一次。
    let reasoning = if keep_thinking {
        build_reasoning_content(last_reasoning.as_ref(), model_id)
    } else {
        None
    };

    let final_content = if !text_content.is_empty() {
        text_content
    } else {
        // text 为空:
        // - 有 tool_use：正常的"纯工具调用"回合，用空格占位（Kiro 要求 content 非空）。
        // - 无 tool_use：彻底空的 assistant 消息，几乎都是上游空响应/断流后被客户端写回
        //   历史的残留。Kiro 对空 content 返回 400 Improperly formed request，且该消息会
        //   一直留在历史里导致整个会话每轮确定性失败。必须兜底为非空并告警。
        if tool_uses.is_empty() && reasoning.is_none() {
            tracing::warn!(
                "历史中检测到空 assistant 消息（无 text/tool_use/reasoning），已用占位符兜底以避免 Kiro 400 毒化会话"
            );
        }
        EMPTY_CONTENT_PLACEHOLDER.to_string()
    };

    let mut assistant = AssistantMessage::new(final_content);
    if !tool_uses.is_empty() {
        assistant = assistant.with_tool_uses(tool_uses);
    }
    if let Some(r) = reasoning {
        assistant = assistant.with_reasoning_content(r);
    }

    Ok(HistoryAssistantMessage {
        assistant_response_message: assistant,
    })
}

/// 历史 assistant 消息里**按 content 顺序的最后一段推理**。
///
/// Kiro 的 `assistantResponseMessage` 只有一个 `reasoningContent` 槽位,而 Anthropic 侧
/// 一条消息可含多个 thinking / redacted_thinking 块(可表示不同片段)→ 必然有损。
/// 本类型把"选哪一段"这个决策显式化:顺序最后一个胜出(见采集处注释)。
enum LastReasoning {
    /// 带非空签名的 `thinking` 块:(text, signature)
    Signed(String, String),
    /// `redacted_thinking` 块的密文 `data`
    Redacted(String),
}

/// 把历史里那一段推理翻译成 Kiro 结构化 `reasoningContent`。
/// 门控与过滤对齐官方客户端(`er5` + `modelSupportsReasoning`):
///
/// 1. 当前请求模型无签名代号(= 无原生签名推理能力) → 不上传;
/// 2. 选中哪一段由调用方按 content 顺序决定(见 [`LastReasoning`]),本函数不再做
///    类型优先级判断 —— 原"redacted 无条件优先"会让 `[redacted, thinking]` 上传较早的
///    那个(对抗评审 r2 #6);
/// 3. 签名**原样透传**(2026-08-19 用户决策:下发链路不改写 f6 代号,检测平台角度不关心)。
///    归属按当前模型的 [`super::SignatureId`] 判定,对不上即丢:
///    - `Codename`:f6 读出的代号必须等于本模型代号 —— 覆盖别的模型签发的(官方:
///      reasoningModelId 不匹配即丢)、历史遗留的改写签名(f6=官方名)、读不出 f6 的;
///    - `Anonymous`(opus-5.5 / sonnet-5.5 的 v4 信封,**本就没有 f6**):信封版本必须相等且确无 f6。
///      带 f6 的(旧信封 / 我方合成)必然不是本模型签发,直接丢。已知局限:两个 5.5 的签名
///      明文头逐字段相同,同会话从 opus-5.5 换到 sonnet-5.5(或反之)会回传对方签发的推理,
///      本地识别不了,交给上游验签(静默丢弃,或 `THINKING_SIGNATURE_INVALID` → 剥 reasoning 重试);
/// 4. 我方合成的假签名(无原生推理模型的下行兜底产物)重推导识别后丢弃 ——
///    上行必过不了验签,发了只会白吃一次 `THINKING_SIGNATURE_INVALID`。
///
/// 5. **`Redacted` 一律不上传**(2026-11-03)。caio 从不向客户端下发 `redacted_thinking`
///    (下行只实现了 text/signature 那一支,见 `redacted_probe`),所以客户端历史里的这种块
///    必然来自别的上游(Anthropic 直连 / 其它中转),对 Kiro 不可能有效。原先设想的「上游验签
///    兜底」并不成立:11-03 线上一个 1103 条消息的会话切到 haiku-5.5 后,带 5 段 redacted 的
///    报文被 Kiro 直接 400 `REQUEST_BODY_INVALID`(不是 `THINKING_SIGNATURE_INVALID`,剥离重试
///    碰不到),连换 3 个号都失败;同一报文只去掉 reasoningContent 即 200。最后一段是 redacted
///    时整条不挂推理(不回退到更早的 thinking:那段不是本轮最后的推理)。
fn build_reasoning_content(
    last: Option<&LastReasoning>,
    model_id: &str,
) -> Option<ReasoningContent> {
    let id = super::signature_id_for(model_id);
    if id == super::SignatureId::Unsigned {
        return None;
    }
    let (text, sig) = match last? {
        // 见上方第 5 条:外来的 redacted 密文对 Kiro 不可能有效,上传只会 400。
        LastReasoning::Redacted(_) => return None,
        LastReasoning::Signed(t, s) => (t, s),
    };
    let envelope = crate::signature::read_envelope(sig)?;
    match (id, envelope.codename.as_deref()) {
        (super::SignatureId::Codename(want), Some(issued)) => {
            // 合成签名识别用 f6 里的签发名逐字重算(合成时的 model 入参就是当时的客户端请求名)。
            // 必须先于代号比对:opus-4-7 的代号恰好等于官方名,合成签名会误过代号检查。
            if crate::signature::is_synthesized_signature(issued, text, sig) || issued != want {
                return None;
            }
        }
        (super::SignatureId::Anonymous { envelope_version }, None) => {
            if envelope.version != Some(envelope_version) {
                return None;
            }
        }
        _ => return None,
    }
    Some(ReasoningContent::ReasoningText {
        reasoning_text: ReasoningText {
            text: text.clone(),
            signature: sig.clone(),
        },
    })
}

/// 合并多个连续的 assistant 消息为一条
/// 用于处理网络不稳定时产生的连续 assistant 消息（Issue #79）
///
/// `keep_thinking`:本合并单元(= 极大连续 assistant 段)是否落在 thinking 保留窗口内,
/// 由 `build_history` 按段序结算后传入,原样透传给每条消息的 [`convert_assistant_message`]
/// —— 同一单元内所有消息同保留同丢弃,保证产出确定性。
/// `model_id`:当前请求的上游 Kiro 模型 id(透传给单消息转换做 reasoning 门控)。
pub(super) fn merge_assistant_messages(
    messages: &[&crate::anthropic_types::Message],
    tool_name_map: &mut HashMap<String, String>,
    keep_thinking: bool,
    model_id: &str,
) -> Result<HistoryAssistantMessage, ConversionError> {
    assert!(!messages.is_empty());
    if messages.len() == 1 {
        return convert_assistant_message(messages[0], tool_name_map, keep_thinking, model_id);
    }

    let mut all_tool_uses: Vec<ToolUseEntry> = Vec::new();
    let mut content_parts: Vec<String> = Vec::new();
    // 合并单元只挂一条 reasoningContent:取**最后一条**非空的(对齐官方封包
    // lastSealedReasoning 的"后写覆盖"语义 —— 越靠后的推理离当前轮越近)。
    let mut reasoning: Option<ReasoningContent> = None;

    for msg in messages {
        let converted = convert_assistant_message(msg, tool_name_map, keep_thinking, model_id)?;
        let am = converted.assistant_response_message;
        if !am.content.trim().is_empty() {
            content_parts.push(am.content);
        }
        if let Some(tus) = am.tool_uses {
            all_tool_uses.extend(tus);
        }
        if am.reasoning_content.is_some() {
            reasoning = am.reasoning_content;
        }
    }

    let content = if content_parts.is_empty() {
        // 合并后无任何文本内容：无论有无 tool_use，content 都不能为空（Kiro 要求非空）。
        if all_tool_uses.is_empty() && reasoning.is_none() {
            tracing::warn!(
                "合并后的 assistant 消息为空（无 text/tool_use/reasoning），疑似上游空响应残留，已用占位符兜底以避免 Kiro 400"
            );
        }
        EMPTY_CONTENT_PLACEHOLDER.to_string()
    } else {
        content_parts.join("\n\n")
    };

    let mut assistant = AssistantMessage::new(content);
    if !all_tool_uses.is_empty() {
        assistant = assistant.with_tool_uses(all_tool_uses);
    }
    if let Some(r) = reasoning {
        assistant = assistant.with_reasoning_content(r);
    }
    Ok(HistoryAssistantMessage {
        assistant_response_message: assistant,
    })
}

#[cfg(test)]
mod strip_tests {
    use super::strip_ephemeral_blocks;

    #[test]
    fn removes_system_and_internal_reminder() {
        let t = "hello\n<system-reminder>\nephemeral context here\n</system-reminder>\nworld";
        assert_eq!(strip_ephemeral_blocks(t), "hello\nworld");
        let t2 = "do it<internal_reminder>!IMPORTANT! rules</internal_reminder>";
        assert_eq!(strip_ephemeral_blocks(t2), "do it");
    }

    #[test]
    fn handles_attributes_on_open_tag() {
        let t = "a<system-reminder foo=\"bar\" x=1>junk</system-reminder>b";
        assert_eq!(strip_ephemeral_blocks(t), "ab");
    }

    #[test]
    fn removes_multiple_blocks() {
        let t =
            "<system-reminder>one</system-reminder>keep<system-reminder>two</system-reminder>end";
        assert_eq!(strip_ephemeral_blocks(t), "keepend");
    }

    #[test]
    fn boundary_does_not_match_similar_tag() {
        // `<system-reminderish>` 不是真标签,必须原样保留。
        let t = "<system-reminderish>not a reminder</system-reminderish>";
        assert_eq!(strip_ephemeral_blocks(t), t);
    }

    #[test]
    fn unclosed_tag_left_intact() {
        // 无闭合 → 宁可不剥,绝不吞掉后文。
        let t = "text <system-reminder> oops no close, rest of message";
        assert_eq!(strip_ephemeral_blocks(t), t);
    }

    #[test]
    fn non_reminder_text_untouched() {
        let t = "再看方兴师兄怎么做的";
        assert_eq!(strip_ephemeral_blocks(t), t);
    }

    #[test]
    fn cache_stability_same_turn_with_and_without_reminder_match() {
        // 复刻线上真凶(conv 1dc6d7de history[28]):同一历史轮,早期快照带 internal_reminder、
        // 后期快照被客户端删掉。剥离后两者必须**逐字节相同** → Kiro prefix cache 才能命中。
        let with_reminder = "再看方兴师兄怎么做的\n<internal_reminder>!IMPORTANT! Recall the workflow rules:\nUnderstand → choose the best path</internal_reminder>";
        let without_reminder = "再看方兴师兄怎么做的";
        assert_eq!(
            strip_ephemeral_blocks(with_reminder),
            strip_ephemeral_blocks(without_reminder),
            "带提醒与不带提醒的同一轮,剥离后必须相同(否则前缀仍抖动)"
        );
    }

    #[test]
    fn is_idempotent() {
        let t = "x<system-reminder>a</system-reminder>y<internal_reminder>b</internal_reminder>z";
        let once = strip_ephemeral_blocks(t);
        assert_eq!(strip_ephemeral_blocks(&once), once, "二次剥离应稳定不变");
        assert_eq!(once, "xyz");
    }

    #[test]
    fn empty_when_only_reminder() {
        assert_eq!(
            strip_ephemeral_blocks("<system-reminder>all of it</system-reminder>"),
            ""
        );
    }

    #[test]
    fn strips_reminder_inside_tool_result_content() {
        // 复刻线上 log 2099:reminder 在 tool_result 的 content[].text 里(主文本之外)。
        use crate::kiro_types::tool::ToolResult;
        let mut trs = vec![ToolResult::success(
            "tu_1",
            "- total 89 lines)\n</content>\n\n<internal_reminder>\n!IMPORTANT! rules\n</internal_reminder>",
        )];
        super::strip_ephemeral_from_tool_results(&mut trs);
        let txt = trs[0].content[0]
            .get("text")
            .and_then(|v| v.as_str())
            .unwrap();
        assert!(
            !txt.contains("internal_reminder"),
            "tool_result 里的提醒必须剥掉: {txt:?}"
        );
        assert_eq!(txt, "- total 89 lines)\n</content>");
    }

    #[test]
    fn tool_result_cache_stability_with_and_without_reminder() {
        use crate::kiro_types::tool::ToolResult;
        let body = "- total 89 lines)\n</content>";
        let mut with = vec![ToolResult::success(
            "tu_1",
            &format!("{body}\n\n<internal_reminder>\nrules\n</internal_reminder>"),
        )];
        let mut without = vec![ToolResult::success("tu_1", body)];
        super::strip_ephemeral_from_tool_results(&mut with);
        super::strip_ephemeral_from_tool_results(&mut without);
        let a = with[0].content[0]
            .get("text")
            .and_then(|v| v.as_str())
            .unwrap();
        let b = without[0].content[0]
            .get("text")
            .and_then(|v| v.as_str())
            .unwrap();
        assert_eq!(
            a, b,
            "带提醒/不带提醒的同一 tool_result,剥离后必须逐字节相同"
        );
    }
}

#[cfg(test)]
mod thinking_prefix_tests {
    // 测回退路径的**纯**构造:generate_thinking_prefix 需 env 开关,并行用例下会互相污染。
    use super::build_thinking_prefix;
    use crate::anthropic_types::{MessagesRequest, OutputConfig, Thinking};

    /// 混搭形态(只开 KIRO_LEGACY_THINKING_TAGS):保持既有字节,max 原样。
    fn generate_thinking_prefix(req: &MessagesRequest) -> Option<String> {
        build_thinking_prefix(req, false)
    }

    /// 整体 legacy 形态(KIRO_LEGACY_WIRE):旧词表,max→xhigh。
    fn generate_thinking_prefix_legacy(req: &MessagesRequest) -> Option<String> {
        build_thinking_prefix(req, true)
    }

    #[test]
    fn responses_wire_suppresses_legacy_thinking_tags() {
        // 不碰 env:报文形态判断排在 legacy 开关之前,Responses 形态无论开关如何都不出标签。
        let req = adaptive_req(Some("high"));
        let wire = crate::converter::ConvertWire::Responses;
        assert_eq!(super::generate_thinking_prefix(&req, wire), None);
        let mut content = "hello".to_string();
        super::apply_thinking_prefix_to_current_turn(&req, &mut content, wire);
        assert_eq!(content, "hello");
    }

    fn adaptive_req(effort: Option<&str>) -> MessagesRequest {
        MessagesRequest {
            model: "claude-opus-4-8".to_string(),
            max_tokens: 1024,
            messages: vec![],
            stream: false,
            system: None,
            tools: None,
            tool_choice: None,
            thinking: Some(Thinking {
                thinking_type: "adaptive".to_string(),
                display: None,
                budget_tokens: 20000,
            }),
            output_config: Some(OutputConfig {
                effort: effort.map(|s| s.to_string()),
                format: None,
            }),
            metadata: None,
            context_management: None,
        }
    }

    fn req_for(model: &str) -> MessagesRequest {
        let mut r = adaptive_req(Some("max"));
        r.model = model.to_string();
        r
    }

    /// **对抗评审 M1**:生产 worker0 跑的是 `KIRO_LEGACY_WIRE=1` +
    /// `KIRO_THINKING_IN_HISTORY0=1`(已 `docker inspect` 确认),于是这段 Anthropic 文本标签
    /// 会被写进 history[0]。kimi-k3 只认 `reasoning.effort` 结构化字段,收到
    /// `<thinking_mode>/<thinking_effort>` 纯属噪声;更糟的是 legacy 词表把 max 改写成
    /// **xhigh**,而 xhigh 根本不在 kimi 的 enum 里。非 Anthropic 系一律不发这段。
    #[test]
    fn reasoning_schema_models_get_no_anthropic_text_tags() {
        assert_eq!(generate_thinking_prefix(&req_for("kimi-k3")), None);
        assert_eq!(generate_thinking_prefix_legacy(&req_for("kimi-k3")), None);
        assert_eq!(
            generate_thinking_prefix_legacy(&req_for("kimi-k3-thinking")),
            None
        );
    }

    /// 与上一条配对:claude 的字节**一个都不能变**。history[0] 是缓存前缀的第一块,
    /// 改了会让所有在途会话下一轮从第一个 token 起全部 miss。
    #[test]
    fn anthropic_models_keep_their_text_tags_byte_for_byte() {
        for m in crate::converter::KIRO_MODELS {
            if m.advertised_id == "kimi-k3" {
                continue;
            }
            assert_eq!(
                generate_thinking_prefix_legacy(&req_for(m.advertised_id)),
                Some("<thinking_mode>adaptive</thinking_mode><thinking_effort>xhigh</thinking_effort>".to_string()),
                "{} 的 legacy 文本标签字节变了",
                m.advertised_id
            );
            assert_eq!(
                generate_thinking_prefix(&req_for(m.advertised_id)),
                Some(
                    "<thinking_mode>adaptive</thinking_mode><thinking_effort>max</thinking_effort>"
                        .to_string()
                ),
                "{} 的混搭形态字节变了",
                m.advertised_id
            );
        }
    }

    #[test]
    fn valid_effort_passes_through_to_wire() {
        let p = generate_thinking_prefix(&adaptive_req(Some("low"))).unwrap();
        assert!(
            p.contains("<thinking_effort>low</thinking_effort>"),
            "实际={p}"
        );
    }

    #[test]
    fn illegal_effort_falls_back_to_default_on_wire() {
        // 脏 effort 串不得透传到 Kiro,统一回退策略默认档(防 400)。
        let p = generate_thinking_prefix(&adaptive_req(Some("ultra-mega"))).unwrap();
        let want = format!(
            "<thinking_effort>{}</thinking_effort>",
            crate::anthropic_types::DEFAULT_EFFORT
        );
        assert!(p.contains(&want), "实际={p}");
        assert!(
            !p.contains("ultra-mega"),
            "非法 effort 不应出现在 wire 上:{p}"
        );
    }

    #[test]
    fn absent_effort_defaults_to_policy_default() {
        let p = generate_thinking_prefix(&adaptive_req(None)).unwrap();
        let want = format!(
            "<thinking_effort>{}</thinking_effort>",
            crate::anthropic_types::DEFAULT_EFFORT
        );
        assert!(p.contains(&want), "实际={p}");
    }

    #[test]
    fn max_is_written_as_xhigh_in_legacy_tag_vocabulary() {
        // 旧文本标签词表没有 max(1.0.212 才进 enum):整体 legacy 形态把 max 写回 xhigh,
        // 与 07-28 前生产实际发出的字节一致。结构化字段路径不受影响(thinking_policy 有对应用例)。
        let p = generate_thinking_prefix_legacy(&adaptive_req(Some("max"))).unwrap();
        assert!(
            p.contains("<thinking_effort>xhigh</thinking_effort>"),
            "实际={p}"
        );
        assert!(!p.contains("max"), "max 不该出现在旧标签里:{p}");
    }

    #[test]
    fn max_passes_through_in_mixed_mode() {
        // 只开 KIRO_LEGACY_THINKING_TAGS 的混搭形态:保持 58b6f27 以来的既有行为,
        // max 原样进标签 —— 总开关关掉时任何路径都不许有字节变化。
        let p = generate_thinking_prefix(&adaptive_req(Some("max"))).unwrap();
        assert!(
            p.contains("<thinking_effort>max</thinking_effort>"),
            "实际={p}"
        );
    }
}
