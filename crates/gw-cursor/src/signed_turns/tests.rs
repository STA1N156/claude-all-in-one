use super::*;
use serde_json::json;

/// 照服务端实物形态造一个 assistant blob(2026-11-10 KV 转储:reasoning 带 modelName 与签名,
/// anthropicNativeContent 是 JSON 字符串)。全局表在测试间共享,会话名各用各的。
fn server_blob(thinking: &str, sig: &str, text: &str, calls: &[(&str, &str)]) -> Vec<u8> {
    let mut content = vec![json!({
        "type": "reasoning", "text": thinking,
        "providerOptions": {"cursor": {"modelName": "claude-4.5-opus"}},
        "signature": sig
    })];
    if !text.is_empty() {
        content.push(json!({"type": "text", "text": text}));
    }
    for (id, tool) in calls {
        content.push(json!({
            "type": "tool-call", "toolCallId": id, "toolName": tool,
            "args": {"namespace": "claude-local", "toolName": "Read", "arguments": {"file_path": "a"}}
        }));
    }
    let native = json!([{"type": "thinking", "thinking": thinking, "signature": sig}]).to_string();
    serde_json::to_vec(&json!({
        "role": "assistant", "content": content, "id": "1",
        "providerOptions": {"cursor": {"anthropicNativeContent": native}}
    }))
    .unwrap()
}

fn scope(session: &str) -> Scope {
    Scope { session: session.into(), account: "acc-a".into(), model: "claude-opus-5-5".into(), run: format!("run-{session}") }
}

/// 客户端带回来的形态:我们下发的思考没有签名,正文与 tool_use id 同服务端那份。
fn client_msg(text: &str, ids: &[&str]) -> Value {
    let mut blocks = vec![json!({"type": "thinking", "thinking": "想了想", "signature": ""})];
    if !text.is_empty() {
        blocks.push(json!({"type": "text", "text": text}));
    }
    for id in ids {
        blocks.push(json!({"type": "tool_use", "id": id, "name": "Read", "input": {"file_path": "a"}}));
    }
    Value::Array(blocks)
}

#[test]
fn 同会话同号同模型_原样取回() {
    let s = scope("sess-hit");
    let blob = server_blob("先看文件", "SIG-1", "我来读一下。", &[("call-1-0", DYNAMIC_TOOL)]);
    assert!(capture(&s, &blob));
    match lookup(&s, &client_msg("我来读一下。", &["call-1-0"])) {
        Lookup::Hit { blobs: got, thinking, raw_ids } => {
            assert_eq!(got.len(), 1);
            assert_eq!(*got[0], blob, "必须逐字节原样(签名覆盖内容,改一个字节都会被拒)");
            assert_eq!(&*thinking, "先看文件");
            assert!(raw_ids.is_empty(), "id 本来就一致时不需要映射");
        }
        other => panic!("应命中,实际 {other:?}"),
    }
    // 正文首尾空白不同也算同一条(我们下发与客户端回传之间可能有空白差)。
    assert!(matches!(lookup(&s, &client_msg("  我来读一下。\n", &["call-1-0"])), Lookup::Hit { .. }));
}

#[test]
fn 别的会话_别的号_别的模型都不复用() {
    let s = scope("sess-iso");
    assert!(capture(&s, &server_blob("思考", "SIG", "好的", &[])));
    let msg = client_msg("好的", &[]);
    // 不同会话里一模一样的短回复,绝不能串过去。
    assert!(matches!(lookup(&scope("sess-iso-其它"), &msg), Lookup::Miss));
    let mut other_acc = s.clone();
    other_acc.account = "acc-b".into();
    assert!(matches!(lookup(&other_acc, &msg), Lookup::OtherAccount));
    let mut other_model = s.clone();
    other_model.model = "claude-sonnet-5-5".into();
    assert!(matches!(lookup(&other_model, &msg), Lookup::OtherModel));
    // 正文不同 → 对不上。
    assert!(matches!(lookup(&s, &client_msg("好的。", &[])), Lookup::Miss));
}

