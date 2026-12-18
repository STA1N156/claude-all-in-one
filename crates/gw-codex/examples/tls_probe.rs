use serde_json::json;

use gw_codex::identity::CODEX_CLIENT_VERSION;
use gw_codex::rewrite::{encode_http_body, rewrite, TargetTransport};
use gw_codex::transport::http;
use gw_codex::transport::ws::WsConnection;
use gw_codex::transport::TransportConfig;
use gw_codex::CodexIdentity;

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut args = std::env::args().skip(1);
    let ws_url = args.next().expect("需要 WebSocket URL（如 wss://127.0.0.1:18443/backend-api/codex/responses）");
    let http_url = args.next().expect("需要 HTTP URL（如 https://127.0.0.1:18443/backend-api/codex/responses）");
    let ca = args.next().filter(|value| !value.is_empty() && value != "none");
    let proxy_url = args.next().filter(|value| !value.is_empty() && value != "none");

    let identity = CodexIdentity {
        installation_id: "0b39d0be-574e-4339-8196-4bb1e323271e".to_owned(),
        originator: "codex_exec".to_owned(),
        client_version: CODEX_CLIENT_VERSION.to_owned(),
        os_type: "Debian".to_owned(),
        os_version: "13.0.0".to_owned(),
        arch: "x86_64".to_owned(),
        terminal: "xterm-256color".to_owned(),
        timezone: "Etc/UTC".to_owned(),
        home_dir: "/home/dev".to_owned(),
    };
    let prewarm_turn = json!({
        "installation_id": identity.installation_id,
        "session_id": "session-tls",
        "thread_id": "thread-tls",
        "turn_id": "",
        "request_kind": "prewarm",
        "analytics_enabled": false,
        "model": "gpt-6.2-sol",
        "reasoning_effort": "medium"
    });
    let formal_turn = json!({
        "installation_id": identity.installation_id,
        "session_id": "session-tls",
        "thread_id": "thread-tls",
        "turn_id": "turn-tls",
        "request_kind": "turn",
        "analytics_enabled": false,
        "model": "gpt-6.2-sol",
        "reasoning_effort": "medium"
    });
    let body = json!({
        "model": "gpt-6.2-sol",
        "stream": true,
        "store": false,
        "include": ["reasoning.encrypted_content"],
        "input": [],
        "client_metadata": {
            "x-codex-installation-id": identity.installation_id,
            "session_id": "session-tls",
            "thread_id": "thread-tls",
            "turn_id": "turn-tls",
            "x-codex-turn-metadata": formal_turn.to_string()
        }
    })
    .to_string();
    let ws_headers = vec![
        ("session-id".to_owned(), "session-tls".to_owned()),
        ("thread-id".to_owned(), "thread-tls".to_owned()),
        ("x-client-request-id".to_owned(), "thread-tls".to_owned()),
        ("x-codex-turn-metadata".to_owned(), prewarm_turn.to_string()),
        ("x-codex-routing-hint".to_owned(), "model=gpt-6.2-sol".to_owned()),
    ];
    let http_headers = vec![
        ("session-id".to_owned(), "session-tls".to_owned()),
        ("thread-id".to_owned(), "thread-tls".to_owned()),
        ("x-client-request-id".to_owned(), "thread-tls".to_owned()),
        ("x-codex-turn-metadata".to_owned(), formal_turn.to_string()),
        ("x-codex-routing-hint".to_owned(), "model=gpt-6.2-sol".to_owned()),
    ];
    let config = TransportConfig {
        ca_certificate: ca.map(Into::into),
        proxy_url,
        ..TransportConfig::default()
    };
    let rewritten = rewrite(
        &body,
        &ws_headers,
        TargetTransport::WsHandshake,
        &identity,
        "acct-golden-0000",
        "fake-token",
    )?;
    let mut ws = WsConnection::connect(&ws_url, rewritten.headers, &config).await?;
    ws.close().await;

    let rewritten = rewrite(
        &body,
        &http_headers,
        TargetTransport::Http,
        &identity,
        "acct-golden-0000",
        "fake-token",
    )?;
    let response = http::post(
        &http_url,
        rewritten.headers,
        encode_http_body(rewritten.body.as_bytes()),
        &config,
    )
    .await?;
    let _ = response.into_bytes().await?;
    println!("TLS probe 完成（WS + HTTP，version={CODEX_CLIENT_VERSION}）");
    Ok(())
}
