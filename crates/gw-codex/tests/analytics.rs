//! 统计事件与真 Codex 抓包（`fixtures/analytics_s3_tool_sol.json`）对照：
//! 字段集合与顺序逐个一致、null 的位置一致、由请求 turn-metadata 决定的值一致，
//! 且覆盖 `0.177.3` 版本号、`runtime_os`/`runtime_arch` 合法值与非零耗时校验。

use gw_codex::analytics::{
    build_thread_initialized, build_turn_event, RequestFacts, SamplingEnd, SamplingObservation,
    TurnTracker,
};
use gw_codex::identity::{CodexClientMode, CODEX_CLIENT_VERSION, CODEX_DESKTOP_APP_VERSION};
use gw_codex::CodexIdentity;
use serde_json::Value;

fn golden(event_type: &str) -> (String, Value) {
    let fixture: Value = serde_json::from_str(include_str!("fixtures/analytics_s3_tool_sol.json")).unwrap();
    let raw = fixture["bodies"][event_type].as_str().unwrap().to_owned();
    let mut value: Value = serde_json::from_str(&raw).unwrap();
    // 抓包样本取自旧版，键序与字段契约不变，版本号按当前 0.177.3 基线对齐比对。
    if let Some(params) = value.pointer_mut("/events/0/event_params") {
        if let Some(client) = params.get_mut("app_server_client") {
            client["client_version"] = Value::String(CODEX_CLIENT_VERSION.to_owned());
        }
        if let Some(rt) = params.get_mut("runtime") {
            rt["codex_rs_version"] = Value::String(CODEX_CLIENT_VERSION.to_owned());
        }
    }
    (raw, value)
}

/// s3 抓包里第一个正式帧的请求体(带 turn-metadata)。
fn formal_frame_body() -> String {
    include_str!("fixtures/s3_tool_sol.jsonl")
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .filter(|record| record["kind"] == "ws_frame")
        .map(|record| record["text"].as_str().unwrap().to_owned())
        .find(|text| !text.contains("\"generate\":false"))
        .unwrap()
}

fn exec_identity() -> CodexIdentity {
    let mut identity = CodexIdentity::generate("analytics-golden");
    identity.originator = "codex_exec".to_owned();
    identity.client_version = CODEX_CLIENT_VERSION.to_owned();
    identity.os_type = "Debian".to_owned();
    identity.os_version = "13.0.0".to_owned();
    identity.arch = "x86_64".to_owned();
    identity
}

/// 按出现顺序列出 JSON 文本里某个对象的键(serde_json::Value 不保序)。
fn ordered_keys(text: &str, path: &[&str]) -> Vec<String> {
    fn walk(value: &serde_json::value::RawValue, path: &[&str]) -> Vec<String> {
        let members = ordered_members(value.get());
        match path.split_first() {
            None => members.into_iter().map(|(key, _)| key).collect(),
            Some((head, rest)) => {
                let (_, child) = members.into_iter().find(|(key, _)| key == head).unwrap();
                walk(&child, rest)
            }
        }
    }
    let raw: Box<serde_json::value::RawValue> = serde_json::from_str(text).unwrap();
    walk(&raw, path)
}

fn ordered_members(text: &str) -> Vec<(String, Box<serde_json::value::RawValue>)> {
    struct Members(Vec<(String, Box<serde_json::value::RawValue>)>);
    impl<'de> serde::Deserialize<'de> for Members {
        fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
            struct Visitor;
            impl<'de> serde::de::Visitor<'de> for Visitor {
                type Value = Members;
                fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                    f.write_str("object")
                }
                fn visit_map<A: serde::de::MapAccess<'de>>(self, mut map: A) -> Result<Members, A::Error> {
                    let mut members = Vec::new();
                    while let Some(entry) = map.next_entry::<String, Box<serde_json::value::RawValue>>()? {
                        members.push(entry);
                    }
                    Ok(Members(members))
                }
            }
            deserializer.deserialize_map(Visitor)
        }
    }
    serde_json::from_str::<Members>(text).unwrap().0
}

fn wrap<T: serde::Serialize>(event: &T) -> String {
    serde_json::to_string(&gw_codex::analytics::events::TrackEventsRequest { events: [event] }).unwrap()
}

