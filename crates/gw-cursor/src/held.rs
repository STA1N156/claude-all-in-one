//! 挂流续跑:工具回路不关上游连接、不重发历史(2026-11-09)。
//!
//! # 为什么要有
//!
//! Cursor 的 `agent.v1.AgentService/Run` 是一条双向流。模型调用 MCP 工具时,服务端在流上发
//! exec `mcp_args`(带 `id` / `exec_id`),然后**停在原地等客户端在同一条流上回 `McpResult`**,
//! 这一轮的全部状态都在这条流里。Anthropic 接口是一问一答:我们必须结束本次 HTTP 响应才能把
//! `tool_use` 交给客户端,客户端执行完再发**新请求**带 `tool_result` 回来。
//!
//! 旧实现在交出 `tool_use` 时把上游流一起丢了,下一轮只能新开一条 Run、把整段历史折叠重发
//! (日志「影子表无描述符,降级重铺」;工具轮停在等结果,永远拿不到续轮描述符)。生产 11-09:
//! 40 分钟 292 次重铺,每轮输入 3 万~31 万 token,首包慢、积分烧得快。
//!
//! 做法照 OmniRoute(MIT)`open-sse/services/cursorSessionManager.ts`:工具轮收尾时把流**挂起**,
//! 客户端带结果回来时按工具调用 id 取回,在原流上回 `McpResult`,接着读 —— 一个字的历史都不重发。
//!
//! # 安全边界(当年 CLI 驱动 clidrv 桥接踩过的坑,同样适用)
//!
//! - **只按「带回的结果 id 集合 == 挂起时等待的 id 集合」取**。对不上(别的会话/别家 provider 的
//!   结果、客户端改过历史)就不碰挂起的流,走冷启动重铺 —— 绝不喂错结果。
//! - 取出即从表里摘掉:同一条流不会被两个请求同时续。
//! - 客户端拿到 `tool_use` 后再也不回来:闲置 [`IDLE_TTL`] 回收(drop = 关流 + 停心跳)。
//! - 每号最多 [`MAX_PER_ACCOUNT`] 条、全局 [`MAX_TOTAL`] 条,超了回收最旧的。
//! - 续跑时上游若已超时断流:出第一个字之前报可重试错误,gw-app 重试时挂起的流已被取走,
//!   自然走冷启动 —— 客户端无感。
//!
//! 热开关 `cursor_hold_tool_streams`(默认关),关掉 = 旧行为,30 秒生效。

use std::collections::HashMap;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use crate::protobuf::Writer;
use crate::wire::FrameDecoder;

/// 挂起的流闲置多久回收。与 OmniRoute 的 `CURSOR_SESSION_IDLE_TTL_MS` 默认值一致。
pub(crate) const IDLE_TTL: Duration = Duration::from_secs(5 * 60);
/// 每个号最多同时挂起几条(挂起的流不占调度器的并发租约,这道上限防单号挂太多)。
///
/// 2026-11-11 由 8 提到 50(与号的并发上限一致):号并发统一 50 之后,8 条上限 + 全进程 100 条
/// 让挂起的流 30 分钟被挤掉 1318 次;挤掉的会话下一轮只能整段重铺,超长会话一重铺 Cursor 就
/// 服务端总结 1~2 分钟,模型只剩摘要,表现为每轮重新规划(当时 262 次总结里 47 次是这个原因)。
pub(crate) const MAX_PER_ACCOUNT: usize = 50;
/// 全进程上限(号数 × 每号上限留余量;一条挂起的流只是一个空闲 h2 流 + 心跳任务)。
pub(crate) const MAX_TOTAL: usize = 1500;
/// 回给上游的单条工具结果文本上限(字节)。与 OmniRoute `CURSOR_MCP_TEXT_MAX_BYTES` 一致。
pub(crate) const MCP_TEXT_MAX_BYTES: usize = 38_000;
/// 截断提示预留的字节。
const NOTICE_RESERVE_BYTES: usize = 200;
/// exec 分支:`mcp_result`(与请求侧 `mcp_args` 同号)。
const VAR_MCP_RESULT: u32 = 11;

/// 上游响应字节流(类型擦除后才能存进表)。
pub(crate) type ByteStream =
    Pin<Box<dyn futures::Stream<Item = reqwest::Result<bytes::Bytes>> + Send>>;
/// 请求体发送端(保持请求流不 half-close,回执/结果也经它送回)。
pub(crate) type BodySender = tokio::sync::mpsc::Sender<Result<bytes::Bytes, std::io::Error>>;

static ENABLED: AtomicBool = AtomicBool::new(false);

/// 热开关(`cursor_hold_tool_streams`)。
pub(crate) fn set_enabled(on: bool) {
    let was = ENABLED.swap(on, Ordering::Relaxed);
    if was != on {
        tracing::info!(enabled = on, "cursor 挂流续跑开关已热应用");
    }
    if !on {
        // 关掉时把已挂起的流全部放掉:关闭开关就是要回到旧行为,不能留着半截状态。
        let n = registry().clear();
        if n > 0 {
            tracing::info!(released = n, "cursor 挂流续跑已关闭,释放全部挂起的流");
        }
    }
}

pub(crate) fn enabled() -> bool {
    ENABLED.load(Ordering::Relaxed)
}

/// 请求侧客户端心跳任务的守卫:drop 即停。
///
/// 官方 CLI 全程每 ~5s 发一个 `{7:}` 空帧;不发的话服务端把这条流当死客户端。
/// 挂起期间同样要发,所以守卫跟着流一起进挂起表。
pub(crate) struct HeartbeatGuard(Option<tokio::task::JoinHandle<()>>);

impl Drop for HeartbeatGuard {
    fn drop(&mut self) {
        if let Some(h) = &self.0 {
            h.abort();
        }
    }
}

/// 起一个每 5 秒发 `{7:}` 的心跳任务(发送失败 = 请求流已关,自行退出)。
pub(crate) fn spawn_client_heartbeat(sink: BodySender) -> HeartbeatGuard {
    HeartbeatGuard(Some(tokio::spawn(async move {
        let frame = crate::wire::frame(&crate::cli::frame_field7_empty());
        loop {
            tokio::time::sleep(Duration::from_secs(5)).await;
            if sink
                .send_timeout(Ok(bytes::Bytes::from(frame.clone())), Duration::from_secs(5))
                .await
                .is_err()
            {
                break;
            }
        }
    })))
}

/// 一个等结果的工具调用:客户端看到的 `tool_use` id ↔ 上游 exec 的 `id` / `exec_id`。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PendingExec {
    pub tool_use_id: String,
    pub id: u64,
    pub exec_id: String,
    /// 上游在等哪种结果(决定续跑时怎么编码,见 [`encode_result`])。
    pub kind: PendingKind,
}