#[test]
fn 只收带签名思考且工具全是客户端工具的assistant() {
    let s = scope("sess-filter");
    // 没签名(sonnet 简单题不思考时就是这样)。
    assert!(!capture(&s, &server_blob("", "", "直接答", &[])));
    // 含服务端自带工具的调用:随后的工具结果按客户端工具写,原样复用会对不上。
    assert!(!capture(&s, &server_blob("想", "SIG", "", &[("call-2-0", "ReadFile")])));
    // user / tool 消息、非 JSON。
    let user = serde_json::to_vec(&json!({"role": "user", "content": [{"type": "text", "text": "x"}], "signature": "s"})).unwrap();
    assert!(!capture(&s, &user));
    assert!(!capture(&s, b"\x0a\x02binary"));
}

#[test]
fn 原始id带第二段时_记下客户端id到原始id的映射() {
    let s = scope("sess-rawid");
    let raw = "call-9-0\nfc_abc_0";
    assert!(capture(&s, &server_blob("想", "SIG", "", &[(raw, DYNAMIC_TOOL)])));
    match lookup(&s, &client_msg("", &["call-9-0"])) {
        Lookup::Hit { raw_ids, .. } => assert_eq!(raw_ids, vec![("call-9-0".to_string(), raw.to_string())]),
        other => panic!("应命中,实际 {other:?}"),
    }
}

#[test]
fn 被拒之后清掉本会话旧条目_只留之后新采集的() {
    let s = scope("sess-purge");
    assert!(capture(&s, &server_blob("旧1", "SIG-1", "旧回复1", &[])));
    assert!(capture(&s, &server_blob("旧2", "SIG-2", "旧回复2", &[])));
    let o = scope("sess-purge-其它");
    assert!(capture(&o, &server_blob("x", "S", "别人的回复", &[])));
    assert_eq!(purge_session(&s.session), 2, "本会话两条全删");
    assert!(matches!(lookup(&s, &client_msg("旧回复1", &[])), Lookup::Miss));
    assert!(matches!(lookup(&s, &client_msg("旧回复2", &[])), Lookup::Miss));
    // 拒绝之后新采集的照常复用。
    assert!(capture(&s, &server_blob("新", "SIG-new", "新回复", &[])));
    assert!(matches!(lookup(&s, &client_msg("新回复", &[])), Lookup::Hit { .. }));
    // 别的会话不受影响。
    assert!(matches!(lookup(&o, &client_msg("别人的回复", &[])), Lookup::Hit { .. }));
}

#[test]
fn 过期条目不复用() {
    let s = scope("sess-ttl");
    let past = Instant::now();
    assert!(capture_at(&s, &server_blob("想", "SIG", "过期的", &[]), past));
    let later = past + TTL + Duration::from_secs(1);
    assert!(matches!(lookup_at(&s, &client_msg("过期的", &[]), later), Lookup::Miss));
}

#[test]
fn 空消息不建键() {
    assert!(client_fingerprint(&json!([{"type": "thinking", "thinking": "x"}])).is_none());
    assert!(client_fingerprint(&json!("   ")).is_none());
}

#[test]
fn 同会话两条一模一样的回复_有歧义不复用_同一份重推不算() {
    let s = scope("sess-dup");
    let first = server_blob("第一次的思考", "SIG-1", "好的", &[]);
    assert!(capture(&s, &first));
    // 服务端把同一份再推一遍:不算歧义。
    assert!(capture(&s, &first));
    assert!(matches!(lookup(&s, &client_msg("好的", &[])), Lookup::Hit { .. }));
    // 同一会话里另一条也是「好的」:分不清哪条是哪条的思考,不复用。
    assert!(capture(&s, &server_blob("第二次的思考", "SIG-2", "好的", &[])));
    assert!(matches!(lookup(&s, &client_msg("好的", &[])), Lookup::Ambiguous));
}

#[test]
fn 工具名进键_mcp全名前缀按裸名比() {
    let s = scope("sess-toolname");
    // 服务端 blob 里工具名是 MCP 全名(模型学到全名直接调时),客户端看到的是裸名。
    let mut v: Value = serde_json::from_slice(&server_blob("想", "SIG", "", &[("call-t-0", DYNAMIC_TOOL)])).unwrap();
    v["content"][1]["args"]["toolName"] = json!("mcp_claude-local_Read");
    assert!(capture(&s, &serde_json::to_vec(&v).unwrap()));
    assert!(matches!(lookup(&s, &client_msg("", &["call-t-0"])), Lookup::Hit { .. }));
    // 同 id 换了工具名:对不上。
    let other = json!([{"type": "tool_use", "id": "call-t-0", "name": "Write", "input": {}}]);
    assert!(matches!(lookup(&s, &other), Lookup::Miss));
}

