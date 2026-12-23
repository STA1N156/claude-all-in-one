//! 把本轮信息组装成事件。取值依据见 Codex 0.177.3 源码(`analytics/src/reducer.rs`
//! `codex_turn_event_params`、`core/src/turn_timing.rs` 等),要点:
//! - 能从请求 turn-metadata / 请求体看出来的,一律跟请求走(与发往上游的报文一致);
//! - 看不出来的取交互版 codex-tui 默认配置(受信任目录、无插件、未手选推理档与 personality);
//! - `reasoning_effort` 只报**用户手选**的档:请求里的实际档等于模型默认档时报 null;
//! - 六段耗时之和严格等于 `duration_ms`(真 Codex 把截断余数补进最后一段)。

use super::catalog;
use super::events::{
    AppServerClient, CriticalPath, Runtime, ThreadInitializedEvent, ThreadInitializedParams,
    TurnEvent, TurnEventParams,
};
use super::facts::{RequestFacts, SamplingEnd, SamplingObservation};
use super::turns::{TurnRecord, TurnStatus};
use crate::identity::{CodexIdentity, CODEX_DESKTOP_APP_VERSION};

/// 采样之间的空档里，客户端自己的开销估计区间（毫秒）；其余算等工具。
const GAP_OVERHEAD_MIN_MS: u64 = 18;
const GAP_OVERHEAD_SPAN_MS: u64 = 30;
/// 最后一次采样结束到本轮收尾估计区间（毫秒）。
const AFTER_LAST_MIN_MS: u64 = 4;
const AFTER_LAST_SPAN_MS: u64 = 20;
/// 客户端声明的轮开始时刻缺失或时钟不准（超前 / 滞后超过 30 秒）时的估计区间（毫秒）。
const BEFORE_FIRST_MIN_MS: u64 = 90;
const BEFORE_FIRST_SPAN_MS: u64 = 100;
const BEFORE_FIRST_MAX_MS: u64 = 30_000;

