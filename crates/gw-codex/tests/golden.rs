use serde::Deserialize;
use serde_json::Value;
use sha2::{Digest, Sha256};

use gw_codex::rewrite::{encode_http_body, rewrite, TargetTransport};
use gw_codex::vendor::headers::{
    DEFAULT_EXCLUDE, DEFAULT_EXCLUDE_STREAM_FIELDS, DEFAULT_HTTP_ACCEPT_ENCODING,
    RESPONSES_WEBSOCKETS_BETA,
};
use gw_codex::{CodexIdentity, RewrittenRequest};

#[derive(Debug, Deserialize)]
struct CaptureRecord {
    kind: String,
    #[serde(default)]
    headers: Vec<(String, String)>,
    body: Option<String>,
    text: Option<String>,
}

impl CaptureRecord {
    fn json_text(&self) -> Option<&str> {
        self.body.as_deref().or(self.text.as_deref())
    }
}

struct Scenario {
    records: Vec<CaptureRecord>,
    identity: CodexIdentity,
    changed_identity: CodexIdentity,
    account_id: String,
    access_token: String,
}

#[test]
fn s1_text_sol_matches_01773_golden() {
    check_scenario(include_str!("fixtures/s1_text_sol.jsonl"));
}

#[test]
fn s2_http_fallback_matches_01773_golden_and_zstd_round_trip() {
    let scenario = Scenario::load(include_str!("fixtures/s2_http_fallback_sol.jsonl"));
    let http = scenario.record("http");
    let raw = http.json_text().unwrap();
    let compressed = encode_http_body(raw.as_bytes());
    let decoded = zstd::bulk::decompress(&compressed, raw.len() + 1024).unwrap();
    assert_eq!(String::from_utf8(decoded).unwrap(), raw);
    check_loaded_scenario(scenario);
}

#[test]
fn s3_tool_frames_match_01773_golden() {
    check_scenario(include_str!("fixtures/s3_tool_sol.jsonl"));
}

#[test]
fn s4_non_lite_frames_match_01773_golden() {
    check_scenario(include_str!("fixtures/s4_text_gpt55.jsonl"));
}

fn check_scenario(fixture: &str) {
    check_loaded_scenario(Scenario::load(fixture));
}

fn check_loaded_scenario(scenario: Scenario) {
    let handshake = scenario.record("ws_handshake");
    let handshake_body = scenario
        .records
        .iter()
        .find(|record| {
            record.kind == "ws_frame"
                && record
                    .json_text()
                    .and_then(|raw| serde_json::from_str::<Value>(raw).ok())
                    .and_then(|body| body.get("generate").and_then(Value::as_bool))
                    == Some(false)
        })
        .or_else(|| scenario.records.iter().find(|record| record.kind == "http"))
        .expect("每组抓包都有可用于握手元数据的请求体");
    check_request(
        &scenario,
        handshake,
        handshake_body,
        TargetTransport::WsHandshake,
    );
    for record in &scenario.records {
        let transport = match record.kind.as_str() {
            "http" => TargetTransport::Http,
            "ws_frame" => TargetTransport::WsFrame,
            _ => continue,
        };
        check_request(&scenario, record, record, transport);
    }
}

fn check_request(
    scenario: &Scenario,
    header_record: &CaptureRecord,
    body_record: &CaptureRecord,
    transport: TargetTransport,
) {
    let raw = body_record.json_text().unwrap();
    let original = rewrite(
        raw,
        &header_record.headers,
        transport,
        &scenario.identity,
        &scenario.account_id,
        &scenario.access_token,
    )
    .unwrap();
    assert_01773_sanitized(&original, &scenario.identity, transport);
    assert_transport_headers_dropped(header_record, &original);
    assert_preserved_ids(header_record, &original);

    let changed = rewrite(
        raw,
        &header_record.headers,
        transport,
        &scenario.changed_identity,
        &scenario.account_id,
        &scenario.access_token,
    )
    .unwrap();
    assert_01773_sanitized(&changed, &scenario.changed_identity, transport);
    assert_changed_identity_applied(raw, &changed, &scenario.changed_identity);
    assert_transport_headers_dropped(header_record, &changed);
    assert_preserved_ids(header_record, &changed);

    // 二次改写必须严格幂等（包括 body 和 headers）。
    let repeated = rewrite(
        &changed.body,
        &changed.headers,
        transport,
        &scenario.changed_identity,
        &scenario.account_id,
        &scenario.access_token,
    )
    .unwrap();
    assert_eq!(changed.body, repeated.body);
    assert_eq!(changed.headers, repeated.headers);
}

