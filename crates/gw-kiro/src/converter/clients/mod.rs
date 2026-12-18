//! 按客户端翻译(责任链):先认出是哪家客户端,再按它的习惯把消息整理好,交给通用转换器。
//!
//! # 为什么要分客户端
//!
//! 各家客户端拼 Anthropic 报文的习惯不一样:pi 把系统提示放在 `role=developer`、首条 user
//! 写 `...` 占位;Grok Build 和 pi 都把纯工具回合的正文写成 `...`。以前这些都是在通用转换器
//! 里按内容特征零散加的判断,哪条规则属于谁只能靠注释猜 —— 10-29 发现 pi 的系统提示被静默
//! 丢了很久,就是因为代码里没有「这是哪个客户端」的概念。
//!
//! # 链怎么走
//!
//! 识别(责任链)在 `gw_core::clients`,两条线共用;这里按认出来的客户端挑 Kiro 的整理步骤。
//! 认不出来的是 `ClientKind::Fallback`。
//! **兜底 = 今天线上的整套处理,逐字节不变**:现有规则本身带判据(只认 CC 原句之类),对别家
//! 请求不生效,留着没有坏处;某个 CC 请求万一没被认出来,兜底照样处理对。只有被认出来、并且
//! 配了专用步骤的客户端,输出才会变。
//!
//! # 第二个维度:协议来源(2026-12-10)
//!
//! 「客户端是谁」之外还有「报文是怎么来的」:DOG / yapi(new-api 系)会把客户端的 OpenAI
//! Chat Completions / Responses 请求**自己转成** Anthropic 再发过来(Kiro worker 只接
//! Anthropic,见 worker startup 的 OpenAI 入口说明),而且不加任何标记。转换会留下固定痕迹:
//! 空 content 的 assistant 被填成字面量 `...`,工具回合就成了「`...` 文本 + tool_use」。
//! 以前以为这是 pi / Grok Build 的习惯,其实多半是转换器塞的,OpenCode、自研 agent 等经转换
//! 过来的请求一直没清理。
//!
//! 12-10 实测这个占位会招来上游内容分类器拒答(CONTENT_FILTERED):3 条被拒的转换请求在低积分
//! 号上重放,原样 3/3 被拒,只删 `...` 9/9 通过,只关 thinking 仍被拒。近 7 天 Claude 拒答里
//! 转换请求占 76%,而它只占流量的约 16%。所以按协议来源再走一层:认出是转换来的,不管是哪家
//! 客户端都删掉工具回合里的 `...`。认不出转换痕迹的请求不受影响,逐字节照旧。
//!
//! # 不动的东西
//!
//! conversationId / 调度亲和在翻译之前就用原始 messages 算好了,翻译只改发往上游的那份消息,
//! 会话不会因为翻译换 ID、换号。

use crate::anthropic_types::{Message, MessagesRequest};
use gw_core::clients::{recognize, ClientSignals};

pub(super) mod steps;

pub use gw_core::clients::ClientKind;

/// 报文的协议来源(与「客户端是谁」是两个维度,见模块文档)。
///
/// ⚠️ 这是**按报文痕迹推断**的,不是协议确证:caio 收不到原始协议。原生客户端某一轮模型恰好
/// 说了 `...` 又调了工具,也会被认成转换来的(删掉那个 `...` 无害)。按它分口径做统计时要记得
/// 这一点;将来 DOG / yapi 若在转换时加头,应改成按头认。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WireOrigin {
    /// 客户端原生发的 Anthropic Messages(或认不出转换痕迹)。
    Native,
    /// 看起来是下游 new-api 系网关(DOG / yapi)从 OpenAI Chat Completions / Responses 转过来的。
    OpenAiConverted,
}

impl WireOrigin {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Native => "native",
            Self::OpenAiConverted => "openai_converted",
        }
    }
}

/// 翻译结果:整理后的消息 + 提升进 history[0] 的系统文本。
pub(super) struct Translation {
    pub kind: ClientKind,
    pub origin: WireOrigin,
    /// `None` = 原样用调用方的 messages(常见情形零拷贝)。
    pub messages: Option<Vec<Message>>,
    pub promoted_system: Vec<String>,
}

impl Translation {
    /// 原有整套整理(10-29 前线上的行为,兜底与无专用步骤的客户端都用它)。
    ///
    /// ⚠️ 这里是**冻结的旧路径**:往 `steps::route_system_role_messages` 里加任何「通用」清理,
    /// 都会同时改变兜底、Claude Code、OpenCode、DeepSeek Harness、Copilot 的上游字节。新的整理
    /// 一律做成独立步骤,只挂在认出来的客户端上。
    fn legacy(kind: ClientKind, origin: WireOrigin, messages: &[Message]) -> Self {
        match steps::route_system_role_messages(messages) {
            Some(routed) => Self {
                kind,
                origin,
                messages: Some(routed.messages),
                promoted_system: routed.promoted_system,
            },
            None => Self { kind, origin, messages: None, promoted_system: Vec::new() },
        }
    }

    /// 专用步骤要改消息时拿一份可改的副本(还没复制过才复制)。
    fn messages_mut(&mut self, original: &[Message]) -> &mut Vec<Message> {
        self.messages.get_or_insert_with(|| original.to_vec())
    }
}

/// 认出客户端(判据在 `gw_core::clients`,两条线共用),再按 Kiro 的需要整理。
///
/// 判 developer 用的是调用方传进来的 `messages`(已截掉末尾 prefill),与改造前逐条一致。
pub(super) fn translate(req: &MessagesRequest, messages: &[Message]) -> Translation {
    let signals = ClientSignals {
        system_text: system_text(req),
        tool_names: req.tools.iter().flatten().map(|t| t.name.as_str()).collect(),
        developer_before_first_assistant: messages
            .iter()
            .take_while(|m| m.role != "assistant")
            .any(|m| m.role == "developer"),
    };
    let kind = recognize(&signals);
    let origin = if steps::has_converter_placeholder(messages) {
        WireOrigin::OpenAiConverted
    } else {
        WireOrigin::Native
    };
    let mut t = Translation::legacy(kind, origin, messages);
    match kind {
        // pi:兜底步骤已经把首个 assistant 之前的 developer 提升进 history[0];
        // 再去掉开头的 `...` 占位 user 和工具回合里的 `...` 文本。
        ClientKind::DeveloperRole => {
            let msgs = t.messages_mut(messages);
            steps::drop_leading_placeholder_user(msgs);
            steps::drop_assistant_placeholder_text(msgs);
        }
        // Grok Build:纯工具回合的 assistant 正文 84% 是 `...`。
        ClientKind::GrokBuild => {
            steps::drop_assistant_placeholder_text(t.messages_mut(messages));
        }
        // Claude Code / OpenCode / DeepSeek Harness / Copilot / 兜底:今天的整套处理就是照着
        // CC 调的,别家目前没有已知怪癖,只认出来分口径统计。
        _ => {}
    }
    // 协议来源这一层:转换来的请求不分客户端,都删工具回合里的 `...`(上面已删过的再跑一遍无变化)。
    if origin == WireOrigin::OpenAiConverted {
        steps::drop_assistant_placeholder_text(t.messages_mut(messages));
    }
    t
}

/// top-level system 的全部文本(多块用换行拼)。没有 system 返回空串。
fn system_text(req: &MessagesRequest) -> String {
    req.system
        .as_ref()
        .map(|blocks| blocks.iter().map(|b| b.text.as_str()).collect::<Vec<_>>().join("\n"))
        .unwrap_or_default()
}

#[cfg(test)]
mod tests;
