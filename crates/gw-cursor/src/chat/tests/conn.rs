//! 连接卡死早判死与同连接请求一起收口的流级测试(见 [`crate::ConnLive`],2026-11-12)。

use super::*;
use futures::StreamExt;
use std::time::Duration;

/// 带连接活性对象跑一条流(不挂起、不续跑)。
fn run_conn(
    up: impl futures::Stream<Item = reqwest::Result<bytes::Bytes>> + Send + 'static,
    conv: &str,
    conn: &std::sync::Arc<crate::ConnLive>,
) -> impl futures::Stream<Item = Result<StreamItem, UpstreamError>> + Send {
    run_hold(up, conv, None, HoldOpts { account_id: None, resume: None, conn: Some(conn.clone()) })
}

fn first_err(items: &[Result<StreamItem, UpstreamError>]) -> &UpstreamError {
    items.iter().find_map(|i| i.as_ref().err()).expect("应有错误")
}

fn has_sse(items: &[Result<StreamItem, UpstreamError>]) -> bool {
    items.iter().any(|i| matches!(i, Ok(StreamItem::Sse(_))))
}

/// 同一条连接上两个请求都收不到字节:先到 30 秒的那个判死(照常上报、可透明重试),
/// 连接上后来的请求不必等到自己的 30 秒,收到死讯立刻收口(连带回声、可透明重试)。
#[tokio::test(start_paused = true)]
async fn 连接静默30秒判死_同连接其他请求立刻收口() {
    let c = crate::ConnLive::detached("cursor-a");
    let t0 = tokio::time::Instant::now();
    let c1 = c.clone();
    let first = tokio::spawn(async move {
        let items: Vec<_> = run_conn(timed_frames(vec![]), "conv-a", &c1).collect().await;
        (items, t0.elapsed())
    });
    tokio::time::sleep(Duration::from_secs(20)).await;
    let c2 = c.clone();
    let second = tokio::spawn(async move {
        let items: Vec<_> = run_conn(timed_frames(vec![]), "conv-b", &c2).collect().await;
        (items, t0.elapsed())
    });
    let (a, ta) = first.await.unwrap();
    let (b, tb) = second.await.unwrap();

    assert_eq!(ta.as_secs(), 30, "第一个请求 30 秒判死,不等 90 秒停滞闸");
    let ea = first_err(&a);
    assert!(is_connection_stall(ea), "{ea:?}");
    assert!(ea.fresh_conn_retry, "没出过字,可透明重试");
    assert!(!ea.collateral_failure, "判死者照常上报");
    assert!(!has_sse(&a));

    assert_eq!(tb.as_secs(), 30, "第二个请求跟着死讯立刻收口(它自己才静默 10 秒)");
    let eb = first_err(&b);
    assert!(is_connection_stall(eb), "{eb:?}");
    assert!(eb.fresh_conn_retry);
    assert!(eb.collateral_failure, "同一条坏连接只扣一次");
    assert!(c.is_dead());
}

/// 已经向下游出过字之后连接死了:照样尽快收口,但不能透明重试(客户会看到两份开头)。
/// 连接上只有这一个流在读:判死门槛放宽到 60 秒(挂起的流看不见,单证据不轻判)。
#[tokio::test(start_paused = true)]
async fn 出过字后连接卡死_报错但不透明重试() {
    let c = crate::ConnLive::detached("cursor-a");
    let t0 = tokio::time::Instant::now();
    let items: Vec<_> = run_conn(timed_frames(vec![(0, TEXT_HAO.to_vec())]), "conv-out", &c)
        .collect()
        .await;
    assert_eq!(t0.elapsed().as_secs(), 60, "单流按 60 秒判死,仍不等出字后的 150 秒停滞闸");
    assert!(has_sse(&items), "红字已经下发");
    let e = first_err(&items);
    assert!(is_connection_stall(e), "{e:?}");
    assert!(!e.fresh_conn_retry, "出过字不能重试");
    assert!(!e.collateral_failure);
}

/// 本请求一个字节都没有,但同一条连接上别的请求一直在收:连接是活的,不判死、不丢连接,
/// 交给本请求自己的停滞闸,而且不按「连接卡死」报(不会触发重建与透明重试)。
#[tokio::test(start_paused = true)]
async fn 只有本请求静默而连接活着_不判死() {
    let c = crate::ConnLive::detached("cursor-a");
    let toucher = {
        let c = c.clone();
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(Duration::from_secs(10)).await;
                c.touch();
            }
        })
    };
    let t0 = tokio::time::Instant::now();
    let items: Vec<_> = run_conn(timed_frames(vec![]), "conv-quiet", &c).collect().await;
    toucher.abort();
    assert_eq!(t0.elapsed().as_secs(), 90, "按首字前的 90 秒停滞闸收口");
    let e = first_err(&items);
    assert!(!is_connection_stall(e), "连接活着不算连接卡死: {e:?}");
    assert!(e.message.contains("同连接其他请求正常"), "{e:?}");
    assert!(!e.fresh_conn_retry);
    assert!(!c.is_dead());
    assert!(c.retire(), "没人丢过这一代连接");
}

