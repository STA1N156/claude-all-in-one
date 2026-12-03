//! 服务端暂存文件(大段工具输出另存的 `{项目目录}/agent-tools/…`)与写文件拒绝文案的流级测试。
//!
//! 2026-11-10 生产:暂存写入被翻成客户端 write,在客户机器上写出 `/home/iiap/.cursor/projects/
//! agent-tools/*.txt`;Windows 客户端找不到它,模型同一网页抓了 5 遍。

use super::*;
use futures::StreamExt;

const HOME: &str = "/home/alex";
const SCRATCH: &str = "/home/alex/.cursor/projects/srv-app/agent-tools/9f.txt";
/// `{1:{14:{1:100, 2:5, 3:90}}}` 用量帧(收尾)。
const USAGE_END: [u8; 10] = [0x0a, 0x08, 0x72, 0x06, 0x08, 0x64, 0x10, 0x05, 0x18, 0x5a];

fn oc_xlate() -> BuiltinXlate {
    BuiltinXlate {
        read_file: Some(("read".into(), "filePath".into())),
        write_file: Some(WriteFileTarget::Direct {
            name: "write".into(),
            path_key: "filePath".into(),
            content_key: "content".into(),
        }),
        edit_tool: Some("edit".into()),
        ..Default::default()
    }
    .with_scratch(crate::workspace::CliPaths::new(HOME, Some("/srv/app")))
}

fn tool_use_names(items: &[Result<StreamItem, UpstreamError>]) -> Vec<String> {
    items
        .iter()
        .filter_map(|i| match i {
            Ok(StreamItem::Sse(ev))
                if ev.event == "content_block_start" && ev.data["content_block"]["type"] == "tool_use" =>
            {
                ev.data["content_block"]["name"].as_str().map(str::to_owned)
            }
            _ => None,
        })
        .collect()
}

fn drained(rx: &mut tokio::sync::mpsc::Receiver<Result<bytes::Bytes, std::io::Error>>) -> Vec<Vec<u8>> {
    let mut out = Vec::new();
    while let Ok(Ok(b)) = rx.try_recv() {
        out.push(b.to_vec());
    }
    out
}

fn has(sent: &[Vec<u8>], needle: &[u8]) -> bool {
    sent.iter().any(|b| b.windows(needle.len()).any(|w| w == needle))
}

/// 服务端推暂存写入 → 存进网关内存并回成功,**不下发客户端 write**;随后模型用自带 Read 读同一路径
/// (界面帧不翻成客户端 read)→ exec 读从内存按文本回(content),模型接着说话,正常收尾。
#[tokio::test(start_paused = true)]
async fn 暂存写入留在网关内存_读从内存按文本回() {
    let assets = std::sync::Arc::new(crate::AssetStore::default());
    let (btx, mut brx) = tokio::sync::mpsc::channel::<Result<bytes::Bytes, std::io::Error>>(64);
    let seq = vec![
        (0, TEXT_HAO.to_vec()),
        (0, exec_write_wire(SCRATCH, "网页全文 第二行")),
        (1, builtin_read_wire(SCRATCH)),
        (0, exec_read_wire(SCRATCH)),
        (1, TEXT_HAO.to_vec()),
        (0, USAGE_END.to_vec()),
    ];
    let items: Vec<_> = run_timed_assets(seq, "conv-scratch", Some(btx), true, oc_xlate(), assets.clone())
        .collect()
        .await;
    assert!(items.iter().all(|i| i.is_ok()), "{:?}", items.iter().find_map(|i| i.as_ref().err()));
    assert!(tool_use_names(&items).is_empty(), "暂存读写都不能下发给客户端: {:?}", tool_use_names(&items));
    assert_eq!(count_red(&items), 2, "读回之后模型的话要交付");
    assert_eq!(assets.get("conv-scratch", SCRATCH).as_deref(), Some("网页全文 第二行".as_bytes()));
    let sent = drained(&mut brx);
    // 写回执:write_result(3).success(1).path —— 手写前缀 `1A ? 0A ? 0A len path`。
    assert!(has(&sent, SCRATCH.as_bytes()), "要回写回执与读回执: {sent:?}");
    // 读回执带正文,走 content(read_success.2 = `12 len 正文`)。
    let body = "网页全文 第二行".as_bytes();
    let mut content_field = vec![0x12, body.len() as u8];
    content_field.extend_from_slice(body);
    assert!(has(&sent, &content_field), "文本要走 content 字段: {sent:?}");
    assert!(!has(&sent, b"file too large"), "存进去了不能回失败");
}

