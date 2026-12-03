use serde::Deserialize;
use serde_json::Value;
use sha2::{Digest, Sha256};

use gw_codex::rewrite::{encode_http_body, rewrite, TargetTransport};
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
fn s1_text_sol_matches_golden() {
    check_scenario(include_str!("fixtures/s1_text_sol.jsonl"));
}

#[test]
fn s2_http_fallback_matches_golden_and_zstd_round_trip() {
    let scenario = Scenario::load(include_str!("fixtures/s2_http_fallback_sol.jsonl"));
    let http = scenario.record("http");
    let raw = http.json_text().unwrap();
    let compressed = encode_http_body(raw.as_bytes());
    let decoded = zstd::bulk::decompress(&compressed, raw.len() + 1024).unwrap();
    assert_eq!(String::from_utf8(decoded).unwrap(), raw);
    check_loaded_scenario(scenario);
}

#[test]
fn s3_tool_frames_match_golden() {
    check_scenario(include_str!("fixtures/s3_tool_sol.jsonl"));
}

#[test]
fn s4_non_lite_frames_match_golden() {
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
    assert_body_bytes(&original, raw);
    if transport == TargetTransport::WsFrame {
        assert!(original.headers.is_empty());
    } else {
        assert_eq!(
            original.headers,
            without_transport_headers(&header_record.headers)
        );
    }
    assert_transport_headers_dropped(header_record, &original);

    let changed = rewrite(
        raw,
        &header_record.headers,
        transport,
        &scenario.changed_identity,
        &scenario.account_id,
        &scenario.access_token,
    )
    .unwrap();
    let replacements = identity_replacements(raw, &scenario.changed_identity);
    let expected_changed = apply_replacements(raw, &replacements);
    assert_body_bytes(&changed, &expected_changed);
    if transport != TargetTransport::WsFrame {
        let expected_headers = without_transport_headers(&header_record.headers)
            .into_iter()
            .map(|(name, value)| {
                let value = match name.to_ascii_lowercase().as_str() {
                    "user-agent" => scenario.changed_identity.user_agent(),
                    "originator" => scenario.changed_identity.originator.clone(),
                    "version" => scenario.changed_identity.client_version.clone(),
                    "x-codex-turn-metadata" => apply_replacements(&value, &replacements),
                    _ => value.clone(),
                };
                (name.clone(), value)
            })
            .collect::<Vec<_>>();
        assert_eq!(changed.headers, expected_headers);
    }
    assert_transport_headers_dropped(header_record, &changed);

    let repeated = rewrite(
        raw,
        &header_record.headers,
        transport,
        &scenario.changed_identity,
        &scenario.account_id,
        &scenario.access_token,
    )
    .unwrap();
    assert_eq!(changed, repeated);
    assert_preserved_ids(header_record, &changed);
}

fn assert_body_bytes(actual: &RewrittenRequest, expected: &str) {
    let actual = actual.body.as_str();
    if actual != expected {
        let offset = actual
            .bytes()
            .zip(expected.bytes())
            .position(|(left, right)| left != right)
            .unwrap_or(actual.len().min(expected.len()));
        let start = offset.saturating_sub(80);
        let actual_snippet =
            String::from_utf8_lossy(&actual.as_bytes()[start..actual.len().min(offset + 160)]);
        let expected_snippet =
            String::from_utf8_lossy(&expected.as_bytes()[start..expected.len().min(offset + 160)]);
        panic!(
            "JSON 字节或字段顺序不一致，首个差异偏移 {offset}，实际长度 {}，预期长度 {}\n实际片段：{actual_snippet}\n预期片段：{expected_snippet}",
            actual.len(),
            expected.len()
        );
    }
}

fn assert_preserved_ids(header_record: &CaptureRecord, changed: &RewrittenRequest) {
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

fn without_transport_headers(headers: &[(String, String)]) -> Vec<(String, String)> {
    headers
        .iter()
        .filter(|(name, _)| {
            !matches!(
                name.to_ascii_lowercase().as_str(),
                "host" | "content-length" | "sec-websocket-key"
            )
        })
        .cloned()
        .collect()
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

fn identity_replacements(raw: &str, changed: &CodexIdentity) -> Vec<(String, String)> {
    let body: Value = serde_json::from_str(raw).unwrap();
    let mut replacements = Vec::new();
    if let Some(turn) = body["client_metadata"]["x-codex-turn-metadata"].as_str() {
        let turn: Value = serde_json::from_str(turn).unwrap();
        if let Some(old) = turn["installation_id"].as_str() {
            replacements.push((old.to_owned(), changed.installation_id.clone()));
        }
        if let Some(workspaces) = turn["workspaces"].as_object() {
            for (path, workspace) in workspaces {
                let name = path
                    .trim_end_matches(['/', '\\'])
                    .rsplit(['/', '\\'])
                    .next()
                    .unwrap();
                let mapped_path = format!("{}/src/{name}", changed.home_dir.trim_end_matches('/'));
                replacements.push((path.clone(), mapped_path.clone()));
                // 任务只改写 cwd，filesystem 中声明客户端真实权限范围的 root 必须保留。
                replacements.push((
                    format!("<root>{mapped_path}</root>"),
                    format!("<root>{path}</root>"),
                ));
                if let Some(remotes) = workspace["associated_remote_urls"].as_object() {
                    for remote in remotes.values().filter_map(Value::as_str) {
                        let name = remote
                            .trim_end_matches('/')
                            .trim_end_matches(".git")
                            .rsplit(['/', ':'])
                            .next()
                            .unwrap();
                        let namespace = Sha256::digest(changed.installation_id.as_bytes())[..4]
                            .iter()
                            .map(|byte| format!("{byte:02x}"))
                            .collect::<String>();
                        replacements.push((
                            remote.to_owned(),
                            format!("https://github.com/device-{namespace}/{name}.git"),
                        ));
                    }
                }
            }
        }
    }
    if let Some(timezone) = xml_tag_content(raw, "timezone") {
        replacements.push((timezone, changed.timezone.clone()));
    }
    replacements
}

fn apply_replacements(raw: &str, replacements: &[(String, String)]) -> String {
    let mut output = raw.to_owned();
    for (old, new) in replacements {
        output = output.replace(old, new);
    }
    output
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
        home_dir: turn["agent_name"].as_str().unwrap().to_owned(),
    }
}

fn header<'a>(headers: &'a [(String, String)], name: &str) -> Option<&'a str> {
    headers
        .iter()
        .find(|(candidate, _)| candidate.eq_ignore_ascii_case(name))
        .map(|(_, value)| value.as_str())
}
