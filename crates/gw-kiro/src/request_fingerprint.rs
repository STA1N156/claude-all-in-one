//! 现代协议的请求级前缀指纹；feature 关闭时与原状态指纹逐字段一致。

use crate::cache_sim::MsgFingerprint;
use crate::kiro_types::request::KiroRequest;

const SYSTEM_PROMPT_MARK: &str = "S\x1f";

pub(crate) fn fingerprints_from_request(request: &KiroRequest) -> Vec<MsgFingerprint> {
    let mut fingerprints = Vec::new();
    if let Some(prompt) = request.system_prompt.as_deref() {
        let canon = format!("{SYSTEM_PROMPT_MARK}{prompt}");
        crate::cache_sim::push_chunk_fingerprints(&canon, 0, &mut fingerprints);
    }
    fingerprints.extend(crate::cache_sim::fingerprints_from_state(
        &request.conversation_state,
    ));
    fingerprints
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cache_sim::{fingerprints_from_state, CacheSimStore};
    use crate::kiro_types::conversation::{ConversationState, CurrentMessage, UserInputMessage};
    use std::time::{Duration, Instant};

    fn request(system_prompt: Option<&str>) -> KiroRequest {
        let state =
            ConversationState::new("03c28f0c-f525-ee50-1234-56789abcdef0").with_current_message(
                CurrentMessage::new(UserInputMessage::new("当前问题", "claude-sonnet-5.5")),
            );
        KiroRequest {
            conversation_state: state,
            profile_arn: None,
            additional_model_request_fields: None,
            agent_mode: Some("vibe".into()),
            system_prompt: system_prompt.map(str::to_string),
        }
    }

    #[test]
    fn system_prompt计入total_tokens() {
        let prompt = "这是一段必须计入输入与前缀的系统提示";
        let request = request(Some(prompt));
        let store = CacheSimStore::new();
        let now = Instant::now();
        let baseline = store.observe_at(
            "baseline",
            "m",
            fingerprints_from_state(&request.conversation_state),
            now,
        );
        let actual = store.observe_at("with-system", "m", fingerprints_from_request(&request), now);
        let system_tokens =
            crate::text_tokens::count_tokens(&format!("{SYSTEM_PROMPT_MARK}{prompt}"))
                .min(u32::MAX as u64) as u32;
        assert_eq!(actual.total_tokens, baseline.total_tokens + system_tokens);
    }

    #[test]
    fn system_prompt改变后cache_read为零() {
        let store = CacheSimStore::new();
        let now = Instant::now();
        store.observe_at(
            "session",
            "m",
            fingerprints_from_request(&request(Some("系统提示A"))),
            now,
        );
        let changed = store.observe_at(
            "session",
            "m",
            fingerprints_from_request(&request(Some("系统提示B"))),
            now + Duration::from_secs(1),
        );
        assert_eq!(changed.cache_read_tokens, 0);
    }

    #[test]
    fn feature关闭时与原指纹及模拟结果逐字段相同() {
        let request = request(None);
        let expected = fingerprints_from_state(&request.conversation_state);
        let actual = fingerprints_from_request(&request);
        assert_eq!(actual, expected);

        let now = Instant::now();
        let baseline = CacheSimStore::new().observe_at("s", "m", expected, now);
        let modern = CacheSimStore::new().observe_at("s", "m", actual, now);
        assert_eq!(modern, baseline);
    }
}
