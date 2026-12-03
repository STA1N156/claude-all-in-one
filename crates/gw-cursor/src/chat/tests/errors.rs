//! chat 测试:上游错误分类。

use super::*;

#[test]
fn rate_limit_downgrade_maps_to_model_not_available() {
    // 这是全文件最重要的一条分类:该号在该模型上没额度 ≠ 该号坏了。
    let t = run::TrailerError {
        code: "resource_exhausted".into(),
        debug_error: "ERROR_RATE_LIMITED_CHANGEABLE".into(),
        title: "API usage limit reached".into(),
        detail: "Switched to grok-4.5 after reaching API limit.".into(),
        auto_switch_to_model: "grok-4.5".into(),
        ..Default::default()
    };
    let e = trailer_to_error(&t);
    assert_eq!(e.kind, UpstreamErrorKind::ModelNotAvailable);
    // 不惩罚账号健康,才不会因为点了 claude 就把整个号冷却掉
    assert!(e.kind.spares_account_health());
}

#[test]
fn trailer_codes_map_to_distinct_kinds() {
    let mk = |code: &str, dbg: &str| {
        trailer_to_error(&run::TrailerError {
            code: code.into(),
            debug_error: dbg.into(),
            ..Default::default()
        })
        .kind
    };
    assert_eq!(mk("unauthenticated", ""), UpstreamErrorKind::TokenInvalid);
    assert_eq!(mk("permission_denied", ""), UpstreamErrorKind::TokenInvalid);
    assert_eq!(
        mk("resource_exhausted", ""),
        UpstreamErrorKind::QuotaExhausted
    );
    assert_eq!(mk("invalid_argument", ""), UpstreamErrorKind::BadRequest);
    assert_eq!(mk("unavailable", ""), UpstreamErrorKind::Overloaded);
    assert_eq!(mk("internal", ""), UpstreamErrorKind::ServerError);
    assert_eq!(mk("weird_code", ""), UpstreamErrorKind::Other);
    // 模型名非法不换号(换号也一样错)
    assert_eq!(
        mk("invalid_argument", "ERROR_BAD_MODEL_NAME"),
        UpstreamErrorKind::BadRequest
    );
}

/// Anthropic 用量政策拦截(2026-11-09 实物)必须判成分类器拒答,而不是笼统的
/// BadRequest:后者对外只有「请求无效,请检查请求体后重试」,客户端以为是报文问题,
/// 原样自动重试(线上一个会话 30 分钟被拒 63 次),用户也不知道自己被判了网络安全。
#[test]
fn anthropic_policy_block_is_content_filtered_with_reason() {
    let t = run::parse_trailer(run::tests::ANTHROPIC_CYBER_BLOCK_TRAILER).unwrap();
    let e = trailer_to_error(&t);
    assert_eq!(e.kind, UpstreamErrorKind::ContentFiltered);
    // 内容级确定性拒答:不换号、不罚号
    assert!(!e.kind.worth_switching_account());
    assert!(e.kind.spares_account_health());
    let msg = e.client_message();
    assert!(
        msg.contains("CYBER_POLICY_REVIEW"),
        "对外文案要带拦截类别: {msg}"
    );
    assert!(
        msg.contains("网络安全"),
        "对外文案要说清是网络安全策略: {msg}"
    );
    assert!(msg.contains("Usage Policy"), "对外文案要带上游原话: {msg}");
    assert!(
        !msg.to_ascii_lowercase().contains("cursor"),
        "不许泄露上游通道: {msg}"
    );
    // 内部 message 留原文(排障)
    assert!(e.message.contains("ERROR_OPENAI"), "{}", e.message);
}

/// 没有 actionRequired 的政策拦截也要认出来(类别退回通用值),HTTP 非 2xx 带结构化体同理。
#[test]
fn policy_block_without_category_still_content_filtered() {
    let t = run::TrailerError {
            code: "invalid_argument".into(),
            debug_error: "ERROR_OPENAI".into(),
            title: "Request blocked by Anthropic".into(),
            detail: "We are unable to complete this request because it was blocked under Anthropic's Usage Policy.".into(),
            ..Default::default()
        };
    let e = trailer_to_error(&t);
    assert_eq!(e.kind, UpstreamErrorKind::ContentFiltered);
    assert!(
        e.client_message().contains("USAGE_POLICY"),
        "{}",
        e.client_message()
    );

    let e = classify_http_error(400, run::tests::ANTHROPIC_CYBER_BLOCK_TRAILER);
    assert_eq!(e.kind, UpstreamErrorKind::ContentFiltered);
    assert_eq!(e.status_code, Some(400));
}

