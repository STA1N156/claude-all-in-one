//! Kilo `/api/v1/models` 目录客户端、按账号 BYOK 模型缓存与模型 ID 规范化。
//!
//! 实测基线（2026-12-21，646KB Brotli 解压原始目录）：
//! - 端点：`GET https://ai-gateway.kilo.ai/api/v1/models`（UA `opencode-kilo-provider/7.9.0`，无 `X-KILOCODE-*`）；
//! - 仅路由 `hasUserByokAvailable == true` 且 `opencode.ai_sdk_provider == "openai"` 的模型（确保走 ChatGPT SIWC 订阅零扣费）；
//! - `openai/gpt-6.3-astra`、`~openai/gpt-astra-latest`、`openai/gpt-6.2-astra`、`openai/gpt-6-astra` 为 `hasUserByokAvailable: true`；
//! - `openai/gpt-6.3-astra-fast` 等 `-fast` / `-pro` 变体为 `hasUserByokAvailable: false`，必须 fail-closed 拒接，防误扣 Kilo 余额或报错。

use std::collections::{BTreeMap, HashMap};
use std::time::{Duration, Instant};

use gw_core::error::{RequestDelivery, UpstreamError, UpstreamErrorKind};
use gw_core::model::ModelInfo;
use parking_lot::RwLock;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::guard::{DriftInspection, GuardEpochs, ProtocolGuard};
use crate::identity::build_models_headers;
use crate::transport::{self, TransportConfig, TransportError};

pub const DEFAULT_MODELS_URL: &str = "https://ai-gateway.kilo.ai/api/v1/models";
pub const DEFAULT_RESPONSES_URL: &str = "https://ai-gateway.kilo.ai/api/v1/responses";
/// 按账号 BYOK 目录缓存 TTL（5 分钟，兼顾官方 60s 节拍与网关请求节流）。
pub const MODEL_CATALOG_TTL: Duration = Duration::from_secs(5 * 60);

/// 单个 Kilo BYOK OpenAI 模型的能力摘要（从原始 `/api/v1/models` 解析）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct KiloModelEntry {
    /// 上游线缆模型 ID（如 `"openai/gpt-6.3-astra"` 或 `"~openai/gpt-astra-latest"`）。
    pub wire_id: String,
    /// 对外规范 ID（去 `"openai/"` 前缀的短名，如 `"gpt-6.3-astra"`；别名保留原样）。
    pub public_id: String,
    pub display_name: String,
    pub context_length: u32,
    pub max_completion_tokens: u32,
    pub supports_reasoning: bool,
    pub supports_tools: bool,
    pub supports_vision: bool,
    pub supports_pdf: bool,
    pub supports_temperature: bool,
    pub has_user_byok_available: bool,
    pub ai_sdk_provider: Option<String>,
    pub reasoning_efforts: Vec<String>,
    pub alias_target: Option<String>,
}

impl KiloModelEntry {
    /// 判断该模型是否命中官方 `kilo v7.9.0` 的 `supportsPromptCacheBreakpoint` 规则。
    ///
    /// 实测基线：`openai/gpt-6.3-astra`、`openai/gpt-6.2-astra`、`openai/gpt-6-astra`、`openai/gpt-5.6+`
    /// 发送显式 `prompt_cache_breakpoint: {"mode": "explicit"}`；别名 `~openai/gpt-astra-latest` 不发送。
    pub fn supports_prompt_cache_breakpoint(&self) -> bool {
        supports_prompt_cache_breakpoint_for_wire_id(&self.wire_id)
    }

    pub fn to_model_info(&self) -> ModelInfo {
        ModelInfo {
            id: self.public_id.clone(),
            display_name: Some(self.display_name.clone()),
            context_length: Some(self.context_length),
            supports_thinking: self.supports_reasoning,
            supports_tools: self.supports_tools,
            supports_vision: self.supports_vision,
        }
    }
}

