//! 1.6.42 IdC 真机 SSE 的逐帧 golden；夹具文本已等类型脱敏。

use super::*;

async fn decode(raw: &str) -> Vec<(String, String)> {
    let chunks: Vec<reqwest::Result<bytes::Bytes>> = raw
        .as_bytes()
        .chunks(17)
        .map(|chunk| Ok(bytes::Bytes::copy_from_slice(chunk)))
        .collect();
    let frames = responses_events(futures::stream::iter(chunks))
        .collect::<Vec<_>>()
        .await
        .into_iter()
        .collect::<Result<Vec<_>, _>>()
        .unwrap();
    frames
        .into_iter()
        .map(|frame| {
            (
                frame
                    .event_type()
                    .or(frame.exception_type())
                    .unwrap_or("?")
                    .to_string(),
                frame.payload_as_str(),
            )
        })
        .collect()
}

fn assert_frames(actual: Vec<(String, String)>, expected: &[(&str, String)]) {
    assert_eq!(actual.len(), expected.len(), "帧数不同: {actual:?}");
    for (index, (actual, expected)) in actual.into_iter().zip(expected.iter()).enumerate() {
        assert_eq!(actual.0, expected.0, "第 {index} 帧事件名");
        assert_eq!(actual.1, expected.1, "第 {index} 帧原始 payload");
    }
}

fn text(content: &str) -> String {
    format!(r#"{{"content":"{content}"}}"#)
}

fn terminal(context: f64, credits: f64) -> Vec<(&'static str, String)> {
    vec![
        ("metadataEvent", r#"{"stopReason":"END_TURN"}"#.into()),
        (
            "contextUsageEvent",
            format!(r#"{{"contextUsagePercentage":{context}}}"#),
        ),
        (
            "meteringEvent",
            format!(r#"{{"unit":"credit","unitPlural":"credits","usage":{credits}}}"#),
        ),
    ]
}

#[tokio::test]
async fn 真机_1_6_42_纯文本sse逐帧golden() {
    let actual = decode(include_str!("../fixtures/responses_sse_text.sse")).await;
    let mut expected = vec![
        ("assistantResponseEvent", text("<delta>")),
        ("assistantResponseEvent", text("<delta>")),
        ("assistantResponseEvent", text("<delta>")),
    ];
    expected.extend(terminal(0.7666, 0.02109210655058043));
    assert_frames(actual, &expected);
}

#[tokio::test]
async fn 真机_1_6_42_单工具requires_action逐帧golden() {
    let actual = decode(include_str!("../fixtures/responses_sse_single_tool.sse")).await;
    let mut expected = vec![(
        "toolUseEvent",
        r#"{"input":"","name":"read_file","stop":false,"toolUseId":"<id>"}"#.to_string(),
    )];
    expected.extend((0..12).map(|_| {
        (
            "toolUseEvent",
            r#"{"input":"<delta>","stop":false,"toolUseId":"<id>"}"#.to_string(),
        )
    }));
    expected.push((
        "toolUseEvent",
        r#"{"stop":true,"toolUseId":"<id>"}"#.to_string(),
    ));
    expected.extend(terminal(0.7497, 0.04565904626865672));
    assert_frames(actual, &expected);
}

#[tokio::test]
async fn 真机_1_6_42_多轮reasoning_sse逐帧golden() {
    let actual = decode(include_str!("../fixtures/responses_sse_multiturn.sse")).await;
    let mut expected = (0..4)
        .map(|_| ("assistantResponseEvent", text("<delta>")))
        .collect::<Vec<_>>();
    expected.extend([
        ("reasoningContentEvent", r#"{"text":"<delta>"}"#.to_string()),
        (
            "reasoningContentEvent",
            r#"{"signature":"<signature>","text":""}"#.to_string(),
        ),
    ]);
    expected.extend(terminal(0.75, 0.01627152885572139));
    assert_frames(actual, &expected);
}

#[tokio::test]
async fn 静态_added读arguments且credits可选项不写null() {
    let raw = concat!(
        "data: {\"type\":\"response.created\"}\n\n",
        "data: {\"type\":\"response.output_item.added\",\"item\":{\"type\":\"function_call\",\"call_id\":\"c1\",\"name\":\"read_file\",\"arguments\":\"{\\\"path\\\":1}\"}}\n\n",
        "data: {\"type\":\"response.output_item.done\",\"item\":{\"type\":\"function_call\",\"call_id\":\"c1\",\"arguments\":\"{}\"}}\n\n",
        "data: {\"type\":\"response.completed\",\"response\":{\"status\":\"requires_action\",\"usage\":{\"kiro:credits\":{\"value\":0.5,\"unit\":null,\"unit_plural\":null}}}}\n\n",
    );
    let actual = decode(raw).await;
    assert_eq!(
        actual[0].1,
        r#"{"input":"{\"path\":1}","name":"read_file","stop":false,"toolUseId":"c1"}"#
    );
    assert!(actual.iter().all(|(_, payload)| !payload.contains("null")));
    assert_eq!(actual.last().unwrap().1, r#"{"usage":0.5}"#);
}

#[tokio::test]
async fn 静态_未知incomplete原因仍end_turn() {
    let actual = decode(concat!(
        "data: {\"type\":\"response.output_text.delta\",\"delta\":\"x\"}\n\n",
        "data: {\"type\":\"response.incomplete\",\"response\":{\"incomplete_details\":{\"reason\":\"new_reason\"}}}\n\n",
    ))
    .await;
    assert_eq!(actual.last().unwrap().0, "metadataEvent");
    assert_eq!(actual.last().unwrap().1, r#"{"stopReason":"END_TURN"}"#);
}

#[tokio::test]
async fn 静态_同chunk带换行的超限行在解析前报错() {
    let raw = format!(
        "data: {{\"type\":\"response.output_text.delta\",\"delta\":\"{}\"}}\n\n",
        "x".repeat(MAX_LINE_BYTES + 1)
    );
    let chunks = vec![Ok(bytes::Bytes::from(raw))];
    let items = responses_events(futures::stream::iter(chunks))
        .collect::<Vec<_>>()
        .await;
    assert!(items.iter().any(|item| {
        item.as_ref()
            .err()
            .is_some_and(|error| error.message.contains("4MiB"))
    }));
    assert!(!items.iter().any(|item| {
        item.as_ref()
            .is_ok_and(|frame| frame.event_type() == Some("assistantResponseEvent"))
    }));
}

#[tokio::test]
async fn 静态_单行超过4mib显式报错() {
    let raw = format!("data: {}", "x".repeat(MAX_LINE_BYTES + 1));
    let chunks = vec![Ok(bytes::Bytes::from(raw))];
    let items = responses_events(futures::stream::iter(chunks))
        .collect::<Vec<_>>()
        .await;
    assert!(items.iter().any(|item| {
        item.as_ref()
            .err()
            .is_some_and(|error| error.message.contains("4MiB"))
    }));
}