#[test]
fn thread_initialized_matches_golden_shape_and_values() {
    let (golden_raw, golden_value) = golden("codex_thread_initialized");
    let facts = RequestFacts::from_body(&formal_frame_body(), "gpt-6.2-sol").unwrap();
    let created_at = golden_value["events"][0]["event_params"]["created_at"].as_u64().unwrap();
    let ours_raw = wrap(&build_thread_initialized(&exec_identity(), &facts, created_at));
    // 键序:顶层、events[0]、event_params、两个嵌套对象。
    let ours_event = ordered_members(&ours_raw)[0].1.get().trim_start_matches('[').trim_end_matches(']').to_owned();
    let golden_event = ordered_members(&golden_raw)[0].1.get().trim_start_matches('[').trim_end_matches(']').to_owned();
    for path in [&[][..], &["event_params"][..], &["event_params", "app_server_client"][..], &["event_params", "runtime"][..]] {
        assert_eq!(ordered_keys(&ours_event, path), ordered_keys(&golden_event, path), "{path:?}");
    }
    // 值:exec 身份下应与抓包完全一致。
    let ours: Value = serde_json::from_str(&ours_raw).unwrap();
    assert_eq!(ours, golden_value);
}

#[test]
fn turn_event_matches_golden_shape_and_request_derived_values() {
    let (golden_raw, golden_value) = golden("codex_turn_event");
    let body = formal_frame_body();
    let facts = RequestFacts::from_body(&body, "gpt-6.2-sol").unwrap();
    // 按抓包复现两次采样:第一次带工具调用,第二次收尾。
    let start = facts.meta_u64("turn_started_at_unix_ms").unwrap();
    let mut tracker = TurnTracker::default();
    let mut first = SamplingObservation::new(start + 136);
    first.finished_at_ms = start + 160;
    first.end = SamplingEnd::Completed;
    first.input_tokens = 1000;
    first.output_tokens = 10;
    // 抓包里 mock 上游回的工具调用被真 Codex 当场拒掉(`unsupported call`),计数为 0;
    // 这里用不计入控制工具总数的 tool_search 代替（0.178.0 plan.rs:101 已将 update_plan 归为 builtin control tool）,
    // 只为让本轮走「有工具调用 → 续一次采样」的路径。
    first.tool_calls.push(gw_codex::analytics::ToolCall {
        item_type: "function_call".to_owned(),
        name: Some("tool_search".to_owned()),
        namespace: None,
    });
    assert!(tracker.record("acct", &facts, first).is_empty());
    let mut second = SamplingObservation::new(start + 196);
    second.finished_at_ms = start + 204;
    second.end = SamplingEnd::Completed;
    second.input_tokens = 1000;
    second.output_tokens = 10;
    let finished = tracker.record("acct", &facts, second);
    assert_eq!(finished.len(), 1);
    let ours_raw = wrap(&build_turn_event(&exec_identity(), &finished[0]).unwrap());

    let ours_event = ordered_members(&ours_raw)[0].1.get().trim_start_matches('[').trim_end_matches(']').to_owned();
    let golden_event = ordered_members(&golden_raw)[0].1.get().trim_start_matches('[').trim_end_matches(']').to_owned();
    for path in [&[][..], &["event_params", "app_server_client"][..], &["event_params", "runtime"][..]] {
        assert_eq!(ordered_keys(&ours_event, path), ordered_keys(&golden_event, path), "{path:?}");
    }
    // 0.177.3 在 codex_error_kind 之后新增了 codex_error_subreason；
    // 0.178.0 在 critical_path_sampling_ms 之后新增了 critical_path_sampling_engine_ttft_ms 与
    // critical_path_sampling_engine_generation_ms（共 80 键，其余键序与抓包完全一致）。
    let mut expected_params_keys = ordered_keys(&golden_event, &["event_params"]);
    let sampling_idx = expected_params_keys
        .iter()
        .position(|k| k == "critical_path_sampling_ms")
        .unwrap();
    expected_params_keys.insert(
        sampling_idx + 1,
        "critical_path_sampling_engine_ttft_ms".to_owned(),
    );
    expected_params_keys.insert(
        sampling_idx + 2,
        "critical_path_sampling_engine_generation_ms".to_owned(),
    );
    let kind_idx = expected_params_keys
        .iter()
        .position(|k| k == "codex_error_kind")
        .unwrap();
    expected_params_keys.insert(kind_idx + 1, "codex_error_subreason".to_owned());
    assert_eq!(expected_params_keys.len(), 80);
    assert_eq!(ordered_keys(&ours_event, &["event_params"]), expected_params_keys);
    let ours: Value = serde_json::from_str(&ours_raw).unwrap();
    let ours = &ours["events"][0]["event_params"];
    let golden = &golden_value["events"][0]["event_params"];
    assert!(ours["critical_path_sampling_engine_ttft_ms"].is_null());
    assert!(ours["critical_path_sampling_engine_generation_ms"].is_null());
    assert!(ours["codex_error_subreason"].is_null());
    // null 的位置与值的类型一致。
    for (key, expected) in golden.as_object().unwrap() {
        let actual = &ours[key];
        assert_eq!(
            std::mem::discriminant(actual),
            std::mem::discriminant(expected),
            "{key}: ours={actual} golden={expected}"
        );
    }
    // 除了网关这边量出来的耗时,其余每个字段都与抓包相等(exec 身份 + exec 的 turn-metadata)。
    const MEASURED: &[&str] = &[
        "before_first_sampling_ms", "sampling_ms", "between_sampling_overhead_ms",
        "tool_blocking_ms", "after_last_sampling_ms", "duration_ms", "completed_at",
    ];
    for (key, expected) in golden.as_object().unwrap() {
        if !MEASURED.contains(&key.as_str()) {
            assert_eq!(&ours[key], expected, "{key}");
        }
    }
    // 耗时:六段(含 compaction_ms)之和等于 duration_ms,与真 Codex 的不变式一致。
    let phases: u64 = MEASURED[..5]
        .iter()
        .chain(&["compaction_ms"])
        .map(|key| ours[*key].as_u64().unwrap())
        .sum();
    assert_eq!(phases, ours["duration_ms"].as_u64().unwrap());
}