/// 纯函数判断线缆模型 ID 是否启用显式 `prompt_cache_breakpoint`（移植官方 `oc_provider_transform.ts:400-408`）。
///
/// 规则：
/// - `~` 别名 ID（如 `~openai/gpt-astra-latest`，实测 R2 #142）不发断点；
/// - 解析 `gpt-<major>.<minor>`：`major > 5 || (major == 5 && minor >= 6)`；
/// - 解析 `gpt-<major>`（无小数段）：`major >= 6`。
pub fn supports_prompt_cache_breakpoint_for_wire_id(wire_id: &str) -> bool {
    let lower = wire_id.trim().to_ascii_lowercase();
    if lower.starts_with('~') {
        return false;
    }
    let short = lower.strip_prefix("openai/").unwrap_or(&lower);
    let Some(pos) = short.find("gpt-") else {
        return false;
    };
    let rest = &short[pos + 4..];
    let major_end = rest
        .bytes()
        .take_while(|b| b.is_ascii_digit())
        .count();
    if major_end == 0 {
        return false;
    }
    let Ok(major) = rest[..major_end].parse::<u32>() else {
        return false;
    };
    let after_major = &rest[major_end..];
    if let Some(after_dot) = after_major.strip_prefix('.') {
        let minor_end = after_dot
            .bytes()
            .take_while(|b| b.is_ascii_digit())
            .count();
        if minor_end > 0 {
            if let Ok(minor) = after_dot[..minor_end].parse::<u32>() {
                return major > 5 || (major == 5 && minor >= 6);
            }
        }
    }
    major >= 6
}

/// 判断请求模型名是否属于已确认非 BYOK 或非 Responses 文本对话的 OpenAI 变体（无论是否带 `openai/` 前缀）。
/// 注意：`gpt-5.5-pro` / `gpt-5.4-pro` / `gpt-5.2-pro` 在实测目录中为 `hasUserByokAvailable: true`，绝不误杀！
pub fn is_known_non_byok_openai_variant(requested: &str) -> bool {
    let lower = requested.trim().to_ascii_lowercase();
    let short = lower
        .strip_prefix("~openai/")
        .or_else(|| lower.strip_prefix("openai/"))
        .unwrap_or(&lower);
    if short.ends_with("-fast") || short.contains("-fast-") {
        return true;
    }
    if (short.ends_with("-pro") || short.contains("-pro-"))
        && (short.starts_with("gpt-6")
            || short.starts_with("gpt-5.6")
            || short.starts_with("gpt-5.7")
            || short.starts_with("gpt-5.8")
            || short.starts_with("gpt-5.9"))
    {
        return true;
    }
    short.starts_with("gpt-audio")
        || short.starts_with("gpt-realtime")
        || short.starts_with("whisper")
        || short.starts_with("tts-")
        || short.starts_with("dall-e")
        || short.starts_with("text-embedding")
}

/// 判断请求模型名是否形如 OpenAI 家族模型（用于冷启动/TTL 过期时放行至 `ensure_verified_model` 单飞核验）。
pub fn looks_like_openai_model_id(requested: &str) -> bool {
    let lower = requested.trim().to_ascii_lowercase();
    if lower.starts_with("openai/") || lower.starts_with("~openai/") {
        return true;
    }
    let short = lower.as_str();
    short.starts_with("gpt-")
        || short.starts_with("o1")
        || short.starts_with("o3")
        || short.starts_with("o4")
        || short.starts_with("chatgpt-")
        || short.starts_with("codex-")
}

