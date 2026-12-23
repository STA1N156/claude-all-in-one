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

// ── 结构化降智观测与 Drop 补刷 ──

#[test]
fn 捕获service_tier_incomplete_details_reasoning_tokens与user_risk() {
    let mut d = diag();
    d.set_context("codex-acct-1", Some("high".into()), "ws");
    d.observe(
        "response.output_text.delta",
        r#"{"type":"response.output_text.delta","delta":"ok","safety_buffering":{"use_cases":["cyber"],"reasons":["probes","user_risk"]}}"#,
    );
    d.observe(
        "response.incomplete",
        r#"{"type":"response.incomplete","response":{"model":"gpt-6.2-astra","service_tier":"priority","incomplete_details":{"reason":"max_output_tokens"},"reasoning":{"effort":"high"},"usage":{"output_tokens":120,"output_tokens_details":{"reasoning_tokens":45}}}}"#,
    );
    assert_eq!(d.service_tier(), Some("priority"));
    assert_eq!(d.incomplete_details(), Some("max_output_tokens"));
    assert_eq!(d.reasoning_output_tokens(), Some(45));
    assert_eq!(d.sb_engaged(), 1);
    assert_eq!(d.sb_reasons(), Some("probes,user_risk"));
    assert!(d.is_user_risk());
    assert!(!d.is_zero_reasoning_collapse(Some("high"), None));
    let snap = d.snapshot(Some("high"), "ws", None);
    assert!(snap.user_risk);
    assert_eq!(snap.service_tier.as_deref(), Some("priority"));
    assert_eq!(snap.incomplete_details.as_deref(), Some("max_output_tokens"));
    assert_eq!(snap.reasoning_output_tokens, Some(45));
    assert_eq!(snap.output_tokens, 120);
}

#[test]
fn chatgpt_oauth_default_echo_preserves_requested_fast_or_flex_tier() {
    // 复现真实 ChatGPT OAuth 后端行为：出站发 priority，上游 response.completed 仍回显 default
    let mut fast = CodexDiag::new(Instant::now(), &[], "gpt-6.3-astra");
    fast.set_requested_service_tier(Some("priority".into()));
    fast.observe(
        "response.completed",
        r#"{"type":"response.completed","response":{"model":"gpt-6.3-astra","service_tier":"default","reasoning":{"effort":"high"},"usage":{"output_tokens":100}}}"#,
    );
    assert_eq!(fast.service_tier(), Some("priority"));
    assert_eq!(
        fast.snapshot(Some("high"), "ws", None).service_tier.as_deref(),
        Some("priority")
    );

    // 上游回显 auto 时同样保留出站 flex
    let mut flex = CodexDiag::new(Instant::now(), &[], "gpt-6.3-astra");
    flex.set_requested_service_tier(Some("flex".into()));
    flex.observe(
        "response.completed",
        r#"{"type":"response.completed","response":{"model":"gpt-6.3-astra","service_tier":"auto","usage":{"output_tokens":20}}}"#,
    );
    assert_eq!(flex.service_tier(), Some("flex"));

    // 未发 service_tier（标准档或开关关闭已剥离）时，忠实保留上游回显的 default
    let mut std_req = CodexDiag::new(Instant::now(), &[], "gpt-6.3-astra");
    std_req.set_requested_service_tier(None);
    std_req.observe(
        "response.completed",
        r#"{"type":"response.completed","response":{"model":"gpt-6.3-astra","service_tier":"default","usage":{"output_tokens":50}}}"#,
    );
    assert_eq!(std_req.service_tier(), Some("default"));
    assert_eq!(
        std_req.snapshot(Some("high"), "ws", None).service_tier.as_deref(),
        Some("default")
    );

    // 流中途断开未收到 response.completed 时，snapshot 仍保留出站 priority
    let mut aborted = CodexDiag::new(Instant::now(), &[], "gpt-6.3-astra");
    aborted.set_requested_service_tier(Some("priority".into()));
    assert_eq!(
        aborted.snapshot(Some("high"), "ws", None).service_tier.as_deref(),
        Some("priority")
    );
}

