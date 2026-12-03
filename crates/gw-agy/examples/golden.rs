//! 直连(wire)改造的「标准答案」采集器:走线上同一条 ACP 代码路径(真 `AgyProvider` + 真 agy),
//! 按脚本跑一组 Anthropic 请求,让 agy 发往 Google 的真实报文经外部 mitm 录下来。
//!
//! 用法(只在实验号上用,内容全是我们自己的测试文本):
//! ```text
//! golden --account <账号 JSON> --scenarios <场景 JSON> --out <输出目录> [--only 场景名,...]
//! ```
//! - 账号 JSON = `gw_core::Account` 的序列化(含凭据,文件须 600,本程序绝不打印凭据)。
//!   `extra.proxy` 应指向 mitm(mitm 再接实验号原出口)。
//! - 场景 JSON = 数组,每项:
//!   `{name, model, turn_models?, system?, tools?, max_tokens?, extra_body?, turns:[用户内容...], tool_outputs?:{工具名:输出},
//!     max_tool_rounds?, sleep_after_secs?}`
//!   `turns` 每项是 Anthropic user content(字符串或块数组);模型回 tool_use 时按 `tool_outputs`
//!   合成 tool_result 自动续轮,最多 `max_tool_rounds` 轮。
//! - 输出:`<out>/<场景>/NN.req.json`(发给 provider 的 Anthropic 请求)与 `NN.sse.jsonl`(provider 吐回的事件),
//!   外加 `<out>/timeline.jsonl` 记录每步起止时间,便于和 mitm 流量对齐。

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{bail, Context, Result};
use futures::StreamExt;
use gw_core::{Account, CallCtx, ChatRequest, Provider, StreamItem};
use serde_json::{json, Value};

fn now_ms() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0)
}

fn arg_value(args: &[String], key: &str) -> Option<String> {
    args.iter()
        .position(|a| a == key)
        .and_then(|i| args.get(i + 1))
        .cloned()
}

/// 把 provider 吐回的 SSE 事件还原成一条 assistant 消息(text / thinking / tool_use 块)。
fn assemble_assistant(events: &[Value]) -> (Vec<Value>, Option<String>) {
    let mut blocks: BTreeMap<u64, Value> = BTreeMap::new();
    let mut partial_json: BTreeMap<u64, String> = BTreeMap::new();
    let mut stop_reason = None;
    for ev in events {
        let data = &ev["data"];
        match ev["event"].as_str().unwrap_or("") {
            "content_block_start" => {
                let idx = data["index"].as_u64().unwrap_or(0);
                blocks.insert(idx, data["content_block"].clone());
            }
            "content_block_delta" => {
                let idx = data["index"].as_u64().unwrap_or(0);
                let delta = &data["delta"];
                let Some(block) = blocks.get_mut(&idx) else { continue };
                match delta["type"].as_str().unwrap_or("") {
                    "text_delta" => {
                        let prev = block["text"].as_str().unwrap_or("").to_string();
                        block["text"] = json!(prev + delta["text"].as_str().unwrap_or(""));
                    }
                    "thinking_delta" => {
                        let prev = block["thinking"].as_str().unwrap_or("").to_string();
                        block["thinking"] = json!(prev + delta["thinking"].as_str().unwrap_or(""));
                    }
                    "signature_delta" => {
                        block["signature"] = delta["signature"].clone();
                    }
                    "input_json_delta" => {
                        partial_json
                            .entry(idx)
                            .or_default()
                            .push_str(delta["partial_json"].as_str().unwrap_or(""));
                    }
                    _ => {}
                }
            }
            "message_delta" => {
                if let Some(r) = data["delta"]["stop_reason"].as_str() {
                    stop_reason = Some(r.to_string());
                }
            }
            _ => {}
        }
    }
    for (idx, raw) in partial_json {
        if let Some(block) = blocks.get_mut(&idx) {
            block["input"] = serde_json::from_str(&raw).unwrap_or_else(|_| json!({}));
        }
    }
    (blocks.into_values().collect(), stop_reason)
}

fn tool_result_for(block: &Value, outputs: &Value) -> Value {
    let name = block["name"].as_str().unwrap_or("");
    let content = outputs
        .get(name)
        .or_else(|| outputs.get("*"))
        .and_then(Value::as_str)
        .unwrap_or("ok")
        .to_string();
    let is_error = outputs
        .get(format!("{name}!error"))
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let mut v = json!({
        "type": "tool_result",
        "tool_use_id": block["id"],
        "content": content,
    });
    if is_error {
        v["is_error"] = json!(true);
    }
    v
}