/// 内置静态 BYOK 模型基线（对应 2026-12-21 实测 646KB `/api/v1/models` 响应的核心 Astra BYOK 模型）。
pub fn static_byok_models() -> Vec<KiloModelEntry> {
    vec![
        KiloModelEntry {
            wire_id: "openai/gpt-6.3-astra".to_owned(),
            public_id: "gpt-6.3-astra".to_owned(),
            display_name: "GPT-6.3 Astra".to_owned(),
            context_length: 1_050_000,
            max_completion_tokens: 128_000,
            supports_reasoning: true,
            supports_tools: true,
            supports_vision: true,
            supports_pdf: true,
            supports_temperature: false,
            has_user_byok_available: true,
            ai_sdk_provider: Some("openai".to_owned()),
            reasoning_efforts: vec![
                "low".into(),
                "medium".into(),
                "high".into(),
                "xhigh".into(),
                "max".into(),
            ],
            alias_target: None,
        },
        KiloModelEntry {
            wire_id: "openai/gpt-6.2-astra".to_owned(),
            public_id: "gpt-6.2-astra".to_owned(),
            display_name: "GPT-6.2 Astra".to_owned(),
            context_length: 1_050_000,
            max_completion_tokens: 128_000,
            supports_reasoning: true,
            supports_tools: true,
            supports_vision: true,
            supports_pdf: true,
            supports_temperature: false,
            has_user_byok_available: true,
            ai_sdk_provider: Some("openai".to_owned()),
            reasoning_efforts: vec![
                "low".into(),
                "medium".into(),
                "high".into(),
                "xhigh".into(),
                "max".into(),
            ],
            alias_target: None,
        },
        KiloModelEntry {
            wire_id: "openai/gpt-6-astra".to_owned(),
            public_id: "gpt-6-astra".to_owned(),
            display_name: "GPT-6 Astra".to_owned(),
            context_length: 1_050_000,
            max_completion_tokens: 128_000,
            supports_reasoning: true,
            supports_tools: true,
            supports_vision: true,
            supports_pdf: true,
            supports_temperature: false,
            has_user_byok_available: true,
            ai_sdk_provider: Some("openai".to_owned()),
            reasoning_efforts: vec![
                "low".into(),
                "medium".into(),
                "high".into(),
                "xhigh".into(),
                "max".into(),
            ],
            alias_target: None,
        },
        KiloModelEntry {
            wire_id: "~openai/gpt-astra-latest".to_owned(),
            public_id: "~openai/gpt-astra-latest".to_owned(),
            display_name: "GPT Astra Latest".to_owned(),
            context_length: 1_050_000,
            max_completion_tokens: 128_000,
            supports_reasoning: true,
            supports_tools: true,
            supports_vision: true,
            supports_pdf: true,
            supports_temperature: false,
            has_user_byok_available: true,
            ai_sdk_provider: Some("openai".to_owned()),
            reasoning_efforts: vec![
                "low".into(),
                "medium".into(),
                "high".into(),
                "xhigh".into(),
                "max".into(),
            ],
            alias_target: Some("openai/gpt-6.3-astra".to_owned()),
        },
    ]
}

/// 将客户端传入模型名解析为规范短名（不接受 `-fast`/`-pro` 等非 BYOK 模型）。
pub fn canonical_public_model_id(raw: &str) -> String {
    let lower = raw.trim().to_ascii_lowercase();
    lower
        .strip_prefix("openai/")
        .unwrap_or(&lower)
        .to_owned()
}

/// `/api/v1/models` 解析结果（同时携带被发现漂移的已知 OpenAI BYOK 模型清单供 Layer-2 守卫使用）。
#[derive(Debug, Clone)]
pub struct ParsedModelsCatalog {
    pub byok_models: Vec<KiloModelEntry>,
    /// 已知核心 OpenAI 模型发生了破坏性漂移（如 `ai_sdk_provider` 不再为 `"openai"`）。
    pub drifted_models: Vec<(String, String)>,
}

/// 严格解析 `GET /api/v1/models` 响应体，提取全部 `hasUserByokAvailable == true` 的 OpenAI Responses 模型。
pub fn parse_byok_models_catalog(raw_json: &[u8]) -> Result<Vec<KiloModelEntry>, String> {
    parse_byok_models_catalog_with_drift(raw_json).map(|r| r.byok_models)
}