// ---- 「查说明 → 结果 → 调用」成组(2026-11-11 probe_sigcap 实物形态) ----

/// 查说明那步:签名思考 + 正文 + `GetDynamicTools`(args 只有 namespace/toolName)。
fn lookup_step(thinking: &str, sig: &str, text: &str, call_id: &str, tool: Option<&str>) -> Vec<u8> {
    let mut args = json!({"namespace": "claude-local"});
    if let Some(t) = tool {
        args["toolName"] = json!(t);
    }
    let mut content = vec![json!({
        "type": "reasoning", "text": thinking, "signature": sig,
        "providerOptions": {"cursor": {"modelName": "claude-opus-5-5-high"}}
    })];
    if !text.is_empty() {
        content.push(json!({"type": "text", "text": text}));
    }
    content.push(json!({"type": "tool-call", "toolCallId": call_id, "toolName": LOOKUP_TOOL, "args": args}));
    serde_json::to_vec(&json!({"role": "assistant", "content": content, "id": "1",
        "providerOptions": {"cursor": {"anthropicNativeContent": "[]"}}}))
    .unwrap()
}

/// 服务端自己回的查说明结果(role = tool)。
fn lookup_result(call_id: &str) -> Vec<u8> {
    serde_json::to_vec(&json!({"role": "tool", "content": [{
        "type": "tool-result", "toolCallId": call_id, "toolName": LOOKUP_TOOL,
        "result": "参数说明", "experimental_content": [{"type": "text", "text": "参数说明"}]
    }], "id": call_id, "providerOptions": {"cursor": {"highLevelToolCallResult": {"isError": false}}}}))
    .unwrap()
}

/// 真正调用客户端工具那步:没有思考、没有正文。
fn call_step(call_id: &str, tool: &str) -> Vec<u8> {
    serde_json::to_vec(&json!({"role": "assistant", "content": [{
        "type": "tool-call", "toolCallId": call_id, "toolName": DYNAMIC_TOOL,
        "args": {"namespace": "claude-local", "toolName": tool, "arguments": {"file_path": "a"}}
    }], "id": "2", "providerOptions": {"cursor": {"anthropicNativeContent": "[]"}}}))
    .unwrap()
}

/// 客户端收到的合并形态:查说明那步的思考与正文 + 调用那步的 tool_use。
fn client_call(text: &str, id: &str, tool: &str) -> Value {
    json!([
        {"type": "thinking", "thinking": "想了想", "signature": ""},
        {"type": "text", "text": text},
        {"type": "tool_use", "id": id, "name": tool, "input": {"file_path": "a"}}
    ])
}

#[test]
fn 查说明_结果_调用三步成组_按原顺序逐字节取回() {
    let s = scope("sess-group");
    let a = lookup_step("先想想怎么改", "SIG-A", "我把别名改成副本。", "toolu_lk1", Some("Edit"));
    let ar = lookup_result("toolu_lk1");
    let b = call_step("toolu_call1", "Edit");
    assert!(!capture(&s, &a), "查说明那步先挂着");
    assert!(!capture(&s, &ar));
    assert!(capture(&s, &b), "收尾那步到了才入表");
    match lookup(&s, &client_call("我把别名改成副本。", "toolu_call1", "Edit")) {
        Lookup::Hit { blobs, thinking, raw_ids } => {
            let got: Vec<Vec<u8>> = blobs.iter().map(|x| x.as_ref().clone()).collect();
            assert_eq!(got, vec![a, ar, b], "三步按原顺序、逐字节");
            assert_eq!(&*thinking, "先想想怎么改");
            assert!(raw_ids.is_empty());
        }
        other => panic!("应命中,实际 {other:?}"),
    }
}