fn assert_01773_sanitized(
    output: &RewrittenRequest,
    identity: &CodexIdentity,
    transport: TargetTransport,
) {
    assert!(
        !output.body.to_ascii_lowercase().contains("/home/codex"),
        "body 不得含 /home/codex 水印"
    );
    assert!(
        !output.body.to_ascii_lowercase().contains("/users/codex"),
        "body 不得含 /Users/codex 水印"
    );
    assert!(
        !output.body.contains("github.com/device-"),
        "body 不得含 github.com/device- 水印"
    );

    let body: Value = serde_json::from_str(&output.body).unwrap();
    if let Some(turn_raw) = body
        .pointer("/client_metadata/x-codex-turn-metadata")
        .and_then(Value::as_str)
    {
        let turn: Value = serde_json::from_str(turn_raw).unwrap();
        assert_eq!(turn["installation_id"], identity.installation_id);
        if turn.get("analytics_enabled").is_some() {
            assert_eq!(
                turn["analytics_enabled"], false,
                "默认必须关闭 analytics_enabled"
            );
        }
        if turn.get("sandbox").is_some() && turn["sandbox_mode"] != "danger-full-access" {
            assert_eq!(turn["sandbox"], identity.sandbox_name());
        }
        if let Some(agent_name) = turn.get("agent_name").and_then(Value::as_str) {
            assert!(agent_name == "/root" || agent_name.starts_with("/root/"));
        }
    }

    match transport {
        TargetTransport::WsFrame => {
            assert!(output.headers.is_empty());
        }
        TargetTransport::WsHandshake => {
            assert_eq!(
                header(&output.headers, "x-codex-installation-id"),
                Some(identity.installation_id.as_str())
            );
            assert_eq!(
                header(&output.headers, "x-codex-exclude-stream-fields"),
                Some(DEFAULT_EXCLUDE_STREAM_FIELDS)
            );
            assert_eq!(
                header(&output.headers, "x-codex-exclude"),
                Some(DEFAULT_EXCLUDE)
            );
            assert_eq!(
                header(&output.headers, "openai-beta"),
                Some(RESPONSES_WEBSOCKETS_BETA)
            );
            assert_eq!(header(&output.headers, "x-oai-attestation"), None);

            // 验证 0.178.0 WS 关键头序：originator -> version -> x-codex-exclude-stream-fields ->
            // x-codex-exclude -> ... -> x-codex-routing-hint -> openai-beta ->
            // x-codex-installation-id -> sec-websocket-extensions
            let names: Vec<&str> = output.headers.iter().map(|(k, _)| k.as_str()).collect();
            let pos = |n: &str| names.iter().position(|k| *k == n).unwrap_or_else(|| panic!("缺少 WS 头 {n}: {names:?}"));
            assert!(pos("originator") < pos("version"));
            assert!(pos("version") < pos("x-codex-exclude-stream-fields"));
            assert!(pos("x-codex-exclude-stream-fields") < pos("x-codex-exclude"));
            assert!(pos("x-codex-routing-hint") < pos("openai-beta"));
            assert!(pos("openai-beta") < pos("x-codex-installation-id"));
            assert!(pos("x-codex-installation-id") < pos("sec-websocket-extensions"));

            // WS 握手头 x-codex-turn-metadata 恒为 prewarm 形态
            if let Some(hdr_turn_raw) = header(&output.headers, "x-codex-turn-metadata") {
                let turn: Value = serde_json::from_str(hdr_turn_raw).unwrap();
                assert_eq!(turn["request_kind"], "prewarm");
                assert_eq!(turn["turn_id"], "");
                assert_eq!(turn["analytics_enabled"], false);
                assert!(turn.get("root_turn_id").is_none());
                assert!(turn.get("turn_trigger").is_none());
                assert!(turn.get("workspaces").is_none());
                assert!(turn.get("turn_started_at_unix_ms").is_none());
            }
        }
        TargetTransport::Http => {
            assert_eq!(
                header(&output.headers, "x-codex-installation-id"),
                Some(identity.installation_id.as_str())
            );
            assert_eq!(
                header(&output.headers, "x-codex-exclude-stream-fields"),
                Some(DEFAULT_EXCLUDE_STREAM_FIELDS)
            );
            assert_eq!(
                header(&output.headers, "x-codex-exclude"),
                Some(DEFAULT_EXCLUDE)
            );
            assert_eq!(
                header(&output.headers, "accept-encoding"),
                Some(DEFAULT_HTTP_ACCEPT_ENCODING)
            );
            let names: Vec<&str> = output.headers.iter().map(|(k, _)| k.as_str()).collect();
            let pos = |n: &str| names.iter().position(|k| *k == n).unwrap_or_else(|| panic!("缺少 HTTP 头 {n}: {names:?}"));
            assert!(pos("version") < pos("x-codex-exclude-stream-fields"));
            assert!(pos("x-codex-exclude-stream-fields") < pos("x-codex-exclude"));
            assert!(pos("x-codex-routing-hint") < pos("x-codex-installation-id"));
            assert!(pos("user-agent") < pos("accept-encoding"));
        }
    }
}