/// 挂起时上游在等的 exec 结果种类。
///
/// MCP 是我方经 `claude-local` 声明的工具;其余是 Cursor **自带**工具 —— 模型调它们时我方
/// 翻成调用方工具交给客户端执行,结果回来后按 cursor-agent `agent.v1` 的结果消息编码回上游
/// (2026-11-10 实验号实测:读文件 `read_args` 与流式终端 `shell_stream_args` 的结果服务端都认,
/// 模型读得到;2026-11-11 补 grep / glob 的 `grep_args`,见 [`crate::grep_result`])。
/// 读文件 / 终端 / MCP 类型上保证续跑段一定编得出上游认的结果;grep 要按请求的输出模式解析
/// 客户端文字,解析不了时编码返回 `None`,调用方放掉挂起的流改走重铺(见 `crate::exec::holdable_exec`)。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum PendingKind {
    Mcp,
    /// `read_args`(7)→ `read_result`。
    Read { path: String },
    /// `shell_stream_args`(14)→ `shell_stream` 事件序列 + 关流。
    ShellStream { cwd: String },
    /// `grep_args`(5)→ `grep_result`。Cursor 自带 grep 与自带 glob 都走它
    /// (glob = `output_mode=files_with_matches` + `glob`)。
    Grep { pattern: String, path: String, output_mode: String },
}

/// 按挂起种类把客户端带回的工具结果编码成回给上游的帧(未分帧,可能多帧)。
///
/// - 读文件:`ReadResult{1 success: ReadSuccess{1 path, 2 content}}`;出错
///   `{2 error: ReadError{1 path, 2 error}}`。不报 `3 total_lines`:客户端的读文件结果常带行号、
///   常只读一段(offset/limit),数出来的行数既不是文件总行数也不是内容行数,报了反而误导模型。
/// - 流式终端:`ShellStream` 事件 `4 start{}` → `1 stdout{1 data}` → `3 exit{1 code, 2 cwd}`,
///   最后关流(见 [`crate::exec::stream_close_frame`])。
///
/// 客户端的结果文本没有退出码,出错与否只看 `is_error`(Claude Code / OpenCode 的终端工具
/// 非零退出时置位),出错按退出码 1 报;文本超长按 [`fit_tool_output`] 截断(与 MCP 同一上限)。
/// 不带图的编码(测试对照用;生产走带图版)。
#[cfg(test)]
pub(crate) fn encode_result(p: &PendingExec, text: &str, is_error: bool) -> Vec<Vec<u8>> {
    encode_result_with_images(p, text, is_error, &[]).expect("不带图时每种结果都编得出来")
}

/// 工具结果里的一张图或一份 PDF(已解 base64;`media_type` 区分)。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ResultImage {
    pub media_type: String,
    pub data: Vec<u8>,
}

/// [`encode_result`] 的带图版。这种结果带不了图(终端)时返回 `None`,调用方退回重建历史。
///
/// 为什么要它(2026-11-11 生产):客户端 Read 读截图,结果是图片。续跑原先只回文字,带图的结果
/// 只能放弃续跑、重建整段历史 —— 那个会话 2700 条消息、13MB,Cursor 服务端每次先总结压缩
/// 2~2.5 分钟,图在压缩里丢了,模型说「读图什么也没返回」,换格式再读,循环往复。
///
/// 编码照官方 cursor-agent(139 上 `/opt/cursor-agent/index.js` 核对):
/// - 自带读文件:读到图片时 `ReadSuccess{1 path, 5 data=图片字节, 3 total_lines=0, 4 file_size}`
///   (`content` 与 `data` 是同一个 oneof,只放 `data`);出错照旧走文字。
/// - MCP:`McpSuccess.content` 文字项之后逐张追加 `McpToolResultContentItem{2 image{1 data, 2 mime_type}}`。
pub(crate) fn encode_result_with_images(
    p: &PendingExec,
    text: &str,
    is_error: bool,
    images: &[ResultImage],
) -> Option<Vec<Vec<u8>>> {
    use crate::exec::{VAR_GREP, VAR_READ, VAR_SHELL_STREAM};
    let frame = |field: u32, result: &Writer| crate::run::exec_client_frame(p.id, &p.exec_id, field, result);
    Some(match &p.kind {
        // MCP 结果只有文字/图片两种内容项,带不了 PDF。
        PendingKind::Mcp if images.iter().any(|i| !i.media_type.starts_with("image/")) => return None,
        PendingKind::Mcp => vec![encode_mcp_result_with_images(p.id, &p.exec_id, text, is_error, images)],
        // 读一个文件只有一份输出(`data` 只放得下一张)。客户端 Read 读图片本来就只回一张;
        // 真来了多张就退回重建,不悄悄丢图。
        PendingKind::Read { .. } if !is_error && images.len() > 1 => return None,
        PendingKind::Read { path } if !is_error && !images.is_empty() => {
            let img = &images[0];
            let mut inner = Writer::new();
            inner.string(1, path);
            inner.bytes(5, &img.data);
            inner.uint(4, img.data.len() as u64);
            let mut r = Writer::new();
            r.message(1, &inner);
            vec![frame(VAR_READ, &r)]
        }
        PendingKind::Read { path } => {
            let text = fit_tool_output(text, MCP_TEXT_MAX_BYTES);
            let mut inner = Writer::new();
            inner.string(1, path);
            inner.string(2, &text);
            let mut r = Writer::new();
            r.message(if is_error { 2 } else { 1 }, &inner);
            vec![frame(VAR_READ, &r)]
        }
        // grep 结果是文字;解析不了(格式认不出)→ None,退回重铺(见 crate::grep_result)。
        PendingKind::Grep { .. } if !images.is_empty() => return None,
        PendingKind::Grep { pattern, path, output_mode } => {
            vec![frame(VAR_GREP, &crate::grep_result::encode(pattern, path, output_mode, text, is_error)?)]
        }
        PendingKind::ShellStream { .. } if !images.is_empty() => return None,
        PendingKind::ShellStream { cwd } => {
            let text = fit_tool_output(text, MCP_TEXT_MAX_BYTES);
            let event = |member: u32, inner: Writer| {
                let mut r = Writer::new();
                r.message(member, &inner);
                frame(VAR_SHELL_STREAM, &r)
            };
            let mut out = Writer::new();
            out.string(1, &text);
            let mut exit = Writer::new();
            exit.uint(1, u64::from(is_error));
            exit.string(2, cwd);
            vec![
                event(4, Writer::new()),
                event(1, out),
                event(3, exit),
                crate::exec::stream_close_frame(p.id),
            ]
        }
    })
}