#[test]
fn generated_identities_emit_valid_rust_runtime_os_and_arch() {
    let facts = RequestFacts::from_body(&formal_frame_body(), "gpt-6.2-sol").unwrap();
    let mut saw_mac = false;
    let mut saw_win = false;
    for i in 0..32 {
        let identity = CodexIdentity::generate(&format!("analytics-profile-{i}"));
        let event = build_thread_initialized(&identity, &facts, 1_795_007_390);
        assert_eq!(event.event_params.runtime.codex_rs_version, CODEX_CLIENT_VERSION);
        match event.event_params.runtime.runtime_os.as_str() {
            "macos" => saw_mac = true,
            "windows" => saw_win = true,
            other => panic!("新生成账号应输出标准 macos 或 windows runtime_os: {other}"),
        }
        assert!(matches!(
            event.event_params.runtime.runtime_arch.as_str(),
            "x86_64" | "aarch64"
        ));
    }
    assert!(saw_mac && saw_win);
    let mut legacy_mac = CodexIdentity::generate("legacy-mac");
    legacy_mac.os_type = "Mac OS".to_owned();
    legacy_mac.arch = "arm64".to_owned();
    let event = build_thread_initialized(&legacy_mac, &facts, 1_795_007_390);
    assert_eq!(event.event_params.runtime.runtime_os, "macos");
    assert_eq!(event.event_params.runtime.runtime_arch, "aarch64");

    let mut legacy_linux = CodexIdentity::generate("legacy-linux");
    legacy_linux.os_type = "Ubuntu".to_owned();
    legacy_linux.arch = "x86_64".to_owned();
    let event_linux = build_thread_initialized(&legacy_linux, &facts, 1_795_007_390);
    assert_eq!(event_linux.event_params.runtime.runtime_os, "linux");
    assert_eq!(event_linux.event_params.runtime.runtime_arch, "x86_64");
}

#[test]
fn desktop_mode_emits_stdio_rpc_transport_and_desktop_app_version() {
    let facts = RequestFacts::from_body(&formal_frame_body(), "gpt-6.3-astra").unwrap();
    let mut win = CodexIdentity::generate("desktop-analytics-01780");
    win.os_type = "Windows".to_owned();
    win.os_version = "10.0.26300".to_owned();
    win.arch = "x86_64".to_owned();

    let cli_event = build_thread_initialized(&win.for_client_mode(CodexClientMode::Cli), &facts, 1_797_442_101);
    assert_eq!(cli_event.event_params.app_server_client.rpc_transport, "in_process");
    assert_eq!(cli_event.event_params.app_server_client.client_version, CODEX_CLIENT_VERSION);

    let desktop_event =
        build_thread_initialized(&win.for_client_mode(CodexClientMode::Desktop), &facts, 1_797_442_101);
    assert_eq!(desktop_event.event_params.app_server_client.rpc_transport, "stdio");
    assert_eq!(
        desktop_event.event_params.app_server_client.client_version,
        CODEX_DESKTOP_APP_VERSION
    );
    assert_eq!(desktop_event.event_params.runtime.codex_rs_version, CODEX_CLIENT_VERSION);
}
