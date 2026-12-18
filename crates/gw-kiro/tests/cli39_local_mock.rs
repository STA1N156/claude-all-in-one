//! CLI39 全调用链回环测试；独立 integration 进程内只覆盖 env override。

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use futures::StreamExt;
use gw_core::account::Account;
use gw_core::provider::{CallCtx, ChatRequest, Provider, StreamItem};
use serde_json::{json, Value};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

#[derive(Debug)]
struct Captured {
    path: String,
    headers: BTreeMap<String, String>,
    body: String,
    api_key_auth: bool,
}

impl Captured {
    fn target(&self) -> &str {
        self.headers
            .get("x-amz-target")
            .map(String::as_str)
            .unwrap_or("")
    }

    fn json(&self) -> Value {
        serde_json::from_str(&self.body).unwrap()
    }
}

fn es_frame(headers: &[(&str, &str)], payload: &[u8]) -> Vec<u8> {
    let mut headers_raw = Vec::new();
    for (name, value) in headers {
        headers_raw.push(name.len() as u8);
        headers_raw.extend_from_slice(name.as_bytes());
        headers_raw.push(7);
        headers_raw.extend_from_slice(&(value.len() as u16).to_be_bytes());
        headers_raw.extend_from_slice(value.as_bytes());
    }
    let total_len = (12 + headers_raw.len() + payload.len() + 4) as u32;
    let mut prelude = Vec::new();
    prelude.extend_from_slice(&total_len.to_be_bytes());
    prelude.extend_from_slice(&(headers_raw.len() as u32).to_be_bytes());
    let prelude_crc = gw_kiro::parser::crc::crc32(&prelude);
    let mut message = prelude;
    message.extend_from_slice(&prelude_crc.to_be_bytes());
    message.extend_from_slice(&headers_raw);
    message.extend_from_slice(payload);
    let message_crc = gw_kiro::parser::crc::crc32(&message);
    message.extend_from_slice(&message_crc.to_be_bytes());
    message
}

fn generate_response() -> Vec<u8> {
    let mut body = es_frame(
        &[
            (":event-type", "assistantResponseEvent"),
            (":message-type", "event"),
            (":content-type", "application/json"),
        ],
        br#"{"content":"ok"}"#,
    );
    body.extend(es_frame(
        &[
            (":event-type", "metadataEvent"),
            (":message-type", "event"),
            (":content-type", "application/json"),
        ],
        b"{}",
    ));
    body
}

async fn read_request(stream: &mut tokio::net::TcpStream) -> std::io::Result<Captured> {
    let mut buffer = Vec::new();
    let header_end = loop {
        if let Some(position) = buffer.windows(4).position(|window| window == b"\r\n\r\n") {
            break position + 4;
        }
        let mut chunk = [0_u8; 4096];
        let read = stream.read(&mut chunk).await?;
        if read == 0 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::UnexpectedEof,
                "请求头截断",
            ));
        }
        buffer.extend_from_slice(&chunk[..read]);
    };
    let head = String::from_utf8_lossy(&buffer[..header_end]);
    let mut lines = head.split("\r\n");
    let first = lines.next().unwrap_or_default();
    let path = first
        .split_whitespace()
        .nth(1)
        .unwrap_or_default()
        .to_string();
    let mut headers = BTreeMap::new();
    let mut content_length = 0_usize;
    let mut api_key_auth = false;
    for line in lines.filter(|line| line.contains(':')) {
        let (name, value) = line.split_once(':').unwrap();
        let name = name.to_ascii_lowercase();
        let value = value.trim();
        if name == "content-length" {
            content_length = value.parse().unwrap_or(0);
        }
        if name == "authorization" {
            api_key_auth = value == "Bearer ksk_test";
            continue;
        }
        if matches!(
            name.as_str(),
            "x-amz-target"
                | "user-agent"
                | "x-amz-user-agent"
                | "tokentype"
                | "x-amzn-kiro-origin"
                | "x-amzn-codewhisperer-optout"
                | "x-amzn-kiro-mode-identifier"
                | "x-amzn-kiro-client-attribution"
                | "amz-sdk-request"
                | "x-amzn-kiro-attempt"
        ) {
            headers.insert(name, value.to_string());
        }
    }
    while buffer.len() < header_end + content_length {
        let mut chunk = [0_u8; 8192];
        let read = stream.read(&mut chunk).await?;
        if read == 0 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::UnexpectedEof,
                "请求正文截断",
            ));
        }
        buffer.extend_from_slice(&chunk[..read]);
    }
    let body =
        String::from_utf8_lossy(&buffer[header_end..header_end + content_length]).into_owned();
    Ok(Captured {
        path,
        headers,
        body,
        api_key_auth,
    })
}

