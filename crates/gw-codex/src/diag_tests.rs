use super::*;

const REQ: &str = "gpt-6.2-astra";

fn diag() -> CodexDiag {
    CodexDiag::new(Instant::now(), &[], REQ)
}

fn headers() -> Vec<(String, String)> {
    vec![
        ("X-Codex-Safety-Buffering-Enabled".into(), "true".into()),
        ("x-codex-safety-buffering-faster-model".into(), "gpt-6-luna".into()),
        ("x-codex-turn-state".into(), "a".repeat(780)),
        ("set-cookie".into(), "model_session=secret".into()),
        ("content-type".into(), "text/event-stream".into()),
    ]
}

// ── 既有行为 ──

#[test]
fn 只收安全缓冲与模型类响应头_票只记长度_不收cookie() {
    let d = CodexDiag::new(Instant::now(), &headers(), REQ);
    assert_eq!(d.turn_state_len, 780);
    let names: Vec<_> = d.headers.iter().map(|(k, _)| k.as_str()).collect();
    assert!(names.contains(&"x-codex-safety-buffering-enabled"));
    assert!(names.contains(&"x-codex-safety-buffering-faster-model"));
    assert!(!names.iter().any(|n| n.contains("cookie")), "{names:?}");
    assert!(!names.contains(&"content-type"));
    assert!(!names.contains(&"x-codex-turn-state"), "票原文不进日志");
    assert_eq!(d.server_model("http"), None, "faster-model 是备选,不是实际模型");
    assert!(!d.rerouted("http"));
}