pub fn parse_byok_models_catalog_with_drift(raw_json: &[u8]) -> Result<ParsedModelsCatalog, String> {
    let root: Value =
        serde_json::from_slice(raw_json).map_err(|e| format!("解析 /api/v1/models JSON 失败: {e}"))?;
    let Some(data) = root.get("data").and_then(Value::as_array) else {
        return Err("/api/v1/models 缺少 data 数组".to_owned());
    };

    let mut models = Vec::new();
    let mut drifted_models = Vec::new();
    for item in data {
        let Some(id) = item.get("id").and_then(Value::as_str) else {
            continue;
        };
        let has_byok = item
            .get("hasUserByokAvailable")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        if !has_byok {
            continue;
        }
        let ai_sdk_provider = item
            .get("opencode")
            .and_then(|o| o.get("ai_sdk_provider"))
            .and_then(Value::as_str)
            .map(ToOwned::to_owned);
        let id_lower = id.to_ascii_lowercase();
        let is_openai_prefix =
            id_lower.starts_with("openai/") || id_lower.starts_with("~openai/");
        if !is_openai_prefix {
            continue;
        }
        // 强校验 opencode.ai_sdk_provider == "openai"（若出现非 openai 漂移则记入 Layer-2 漂移列表并排除）
        match ai_sdk_provider.as_deref() {
            Some("openai") => {}
            Some(other) => {
                drifted_models.push((
                    canonical_public_model_id(id),
                    format!("ai_sdk_provider={other}"),
                ));
                continue;
            }
            None => continue,
        }
        // 排除非文本输出模型以及音频输出专用模型（如 openai/gpt-audio、openai/gpt-audio-mini）
        if is_known_non_byok_openai_variant(id) {
            continue;
        }
        if let Some(out_mods) = item
            .get("architecture")
            .and_then(|a| a.get("output_modalities"))
            .and_then(Value::as_array)
        {
            let has_text = out_mods
                .iter()
                .any(|m| m.as_str().is_some_and(|s| s.eq_ignore_ascii_case("text")));
            let has_audio = out_mods
                .iter()
                .any(|m| m.as_str().is_some_and(|s| s.eq_ignore_ascii_case("audio")));
            if (!out_mods.is_empty() && !has_text) || has_audio {
                continue;
            }
        }

        let public_id = canonical_public_model_id(id);
        let display_name = item
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or(id)
            .to_owned();
        let context_length = item
            .get("context_length")
            .and_then(Value::as_u64)
            .or_else(|| {
                item.get("top_provider")
                    .and_then(|t| t.get("context_length"))
                    .and_then(Value::as_u64)
            })
            .unwrap_or(200_000) as u32;
        let max_completion_tokens = item
            .get("top_provider")
            .and_then(|t| t.get("max_completion_tokens"))
            .and_then(Value::as_u64)
            .or_else(|| item.get("max_completion_tokens").and_then(Value::as_u64))
            .filter(|&v| v > 0)
            .map(|v| v.min(u32::MAX as u64) as u32)
            .unwrap_or_else(|| (((context_length as f64) * 0.2).ceil() as u32).max(1));

        let supported_params: Vec<&str> = item
            .get("supported_parameters")
            .and_then(Value::as_array)
            .map(|a| a.iter().filter_map(Value::as_str).collect())
            .unwrap_or_default();
        let input_modalities: Vec<&str> = item
            .get("architecture")
            .and_then(|a| a.get("input_modalities"))
            .and_then(Value::as_array)
            .map(|a| a.iter().filter_map(Value::as_str).collect())
            .unwrap_or_default();

        let supports_temperature = supported_params.contains(&"temperature");
        let supports_tools = supported_params.contains(&"tools");
        let supports_vision = input_modalities.contains(&"image");
        let supports_pdf =
            input_modalities.contains(&"pdf") || input_modalities.contains(&"file");

        let mut reasoning_efforts: Vec<String> = item
            .get("opencode")
            .and_then(|o| o.get("reasoning_options"))
            .and_then(Value::as_array)
            .and_then(|opts| {
                opts.iter().find_map(|opt| {
                    if opt.get("type").and_then(Value::as_str) == Some("effort") {
                        opt.get("values").and_then(Value::as_array).map(|vals| {
                            vals.iter()
                                .filter_map(Value::as_str)
                                .map(ToOwned::to_owned)
                                .collect::<Vec<_>>()
                        })
                    } else {
                        None
                    }
                })
            })
            .unwrap_or_default();
        if reasoning_efforts.is_empty() {
            if let Some(variants) = item
                .get("opencode")
                .and_then(|o| o.get("variants"))
                .and_then(Value::as_object)
            {
                reasoning_efforts = variants.keys().cloned().collect();
            }
        }
        let supports_reasoning = !reasoning_efforts.is_empty()
            || supported_params.contains(&"reasoning")
            || supported_params.contains(&"reasoning_effort");
        let alias_target = item
            .get("alias_target")
            .and_then(Value::as_str)
            .map(ToOwned::to_owned);

        models.push(KiloModelEntry {
            wire_id: id.to_owned(),
            public_id,
            display_name,
            context_length,
            max_completion_tokens,
            supports_reasoning,
            supports_tools,
            supports_vision,
            supports_pdf,
            supports_temperature,
            has_user_byok_available: true,
            ai_sdk_provider,
            reasoning_efforts,
            alias_target,
        });
    }

    Ok(ParsedModelsCatalog {
        byok_models: models,
        drifted_models,
    })
}

/// 经指定账号的出口与 gateway AT 拉取 `GET /api/v1/models`。
pub async fn fetch_account_models_catalog(
    models_url: &str,
    gateway_access_token: &str,
    organization_id: Option<&str>,
    config: &TransportConfig,
) -> Result<(ParsedModelsCatalog, Value), UpstreamError> {
    fetch_account_models_catalog_checked(
        models_url,
        gateway_access_token,
        organization_id,
        config,
        None,
    )
    .await
}