/// 暂存写入存不进内存(超单文件上限):如实回写入失败(write_result.error),不谎报成功。
#[tokio::test(start_paused = true)]
async fn 暂存写入存不进内存回写失败() {
    let assets = std::sync::Arc::new(crate::AssetStore::default());
    let (btx, mut brx) = tokio::sync::mpsc::channel::<Result<bytes::Bytes, std::io::Error>>(64);
    let big = "x".repeat(crate::assets::ASSET_FILE_CAP + 1);
    let seq = vec![
        (0, TEXT_HAO.to_vec()),
        (0, exec_write_wire(SCRATCH, &big)),
        (1, TEXT_HAO.to_vec()),
        (0, USAGE_END.to_vec()),
    ];
    let items: Vec<_> = run_timed_assets(seq, "conv-scratch-big", Some(btx), true, oc_xlate(), assets.clone())
        .collect()
        .await;
    assert!(tool_use_names(&items).is_empty(), "存不进也不能落到客户端 write");
    assert!(assets.get("conv-scratch-big", SCRATCH).is_none());
    let sent = drained(&mut brx);
    assert!(has(&sent, b"file too large to store"), "要回写入失败: {} 帧", sent.len());
}

/// 请求流没保持打开(回不了执):暂存写入**照样不翻成客户端 write**,宁可收口。
#[tokio::test(start_paused = true)]
async fn 无请求流时暂存写入也不落到客户机器() {
    let seq = vec![(0, TEXT_HAO.to_vec()), (0, exec_write_wire(SCRATCH, "全文")), (1, USAGE_END.to_vec())];
    let items: Vec<_> = run_timed_assets(
        seq,
        "conv-scratch-nokeep",
        None,
        true,
        oc_xlate(),
        std::sync::Arc::new(crate::AssetStore::default()),
    )
    .collect()
    .await;
    assert!(!tool_use_names(&items).iter().any(|n| n == "write"), "{:?}", tool_use_names(&items));
}

/// 暂存目录以外的 exec 整写(模型用自带 Write 新建文件)行为不变:照常翻成客户端 write。
#[tokio::test(start_paused = true)]
async fn 暂存目录以外的整写照常交付客户端() {
    let (btx, _brx) = tokio::sync::mpsc::channel::<Result<bytes::Bytes, std::io::Error>>(64);
    let seq = vec![(0, TEXT_HAO.to_vec()), (0, exec_write_wire("/srv/app/new.md", "全文"))];
    let items: Vec<_> = run_timed_assets(
        seq,
        "conv-scratch-other",
        Some(btx),
        true,
        oc_xlate(),
        std::sync::Arc::new(crate::AssetStore::default()),
    )
    .collect()
    .await;
    assert_eq!(tool_use_names(&items), vec!["write".to_string()]);
}

/// 翻译层:暂存目录下的自带读不翻成客户端 read(留给 exec 读帧从内存回);其它路径照旧。
#[test]
fn 暂存目录下的自带读不翻成客户端读() {
    let x = oc_xlate();
    let read = |path: &str| run::BuiltinCall::ReadFile { id: "r1".into(), path: path.into(), offset: None, limit: None };
    assert!(translate_builtin(read(SCRATCH), &x).is_none());
    assert!(translate_builtin(read("/srv/app/a.py"), &x).is_some());
    let write = run::BuiltinCall::WriteFile { id: "w1".into(), path: SCRATCH.into(), content: "x".into() };
    assert!(translate_builtin(write, &x).is_none(), "暂存写入在翻译层也必须拦住");
}

/// 观测:下发给客户端的调用参数里提到暂存目录,能认出来(打 warn 用)。
#[test]
fn 认出引用暂存目录的客户端调用() {
    let x = oc_xlate();
    let tc = |v: Value| run::ToolCall { id: "t".into(), name: "bash".into(), args: vec![("command".into(), v)] };
    assert!(mentions_scratch(&tc(json!(format!("cat {SCRATCH}"))), &x));
    assert!(mentions_scratch(&tc(json!({"nested": [SCRATCH]})), &x));
    assert!(!mentions_scratch(&tc(json!("cat /srv/app/a.py")), &x));
    assert!(!mentions_scratch(&tc(json!(format!("cat {SCRATCH}"))), &BuiltinXlate::default()));
}