fn assert_changed_identity_applied(raw: &str, changed: &RewrittenRequest, identity: &CodexIdentity) {
    let raw_body: Value = serde_json::from_str(raw).unwrap();
    let out_body: Value = serde_json::from_str(&changed.body).unwrap();
    if let Some(turn_raw) = raw_body
        .pointer("/client_metadata/x-codex-turn-metadata")
        .and_then(Value::as_str)
    {
        let raw_turn: Value = serde_json::from_str(turn_raw).unwrap();
        let out_turn_raw = out_body
            .pointer("/client_metadata/x-codex-turn-metadata")
            .and_then(Value::as_str)
            .unwrap();
        let out_turn: Value = serde_json::from_str(out_turn_raw).unwrap();
        assert_eq!(out_turn["installation_id"], identity.installation_id);
        if let Some(raw_ws) = raw_turn.get("workspaces").and_then(Value::as_object) {
            let out_ws = out_turn["workspaces"].as_object().unwrap();
            for (path, ws_val) in raw_ws {
                let name = path
                    .trim_end_matches(['/', '\\'])
                    .rsplit(['/', '\\'])
                    .next()
                    .unwrap();
                let expected_path = format!("{}/src/{name}", identity.home_dir.trim_end_matches('/'));
                assert!(
                    out_ws.contains_key(&expected_path),
                    "workspace 应映射到 {expected_path}，实际: {:?}",
                    out_ws.keys().collect::<Vec<_>>()
                );
                if let Some(remotes) = ws_val.get("associated_remote_urls").and_then(Value::as_object) {
                    let out_remotes = out_ws[&expected_path]["associated_remote_urls"]
                        .as_object()
                        .unwrap();
                    for (k, raw_remote) in remotes {
                        let out_remote = out_remotes[k].as_str().unwrap();
                        assert!(out_remote.starts_with("https://github.com/"));
                        assert!(!out_remote.contains("device-"), "不得含 device- 水印: {out_remote}");
                        let repo_name = raw_remote
                            .as_str()
                            .unwrap()
                            .trim_end_matches('/')
                            .trim_end_matches(".git")
                            .rsplit(['/', ':'])
                            .next()
                            .unwrap();
                        assert!(out_remote.ends_with(&format!("/{repo_name}.git")));
                    }
                }
            }
        }
    }
    if xml_tag_content(raw, "cwd").is_some() {
        let out_cwd = xml_tag_content(&changed.body, "cwd").unwrap();
        assert!(out_cwd.starts_with(&format!("{}/src/", identity.home_dir.trim_end_matches('/'))));
    }
    if xml_tag_content(raw, "root").is_some() {
        let out_root = xml_tag_content(&changed.body, "root").unwrap();
        assert!(
            out_root.starts_with(&format!("{}/src/", identity.home_dir.trim_end_matches('/'))),
            "<root> 也必须与 <cwd> 一致映射: {out_root}"
        );
    }
    if xml_tag_content(raw, "shell").is_some() {
        assert_eq!(
            xml_tag_content(&changed.body, "shell").as_deref(),
            Some(identity.shell_name())
        );
    }
    if xml_tag_content(raw, "timezone").is_some() {
        assert_eq!(
            xml_tag_content(&changed.body, "timezone").as_deref(),
            Some(identity.timezone.as_str())
        );
    }
    // 确认未使用旧版 8hex device- 哈希命名空间
    let old_hash: String = Sha256::digest(identity.installation_id.as_bytes())[..4]
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    assert!(!changed.body.contains(&format!("device-{old_hash}")));
}