/// 封号/鉴权/额度类错误文案里提到用量政策,也不能判成内容拒答(否则死号不罚、留在轮转里);
/// actionRequired 不是政策审查类(如 `upgrade`)时类别不外露。
#[test]
fn 政策字样只在请求被拒时算拒答() {
    for code in ["permission_denied", "unauthenticated", "resource_exhausted"] {
        let t = run::TrailerError {
            code: code.into(),
            title: "Account suspended".into(),
            detail: "Your account violated our Usage Policy.".into(),
            ..Default::default()
        };
        assert_ne!(
            trailer_to_error(&t).kind,
            UpstreamErrorKind::ContentFiltered,
            "{code}"
        );
    }
    let t = run::TrailerError {
        code: "invalid_argument".into(),
        detail: "blocked under the Usage Policy".into(),
        action_required: "upgrade".into(),
        ..Default::default()
    };
    let e = trailer_to_error(&t);
    assert_eq!(e.kind, UpstreamErrorKind::ContentFiltered);
    assert!(
        e.client_message().contains("USAGE_POLICY"),
        "{}",
        e.client_message()
    );
    assert!(!e.client_message().contains("UPGRADE"));
    // 大小写/空白不敏感
    let t = run::TrailerError {
        code: "invalid_argument".into(),
        action_required: " CYBER_POLICY_REVIEW ".into(),
        ..Default::default()
    };
    assert_eq!(
        trailer_to_error(&t).kind,
        UpstreamErrorKind::ContentFiltered
    );
}

/// 普通 invalid_argument(无政策拦截字样)仍是 BadRequest,别误判成拒答。
#[test]
fn plain_invalid_argument_stays_bad_request() {
    let t = run::TrailerError {
        code: "invalid_argument".into(),
        debug_error: "ERROR_OPENAI".into(),
        title: "Bad request".into(),
        detail: "prompt is too long".into(),
        ..Default::default()
    };
    assert_eq!(trailer_to_error(&t).kind, UpstreamErrorKind::BadRequest);
}

#[test]
fn http_error_prefers_structured_trailer_over_status() {
    // 非 2xx 时 body 里若有 Connect 错误体,应按它分类而不是只看状态码。
    let body = r#"{"error":{"code":"resource_exhausted","details":[{"debug":
            {"error":"ERROR_RATE_LIMITED_CHANGEABLE","details":{"additionalInfo":
            {"autoSwitchToModel":"grok-4.5"}}}}]}}"#;
    let e = classify_http_error(429, body);
    assert_eq!(e.kind, UpstreamErrorKind::ModelNotAvailable);
    // 没有结构化体时退回状态码分类
    assert_eq!(
        classify_http_error(429, "rate limited").kind,
        UpstreamErrorKind::RateLimited
    );
    assert_eq!(
        classify_http_error(401, "nope").kind,
        UpstreamErrorKind::TokenInvalid
    );
}

/// 2026-11-10 12:45 事故:模型提供方对**请求本身**回 400(Cursor 包成 `resource_exhausted`
/// + `ERROR_PROVIDER_ERROR`),旧分类按 code 判成 QuotaExhausted(持久禁用、不自愈)并换号,
/// 同一个坏请求 30 秒禁掉 4 个号。正确语义:请求的问题 → 原样回给客户,不罚号、不换号。
#[test]
fn provider_4xx_is_bad_request_not_quota() {
    let t = run::parse_trailer(run::tests::PROVIDER_400_TRAILER).unwrap();
    let e = trailer_to_error(&t);
    assert_eq!(e.kind, UpstreamErrorKind::BadRequest);
    assert!(e.kind.spares_account_health());
    assert!(!e.kind.worth_switching_account());
    // 客户端要看得到原因(否则只剩「请求无效」,不知道改哪里);文案我方掌控、不带上游原文
    let msg = e.client_message();
    assert!(msg.contains("400"), "{msg}");
    assert!(msg.contains("tool_result"), "{msg}");
    assert!(!msg.contains("trouble connecting"), "{msg}");

    // 其它 4xx(422/413)同理
    for status in ["422", "413"] {
        let raw = run::tests::PROVIDER_400_TRAILER.replace("\"400\"", &format!("\"{status}\""));
        let e = trailer_to_error(&run::parse_trailer(&raw).unwrap());
        assert_eq!(e.kind, UpstreamErrorKind::BadRequest, "{status}");
    }
}

