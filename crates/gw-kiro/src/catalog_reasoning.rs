//! 以在线模型目录决定缺省 reasoning/effort；显式客户端配置沿用既有策略。

use crate::anthropic_types::MessagesRequest;
use crate::models_api::UpstreamModel;

pub(crate) fn client_explicit_reasoning(request: &MessagesRequest) -> bool {
    request.thinking.is_some()
        || request
            .output_config
            .as_ref()
            .is_some_and(|config| config.effort.is_some() || config.json_schema().is_some())
}

pub(crate) fn wire_additional_model_request_fields(
    request: &MessagesRequest,
    legacy: bool,
    catalog_model: Option<&UpstreamModel>,
    client_explicit: bool,
) -> Option<serde_json::Value> {
    if legacy || client_explicit {
        return crate::thinking_policy::wire_additional_model_request_fields(request, legacy);
    }
    let Some(model) = catalog_model else {
        return crate::thinking_policy::wire_additional_model_request_fields(request, legacy);
    };
    if model.default_thinking_enabled == Some(false) || model.effort_levels.is_empty() {
        return None;
    }
    let effort = model
        .default_effort_level
        .as_deref()
        .filter(|default| model.effort_levels.iter().any(|level| level == default))
        .or_else(|| {
            (model.default_thinking_enabled == Some(true) || model.default_effort_level.is_some())
                .then(|| model.effort_levels.first().map(String::as_str))
                .flatten()
        })?;
    match model.effort_schema_path.as_deref() {
        Some("output_config") => Some(serde_json::json!({"output_config":{"effort":effort}})),
        Some("reasoning") => Some(serde_json::json!({"reasoning":{"effort":effort}})),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::anthropic_types::{MessagesRequest, OutputConfig, Thinking};

    fn model(id: &str, default: Option<&str>) -> UpstreamModel {
        UpstreamModel {
            model_id: id.into(),
            model_name: None,
            provider: None,
            rate_multiplier: None,
            rate_unit: None,
            max_input_tokens: None,
            max_output_tokens: None,
            effort_levels: default.map(|value| vec![value.into()]).unwrap_or_default(),
            effort_schema_path: default.map(|_| "output_config".into()),
            default_effort_level: default.map(str::to_string),
            status: None,
            consent_status: None,
            refusal_fallback_models: Vec::new(),
            thinking_toggleable: None,
            default_thinking_enabled: None,
        }
    }

    fn request(model: &str) -> MessagesRequest {
        MessagesRequest {
            model: model.into(),
            max_tokens: 1024,
            messages: Vec::new(),
            stream: false,
            system: None,
            tools: None,
            tool_choice: None,
            thinking: None,
            output_config: None,
            metadata: None,
            context_management: None,
        }
    }

    #[test]
    fn 真机_sonnet默认high且auto省略() {
        let sonnet = model("claude-sonnet-5.5", Some("high"));
        assert_eq!(
            wire_additional_model_request_fields(
                &request("claude-sonnet-5.5"),
                false,
                Some(&sonnet),
                false
            ),
            Some(serde_json::json!({"output_config":{"effort":"high"}}))
        );
        let auto = model("auto", None);
        assert_eq!(
            wire_additional_model_request_fields(&request("auto"), false, Some(&auto), false),
            None
        );
    }

    #[test]
    fn 目录关闭默认thinking时省略() {
        let mut model = model("claude-sonnet-5.5", Some("high"));
        model.default_thinking_enabled = Some(false);
        assert_eq!(
            wire_additional_model_request_fields(
                &request("claude-sonnet-5.5"),
                false,
                Some(&model),
                false
            ),
            None
        );
    }

    #[test]
    fn 客户端显式thinking和effort不被目录默认覆盖() {
        let model = model("claude-sonnet-5.5", Some("high"));
        let mut request = request("claude-sonnet-5.5");
        request.thinking = Some(Thinking {
            thinking_type: "adaptive".into(),
            display: None,
            budget_tokens: 0,
        });
        request.output_config = Some(OutputConfig {
            effort: Some("low".into()),
            format: None,
        });
        assert!(client_explicit_reasoning(&request));
        assert_eq!(
            wire_additional_model_request_fields(&request, false, Some(&model), true),
            Some(serde_json::json!({"output_config":{"effort":"low"}}))
        );
        request.thinking.as_mut().unwrap().thinking_type = "disabled".into();
        assert_eq!(
            wire_additional_model_request_fields(&request, false, Some(&model), true),
            None
        );
    }

    #[test]
    fn 目录不可用时回退原静态策略() {
        assert_eq!(
            wire_additional_model_request_fields(&request("claude-sonnet-5.5"), false, None, false),
            None
        );
        let mut opus = request("claude-opus-4.8");
        crate::thinking_policy::override_thinking_from_model_name(&mut opus);
        assert_eq!(
            wire_additional_model_request_fields(&opus, false, None, false),
            Some(serde_json::json!({"output_config":{"effort":"high"}}))
        );
    }

    #[test]
    fn 目录reasoning路径与首档兜底() {
        let mut model = model("new-model", Some("high"));
        model.effort_levels = vec!["low".into(), "high".into()];
        model.effort_schema_path = Some("reasoning".into());
        model.default_effort_level = Some("invalid".into());
        model.default_thinking_enabled = Some(true);
        assert_eq!(
            wire_additional_model_request_fields(&request("new-model"), false, Some(&model), false),
            Some(serde_json::json!({"reasoning":{"effort":"low"}}))
        );
    }
}
