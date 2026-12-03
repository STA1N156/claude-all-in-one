//! 一个号一代连接的活性:连接卡死早判死 + 同连接上的请求一起掐断(2026-11-12)。
//!
//! # 为什么要有
//!
//! 每个号一个 client、一条 HTTP/2 连接(见 `CursorProvider::client_for`)。这条连接会进入
//! 「只发不收」:上面所有流一个字节都收不到(连服务端每 10 秒一个的心跳都没有)。
//! 2026-11-12 生产 12 小时:330 次这样的卡死,「连接没收到任何字节」的报错 4000 条
//! (占全部上游报错 80%),平均每次带走约 12 个请求。旧做法是每个请求各自等满自己的
//! 90s 停滞闸才发现,第一个发现的丢弃连接,其余请求照样各等 90s 再报错给客户。
//!
//! 现在:同一代连接上的所有流共用一个 [`ConnLive`]。任何流收到字节都 [`ConnLive::touch`];
//! 某条流发现**自己和整条连接**都已 [`DEAD_SILENCE`] 没收到字节,就 [`ConnLive::kill`]:
//! 从缓存里丢掉这一代 client(下个请求按同一出口重建)并广播死讯,同连接上其余流
//! 立刻收口。没输出过内容的请求带「可透明重试」标记交给 worker,在新连接上重来一次。
//!
//! 只是某一条流静默、连接上别的流还在收字节:连接是活的,不判死(交给流自己的停滞闸)。
//!
//! # 一条坏连接只扣一次账号健康
//!
//! [`ConnLive::retire`] / [`ConnLive::kill`] 只有**第一个**调用者拿到 `true`(照常上报),
//! 其余拿到 `false`(报错打连带回声标记,不累加连续失败)。重建出的新一代连接是新的
//! [`ConnLive`],再坏照常计数 —— 根因一直不好时号仍会被禁。

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;

use crate::CachedClient;

/// 流和整条连接都多久没收到任何字节就判连接卡死。心跳 10 秒一个,30 秒 = 连丢 3 个。
pub(crate) const DEAD_SILENCE: Duration = Duration::from_secs(30);

/// 连接上只有本流一个在读时的判死门槛(代码审查):这时「整条连接静默」只有本流这一个证据,
/// 挂起的流不被读、看不到它们的心跳。放宽到 60 秒(仍比首字前 90 秒停滞闸早),
/// 少误判一次就少一批挂起流被当成死连接放掉、整段重铺。
pub(crate) const DEAD_SILENCE_SOLO: Duration = Duration::from_secs(60);

/// 早判死检查发现连接还活着时,下一次检查至少隔多久(防止空转)。
const CHECK_MIN_GAP: Duration = Duration::from_secs(1);

/// 缓存表(账号+出口 → 那一代 client),见 `CursorProvider::proxy_clients`。
pub(crate) type ClientMap = Mutex<HashMap<String, CachedClient>>;

/// 一个号一代连接的活性。见模块文档。
pub(crate) struct ConnLive {
    /// 所属账号(日志用)。
    pub(crate) account_id: String,
    /// 代际号:缓存里同一个键被重建后是新的一代,旧代的流不能把新连接丢掉。
    gen: u64,
    /// 所在缓存表与键。弱引用:缓存表不因为还有流拿着活性对象就被续命。
    slot: Option<(Weak<ClientMap>, String)>,
    /// 时间基准(tokio 时钟:测试里可暂停时间)。
    base: tokio::time::Instant,
    /// 最后一次任何流从这条连接收到字节的时刻(相对 `base` 的毫秒)。
    last_rx_ms: AtomicU64,
    /// 已经有人丢弃过这一代(retire / kill)。
    retired: AtomicBool,
    /// 正在读这条连接的流数(见 [`ConnWatch`];挂起的流不读,不算)。
    active: AtomicUsize,
    /// 死讯广播:`true` = 已判卡死,同连接上的流立刻收口。
    dead_tx: tokio::sync::watch::Sender<bool>,
}

impl std::fmt::Debug for ConnLive {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ConnLive")
            .field("account_id", &self.account_id)
            .field("gen", &self.gen)
            .field("silent_ms", &self.silent_for().as_millis())
            .field("dead", &self.is_dead())
            .finish()
    }
}

impl ConnLive {
    /// 挂在缓存表 `map` 的 `key` 上的第 `gen` 代连接。
    pub(crate) fn new(account_id: &str, gen: u64, map: &Arc<ClientMap>, key: &str) -> Arc<Self> {
        Arc::new(Self::build(account_id, gen, Some((Arc::downgrade(map), key.to_string()))))
    }