/// 带可选协议守卫检查的 `GET /api/v1/models` 客户端：
/// 当上游返回非 200（如 404 路由移除、405/410/426 协议废弃、403 DPoP/版本漂移或 402 账单拒绝）时，
/// 喂入 `ProtocolGuard::inspect_http_error_if_epoch` 并做精确错误分类。
pub async fn fetch_account_models_catalog_checked(
    models_url: &str,
    gateway_access_token: &str,
    organization_id: Option<&str>,
    config: &TransportConfig,
    guard_ctx: Option<(&str, &str, GuardEpochs, &ProtocolGuard)>,
) -> Result<(ParsedModelsCatalog, Value), UpstreamError> {
    let headers = build_models_headers(gateway_access_token, organization_id);
    let resp = transport::get(models_url, headers, config)
        .await
        .map_err(map_models_transport_error)?;
    let status = resp.status;
    let resp_headers = resp.headers.clone();
    let bytes = resp.into_bytes().await.map_err(map_models_transport_error)?;
    if status != 200 {
        if let Some((account_id, req_key, epochs, guard)) = guard_ctx {
            match guard.inspect_http_error_if_epoch(
                account_id,
                req_key,
                status,
                &resp_headers,
                &bytes,
                RequestDelivery::NotSubmitted,
                Some(epochs),
            ) {
                DriftInspection::Tripped(err) => return Err((*err).with_status(status)),
                DriftInspection::BelowThreshold => {
                    return Err(UpstreamError::new(
                        if status == 400 {
                            UpstreamErrorKind::BadRequest
                        } else {
                            UpstreamErrorKind::ServerError
                        },
                        format!("Kilo /api/v1/models 疑似单次协议异常 (未达锁池阈值): status={status}"),
                    )
                    .with_status(status)
                    .with_delivery(RequestDelivery::NotSubmitted));
                }
                DriftInspection::None => {}
            }
            if status == 402 {
                let _ = guard.block_account_if_epoch(
                    account_id,
                    "http_402_payment_required",
                    "models_status",
                    RequestDelivery::NotSubmitted,
                    Some(epochs),
                );
            }
        }
        let mut err = match status {
            401 => UpstreamError::new(
                UpstreamErrorKind::TokenInvalid,
                format!("Kilo /api/v1/models 失败: status={status}"),
            ),
            402 => UpstreamError::new(
                UpstreamErrorKind::QuotaExhausted,
                format!("Kilo /api/v1/models 账单拒绝: status={status}"),
            )
            .as_non_refreshable(),
            403 => UpstreamError::new(
                UpstreamErrorKind::TemporarilyBlocked,
                format!("Kilo /api/v1/models 拒绝访问: status={status}"),
            )
            .as_non_refreshable(),
            429 => UpstreamError::new(
                UpstreamErrorKind::RateLimited,
                format!("Kilo /api/v1/models 限流: status={status}"),
            ),
            500..=599 => UpstreamError::new(
                UpstreamErrorKind::ServerError,
                format!("Kilo /api/v1/models 服务端错误: status={status}"),
            ),
            _ => UpstreamError::new(
                UpstreamErrorKind::Other,
                format!("Kilo /api/v1/models 失败: status={status}"),
            ),
        };
        if status == 429 || status == 503 {
            err.quota_retry_after = crate::provider::parse_retry_after_header(&resp_headers);
        }
        return Err(err
            .with_status(status)
            .with_delivery(RequestDelivery::NotSubmitted));
    }
    let parsed = parse_byok_models_catalog_with_drift(&bytes).map_err(|e| {
        UpstreamError::new(UpstreamErrorKind::ServerError, e)
            .with_delivery(RequestDelivery::NotSubmitted)
    })?;
    let summary_json = serde_json::json!({
        "byok_openai_count": parsed.byok_models.len(),
        "drifted_count": parsed.drifted_models.len(),
        "models": &parsed.byok_models,
    });
    Ok((parsed, summary_json))
}

fn map_models_transport_error(err: TransportError) -> UpstreamError {
    UpstreamError::network(format!("Kilo /api/v1/models 网络失败: {err}"))
        .with_delivery(RequestDelivery::NotSubmitted)
}