#[test]
fn zero_reasoning_collapse_lite要求high以上且超200tokens_非lite保留medium以上() {
    // Lite 模型（gpt-6.2-astra / gpt-6.3-astra）：effort=medium 合法返回 0 reasoning（含 314 tokens 终答），
    // 仅 effort >= high 且输出 >= 200 tokens 时判定塌陷。
    let mut d = diag();
    d.observe(
        "response.completed",
        r#"{"type":"response.completed","response":{"model":"gpt-6.2-astra","reasoning":{"effort":"high"},"usage":{"output_tokens":200,"output_tokens_details":{"reasoning_tokens":0}}}}"#,
    );
    assert!(
        !d.is_zero_reasoning_collapse(Some("medium"), None),
        "Lite 模型 effort=medium 不应误报 0-reasoning 塌陷"
    );
    assert!(d.is_zero_reasoning_collapse(Some("high"), None));
    assert!(d.is_zero_reasoning_collapse(Some("persistent"), None));
    assert!(!d.is_zero_reasoning_collapse(Some("low"), None));

    // 复现真实官方 0.178.0 与 yjh-jph 健康样本：gpt-6.3-astra effort=medium, output=314, reasoning=0
    let mut d_astra = CodexDiag::new(Instant::now(), &[], "gpt-6.3-astra");
    d_astra.observe(
        "response.completed",
        r#"{"type":"response.completed","response":{"model":"gpt-6.3-astra","reasoning":{"effort":"medium"},"output":[{"type":"message","role":"assistant","phase":"final_answer","content":[{"type":"output_text","text":"Healthy answer"}]}],"usage":{"output_tokens":314,"output_tokens_details":{"reasoning_tokens":0}}}}"#,
    );
    assert!(!d_astra.is_zero_reasoning_collapse(Some("medium"), None));
    assert!(d_astra.is_zero_reasoning_collapse(Some("high"), None));

    // 非 Lite 推理模型（gpt-5.4）：effort=medium 且 >=200 tokens 仍判定塌陷；<200 tokens 不触发
    let mut d_non_lite = CodexDiag::new(Instant::now(), &[], "gpt-5.4");
    d_non_lite.observe(
        "response.completed",
        r#"{"type":"response.completed","response":{"model":"gpt-5.4","reasoning":{"effort":"medium"},"usage":{"output_tokens":200,"output_tokens_details":{"reasoning_tokens":0}}}}"#,
    );
    assert!(d_non_lite.is_zero_reasoning_collapse(Some("medium"), None));
    assert!(d_non_lite.is_zero_reasoning_collapse(Some("high"), None));
    assert!(!d_non_lite.is_zero_reasoning_collapse(Some("low"), None));

    let usage_below_floor = Usage {
        input_tokens: 100,
        cached_input_tokens: 0,
        output_tokens: 199,
        reasoning_output_tokens: Some(0),
        ..Usage::default()
    };
    assert!(!d.is_zero_reasoning_collapse(Some("high"), Some(&usage_below_floor)));
    assert!(!d_non_lite.is_zero_reasoning_collapse(Some("medium"), Some(&usage_below_floor)));

    let usage_with_reasoning = Usage {
        input_tokens: 100,
        cached_input_tokens: 0,
        output_tokens: 240,
        reasoning_output_tokens: Some(12),
        ..Usage::default()
    };
    assert!(!d.is_zero_reasoning_collapse(Some("high"), Some(&usage_with_reasoning)));
}

