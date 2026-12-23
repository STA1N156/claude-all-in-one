//! `codex/analytics-events/events` 的两种事件,字段与顺序照抄 Codex 0.177.3
//! (`codex-rs/analytics/src/events.rs` 的 `ThreadInitializedEventParams` / `CodexTurnEventParams`,
//! serde 按声明顺序序列化;`critical_path_*` 来自 `#[serde(flatten)]`,排最前)。
//! `Option` 字段没有 `skip_serializing_if`,缺省时输出 `null`,与真 Codex 一致。

use serde::Serialize;

/// POST 体:`{"events":[...]}`。真 Codex 这两种事件各自单独发(golden 抓包每次一条)。
#[derive(Debug, Serialize)]
pub struct TrackEventsRequest<T: Serialize> {
    pub events: [T; 1],
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct AppServerClient {
    pub product_client_id: String,
    pub client_name: String,
    pub client_version: String,
    pub rpc_transport: &'static str,
    pub experimental_api_enabled: bool,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct Runtime {
    pub codex_rs_version: String,
    pub runtime_os: String,
    pub runtime_os_version: String,
    pub runtime_arch: String,
}

#[derive(Debug, Serialize)]
pub struct ThreadInitializedEvent {
    pub event_type: &'static str,
    pub event_params: ThreadInitializedParams,
}

#[derive(Debug, Serialize)]
pub struct ThreadInitializedParams {
    pub thread_id: String,
    pub session_id: String,
    pub app_server_client: AppServerClient,
    pub runtime: Runtime,
    pub model: String,
    pub ephemeral: bool,
    pub is_worktree: Option<bool>,
    pub thread_source: Option<String>,
    pub initialization_mode: String,
    pub subagent_source: Option<String>,
    pub parent_thread_id: Option<String>,
    pub forked_from_thread_id: Option<String>,
    pub created_at: u64,
}

#[derive(Debug, Serialize)]
pub struct TurnEvent {
    pub event_type: &'static str,
    pub event_params: TurnEventParams,
}

/// `critical_path_*`:默认关闭时状态为 `"disabled"`、其余全为 null。
#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct CriticalPath {
    pub critical_path_status: &'static str,
    pub critical_path_duration_ms: Option<u64>,
    pub critical_path_inference_ms: Option<u64>,
    pub critical_path_sampling_ms: Option<u64>,
    pub critical_path_sampling_engine_ttft_ms: Option<u64>,
    pub critical_path_sampling_engine_generation_ms: Option<u64>,
    pub critical_path_compaction_ms: Option<u64>,
    pub critical_path_auto_review_ms: Option<u64>,
    pub critical_path_auto_review_overhead_ms: Option<u64>,
    pub critical_path_user_wait_ms: Option<u64>,
    pub critical_path_tools_ms: Option<u64>,
    pub critical_path_overhead_ms: Option<u64>,
    pub critical_path_unknown_ms: Option<u64>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub critical_path_incomplete_reasons: Vec<String>,
}

impl CriticalPath {
    pub fn disabled() -> Self {
        Self {
            critical_path_status: "disabled",
            critical_path_duration_ms: None,
            critical_path_inference_ms: None,
            critical_path_sampling_ms: None,
            critical_path_sampling_engine_ttft_ms: None,
            critical_path_sampling_engine_generation_ms: None,
            critical_path_compaction_ms: None,
            critical_path_auto_review_ms: None,
            critical_path_auto_review_overhead_ms: None,
            critical_path_user_wait_ms: None,
            critical_path_tools_ms: None,
            critical_path_overhead_ms: None,
            critical_path_unknown_ms: None,
            critical_path_incomplete_reasons: Vec::new(),
        }
    }
}

#[derive(Debug, Serialize)]
pub struct TurnEventParams {
    #[serde(flatten)]
    pub critical_path: CriticalPath,
    pub thread_id: String,
    pub session_id: String,
    pub turn_id: String,
    pub active_plugin_ids_at_turn_start: Option<Vec<String>>,
    pub voice_session_id: Option<String>,
    pub root_turn_id: Option<String>,
    pub turn_trigger: Option<String>,
    pub codex_turn_source: Option<String>,
    pub submission_type: Option<String>,
    pub app_server_client: AppServerClient,
    pub runtime: Runtime,
    pub ephemeral: bool,
    pub thread_source: Option<String>,
    pub initialization_mode: String,
    pub subagent_source: Option<String>,
    pub parent_thread_id: Option<String>,
    pub model: Option<String>,
    pub model_provider: String,
    pub sandbox_policy: Option<String>,
    pub reasoning_effort: Option<String>,
    pub reasoning_summary: Option<String>,
    pub service_tier: String,
    pub approval_policy: String,
    pub approvals_reviewer: String,
    pub guardian_v2_enabled: bool,
    pub multi_agent_version: String,
    pub sandbox_network_access: bool,
    pub collaboration_mode: Option<String>,
    pub personality: Option<String>,
    pub workspace_kind: Option<String>,
    pub num_input_images: usize,
    pub image_preparations: Vec<serde_json::Value>,
    pub is_first_turn: bool,
    pub status: Option<String>,
    pub explicit_client_interrupt_requested_at_ms: Option<u64>,
    pub turn_error: Option<serde_json::Value>,
    pub codex_error_kind: Option<String>,
    pub codex_error_subreason: Option<String>,
    pub codex_error_http_status_code: Option<u16>,
    pub usage_limit_window_minutes: Option<u16>,
    pub steer_count: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub used_dictation: Option<bool>,
    pub total_tool_call_count: Option<usize>,
    pub shell_command_count: Option<usize>,
    pub file_change_count: Option<usize>,
    pub mcp_tool_call_count: Option<usize>,
    pub dynamic_tool_call_count: Option<usize>,
    pub subagent_tool_call_count: Option<usize>,
    pub web_search_count: Option<usize>,
    pub image_generation_count: Option<usize>,
    pub input_tokens: Option<i64>,
    pub cached_input_tokens: Option<i64>,
    pub cache_write_input_tokens: Option<i64>,
    pub output_tokens: Option<i64>,
    pub reasoning_output_tokens: Option<i64>,
    pub total_tokens: Option<i64>,
    pub before_first_sampling_ms: Option<u64>,
    pub sampling_ms: Option<u64>,
    pub compaction_ms: Option<u64>,
    pub between_sampling_overhead_ms: Option<u64>,
    pub tool_blocking_ms: Option<u64>,
    pub after_last_sampling_ms: Option<u64>,
    pub sampling_request_count: Option<usize>,
    pub sampling_retry_count: Option<usize>,
    pub tools_change_count: Option<usize>,
    pub duration_ms: Option<u64>,
    pub started_at: Option<u64>,
    pub completed_at: Option<u64>,
}