    /// 不在任何缓存表里的连接(测试用)。retire / kill 只改自身状态。
    #[cfg(test)]
    pub(crate) fn detached(account_id: &str) -> Arc<Self> {
        Arc::new(Self::build(account_id, 0, None))
    }

    fn build(account_id: &str, gen: u64, slot: Option<(Weak<ClientMap>, String)>) -> Self {
        let (dead_tx, _) = tokio::sync::watch::channel(false);
        Self {
            account_id: account_id.to_string(),
            gen,
            slot,
            base: tokio::time::Instant::now(),
            last_rx_ms: AtomicU64::new(0),
            retired: AtomicBool::new(false),
            active: AtomicUsize::new(0),
            dead_tx,
        }
    }

    fn now_ms(&self) -> u64 {
        self.base.elapsed().as_millis() as u64
    }

    /// 有流从这条连接收到了字节。
    pub(crate) fn touch(&self) {
        self.last_rx_ms.fetch_max(self.now_ms(), Ordering::Relaxed);
    }

    /// 最后一次收到字节(新建时算作「刚收到」)。
    pub(crate) fn last_rx(&self) -> tokio::time::Instant {
        self.base + Duration::from_millis(self.last_rx_ms.load(Ordering::Relaxed))
    }

    /// 整条连接多久没收到任何字节。
    pub(crate) fn silent_for(&self) -> Duration {
        Duration::from_millis(self.now_ms().saturating_sub(self.last_rx_ms.load(Ordering::Relaxed)))
    }

    /// 是否已判卡死(广播过死讯)。
    pub(crate) fn is_dead(&self) -> bool {
        *self.dead_tx.borrow()
    }

    /// 订阅死讯。
    pub(crate) fn subscribe(&self) -> tokio::sync::watch::Receiver<bool> {
        self.dead_tx.subscribe()
    }

    /// 正在读这条连接的流数(诊断用)。
    pub(crate) fn active(&self) -> usize {
        self.active.load(Ordering::Acquire)
    }

    /// 这一代连接活了多久(诊断用)。
    pub(crate) fn age(&self) -> Duration {
        self.base.elapsed()
    }

    /// 这一代是否已被丢弃(判死,或底层已关:PING 超时 / GOAWAY / IO 错误)。
    /// 已丢弃的连接上挂起的流不能再续跑(见 `held::HeldRuns::take`)。
    pub(crate) fn is_retired(&self) -> bool {
        self.retired.load(Ordering::Acquire)
    }

    /// 丢弃这一代 client(出口不变,下个请求重建),**不**广播死讯。
    ///
    /// 用于连接已被底层关掉(读流失败、PING 超时):这时同连接上的流自己就会读失败,
    /// 不需要再通知。返回 `true` 只给第一个调用者(照常上报账号失败),其余 `false`。
    /// 缓存里已经是更新的一代时不动它(旧连接上迟到的报错不能把新连接丢掉)。
    pub(crate) fn retire(&self) -> bool {
        if self.retired.swap(true, Ordering::AcqRel) {
            return false;
        }
        if let Some((map, key)) = &self.slot {
            if let Some(map) = map.upgrade() {
                let mut m = map.lock().unwrap_or_else(|p| p.into_inner());
                if m.get(key).is_some_and(|c| c.gen == self.gen) {
                    m.remove(key);
                }
            }
        }
        true
    }

    /// 判连接卡死:丢弃这一代 client 并广播死讯,同连接上的流立刻收口。
    /// 返回值同 [`Self::retire`]:只有第一个丢弃者是 `true`。
    pub(crate) fn kill(&self) -> bool {
        let first = self.retire();
        self.dead_tx.send_replace(true);
        first
    }
}

/// 一条流对它所在连接的看护(流循环用;见模块文档)。没有活性对象(默认出口)时全部是空操作。
pub(crate) struct ConnWatch {
    conn: Option<Arc<ConnLive>>,
    dead_rx: Option<tokio::sync::watch::Receiver<bool>>,
    check_at: tokio::time::Instant,
}

/// [`ConnWatch::check`] 的结论。
pub(crate) enum ConnCheck {
    /// 连接还活着(或本流最近收到过字节),下次检查已重排。
    Alive,
    /// 判了连接卡死并已广播。`first` = 本流是第一个丢弃这一代的(照常上报)。
    /// 其余是诊断:判死时这条连接上在读的流数、挂起的流数、这一代活了多久。
    Dead { first: bool, silent: Duration, active: usize, held: usize, age: Duration },
}

