//! Google AI Ultra 3P 试点模型目录与推理强度档位映射。
//!
//! 命名与 `gw-agy` 对齐（支持裸家族名和 `-low`/`-medium`/`-high`/`-xhigh` 后缀），
//! 方便在双通道路由中作为同模型名的可配优先级渠道叠加在 AGY 之上。

use gw_core::model::ModelInfo;
use serde_json::Value;

/// 上游固定白名单模型及其允许的 `thinking_level` 档位（Interactions API 要求小写）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ModelFamilySpec {
    pub upstream_id: &'static str,
    pub display_name: &'static str,
    pub context_length: u64,
    pub max_output_tokens: u64,
    pub default_thinking: &'static str,
    pub allowed_thinking: &'static [&'static str],
    /// Gemini 4 系列不支持 `temperature` / `top_p` / `top_k`，请求侧必须剔除。
    pub allows_sampling_params: bool,
}

pub const MODEL_FAMILIES: &[ModelFamilySpec] = &[
    ModelFamilySpec {
        upstream_id: "gemini-4-hydrogen",
        display_name: "Gemini 4 Hydrogen",
        context_length: 1_048_576,
        max_output_tokens: 65_536,
        default_thinking: "high",
        allowed_thinking: &["low", "medium", "high", "xhigh"],
        allows_sampling_params: false,
    },
    ModelFamilySpec {
        upstream_id: "gemini-4-neon",
        display_name: "Gemini 4 Neon",
        context_length: 1_048_576,
        max_output_tokens: 65_536,
        default_thinking: "high",
        allowed_thinking: &["low", "medium", "high", "xhigh"],
        allows_sampling_params: false,
    },
    ModelFamilySpec {
        upstream_id: "gemini-4-carbon",
        display_name: "Gemini 4 Carbon",
        context_length: 1_048_576,
        max_output_tokens: 65_536,
        default_thinking: "medium",
        allowed_thinking: &["low", "medium", "high"],
        allows_sampling_params: false,
    },
];

/// 请求解析后的上游模型、思考强度与采样能力。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedModel {
    pub upstream_model: &'static str,
    pub thinking_level: &'static str,
    pub emit_thinking: bool,
    pub allows_sampling_params: bool,
    pub max_output_tokens: u64,
}

pub fn normalize_model_id(raw: &str) -> String {
    let lower = raw.trim().to_ascii_lowercase();
    lower.strip_prefix("models/").unwrap_or(&lower).to_string()
}

/// 生成对外 `/v1/models` 暴露的全部模型（含各家族裸名 + 分档后缀，与 `gw-agy` 风格一致）。
pub fn catalog_models() -> Vec<ModelInfo> {
    let mut out = Vec::new();
    for fam in MODEL_FAMILIES {
        out.push(ModelInfo {
            id: fam.upstream_id.to_string(),
            display_name: Some(fam.display_name.to_string()),
            context_length: Some(fam.context_length as u32),
            supports_thinking: true,
            supports_tools: true,
            supports_vision: true,
        });
        for &tier in fam.allowed_thinking {
            out.push(ModelInfo {
                id: format!("{}-{tier}", fam.upstream_id),
                display_name: Some(format!("{} ({tier})", fam.display_name)),
                context_length: Some(fam.context_length as u32),
                supports_thinking: true,
                supports_tools: true,
                supports_vision: true,
            });
        }
    }
    out
}

/// 校验客户端请求的模型名是否属于本通道白名单。
pub fn is_model_supported(raw_model: &str) -> bool {
    parse_model_family_and_suffix(raw_model).is_some()
}

/// 将客户端模型名（含 `models/` 前缀或 `-low`/`-medium`/`-high`/`-xhigh` 后缀）映射为上游模型家族名。
pub fn upstream_model_family(raw_model: &str) -> Option<&'static str> {
    parse_model_family_and_suffix(raw_model).map(|(fam, _)| fam.upstream_id)
}

