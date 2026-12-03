//! SSE 用量帧与 token 估算(客户账单用的用量兜底)。
//!
//! 2026-11-10 由 chat.rs 拆出(只搬不改行为)。

use super::*;

/// `message_start` 事件。抽出来是因为三条路径都要发它(思考先到 / 正文先到 /
/// 纯工具调用),而漏发会让后面的块没有依附。
pub(super) fn message_start(msg_id: &str, model: &str) -> SseEvent {
    message_start_pub(msg_id, model)
}

/// `pub(crate)`:历史上 CLI 驱动(clidrv,2026-11-10 已删除)也复用它。
pub(crate) fn message_start_pub(msg_id: &str, model: &str) -> SseEvent {
    SseEvent::new(
        "message_start",
        json!({
            "type": "message_start",
            "message": {
                "id": msg_id, "type": "message", "role": "assistant",
                "model": model, "content": [],
                "stop_reason": null, "stop_sequence": null,
                "usage": {"input_tokens": 0, "output_tokens": 0}
            }
        }),
    )
}

/// 收尾帧(`message_delta`)的 usage JSON。
///
/// **线上口径 = Anthropic 规范**(与 gw-kiro `usage.rs::build_usage_json` 一致):
/// `input_tokens` 只算**未命中缓存的新增部分**,缓存读取单列。上游给的
/// input 是含缓存命中的总上下文,直接透传的话,按 Anthropic 语义解读的下游
/// (Claude Code 的用量显示、new-api 的客户计费)会把缓存部分重复计费。
///
/// 缓存写分两种情形(由调用方按**用量来源**传 `estimated`,不按数字是否为零猜 ——
/// 上游用量帧明说缓存写为 0 时不能当估算):
/// - **用量来自上游用量帧**(`estimated = false`):只认上游给的缓存写,剩下的是普通输入。
/// - **用量是估算的**(`estimated = true`:CLI 形态没有用量帧,或用量帧全零不可信;
///   缓存读来自 [`crate::cache_sim`] 模拟):
///   没命中的部分**全部按 5 分钟档缓存写**上报,`input_tokens` = 0。依据是 Cursor
///   真实账单:2026-11-10 14:46~14:55 全部号读 86.9%、写 10%、普通输入只有个位数
///   token —— Cursor 把缓存断点放在末尾,没命中的部分都会被写进缓存,Anthropic 按
///   输入价 1.25 倍收。以前把这部分当普通输入(1 倍)报,客户少付;new-api 读
///   `message_delta` 里的缓存写(大于 0 才覆盖),`input_tokens` 为 0 时保留
///   `message_start` 的值(也是 0),不会改用本地估算。
///
/// ⚠️ 这只是**给客户端的线上口径**;`StreamItem::Usage` 的入库口径不变
/// (仍是总上下文、缓存写列不填,计价方自己相减,见 `gw_core::pricing` 模块文档),
/// 所以 caio 后台成本统计不会把这部分重复计算。
pub(super) fn delta_usage_json(usage: &ChatUsage, output_tokens: u64, estimated: bool) -> Value {
    delta_usage_json_impl(usage, output_tokens, estimated)
}

pub(super) fn delta_usage_json_impl(usage: &ChatUsage, output_tokens: u64, estimated: bool) -> Value {
    let cache_read = usage.cache_read_tokens.min(usage.input_tokens);
    // 估算时没命中的部分全是缓存写;上游自报时只认上游给的缓存写(见函数文档)。
    let cache_creation = if estimated {
        usage.input_tokens - cache_read
    } else {
        usage.cache_creation_tokens.min(usage.input_tokens - cache_read)
    };
    let uncached_input = usage.input_tokens - cache_read - cache_creation;
    let mut m = serde_json::Map::new();
    m.insert("input_tokens".into(), json!(uncached_input));
    m.insert("output_tokens".into(), json!(output_tokens));
    if cache_read > 0 {
        m.insert("cache_read_input_tokens".into(), json!(cache_read));
    }
    if cache_creation > 0 {
        m.insert("cache_creation_input_tokens".into(), json!(cache_creation));
        if estimated {
            // 估算时明确是 5 分钟档(Anthropic 官方格式),不让下游按自己的默认去猜。
            m.insert(
                "cache_creation".into(),
                json!({"ephemeral_5m_input_tokens": cache_creation, "ephemeral_1h_input_tokens": 0}),
            );
        }
    }
    Value::Object(m)
}