/// 提供方 5xx / 429 / 没给状态码 = 模型级容量问题(与 2026-09-03 grok 事故同口径):
/// 不罚号,同号退避重试。
#[test]
fn provider_5xx_429_or_unknown_is_overloaded() {
    for status in ["500", "503", "529", "429"] {
        let raw = run::tests::PROVIDER_400_TRAILER.replace("\"400\"", &format!("\"{status}\""));
        let e = trailer_to_error(&run::parse_trailer(&raw).unwrap());
        assert_eq!(e.kind, UpstreamErrorKind::Overloaded, "{status}");
        assert!(e.kind.spares_account_health(), "{status}");
    }
    let t = run::TrailerError {
        code: "resource_exhausted".into(),
        debug_error: "ERROR_PROVIDER_ERROR".into(),
        title: "Provider Error".into(),
        ..Default::default()
    };
    assert_eq!(trailer_to_error(&t).kind, UpstreamErrorKind::Overloaded);
    // ERROR_RESOURCE_EXHAUSTED 只有带提供方标记才算(标题/详情提到 provider,或有状态码)
    let t = run::TrailerError {
        code: "resource_exhausted".into(),
        debug_error: "ERROR_RESOURCE_EXHAUSTED".into(),
        title: "Unable to reach the model provider".into(),
        ..Default::default()
    };
    assert_eq!(trailer_to_error(&t).kind, UpstreamErrorKind::Overloaded);
    let t = run::TrailerError {
        code: "resource_exhausted".into(),
        debug_error: "ERROR_RESOURCE_EXHAUSTED".into(),
        provider_status: Some(400),
        ..Default::default()
    };
    assert_eq!(trailer_to_error(&t).kind, UpstreamErrorKind::BadRequest);
}

/// 没有提供方标记的 `resource_exhausted` 仍是真的额度耗尽(不能为修误判把真额度耗尽也放过)。
#[test]
fn plain_resource_exhausted_is_still_quota() {
    let t = run::TrailerError {
        code: "resource_exhausted".into(),
        debug_error: "ERROR_RESOURCE_EXHAUSTED".into(),
        title: "You've hit your usage limit".into(),
        ..Default::default()
    };
    assert_eq!(trailer_to_error(&t).kind, UpstreamErrorKind::QuotaExhausted);
}

/// 只有 400/413/422 算「请求本身不合法」。其它 4xx 与客户请求无关(401/403 是 Cursor 自己的
/// 提供方密钥、404 提供方没有该模型、408 超时、409 冲突),不能让客户以为是报文问题;
/// 上游标了可重试的也不算(审查意见)。
#[test]
fn only_request_level_4xx_is_rejected() {
    for status in ["401", "403", "404", "408", "409"] {
        let raw = run::tests::PROVIDER_400_TRAILER.replace("\"400\"", &format!("\"{status}\""));
        let e = trailer_to_error(&run::parse_trailer(&raw).unwrap());
        assert_eq!(e.kind, UpstreamErrorKind::Overloaded, "{status}");
    }
    let raw = run::tests::PROVIDER_400_TRAILER.replace("\"isRetryable\":false", "\"isRetryable\":true");
    let e = trailer_to_error(&run::parse_trailer(&raw).unwrap());
    assert_eq!(e.kind, UpstreamErrorKind::Overloaded);
}

/// 真的额度耗尽文案里提到 provider,不能被当成提供方错误放过(审查意见)。
#[test]
fn usage_limit_mentioning_provider_is_still_quota() {
    let t = run::TrailerError {
        code: "resource_exhausted".into(),
        debug_error: "ERROR_RESOURCE_EXHAUSTED".into(),
        detail: "You've hit your usage limit for this model provider".into(),
        ..Default::default()
    };
    assert_eq!(trailer_to_error(&t).kind, UpstreamErrorKind::QuotaExhausted);
}

/// 完整性门(Update Required)、模型名非法的既有处置优先于提供方判定(与改动前一致)。
#[test]
fn integrity_and_bad_model_take_priority_over_provider() {
    let t = run::TrailerError {
        code: "resource_exhausted".into(),
        debug_error: "ERROR_PROVIDER_ERROR".into(),
        title: "Update Required".into(),
        provider_status: Some(400),
        ..Default::default()
    };
    assert_eq!(trailer_to_error(&t).kind, UpstreamErrorKind::ServerError);
    let t = run::TrailerError {
        code: "resource_exhausted".into(),
        debug_error: "ERROR_BAD_MODEL_NAME".into(),
        provider_status: Some(422),
        ..Default::default()
    };
    let e = trailer_to_error(&t);
    assert_eq!(e.kind, UpstreamErrorKind::BadRequest);
    // 走的是模型名非法的原分支,不是提供方拒绝的文案
    assert!(!e.client_message().contains("模型提供方拒绝"), "{}", e.client_message());
}

