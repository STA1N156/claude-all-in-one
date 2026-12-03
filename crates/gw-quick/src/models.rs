use gw_core::error::UpstreamError;
use gw_core::model::ModelInfo;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AgentMode {
    Fast,
    Balanced,
    Smart,
}

impl AgentMode {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Fast => "fast",
            Self::Balanced => "balanced",
            Self::Smart => "smart",
        }
    }

    const fn expected_family(self) -> &'static str {
        match self {
            Self::Fast => "haiku-5-5",
            Self::Balanced => "sonnet-5-5",
            Self::Smart => "opus-5-5",
        }
    }
}

pub fn resolve_model(model: &str) -> Result<AgentMode, UpstreamError> {
    match model {
        "quick-fast" | "claude-haiku-5-5" => Ok(AgentMode::Fast),
        "quick-balanced" | "claude-sonnet-5-5" => Ok(AgentMode::Balanced),
        "quick-smart" | "claude-opus-5-5" => Ok(AgentMode::Smart),
        _ => Err(UpstreamError::bad_request_visible(format!(
            "Quick 第一版不支持模型 {model:?}；可选 quick-fast、quick-balanced、quick-smart 或对应的 Claude 5.5 别名"
        ))),
    }
}

pub fn resolved_model_matches(mode: AgentMode, resolved_model_id: &str) -> bool {
    resolved_model_id.contains(mode.expected_family())
}

pub fn observe_resolved_model(mode: AgentMode, resolved_model_id: &str) {
    tracing::info!(
        agent_mode = mode.as_str(),
        resolved_model_id,
        "quick 上游已解析实际模型"
    );
    if !resolved_model_matches(mode, resolved_model_id) {
        tracing::warn!(
            agent_mode = mode.as_str(),
            expected_family = mode.expected_family(),
            resolved_model_id,
            "quick 实际模型与请求档位不符，可能发生静默降级"
        );
    }
}

pub fn catalog() -> Vec<ModelInfo> {
    [
        "quick-fast",
        "quick-balanced",
        "quick-smart",
        "claude-haiku-5-5",
        "claude-sonnet-5-5",
        "claude-opus-5-5",
    ]
    .into_iter()
    .map(|id| ModelInfo {
        id: id.to_owned(),
        display_name: Some(id.to_owned()),
        context_length: Some(1_000_000),
        supports_thinking: true,
        supports_tools: true,
        supports_vision: false,
    })
    .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn 模型别名映射到三个档位() {
        assert_eq!(resolve_model("quick-fast").unwrap(), AgentMode::Fast);
        assert_eq!(
            resolve_model("claude-sonnet-5-5").unwrap(),
            AgentMode::Balanced
        );
        assert_eq!(resolve_model("claude-opus-5-5").unwrap(), AgentMode::Smart);
        assert!(resolve_model("claude-opus-4-6").is_err());
    }

    #[test]
    fn 实际模型不符可被判出() {
        assert!(resolved_model_matches(
            AgentMode::Fast,
            "us.anthropic.claude-haiku-5-5"
        ));
        assert!(!resolved_model_matches(
            AgentMode::Smart,
            "us.anthropic.claude-haiku-5-5"
        ));
    }
}