// ── 报给客户端的上下文放大(热设置 `cursor_context_report_mult`)────────────────
//
// 2026-11-11 生产:估算口径(ASCII 4 字符/token、图片不计)只有 Cursor 账单真实上下文的约一半
// (按请求开始时间对齐 48 对,真实/估算中位 1.9、p10 1.15)。Claude Code 按回包用量判断何时
// 自动压缩,于是会话涨到 1000~2000 条消息也不压;Cursor 侧超过 1M 就服务端总结,下一轮接不上
// 挂起的流就整段重铺、再总结,模型每轮只看到摘要,表现为反复「先修那 3 个测试…」。
// 把报给客户端的总上下文按倍数放大,让客户端在 Cursor 上限之前自己压缩。

static CONTEXT_REPORT_MULT_BITS: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(gw_core::config::CURSOR_CONTEXT_REPORT_MULT_DEFAULT.to_bits());

/// 当前生效的上下文放大倍数(1~4)。
pub(crate) fn context_report_mult() -> f64 {
    f64::from_bits(CONTEXT_REPORT_MULT_BITS.load(std::sync::atomic::Ordering::Relaxed))
}

/// 热调放大倍数;非法值(非有限数、不在 1~4)拒绝并保留当前值。
pub(crate) fn set_context_report_mult(v: f64) -> Result<(), String> {
    gw_core::config::validate_cursor_context_report_mult(v)?;
    let old = CONTEXT_REPORT_MULT_BITS.swap(v.to_bits(), std::sync::atomic::Ordering::Relaxed);
    if old != v.to_bits() {
        tracing::info!(mult = v, "cursor 报给客户端的上下文放大倍数已更新");
    }
    Ok(())
}

/// 报给客户端的用量:**估算口径**时把总上下文放大到 `mult` 倍,多出来的部分记成缓存读取。
///
/// - 只放大估算值。上游自报的用量是真实数,原样报。
/// - 多出来的记成缓存读取,不记普通输入或缓存写:客户端算上下文是三项相加,放在哪一项都能
///   触发压缩,缓存读取单价最低(约输入价 1/10),对客户账单影响最小;而且 Cursor 真实账单里
///   上下文本来就绝大部分是缓存读取。
/// - 只改给客户端的线上口径;入库的 `StreamItem::Usage` 用原值,caio 后台统计不变。
pub(super) fn client_view_usage(usage: &ChatUsage, estimated: bool, mult: f64) -> ChatUsage {
    if !estimated || !mult.is_finite() || mult <= 1.0 || usage.input_tokens == 0 {
        return usage.clone();
    }
    let extra = (usage.input_tokens as f64 * (mult - 1.0)).round() as u64;
    ChatUsage {
        input_tokens: usage.input_tokens + extra,
        cache_read_tokens: usage.cache_read_tokens.min(usage.input_tokens) + extra,
        ..usage.clone()
    }
}

/// 估算用量时,没命中的部分要不要报成缓存写:只有 **Claude 系**(Anthropic 对缓存写按
/// 输入价 1.25 倍收)。grok / gpt / composer 等经 Cursor 的其它模型没有缓存写加价,
/// 照旧按普通输入报(审查意见:否则这些模型的客户被按缓存写价多收)。
pub(super) fn model_has_cache_write_surcharge(model: &str) -> bool {
    model.trim().to_ascii_lowercase().starts_with("claude")
}