/// 一条挂起的 Run。
pub(crate) struct HeldRun {
    /// 挂起时的会话 id(只用于日志核对;取用按工具调用 id)。
    pub conversation_id: String,
    pub byte_stream: ByteStream,
    /// 解码器里可能还有已收到、未处理的字节,原样带到续跑段。
    pub decoder: FrameDecoder,
    pub body: BodySender,
    pub heartbeat: Option<HeartbeatGuard>,
    pub pending: Vec<PendingExec>,
    /// 挂起那段的签名思考采集作用域(见 [`crate::signed_turns::Scope::run`]):续跑段沿用它,
    /// 同一个 Run 里「查说明 → 收尾」跨段到达的几步才拼得上,也不会和别的请求串。
    pub capture: Option<std::sync::Arc<crate::signed_turns::Scope>>,
    /// 这条流所在的那一代连接(见 [`crate::ConnLive`])。续跑前若已判卡死,直接放掉走冷启动;
    /// 续跑段的活性计时也认它,不认续跑请求当时缓存里的那一代。
    pub conn: Option<std::sync::Arc<crate::ConnLive>>,
    held_at: Instant,
    token: u64,
}

impl HeldRun {
    pub(crate) fn with_capture(mut self, capture: Option<std::sync::Arc<crate::signed_turns::Scope>>) -> Self {
        self.capture = capture;
        self
    }

    pub(crate) fn with_conn(mut self, conn: Option<std::sync::Arc<crate::ConnLive>>) -> Self {
        self.conn = conn;
        self
    }

    pub(crate) fn new(
        conversation_id: String,
        byte_stream: ByteStream,
        decoder: FrameDecoder,
        body: BodySender,
        heartbeat: Option<HeartbeatGuard>,
        pending: Vec<PendingExec>,
    ) -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        Self {
            conversation_id,
            byte_stream,
            decoder,
            body,
            heartbeat,
            pending,
            capture: None,
            conn: None,
            held_at: Instant::now(),
            token: NEXT.fetch_add(1, Ordering::Relaxed),
        }
    }

    /// 挂了多久(日志用)。
    pub(crate) fn held_for(&self) -> Duration {
        self.held_at.elapsed()
    }

    fn matches(&self, ids: &[&str]) -> bool {
        if ids.len() != self.pending.len() {
            return false;
        }
        let mut want: Vec<&str> = self.pending.iter().map(|p| p.tool_use_id.as_str()).collect();
        let mut got: Vec<&str> = ids.to_vec();
        want.sort_unstable();
        got.sort_unstable();
        want == got
    }
}

/// 挂起表:账号 → 该号挂起的流。
#[derive(Default)]
pub(crate) struct HeldRuns {
    inner: Mutex<HashMap<String, Vec<HeldRun>>>,
}

pub(crate) fn registry() -> &'static HeldRuns {
    static R: OnceLock<HeldRuns> = OnceLock::new();
    R.get_or_init(HeldRuns::default)
}

impl HeldRuns {
    /// 登记一条挂起的流。超额时回收最旧的。返回本条的回收凭证(见 [`Self::remove`])。
    pub(crate) fn insert(&self, account_id: &str, run: HeldRun) -> u64 {
        let token = run.token;
        let mut dropped: Vec<HeldRun> = Vec::new();
        {
            let mut map = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            Self::sweep_locked(&mut map, &mut dropped);
            let list = map.entry(account_id.to_string()).or_default();
            list.push(run);
            while list.len() > MAX_PER_ACCOUNT {
                dropped.push(list.remove(0));
            }
            let total: usize = map.values().map(Vec::len).sum();
            if total > MAX_TOTAL {
                // 回收全局最旧的那条。每号列表按登记先后排,最旧的就是各列表的第一条:
                // 只比各号队首,不逐条扫(上限 1500 时逐条扫 + 每条克隆号名会拖慢持锁的热路径)。
                if let Some((acc, idx)) = map
                    .iter()
                    .filter_map(|(a, l)| l.first().map(|r| (a, r.held_at)))
                    .min_by_key(|(_, t)| *t)
                    .map(|(a, _)| (a.clone(), 0))
                {
                    if let Some(l) = map.get_mut(&acc) {
                        dropped.push(l.remove(idx));
                    }
                }
            }
        }
        if !dropped.is_empty() {
            tracing::info!(released = dropped.len(), "cursor 挂流:超额或过期,回收挂起的流");
        }
        // 锁外 drop:关流/停心跳不占锁。
        drop(dropped);
        // 闲置到期主动清一次(没有新请求进来时,过期的流也要放掉)。
        tokio::spawn(async {
            tokio::time::sleep(IDLE_TTL + Duration::from_secs(1)).await;
            registry().sweep();
        });
        token
    }

    /// 按「带回的结果 id 集合」取出该号挂起的流(取出即摘掉)。对不上返回 `None`,表不动。
    ///
    /// 挂起流所在的连接已被丢弃(判卡死,或底层已关:PING 超时 / GOAWAY,见 [`crate::ConnLive`]):
    /// 续跑必然读失败,摘掉并放掉它、返回 `None`,调用方走冷启动重铺 —— 不必先在死连接上
    /// 再耗掉一次读失败(还会占掉请求唯一一次透明重试)。
    pub(crate) fn take(&self, account_id: &str, ids: &[&str]) -> Option<HeldRun> {
        let run = self.take_any(account_id, ids)?;
        if run.conn.as_ref().is_some_and(|c| c.is_retired()) {
            tracing::info!(
                account = %account_id,
                conversation_id = %run.conversation_id,
                "cursor 挂流:挂起流所在连接已丢弃,放掉它,本轮冷启动重铺"
            );
            return None;
        }
        Some(run)
    }

    /// 挂在这一代连接上的流有几条(诊断用)。
    pub(crate) fn count_on(&self, conn: &std::sync::Arc<crate::ConnLive>) -> usize {
        let map = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        map.values()
            .flatten()
            .filter(|r| r.conn.as_ref().is_some_and(|c| std::sync::Arc::ptr_eq(c, conn)))
            .count()
    }

    /// 放掉所有「所在连接已被丢弃」的挂起流(连接判死 / 被关时调用)。不放的话它们要等到
    /// 闲置超时才走,期间还占着每号挂起名额,能把新连接上的活挂起流当最旧的挤掉(代码审查)。
    pub(crate) fn purge_retired(&self) -> usize {
        let dropped: Vec<HeldRun> = {
            let mut map = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            let mut out = Vec::new();
            for list in map.values_mut() {
                let mut i = 0;
                while i < list.len() {
                    if list[i].conn.as_ref().is_some_and(|c| c.is_retired()) {
                        out.push(list.remove(i));
                    } else {
                        i += 1;
                    }
                }
            }
            map.retain(|_, l| !l.is_empty());
            out
        };
        let n = dropped.len();
        if n > 0 {
            tracing::info!(released = n, "cursor 挂流:所在连接已丢弃,放掉挂起的流");
        }
        // 锁外 drop:关流/停心跳不占锁。
        drop(dropped);
        n
    }