#[test]
fn 查说明组只在同一运行里拼() {
    let s = scope("sess-group-run");
    let other_run = Scope { run: "别的运行".into(), ..s.clone() };
    assert!(!capture(&s, &lookup_step("想", "SIG", "改一下。", "lk-r", Some("Edit"))));
    assert!(!capture(&s, &lookup_result("lk-r")));
    // 别的运行(子代理与主对话共用稳定会话 ID)的收尾步骤:不拼;它自己没签名 → 不收。
    assert!(!capture(&other_run, &call_step("call-r", "Edit")));
    assert!(matches!(lookup(&s, &client_call("改一下。", "call-r", "Edit")), Lookup::Miss));
}

#[test]
fn 调的工具没查过说明_或查说明结果没到_都不拼() {
    let s = scope("sess-group-guard");
    assert!(!capture(&s, &lookup_step("想", "SIG", "改。", "lk-g", Some("Edit"))));
    assert!(!capture(&s, &lookup_result("lk-g")));
    assert!(!capture(&s, &call_step("call-g", "Bash")), "查的是 Edit、调的是 Bash");
    assert!(matches!(lookup(&s, &client_call("改。", "call-g", "Bash")), Lookup::Miss));
    // 查说明的结果还没到就来了收尾步骤。
    assert!(!capture(&s, &lookup_step("想", "SIG", "再改。", "lk-g2", Some("Edit"))));
    assert!(!capture(&s, &call_step("call-g2", "Edit")));
    assert!(matches!(lookup(&s, &client_call("再改。", "call-g2", "Edit")), Lookup::Miss));
}

#[test]
fn 中间夹了服务端自带工具的步骤_组作废() {
    let s = scope("sess-group-break");
    assert!(!capture(&s, &lookup_step("想", "SIG", "改。", "lk-b", Some("Edit"))));
    assert!(!capture(&s, &lookup_result("lk-b")));
    assert!(!capture(&s, &server_blob("", "", "", &[("call-x", "ReadFile")])));
    assert!(!capture(&s, &call_step("call-b", "Edit")));
    assert!(matches!(lookup(&s, &client_call("改。", "call-b", "Edit")), Lookup::Miss));
}

#[test]
fn 查说明没指明工具名_调什么都算查过() {
    let s = scope("sess-group-any");
    assert!(!capture(&s, &lookup_step("想", "SIG", "跑一下。", "lk-a", None)));
    assert!(!capture(&s, &lookup_result("lk-a")));
    assert!(capture(&s, &call_step("call-a", "Bash")));
    assert!(matches!(lookup(&s, &client_call("跑一下。", "call-a", "Bash")), Lookup::Hit { .. }));
}

#[test]
fn 查说明组过期_或会话被清_都不再拼() {
    let s = scope("sess-group-ttl");
    let t0 = Instant::now();
    assert!(!capture_at(&s, &lookup_step("想", "SIG", "改。", "lk-t", Some("Edit")), t0));
    assert!(!capture_at(&s, &lookup_result("lk-t"), t0));
    let late = t0 + PENDING_TTL + Duration::from_secs(1);
    assert!(!capture_at(&s, &call_step("call-t", "Edit"), late));

    let p = scope("sess-group-purge");
    assert!(!capture(&p, &lookup_step("想", "SIG", "改。", "lk-p", Some("Edit"))));
    assert!(!capture(&p, &lookup_result("lk-p")));
    purge_session(&p.session);
    assert!(!capture(&p, &call_step("call-p", "Edit")), "会话被清后挂着的组也作废");
}

#[test]
fn 查说明组里没有任何签名_不收() {
    let s = scope("sess-group-nosig");
    assert!(!capture(&s, &lookup_step("", "", "改。", "lk-n", Some("Edit"))));
    assert!(!capture(&s, &lookup_result("lk-n")));
    assert!(!capture(&s, &call_step("call-n", "Edit")));
}

/// 实物里不思考的步骤**没有** reasoning、也没有 `signature` 键(不是空签名)。
fn unsigned_step(parts: Value) -> Vec<u8> {
    serde_json::to_vec(&json!({"role": "assistant", "content": parts, "id": "3",
        "providerOptions": {"cursor": {"anthropicNativeContent": "[]"}}}))
    .unwrap()
}

