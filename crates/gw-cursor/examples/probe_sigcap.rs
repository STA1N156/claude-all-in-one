//! 一次性探针:签名思考复用表为什么对不上「思考 + 客户端工具」的步骤。
//!
//! 在 139 上跑:只读生产库取一个 cursor 号的配置(不打印),按 Claude Code 形态发多步请求
//! (思考 + 客户端工具 Edit → 回工具结果续跑 → 收尾 → 再发一轮新消息触发重建),
//! 走生产同一套 CursorProvider(CLI 形态 + 自造会话状态 + 挂流续跑)。
//!
//! - `CURSOR_DUMP_KV=<空目录>`:服务端推来的每个 blob 原样落盘(含签名思考,600 目录)。
//! - `PROBE_OUT=<文件>`:客户端视角的每步 assistant 内容(思考/正文/tool_use)按行写 JSON。
//! - `PROBE_ACCOUNT`、`PROBE_DB`、`CURSOR_PROFILE=cli`。
//!
//! 消耗:一个号 3~4 次小请求。

use std::collections::BTreeMap;
use std::io::Write;
use std::sync::Arc;

use futures::StreamExt;
use gw_core::account::Account;
use gw_core::provider::{CallCtx, ChatRequest, Provider, StreamItem};
use gw_cursor::{CursorConfig, CursorProvider};
use serde_json::{json, Value};

fn load_account(db: &str, id: &str) -> Account {
    let c = rusqlite::Connection::open_with_flags(
        db,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_URI,
    )
    .expect("打不开库");
    let extra: String = c
        .query_row("select extra from accounts where account_id=?1", [id], |r| r.get(0))
        .expect("没有这个号");
    let extra: BTreeMap<String, Value> = serde_json::from_str(&extra).expect("extra 不是 JSON");
    Account {
        account_id: id.to_string(),
        provider: "cursor".into(),
        max_concurrency: 4,
        disabled: false,
        created_at: 0,
        extra,
    }
}

fn tools() -> Value {
    json!([
        {"name":"Edit","description":"Performs exact string replacement in a file.",
         "input_schema":{"type":"object","properties":{"file_path":{"type":"string"},"old_string":{"type":"string"},"new_string":{"type":"string"}},"required":["file_path","old_string","new_string"]}},
        {"name":"Bash","description":"Executes a bash command and returns its output.",
         "input_schema":{"type":"object","properties":{"command":{"type":"string"}},"required":["command"]}}
    ])
}

/// 跑一步:返回 (assistant content 块, stop_reason)。
async fn step(p: &CursorProvider, acc: &Arc<Account>, session: &str, messages: &[Value]) -> (Vec<Value>, String) {
    let body = json!({
        "model": std::env::var("PROBE_MODEL").unwrap_or_else(|_| "claude-opus-5-5".into()),
        "stream": true, "max_tokens": 4000,
        "system": [{"type":"text","text":"You are Claude Code, Anthropic's official CLI for Claude."},
                   {"type":"text","text":"You are an interactive CLI tool.\n<env>\nWorking directory: /home/probe/proj\nPlatform: linux\n</env>"}],
        "tools": tools(),
        "thinking": {"type":"adaptive"}, "output_config": {"effort":"high"},
        "metadata": {"user_id": format!("user_{}_account__session_{session}", "cd".repeat(32))},
        "messages": messages,
    });
    let ctx = CallCtx { account: acc.clone(), session_id: session.to_string(), cache_key: session.to_string() };
    let mut s = p.chat(ChatRequest::from_anthropic_body(body), &ctx).await.expect("chat 失败");
    let mut blocks: Vec<Value> = Vec::new();
    let mut json_buf: Vec<String> = Vec::new();
    let mut stop = String::new();
    while let Some(item) = s.next().await {
        match item {
            Ok(StreamItem::Sse(ev)) => match ev.event.as_str() {
                "content_block_start" => {
                    blocks.push(ev.data["content_block"].clone());
                    json_buf.push(String::new());
                }
                "content_block_delta" => {
                    let d = &ev.data["delta"];
                    let (Some(b), Some(j)) = (blocks.last_mut(), json_buf.last_mut()) else { continue };
                    match d["type"].as_str().unwrap_or("") {
                        "text_delta" => b["text"] = json!(format!("{}{}", b["text"].as_str().unwrap_or(""), d["text"].as_str().unwrap_or(""))),
                        "thinking_delta" => b["thinking"] = json!(format!("{}{}", b["thinking"].as_str().unwrap_or(""), d["thinking"].as_str().unwrap_or(""))),
                        "signature_delta" => b["signature"] = json!(format!("{}{}", b["signature"].as_str().unwrap_or(""), d["signature"].as_str().unwrap_or(""))),
                        "input_json_delta" => j.push_str(d["partial_json"].as_str().unwrap_or("")),
                        _ => {}
                    }
                }
                "message_delta" => stop = ev.data["delta"]["stop_reason"].as_str().unwrap_or("").to_string(),
                _ => {}
            },
            Ok(_) => {}
            Err(e) => panic!("流错误: {e:?}"),
        }
    }
    for (b, j) in blocks.iter_mut().zip(json_buf) {
        if b["type"] == "tool_use" {
            b["input"] = serde_json::from_str(&j).unwrap_or(json!({}));
        }
    }
    (blocks, stop)
}