/// 文本的粗略 token 估算(计费兜底口径)。
///
/// ASCII ≈ 4 字符/token;非 ASCII 按 1 字符/token 的保守值 —— 中文实测多在
/// 1~1.5 字符/token,emoji/组合字符甚至超过 1 token/字符。这是计费代码,
/// 估不准就宁多勿少(低估 = 运营方贴钱)。
pub(crate) fn est_text_tokens(text: &str) -> u64 {
    let mut ascii = 0u64;
    let mut other = 0u64;
    for c in text.chars() {
        if c.is_ascii() {
            ascii += 1;
        } else {
            other += 1;
        }
    }
    ascii.div_ceil(4) + other
}

/// 按字数估 token(与 [`est_text_tokens`] 同口径:ASCII 4 字符/token,非 ASCII 1 字符/token)。
pub(super) fn est_char_tokens(chars: usize, nonascii: usize) -> u64 {
    (chars.saturating_sub(nonascii) as u64).div_ceil(4) + nonascii as u64
}

/// 一段流里「模型生成了多少」的计量:思考摘要字数 + 上游 `1.8 token_delta` 累计。
///
/// ## 为什么思考要单独计
/// 2026-11-10 对账(20:37~21:17 三个最忙的号):CLI 形态没有 `1.14` 用量帧,报给客户端的
/// 输出只数正文和工具参数,只有 Cursor 账单的 1/23~1/42;回包里看得见的思考摘要
/// (同窗口 opus 约 6.1 万 token)一个字没计。思考是模型产出,**不论透不透传都计入**
/// (没请求 thinking 时只是不下发,上游照样按它收费)。
///
/// ## 摘要不是全量
/// Claude 给 Cursor 的思考是**摘要**,完整思考的 token 数我们拿不到。先只计摘要上线
/// (cursor-outthink-20261110),再按账单标定出每个模型的系数,计费时摘要 × 系数
/// (热设置 `cursor_thinking_mult`,见 [`default_thinking_mult`])。
///
/// ## `1.8 token_delta` 为什么只累计不计费
/// 它是上游自报「本帧新生成的 token 数」,内建工具拼参数(参数不下发)时也在发,可能就是
/// 账单输出的同口径计数。但还没和账单逐会话对上过,先只进日志(`cursor Run:输出计量`),
/// 对账确认后再决定用不用。
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(super) struct GenTally {
    pub thinking_chars: usize,
    pub thinking_nonascii: usize,
    /// `1.8.1` 之和(只认 > 0 的帧)。
    pub token_delta_sum: u64,
    pub token_delta_frames: u32,
}

impl GenTally {
    /// 每帧调一次:`thinking` 是本帧思考增量(可空),`token_delta` 是 [`run::status_code`]。
    pub(super) fn observe(&mut self, thinking: &str, token_delta: Option<u64>) {
        if !thinking.is_empty() {
            self.thinking_chars += thinking.chars().count();
            self.thinking_nonascii += thinking.chars().filter(|c| !c.is_ascii()).count();
        }
        if let Some(n) = token_delta.filter(|n| *n > 0) {
            self.token_delta_sum += n;
            self.token_delta_frames += 1;
        }
    }

    pub(super) fn thinking_tokens(&self) -> u64 {
        est_char_tokens(self.thinking_chars, self.thinking_nonascii)
    }
}

/// 思考系数的内置默认(热设置 `cursor_thinking_mult` 为空时用它):fable 系 2.67、其余 Claude 4。
///
/// 来历:Claude 给 Cursor 的思考是摘要,完整思考 token 数拿不到。2026-11-10 21:33 起约 15 分钟,
/// 按 conversationId 把 Cursor 计费明细和「cursor Run:输出计量」日志逐会话对上 56 个,
/// 系数 = (账单输出 − 正文与工具参数) ÷ 思考摘要,按模型加权:fable 4.4、opus 6.0、
/// haiku 6.0、sonnet 13.8(只有 5 个会话);单会话从 1 到 60 都有,只能保证合计。
/// 先按 fable 4、其余 6 上线(21:44),用户觉得偏高,定为乘 2/3:fable 2.67、其余 Claude 4
/// (按标定数据,报出约为账单的三分之二)。
/// 非 Claude(gpt / grok / composer 等)没有标定数据,不命中任何规则 = 1 倍。
pub(crate) fn default_thinking_mult() -> Vec<gw_core::config::ThinkingMultRule> {
    use gw_core::config::ThinkingMultRule;
    vec![
        ThinkingMultRule { model: "fable".into(), mult: 2.67 },
        ThinkingMultRule { model: "claude".into(), mult: 4.0 },
    ]
}