impl ConnWatch {
    pub(crate) fn new(conn: Option<Arc<ConnLive>>) -> Self {
        if let Some(c) = &conn {
            c.active.fetch_add(1, Ordering::AcqRel);
        }
        Self {
            dead_rx: conn.as_ref().map(|c| c.subscribe()),
            conn,
            check_at: tokio::time::Instant::now() + DEAD_SILENCE,
        }
    }

    /// 有没有活性对象(配了代理的号才有)。连接级故障只有在它存在时才能透明重试:
    /// 没有它就丢不掉坏连接,重试会落回同一条连接(代码审查)。
    pub(crate) fn tracked(&self) -> bool {
        self.conn.is_some()
    }

    pub(crate) fn conn(&self) -> Option<&Arc<ConnLive>> {
        self.conn.as_ref()
    }

    /// 本流收到了字节。
    pub(crate) fn on_bytes(&self) {
        if let Some(c) = &self.conn {
            c.touch();
        }
    }

    /// 等同连接上别的流判死的消息。没有活性对象时永远挂起(select 分支用 `tracked()` 守卫)。
    pub(crate) async fn dead_notice(&mut self) {
        match self.dead_rx.as_mut() {
            Some(rx) => {
                if rx.wait_for(|d| *d).await.is_err() {
                    // 发送端随活性对象释放(本流自己握着 Arc,不应发生):不再监听。
                    self.dead_rx = None;
                    std::future::pending::<()>().await;
                }
            }
            None => std::future::pending::<()>().await,
        }
    }

    /// 下一次早判死检查的时刻。
    pub(crate) fn check_at(&self) -> tokio::time::Instant {
        self.check_at
    }

    /// 到点检查:本流与整条连接都静默超过门槛(连接上有别的流在读时 30 秒,只有本流时
    /// 60 秒)→ 判卡死:丢弃这一代、广播死讯、放掉这条连接上挂起的流。否则重排下次检查。
    pub(crate) fn check(&mut self, last_bytes_at: tokio::time::Instant) -> ConnCheck {
        let Some(c) = &self.conn else { return ConnCheck::Alive };
        let quiet_since = last_bytes_at.max(c.last_rx());
        let limit = if c.active.load(Ordering::Acquire) >= 2 { DEAD_SILENCE } else { DEAD_SILENCE_SOLO };
        if quiet_since.elapsed() < limit {
            self.check_at = (quiet_since + limit).max(tokio::time::Instant::now() + CHECK_MIN_GAP);
            return ConnCheck::Alive;
        }
        let (active, held, age) = (c.active(), crate::held::registry().count_on(c), c.age());
        let first = c.kill();
        crate::held::registry().purge_retired();
        ConnCheck::Dead { first, silent: quiet_since.elapsed(), active, held, age }
    }

    /// 停滞闸到点、本流 30 秒没收到字节时:整条连接也静默才算连接卡死(判死、广播),
    /// 返回 `Some(first)`;连接上别的流还在收 → `None`(连接是活的,不丢)。
    /// 没有活性对象时按本流自己算(`Some(true)`,沿用改动前的口径)。
    pub(crate) fn gate_dead(&self) -> Option<bool> {
        match &self.conn {
            None => Some(true),
            Some(c) if c.silent_for() >= DEAD_SILENCE => {
                let first = c.kill();
                crate::held::registry().purge_retired();
                Some(first)
            }
            Some(_) => None,
        }
    }

