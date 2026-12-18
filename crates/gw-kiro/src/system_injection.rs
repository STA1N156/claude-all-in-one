//! 1.6.42 `system_field_injection`：首条 human 文本提升为顶层系统提示。

use crate::kiro_types::conversation::Message;
use crate::kiro_types::request::KiroRequest;

/// 开关开启且首条历史为可抽取 human 时，将其移到 `system_prompt`。
///
/// 当前消息始终存在，因此非空 history 即满足官方「消息数 > 1」。只移除首条 human；
/// 后续 assistant（包括 caio 的 `I will follow these instructions.`）保持原位置。
/// 在实际序列化和 cache_sim 之前调用，二者看到的是同一份会话状态。
pub(crate) fn apply(request: &mut KiroRequest, enabled: bool) {
    if !enabled || request.system_prompt.is_some() {
        return;
    }
    let Some(Message::User(first)) = request.conversation_state.history.first() else {
        return;
    };
    let prompt = &first.user_input_message.content;
    if prompt.is_empty() {
        return;
    }
    let prompt = prompt.clone();
    request.conversation_state.history.remove(0);
    request.system_prompt = Some(prompt);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::kiro_types::conversation::{
        ConversationState, CurrentMessage, HistoryAssistantMessage, HistoryUserMessage,
        UserInputMessage,
    };

    fn request() -> KiroRequest {
        let state = ConversationState::new("03c28f0c-f525-ee50-1234-56789abcdef0")
            .with_current_message(CurrentMessage::new(UserInputMessage::new(
                "当前问题",
                "claude-sonnet-5.5",
            )))
            .with_history(vec![
                Message::User(HistoryUserMessage::new("系统提示", "claude-sonnet-5.5")),
                Message::Assistant(HistoryAssistantMessage::new(
                    "I will follow these instructions.",
                )),
            ]);
        KiroRequest {
            conversation_state: state,
            profile_arn: None,
            additional_model_request_fields: None,
            agent_mode: Some("vibe".into()),
            system_prompt: None,
        }
    }

    #[test]
    fn 静态_开关开启只抽首条human并保留assistant() {
        let mut request = request();
        apply(&mut request, true);
        assert_eq!(request.system_prompt.as_deref(), Some("系统提示"));
        assert_eq!(request.conversation_state.history.len(), 1);
        assert!(matches!(
            request.conversation_state.history.first(),
            Some(Message::Assistant(_))
        ));
        apply(&mut request, true);
        assert_eq!(
            request.conversation_state.history.len(),
            1,
            "重复调用不得再抽"
        );
    }

    #[test]
    fn 静态_开关关闭或无首条human时不改状态() {
        let mut disabled = request();
        let before = disabled.conversation_state.history.clone();
        apply(&mut disabled, false);
        assert!(disabled.system_prompt.is_none());
        assert_eq!(
            serde_json::to_value(&before).unwrap(),
            serde_json::to_value(&disabled.conversation_state.history).unwrap()
        );

        disabled.conversation_state.history.remove(0);
        apply(&mut disabled, true);
        assert!(disabled.system_prompt.is_none());
        assert_eq!(disabled.conversation_state.history.len(), 1);
    }
}