#[test]
fn 查说明后没签名的纯文字收尾_整组照样入表() {
    let s = scope("sess-group-textend");
    assert!(!capture(&s, &lookup_step("想", "SIG", "我查一下。", "lk-e", Some("Edit"))));
    assert!(!capture(&s, &lookup_result("lk-e")));
    // 查完说明决定不调了,直接回文字:这一步没签名、不含中转工具名。
    assert!(capture(&s, &unsigned_step(json!([{"type": "text", "text": "不用改了。"}]))));
    let client = json!([
        {"type": "thinking", "thinking": "想了想", "signature": ""},
        {"type": "text", "text": "我查一下。"},
        {"type": "text", "text": "不用改了。"}
    ]);
    match lookup(&s, &client) {
        Lookup::Hit { blobs, .. } => assert_eq!(blobs.len(), 3),
        other => panic!("应命中,实际 {other:?}"),
    }
}

#[test]
fn 中间夹了没签名的自带工具步骤_组作废() {
    let s = scope("sess-group-break2");
    assert!(!capture(&s, &lookup_step("想", "SIG", "改。", "lk-u", Some("Edit"))));
    assert!(!capture(&s, &lookup_result("lk-u")));
    assert!(!capture(&s, &unsigned_step(json!([
        {"type": "tool-call", "toolCallId": "call-rf", "toolName": "ReadFile", "args": {"path": "a"}}
    ]))));
    assert!(!capture(&s, &call_step("call-u", "Edit")));
    assert!(matches!(lookup(&s, &client_call("改。", "call-u", "Edit")), Lookup::Miss));
}

#[test]
fn 服务端重推同一步_无操作() {
    let s = scope("sess-group-repush");
    let a = lookup_step("想", "SIG", "改一下。", "lk-p2", Some("Edit"));
    let ar = lookup_result("lk-p2");
    let b = call_step("call-p2", "Edit");
    assert!(!capture(&s, &a));
    assert!(!capture(&s, &ar));
    assert!(!capture(&s, &ar), "结果重推");
    assert!(!capture(&s, &a), "查说明那步重推");
    assert!(capture(&s, &b));
    let msg = client_call("改一下。", "call-p2", "Edit");
    match lookup(&s, &msg) {
        Lookup::Hit { blobs, .. } => {
            let got: Vec<Vec<u8>> = blobs.iter().map(|x| x.as_ref().clone()).collect();
            assert_eq!(got, vec![a.clone(), ar.clone(), b.clone()], "组里不能出现重复的步骤");
        }
        other => panic!("应命中,实际 {other:?}"),
    }
    // 组入表之后收尾那步再被推一遍:单独没签名,不入表,也不影响已有的组。
    assert!(!capture(&s, &b));
    assert!(matches!(lookup(&s, &msg), Lookup::Hit { .. }));
}

#[test]
fn 组入表后带签名的收尾步骤被重推_不算歧义() {
    // 查说明那步没有正文时,单独重推的收尾步骤与整组指纹相同(都只剩工具 id),才会撞键。
    let s = scope("sess-group-repush-signed");
    let a = lookup_step("先想", "SIG-A", "", "lk-s", Some("Edit"));
    let ar = lookup_result("lk-s");
    // 收尾那步自己也带思考(交错思考)。
    let mut bv: Value = serde_json::from_slice(&call_step("call-s", "Edit")).unwrap();
    bv["content"].as_array_mut().unwrap().insert(0, json!({"type": "reasoning", "text": "再想", "signature": "SIG-B"}));
    let b = serde_json::to_vec(&bv).unwrap();
    assert!(!capture(&s, &a));
    assert!(!capture(&s, &ar));
    assert!(capture(&s, &b));
    let _ = capture(&s, &b); // 重推:前几步已不在挂着的表里,只剩收尾这一步
    let msg = json!([
        {"type": "thinking", "thinking": "想了想", "signature": ""},
        {"type": "tool_use", "id": "call-s", "name": "Edit", "input": {"file_path": "a"}}
    ]);
    match lookup(&s, &msg) {
        Lookup::Hit { blobs, thinking, .. } => {
            assert_eq!(blobs.len(), 3, "保留完整组,不被单步覆盖");
            assert_eq!(&*thinking, "先想\n再想");
        }
        other => panic!("应命中且不算歧义,实际 {other:?}"),
    }
}