/// 按账号 BYOK 目录校验状态。
#[derive(Debug, Clone)]
pub enum ModelResolveStatus {
    Verified(KiloModelEntry),
    NeedsRefresh,
    Unsupported,
}

#[derive(Clone)]
struct CachedAccountModels {
    by_public: BTreeMap<String, KiloModelEntry>,
    by_wire: BTreeMap<String, KiloModelEntry>,
    fetched_at: Instant,
}

/// 按账号缓存 BYOK 可用模型集合（TTL 30 分钟；未拉取前对静态核心 BYOK 基线放行，对非 BYOK 变体一律拒绝）。
pub struct AccountModelRegistry {
    static_by_public: BTreeMap<String, KiloModelEntry>,
    static_by_wire: BTreeMap<String, KiloModelEntry>,
    per_account: RwLock<HashMap<String, CachedAccountModels>>,
}

impl Default for AccountModelRegistry {
    fn default() -> Self {
        Self::new()
    }
}

impl AccountModelRegistry {
    pub fn new() -> Self {
        let mut static_by_public = BTreeMap::new();
        let mut static_by_wire = BTreeMap::new();
        for m in static_byok_models() {
            static_by_public.insert(m.public_id.clone(), m.clone());
            static_by_wire.insert(m.wire_id.to_ascii_lowercase(), m);
        }
        Self {
            static_by_public,
            static_by_wire,
            per_account: RwLock::new(HashMap::new()),
        }
    }

    pub fn update_account(&self, account_id: &str, models: Vec<KiloModelEntry>) {
        let mut by_public = BTreeMap::new();
        let mut by_wire = BTreeMap::new();
        for m in models {
            by_public.insert(m.public_id.clone(), m.clone());
            by_wire.insert(m.wire_id.to_ascii_lowercase(), m);
        }
        self.per_account.write().insert(
            account_id.to_owned(),
            CachedAccountModels {
                by_public,
                by_wire,
                fetched_at: Instant::now(),
            },
        );
    }

    pub fn clear_account(&self, account_id: &str) {
        self.per_account.write().remove(account_id);
    }

    pub fn clear_all(&self) {
        self.per_account.write().clear();
    }

    pub fn retain_accounts(&self, active: &std::collections::HashSet<&str>) {
        self.per_account
            .write()
            .retain(|acct, _| active.contains(acct.as_str()));
    }

    pub fn is_fresh(&self, account_id: &str) -> bool {
        self.per_account
            .read()
            .get(account_id)
            .is_some_and(|c| c.fetched_at.elapsed() < MODEL_CATALOG_TTL)
    }

    /// 账号级 BYOK 连通性快速判断：仅当已拉取过且在 TTL 内且 BYOK 集合为空时返回 `Some(false)`。
    pub fn has_any_byok(&self, account_id: &str) -> Option<bool> {
        self.per_account
            .read()
            .get(account_id)
            .filter(|c| c.fetched_at.elapsed() < MODEL_CATALOG_TTL)
            .map(|c| !c.by_wire.is_empty())
    }

    /// 严格解析：仅当该账号具备**未过期（TTL 内）**的实测 BYOK 目录时才返回 `Verified`；
    /// 缺失或过期返回 `NeedsRefresh`，调用方必须在发送 `/api/v1/responses` 前先刷新 `/api/v1/models`，
    /// 彻底杜绝未校验账号误烧 Kilo 付费余额（C4 审计修复）。
    pub fn resolve_verified_for_account(
        &self,
        account_id: &str,
        requested: &str,
    ) -> ModelResolveStatus {
        let trimmed = requested.trim();
        if trimmed.is_empty() {
            return ModelResolveStatus::Unsupported;
        }
        let lower = trimmed.to_ascii_lowercase();
        let pub_id = canonical_public_model_id(trimmed);

        let guard = self.per_account.read();
        if let Some(cached) = guard.get(account_id) {
            if cached.fetched_at.elapsed() < MODEL_CATALOG_TTL {
                return match cached
                    .by_wire
                    .get(&lower)
                    .or_else(|| cached.by_public.get(&pub_id))
                    .cloned()
                {
                    Some(entry) => ModelResolveStatus::Verified(entry),
                    None => ModelResolveStatus::Unsupported,
                };
            }
        }
        ModelResolveStatus::NeedsRefresh
    }