    fn take_any(&self, account_id: &str, ids: &[&str]) -> Option<HeldRun> {
        if ids.is_empty() {
            return None;
        }
        let mut dropped: Vec<HeldRun> = Vec::new();
        let found = {
            let mut map = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            Self::sweep_locked(&mut map, &mut dropped);
            let list = map.get_mut(account_id)?;
            let idx = list.iter().position(|r| r.matches(ids));
            let found = idx.map(|i| list.remove(i));
            if list.is_empty() {
                map.remove(account_id);
            }
            found
        };
        drop(dropped);
        found
    }

    /// 按凭证摘掉一条(登记后才发现客户端已断开时用)。
    pub(crate) fn remove(&self, account_id: &str, token: u64) -> bool {
        let removed = {
            let mut map = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            let Some(list) = map.get_mut(account_id) else { return false };
            let idx = list.iter().position(|r| r.token == token);
            let removed = idx.map(|i| list.remove(i));
            if list.is_empty() {
                map.remove(account_id);
            }
            removed
        };
        removed.is_some()
    }

    /// 清掉过期的。
    pub(crate) fn sweep(&self) {
        let mut dropped = Vec::new();
        {
            let mut map = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            Self::sweep_locked(&mut map, &mut dropped);
        }
        if !dropped.is_empty() {
            tracing::info!(released = dropped.len(), "cursor 挂流:闲置超时,回收挂起的流");
        }
    }

    fn sweep_locked(map: &mut HashMap<String, Vec<HeldRun>>, dropped: &mut Vec<HeldRun>) {
        for list in map.values_mut() {
            let mut i = 0;
            while i < list.len() {
                if list[i].held_at.elapsed() > IDLE_TTL {
                    dropped.push(list.remove(i));
                } else {
                    i += 1;
                }
            }
        }
        map.retain(|_, l| !l.is_empty());
    }

    /// 全部放掉(关开关时用)。返回放掉的条数。
    pub(crate) fn clear(&self) -> usize {
        let all: Vec<HeldRun> = {
            let mut map = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            map.drain().flat_map(|(_, l)| l).collect()
        };
        all.len()
    }

    /// 当前挂起的条数(`/health` 用)。
    pub(crate) fn len(&self) -> usize {
        let map = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        map.values().map(Vec::len).sum()
    }
}

/// 截到 `max` 字节以内:按行截,保留开头,末尾附一句截断说明(与 OmniRoute
/// `fitCursorToolOutput` 同口径)。单行就超的按字节截,不劈开多字节字符。
pub(crate) fn fit_tool_output(text: &str, max: usize) -> String {
    if text.len() <= max {
        return text.to_string();
    }
    let budget = max.saturating_sub(NOTICE_RESERVE_BYTES);
    let mut kept = String::new();
    for line in text.split('\n') {
        let add = line.len() + usize::from(!kept.is_empty());
        if kept.len() + add > budget {
            break;
        }
        if !kept.is_empty() {
            kept.push('\n');
        }
        kept.push_str(line);
    }
    if kept.is_empty() {
        let mut end = budget.min(text.len());
        while end > 0 && !text.is_char_boundary(end) {
            end -= 1;
        }
        kept.push_str(&text[..end]);
    }
    format!(
        "{kept}\n\n[输出过长,已截断:原文 {} 字节,只保留前 {} 字节]",
        text.len(),
        kept.len()
    )
}

/// 编码 MCP 工具结果(未分帧):
/// `{2: {1: id, 15: exec_id, 11: {1: {1: [{1: {1: text}}], 2: is_error}}}}`
/// (`McpResult.success{content: [McpToolResultContentItem{text: McpTextContent{text}}], is_error}`,
/// 字段号对照 OmniRoute `encodeExecMcpResult`)。
/// 不带图的编码(测试对照用;生产走带图版)。
#[cfg(test)]
pub(crate) fn encode_mcp_result(id: u64, exec_id: &str, text: &str, is_error: bool) -> Vec<u8> {
    encode_mcp_result_with_images(id, exec_id, text, is_error, &[])
}

/// [`encode_mcp_result`] 的带图版:文字项之后逐张追加图片项(见 [`encode_result_with_images`])。
fn encode_mcp_result_with_images(id: u64, exec_id: &str, text: &str, is_error: bool, images: &[ResultImage]) -> Vec<u8> {
    let text = fit_tool_output(text, MCP_TEXT_MAX_BYTES);
    let mut text_content = Writer::new();
    text_content.string(1, &text);
    let mut item = Writer::new();
    item.message(1, &text_content);
    let mut success = Writer::new();
    success.message(1, &item);
    for img in images {
        let mut image = Writer::new();
        image.bytes(1, &img.data);
        image.string(2, &img.media_type);
        let mut item = Writer::new();
        item.message(2, &image);
        success.message(1, &item);
    }
    if is_error {
        success.bool(2, true);
    }
    let mut result = Writer::new();
    result.message(1, &success);
    crate::run::exec_client_frame(id, exec_id, VAR_MCP_RESULT, &result)
}

/// 末条 user 消息里各工具结果带的图片(按 tool_use_id),供续跑把图一起回传。
///
/// 也取工具结果里的 PDF(只有自带读文件带得了,见 [`encode_result_with_images`])。
///
/// 返回 `None` = 末条有续跑带不了的媒体,调用方要退回重建历史:工具结果之外的图片/文档、
/// 工具结果里非 PDF 的文档、不是 base64 来源或解不开的、超过附件大小上限(单张 / 合计同
/// `chat::media` 的上限)。没有图的结果不出现在表里。
pub(crate) fn tool_result_images(body: &serde_json::Value) -> Option<std::collections::HashMap<String, Vec<ResultImage>>> {
    use crate::chat::{MAX_ALL_ATTACHMENTS, MAX_ONE_ATTACHMENT};
    let last = body.get("messages")?.as_array()?.last()?;
    let blocks = last.get("content")?.as_array()?;
    let mut out: std::collections::HashMap<String, Vec<ResultImage>> = std::collections::HashMap::new();
    let mut total = 0usize;
    for b in blocks {
        match b.get("type").and_then(|t| t.as_str()) {
            Some("tool_result") => {
                let id = b.get("tool_use_id")?.as_str()?;
                for n in b.get("content").and_then(|c| c.as_array()).into_iter().flatten() {
                    match n.get("type").and_then(|t| t.as_str()) {
                        Some("image") => {
                            let src = n.get("source")?;
                            if src.get("type").and_then(|t| t.as_str()) != Some("base64") {
                                return None;
                            }
                            let data = crate::blobhist::decode_base64_lenient(src.get("data")?.as_str()?)?;
                            total += data.len();
                            if data.len() > MAX_ONE_ATTACHMENT || total > MAX_ALL_ATTACHMENTS {
                                return None;
                            }
                            let media_type =
                                src.get("media_type").and_then(|m| m.as_str()).unwrap_or("image/png").to_string();
                            out.entry(id.to_string()).or_default().push(ResultImage { media_type, data });
                        }
                        // PDF(客户端 Read 读 PDF):官方 cursor-agent 读 PDF 也是把字节放进
                        // `ReadSuccess.data`(`readPdfBinary`),只有自带读文件带得了(MCP 没有文档项)。
                        Some("document") => {
                            let src = n.get("source")?;
                            let mt = src.get("media_type").and_then(|m| m.as_str()).unwrap_or("");
                            if src.get("type").and_then(|t| t.as_str()) != Some("base64") || mt != "application/pdf" {
                                return None;
                            }
                            let data = crate::blobhist::decode_base64_lenient(src.get("data")?.as_str()?)?;
                            total += data.len();
                            if data.len() > MAX_ONE_ATTACHMENT || total > MAX_ALL_ATTACHMENTS {
                                return None;
                            }
                            out.entry(id.to_string())
                                .or_default()
                                .push(ResultImage { media_type: mt.to_string(), data });
                        }
                        _ => {}
                    }
                }
            }
            Some("image") | Some("document") => return None,
            _ => {}
        }
    }
    Some(out)
}

