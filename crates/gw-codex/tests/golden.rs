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