#[test]
fn 缺失reasoning_tokens时保留none且不误判零思考塌陷() {
    let mut d = diag();
    d.observe(
        "response.completed",
        r#"{"type":"response.completed","response":{"model":"gpt-6.2-astra","reasoning":{"effort":"high"},"usage":{"output_tokens":220}}}"#,
    );
    assert_eq!(d.reasoning_output_tokens(), None);
    assert!(!d.is_zero_reasoning_collapse(Some("high"), None));

    let usage_missing = Usage {
        input_tokens: 100,
        cached_input_tokens: 0,
        output_tokens: 220,
        reasoning_output_tokens: None,
        ..Usage::default()
    };
    assert!(!d.is_zero_reasoning_collapse(Some("high"), Some(&usage_missing)));
    let snap = d.snapshot(Some("high"), "ws", Some(&usage_missing));
    assert_eq!(snap.reasoning_output_tokens, None);
    assert!(!snap.zero_reasoning_collapse);
    let native = snap.to_native_diagnostics();
    assert_eq!(native.reasoning_output_tokens, None);
    assert!(!native.is_zero_reasoning_collapse);

    let usage_explicit_zero = Usage {
        input_tokens: 100,
        cached_input_tokens: 0,
        output_tokens: 220,
        reasoning_output_tokens: Some(0),
        ..Usage::default()
    };
    assert!(d.is_zero_reasoning_collapse(Some("high"), Some(&usage_explicit_zero)));

    // 极短工具调用中间轮（如 read/bash 20~25 tokens）即使 reasoning=0 也不误判塌陷
    let usage_short_tool_hop = Usage {
        input_tokens: 500,
        cached_input_tokens: 0,
        output_tokens: 23,
        reasoning_output_tokens: Some(0),
        ..Usage::default()
    };
    assert!(!d.is_zero_reasoning_collapse(Some("medium"), Some(&usage_short_tool_hop)));
    assert!(!d.is_zero_reasoning_collapse(Some("high"), Some(&usage_short_tool_hop)));
}

#[test]
fn drop_提前中止时补刷且正常log后不重复() {
    let mut d = diag();
    d.set_context("codex-drop", Some("medium".into()), "ws");
    d.observe(
        "response.output_text.delta",
        r#"{"type":"response.output_text.delta","delta":"partial"}"#,
    );
    assert!(!d.logged.load(Ordering::Relaxed));
    drop(d); // 不应 panic，且进入 Drop 补刷逻辑

    let d2 = diag();
    let snap = d2.log("codex-ok", Some("low"), "http", None);
    assert!(d2.logged.load(Ordering::Relaxed));
    assert_eq!(snap.end, "unfinished");
}

#[test]
fn sse事件名与json_type不一致时仍识别metadata与completed() {
    let mut d = diag();
    d.observe(
        "message",
        r#"{"type":"response.metadata","response":{"headers":{"openai-model":"gpt-6-luna","x-codex-turn-state":"ticket123"}}}"#,
    );
    assert_eq!(d.meta_turn_state_len, 9);
    assert!(d.rerouted("ws"));

    d.observe(
        "message",
        r#"{"type":"response.completed","response":{"model":"gpt-6.2-astra","reasoning":{"effort":"high"},"usage":{"output_tokens":42,"output_tokens_details":{"reasoning_tokens":7}}}}"#,
    );
    assert_eq!(d.end, "completed");
    assert_eq!(d.reasoning_output_tokens(), Some(7));
}