/// 挂流续跑要随工具结果一起回传的媒体(图片 / PDF),按 `tool_use_id` 分组。
///
/// 不是工具结果轮 → 空表(不涉及续跑)。是工具结果轮 → 交给 [`tool_result_images`]:
/// 没媒体给空表、能回传的给附件、回传不了的(顶层图片/文档、超限、解不开)给 `None`,
/// 调用方据此释放挂起的流改走重建。**不要**在前面再加「末条带图」之类的前置判断:
/// 2026-11-11 就是那道只认 image 的判断让只有 PDF 的结果拿到空表、PDF 被静默丢掉。
pub(crate) fn resume_media(
    body: &serde_json::Value,
    tool_result_turn: bool,
) -> Option<std::collections::HashMap<String, Vec<ResultImage>>> {
    if tool_result_turn {
        tool_result_images(body)
    } else {
        Some(Default::default())
    }
}

/// 末条 user 消息里的工具结果 `(tool_use_id, 文本, is_error)`,供续跑回传。
///
/// 只认「末条是 user、至少一个 tool_result、每个都带 id」的形态;同条里的文字块
/// (Claude Code 常把 system-reminder / hook 输出和结果放在一起)附到**最后一个**结果后面,
/// 不能丢。结果里的图片另由 [`tool_result_images`] 取。
pub(crate) fn tool_results(body: &serde_json::Value) -> Option<Vec<(String, String, bool)>> {
    let msgs = body.get("messages")?.as_array()?;
    let last = msgs.last()?;
    if last.get("role").and_then(|r| r.as_str()) != Some("user") {
        return None;
    }
    let blocks = last.get("content")?.as_array()?;
    let mut out: Vec<(String, String, bool)> = Vec::new();
    let mut extra: Vec<String> = Vec::new();
    for b in blocks {
        match b.get("type").and_then(|t| t.as_str()) {
            Some("tool_result") => {
                let id = b.get("tool_use_id")?.as_str()?.to_string();
                let text = b
                    .get("content")
                    .map(crate::chat::extract_text)
                    .unwrap_or_default();
                let is_error = b.get("is_error").and_then(|e| e.as_bool()) == Some(true);
                out.push((id, text, is_error));
            }
            Some("text") => {
                if let Some(t) = b.get("text").and_then(|t| t.as_str()) {
                    if !t.trim().is_empty() {
                        extra.push(t.to_string());
                    }
                }
            }
            _ => {}
        }
    }
    if out.is_empty() {
        return None;
    }
    if !extra.is_empty() {
        if let Some(last) = out.last_mut() {
            last.1.push_str("\n\n");
            last.1.push_str(&extra.join("\n\n"));
        }
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protobuf::{Reader, Value as PbValue};
    use serde_json::json;

    fn sub(buf: &[u8], field: u32) -> Option<&[u8]> {
        Reader::new(buf).find_map(|(f, v)| match (f, v) {
            (ff, PbValue::Len(s)) if ff == field => Some(s),
            _ => None,
        })
    }

    #[test]
    fn mcp结果帧字段号与外壳() {
        let p = encode_mcp_result(7, "ex-7", "文件内容", false);
        let ecm = sub(&p, 2).expect("顶层 2 = exec 客户端消息");
        let id = Reader::new(ecm).find_map(|(f, v)| match (f, v) {
            (1, PbValue::Varint(n)) => Some(n),
            _ => None,
        });
        assert_eq!(id, Some(7));
        assert_eq!(sub(ecm, 15), Some(&b"ex-7"[..]));
        let res = sub(ecm, 11).expect("11 = mcp_result");
        let success = sub(res, 1).expect("1 = success");
        let item = sub(success, 1).expect("content[0]");
        let tc = sub(item, 1).expect("text content");
        assert_eq!(sub(tc, 1), Some("文件内容".as_bytes()));
        assert!(
            !Reader::new(success).any(|(f, _)| f == 2),
            "非出错时不写 is_error"
        );
        let e = encode_mcp_result(1, "x", "boom", true);
        let s = sub(sub(sub(&e, 2).unwrap(), 11).unwrap(), 1).unwrap();
        assert!(Reader::new(s).any(|(f, v)| f == 2 && matches!(v, PbValue::Varint(1))));
    }

    fn pending(kind: PendingKind) -> PendingExec {
        PendingExec { tool_use_id: "t".into(), id: 3, exec_id: "ex-3".into(), kind }
    }

    /// 读文件结果:`{2:{1:3, 15:"ex-3", 7:{1:{1:path, 2:content}}}}`,不带总行数;出错走 `7.2`。
    #[test]
    fn 自带读文件结果帧() {
        let f = encode_result(&pending(PendingKind::Read { path: "/w/a.txt".into() }), "第一行\n第二行", false);
        assert_eq!(f.len(), 1);
        let ecm = sub(&f[0], 2).unwrap();
        assert_eq!(sub(ecm, 15), Some(&b"ex-3"[..]));
        let ok = sub(sub(ecm, 7).expect("7 = read_result"), 1).expect("1 = success");
        assert_eq!(sub(ok, 1), Some(&b"/w/a.txt"[..]));
        assert_eq!(sub(ok, 2), Some("第一行\n第二行".as_bytes()));
        assert!(!Reader::new(ok).any(|(f, _)| f == 3), "不报总行数");
        let e = encode_result(&pending(PendingKind::Read { path: "/w/x".into() }), "File does not exist", true);
        let err = sub(sub(sub(&e[0], 2).unwrap(), 7).unwrap(), 2).expect("2 = error");
        assert_eq!(sub(err, 1), Some(&b"/w/x"[..]));
        assert_eq!(sub(err, 2), Some(&b"File does not exist"[..]));
    }

    /// 流式终端:start → stdout → exit → 关流,共 4 帧;出错退出码 1。
    #[test]
    fn 自带流式终端结果帧序() {
        let k = PendingKind::ShellStream { cwd: "/w".into() };
        let f = encode_result(&pending(k.clone()), "a.txt", false);
        assert_eq!(f.len(), 4);
        let ev = |b: &[u8]| sub(sub(b, 2).unwrap(), 14).unwrap().to_vec();
        assert!(sub(&ev(&f[0]), 4).is_some(), "第 1 帧 start");
        assert_eq!(sub(sub(&ev(&f[1]), 1).unwrap(), 1), Some(&b"a.txt"[..]), "第 2 帧 stdout");
        let exit = ev(&f[2]);
        let exit = sub(&exit, 3).expect("第 3 帧 exit");
        assert!(!Reader::new(exit).any(|(f, v)| f == 1 && matches!(v, PbValue::Varint(n) if n != 0)), "成功退出码 0");
        assert_eq!(sub(exit, 2), Some(&b"/w"[..]));
        assert_eq!(f[3], crate::exec::stream_close_frame(3), "第 4 帧关的是本 exec id");
        let e = encode_result(&pending(k), "boom", true);
        let exit = sub(sub(sub(&e[2], 2).unwrap(), 14).unwrap(), 3).unwrap().to_vec();
        assert!(Reader::new(&exit).any(|(f, v)| f == 1 && matches!(v, PbValue::Varint(1))));
    }

    /// MCP 照旧走 `11`。
    #[test]
    fn mcp结果帧不变() {
        let m = encode_result(&pending(PendingKind::Mcp), "r", false);
        assert_eq!(m, vec![encode_mcp_result(3, "ex-3", "r", false)]);
        assert!(sub(sub(&m[0], 2).unwrap(), 11).is_some());
    }

    #[test]
    fn 超长结果按行截断并附说明() {
        let long: String = (0..5000).map(|i| format!("第 {i} 行\n")).collect();
        let fitted = fit_tool_output(&long, 2000);
        assert!(fitted.len() <= 2000 + 100, "{}", fitted.len());
        assert!(fitted.starts_with("第 0 行"));
        assert!(fitted.contains("已截断"));
        // 单行超长:按字节截且不劈开汉字。
        let one = "汉".repeat(5000);
        let f1 = fit_tool_output(&one, 1000);
        assert!(f1.contains("已截断"));
        assert_eq!(fit_tool_output("短", 1000), "短");
    }

    #[test]
    fn 工具结果带id与出错标记且附上同条文字() {
        let body = json!({"messages": [
            {"role": "user", "content": "改一下"},
            {"role": "assistant", "content": [{"type": "tool_use", "id": "toolu_a", "name": "read", "input": {}}]},
            {"role": "user", "content": [
                {"type": "tool_result", "tool_use_id": "toolu_a", "content": "内容A"},
                {"type": "tool_result", "tool_use_id": "toolu_b", "content": [{"type": "text", "text": "坏了"}], "is_error": true},
                {"type": "text", "text": "<system-reminder>提醒</system-reminder>"}
            ]}
        ]});
        let r = tool_results(&body).unwrap();
        assert_eq!(r[0], ("toolu_a".into(), "内容A".into(), false));
        assert_eq!(r[1].0, "toolu_b");
        assert!(r[1].2);
        assert!(r[1].1.starts_with("坏了") && r[1].1.contains("提醒"), "{:?}", r[1]);
        let no_id = json!({"messages": [{"role": "user", "content": [{"type": "tool_result", "content": "x"}]}]});
        assert!(tool_results(&no_id).is_none(), "缺 id 不续跑");
    }

    const PNG_B64: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNkYPhfDwAChwGA60e6kgAAAABJRU5ErkJggg==";

    fn png_bytes() -> Vec<u8> {
        use base64::Engine as _;
        base64::engine::general_purpose::STANDARD.decode(PNG_B64).unwrap()
    }

    fn img_block(data: &str) -> serde_json::Value {
        json!({"type": "image", "source": {"type": "base64", "media_type": "image/png", "data": data}})
    }

    /// 2026-11-11 生产:客户端 Read 读截图,结果是图片;续跑只回文字,网关只好重建整段历史
    /// (2700 条、13MB),服务端每次总结压缩 2 分钟,图在压缩里丢了,模型反复重读。
    /// 现在续跑也能带图:按工具结果 id 取出图片字节。
    #[test]
    fn 续跑取出工具结果里的图片() {
        let body = json!({"messages": [
            {"role": "user", "content": "看图"},
            {"role": "assistant", "content": [{"type": "tool_use", "id": "toolu_a", "name": "Read", "input": {}}]},
            {"role": "user", "content": [
                {"type": "tool_result", "tool_use_id": "toolu_a", "content": [img_block(PNG_B64)]},
                {"type": "tool_result", "tool_use_id": "toolu_b", "content": "纯文字"}
            ]}
        ]});
        let imgs = tool_result_images(&body).expect("图片都在工具结果里,续跑带得了");
        assert_eq!(imgs.get("toolu_a").map(Vec::len), Some(1));
        assert_eq!(imgs["toolu_a"][0].data, png_bytes());
        assert_eq!(imgs["toolu_a"][0].media_type, "image/png");
        assert!(!imgs.contains_key("toolu_b"));
    }

    /// 续跑带不了的:工具结果之外还有图片、工具结果里有文档、图片 base64 解不开 → None(调用方退回重建)。
    #[test]
    fn 续跑带不了的媒体返回_none() {
        let top_level_image = json!({"messages": [{"role": "user", "content": [
            {"type": "tool_result", "tool_use_id": "toolu_a", "content": "x"},
            img_block(PNG_B64)
        ]}]});
        assert!(tool_result_images(&top_level_image).is_none());
        let text_doc = json!({"messages": [{"role": "user", "content": [
            {"type": "tool_result", "tool_use_id": "toolu_a", "content": [
                {"type": "document", "source": {"type": "text", "media_type": "text/plain", "data": "x"}}
            ]}
        ]}]});
        assert!(tool_result_images(&text_doc).is_none(), "非 PDF 文档续跑带不了");
        let bad = json!({"messages": [{"role": "user", "content": [
            {"type": "tool_result", "tool_use_id": "toolu_a", "content": [img_block("@@not base64@@")]}
        ]}]});
        assert!(tool_result_images(&bad).is_none());
    }

    /// 自带读文件读到图片:照官方 cursor-agent,`ReadSuccess.output` 走 `5 data`(字节),
    /// `3 total_lines` = 0、`4 file_size` = 字节数;不带 `2 content`。
    #[test]
    fn 自带读文件结果带图走_data() {
        let img = ResultImage { media_type: "image/png".into(), data: png_bytes() };
        let f = encode_result_with_images(
            &pending(PendingKind::Read { path: "C:/shots/a.png".into() }),
            "",
            false,
            std::slice::from_ref(&img),
        )
        .expect("自带读文件带得了图");
        assert_eq!(f.len(), 1);
        let ok = sub(sub(sub(&f[0], 2).unwrap(), 7).unwrap(), 1).expect("1 = success");
        assert_eq!(sub(ok, 1), Some(&b"C:/shots/a.png"[..]));
        assert_eq!(sub(ok, 5), Some(&png_bytes()[..]), "图片字节放 data");
        assert!(sub(ok, 2).is_none(), "data 与 content 二选一");
        assert!(Reader::new(ok).any(|(f, v)| f == 4 && matches!(v, PbValue::Varint(n) if n == png_bytes().len() as u64)));
    }

    /// MCP 结果带图:内容项 `1 text` 之后追加 `2 image{1 data, 2 mime_type}`。
    #[test]
    fn mcp结果带图追加图片内容项() {
        let img = ResultImage { media_type: "image/png".into(), data: png_bytes() };
        let f = encode_result_with_images(&pending(PendingKind::Mcp), "截图如下", false, std::slice::from_ref(&img))
            .expect("MCP 带得了图");
        let success = sub(sub(sub(&f[0], 2).unwrap(), 11).unwrap(), 1).unwrap();
        let items: Vec<&[u8]> = Reader::new(success)
            .filter_map(|(f, v)| match (f, v) {
                (1, PbValue::Len(b)) => Some(b),
                _ => None,
            })
            .collect();
        assert_eq!(items.len(), 2, "文字一项 + 图片一项");
        assert_eq!(sub(sub(items[0], 1).unwrap(), 1), Some("截图如下".as_bytes()));
        let image = sub(items[1], 2).expect("2 = image");
        assert_eq!(sub(image, 1), Some(&png_bytes()[..]));
        assert_eq!(sub(image, 2), Some(&b"image/png"[..]));
    }

    /// 终端结果带不了图 → None;不带图时与旧 encode_result 逐字节一致。
    #[test]
    fn 终端带图返回_none_不带图与旧编码一致() {
        let img = ResultImage { media_type: "image/png".into(), data: png_bytes() };
        let k = PendingKind::ShellStream { cwd: "/w".into() };
        assert!(encode_result_with_images(&pending(k.clone()), "x", false, std::slice::from_ref(&img)).is_none());
        for kind in [k, PendingKind::Mcp, PendingKind::Read { path: "/w/a".into() }] {
            assert_eq!(
                encode_result_with_images(&pending(kind.clone()), "abc", false, &[]),
                Some(encode_result(&pending(kind), "abc", false))
            );
        }
    }

    /// 读 PDF:取出字节;自带读文件照官方走 `data`;MCP 带不了 PDF → None。
    /// 一轮并行读两份 PDF → 各自取到。
    #[test]
    fn 读pdf与多次读pdf() {
        let pdf = |id: &str| json!({"type": "tool_result", "tool_use_id": id, "content": [
            {"type": "document", "source": {"type": "base64", "media_type": "application/pdf", "data": "JVBERi0xLjQ="}}
        ]});
        let body = json!({"messages": [{"role": "user", "content": [pdf("toolu_a"), pdf("toolu_b")]}]});
        let m = tool_result_images(&body).unwrap();
        assert_eq!(m["toolu_a"][0].data, b"%PDF-1.4".to_vec());
        assert_eq!(m["toolu_a"][0].media_type, "application/pdf");
        assert_eq!(m["toolu_b"].len(), 1);
        let f = encode_result_with_images(&pending(PendingKind::Read { path: "/d/a.pdf".into() }), "", false, &m["toolu_a"])
            .unwrap();
        let ok = sub(sub(sub(&f[0], 2).unwrap(), 7).unwrap(), 1).unwrap();
        assert_eq!(sub(ok, 5), Some(&b"%PDF-1.4"[..]));
        assert!(encode_result_with_images(&pending(PendingKind::Mcp), "", false, &m["toolu_a"]).is_none());
    }

    /// 回归(2026-11-11 线上):opencode 读 PDF 发来的是「提示文字 + 带 title 的 document 块」,
    /// 结果里没有图片。续跑必须取到这份 PDF,不能只回传 "PDF read successfully"。
    #[test]
    fn 续跑取媒体_只有pdf的工具结果也要取到() {
        let body = json!({"messages": [
            {"role": "user", "content": "读 doc_a.pdf"},
            {"role": "assistant", "content": [{"type": "tool_use", "id": "toolu_p", "name": "read", "input": {"path": "/w/doc_a.pdf"}}]},
            {"role": "user", "content": [{"type": "tool_result", "tool_use_id": "toolu_p", "cache_control": {"type": "ephemeral"}, "content": [
                {"type": "text", "text": "PDF read successfully"},
                {"type": "document", "title": "/w/doc_a.pdf", "source": {"type": "base64", "media_type": "application/pdf", "data": "JVBERi0xLjQ="}}
            ]}]}
        ]});
        assert!(crate::blobhist::last_message_has_media(&body), "文档也算媒体");
        let m = resume_media(&body, true).expect("PDF 能随自带读文件回传,不该退回重建");
        assert_eq!(m["toolu_p"].len(), 1);
        assert_eq!(m["toolu_p"][0].media_type, "application/pdf");
        assert_eq!(m["toolu_p"][0].data, b"%PDF-1.4".to_vec());
        // 不是工具结果轮:不取。
        assert!(resume_media(&body, false).unwrap().is_empty());
        // 纯文字结果:空表(照常续跑)。
        let text_only = json!({"messages": [{"role": "user", "content": [
            {"type": "tool_result", "tool_use_id": "toolu_t", "content": [{"type": "text", "text": "ok"}]}
        ]}]});
        assert!(resume_media(&text_only, true).unwrap().is_empty());
        assert!(!crate::blobhist::last_message_has_media(&text_only));
        // 顶层文档(续跑带不了)→ None,调用方释放挂起的流改走重建。
        let top = json!({"messages": [{"role": "user", "content": [
            {"type": "tool_result", "tool_use_id": "toolu_t", "content": "ok"},
            {"type": "document", "source": {"type": "base64", "media_type": "application/pdf", "data": "JVBERi0xLjQ="}}
        ]}]});
        assert!(resume_media(&top, true).is_none());
    }

    /// 多次读图:一轮里并行读两张(两个结果各一张)→ 各自取到;MCP 一次两张 → 两个图片项;
    /// 自带读文件收到两张 → None(退回重建,不丢图)。
    #[test]
    fn 多次读图() {
        let body = json!({"messages": [{"role": "user", "content": [
            {"type": "tool_result", "tool_use_id": "toolu_a", "content": [img_block(PNG_B64)]},
            {"type": "tool_result", "tool_use_id": "toolu_b", "content": [img_block(PNG_B64)]}
        ]}]});
        let imgs = tool_result_images(&body).unwrap();
        assert_eq!((imgs["toolu_a"].len(), imgs["toolu_b"].len()), (1, 1));
        let two = vec![
            ResultImage { media_type: "image/png".into(), data: png_bytes() },
            ResultImage { media_type: "image/jpeg".into(), data: vec![0xff, 0xd8, 0xff] },
        ];
        let m = encode_result_with_images(&pending(PendingKind::Mcp), "", false, &two).unwrap();
        let success = sub(sub(sub(&m[0], 2).unwrap(), 11).unwrap(), 1).unwrap();
        let n_images = Reader::new(success)
            .filter(|(f, v)| *f == 1 && matches!(v, PbValue::Len(b) if sub(b, 2).is_some()))
            .count();
        assert_eq!(n_images, 2);
        assert!(encode_result_with_images(&pending(PendingKind::Read { path: "/a".into() }), "", false, &two).is_none());
        // 读图出错(如文件不存在):照旧走文字错误分支,不看图。
        let e = encode_result_with_images(&pending(PendingKind::Read { path: "/a".into() }), "not found", true, &two[..1]).unwrap();
        assert!(sub(sub(sub(&e[0], 2).unwrap(), 7).unwrap(), 2).is_some());
    }

    fn dummy_run(ids: &[&str]) -> (HeldRun, tokio::sync::mpsc::Receiver<Result<bytes::Bytes, std::io::Error>>) {
        let (tx, rx) = tokio::sync::mpsc::channel(4);
        let run = HeldRun::new(
            "conv".into(),
            Box::pin(futures::stream::pending()),
            FrameDecoder::new(),
            tx,
            None,
            ids.iter()
                .enumerate()
                .map(|(i, id)| PendingExec { tool_use_id: (*id).into(), id: i as u64 + 1, exec_id: format!("e{i}"), kind: PendingKind::Mcp })
                .collect(),
        );
        (run, rx)
    }

    #[tokio::test]
    async fn 只按完全相同的id集合取出且取出即摘掉() {
        let reg = HeldRuns::default();
        let (run, _rx) = dummy_run(&["a", "b"]);
        reg.insert("acc", run);
        assert!(reg.take("acc", &["a"]).is_none(), "少一个结果不续");
        assert!(reg.take("acc", &["a", "b", "c"]).is_none(), "多一个结果不续");
        assert!(reg.take("other", &["a", "b"]).is_none(), "别的号取不到");
        assert_eq!(reg.len(), 1, "对不上时表不动");
        let got = reg.take("acc", &["b", "a"]).expect("顺序无关");
        assert_eq!(got.pending.len(), 2);
        assert_eq!(reg.len(), 0, "取出即摘掉");
        assert!(reg.take("acc", &["a", "b"]).is_none(), "不能取两次");
    }

    /// 挂起流所在连接已判卡死:取不到(走冷启动重铺),且这条挂起流被摘掉、请求体关闭;
    /// 连接还活着的照常取出。
    #[tokio::test]
    async fn 所在连接已判卡死的挂起流取不到且被放掉() {
        let reg = HeldRuns::default();
        let dead = crate::ConnLive::detached("acc");
        let (run, mut rx) = dummy_run(&["a"]);
        reg.insert("acc", run.with_conn(Some(dead.clone())));
        let alive = crate::ConnLive::detached("acc");
        let (run2, _rx2) = dummy_run(&["b"]);
        reg.insert("acc", run2.with_conn(Some(alive.clone())));
        assert!(dead.kill());
        assert!(reg.take("acc", &["a"]).is_none(), "死连接上的挂起流不续跑");
        assert_eq!(reg.len(), 1, "被摘掉了,不留到闲置超时");
        assert!(rx.recv().await.is_none(), "放掉即关闭请求体");
        let got = reg.take("acc", &["b"]).expect("活连接照常续跑");
        assert!(got.conn.as_ref().is_some_and(|c| std::sync::Arc::ptr_eq(c, &alive)), "续跑带着挂起时那一代连接");

        // 底层已关(只 retire、不广播,如 PING 超时)的连接同样不续跑;purge 主动放掉。
        let closed = crate::ConnLive::detached("acc");
        let (run3, mut rx3) = dummy_run(&["c"]);
        reg.insert("acc", run3.with_conn(Some(closed.clone())));
        let (run4, _rx4) = dummy_run(&["d"]);
        reg.insert("acc", run4.with_conn(Some(alive.clone())));
        assert!(closed.retire());
        assert_eq!(reg.purge_retired(), 1, "只放掉已丢弃连接上的");
        assert!(rx3.recv().await.is_none());
        assert_eq!(reg.len(), 1, "活连接上的留着");
        assert!(reg.take("acc", &["d"]).is_some());
    }

    #[tokio::test]
    async fn 每号超额回收最旧的且按凭证可摘() {
        let reg = HeldRuns::default();
        let mut tokens = Vec::new();
        let mut rxs = Vec::new();
        for i in 0..(MAX_PER_ACCOUNT + 2) {
            let id = format!("t{i}");
            let (run, rx) = dummy_run(&[id.as_str()]);
            rxs.push(rx);
            tokens.push(reg.insert("acc", run));
        }
        assert_eq!(reg.len(), MAX_PER_ACCOUNT);
        assert!(reg.take("acc", &["t0"]).is_none(), "最旧的已被回收");
        assert!(reg.remove("acc", *tokens.last().unwrap()));
        assert_eq!(reg.len(), MAX_PER_ACCOUNT - 1);
        assert_eq!(reg.clear(), MAX_PER_ACCOUNT - 1);
    }

    #[tokio::test]
    async fn 回收挂起的流会停掉心跳并关闭请求体() {
        let (tx, mut rx) = tokio::sync::mpsc::channel(4);
        let reg = HeldRuns::default();
        let run = HeldRun::new(
            "conv".into(),
            Box::pin(futures::stream::pending()),
            FrameDecoder::new(),
            tx,
            None,
            vec![PendingExec { tool_use_id: "a".into(), id: 1, exec_id: "e".into(), kind: PendingKind::Mcp }],
        );
        reg.insert("acc", run);
        assert_eq!(reg.clear(), 1);
        assert!(rx.recv().await.is_none(), "发送端随挂起的流一起 drop,请求体关闭");
    }
}