async fn spawn_server(
    responses: bool,
) -> std::io::Result<(std::net::SocketAddr, tokio::task::JoinHandle<Vec<Captured>>)> {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let address = listener.local_addr()?;
    let task = tokio::spawn(async move {
        let mut captured = Vec::new();
        for _ in 0..5 {
            let (mut stream, _) = listener.accept().await.unwrap();
            let request = read_request(&mut stream).await.unwrap();
            let target = request.target().to_string();
            let main = target == "KiroRuntimeService.GenerateAssistantResponse"
                || request.path == "/v1/responses";
            let (status, content_type, body) = if main {
                if responses {
                    let body = concat!(
                        "data: {\"type\":\"response.output_text.delta\",\"delta\":\"ok\"}\n\n",
                        "data: {\"type\":\"response.completed\",\"response\":{\"status\":\"completed\",\"previous_response_id\":null}}\n\n",
                        "data: [DONE]\n\n"
                    )
                    .as_bytes()
                    .to_vec();
                    (200, "text/event-stream", body)
                } else {
                    (
                        200,
                        "application/vnd.amazon.eventstream",
                        generate_response(),
                    )
                }
            } else {
                let body = match target.as_str() {
                    "KiroRuntimeService.InvokeMCP" => {
                        br#"{"jsonrpc":"2.0","id":"tools_list","result":{"tools":[]}}"#.to_vec()
                    }
                    "KiroRuntimeService.GetFeatureConfiguration" => {
                        let arm = if responses { "create_response" } else { "disabled" };
                        format!(
                            "{{\"configuration\":{{\"8242f5d7e306898aef7ec21ccbe97fd8e9150efbe8f093b12c8dc8b7d46fb604\":\"{arm}\",\"d569f7177d4ed245e41336ec6eb9bdd58d6fb56e4c4701f71ea809c9b8ffaa8e\":\"{arm}\"}}}}"
                        )
                        .into_bytes()
                    }
                    "KiroControlPlaneBearerService.ListAvailableModels" => {
                        br#"{"models":[]}"#.to_vec()
                    }
                    "KiroControlPlaneBearerService.GetUsageLimits" => {
                        br#"{"overageConfiguration":{"overageStatus":"DISABLED"},"subscriptionInfo":{"subscriptionTitle":"KIRO PRO+"},"usageBreakdownList":[{"currentUsageWithPrecision":1035.55,"currentOveragesWithPrecision":0.0,"usageLimitWithPrecision":2000.0,"overageCapWithPrecision":10000.0,"bonuses":[{"currentUsage":0.0,"usageLimit":10000.0,"status":"ACTIVE"}]}]}"#.to_vec()
                    }
                    other => panic!("意外上游操作 {other}"),
                };
                (200, "application/x-amz-json-1.0", body)
            };
            captured.push(request);
            let header = format!(
                "HTTP/1.1 {status} OK\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            stream.write_all(header.as_bytes()).await.unwrap();
            stream.write_all(&body).await.unwrap();
            stream.shutdown().await.unwrap();
        }
        captured
    });
    Ok((address, task))
}

struct EnvGuard(Option<std::ffi::OsString>);

impl EnvGuard {
    fn set(value: &str) -> Self {
        const KEY: &str = "KIRO_RUNTIME_UPSTREAM_BASE_URL";
        let previous = std::env::var_os(KEY);
        std::env::set_var(KEY, value);
        std::env::remove_var("KIRO_UPSTREAM_BASE_URL");
        Self(previous)
    }
}

impl Drop for EnvGuard {
    fn drop(&mut self) {
        const KEY: &str = "KIRO_RUNTIME_UPSTREAM_BASE_URL";
        if let Some(previous) = &self.0 {
            std::env::set_var(KEY, previous);
        } else {
            std::env::remove_var(KEY);
        }
        std::env::remove_var("KIRO_UPSTREAM_BASE_URL");
    }
}

fn account(id: &str) -> Arc<Account> {
    Arc::new(Account {
        account_id: id.into(),
        provider: "kiro".into(),
        max_concurrency: 1,
        disabled: false,
        created_at: 0,
        extra: [
            ("kiro_api_key".into(), json!("ksk_test")),
            ("kiro_endpoint".into(), json!("auto")),
        ]
        .into_iter()
        .collect(),
    })
}

async fn run_scenario(responses: bool) -> Vec<Captured> {
    let (address, server) = spawn_server(responses).await.unwrap();
    let _guard = EnvGuard::set(&format!("http://{address}"));
    let provider = gw_kiro::KiroProvider::new(reqwest::Client::new());
    let account = account(if responses {
        "cli39-responses"
    } else {
        "cli39-generate"
    });
    let request = ChatRequest::from_anthropic_body(json!({
        "model":"claude-sonnet-4-5",
        "max_tokens":64,
        "messages":[{"role":"user","content":"reply ok"}],
        "stream":true
    }));
    let context = CallCtx {
        account: account.clone(),
        session_id: format!("session-{responses}"),
        cache_key: "cache".into(),
    };
    let stream = provider.chat(request, &context).await.unwrap();
    let items = stream.collect::<Vec<_>>().await;
    for item in &items {
        item.as_ref().unwrap();
    }
    assert!(items.iter().any(|item| matches!(
        item,
        Ok(StreamItem::Sse(event))
            if event.event == "content_block_delta"
                && event.data.pointer("/delta/text").and_then(Value::as_str) == Some("ok")
    )));
    let quota = provider.account_quota(&account).await.unwrap().unwrap();
    assert_eq!(quota.currency.as_deref(), Some("KIRO PRO+"));
    assert_eq!(quota.used, 1035.55);
    assert_eq!(quota.limit, 12000.0);
    let overage = quota.on_demand.unwrap();
    assert!(!overage.enabled);
    assert_eq!(overage.used, 0.0);
    assert_eq!(overage.limit, None);
    tokio::time::timeout(Duration::from_secs(10), server)
        .await
        .unwrap()
        .unwrap()
}

/// 区域发现与 InvokeMCP 都已移到后台,所以**不再断言到达顺序**,
/// 只断言「该到的 5 个调用都到了、形态正确」。
fn pick<'a>(captured: &'a [Captured], target: &str) -> &'a Captured {
    captured
        .iter()
        .find(|request| request.target() == target)
        .unwrap_or_else(|| panic!("缺少上游调用 {target}"))
}