static THINKING_MULT: std::sync::LazyLock<std::sync::RwLock<Vec<gw_core::config::ThinkingMultRule>>> =
    std::sync::LazyLock::new(|| std::sync::RwLock::new(default_thinking_mult()));

/// 热应用 `cursor_thinking_mult`(provider 的 `apply_hot_settings` 调用)。
/// 空表 = 回内置默认;校验不过返回错误、保留上一份有效值。
pub(crate) fn set_thinking_mult(rules: &[gw_core::config::ThinkingMultRule]) -> Result<(), String> {
    gw_core::config::validate_cursor_thinking_mult(rules)?;
    let next = if rules.is_empty() { default_thinking_mult() } else { rules.to_vec() };
    let mut g = THINKING_MULT.write().unwrap_or_else(|e| e.into_inner());
    if *g != next {
        tracing::info!(rules = ?next, "cursor 思考系数已更新");
        *g = next;
    }
    Ok(())
}

/// 当前生效的思考系数规则(回显到 /health 用)。
pub(crate) fn thinking_mult_rules() -> Vec<gw_core::config::ThinkingMultRule> {
    THINKING_MULT.read().unwrap_or_else(|e| e.into_inner()).clone()
}

/// 按规则表取倍数:模型名(小写)包含规则关键字(小写)即命中,第一条命中的生效,都不命中 = 1。
pub(super) fn thinking_multiplier_with(model: &str, rules: &[gw_core::config::ThinkingMultRule]) -> f64 {
    let m = model.trim().to_ascii_lowercase();
    rules
        .iter()
        .find(|r| m.contains(&r.model.trim().to_ascii_lowercase()))
        .map(|r| r.mult)
        .unwrap_or(1.0)
}

/// 当前生效规则下这个模型的思考倍数。
pub(super) fn thinking_multiplier(model: &str) -> f64 {
    thinking_multiplier_with(model, &THINKING_MULT.read().unwrap_or_else(|e| e.into_inner()))
}

/// 没有上游输出数时的自估输出:正文 + 思考摘要 × 思考系数(四舍五入)+ 工具参数(并行调用逐个合计)。
/// `1.8` 生成计数不进这里(见 [`GenTally`])。系数由调用方按模型取([`thinking_multiplier`]),
/// 这样本函数是纯函数,测试不碰进程全局。
pub(super) fn estimate_output_tokens(
    text_chars: usize,
    text_nonascii: usize,
    gen: &GenTally,
    tool_calls: &[run::ToolCall],
    thinking_mult: f64,
) -> u64 {
    est_char_tokens(text_chars, text_nonascii)
        + (gen.thinking_tokens() as f64 * thinking_mult).round() as u64
        + tool_calls.iter().map(tool_call_tokens).sum::<u64>()
}