#[tokio::main]
async fn main() {
    tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::new("gw_cursor=info"))
        .with_writer(std::io::stderr)
        .init();
    let acc = Arc::new(load_account(
        &std::env::var("PROBE_DB").expect("PROBE_DB"),
        &std::env::var("PROBE_ACCOUNT").expect("PROBE_ACCOUNT"),
    ));
    let p = CursorProvider::new(CursorConfig::default());
    p.apply_hot_settings(&json!({"cursor_blob_history": true, "cursor_hold_tool_streams": true}))
        .expect("热设置");
    let session = uuid::Uuid::new_v4().to_string();
    let mut out = std::fs::File::create(std::env::var("PROBE_OUT").expect("PROBE_OUT")).expect("PROBE_OUT");
    let mut messages: Vec<Value> = Vec::new();
    let prompts = [
        "In /home/probe/proj/config.py the line `cfg = DEFAULTS` aliases a shared dict. Think briefly about the right fix, write one short sentence saying what you'll do, then call the Edit tool (my Edit tool, not any built-in editor) to replace `cfg = DEFAULTS` with `cfg = dict(DEFAULTS)`. After the edit succeeds, reply with one sentence.",
        "Now think about whether anything else needs changing, then call the Bash tool to run `python3 -m unittest` and report the result in one sentence.",
        "Reply with just: done.",
    ];
    // PROBE_FRESH_LAST=1:最后一轮换一个新 provider(影子表里没有续轮描述符)→ 强制走自造会话状态
    // 重建,验证复用表(进程全局)能不能把前面几步的签名思考原样放回、上游收不收。
    let fresh = CursorProvider::new(CursorConfig::default());
    let fresh_last = std::env::var("PROBE_FRESH_LAST").as_deref() == Ok("1");
    for (turn, prompt) in prompts.iter().enumerate() {
        messages.push(json!({"role":"user","content":[{"type":"text","text":prompt}]}));
        let prov = if fresh_last && turn + 1 == prompts.len() { &fresh } else { &p };
        for n in 0..6 {
            let (blocks, stop) = step(prov, &acc, &session, &messages).await;
            let rec = json!({"turn": turn + 1, "step": n + 1, "stop": stop, "content": blocks});
            writeln!(out, "{rec}").ok();
            eprintln!("[探针] 第{}轮第{}步 stop={stop} 块={:?}", turn + 1, n + 1,
                blocks.iter().map(|b| b["type"].as_str().unwrap_or("").to_string()).collect::<Vec<_>>());
            messages.push(json!({"role":"assistant","content":blocks.clone()}));
            let uses: Vec<&Value> = blocks.iter().filter(|b| b["type"] == "tool_use").collect();
            if stop != "tool_use" || uses.is_empty() {
                break;
            }
            let results: Vec<Value> = uses
                .iter()
                .map(|u| {
                    let content = if u["name"] == "Edit" {
                        "The file /home/probe/proj/config.py has been updated.".to_string()
                    } else {
                        "....\n----------------------------------------------------------------------\nRan 3 tests in 0.001s\n\nOK".to_string()
                    };
                    json!({"type":"tool_result","tool_use_id":u["id"],"content":content})
                })
                .collect();
            messages.push(json!({"role":"user","content":results}));
        }
    }
    eprintln!("[探针] 完成 session={session}");
}
