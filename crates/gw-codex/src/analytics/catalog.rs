//! 内置 Codex 模型目录(`vendor/models-manager/models.json`)里统计要用的默认值。

use std::collections::HashMap;
use std::sync::OnceLock;

use serde_json::Value;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ModelDefaults {
    /// `default_reasoning_level`:用户没手选时实际生效的推理档。
    pub default_effort: Option<String>,
    /// `multi_agent_version`。
    pub multi_agent_version: Option<String>,
}

fn catalog() -> &'static HashMap<String, ModelDefaults> {
    static CATALOG: OnceLock<HashMap<String, ModelDefaults>> = OnceLock::new();
    CATALOG.get_or_init(|| {
        let parsed: Value =
            serde_json::from_str(include_str!("../../vendor/models-manager/models.json")).unwrap_or_default();
        let models = parsed.get("models").unwrap_or(&parsed);
        models
            .as_array()
            .map(Vec::as_slice)
            .unwrap_or_default()
            .iter()
            .filter_map(|model| {
                let slug = model["slug"].as_str()?.to_owned();
                let text = |key: &str| model[key].as_str().map(str::to_owned);
                Some((
                    slug,
                    ModelDefaults {
                        default_effort: text("default_reasoning_level"),
                        multi_agent_version: text("multi_agent_version"),
                    },
                ))
            })
            .collect()
    })
}

pub fn defaults(model: &str) -> ModelDefaults {
    catalog().get(model).cloned().unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn vendored_catalog_has_lite_model_defaults() {
        let astra63 = defaults("gpt-6.3-astra");
        assert_eq!(astra63.default_effort.as_deref(), Some("low"));
        assert_eq!(astra63.multi_agent_version.as_deref(), Some("v2"));
        let sol = defaults("gpt-6.2-sol");
        assert_eq!(sol.default_effort.as_deref(), Some("low"));
        assert_eq!(sol.multi_agent_version.as_deref(), Some("v2"));
        assert_eq!(defaults("no-such-model"), ModelDefaults::default());
    }
}