async fn run_one(
    provider: &Arc<dyn Provider>,
    account: &Arc<Account>,
    sc: &Value,
    out_root: &Path,
    timeline: &mut std::fs::File,
) -> Result<()> {
    use std::io::Write;
    let name = sc["name"].as_str().context("场景缺 name")?;
    let dir = out_root.join(name);
    std::fs::create_dir_all(&dir)?;
    let session_id = format!("golden-{name}-{}", now_ms());
    let ctx = CallCtx {
        account: account.clone(),
        session_id: session_id.clone(),
        cache_key: session_id,
    };
    let empty = json!({});
    let outputs = sc.get("tool_outputs").unwrap_or(&empty);
    let max_tool_rounds = sc["max_tool_rounds"].as_u64().unwrap_or(4);
    let mut messages: Vec<Value> = Vec::new();
    let mut step = 0u32;

    for (turn_idx, user_content) in sc["turns"].as_array().context("场景缺 turns")?.iter().enumerate() {
        // 可选 turn_models:逐轮换模型(录 USER_SETTINGS_CHANGE / set_model)
        let model = sc["turn_models"]
            .get(turn_idx)
            .cloned()
            .unwrap_or_else(|| sc["model"].clone());
        messages.push(json!({"role": "user", "content": user_content}));
        let mut rounds = 0u64;
        loop {
            step += 1;
            let mut body = json!({
                "model": model,
                "max_tokens": sc.get("max_tokens").cloned().unwrap_or(json!(8192)),
                "stream": true,
                "messages": messages,
            });
            if let Some(s) = sc.get("system") {
                body["system"] = s.clone();
            }
            if let Some(t) = sc.get("tools") {
                body["tools"] = t.clone();
            }
            if let Some(extra) = sc.get("extra_body").and_then(Value::as_object) {
                for (k, v) in extra {
                    body[k] = v.clone();
                }
            }
            std::fs::write(
                dir.join(format!("{step:02}.req.json")),
                serde_json::to_vec_pretty(&body)?,
            )?;
            let started = now_ms();
            let req = ChatRequest {
                model: model.as_str().unwrap_or("").to_string(),
                stream: true,
                body,
                end_user: String::new(),
            };
            let mut events = Vec::new();
            let mut usage = Value::Null;
            let mut error = Value::Null;
            match provider.chat(req, &ctx).await {
                Ok(mut stream) => {
                    while let Some(item) = stream.next().await {
                        match item {
                            Ok(StreamItem::Sse(ev)) => {
                                events.push(json!({"event": ev.event, "data": ev.data}))
                            }
                            Ok(StreamItem::Usage(u)) => {
                                usage = json!({
                                    "input": u.input_tokens, "output": u.output_tokens,
                                    "cache_read": u.cache_read_tokens,
                                    "cache_creation": u.cache_creation_tokens,
                                    "real_cache_read": u.real_cache_read_tokens,
                                })
                            }
                            Ok(_) => {}
                            Err(e) => {
                                error = json!({"kind": format!("{:?}", e.kind), "msg": e.to_string()});
                                break;
                            }
                        }
                    }
                }
                Err(e) => error = json!({"kind": format!("{:?}", e.kind), "msg": e.to_string()}),
            }
            let ended = now_ms();
            let mut f = std::fs::File::create(dir.join(format!("{step:02}.sse.jsonl")))?;
            for ev in &events {
                writeln!(f, "{}", serde_json::to_string(ev)?)?;
            }
            let (blocks, stop) = assemble_assistant(&events);
            writeln!(
                timeline,
                "{}",
                json!({"scenario": name, "step": step, "start_ms": started as u64, "end_ms": ended as u64,
                       "stop_reason": stop, "usage": usage, "error": error, "blocks": blocks.len()})
            )?;
            println!(
                "[{name}#{step}] {}ms stop={stop:?} blocks={} err={}",
                ended - started,
                blocks.len(),
                if error.is_null() { "-".to_string() } else { error["kind"].to_string() }
            );
            if !error.is_null() {
                bail!("场景 {name} 第 {step} 步失败: {}", error["msg"]);
            }
            let tool_uses: Vec<Value> = blocks
                .iter()
                .filter(|b| b["type"] == "tool_use")
                .cloned()
                .collect();
            messages.push(json!({"role": "assistant", "content": blocks}));
            if tool_uses.is_empty() || rounds >= max_tool_rounds {
                break;
            }
            rounds += 1;
            let results: Vec<Value> = tool_uses
                .iter()
                .map(|b| tool_result_for(b, outputs))
                .collect();
            messages.push(json!({"role": "user", "content": results}));
        }
    }
    if let Some(secs) = sc["sleep_after_secs"].as_u64() {
        println!("[{name}] 空闲 {secs}s(录控制面节奏)");
        tokio::time::sleep(Duration::from_secs(secs)).await;
    }
    Ok(())
}

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            std::env::var("RUST_LOG").unwrap_or_else(|_| "info,gw_agy=info".to_string()),
        )
        .init();
    let args: Vec<String> = std::env::args().collect();
    let account_path = PathBuf::from(arg_value(&args, "--account").context("缺 --account")?);
    let scenarios_path = PathBuf::from(arg_value(&args, "--scenarios").context("缺 --scenarios")?);
    let out_root = PathBuf::from(arg_value(&args, "--out").context("缺 --out")?);
    let only: Option<Vec<String>> =
        arg_value(&args, "--only").map(|s| s.split(',').map(str::to_string).collect());

    let account: Account = serde_json::from_slice(&std::fs::read(&account_path)?)
        .context("账号 JSON 解析失败")?;
    let account = Arc::new(account);
    let scenarios: Vec<Value> = serde_json::from_slice(&std::fs::read(&scenarios_path)?)?;
    std::fs::create_dir_all(&out_root)?;
    let mut timeline = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(out_root.join("timeline.jsonl"))?;

    let cfg = json!({});
    let provider = gw_agy::AgyProvider::from_config(&cfg, reqwest::Client::new())?;
    println!("账号 {} 场景 {} 个", account.account_id, scenarios.len());
    for sc in &scenarios {
        let name = sc["name"].as_str().unwrap_or("");
        if let Some(only) = &only {
            if !only.iter().any(|o| o == name) {
                continue;
            }
        }
        if let Err(e) = run_one(&provider, &account, sc, &out_root, &mut timeline).await {
            println!("场景 {name} 中止: {e:#}");
        }
    }
    // 留一小段时间让 agy 把收尾请求发完
    tokio::time::sleep(Duration::from_secs(5)).await;
    Ok(())
}