/// 上游没给 `1.14` 用量时的回退估算(典型场景:**外部 tool_use 收口**)。
///
/// 反代是一问一答:认出外部工具就 `break` 并把 `tool_use` 交给调用方,不会在同
/// 一条 BiDi 流里等服务端再吐用量(协议文档也写了 tool_use 轮通常不带 `1.14`)。
/// 旧回退只估 `output = chars/4`,于是 new-api / 面板看到 **输入=0、缓存=0**,
/// 只有输出 —— 生产上 fable 近两小时 39/40 条成功请求都是这个形态。
///
/// 本函数**只估 input/output,不估缓存**:cache_read 一律由 [`crate::cache_sim`]
/// 在收尾处统一给(按会话指纹的真实前缀命中模拟,与 kiro 同口径)。早先这里用
/// 「input − 本轮新增」的一次性启发式估缓存,但生产上 `fold_history` 把多轮折成
/// 单条 Turn,`turns.len() > 1` 恒不成立,那段代码实际是死的;而且新会话首轮
/// 粘贴长历史会被它误判成命中。模拟器两条都不沾。
pub(super) fn estimate_usage_fallback(
    system: &str,
    turns: &[run::Turn],
    tools: &[run::ToolDef],
    output_chars: usize,
) -> ChatUsage {
    let input_tokens = est_text_tokens(system)
        + turns.iter().map(|t| est_text_tokens(&t.text)).sum::<u64>()
        + tools
            .iter()
            .map(|t| {
                est_text_tokens(&t.name)
                    + est_text_tokens(&t.description)
                    + est_text_tokens(&t.schema)
            })
            .sum::<u64>();
    let output_tokens = (output_chars as u64).div_ceil(4);

    ChatUsage {
        input_tokens,
        output_tokens,
        // 缓存归模拟器管,这里恒 0(见函数级注释)。
        cache_read_tokens: 0,
        ..Default::default()
    }
}

/// 客户账单用的输入估算:客户端完整上下文(`raw_turns`)与实际上传形态(`turns`)两份取大。
///
/// - 自造历史 / 续轮描述符 / 挂流续跑:`turns` 只剩本轮或最后一条,以完整上下文为准;
/// - 带 PDF 的折叠请求:文字层只拼进 `turns`,以上传形态为准。
pub(super) fn billing_estimate(
    system: &str,
    raw_turns: &[run::Turn],
    turns: &[run::Turn],
    tools: &[run::ToolDef],
) -> ChatUsage {
    let full = estimate_usage_fallback(system, raw_turns, tools, 0);
    let sent = estimate_usage_fallback(system, turns, tools, 0);
    if sent.input_tokens > full.input_tokens {
        sent
    } else {
        full
    }
}

/// 工具调用的「出字量」估算:工具名 + 整个参数对象的 JSON 序列化(token 粗估)。
///
/// tool_use 轮的产出大头就是参数 JSON(纯工具调用轮正文可以是零)——只数正文
/// delta 会得到 output≈0,把工具参数漏出账单。整对象一次序列化,引号/逗号/
///  braces 等结构字符也算进估算(短 key 多时占比不小)。
pub(super) fn tool_call_tokens(tc: &run::ToolCall) -> u64 {
    let args: serde_json::Map<String, Value> = tc.args.iter().cloned().collect();
    let args_tokens = serde_json::to_string(&Value::Object(args))
        .map(|s| est_text_tokens(&s))
        .unwrap_or(0);
    est_text_tokens(&tc.name) + args_tokens
}

/// 把上游 `1.14` 三元组收成 [`ChatUsage`]。
///
/// 上游自报的缓存命中是**真实**命中,`cache_read` 与 `real_cache_read` 同值 ——
/// 漏填 `real_cache_read` 会让面板「真实缓存」列永远是 0。注意 cursor 现在是
/// 双轨口径(与 kiro 同构):收尾处若上游 cached=0,`cache_read` 会被
/// [`crate::cache_sim`] 的模拟值顶替(客户计费列),而 `real_cache_read`
/// 永远只认这里填的上游自报值(对账列)。
pub(super) fn usage_from_upstream(u: crate::run::WireUsage) -> ChatUsage {
    ChatUsage {
        input_tokens: u.input,
        output_tokens: u.output,
        cache_read_tokens: u.cache_read,
        real_cache_read_tokens: u.cache_read,
        // 缓存**写入**(线缆 `1.14.4`)。2026-08-18 取证前这一列全平台恒 0 ——
        // 它对应 Anthropic 的 `cache_creation_input_tokens`,是总输入的一部分。
        cache_creation_tokens: u.cache_write,
        ..Default::default()
    }
}