    /// 查找指定账号下该请求模型对应的 BYOK 目录项（用于同步快速预筛）。
    pub fn resolve_for_account(&self, account_id: &str, requested: &str) -> Option<KiloModelEntry> {
        let trimmed = requested.trim();
        if trimmed.is_empty() {
            return None;
        }
        let lower = trimmed.to_ascii_lowercase();
        let pub_id = canonical_public_model_id(trimmed);

        let guard = self.per_account.read();
        if let Some(cached) = guard.get(account_id) {
            if cached.fetched_at.elapsed() < MODEL_CATALOG_TTL {
                return cached
                    .by_wire
                    .get(&lower)
                    .or_else(|| cached.by_public.get(&pub_id))
                    .cloned();
            }
        }
        self.static_by_wire
            .get(&lower)
            .or_else(|| self.static_by_public.get(&pub_id))
            .cloned()
    }

    /// 供 `Provider::account_supports_model` 在调度锁内无副作用快速过滤：
    /// - 账号已有未过期实测目录时，严格按实测目录判定；
    /// - 冷启动或 TTL 过期尚无实测目录时，快速拦截已确认非 BYOK 变体与非 OpenAI 模型，
    ///   对其他合理 OpenAI 模型放行进入 `chat_native -> ensure_verified_model()` 触发单飞 `/api/v1/models` 核验。
    pub fn account_supports_model(&self, account_id: &str, requested: &str) -> bool {
        let trimmed = requested.trim();
        if trimmed.is_empty() {
            return false;
        }
        let lower = trimmed.to_ascii_lowercase();
        let pub_id = canonical_public_model_id(trimmed);

        let guard = self.per_account.read();
        if let Some(cached) = guard.get(account_id) {
            if cached.fetched_at.elapsed() < MODEL_CATALOG_TTL {
                return cached.by_wire.contains_key(&lower) || cached.by_public.contains_key(&pub_id);
            }
        }
        drop(guard);

        if is_known_non_byok_openai_variant(trimmed) {
            return false;
        }
        self.static_by_wire.contains_key(&lower)
            || self.static_by_public.contains_key(&pub_id)
            || looks_like_openai_model_id(trimmed)
    }