/// 把客户端 `model` 拆成 `(ModelFamilySpec, Option<pinned_tier>)`。
fn parse_model_family_and_suffix(raw_model: &str) -> Option<(&'static ModelFamilySpec, Option<&'static str>)> {
    let norm = normalize_model_id(raw_model);
    for fam in MODEL_FAMILIES {
        if norm == fam.upstream_id {
            return Some((fam, None));
        }
        if let Some(rest) = norm.strip_prefix(fam.upstream_id) {
            if let Some(suffix) = rest.strip_prefix('-') {
                if let Some(&tier) = fam.allowed_thinking.iter().find(|&&t| t == suffix) {
                    return Some((fam, Some(tier)));
                }
            }
        }
    }
    None
}

/// 根据请求体解析上游 `model` 与 `generation_config.thinking_level`。
pub fn resolve_model(body: &Value) -> Option<ResolvedModel> {
    let raw_model = body.get("model").and_then(Value::as_str)?;
    let (fam, pinned_tier) = parse_model_family_and_suffix(raw_model)?;

    let thinking_disabled = body
        .get("thinking")
        .and_then(|t| t.get("type"))
        .and_then(Value::as_str)
        .is_some_and(|ty| ty.eq_ignore_ascii_case("disabled"));

    let thinking_level = if thinking_disabled {
        // 显式关闭思考时即便是带档位后缀的模型（如 gemini-4-hydrogen-xhigh）也不向上游浪费 xhigh 思考，
        // 统一夹紧到最低支持档位（low），同时消除 xhigh + thinking_summaries:"none" 矛盾特征。
        clamp_thinking_level(fam, "minimal")
    } else if let Some(tier) = pinned_tier {
        // 模型名显式钉死档位（如 gemini-4-hydrogen-xhigh），不受其他字段反向降级。
        tier
    } else if let Some(req_effort) = extract_requested_effort(body, false) {
        clamp_thinking_level(fam, req_effort)
    } else {
        fam.default_thinking
    };

    Some(ResolvedModel {
        upstream_model: fam.upstream_id,
        thinking_level,
        emit_thinking: !thinking_disabled,
        allows_sampling_params: fam.allows_sampling_params,
        max_output_tokens: fam.max_output_tokens,
    })
}

fn clamp_thinking_level(fam: &ModelFamilySpec, requested: &str) -> &'static str {
    if let Some(&exact) = fam.allowed_thinking.iter().find(|&&t| t == requested) {
        return exact;
    }
    match requested {
        "minimal" => fam
            .allowed_thinking
            .iter()
            .copied()
            .find(|&t| t == "low")
            .unwrap_or(fam.default_thinking),
        "xhigh" => fam
            .allowed_thinking
            .iter()
            .copied()
            .find(|&t| t == "high")
            .unwrap_or(fam.default_thinking),
        _ => fam.default_thinking,
    }
}