fn pick_main(captured: &[Captured]) -> &Captured {
    captured
        .iter()
        .find(|request| {
            request.target() == "KiroRuntimeService.GenerateAssistantResponse"
                || request.path == "/v1/responses"
        })
        .expect("缺少主推理请求")
}

#[tokio::test]
async fn cli39_generate与responses完整回环调用链() {
    let generate = run_scenario(false).await;
    assert_eq!(generate.len(), 5);
    // 后台 InvokeMCP 仍然只发一次、且不阻塞主链。
    pick(&generate, "KiroRuntimeService.InvokeMCP");
    pick(&generate, "KiroRuntimeService.GetFeatureConfiguration");
    pick(&generate, "KiroControlPlaneBearerService.ListAvailableModels");
    let main = pick_main(&generate);
    assert_eq!(main.target(), "KiroRuntimeService.GenerateAssistantResponse");
    assert!(generate.iter().all(|request| request.api_key_auth));
    assert!(generate
        .iter()
        .all(|request| request.headers.get("tokentype").map(String::as_str) == Some("API_KEY")));
    assert!(main.headers["user-agent"].contains("KiroCLI/3.9.0"));
    assert_eq!(main.headers["x-amzn-kiro-client-attribution"], "kiro-cli");
    assert_eq!(main.headers["x-amzn-kiro-mode-identifier"], "vibe");
    assert_eq!(main.headers["amz-sdk-request"], "attempt=1; max=3");
    let body = main.json();
    assert_eq!(body["agentMode"], "vibe");
    assert_eq!(
        body["conversationState"]["currentMessage"]["userInputMessage"]["origin"],
        "KIRO_CLI"
    );
    assert!(body.get("profileArn").is_none());
    assert!(body.get("additionalModelRequestFields").is_none());

    let responses = run_scenario(true).await;
    assert_eq!(responses.len(), 5);
    pick(&responses, "KiroRuntimeService.InvokeMCP");
    let main = pick_main(&responses);
    assert_eq!(main.path, "/v1/responses");
    assert!(main.headers["user-agent"].starts_with("KiroCLI/3.9.0"));
    assert!(!main.headers["user-agent"].contains("aws-sdk"));
    assert_eq!(main.headers["x-amzn-kiro-origin"], "KIRO_CLI");
    assert_eq!(main.headers["x-amzn-codewhisperer-optout"], "false");
    let body = main.json();
    assert_eq!(body["origin"], "KIRO_CLI");
    assert_eq!(body["stream"], true);
    assert_eq!(body["metadata"]["kiro:agent_mode"], "vibe");
    assert_eq!(body["metadata"]["kiro:mode_identifier"], "vibe");
    assert!(body.get("profileArn").is_none());
    assert!(body.get("previous_response_id").is_none());

    for scenario in [&generate, &responses] {
        let usage = pick(scenario, "KiroControlPlaneBearerService.GetUsageLimits");
        assert_eq!(usage.path, "/");
        assert_eq!(usage.headers["amz-sdk-request"], "attempt=1; max=1");
        assert!(usage.headers["user-agent"].contains("KiroCLI/3.9.0"));
        assert_eq!(usage.json(), json!({"origin":"KIRO_CLI"}));
    }
}