/// 心跳一直在来:连接活着,30 秒检查不误判(与改动前的「只有心跳」口径一致)。
#[tokio::test(start_paused = true)]
async fn 有心跳时不误判连接卡死() {
    let c = crate::ConnLive::detached("cursor-a");
    let hb = vec![0x0au8, 0x02, 0x6a, 0x00];
    let seq: Vec<_> = (0..12).map(|_| (10, hb.clone())).collect();
    let t0 = tokio::time::Instant::now();
    let items: Vec<_> = run_conn(timed_frames(seq), "conv-hb", &c).collect().await;
    assert_eq!(t0.elapsed().as_secs(), 90);
    let e = first_err(&items);
    assert!(e.message.contains(STALL_HEARTBEAT_ONLY), "{e:?}");
    assert!(!e.fresh_conn_retry);
    assert!(!c.is_dead());
}

/// 排水段(轮次已在 turn_commit 提交)收到死讯:轮次照常成功,不报错。
#[tokio::test(start_paused = true)]
async fn 排水段收到死讯_轮次照常成功() {
    let c = crate::ConnLive::detached("cursor-a");
    let killer = {
        let c = c.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_secs(5)).await;
            c.kill();
        })
    };
    let t0 = tokio::time::Instant::now();
    let items: Vec<_> = run_conn(
        timed_frames(vec![(0, TEXT_HAO.to_vec()), (0, turn_commit_frame())]),
        "conv-drain",
        &c,
    )
    .collect()
    .await;
    killer.await.unwrap();
    assert!(t0.elapsed() <= Duration::from_secs(5), "死讯一到就收工,不等 20 秒排水闸");
    assert!(items.iter().all(|i| i.is_ok()), "轮次已提交,不能改判成错误: {items:?}");
    assert!(
        items.iter().any(|i| matches!(i, Ok(StreamItem::Sse(e)) if e.event == "message_stop")),
        "照常收尾"
    );
}

/// 读流失败(PING 超时 / 对端关连接):同连接的第一个报错照常上报,其余是连带回声;
/// 都没出过字 → 可透明重试;连接已被底层关掉,不再广播死讯。
#[tokio::test]
async fn 读流失败_一条连接只扣一次且可透明重试() {
    async fn reqwest_err() -> reqwest::Error {
        // 本机 1 号端口:立刻被拒,拿一个真实的 reqwest 错误。
        reqwest::Client::new()
            .get("http://127.0.0.1:1/")
            .send()
            .await
            .expect_err("1 号端口应连不上")
    }
    let c = crate::ConnLive::detached("cursor-a");
    let mut errs = Vec::new();
    for conv in ["conv-r1", "conv-r2"] {
        let up = futures::stream::iter(vec![Err(reqwest_err().await)]);
        let items: Vec<_> = run_conn(up, conv, &c).collect().await;
        errs.push(first_err(&items).clone());
    }
    assert_eq!(errs[0].kind, UpstreamErrorKind::Network);
    assert!(errs[0].fresh_conn_retry && !errs[0].collateral_failure, "{:?}", errs[0]);
    assert!(errs[1].fresh_conn_retry && errs[1].collateral_failure, "{:?}", errs[1]);
    assert!(!c.is_dead(), "读流失败只丢连接,不广播");
}

/// 没有连接活性对象(默认出口)时维持旧口径:停滞闸到点、连心跳都没有 → 连接卡死;
/// 但坏连接丢不掉,重试会落回同一条连接,所以不标透明重试(代码审查)。
#[tokio::test(start_paused = true)]
async fn 没有活性对象时停滞闸照旧判连接卡死() {
    let t0 = tokio::time::Instant::now();
    let items: Vec<_> = run_hold(timed_frames(vec![]), "conv-noconn", None, HoldOpts::default())
        .collect()
        .await;
    assert_eq!(t0.elapsed().as_secs(), 90);
    let e = first_err(&items);
    assert!(is_connection_stall(e), "{e:?}");
    assert!(!e.fresh_conn_retry && !e.collateral_failure, "{e:?}");
}