    /// 供 `Provider::list_models` 返回对外模型列表（仅合并**未过期**账号的实测 BYOK 模型 + 静态核心 BYOK 基线）。
    pub fn list_public_models(&self) -> Vec<ModelInfo> {
        let mut merged: BTreeMap<String, KiloModelEntry> = self.static_by_public.clone();
        let guard = self.per_account.read();
        for cached in guard.values() {
            if cached.fetched_at.elapsed() >= MODEL_CATALOG_TTL {
                continue;
            }
            for (k, v) in &cached.by_public {
                merged.entry(k.clone()).or_insert_with(|| v.clone());
            }
        }
        merged.values().map(KiloModelEntry::to_model_info).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_live_models_shape_and_excludes_non_byok_fast_variants() {
        let raw = serde_json::json!({
            "data": [
                {
                    "id": "openai/gpt-6.3-astra",
                    "name": "OpenAI: GPT-6.3 Astra",
                    "context_length": 1050000,
                    "supported_parameters": ["reasoning", "tools", "tool_choice"],
                    "architecture": {"input_modalities": ["file", "image", "text", "audio", "pdf"]},
                    "top_provider": {"context_length": 1050000, "max_completion_tokens": 128000},
                    "opencode": {
                        "ai_sdk_provider": "openai",
                        "reasoning_options": [{"type": "effort", "values": ["low", "medium", "high", "xhigh", "max"]}]
                    },
                    "hasUserByokAvailable": true
                },
                {
                    "id": "openai/gpt-6.3-astra-fast",
                    "name": "OpenAI: GPT-6.3 Astra Fast",
                    "context_length": 1050000,
                    "supported_parameters": ["temperature", "tools"],
                    "hasUserByokAvailable": false
                },
                {
                    "id": "anthropic/claude-opus-4.6",
                    "name": "Anthropic Claude",
                    "hasUserByokAvailable": false
                },
                {
                    "id": "~openai/gpt-astra-latest",
                    "name": "GPT Astra Latest",
                    "context_length": 1050000,
                    "alias_target": "openai/gpt-6.3-astra",
                    "opencode": {"ai_sdk_provider": "openai"},
                    "hasUserByokAvailable": true
                }
            ]
        });
        let parsed = parse_byok_models_catalog(raw.to_string().as_bytes()).unwrap();
        assert_eq!(parsed.len(), 2);
        assert_eq!(parsed[0].wire_id, "openai/gpt-6.3-astra");
        assert_eq!(parsed[0].public_id, "gpt-6.3-astra");
        assert!(!parsed[0].supports_temperature);
        assert!(parsed[0].supports_prompt_cache_breakpoint());
        assert_eq!(parsed[1].wire_id, "~openai/gpt-astra-latest");
        assert!(!parsed[1].supports_prompt_cache_breakpoint());

        let reg = AccountModelRegistry::new();
        reg.update_account("acct-1", parsed);
        assert!(reg.account_supports_model("acct-1", "gpt-6.3-astra"));
        assert!(reg.account_supports_model("acct-1", "openai/gpt-6.3-astra"));
        assert!(reg.account_supports_model("acct-1", "~openai/gpt-astra-latest"));
        assert!(!reg.account_supports_model("acct-1", "gpt-6.3-astra-fast"));
        assert!(!reg.account_supports_model("acct-1", "openai/gpt-6.3-astra-fast"));
    }

    #[test]
    fn cold_start_allows_other_openai_byok_models_and_excludes_audio_and_fast_variants() {
        let reg = AccountModelRegistry::new();
        // 冷启动未拉取目录前，除静态 Astra 外，其他真实 BYOK OpenAI 模型（含 gpt-5.4-pro / gpt-5.5-pro）
        // 必须放行以进入 ensure_verified_model 触发单飞目录拉取；非 BYOK fast / gpt-6-pro / audio / 竞品模型快速拒接。
        assert!(reg.account_supports_model("acct-cold", "gpt-5.4"));
        assert!(reg.account_supports_model("acct-cold", "gpt-5.5-pro"));
        assert!(reg.account_supports_model("acct-cold", "gpt-5.4-pro"));
        assert!(reg.account_supports_model("acct-cold", "gpt-5.2-pro"));
        assert!(reg.account_supports_model("acct-cold", "openai/gpt-6.2-sol"));
        assert!(!reg.account_supports_model("acct-cold", "gpt-6.3-astra-fast"));
        assert!(!reg.account_supports_model("acct-cold", "openai/gpt-6.3-astra-fast"));
        assert!(!reg.account_supports_model("acct-cold", "gpt-6.3-astra-pro"));
        assert!(!reg.account_supports_model("acct-cold", "openai/gpt-6.3-astra-pro"));
        assert!(!reg.account_supports_model("acct-cold", "gpt-audio"));
        assert!(!reg.account_supports_model("acct-cold", "claude-opus-4-6"));

        // 音频输出模型（output_modalities 含 audio）必须被目录解析排除
        let raw = serde_json::json!({
            "data": [
                {
                    "id": "openai/gpt-audio",
                    "name": "GPT Audio",
                    "context_length": 128000,
                    "architecture": {"input_modalities": ["text", "audio"], "output_modalities": ["text", "audio"]},
                    "opencode": {"ai_sdk_provider": "openai"},
                    "hasUserByokAvailable": true
                },
                {
                    "id": "openai/gpt-5.4-pro",
                    "name": "GPT-5.4 Pro",
                    "context_length": 400000,
                    "architecture": {"input_modalities": ["text", "image"], "output_modalities": ["text"]},
                    "opencode": {"ai_sdk_provider": "openai"},
                    "hasUserByokAvailable": true
                }
            ]
        });
        let parsed = parse_byok_models_catalog(raw.to_string().as_bytes()).unwrap();
        assert_eq!(parsed.len(), 1);
        assert_eq!(parsed[0].public_id, "gpt-5.4-pro");
        assert_eq!(parsed[0].max_completion_tokens, 80_000, "缺少 max_completion_tokens 应回退 ceil(context_length * 0.2)");

        // prompt_cache_breakpoint 数值解析对齐官方算法
        assert!(supports_prompt_cache_breakpoint_for_wire_id("openai/gpt-6.3-astra"));
        assert!(supports_prompt_cache_breakpoint_for_wire_id("openai/gpt-5.6-mini"));
        assert!(supports_prompt_cache_breakpoint_for_wire_id("openai/gpt-5.10"));
        assert!(supports_prompt_cache_breakpoint_for_wire_id("openai/gpt-7"));
        assert!(!supports_prompt_cache_breakpoint_for_wire_id("openai/gpt-5.5"));
        assert!(!supports_prompt_cache_breakpoint_for_wire_id("~openai/gpt-astra-latest"));
    }
}