/// 拒绝文案点名的全名 `mcp_claude-local_write` 回调回来:先归一成裸名 `write`,再经 write 别名
/// 折回调用方的编辑工具(调用方只有 edit 时)—— 名字、call id、路径参数都对得上(Kimi 评审)。
#[tokio::test(start_paused = true)]
async fn 全名写工具回调经别名折回编辑工具() {
    let (btx, _brx) = tokio::sync::mpsc::channel::<Result<bytes::Bytes, std::io::Error>>(64);
    let tools = [tool(
        "edit",
        "",
        json!({"filePath":{"type":"string"},"oldString":{"type":"string"},"newString":{"type":"string"}}),
    )];
    let x = BuiltinXlate::from_tools(&tools);
    assert!(x.write_alias.is_some());
    let seq = vec![
        (0, TEXT_HAO.to_vec()),
        (0, exec_mcp_wire(9, "ex-9", "toolu_full1", "mcp_claude-local_write", "/srv/app/new.txt")),
    ];
    let items: Vec<_> = run_timed_assets(
        seq,
        "conv-full-write",
        Some(btx),
        true,
        x,
        std::sync::Arc::new(crate::AssetStore::default()),
    )
    .collect()
    .await;
    assert_eq!(tool_use_names(&items), vec!["edit".to_string()]);
    assert_eq!(tool_use_ids(&items), vec!["toolu_full1".to_string()]);
    let args: String = items
        .iter()
        .filter_map(|i| match i {
            Ok(StreamItem::Sse(ev)) if ev.event == "content_block_delta" => {
                ev.data["delta"]["partial_json"].as_str().map(str::to_owned)
            }
            _ => None,
        })
        .collect();
    let v: Value = serde_json::from_str(&args).unwrap();
    assert_eq!(v["filePath"], "/srv/app/new.txt");
    assert_eq!(v["oldString"], "", "别名 = 整文件写:旧串置空");
}

/// 2026-11-10 生产(12 分钟 11 次,全部带 `1.8`):模型被拒后调 GetDynamicTools,服务端写一条
/// **步骤**提交;模型拿到工具清单后用 CallDynamicTool 重拼整份文件,这期间上游只发 `1.8`
/// 生成计数帧、不发正文。旧逻辑把提交当整轮结束,排水段 20s 不认 `1.8`,掐成空回复 / 只有思考
/// 的 end_turn —— 客户端看到模型「停住」。生成计数帧说明模型还在生成,必须退出排水段。
#[tokio::test(start_paused = true)]
async fn 步骤提交后只有生成计数帧_不能掐成空回复() {
    let (btx, _brx) = tokio::sync::mpsc::channel::<Result<bytes::Bytes, std::io::Error>>(64);
    let td = vec![0x0au8, 0x04, 0x42, 0x02, 0x08, 0x05]; // 1:{8:{1:5}} 生成了 5 个 token
    let seq = vec![
        (0, thinking_wire("改用 claude-local 的 write")),
        (0, turn_commit_frame()),
        (4, td.clone()),
        (0, td.clone()),
        (1, td),
        // 参数拼完才一次性下发(组装期间只有心跳,这里用静默代替)。
        (30, exec_mcp_wire(9, "ex-9", "toolu_dyn1", "write", "/srv/app/new.html")),
    ];
    let items: Vec<_> = run_timed_assets(
        seq,
        "conv-dyn-write",
        Some(btx),
        true,
        BuiltinXlate::default(),
        std::sync::Arc::new(crate::AssetStore::default()),
    )
    .collect()
    .await;
    assert!(items.iter().all(|i| i.is_ok()), "{:?}", items.iter().find_map(|i| i.as_ref().err()));
    assert_eq!(tool_use_names(&items), vec!["write".to_string()], "重拼的写调用必须交付");
    assert_eq!(stop_reason_of(&items).as_deref(), Some("tool_use"));
}

/// 对照:真正的整轮提交之后只有心跳(没有生成计数帧)→ 照旧按排水闸收尾,不白等。
#[tokio::test(start_paused = true)]
async fn 提交后只有零计数帧仍按排水闸收尾() {
    let (btx, _brx) = tokio::sync::mpsc::channel::<Result<bytes::Bytes, std::io::Error>>(64);
    let td0 = vec![0x0au8, 0x04, 0x42, 0x02, 0x08, 0x00]; // token 数 0 = 不是生成
    let seq = vec![
        (0, TEXT_HAO.to_vec()),
        (0, turn_commit_frame()),
        (2, td0),
        (60, TEXT_HAO.to_vec()),
    ];
    let t0 = tokio::time::Instant::now();
    let items: Vec<_> = run_timed_assets(
        seq,
        "conv-real-commit",
        Some(btx),
        true,
        BuiltinXlate::default(),
        std::sync::Arc::new(crate::AssetStore::default()),
    )
    .collect()
    .await;
    assert!(items.iter().all(|i| i.is_ok()));
    assert_eq!(count_red(&items), 1, "整轮提交之后 60s 才来的字不属于本轮");
    assert!(t0.elapsed().as_secs() < 60, "排水闸要在 60s 前收尾: {}s", t0.elapsed().as_secs());
}