/// 复用了带签名思考的请求被提供方 400:清掉本会话旧签名,错误改判成可重试的 ServerError
/// 并带连带标记(不扣号的健康);别的错误原样放过。不清的话每次重建都带着坏签名、永远成功不了。
#[tokio::test]
async fn 复用签名被拒时清掉本会话旧签名并改判可重试() {
    use futures::StreamExt;
    let t = run::parse_trailer(run::tests::PROVIDER_400_TRAILER).unwrap();
    let rejected = trailer_to_error(&t);
    assert!(is_provider_rejection(&rejected), "真实提供方 400 尾帧要能认出来");
    assert!(!is_provider_rejection(&UpstreamError::bad_request("别的坏请求")));

    let scope = crate::signed_turns::Scope {
        session: "heal-signed".into(),
        account: "acc".into(),
        model: "claude-opus-5-5".into(),
        run: "heal-signed".into(),
    };
    let blob = serde_json::to_vec(&json!({
        "role": "assistant",
        "content": [{"type": "reasoning", "text": "想", "signature": "SIG"}, {"type": "text", "text": "旧回复"}]
    }))
    .unwrap();
    assert!(crate::signed_turns::capture(&scope, &blob));

    let s: ChatStream = Box::pin(futures::stream::iter(vec![Err(rejected)]));
    let items = heal_signed_rejection(s, scope.session.clone(), 1).collect::<Vec<_>>().await;
    let [Err(e)] = items.as_slice() else { panic!("应恰好一个错误") };
    assert_eq!(e.kind, UpstreamErrorKind::ServerError, "改判成可重试");
    assert!(e.collateral_failure, "号没问题,不扣健康");
    let msg = json!([{"type": "text", "text": "旧回复"}]);
    assert!(
        matches!(crate::signed_turns::lookup(&scope, &msg), crate::signed_turns::Lookup::Miss),
        "本会话旧签名要清掉"
    );

    // 别的错误原样放过,也不清表。
    assert!(crate::signed_turns::capture(&scope, &blob));
    let other = UpstreamError::new(UpstreamErrorKind::ServerError, "连接没收到任何字节");
    let s: ChatStream = Box::pin(futures::stream::iter(vec![Err(other)]));
    let items = heal_signed_rejection(s, scope.session.clone(), 1).collect::<Vec<_>>().await;
    let [Err(e)] = items.as_slice() else { panic!("应恰好一个错误") };
    assert!(!e.collateral_failure);
    assert!(matches!(crate::signed_turns::lookup(&scope, &msg), crate::signed_turns::Lookup::Hit { .. }));
}

/// 已经下发过内容块之后才被拒:开头带的签名已被接受,问题不在它们 → 照原样报错,不清表、不改判
/// (改判成可重试会让客户端重跑、重复副作用)。
#[tokio::test]
async fn 出字之后被拒不清表不改判() {
    use futures::StreamExt;
    let t = run::parse_trailer(run::tests::PROVIDER_400_TRAILER).unwrap();
    let scope = crate::signed_turns::Scope {
        session: "heal-after-output".into(),
        account: "acc".into(),
        model: "m".into(),
        run: "heal-after-output".into(),
    };
    let blob = serde_json::to_vec(&json!({
        "role": "assistant",
        "content": [{"type": "reasoning", "text": "想", "signature": "SIG"}, {"type": "text", "text": "出字后被拒"}]
    }))
    .unwrap();
    assert!(crate::signed_turns::capture(&scope, &blob));
    let delta = StreamItem::Sse(SseEvent {
        event: "content_block_delta".into(),
        data: json!({"type": "content_block_delta", "index": 0, "delta": {"type": "text_delta", "text": "半句"}}),
    });
    let s: ChatStream = Box::pin(futures::stream::iter(vec![Ok(delta), Err(trailer_to_error(&t))]));
    let items = heal_signed_rejection(s, scope.session.clone(), 1).collect::<Vec<_>>().await;
    let Err(e) = &items[1] else { panic!("第二项应是错误") };
    assert_eq!(e.kind, UpstreamErrorKind::BadRequest, "出字后照原样");
    assert!(!e.collateral_failure);
    let msg = json!([{"type": "text", "text": "出字后被拒"}]);
    assert!(matches!(crate::signed_turns::lookup(&scope, &msg), crate::signed_turns::Lookup::Hit { .. }), "不清表");
}

