use std::path::{Path, PathBuf};
use std::sync::Arc;

use futures::StreamExt;
use gw_core::account::Account;
use gw_core::provider::{CallCtx, ChatRequest, ChatUsage, Provider, StreamItem};
use gw_quick::QuickProvider;
use serde_json::{json, Value};

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let mut args = std::env::args().skip(1);
    let latest = args
        .next()
        .map(PathBuf::from)
        .ok_or_else(|| anyhow::anyhow!("用法：smoke <源 LATEST.txt> <本轮 raw 目录>"))?;
    let raw_dir = args
        .next()
        .map(PathBuf::from)
        .ok_or_else(|| anyhow::anyhow!("用法：smoke <源 LATEST.txt> <本轮 raw 目录>"))?;
    if args.next().is_some() {
        anyhow::bail!("参数过多");
    }
    let source = credential_path(&latest)?;
    let source_text = std::fs::read_to_string(source)?;
    let mut source_value: Value = serde_json::from_str(&source_text)?;
    if source_value
        .get("outpost_id")
        .and_then(Value::as_str)
        .is_none()
        && source_value
            .get("outpostId")
            .and_then(Value::as_str)
            .is_none()
    {
        let outpost_id =
            std::env::var("QUICK_SMOKE_OUTPOST_ID").unwrap_or_else(|_| "dsk0".to_owned());
        source_value["outpost_id"] = Value::String(outpost_id);
    }
    let mut account = gw_quick::import::import_accounts(&source_value.to_string())?
        .into_iter()
        .next()
        .ok_or_else(|| anyhow::anyhow!("凭证文件没有账号"))?;
    let provider = QuickProvider::from_config(&Value::Null, reqwest::Client::new())?;

    if needs_refresh(&account) {
        account = provider.refresh_auth(&account).await?;
        atomic_write_json(&raw_dir.join("refreshed-account.json"), &account)?;
        atomic_write_text(
            &raw_dir.join("LATEST.txt"),
            "refreshed-account.json is the latest rolling credential file for account index 0.\n",
        )?;
        eprintln!("凭证已刷新并原子写回；未输出任何凭据");
    }

    let account = Arc::new(account);
    let ctx = CallCtx {
        account,
        session_id: "quick-controlled-smoke".to_owned(),
        cache_key: "quick-controlled-smoke".to_owned(),
    };
    let first_text = "请记住测试词 caio-smoke-7319，只回答“好”。";
    let second_text = "我刚才让你记的测试词是什么？只回答那个词。";
    let first = run_turn(
        &provider,
        &ctx,
        vec![json!({"role":"user","content":first_text})],
    )
    .await?;
    let second = run_turn(
        &provider,
        &ctx,
        vec![
            json!({"role":"user","content":first_text}),
            json!({"role":"assistant","content":first.text}),
            json!({"role":"user","content":second_text}),
        ],
    )
    .await?;
    println!(
        "{}",
        serde_json::to_string_pretty(&json!({
            "mode": "fast",
            "user_messages": 2,
            "turns": [
                {"text": first.text, "usage": usage_json(&first.usage)},
                {"text": second.text, "usage": usage_json(&second.usage)}
            ]
        }))?
    );
    Ok(())
}

struct TurnOutput {
    text: String,
    usage: ChatUsage,
}

async fn run_turn(
    provider: &QuickProvider,
    ctx: &CallCtx,
    messages: Vec<Value>,
) -> anyhow::Result<TurnOutput> {
    let request = ChatRequest::from_anthropic_body(json!({
        "model": "quick-fast",
        "stream": true,
        "messages": messages,
    }));
    let mut stream = provider.chat(request, ctx).await?;
    let mut text = String::new();
    let mut usage = ChatUsage::default();
    while let Some(item) = stream.next().await {
        match item? {
            StreamItem::Sse(event) => {
                if event.event == "content_block_delta"
                    && event.data["delta"]["type"] == "text_delta"
                {
                    text.push_str(event.data["delta"]["text"].as_str().unwrap_or_default());
                }
            }
            StreamItem::Usage(value) => usage = value,
            StreamItem::UpstreamCut | StreamItem::UpstreamKeepAlive => {}
        }
    }
    Ok(TurnOutput { text, usage })
}

fn usage_json(usage: &ChatUsage) -> Value {
    json!({
        "input_tokens": usage.input_tokens,
        "output_tokens": usage.output_tokens,
        "cache_read_tokens": usage.cache_read_tokens,
        "cache_creation_tokens": usage.cache_creation_tokens,
    })
}

fn credential_path(latest: &Path) -> anyhow::Result<PathBuf> {
    let pointer = std::fs::read_to_string(latest)?;
    let name = pointer
        .split_whitespace()
        .next()
        .ok_or_else(|| anyhow::anyhow!("LATEST.txt 为空"))?;
    if name.is_empty()
        || !name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'-' | b'_'))
    {
        anyhow::bail!("LATEST.txt 指向的文件名不安全");
    }
    Ok(latest
        .parent()
        .ok_or_else(|| anyhow::anyhow!("LATEST.txt 没有父目录"))?
        .join(name))
}

fn needs_refresh(account: &Account) -> bool {
    let Some(expires_at) = account.extra_str("expires_at") else {
        return false;
    };
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_secs() as i64)
        .unwrap_or(0);
    parse_unix_rfc3339(expires_at)
        .map(|expires| expires <= now + 120)
        .unwrap_or(false)
}

fn parse_unix_rfc3339(raw: &str) -> Option<i64> {
    let raw = raw.strip_suffix('Z')?;
    let (date, time) = raw.split_once('T')?;
    let mut date = date.split('-');
    let year: i64 = date.next()?.parse().ok()?;
    let month: i64 = date.next()?.parse().ok()?;
    let day: i64 = date.next()?.parse().ok()?;
    let mut time = time.split(':');
    let hour: i64 = time.next()?.parse().ok()?;
    let minute: i64 = time.next()?.parse().ok()?;
    let second: i64 = time.next()?.parse().ok()?;
    let days = days_from_civil(year, month as u32, day as u32);
    Some(days * 86_400 + hour * 3600 + minute * 60 + second)
}

fn days_from_civil(year: i64, month: u32, day: u32) -> i64 {
    let year = year - i64::from(month <= 2);
    let era = (if year >= 0 { year } else { year - 399 }) / 400;
    let yoe = year - era * 400;
    let month = month as i64;
    let mp = (month + 9) % 12;
    let doy = (153 * mp + 2) / 5 + day as i64 - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

fn atomic_write_json(path: &Path, value: &Account) -> anyhow::Result<()> {
    atomic_write_text(path, &serde_json::to_string_pretty(value)?)
}

fn atomic_write_text(path: &Path, text: &str) -> anyhow::Result<()> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;

    std::fs::create_dir_all(
        path.parent()
            .ok_or_else(|| anyhow::anyhow!("目标没有父目录"))?,
    )?;
    let temporary = path.with_extension("tmp");
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .truncate(true)
        .write(true)
        .mode(0o600)
        .open(&temporary)?;
    file.write_all(text.as_bytes())?;
    file.sync_all()?;
    drop(file);
    std::fs::rename(temporary, path)?;
    Ok(())
}