#[test]
fn 工具中间轮_commentary加custom_tool_call即使超80tokens也不误报零思考塌陷() {
    // 复现真实 gpt-6.3-astra effort=medium: commentary + custom_tool_call 共 88 tokens, reasoning=0
    let mut d1 = CodexDiag::new(Instant::now(), &[], "gpt-6.3-astra");
    d1.observe(
        "response.completed",
        r#"{"type":"response.completed","response":{"model":"gpt-6.3-astra","reasoning":{"effort":"medium"},"output":[{"type":"message","role":"assistant","phase":"commentary","content":[{"type":"output_text","text":"Checking workspace files first."}]},{"type":"custom_tool_call","call_id":"call_1","name":"exec","input":"await tools.exec_command({cmd:'ls -la'})"}],"usage":{"output_tokens":88,"output_tokens_details":{"reasoning_tokens":0}}}}"#,
    );
    assert!(d1.is_tool_turn());
    assert!(!d1.is_zero_reasoning_collapse(Some("medium"), None));
    assert!(!d1.is_zero_reasoning_collapse(Some("high"), None));
    assert!(!d1.snapshot(Some("medium"), "ws", None).zero_reasoning_collapse);

    // 大型补丁工具中间轮（420 tokens, reasoning=0）且仅通过 response.output_item.done 上报、completed.output=[]
    let mut d2 = CodexDiag::new(Instant::now(), &[], "gpt-6.3-astra");
    d2.observe(
        "response.output_item.done",
        r#"{"type":"response.output_item.done","item":{"type":"message","role":"assistant","phase":"commentary","content":[{"type":"output_text","text":"Applying patch."}]}}"#,
    );
    d2.observe(
        "response.output_item.done",
        r#"{"type":"response.output_item.done","item":{"type":"custom_tool_call","call_id":"call_2","name":"apply_patch","input":"*** Begin Patch\n..."}}"#,
    );
    d2.observe(
        "response.completed",
        r#"{"type":"response.completed","response":{"model":"gpt-6.3-astra","reasoning":{"effort":"high"},"output":[],"usage":{"output_tokens":420,"output_tokens_details":{"reasoning_tokens":0}}}}"#,
    );
    assert!(d2.is_tool_turn());
    assert!(!d2.is_zero_reasoning_collapse(Some("high"), None));

    // 所有客户端工具调用类型均应识别为工具中间轮
    for tool_type in [
        "function_call",
        "custom_tool_call",
        "local_shell_call",
        "tool_search_call",
        "computer_call",
    ] {
        let mut d = CodexDiag::new(Instant::now(), &[], "gpt-6.3-astra");
        d.observe(
            "response.completed",
            &format!(
                r#"{{"type":"response.completed","response":{{"model":"gpt-6.3-astra","reasoning":{{"effort":"medium"}},"output":[{{"type":"{tool_type}","call_id":"c1"}}],"usage":{{"output_tokens":150,"output_tokens_details":{{"reasoning_tokens":0}}}}}}}}"#
            ),
        );
        assert!(d.is_tool_turn(), "{tool_type} should be tool_turn");
        assert!(!d.is_zero_reasoning_collapse(Some("medium"), None), "{tool_type}");
    }
}

#[test]
fn 非工具轮与服务端搜索加final_answer在零思考时仍正常命中塌陷() {
    // 1. 纯 final_answer：gpt-6.3-astra 在 effort=medium 下（即使 260 tokens）豁免，但在 effort=high 下命中塌陷
    let mut d1 = CodexDiag::new(Instant::now(), &[], "gpt-6.3-astra");
    d1.observe(
        "response.completed",
        r#"{"type":"response.completed","response":{"model":"gpt-6.3-astra","reasoning":{"effort":"high"},"output":[{"type":"message","role":"assistant","phase":"final_answer","content":[{"type":"output_text","text":"Long degraded answer..."}]}],"usage":{"output_tokens":260,"output_tokens_details":{"reasoning_tokens":0}}}}"#,
    );
    assert!(!d1.is_tool_turn());
    assert!(!d1.is_zero_reasoning_collapse(Some("medium"), None));
    assert!(d1.is_zero_reasoning_collapse(Some("high"), None));

    // 2. 服务端 web_search_call + final_answer（high, 240 tokens, reasoning=0）不属于客户端工具中间轮，仍命中塌陷
    let mut d2 = CodexDiag::new(Instant::now(), &[], "gpt-6.3-astra");
    d2.observe(
        "response.completed",
        r#"{"type":"response.completed","response":{"model":"gpt-6.3-astra","reasoning":{"effort":"high"},"output":[{"type":"web_search_call","id":"ws_1","status":"completed"},{"type":"message","role":"assistant","phase":"final_answer","content":[{"type":"output_text","text":"Summary..."}]}],"usage":{"output_tokens":240,"output_tokens_details":{"reasoning_tokens":0}}}}"#,
    );
    assert!(!d2.is_tool_turn());
    assert!(d2.is_zero_reasoning_collapse(Some("high"), None));

    // 3. 混合输出：即使出现客户端工具调用，同轮同时产出显式 final_answer 也不豁免（high >= 200 tokens 仍命中）
    let mut d3 = CodexDiag::new(Instant::now(), &[], "gpt-6.3-astra");
    d3.observe(
        "response.completed",
        r#"{"type":"response.completed","response":{"model":"gpt-6.3-astra","reasoning":{"effort":"high"},"output":[{"type":"function_call","call_id":"c1","name":"noop","arguments":"{}"},{"type":"message","role":"assistant","phase":"final_answer","content":[{"type":"output_text","text":"Final..."}]}],"usage":{"output_tokens":210,"output_tokens_details":{"reasoning_tokens":0}}}}"#,
    );
    assert!(!d3.is_tool_turn());
    assert!(!d3.is_zero_reasoning_collapse(Some("medium"), None));
    assert!(d3.is_zero_reasoning_collapse(Some("high"), None));
}