/// 2026-11-10 22:56~22:59 生产:Cursor 计费服务超时,4 个号 3 分钟内被判额度耗尽禁用,
/// 停了约 20 分钟。文案明说「通常是临时的」—— 不能禁号,换号重试。
#[test]
fn 计费服务超时不是额度耗尽() {
    let t = run::TrailerError {
        code: "resource_exhausted".into(),
        debug_error: "ERROR_USAGE_PRICING_REQUIRED".into(),
        detail: "We couldn't confirm your billing status because one of our billing services didn't \
                 respond in time. This is usually temporary. Please try again in a moment. If it keeps \
                 happening, contact support and include the request ID."
            .into(),
        ..Default::default()
    };
    let e = trailer_to_error(&t);
    assert_eq!(e.kind, UpstreamErrorKind::ServerError, "{e:?}");
    // 文案落在 title 里也认。
    let t2 = run::TrailerError { title: t.detail.clone(), detail: String::new(), ..t.clone() };
    assert_eq!(trailer_to_error(&t2).kind, UpstreamErrorKind::ServerError);
    // 弯引号写法也认。
    let t3 = run::TrailerError { detail: t.detail.replace('\'', "\u{2019}"), ..t.clone() };
    assert_eq!(trailer_to_error(&t3).kind, UpstreamErrorKind::ServerError);
}

/// 对照:同一个 debug_error 的真没额度(11-10 10:11 实物 "Ask a team admin to add credits")照旧禁号。
#[test]
fn 真没额度仍判额度耗尽() {
    let t = run::TrailerError {
        code: "resource_exhausted".into(),
        debug_error: "ERROR_USAGE_PRICING_REQUIRED".into(),
        detail: "Ask a team admin to add credits".into(),
        ..Default::default()
    };
    assert_eq!(trailer_to_error(&t).kind, UpstreamErrorKind::QuotaExhausted);
}

/// 2026-11-11 02:54 生产原样尾帧:`resource_exhausted` + `ERROR_NETWORK_ERROR`(Cursor 连不上模型
/// 提供方,`isRetryable: true`)被判额度耗尽,FAQPHQV7 被禁用。不能禁号。
#[test]
fn 连不上提供方的网络错误不是额度耗尽() {
    let raw = r#"{"error":{"code":"resource_exhausted","message":"Error","details":[{"type":"aiserver.v1.ErrorDetails","debug":{"error":"ERROR_NETWORK_ERROR","details":{"title":"Network Error","detail":"We're having trouble connecting to the model provider. This might be temporary - please try again in a moment.","isRetryable":true},"isExpected":true}}]}}"#;
    let t = run::parse_trailer(raw).unwrap();
    assert_eq!(t.is_retryable, Some(true));
    let e = trailer_to_error(&t);
    assert_ne!(e.kind, UpstreamErrorKind::QuotaExhausted, "{e:?}");
    assert!(e.kind.spares_account_health() || e.kind == UpstreamErrorKind::ServerError, "{e:?}");
}

/// 通用保险:`resource_exhausted` 只要上游标了可重试,或文案说是临时的,就不判额度耗尽
/// (以后再冒出新的 debug_error 名字也兜得住)。
#[test]
fn 可重试或临时的资源耗尽一律不禁号() {
    let retryable = run::TrailerError {
        code: "resource_exhausted".into(),
        debug_error: "ERROR_SOMETHING_NEW".into(),
        detail: "Some new wording".into(),
        is_retryable: Some(true),
        ..Default::default()
    };
    assert_ne!(trailer_to_error(&retryable).kind, UpstreamErrorKind::QuotaExhausted);
    let temporary = run::TrailerError {
        code: "resource_exhausted".into(),
        debug_error: "ERROR_SOMETHING_NEW".into(),
        detail: "This is usually temporary. Please try again in a moment.".into(),
        ..Default::default()
    };
    assert_ne!(trailer_to_error(&temporary).kind, UpstreamErrorKind::QuotaExhausted);
    // 对照:没标可重试、也没说临时的,照旧判额度耗尽。
    let plain = run::TrailerError {
        code: "resource_exhausted".into(),
        debug_error: "ERROR_SOMETHING_NEW".into(),
        detail: "You have reached your limit".into(),
        ..Default::default()
    };
    assert_eq!(trailer_to_error(&plain).kind, UpstreamErrorKind::QuotaExhausted);
}
