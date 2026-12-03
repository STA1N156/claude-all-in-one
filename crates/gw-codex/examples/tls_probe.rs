use serde_json::json;

use gw_codex::rewrite::{encode_http_body, rewrite, TargetTransport};
use gw_codex::transport::http;
use gw_codex::transport::ws::WsConnection;
use gw_codex::transport::TransportConfig;
use gw_codex::CodexIdentity;

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut args = std::env::args().skip(1);
    let ws_url = args.next().expect("需要 WebSocket URL");
    let http_url = args.next().expect("需要 HTTP URL");
    let ca = args.next().expect("需要 CA 文件");
    let identity = CodexIdentity {
        installation_id: "0b39d0be-574e-4339-8196-4bb1e323271e".to_owned(),
        originator: "codex_exec".to_owned(),
        client_version: "0.170.0".to_owned(),
        os_type: "Debian".to_owned(),
        os_version: "13.0.0".to_owned(),
        arch: "x86_64".to_owned(),
        terminal: "xterm-256color".to_owned(),
        timezone: "Etc/UTC".to_owned(),
        home_dir: "/root".to_owned(),
    };
    let turn = json!({
        "installation_id": identity.installation_id,
        "session_id": "session-tls",
        "thread_id": "thread-tls",
        "turn_id": "turn-tls",
        "request_kind": "turn"
    });
    let body = json!({
        "model": "gpt-6.2-sol",
        "stream": true,
        "input": [],
        "client_metadata": {
            "x-codex-installation-id": identity.installation_id,
            "session_id": "session-tls",
            "thread_id": "thread-tls",
            "turn_id": "turn-tls",
            "x-codex-turn-metadata": turn.to_string()
        }
    })
    .to_string();
    let headers = vec![
        ("session-id".to_owned(), "session-tls".to_owned()),
        ("thread-id".to_owned(), "thread-tls".to_owned()),
        ("x-client-request-id".to_owned(), "thread-tls".to_owned()),
        ("x-codex-turn-metadata".to_owned(), turn.to_string()),
    ];
    let config = TransportConfig {
        ca_certificate: Some(ca.into()),
        ..TransportConfig::default()
    };
    let rewritten = rewrite(
        &body,
        &headers,
        TargetTransport::WsHandshake,
        &identity,
        "acct-golden-0000",
        "fake-token",
    )?;
    let mut ws = WsConnection::connect(&ws_url, rewritten.headers, &config).await?;
    ws.close().await;

    let rewritten = rewrite(
        &body,
        &headers,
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
    println!("TLS probe 完成");
    Ok(())
}