fn assert_preserved_ids(header_record: &CaptureRecord, changed: &RewrittenRequest) {
    if changed.headers.is_empty() {
        return;
    }
    for name in [
        "session-id",
        "thread-id",
        "x-client-request-id",
        "x-codex-window-id",
        "x-codex-turn-state",
    ] {
        if let Some(expected) = header(&header_record.headers, name) {
            assert_eq!(header(&changed.headers, name), Some(expected));
        }
    }
}

fn assert_transport_headers_dropped(header_record: &CaptureRecord, output: &RewrittenRequest) {
    for name in ["host", "content-length", "sec-websocket-key"] {
        assert_eq!(header(&output.headers, name), None);
        if header(&header_record.headers, name).is_some() {
            assert!(
                output
                    .dropped_headers
                    .iter()
                    .any(|dropped| dropped.eq_ignore_ascii_case(name)),
                "丢弃头列表缺少 {name}"
            );
        }
    }
}

fn xml_tag_content(text: &str, tag: &str) -> Option<String> {
    let open = format!("<{tag}>");
    let close = format!("</{tag}>");
    let start = text.find(&open)? + open.len();
    let end = text[start..].find(&close)? + start;
    Some(text[start..end].to_owned())
}

impl Scenario {
    fn load(fixture: &str) -> Self {
        let records: Vec<CaptureRecord> = fixture
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        let handshake = records
            .iter()
            .find(|record| record.kind == "ws_handshake")
            .unwrap();
        let identity = identity_from_handshake(handshake, &records);
        let mut changed_identity = CodexIdentity::generate("golden-changed-device");
        changed_identity.installation_id = "11111111-2222-4333-8444-555555555555".to_owned();
        changed_identity.home_dir = "/home/fixed-device".to_owned();
        changed_identity.os_type = "Ubuntu".to_owned();
        changed_identity.os_version = "24.04".to_owned();
        changed_identity.arch = "x86_64".to_owned();
        changed_identity.terminal = "VTE/7600".to_owned();
        changed_identity.timezone = "Asia/Singapore".to_owned();
        let account_id = header(&handshake.headers, "chatgpt-account-id")
            .unwrap()
            .to_owned();
        let access_token = header(&handshake.headers, "authorization")
            .unwrap()
            .strip_prefix("Bearer ")
            .unwrap()
            .to_owned();
        Self {
            records,
            identity,
            changed_identity,
            account_id,
            access_token,
        }
    }

    fn record(&self, kind: &str) -> &CaptureRecord {
        self.records
            .iter()
            .find(|record| record.kind == kind)
            .unwrap()
    }
}

fn identity_from_handshake(handshake: &CaptureRecord, records: &[CaptureRecord]) -> CodexIdentity {
    let user_agent = header(&handshake.headers, "user-agent").unwrap();
    let (originator, rest) = user_agent.split_once('/').unwrap();
    let (client_version, rest) = rest.split_once(" (").unwrap();
    let (os_and_arch, rest) = rest.split_once(") ").unwrap();
    let (os, arch) = os_and_arch.split_once("; ").unwrap();
    let (os_type, os_version) = os.rsplit_once(' ').unwrap();
    let terminal = rest.split(' ').next().unwrap();
    let turn = header(&handshake.headers, "x-codex-turn-metadata").unwrap();
    let turn: Value = serde_json::from_str(turn).unwrap();
    let timezone = records
        .iter()
        .filter_map(CaptureRecord::json_text)
        .find_map(|raw| xml_tag_content(raw, "timezone"))
        .unwrap();
    CodexIdentity {
        installation_id: turn["installation_id"].as_str().unwrap().to_owned(),
        originator: originator.to_owned(),
        client_version: client_version.to_owned(),
        os_type: os_type.to_owned(),
        os_version: os_version.to_owned(),
        arch: arch.to_owned(),
        terminal: terminal.to_owned(),
        timezone,
        home_dir: "/home/dev".to_owned(),
    }
}