fn extract_requested_effort(body: &Value, thinking_disabled: bool) -> Option<&'static str> {
    if thinking_disabled {
        return Some("minimal");
    }

    let raw_str = body
        .get("output_config")
        .and_then(|o| o.get("effort"))
        .and_then(Value::as_str)
        .or_else(|| body.get("reasoning_effort").and_then(Value::as_str))
        .or_else(|| {
            body.get("reasoning")
                .and_then(|r| r.get("effort"))
                .and_then(Value::as_str)
        });

    if let Some(e) = raw_str {
        return match e.trim().to_ascii_lowercase().as_str() {
            "minimal" => Some("minimal"),
            "low" => Some("low"),
            "medium" => Some("medium"),
            "high" => Some("high"),
            "max" | "xhigh" => Some("xhigh"),
            _ => None,
        };
    }

    if let Some(thinking_obj) = body.get("thinking") {
        if let Some(budget) = thinking_obj.get("budget_tokens").and_then(Value::as_u64) {
            return Some(if budget <= 1024 {
                "low"
            } else if budget <= 8192 {
                "medium"
            } else if budget >= 32_000 {
                "xhigh"
            } else {
                "high"
            });
        }
        if let Some(ty) = thinking_obj.get("type").and_then(Value::as_str) {
            if ty.eq_ignore_ascii_case("enabled") || ty.eq_ignore_ascii_case("adaptive") {
                return Some("high");
            }
        }
    }

    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn resolve_models_and_effort_tiers() {
        let r = resolve_model(&json!({"model": "gemini-4-hydrogen"})).unwrap();
        assert_eq!(r.upstream_model, "gemini-4-hydrogen");
        assert_eq!(r.thinking_level, "high");
        assert!(!r.allows_sampling_params);

        let r = resolve_model(&json!({
            "model": "gemini-4-neon-xhigh",
            "output_config": {"effort": "low"}
        }))
        .unwrap();
        assert_eq!(r.upstream_model, "gemini-4-neon");
        assert_eq!(r.thinking_level, "xhigh");

        let r = resolve_model(&json!({
            "model": "gemini-4-carbon",
            "output_config": {"effort": "max"}
        }))
        .unwrap();
        assert_eq!(r.upstream_model, "gemini-4-carbon");
        assert_eq!(r.thinking_level, "high", "carbon 不支持 xhigh，夹紧到 high");

        let r = resolve_model(&json!({
            "model": "gemini-4-hydrogen",
            "thinking": {"type": "disabled"}
        }))
        .unwrap();
        assert_eq!(r.thinking_level, "low", "hydrogen 不支持 minimal，夹紧到 low");
        assert!(!r.emit_thinking);

        let r_suffix_disabled = resolve_model(&json!({
            "model": "gemini-4-hydrogen-xhigh",
            "thinking": {"type": "disabled"}
        }))
        .unwrap();
        assert_eq!(
            r_suffix_disabled.thinking_level, "low",
            "thinking.disabled 必须优先降档，避免对后缀模型浪费 xhigh 思考"
        );
        assert!(!r_suffix_disabled.emit_thinking);

        assert_eq!(upstream_model_family("gemini-4-hydrogen-xhigh"), Some("gemini-4-hydrogen"));
        assert_eq!(upstream_model_family("models/gemini-4-neon-low"), Some("gemini-4-neon"));
        assert_eq!(upstream_model_family("gemini-4-carbon"), Some("gemini-4-carbon"));
        assert_eq!(upstream_model_family("unknown-model"), None);

        assert!(!is_model_supported("gemini-3.5-flash-lite"));
        assert!(!is_model_supported("models/gemini-3.5-flash-lite"));
        assert!(!is_model_supported("gemini-3.5-flash-lite-low"));
        assert!(!is_model_supported("gemini-flash-lite-latest"));
        assert!(!is_model_supported("gemini-3.8-flash"));
        assert!(!is_model_supported("gemini-4-carbon-xhigh"));
        assert!(is_model_supported("gemini-4-hydrogen-xhigh"));
        assert!(is_model_supported("gemini-4-neon-medium"));
        assert!(is_model_supported("gemini-4-carbon-high"));
        assert!(resolve_model(&json!({"model": "gemini-3.5-flash-lite"})).is_none());
        assert!(resolve_model(&json!({"model": "gemini-flash-lite-latest"})).is_none());
    }

    #[test]
    fn catalog_only_exposes_gemini_4_families_and_suffixes() {
        let ids: Vec<String> = catalog_models().into_iter().map(|m| m.id).collect();
        assert_eq!(
            ids,
            vec![
                "gemini-4-hydrogen",
                "gemini-4-hydrogen-low",
                "gemini-4-hydrogen-medium",
                "gemini-4-hydrogen-high",
                "gemini-4-hydrogen-xhigh",
                "gemini-4-neon",
                "gemini-4-neon-low",
                "gemini-4-neon-medium",
                "gemini-4-neon-high",
                "gemini-4-neon-xhigh",
                "gemini-4-carbon",
                "gemini-4-carbon-low",
                "gemini-4-carbon-medium",
                "gemini-4-carbon-high",
            ]
        );
    }
}
