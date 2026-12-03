//! 一次性探针(`#[ignore]`,手动跑):挂起等工具结果的流,在挂起期间从服务端收了多少字节。
//!
//! 背景(2026-11-12):同号连接整条卡死时「响应头能到、DATA 一个都没有」,疑为 HTTP/2 连接级
//! 接收窗口被未读数据占满;挂起的流不被读。这个探针量的就是「一条挂起的流在 N 秒里攒下多少
//! 未读数据、都是什么帧」,据此判断挂起流够不够把窗口吃满。
//!
//! 在 139 上跑(只读生产库取号配置,不打印令牌;走生产同一套 CursorProvider,CLI 形态 + 挂流):
//! ```text
//! CURSOR_PROFILE=cli PROBE_DB='file:/root/claude-all-in-one/data/control.db?mode=ro' \
//! PROBE_ACCOUNT=cursor-xxx PROBE_N=6 PROBE_WAIT=90 PROBE_MODEL=claude-sonnet-5-5 \
//!   ./gw_cursor-<hash> --ignored flowctl_probe --nocapture
//! ```
//! 消耗:PROBE_N 次只调一个工具的小请求。

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use futures::StreamExt;
use gw_core::account::Account;
use gw_core::provider::{CallCtx, ChatRequest, Provider, StreamItem};
use serde_json::{json, Value};

use crate::{CursorConfig, CursorProvider};

fn env(k: &str) -> Option<String> {
    std::env::var(k).ok().filter(|v| !v.is_empty())
}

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
    Account { account_id: id.to_string(), provider: "cursor".into(), max_concurrency: 8, disabled: false, created_at: 0, extra }
}

/// 发一个「只调一次 Bash」的请求,读到收尾,返回 tool_use id。
async fn one_tool_call(p: &CursorProvider, acc: &Arc<Account>, i: usize) -> Option<String> {
    let session = format!("flowctl-probe-{}-{i}", std::process::id());
    let body = json!({
        "model": env("PROBE_MODEL").unwrap_or_else(|| "claude-sonnet-5-5".into()),
        "stream": true, "max_tokens": 1024,
        "system": [{"type":"text","text":"You are Claude Code, Anthropic's official CLI for Claude."},
                   {"type":"text","text":"You are an interactive CLI tool.\n<env>\nWorking directory: /home/probe/proj\nPlatform: linux\n</env>"}],
        "tools": [{"name":"Bash","description":"Executes a bash command and returns its output.",
                   "input_schema":{"type":"object","properties":{"command":{"type":"string"}},"required":["command"]}}],
        "metadata": {"user_id": format!("user_{}_account__session_{session}", "ab".repeat(32))},
        "messages": [{"role":"user","content": format!("Run `echo probe-{i}` with the Bash tool. Call the tool right away; do not write any text.")}],
    });
    let ctx = CallCtx { account: acc.clone(), session_id: session.clone(), cache_key: session };
    let t0 = std::time::Instant::now();
    let mut s = match p.chat(ChatRequest::from_anthropic_body(body), &ctx).await {
        Ok(s) => s,
        Err(e) => {
            println!("[{i}] chat 失败: {e}");
            return None;
        }
    };
    let mut id = None;
    let mut stop = String::new();
    while let Some(item) = s.next().await {
        match item {
            Ok(StreamItem::Sse(ev)) if ev.event == "content_block_start" && ev.data["content_block"]["type"] == "tool_use" => {
                id = ev.data["content_block"]["id"].as_str().map(str::to_string);
            }
            Ok(StreamItem::Sse(ev)) if ev.event == "message_delta" => {
                stop = ev.data["delta"]["stop_reason"].as_str().unwrap_or("").to_string();
            }
            Err(e) => println!("[{i}] 流内错误: {e}"),
            _ => {}
        }
    }
    println!("[{i}] 收尾 stop={stop} tool_use={id:?} 耗时 {:.1}s", t0.elapsed().as_secs_f64());
    id
}

/// 把挂起流里已经到达、还没读的字节读出来(连续 `quiet` 没有新数据就停),按帧归类。
async fn drain_held(run: &mut crate::held::HeldRun, quiet: Duration) -> (usize, usize, BTreeMap<String, (usize, usize)>) {
    let mut bytes = run.decoder.pending_bytes();
    let mut frames = 0usize;
    let mut kinds: BTreeMap<String, (usize, usize)> = BTreeMap::new();
    loop {
        while let Some((flag, raw)) = run.decoder.next_frame() {
            frames += 1;
            let payload = crate::wire::frame_payload(flag, &raw).unwrap_or_default();
            let kind = if flag & 0x02 != 0 {
                "trailer".to_string()
            } else if crate::run::is_heartbeat(&payload) {
                "heartbeat".to_string()
            } else {
                // 顶层字段号 / 第一层子字段号,与停滞日志的 trail 同一口径。
                let mut top = crate::protobuf::Reader::new(&payload);
                match top.next() {
                    Some((f, crate::protobuf::Value::Len(inner))) => {
                        let sub = crate::protobuf::Reader::new(inner).next().map(|(g, _)| g).unwrap_or(0);
                        format!("{f}.{sub}")
                    }
                    Some((f, _)) => format!("{f}"),
                    None => "empty".to_string(),
                }
            };
            let e = kinds.entry(kind).or_default();
            e.0 += 1;
            e.1 += payload.len();
        }
        match tokio::time::timeout(quiet, run.byte_stream.next()).await {
            Ok(Some(Ok(b))) => {
                bytes += b.len();
                run.decoder.feed(&b);
            }
            Ok(Some(Err(e))) => {
                println!("    读挂起流出错: {e}");
                break;
            }
            Ok(None) => {
                println!("    挂起流已结束");
                break;
            }
            Err(_) => break,
        }
    }
    (bytes, frames, kinds)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "手动探针:要生产号,在 139 上跑"]
async fn flowctl_probe() {
    let db = env("PROBE_DB").expect("PROBE_DB");
    let id = env("PROBE_ACCOUNT").expect("PROBE_ACCOUNT");
    let n: usize = env("PROBE_N").and_then(|v| v.parse().ok()).unwrap_or(6);
    let wait: u64 = env("PROBE_WAIT").and_then(|v| v.parse().ok()).unwrap_or(90);
    crate::held::set_enabled(true);
    crate::blobhist::set_enabled(true);
    let acc = Arc::new(load_account(&db, &id));
    let p = CursorProvider::new(CursorConfig::default());

    let mut held = Vec::new();
    for i in 0..n {
        if let Some(tid) = one_tool_call(&p, &acc, i).await {
            held.push((i, tid, std::time::Instant::now()));
        }
    }
    println!("挂起表里本号 {} 条;等 {wait}s 让服务端在挂起的流上继续发…", crate::held::registry().len());
    tokio::time::sleep(Duration::from_secs(wait)).await;

    let mut total = 0usize;
    for (i, tid, at) in &held {
        let Some(mut run) = crate::held::registry().take(&acc.account_id, &[tid.as_str()]) else {
            println!("[{i}] 没挂起 / 已回收");
            continue;
        };
        let (bytes, frames, kinds) = drain_held(&mut run, Duration::from_millis(800)).await;
        total += bytes;
        println!(
            "[{i}] 挂起 {:.0}s:未读 {bytes} 字节 / {frames} 帧;按帧:{}",
            at.elapsed().as_secs_f64(),
            kinds.iter().map(|(k, (c, b))| format!("{k}×{c}={b}B")).collect::<Vec<_>>().join(" ")
        );
    }
    println!("合计未读 {total} 字节({} 条挂起流)", held.len());
}