fn header<'a>(headers: &'a [(String, String)], name: &str) -> Option<&'a str> {
    headers
        .iter()
        .find(|(candidate, _)| candidate.eq_ignore_ascii_case(name))
        .map(|(_, value)| value.as_str())
}

#[test]
fn real_01780_cli_wire_captures_match_gw_codex_contract() {
    let fixture: Value = serde_json::from_str(include_str!(
        "fixtures/codex_01780_wire_captures.json"
    ))
    .expect("0.178.0 wire fixture 必为有效 JSON");

    let mut win_identity = CodexIdentity::generate("golden-01780-win");
    win_identity.os_type = "Windows".to_owned();
    win_identity.os_version = "10.0.26300".to_owned();
    win_identity.arch = "x86_64".to_owned();
    win_identity.terminal = "WindowsTerminal".to_owned();
    win_identity.originator = "codex-tui".to_owned();
    win_identity.client_version = "0.178.0".to_owned();

    // 1) Control-plane & OAuth wire header orders (strip transport-generated host / content-length)
    let hdr_names = |arr: &Value| -> Vec<String> {
        arr.as_array()
            .unwrap()
            .iter()
            .map(|pair| pair[0].as_str().unwrap().to_ascii_lowercase())
            .filter(|k| !matches!(k.as_str(), "host" | "content-length"))
            .collect()
    };
    assert_eq!(
        hdr_names(&fixture["oauth_token"]["headers"]),
        vec![
            "content-type",
            "originator",
            "user-agent",
            "accept",
            "accept-encoding",
        ]
    );
    assert_eq!(
        fixture["oauth_token"]["body"]["refresh_reason"].as_str(),
        Some("proactive_expiry")
    );
    assert_eq!(
        hdr_names(&fixture["wham_accounts_check"]["headers"]),
        vec![
            "user-agent",
            "authorization",
            "chatgpt-account-id",
            "accept",
            "accept-encoding",
        ]
    );
    assert_eq!(
        hdr_names(&fixture["codex_models"]["headers"]),
        vec![
            "version",
            "authorization",
            "chatgpt-account-id",
            "originator",
            "user-agent",
            "accept",
            "accept-encoding",
        ]
    );
    assert_eq!(
        hdr_names(&fixture["wham_usage"]["headers"]),
        vec![
            "user-agent",
            "authorization",
            "chatgpt-account-id",
            "accept",
            "accept-encoding",
        ]
    );
    assert_eq!(
        hdr_names(&fixture["wham_rate_limit_reset_credits"]["headers"]),
        vec![
            "user-agent",
            "authorization",
            "chatgpt-account-id",
            "accept",
            "accept-encoding",
        ]
    );
    // Steady-state 0.178.0 codex/models & wham/usage carry full suffixed User-Agent matching identity.user_agent()
    let models_ua = fixture["codex_models"]["headers"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p[0].as_str().unwrap().eq_ignore_ascii_case("user-agent"))
        .unwrap()[1]
        .as_str()
        .unwrap();
    assert_eq!(models_ua, win_identity.user_agent());

    // 2) HTTP POST fallback (non-Lite gpt-5.4 with stream_options + Lite gpt-5.6-sol with additional_tools)
    for (label, section_key, expect_lite, expect_stream_options) in [
        ("http_gpt54", "http_gpt54_zstd", false, true),
        ("http_gpt56_sol_lite", "http_gpt56_sol_lite_zstd", true, false),
    ] {
        let sec = &fixture[section_key];
        assert_eq!(sec["content_encoding"].as_str(), Some("zstd"));
        let raw_body = sec["body"].as_str().unwrap();
        let captured_headers: Vec<(String, String)> = sec["headers"]
            .as_array()
            .unwrap()
            .iter()
            .map(|p| (p[0].as_str().unwrap().to_owned(), p[1].as_str().unwrap().to_owned()))
            .collect();

        // Feed genuine 0.178.0 captured request through rewrite(TargetTransport::Http)
        let rewritten = rewrite(
            raw_body,
            &captured_headers,
            TargetTransport::Http,
            &win_identity,
            "acct_01780_golden",
            "tok_01780_golden",
        )
        .unwrap_or_else(|e| panic!("{label} HTTP rewrite 失败: {e}"));

        // Compare header order against real 0.178.0 capture (accounting for x-codex-installation-id
        // which official client adds for chatgpt.com and omits only on 127.0.0.1)
        let captured_order: Vec<String> = captured_headers
            .iter()
            .map(|(k, _)| k.to_ascii_lowercase())
            .filter(|k| !matches!(k.as_str(), "host" | "content-length"))
            .collect();
        let rewritten_without_inst: Vec<String> = rewritten
            .headers
            .iter()
            .map(|(k, _)| k.to_ascii_lowercase())
            .filter(|k| k != "x-codex-installation-id")
            .collect();
        assert_eq!(
            rewritten_without_inst, captured_order,
            "{label} HTTP 头序偏离 0.178.0 真实抓包"
        );
        // Verify x-codex-installation-id is placed right after x-codex-routing-hint (client.rs:2355)
        let rh_pos = rewritten
            .headers
            .iter()
            .position(|(k, _)| k == "x-codex-routing-hint")
            .unwrap();
        let inst_pos = rewritten
            .headers
            .iter()
            .position(|(k, _)| k == "x-codex-installation-id")
            .unwrap();
        assert_eq!(inst_pos, rh_pos + 1, "{label} installation-id 位置错误");

        // Verify Lite header & stream_options presence match capture
        let has_lite_hdr = header(&rewritten.headers, "x-openai-internal-codex-responses-lite")
            == Some("true");
        assert_eq!(has_lite_hdr, expect_lite, "{label} lite header mismatch");
        let parsed_body: Value = serde_json::from_str(&rewritten.body).unwrap();
        assert_eq!(
            parsed_body.get("stream_options").is_some(),
            expect_stream_options,
            "{label} stream_options mismatch"
        );
        // Verify zstd level-3 streaming round-trip
        let zstd_bytes = encode_http_body(rewritten.body.as_bytes());
        let decoded = zstd::stream::decode_all(zstd_bytes.as_slice()).unwrap();
        assert_eq!(String::from_utf8(decoded).unwrap(), rewritten.body);
    }

    // 3) WS Upgrade + prewarm + formal turn 1 + turn 2 (non-Lite gpt-5.5 & Lite gpt-5.6-sol)
    for (label, section_key, is_lite) in [
        ("ws_gpt55", "ws_gpt55_non_lite", false),
        ("ws_gpt56_sol_lite", "ws_gpt56_sol_lite", true),
    ] {
        let sec = &fixture[section_key];
        let upgrade_headers: Vec<(String, String)> = sec["upgrade_headers"]
            .as_array()
            .unwrap()
            .iter()
            .map(|p| (p[0].as_str().unwrap().to_owned(), p[1].as_str().unwrap().to_owned()))
            .collect();
        let frames: Vec<&str> = sec["frames"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_str().unwrap())
            .collect();
        assert_eq!(frames.len(), 3, "{label} 应含 prewarm + turn1 + turn2");

        // Prewarm frame check
        let prewarm_val: Value = serde_json::from_str(frames[0]).unwrap();
        assert_eq!(prewarm_val["generate"], false);
        if is_lite {
            assert_eq!(prewarm_val["input"].as_array().unwrap().len(), 0);
            assert!(prewarm_val.get("tools").is_none());
            assert_eq!(prewarm_val["parallel_tool_calls"], false);
            assert_eq!(prewarm_val["reasoning"]["context"], "all_turns");
            assert_eq!(
                prewarm_val["client_metadata"]["ws_request_header_x_openai_internal_codex_responses_lite"],
                "true"
            );
        } else {
            assert_eq!(prewarm_val["input"].as_array().unwrap().len(), 1);
            assert!(prewarm_val.get("tools").is_some());
        }

        // WS handshake rewrite check
        let rewritten_hs = rewrite(
            frames[0],
            &upgrade_headers,
            TargetTransport::WsHandshake,
            &win_identity,
            "acct_01780_golden",
            "tok_01780_golden",
        )
        .unwrap_or_else(|e| panic!("{label} WS handshake rewrite 失败: {e}"));
        let hs_names: Vec<&str> = rewritten_hs.headers.iter().map(|(k, _)| k.as_str()).collect();
        assert_eq!(
            hs_names,
            vec![
                "Connection",
                "Upgrade",
                "Sec-WebSocket-Version",
                "chatgpt-account-id",
                "authorization",
                "user-agent",
                "originator",
                "version",
                "x-codex-exclude-stream-fields",
                "x-codex-exclude",
                "x-codex-beta-features",
                "x-client-request-id",
                "session-id",
                "thread-id",
                "x-codex-window-id",
                "x-codex-turn-metadata",
                "x-codex-routing-hint",
                "openai-beta",
                "x-codex-installation-id",
                "sec-websocket-extensions",
            ],
            "{label} WS handshake 头序偏离 0.178.0 契约"
        );

        // Formal frames pass through rewrite(WsFrame) + translate_request cleanly
        for (idx, frame_raw) in frames.iter().enumerate() {
            let rw = rewrite(
                frame_raw,
                &upgrade_headers,
                TargetTransport::WsFrame,
                &win_identity,
                "acct_01780_golden",
                "tok_01780_golden",
            )
            .unwrap_or_else(|e| panic!("{label} frame[{idx}] rewrite 失败: {e}"));
            let v: Value = serde_json::from_str(&rw.body).unwrap();
            assert_eq!(
                v["client_metadata"]["x-codex-installation-id"].as_str(),
                Some(win_identity.installation_id.as_str())
            );
            assert_eq!(
                v["client_metadata"]["guardian_credits_requested"].as_str(),
                Some("true")
            );
        }
    }
}