#[test]
fn 完成事件取模型名_安全缓冲_实际推理档() {
    let mut d = diag();
    d.observe("response.output_text.delta", r#"{"type":"response.output_text.delta","delta":"x"}"#);
    assert!(d.first_output.is_some());
    d.observe(
        "response.completed",
        r#"{"type":"response.completed","response":{"model":"gpt-6.2-sol","reasoning":{"effort":"high"},"safety_buffering":false}}"#,
    );
    assert_eq!(d.end, "completed");
    assert_eq!(d.response_model.as_deref(), Some("gpt-6.2-sol"));
    assert_eq!(d.safety_buffering, Some(false));
    assert_eq!(d.effort.as_deref(), Some("high"));
    assert_eq!(d.sb_engaged, 0, "false 只表示在名单里,不算被扣");
}

#[test]
fn 安全缓冲字段在事件顶层也能取到() {
    let mut d = diag();
    d.observe("response.completed", r#"{"type":"response.completed","response":{"model":"m"},"safety_buffering":true}"#);
    assert_eq!(d.safety_buffering, Some(true));
}

#[test]
fn 出字速度_样本太短不给() {
    let mut d = diag();
    assert_eq!(d.tokens_per_sec(1000, Instant::now()), None, "没有增量");
    let start = Instant::now();
    d.first_output = Some(start);
    assert_eq!(d.tokens_per_sec(1000, start + std::time::Duration::from_millis(500)), None, "不足 1 秒");
    assert_eq!(d.tokens_per_sec(10, start + std::time::Duration::from_secs(5)), None, "输出太少");
    let v = d.tokens_per_sec(300, start + std::time::Duration::from_secs(10)).unwrap();
    assert!((v - 30.0).abs() < 1e-9);
}

#[test]
fn 名字含关键词的令牌类头不进日志_白名单头的怪值不记原值() {
    let h = vec![
        ("x-model-api-key".to_string(), "sk-secret".to_string()),
        ("x-buffer-token".to_string(), "tok".to_string()),
        ("x-safety-account".to_string(), "user@example.com".to_string()),
        ("x-codex-safety-buffering-faster-model".to_string(), "Bearer abc def".to_string()),
        ("openai-model".to_string(), "x".repeat(65)),
    ];
    let d = CodexDiag::new(Instant::now(), &h, REQ);
    let joined = format!("{:?}", d.headers);
    assert!(!joined.contains("sk-secret") && !joined.contains("tok") && !joined.contains("example.com"), "{joined}");
    assert_eq!(
        d.headers,
        vec![
            ("x-codex-safety-buffering-faster-model".to_string(), INVALID.to_string()),
            ("openai-model".to_string(), INVALID.to_string()),
        ]
    );
    assert!(!d.rerouted("http"), "取不到合法模型名时不判改道");
}

#[test]
fn 请求推理档直接从请求体读_不依赖统计元数据() {
    assert_eq!(requested_effort(r#"{"model":"m","reasoning":{"effort":"high"},"input":[]}"#).as_deref(), Some("high"));
    assert_eq!(requested_effort(r#"{"model":"m","input":[]}"#), None);
    assert_eq!(requested_effort("not json"), None);
}

#[test]
fn 计时起点由调用方给_含建连耗时() {
    let started = Instant::now() - std::time::Duration::from_secs(3);
    let d = CodexDiag::new(started, &[], REQ);
    assert!(d.started.elapsed() >= std::time::Duration::from_secs(3));
}

// ── 改道(服务端模型) ──

#[test]
fn http_响应头模型与请求不同_判改道_大小写不敏感() {
    let h = vec![("OpenAI-Model".to_string(), "gpt-6-luna".to_string())];
    let d = CodexDiag::new(Instant::now(), &h, REQ);
    assert_eq!(d.server_model("http"), Some("gpt-6-luna"));
    assert!(d.rerouted("http"));
    let same = CodexDiag::new(Instant::now(), &[("openai-model".into(), "GPT-6.2-ASTRA".into())], REQ);
    assert!(!same.rerouted("http"), "大小写不敏感,同官方客户端");
}

#[test]
fn websocket_握手头是连接级旧值_本轮无事件模型时不采信() {
    let h = vec![("openai-model".to_string(), "gpt-6-luna".to_string())];
    let d = CodexDiag::new(Instant::now(), &h, REQ);
    assert_eq!(d.server_model("ws"), None);
    assert!(!d.rerouted("ws"));
}

#[test]
fn websocket_本轮事件模型与握手旧值不同_以事件为准() {
    let h = vec![("openai-model".to_string(), REQ.to_string())];
    let mut d = CodexDiag::new(Instant::now(), &h, REQ);
    d.observe(
        "response.metadata",
        r#"{"type":"response.metadata","headers":{"openai-model":["gpt-6-luna"]},"metadata":{}}"#,
    );
    assert_eq!(d.server_model("ws"), Some("gpt-6-luna"));
    assert!(d.rerouted("ws"));
}

#[test]
fn 元数据事件的headers里取服务端模型与票长度() {
    let mut d = diag();
    d.observe(
        "response.metadata",
        r#"{"type":"response.metadata","headers":{"openai-model":["gpt-6-luna"],"x-codex-turn-state":"gAAAAAxyz"},"metadata":{}}"#,
    );
    assert_eq!(d.server_model("ws"), Some("gpt-6-luna"));
    assert_eq!(d.meta_turn_state_len, 9, "票只记长度");
    assert!(d.rerouted("ws"));
}

#[test]
fn response_headers_优先于事件顶层headers() {
    let mut d = diag();
    d.observe(
        "response.created",
        r#"{"type":"response.created","response":{"headers":{"openai-model":"gpt-6.2-astra"}},"headers":{"openai-model":"gpt-6-luna"}}"#,
    );
    assert_eq!(d.server_model("ws"), Some(REQ));
    assert!(!d.rerouted("ws"));
}

#[test]
fn 先异后同也算改道过_后到的怪值不清除结论() {
    let mut d = diag();
    d.observe("response.created", r#"{"type":"response.created","headers":{"openai-model":"gpt-6-luna"}}"#);
    d.observe("response.in_progress", r#"{"type":"response.in_progress","headers":{"openai-model":"gpt-6.2-astra"}}"#);
    d.observe("response.in_progress", r#"{"type":"response.in_progress","headers":{"openai-model":"bad value!"}}"#);
    assert!(d.rerouted("ws"), "单调置位");
    assert_eq!(d.server_model("ws"), Some(REQ), "怪值不覆盖最后一个合法值");
}

#[test]
fn 两个模型头别名一次遍历取第一个_嵌套数组取首项() {
    let v: Value = serde_json::json!({"X-OpenAI-Model": [["gpt-6-luna"]]});
    assert_eq!(model_header_value(&v).as_deref(), Some("gpt-6-luna"));
}

#[test]
fn 票长度只从元数据事件顶层headers取() {
    let mut d = diag();
    d.observe(
        "response.metadata",
        r#"{"type":"response.metadata","response":{"headers":{"openai-model":"gpt-6.2-astra"}},"headers":{"x-codex-turn-state":"abcd"}}"#,
    );
    assert_eq!(d.meta_turn_state_len, 4);
    let mut d2 = diag();
    d2.observe("response.created", r#"{"type":"response.created","headers":{"x-codex-turn-state":"abcd"}}"#);
    assert_eq!(d2.meta_turn_state_len, 0, "非元数据事件不取票");
}

#[test]
fn 没有服务端模型时不判改道() {
    let d = diag();
    assert!(!d.rerouted("ws") && !d.rerouted("http"));
}

// ── 安全缓冲 ──

#[test]
fn 缓冲对象计数并记原因_布尔false不算() {
    let mut d = diag();
    d.observe("response.created", r#"{"type":"response.created","response":{"id":"r"},"safety_buffering":false}"#);
    d.observe(
        "response.output_text.delta",
        r#"{"type":"response.output_text.delta","delta":"a","safety_buffering":{"use_cases":["cyber"],"reasons":["user_risk"],"retry_model":"gpt-6-luna"}}"#,
    );
    d.observe(
        "response.output_text.delta",
        r#"{"type":"response.output_text.delta","delta":"b","safety_buffering":{"use_cases":["cyber"],"reasons":["user_risk"]}}"#,
    );
    assert_eq!(d.sb_engaged, 2);
    assert_eq!(d.sb_use_cases.as_deref(), Some("cyber"));
    assert_eq!(d.sb_reasons.as_deref(), Some("user_risk"));
    assert_eq!(d.sb_retry_model.as_deref(), Some("gpt-6-luna"));
    assert!(!d.rerouted("ws"), "缓冲不是改道");
}

#[test]
fn 缓冲对象各种空白格式都能识别() {
    for json in [
        r#"{"type":"response.output_text.delta","safety_buffering" : {"use_cases":["cyber"],"reasons":["user_risk"]}}"#,
        r#"{"type":"response.output_text.delta","safety_buffering":   {"use_cases":["cyber"],"reasons":["user_risk"]}}"#,
        "{\"type\":\"response.output_text.delta\",\"safety_buffering\":\n\t{\"use_cases\":[\"cyber\"],\"reasons\":[\"user_risk\"]}}",
    ] {
        let mut d = diag();
        d.observe("response.output_text.delta", json);
        assert_eq!(d.sb_engaged, 1, "{json}");
    }
}

#[test]
fn 元数据形式的缓冲对象也计入() {
    let mut d = diag();
    d.observe(
        "response.metadata",
        r#"{"type":"response.metadata","metadata":{"type":"safety_buffering","use_cases":["cyber"],"reasons":["user_risk","x y"]}}"#,
    );
    assert_eq!(d.sb_engaged, 1);
    assert_eq!(d.sb_reasons.as_deref(), Some("user_risk,<invalid>"), "怪值不记原文");
}

#[test]
fn 顶层字段存在就不回退元数据_同官方() {
    for top in ["false", "null", r#"{"use_cases":["cyber"]}"#] {
        let json = format!(
            r#"{{"type":"response.metadata","safety_buffering":{top},"metadata":{{"type":"safety_buffering","use_cases":["nested"],"reasons":["r"]}}}}"#
        );
        let mut d = diag();
        d.observe("response.metadata", &json);
        assert_eq!(d.sb_engaged, 0, "{top}");
        assert_eq!(d.sb_use_cases, None, "{top}");
    }
}

#[test]
fn 不合官方结构的缓冲对象单独计数() {
    let mut d = diag();
    d.observe(
        "response.output_text.delta",
        r#"{"type":"response.output_text.delta","safety_buffering":{"use_cases":["cyber"]}}"#,
    );
    assert_eq!((d.sb_engaged, d.sb_malformed), (0, 1));
}

#[test]
fn retry_model_只接受缺失_null_字符串() {
    let ok = [r#""#, r#","retry_model":null"#, r#","retry_model":"gpt-6-luna""#];
    let bad = [r#","retry_model":42"#, r#","retry_model":true"#, r#","retry_model":["m"]"#, r#","retry_model":{}"#];
    for (extra, engaged) in ok.iter().map(|e| (e, 1)).chain(bad.iter().map(|e| (e, 0))) {
        let json = format!(
            r#"{{"type":"x","safety_buffering":{{"use_cases":["cyber"],"reasons":["user_risk"]{extra}}}}}"#
        );
        let mut d = diag();
        d.observe("response.output_text.delta", &json);
        assert_eq!((d.sb_engaged, d.sb_malformed), (engaged, 1 - engaged), "{json}");
    }
}

#[test]
fn 顶层有效对象胜过元数据对象() {
    let mut d = diag();
    d.observe(
        "response.metadata",
        r#"{"type":"response.metadata","safety_buffering":{"use_cases":["top"],"reasons":["r1"]},"metadata":{"type":"safety_buffering","use_cases":["nested"],"reasons":["r2"]}}"#,
    );
    assert_eq!(d.sb_use_cases.as_deref(), Some("top"));
}

#[test]
fn http_响应头先异_事件后同_仍判改道() {
    let h = vec![("openai-model".to_string(), "gpt-6-luna".to_string())];
    let mut d = CodexDiag::new(Instant::now(), &h, REQ);
    d.observe("response.created", r#"{"type":"response.created","headers":{"openai-model":"gpt-6.2-astra"}}"#);
    assert!(d.rerouted("http"));
    assert!(!d.rerouted("ws"), "WebSocket 不采信握手头");
}

// ── 认证建议 ──

#[test]
fn 建议认证只从元数据事件取() {
    let mut d = diag();
    d.observe(
        "response.metadata",
        r#"{"type":"response.metadata","metadata":{"openai_verification_recommendation":["trusted_access_for_cyber"]}}"#,
    );
    assert_eq!(d.verification.as_deref(), Some("trusted_access_for_cyber"));
    let mut d2 = diag();
    d2.observe(
        "response.completed",
        r#"{"type":"response.completed","response":{"model":"m"},"metadata":{"openai_verification_recommendation":["x"]}}"#,
    );
    assert_eq!(d2.verification, None);
}

// ── 预筛 ──

#[test]
fn 预筛_普通增量不解析_正文含字样也不命中() {
    assert!(!needs_parse("response.output_text.delta", r#"{"type":"response.output_text.delta","delta":"hi"}"#));
    assert!(!needs_parse(
        "response.output_text.delta",
        r#"{"type":"response.output_text.delta","delta":"\"headers\": {\"safety_buffering\": {}}"}"#
    ));
    assert!(
        !needs_parse("response.output_text.delta", r#"{"type":"x","delta":"a","safety_buffering":false}"#),
        "被标记的号每个增量都带 false,不该逐个解析"
    );
}

#[test]
fn 预筛_真信号都命中() {
    assert!(needs_parse("response.completed", "{}"));
    assert!(needs_parse("response.incomplete", "{}"));
    assert!(needs_parse("response.metadata", "{}"));
    assert!(needs_parse("response.created", r#"{"headers":{}}"#));
    assert!(needs_parse("x", r#"{"safety_buffering" :
 {"use_cases":[]}}"#));
}

#[test]
fn 列表最多记四项() {
    let v: Value = serde_json::json!(["a", "b", "c", "d", "e"]);
    assert_eq!(short_list(&v).as_deref(), Some("a,b,c,d"));
    assert_eq!(short_list(&serde_json::json!([])), None);
    assert_eq!(short_list(&serde_json::json!("cyber")), None);
}