    /// 读流失败。连接级(连接被关:PING 超时 / GOAWAY / IO)→ 丢弃这一代、放掉其上挂起的流,
    /// 返回 `Some(first)`;单个流被对端重置(RST_STREAM)→ `None`,连接是好的,不动它。
    pub(crate) fn read_failed(&self, e: &(dyn std::error::Error + 'static)) -> Option<bool> {
        if is_stream_reset(e) {
            return None;
        }
        let first = self.conn.as_ref().is_none_or(|c| c.retire());
        crate::held::registry().purge_retired();
        Some(first)
    }

    /// 本流已判死 / 收到死讯之后:这一代是否已死(收尾时不再挂起工具流)。
    pub(crate) fn is_dead(&self) -> bool {
        self.conn.as_ref().is_some_and(|c| c.is_dead())
    }
}

impl Drop for ConnWatch {
    fn drop(&mut self) {
        if let Some(c) = &self.conn {
            c.active.fetch_sub(1, Ordering::AcqRel);
        }
    }
}

/// 错误链里有没有「单个流被重置」(h2 RST_STREAM)。h2 的这类错误显示为 `stream error …`
/// (received / detected / sent by user);连接级的是 `connection error …`(GOAWAY)、IO 错误、
/// hyper 的 keep-alive 超时等。
pub(crate) fn is_stream_reset(e: &(dyn std::error::Error + 'static)) -> bool {
    let mut cur: Option<&(dyn std::error::Error + 'static)> = Some(e);
    while let Some(err) = cur {
        if err.to_string().starts_with("stream error") {
            return true;
        }
        cur = err.source();
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(start_paused = true)]
    async fn 静默计时_任何流收到字节都续命() {
        let c = ConnLive::detached("cursor-a");
        assert_eq!(c.silent_for(), Duration::ZERO);
        tokio::time::advance(Duration::from_secs(20)).await;
        assert_eq!(c.silent_for(), Duration::from_secs(20));
        c.touch();
        assert_eq!(c.silent_for(), Duration::ZERO);
        assert_eq!(c.last_rx(), tokio::time::Instant::now());
        tokio::time::advance(DEAD_SILENCE).await;
        assert!(c.silent_for() >= DEAD_SILENCE);
    }

    #[tokio::test(start_paused = true)]
    async fn 判死只有第一个算数_并广播给所有订阅者() {
        let c = ConnLive::detached("cursor-a");
        let mut a = c.subscribe();
        let mut b = c.subscribe();
        assert!(!c.is_dead());
        assert!(c.kill(), "第一个判死的照常上报");
        assert!(!c.kill(), "第二个是连带回声");
        assert!(!c.retire(), "已丢弃过,retire 也不再算数");
        assert!(c.is_dead());
        assert!(*a.wait_for(|d| *d).await.unwrap());
        assert!(*b.wait_for(|d| *d).await.unwrap());
        // 判死之后才订阅的也立刻看到。
        let mut late = c.subscribe();
        assert!(*late.wait_for(|d| *d).await.unwrap());
    }

    #[derive(Debug)]
    struct Wrap(&'static str, Option<Box<Wrap>>);
    impl std::fmt::Display for Wrap {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str(self.0)
        }
    }
    impl std::error::Error for Wrap {
        fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
            self.1.as_deref().map(|e| e as _)
        }
    }

    /// 单个流被重置(h2 显示为 `stream error …`,可能藏在错误链深处)≠ 连接坏了;
    /// GOAWAY(`connection error …`)、keep-alive 超时、IO 错误都按连接级算。
    #[test]
    fn 单流重置与连接级错误的区分() {
        let reset = Wrap("error decoding response body", Some(Box::new(Wrap(
            "request or response body error",
            Some(Box::new(Wrap("stream error received: refused stream before processing any application logic", None))),
        ))));
        assert!(is_stream_reset(&reset));
        for msg in ["connection error received: not a result of an error", "keep-alive timed out", "broken pipe"] {
            let e = Wrap("error decoding response body", Some(Box::new(Wrap(msg, None))));
            assert!(!is_stream_reset(&e), "{msg}");
        }
    }

    /// 判死门槛:连接上有别的流在读 → 30 秒;只有本流 → 60 秒。看护对象释放后计数回落。
    #[tokio::test(start_paused = true)]
    async fn 判死门槛按在读流数放宽() {
        let c = ConnLive::detached("cursor-a");
        let t0 = tokio::time::Instant::now();
        let mut solo = ConnWatch::new(Some(c.clone()));
        tokio::time::advance(DEAD_SILENCE).await;
        assert!(matches!(solo.check(t0), ConnCheck::Alive), "只有本流时 30 秒不判");
        {
            let _other = ConnWatch::new(Some(c.clone()));
            assert!(matches!(solo.check(t0), ConnCheck::Dead { first: true, .. }), "有别的流也静默时 30 秒判死");
        }
        let c2 = ConnLive::detached("cursor-b");
        let mut w = ConnWatch::new(Some(c2.clone()));
        let t1 = tokio::time::Instant::now();
        {
            let _x = ConnWatch::new(Some(c2.clone()));
        }
        tokio::time::advance(DEAD_SILENCE).await;
        assert!(matches!(w.check(t1), ConnCheck::Alive), "另一个流已结束,回到 60 秒");
        tokio::time::advance(DEAD_SILENCE_SOLO - DEAD_SILENCE).await;
        assert!(matches!(w.check(t1), ConnCheck::Dead { .. }));
        assert!(!ConnWatch::new(None).tracked());
    }

    #[tokio::test]
    async fn retire不广播死讯() {
        let c = ConnLive::detached("cursor-a");
        assert!(c.retire());
        assert!(!c.retire());
        assert!(!c.is_dead(), "连接被底层关掉时不需要广播");
    }
}