#[test]
fn translator_strips_stream_options_without_summary_and_rejects_pco_retention() {
    use gw_codex::translator::{
        translate_request, DerivedSessionIds, TranslateOptions,
    };

    let identity = CodexIdentity::generate("golden-01780-stream-opts");
    let ids = DerivedSessionIds {
        session_id: "019a0000-0000-7000-8000-000000000001".to_owned(),
        thread_id: "019a0000-0000-7000-8000-000000000001".to_owned(),
        prompt_cache_key: "019a0000-0000-7000-8000-000000000001".to_owned(),
        window_id: "019a0000-0000-7000-8000-000000000001:0".to_owned(),
        context_window_id: "019a0000-0000-7000-8000-000000000002".to_owned(),
        session_created_at_ms: 1_797_660_000_000,
        active_turn_started_at_ms: Some(1_797_660_000_100),
        remapped: false,
        switched_account: false,
        account_switched: false,
        cold_session: false,
        generation: 1,
        client_mode: None,
    };

    // 1) Without reasoning.summary (gpt-5.5), stream_options must be omitted AND prompt_cache_options.retention stripped
    let dirty = serde_json::json!({
        "model": "gpt-5.5",
        "stream": true,
        "reasoning": {"effort": "medium"},
        "stream_options": {"reasoning_summary_delivery": "sequential_cutoff"},
        "prompt_cache_options": {"ttl": "30m", "retention": "24h"},
        "input": [{"type": "message", "role": "user", "content": [{"type": "input_text", "text": "hi"}]}]
    });
    let out = translate_request(
        &dirty.to_string(),
        &[("originator".to_owned(), "codex-tui".to_owned())],
        "gpt-5.5",
        "019a0000-0000-7000-8000-000000000099",
        &identity,
        &ids,
        &TranslateOptions::default(),
    )
    .unwrap();
    let parsed: Value = serde_json::from_str(&out.body).unwrap();
    assert!(
        parsed.get("stream_options").is_none(),
        "缺少 reasoning.summary 时不得发出 stream_options"
    );
    assert_eq!(parsed["prompt_cache_options"], serde_json::json!({"ttl": "30m"}));

    // 2) With reasoning.summary="auto" on summary-capable model, stream_options is preserved
    let with_summary = serde_json::json!({
        "model": "gpt-5.5",
        "stream": true,
        "reasoning": {"effort": "medium", "summary": "auto"},
        "stream_options": {"reasoning_summary_delivery": "sequential_cutoff"},
        "input": [{"type": "message", "role": "user", "content": [{"type": "input_text", "text": "hi"}]}]
    });
    let out2 = translate_request(
        &with_summary.to_string(),
        &[("originator".to_owned(), "codex-tui".to_owned())],
        "gpt-5.5",
        "019a0000-0000-7000-8000-000000000098",
        &identity,
        &ids,
        &TranslateOptions::default(),
    )
    .unwrap();
    let parsed2: Value = serde_json::from_str(&out2.body).unwrap();
    assert_eq!(
        parsed2["stream_options"],
        serde_json::json!({"reasoning_summary_delivery": "sequential_cutoff"})
    );
}