#[test]
fn codex_response_metadata_提取逐轮票长与安全缓冲头() {
    let mut d = CodexDiag::new(Instant::now(), &[], "gpt-6.3-astra");
    let raw = r#"{"type":"codex.response.metadata","headers":{"x-models-etag":"W/\"abc\"","x-codex-turn-state":"opaque-turn-state-ticket","x-codex-safety-buffering-enabled":"true","x-codex-safety-buffering-faster-model":"gpt-6-luna"}}"#;
    assert!(needs_parse("codex.response.metadata", raw));
    d.observe("codex.response.metadata", raw);
    assert_eq!(d.meta_turn_state_len, "opaque-turn-state-ticket".len());
    assert!(d
        .headers
        .iter()
        .any(|(k, v)| k == "x-codex-safety-buffering-enabled" && v == "true"));
    assert!(d
        .headers
        .iter()
        .any(|(k, v)| k == "x-codex-safety-buffering-faster-model" && v == "gpt-6-luna"));
    assert!(
        !d.headers.iter().any(|(k, _)| k == "x-models-etag" || k == "x-codex-turn-state"),
        "非白名单头与票原文不得进入 headers 列表"
    );
}

#[test]
fn slice3_b20_diag_parses_safety_buffering_released_moderation_and_reasoning_removals() {
    let mut d = CodexDiag::new(Instant::now(), &[], "gpt-6.3-astra");
    // 1) safety_buffering_released 计入 sb_released 且不误计 sb_malformed
    let released = r#"{"type":"response.metadata","metadata":{"type":"safety_buffering_released"}}"#;
    assert!(needs_parse("response.metadata", released));
    d.observe("response.metadata", released);
    assert_eq!(d.sb_released, 1);
    assert_eq!(d.sb_malformed, 0);

    // 2) openai_chatgpt_moderation_metadata 提取脱敏 presentation（非法字符串降级为 present，不漏原文）
    let mod_ev = r#"{"type":"response.metadata","metadata":{"openai_chatgpt_moderation_metadata":{"presentation":"inline","raw_text":"secret user prompt"}}}"#;
    assert!(needs_parse("response.metadata", mod_ev));
    d.observe("response.metadata", mod_ev);
    assert_eq!(d.moderation_metadata.as_deref(), Some("inline"));

    // 3) response.completed input_transformations 统计 reasoning_removals
    let completed = r#"{"type":"response.completed","response":{"id":"r_b20","model":"gpt-6.3-astra","input_transformations":[{"type":"reasoning","action":"removed","reason":"model_mismatch"},{"type":"reasoning","action":"removed","reason":"turn_boundary"},{"type":"reasoning","action":"removed","reason":"turn_boundary"},{"type":"reasoning","action":"kept","reason":"ignored"},{"type":"message","action":"removed","reason":"ignored"},{"type":"reasoning","action":"removed","reason":"weird_new_reason"}],"usage":{"input_tokens":50,"output_tokens":20}}}"#;
    d.observe("response.completed", completed);
    let snap = d.snapshot(Some("high"), "ws", None);
    assert_eq!(snap.sb_released, 1);
    assert_eq!(snap.moderation_metadata.as_deref(), Some("inline"));
    assert_eq!(
        snap.reasoning_removals.as_deref(),
        Some("model_mismatch=1,other=1,turn_boundary=2")
    );
}