/// 轻量级确定性伪随机混洗（SplitMix64），替代固定 `ts % 7` 模运算方波分布。
fn timing_jitter(seed_a: u64, seed_b: &str, min_ms: u64, span_ms: u64) -> u64 {
    let mut x = seed_a ^ 0x9e37_79b9_7f4a_7c15;
    for byte in seed_b.bytes() {
        x = x.wrapping_mul(0xbf58_476d_1ce4_e5b9).wrapping_add(u64::from(byte));
    }
    x = (x ^ (x >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    x = (x ^ (x >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    x ^= x >> 31;
    min_ms + (x % span_ms.max(1))
}

/// 交互版里自带、只计入总数的控制类工具(`is_builtin_control_tool` + `plan.rs:101` `update_plan`)。
const CONTROL_TOOLS: &[&str] = &[
    "view_image",
    "update_plan",
    "request_user_input",
    "request_user_input_async",
    "sleep",
    "current_time",
    "send_message_to_user_async",
    "get_goal",
    "create_goal",
    "update_goal",
];
const SHELL_TOOLS: &[&str] = &["exec_command", "shell", "shell_command", "local_shell"];
const SUBAGENT_TOOLS: &[&str] = &[
    "spawn_agent",
    "send_input",
    "resume_agent",
    "close_agent",
    "stop_agent",
    "send_message",
    "followup_task",
    "wait_agent",
    "interrupt_agent",
    "list_agents",
];

fn app_server_client(identity: &CodexIdentity) -> AppServerClient {
    AppServerClient {
        product_client_id: identity.originator.clone(),
        client_name: identity.originator.clone(),
        client_version: if identity.is_desktop_mode() {
            CODEX_DESKTOP_APP_VERSION.to_owned()
        } else {
            identity.client_version.clone()
        },
        rpc_transport: if identity.is_desktop_mode() {
            "stdio"
        } else {
            "in_process"
        },
        experimental_api_enabled: true,
    }
}

fn runtime(identity: &CodexIdentity) -> Runtime {
    Runtime {
        codex_rs_version: identity.client_version.clone(),
        runtime_os: identity.runtime_os().to_owned(),
        runtime_os_version: identity.os_version.clone(),
        runtime_arch: identity.runtime_arch().to_owned(),
    }
}

fn thread_source(facts: &RequestFacts) -> String {
    facts.meta_str("thread_source").unwrap_or_else(|| "user".to_owned())
}

/// 标题线程、recap 线程是一次性的隐藏线程。
fn is_hidden_thread(facts: &RequestFacts) -> bool {
    matches!(thread_source(facts).as_str(), "thread_title" | "system")
}

/// turn-metadata `history_initialization` → `initialization_mode`（与 translator 共用归一化逻辑）。
fn initialization_mode(facts: &RequestFacts) -> String {
    crate::translator::normalize_initialization_mode(
        facts.meta_str("history_initialization").as_deref(),
    )
    .to_owned()
}

/// turn-metadata `sandbox_mode` → `sandbox_policy`;缺省为受信任目录的 workspace-write。
fn sandbox_policy(facts: &RequestFacts) -> String {
    match facts.meta_str("sandbox_mode").as_deref() {
        Some("read-only") => "read_only",
        Some("danger-full-access") => "full_access",
        Some("external-sandbox") => "external_sandbox",
        _ => "workspace_write",
    }
    .to_owned()
}

fn approval_policy(facts: &RequestFacts) -> &'static str {
    if is_hidden_thread(facts) || facts.meta_str("turn_trigger").as_deref() == Some("exec") {
        "never"
    } else {
        "on-request"
    }
}

fn model(facts: &RequestFacts) -> String {
    facts.meta_str("model").unwrap_or_else(|| facts.model.clone())
}

/// 只报用户手选的推理档:实际档等于模型默认档(或看不出)时为 null。
fn selected_effort(facts: &RequestFacts) -> Option<String> {
    let effective = facts.effort.clone().or_else(|| facts.meta_str("reasoning_effort"))?;
    let default = catalog::defaults(&model(facts)).default_effort;
    (default.as_deref() != Some(effective.as_str())).then_some(effective)
}

fn service_tier(facts: &RequestFacts) -> String {
    match facts.service_tier.as_deref() {
        Some("priority" | "fast") => "fast",
        Some("flex") => "flex",
        _ => "default",
    }
    .to_owned()
}

fn is_worktree(facts: &RequestFacts) -> Option<bool> {
    let in_repo = facts
        .turn_metadata
        .get("workspaces")
        .and_then(serde_json::Value::as_object)
        .is_some_and(|workspaces| !workspaces.is_empty());
    in_repo.then_some(false)
}

pub fn build_thread_initialized(
    identity: &CodexIdentity,
    facts: &RequestFacts,
    created_at_secs: u64,
) -> ThreadInitializedEvent {
    let thread_id = facts.thread_id().unwrap_or_else(|| facts.turn_id.clone());
    ThreadInitializedEvent {
        event_type: "codex_thread_initialized",
        event_params: ThreadInitializedParams {
            session_id: facts.meta_str("session_id").unwrap_or_else(|| thread_id.clone()),
            thread_id,
            app_server_client: app_server_client(identity),
            runtime: runtime(identity),
            model: model(facts),
            ephemeral: is_hidden_thread(facts),
            is_worktree: is_worktree(facts),
            thread_source: Some(thread_source(facts)),
            initialization_mode: initialization_mode(facts),
            subagent_source: None,
            parent_thread_id: None,
            forked_from_thread_id: None,
            created_at: created_at_secs,
        },
    }
}

/// 线程创建时刻(秒):第一轮的开始时刻,没有就用现在。
pub fn thread_created_at_secs(facts: &RequestFacts, now_ms: u64) -> u64 {
    facts
        .meta_u64("turn_started_at_unix_ms")
        .filter(|at| *at <= now_ms)
        .unwrap_or(now_ms)
        / 1000
}

/// 一轮的耗时剖面(毫秒),六段之和 == `duration_ms`。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct TurnTiming {
    pub started_at_ms: u64,
    pub before_first_sampling_ms: u64,
    pub sampling_ms: u64,
    pub between_sampling_overhead_ms: u64,
    pub tool_blocking_ms: u64,
    pub after_last_sampling_ms: u64,
    pub duration_ms: u64,
}

pub fn turn_timing(record: &TurnRecord) -> TurnTiming {
    let samplings = &record.samplings;
    let Some(first) = samplings.first() else {
        return TurnTiming { started_at_ms: record.started_at_ms, ..TurnTiming::default() };
    };
    // 客户端时钟缺失、超前于网关（或差值为 0ms / 超过 30 秒）时，退回自然抖动估计值，
    // 绝不发出 `before_first_sampling_ms = 0`。
    let declared = (record.started_at_ms > 0)
        .then(|| first.started_at_ms.checked_sub(record.started_at_ms))
        .flatten()
        .filter(|ms| *ms > 0 && *ms <= BEFORE_FIRST_MAX_MS);
    let before_first_sampling_ms = declared.unwrap_or_else(|| {
        timing_jitter(
            first.started_at_ms,
            &record.turn_id,
            BEFORE_FIRST_MIN_MS,
            BEFORE_FIRST_SPAN_MS,
        )
    });
    let started_at_ms = first.started_at_ms - before_first_sampling_ms.min(first.started_at_ms);
    let sampling_ms = samplings
        .iter()
        .map(|sampling| sampling.finished_at_ms.saturating_sub(sampling.started_at_ms))
        .sum();
    let (mut overhead, mut blocking) = (0, 0);
    for (idx, pair) in samplings.windows(2).enumerate() {
        let gap = pair[1].started_at_ms.saturating_sub(pair[0].finished_at_ms);
        let est = timing_jitter(
            pair[1].started_at_ms.wrapping_add(idx as u64),
            &record.turn_id,
            GAP_OVERHEAD_MIN_MS,
            GAP_OVERHEAD_SPAN_MS,
        );
        let gap_overhead = gap.min(est);
        overhead += gap_overhead;
        blocking += gap - gap_overhead;
    }
    let after_last_sampling_ms = timing_jitter(
        record.last_finished_at_ms(),
        &record.turn_id,
        AFTER_LAST_MIN_MS,
        AFTER_LAST_SPAN_MS,
    );
    let duration_ms =
        before_first_sampling_ms + sampling_ms + overhead + blocking + after_last_sampling_ms;
    TurnTiming {
        started_at_ms,
        before_first_sampling_ms,
        sampling_ms,
        between_sampling_overhead_ms: overhead,
        tool_blocking_ms: blocking,
        after_last_sampling_ms,
        duration_ms,
    }
}

/// 各类工具调用次数(真 Codex 按客户端实际执行的条目计;网关只看得到模型发起的调用,
/// code-mode `exec` 单元里嵌套执行的命令看不到,会少计)。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ToolCounts {
    pub total: usize,
    pub shell_command: usize,
    pub file_change: usize,
    pub mcp_tool_call: usize,
    pub dynamic_tool_call: usize,
    pub subagent_tool_call: usize,
    pub web_search: usize,
    pub image_generation: usize,
}

pub fn tool_counts(record: &TurnRecord) -> ToolCounts {
    let mut counts = ToolCounts::default();
    for call in record.tool_calls() {
        let name = call.name.as_deref().unwrap_or_default();
        let namespace = call.namespace.as_deref().unwrap_or_default();
        let bucket = match call.item_type.as_str() {
            "web_search_call" => Some(&mut counts.web_search),
            "image_generation_call" => Some(&mut counts.image_generation),
            "local_shell_call" => Some(&mut counts.shell_command),
            "function_call" | "custom_tool_call" => {
                if namespace.starts_with("mcp__") || name.starts_with("mcp__") {
                    Some(&mut counts.mcp_tool_call)
                } else if matches!(name, "exec" | "wait") {
                    // code-mode 的 exec / wait 处理器各算一次 dynamic tool call。
                    Some(&mut counts.dynamic_tool_call)
                } else if SHELL_TOOLS.contains(&name) {
                    Some(&mut counts.shell_command)
                } else if name == "apply_patch" {
                    Some(&mut counts.file_change)
                } else if SUBAGENT_TOOLS.contains(&name) {
                    Some(&mut counts.subagent_tool_call)
                } else if CONTROL_TOOLS.contains(&name)
                    || matches!(namespace, "notes" | "history")
                    || name.starts_with("notes::")
                    || name.starts_with("history::")
                {
                    // 控制类工具（含 update_plan、notes::*、history::*）只计入总数。
                    counts.total += 1;
                    None
                } else {
                    // tool_search 等不计数。
                    None
                }
            }
            _ => None,
        };
        if let Some(bucket) = bucket {
            *bucket += 1;
            counts.total += 1;
        }
    }
    counts
}

/// 失败的轮不发:网关遇到上游失败会换号重试,客户端那一轮通常并没有失败。
pub fn build_turn_event(identity: &CodexIdentity, record: &TurnRecord) -> Option<TurnEvent> {
    let status = match record.status {
        TurnStatus::Completed => "completed",
        TurnStatus::Interrupted => "interrupted",
        TurnStatus::Failed => return None,
    };
    let facts = &record.first;
    let timing = turn_timing(record);
    let counts = tool_counts(record);
    let sum = |pick: fn(&SamplingObservation) -> u64| -> i64 {
        record.samplings.iter().map(pick).sum::<u64>() as i64
    };
    let input_tokens = sum(|s| s.input_tokens);
    let output_tokens = sum(|s| s.output_tokens);
    let total_tokens = record
        .samplings
        .iter()
        .map(|s| s.total_tokens.unwrap_or(s.input_tokens + s.output_tokens))
        .sum::<u64>() as i64;
    let sandbox_policy = sandbox_policy(facts);
    let sandbox_network_access = sandbox_policy == "full_access";
    // 客户端主动断开(用户按 Esc)时,真 Codex 记下中断请求的时刻。
    let interrupt_at = record
        .samplings
        .last()
        .filter(|last| last.end == SamplingEnd::ClientAborted)
        .map(|last| last.finished_at_ms);
    let model = model(facts);
    Some(TurnEvent {
        event_type: "codex_turn_event",
        event_params: TurnEventParams {
            critical_path: CriticalPath::disabled(),
            session_id: facts.meta_str("session_id").unwrap_or_else(|| record.thread_id.clone()),
            thread_id: record.thread_id.clone(),
            turn_id: record.turn_id.clone(),
            active_plugin_ids_at_turn_start: Some(Vec::new()),
            voice_session_id: None,
            root_turn_id: Some(facts.meta_str("root_turn_id").unwrap_or_else(|| record.turn_id.clone())),
            turn_trigger: facts.meta_str("turn_trigger"),
            codex_turn_source: None,
            submission_type: None,
            app_server_client: app_server_client(identity),
            runtime: runtime(identity),
            ephemeral: is_hidden_thread(facts),
            thread_source: Some(thread_source(facts)),
            initialization_mode: initialization_mode(facts),
            subagent_source: None,
            parent_thread_id: None,
            model_provider: "openai".to_owned(),
            sandbox_policy: Some(sandbox_policy),
            reasoning_effort: selected_effort(facts),
            reasoning_summary: facts.summary.clone().filter(|summary| summary != "none"),
            service_tier: service_tier(facts),
            approval_policy: approval_policy(facts).to_owned(),
            approvals_reviewer: if facts.turn_metadata.get("auto_review_enabled")
                == Some(&serde_json::Value::Bool(true))
            {
                "auto_review".to_owned()
            } else {
                "user".to_owned()
            },
            guardian_v2_enabled: false,
            multi_agent_version: catalog::defaults(&model)
                .multi_agent_version
                .unwrap_or_else(|| "v2".to_owned()),
            sandbox_network_access,
            collaboration_mode: Some("default".to_owned()),
            personality: None,
            workspace_kind: facts.meta_str("workspace_kind"),
            model: Some(model),
            num_input_images: facts.trailing_user_images,
            image_preparations: Vec::new(),
            is_first_turn: record.is_first_turn,
            status: Some(status.to_owned()),
            explicit_client_interrupt_requested_at_ms: interrupt_at,
            turn_error: None,
            codex_error_kind: None,
            codex_error_subreason: None,
            codex_error_http_status_code: None,
            usage_limit_window_minutes: None,
            steer_count: Some(0),
            used_dictation: None,
            total_tool_call_count: Some(counts.total),
            shell_command_count: Some(counts.shell_command),
            file_change_count: Some(counts.file_change),
            mcp_tool_call_count: Some(counts.mcp_tool_call),
            dynamic_tool_call_count: Some(counts.dynamic_tool_call),
            subagent_tool_call_count: Some(counts.subagent_tool_call),
            web_search_count: Some(counts.web_search),
            image_generation_count: Some(counts.image_generation),
            input_tokens: Some(input_tokens),
            cached_input_tokens: Some(sum(|s| s.cached_input_tokens)),
            cache_write_input_tokens: Some(sum(|s| s.cache_write_input_tokens)),
            output_tokens: Some(output_tokens),
            reasoning_output_tokens: Some(sum(|s| s.reasoning_output_tokens)),
            total_tokens: Some(total_tokens),
            before_first_sampling_ms: Some(timing.before_first_sampling_ms),
            sampling_ms: Some(timing.sampling_ms),
            compaction_ms: Some(0),
            between_sampling_overhead_ms: Some(timing.between_sampling_overhead_ms),
            tool_blocking_ms: Some(timing.tool_blocking_ms),
            after_last_sampling_ms: Some(timing.after_last_sampling_ms),
            sampling_request_count: Some(record.samplings.len()),
            sampling_retry_count: Some(0),
            tools_change_count: Some(0),
            duration_ms: Some(timing.duration_ms),
            started_at: Some(timing.started_at_ms / 1000),
            completed_at: Some((timing.started_at_ms + timing.duration_ms) / 1000),
        },
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::analytics::facts::ToolCall;
    use serde_json::json;

    fn facts(meta: serde_json::Value) -> RequestFacts {
        RequestFacts {
            model: "gpt-6.2-sol".to_owned(),
            turn_id: "tu".to_owned(),
            turn_metadata: meta.as_object().unwrap().clone(),
            ..Default::default()
        }
    }

    fn call(item_type: &str, name: Option<&str>, namespace: Option<&str>) -> ToolCall {
        ToolCall {
            item_type: item_type.to_owned(),
            name: name.map(str::to_owned),
            namespace: namespace.map(str::to_owned),
        }
    }

    fn record(samplings: Vec<SamplingObservation>, status: TurnStatus) -> TurnRecord {
        TurnRecord {
            thread_id: "th".to_owned(),
            turn_id: "tu".to_owned(),
            first: facts(json!({"thread_id": "th", "turn_trigger": "user", "sandbox_mode": "workspace-write"})),
            status,
            started_at_ms: 1_000_000,
            samplings,
            is_first_turn: true,
        }
    }

    fn sampling(start: u64, end: u64) -> SamplingObservation {
        let mut sampling = SamplingObservation::new(start);
        sampling.finished_at_ms = end;
        sampling.end = SamplingEnd::Completed;
        sampling
    }

    #[test]
    fn timing_phases_sum_to_duration() {
        let turn = record(vec![sampling(1_000_150, 1_003_000), sampling(1_005_000, 1_006_000)], TurnStatus::Completed);
        let timing = turn_timing(&turn);
        assert_eq!(timing.before_first_sampling_ms, 150);
        assert_eq!(timing.sampling_ms, 2_850 + 1_000);
        assert_eq!(timing.between_sampling_overhead_ms + timing.tool_blocking_ms, 2_000);
        assert!(timing.between_sampling_overhead_ms < 50);
        assert_eq!(
            timing.before_first_sampling_ms
                + timing.sampling_ms
                + timing.between_sampling_overhead_ms
                + timing.tool_blocking_ms
                + timing.after_last_sampling_ms,
            timing.duration_ms
        );
        assert_eq!(timing.started_at_ms, 1_000_000);
    }

    #[test]
    fn skewed_client_clock_falls_back_to_estimate() {
        let mut turn = record(vec![sampling(9_000_000, 9_000_500)], TurnStatus::Completed);
        turn.started_at_ms = 1_000;
        let timing = turn_timing(&turn);
        assert!(timing.before_first_sampling_ms > 0 && timing.before_first_sampling_ms < 200);
        assert_eq!(timing.started_at_ms, 9_000_000 - timing.before_first_sampling_ms);

        // 客户端时钟超前或缺失（started_at_ms == 0 或等于首采样时刻）不得退化为 0ms。
        for bad_start in [0, 9_000_000, 9_000_500] {
            let mut ahead = record(vec![sampling(9_000_000, 9_000_500)], TurnStatus::Completed);
            ahead.started_at_ms = bad_start;
            let t = turn_timing(&ahead);
            assert!(
                t.before_first_sampling_ms >= BEFORE_FIRST_MIN_MS && t.before_first_sampling_ms < 200,
                "bad_start={bad_start} got {}",
                t.before_first_sampling_ms
            );
        }
    }

    #[test]
    fn runtime_os_and_arch_never_emit_distro_or_arm64() {
        let mut ubuntu = CodexIdentity::generate("u");
        ubuntu.os_type = "Ubuntu".to_owned();
        ubuntu.arch = "x86_64".to_owned();
        let rt_u = runtime(&ubuntu);
        assert_eq!(rt_u.runtime_os, "linux");
        assert_eq!(rt_u.runtime_arch, "x86_64");

        let mut mac = CodexIdentity::generate("m");
        mac.os_type = "Mac OS".to_owned();
        mac.arch = "arm64".to_owned();
        let rt_m = runtime(&mac);
        assert_eq!(rt_m.runtime_os, "macos");
        assert_eq!(rt_m.runtime_arch, "aarch64");
    }

    #[test]
    fn tool_counts_follow_codex_categories() {
        let mut first = sampling(1_000_100, 1_000_200);
        first.tool_calls = vec![
            call("custom_tool_call", Some("exec"), Some("functions")),
            call("function_call", Some("wait"), Some("functions")),
            call("function_call", Some("view_image"), None),
            call("function_call", Some("update_plan"), None),
            call("function_call", Some("write_note"), Some("notes")),
            call("function_call", Some("history::read_item"), None),
            call("custom_tool_call", Some("apply_patch"), None),
            call("function_call", Some("exec_command"), None),
            call("function_call", Some("read"), Some("mcp__workspace")),
            call("web_search_call", None, None),
        ];
        let counts = tool_counts(&record(vec![first], TurnStatus::Completed));
        assert_eq!(counts.dynamic_tool_call, 2);
        assert_eq!(counts.file_change, 1);
        assert_eq!(counts.shell_command, 1);
        assert_eq!(counts.mcp_tool_call, 1);
        assert_eq!(counts.web_search, 1);
        assert_eq!(
            counts.total, 10,
            "view_image / update_plan / notes::* / history::* 均计入控制工具总数"
        );
    }

    #[test]
    fn effort_is_reported_only_when_user_picked_a_non_default() {
        let mut default = facts(json!({"model": "gpt-6.2-sol"}));
        default.effort = Some("low".to_owned());
        assert_eq!(selected_effort(&default), None);
        let mut picked = default.clone();
        picked.effort = Some("high".to_owned());
        assert_eq!(selected_effort(&picked).as_deref(), Some("high"));
    }

    #[test]
    fn metadata_mappings() {
        let danger = facts(json!({"sandbox_mode": "danger-full-access", "history_initialization": "cold_resume"}));
        assert_eq!(sandbox_policy(&danger), "full_access");
        assert_eq!(initialization_mode(&danger), "resumed");
        for (raw, expected) in [
            ("warm_resume", "resumed"),
            ("cold_resume", "resumed"),
            ("resumed", "resumed"),
            ("warm_fork", "forked"),
            ("cold_fork", "forked"),
            ("forked", "forked"),
            ("new", "new"),
            ("none", "new"),
        ] {
            assert_eq!(
                initialization_mode(&facts(json!({"history_initialization": raw}))),
                expected,
                "history_initialization={raw}"
            );
        }
        assert_eq!(sandbox_policy(&facts(json!({}))), "workspace_write");
        let title = facts(json!({"thread_source": "thread_title"}));
        assert!(is_hidden_thread(&title));
        assert_eq!(approval_policy(&title), "never");
        assert_eq!(approval_policy(&facts(json!({"turn_trigger": "user"}))), "on-request");
        let mut fast = facts(json!({}));
        fast.service_tier = Some("priority".to_owned());
        assert_eq!(service_tier(&fast), "fast");
    }

    #[test]
    fn failed_turns_are_not_reported_and_aborts_carry_interrupt_time() {
        let identity = CodexIdentity::generate("t");
        assert!(build_turn_event(&identity, &record(vec![sampling(1, 2)], TurnStatus::Failed)).is_none());
        let mut aborted = sampling(1_000_100, 1_000_900);
        aborted.end = SamplingEnd::ClientAborted;
        let event = build_turn_event(&identity, &record(vec![aborted], TurnStatus::Interrupted)).unwrap();
        assert_eq!(event.event_params.status.as_deref(), Some("interrupted"));
        assert_eq!(event.event_params.explicit_client_interrupt_requested_at_ms, Some(1_000_900));
        assert_eq!(event.event_params.turn_trigger.as_deref(), Some("user"));
    }

    #[test]
    fn slice3_b20_full_access_network_workspace_kind_tokens_and_optional_wire_keys() {
        let identity = CodexIdentity::generate("b20");
        let mut s = sampling(1_000_100, 1_000_600);
        s.input_tokens = 120;
        s.cached_input_tokens = 40;
        s.cache_write_input_tokens = 15;
        s.output_tokens = 30;
        s.reasoning_output_tokens = 10;
        s.total_tokens = Some(165);
        let rec = TurnRecord {
            thread_id: "th-b20".to_owned(),
            turn_id: "tu-b20".to_owned(),
            first: facts(json!({
                "thread_id": "th-b20",
                "turn_trigger": "user",
                "sandbox_mode": "danger-full-access",
                "workspace_kind": "git_repo"
            })),
            status: TurnStatus::Completed,
            started_at_ms: 1_000_000,
            samplings: vec![s],
            is_first_turn: true,
        };
        let event = build_turn_event(&identity, &rec).unwrap();
        assert_eq!(event.event_params.sandbox_policy.as_deref(), Some("full_access"));
        assert!(event.event_params.sandbox_network_access);
        assert_eq!(event.event_params.workspace_kind.as_deref(), Some("git_repo"));
        assert_eq!(event.event_params.cache_write_input_tokens, Some(15));
        assert_eq!(event.event_params.total_tokens, Some(165));
        assert_eq!(event.event_params.used_dictation, None);
        let serialized = serde_json::to_value(&event).unwrap();
        let params = serialized["event_params"].as_object().unwrap();
        assert!(!params.contains_key("used_dictation"));
        assert!(!params.contains_key("critical_path_incomplete_reasons"));
    }
}
