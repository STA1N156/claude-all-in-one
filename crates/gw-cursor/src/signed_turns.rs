//! 带签名思考的 assistant 原 blob 复用表(用户口中的「cch 回传」)。
//!
//! ## 为什么
//!
//! 自造会话状态([`crate::blobhist`])按客户端历史重建 assistant 消息时只放正文:
//! Cursor 流式下发的思考帧(`1.4`)没有签名,客户端带回来的思考我们没法交给上游。
//! 于是每次新开 Run(用户发新一轮、挂流续跑接不上)之前**所有**轮次的思考都丢了,
//! 模型明显变笨;官方客户端直连 Anthropic 时历史思考是一直带着的。
//!
//! 签名其实在我们手里:每一步结束,服务端经 KV `set_blob` 推来该步的 assistant 消息 blob,
//! 里面有带 Anthropic 真签名的思考(`content[].reasoning.signature` 与
//! `providerOptions.cursor.anthropicNativeContent`)。2026-11-10 02:47 实测
//! (`probe_wire_v2 sigcheck`,opus-5-5,同号):自造历史里放这份**原样** blob,服务端把
//! 签名思考转给 Anthropic,账单上下文正好多出上一轮思考的 token(431/456 对 436/459);
//! 签名改坏 8 个字符 → 上游 400。
//!
//! 所以采集这些 blob,重建历史时能对上就原样复用(贪心:对上几轮算几轮,对不上的照旧只放正文)。
//!
//! ## 键与隔离
//!
//! - 键 = 稳定会话 ID + 「客户端看得到的部分」:正文(各段去首尾空白后换行拼接)+ 工具调用
//!   id 与工具名(按客户端看到的形态:id 见 [`crate::chat::client_tool_id`],工具名去掉 MCP
//!   全名前缀)。参数不进键:两边 JSON 键序可能不同,id 本身已是 Cursor 生成的唯一值。带上会话 ID:不同会话里一模一样的
//!   短回复(「好的」)不会互相串思考。
//! - 同一会话里正文与工具 id 完全相同的两条不同回复(典型:两次都只回「好的」)键相同,
//!   后采集的会覆盖先采集的,重建时两处都会挂上后一次的思考。这种键记为**有歧义**、不复用
//!   (服务端把同一份 blob 再推一遍不算)。损失的只是极少数一模一样的短回复。
//! - 只在**同号、同模型**时复用:思考块里带 `modelName`,签名与模型绑定;换号能否通用未实测。
//!   对不上的按原因计数,供决定要不要做换号实验。
//! - 被上游拒过的会话:该会话此前采集的条目**全部删除**(见 [`purge_session`]),
//!   之后新采集的照常收、照常复用。上游不告诉是哪一块签名坏了,只能整批放弃;
//!   删掉之后不会一直带着一个坏签名反复失败。
//!
//! ## 收哪些 blob:按「客户端看到的一条回复」成组
//!
//! 客户端看到的一条 assistant 回复,在服务端可能是**连续几步**(2026-11-11 `probe_sigcap`
//! 在 139 上用生产号实测 KV 转储,opus-5-5,CLI 形态):
//!
//! 1. 模型想好、写一句话、先调 `GetDynamicTools` 查客户端工具的参数说明 —— **签名思考与正文
//!    都在这一步**的 assistant blob 里;
//! 2. 服务端自己回查说明的结果(role = tool,工具名 `GetDynamicTools`);
//! 3. 模型再调 `CallDynamicTool` 真正执行客户端工具 —— 这一步通常**没有思考、没有正文**。
//!
//! 客户端收到的是合并后的一条:第 1 步的思考与正文 + 第 3 步的 tool_use id。2026-11-11 前只认
//! 「工具全是 `CallDynamicTool`」的单个 blob:第 1 步因为调的是 `GetDynamicTools` 被丢,第 3 步
//! 没签名也不收,于是「思考 + 调客户端工具」的回复**一条都收不到**(重启后新开的会话里 623 个
//! 这样的步骤只复用上 78 个,复用上的基本都是纯文字收尾)。
//!
//! 现在按运行(每个冷启动 Run 唯一的 ID,续跑段沿用挂起时那段的,见 [`Scope::run`])把这几步攒成一组:查说明的步骤与它的结果
//! 先挂着,等到收尾的那一步(正文 / `CallDynamicTool`)一起入表,指纹按客户端看到的形态算
//! (各步正文 + 收尾那步的工具 id)。复用时把这一组 blob 按原顺序放回历史,上游看到的就是
//! 当初那几步原样。组里任一步带签名就收;收尾那步调的工具必须都查过说明,否则不拼(防止
//! 别的运行的残留步骤串进来)。服务端把同一个 blob 再推一遍按无操作处理。
//!
//! 不收:服务端自带工具(读文件/终端等)的步骤 —— 它们在客户端那边被翻成了别的工具,随后的
//! 工具结果是按客户端工具写的,原样复用会让调用与结果对不上;遇到这种步骤,挂着的组作废。
//!
//! ## 寿命
//!
//! 过期 [`TTL`](签名本身不过期;过期只为回收内存)。另有总字节兜底 [`MAX_BYTES`],
//! 正常碰不到,只防出 bug 时失控;超了先丢最旧的。进程重启即清空:那一轮丢思考,
//! 自造历史的字节随之变化,缓存从该处起重写一次(与重启丢挂起的流同一量级)。

use std::collections::HashMap;
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant};

use serde_json::Value;
use sha2::{Digest, Sha256};

/// 条目过期时间。
pub(crate) const TTL: Duration = Duration::from_secs(12 * 3600);
/// 总字节兜底上限(只防失控)。
pub(crate) const MAX_BYTES: usize = 2 << 30;
/// 每插入这么多条顺手扫一遍过期条目。
const SWEEP_EVERY: u64 = 512;

/// 客户端工具在 Cursor 侧的中转工具名(与 blobhist 同一个实物名)。
const DYNAMIC_TOOL: &str = "CallDynamicTool";
/// CLI 形态下模型调客户端工具之前查参数说明用的中转工具名(服务端自己回结果)。
const LOOKUP_TOOL: &str = "GetDynamicTools";
/// 挂着的「查说明」组多久没等到收尾就作废(一步通常几秒;挂流续跑等客户端最长几分钟)。
const PENDING_TTL: Duration = Duration::from_secs(15 * 60);
/// 一组最多攒几个 blob(防异常累积)。
const PENDING_MAX_BLOBS: usize = 16;
/// 同时挂着的组最多几个(超了先丢最旧的;正常远碰不到:组只活在一步查说明到收尾之间)。
const PENDING_MAX: usize = 2048;
/// 每新开这么多个组顺手扫一遍过期的(别等条目表的 SWEEP_EVERY:不出签名的模型只开组不入表)。
const PENDING_SWEEP_EVERY: u64 = 256;

/// 采集/查找的作用域:哪个会话、哪个号、哪个模型(Anthropic 侧模型名)。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Scope {
    pub session: String,
    pub account: String,
    pub model: String,
    /// 本次 Run 的唯一 ID(冷启动时生成;挂起的流带着整个作用域,续跑段原样沿用):只用来把
    /// 同一个 Run 里「查说明 → 收尾」的几步攒成一组。子代理与主对话共用稳定会话 ID、同一会话的
    /// 下一轮与并发重试共用 Cursor 会话 ID,按它们攒都会把别的 Run 的步骤拼进来。不参与表键。
    pub run: String,
}

struct Entry {
    /// 按原顺序的一组服务端 blob(单步回复只有一个)。
    blobs: Vec<Arc<Vec<u8>>>,
    /// 采集时的会话(按会话清除时要用;键里的会话是哈希过的)。
    session: String,
    account: String,
    model: String,
    /// 客户端看到的工具调用 id → blob 里的原始 id(两者不同时才有)。
    raw_ids: Vec<(String, String)>,
    /// 思考原文(计费按它补上下文)。
    thinking: Arc<str>,
    /// 同一个键被**不同内容**覆盖过 → 有歧义,不复用。
    ambiguous: bool,
    at: Instant,
}

impl Entry {
    fn bytes(&self) -> usize {
        self.blobs.iter().map(|b| b.len()).sum()
    }
}

/// 同一运行里还没等到收尾的「查说明」步骤。
struct Pending {
    session: String,
    blobs: Vec<Arc<Vec<u8>>>,
    texts: Vec<String>,
    thinking: Vec<String>,
    signed: bool,
    /// 查过说明的工具名(收尾那步调的工具必须都在里面)。
    looked_up: Vec<String>,
    /// 还没等到结果的查说明调用 id。
    open_ids: Vec<String>,
    at: Instant,
}

#[derive(Default)]
struct Table {
    map: HashMap<[u8; 32], Entry>,
    bytes: usize,
    inserts: u64,
    /// 运行键(见 [`run_key`])→ 挂着的查说明步骤。
    pending: HashMap<String, Pending>,
    pending_opened: u64,
}

static TABLE: LazyLock<Mutex<Table>> = LazyLock::new(|| Mutex::new(Table::default()));

fn table() -> std::sync::MutexGuard<'static, Table> {
    TABLE.lock().unwrap_or_else(|p| p.into_inner())
}

/// 查找结果。
#[derive(Debug, Clone)]
pub(crate) enum Lookup {
    Hit {
        /// 按原顺序放回历史的一组 blob。
        blobs: Vec<Arc<Vec<u8>>>,
        raw_ids: Vec<(String, String)>,
        thinking: Arc<str>,
    },
    /// 有原 blob,但签发它的是别的号。
    OtherAccount,
    /// 有原 blob,但签发它的是别的模型。
    OtherModel,
    /// 同一会话里有不止一条正文与工具 id 都相同的回复,分不清是哪一条的思考。
    Ambiguous,
    Miss,
}

/// 服务端推来一个 blob:能凑成「带签名思考的一条回复」就收下。返回这次是否有条目入表。
pub(crate) fn capture(scope: &Scope, data: &[u8]) -> bool {
    capture_at(scope, data, Instant::now())
}

fn run_key(scope: &Scope) -> String {
    format!("{}\x1f{}\x1f{}\x1f{}", scope.session, scope.account, scope.model, scope.run)
}

fn capture_at(scope: &Scope, data: &[u8], now: Instant) -> bool {
    let rk = run_key(scope);
    // 有挂着的组时每个 assistant 节都要看(没签名的纯文字收尾要提交、自带工具步骤要作废);
    // 没有时只有带签名或涉及中转工具的节才可能有用。解析放在锁外。
    let has_pending = table().pending.contains_key(&rk);
    match parse::classify(data, has_pending) {
        parse::Blob::Irrelevant => false,
        parse::Blob::Breaker => {
            table().pending.remove(&rk);
            false
        }
        parse::Blob::LookupResult(ids) => {
            let mut t = table();
            if let Some(p) = t.pending.get_mut(&rk) {
                if p.blobs.iter().any(|b| b.as_slice() == data) {
                    // 服务端把同一份结果再推一遍:无操作。
                } else if ids.iter().all(|i| p.open_ids.contains(i)) && p.blobs.len() < PENDING_MAX_BLOBS {
                    p.open_ids.retain(|i| !ids.contains(i));
                    p.blobs.push(Arc::new(data.to_vec()));
                    p.at = now;
                } else {
                    t.pending.remove(&rk);
                }
            }
            false
        }
        parse::Blob::Step(step) => {
            let mut t = table();
            // 服务端把组里已有的一步再推一遍:无操作(否则同一个调用 id 在组里出现两次,复用时上游 400)。
            if t.pending.get(&rk).is_some_and(|p| p.blobs.iter().any(|b| b.as_slice() == data)) {
                return false;
            }
            // 只接得上「没过期、查说明的结果都到齐了」的组。
            let prev = t
                .pending
                .remove(&rk)
                .filter(|p| now.duration_since(p.at) <= PENDING_TTL && p.open_ids.is_empty());
            match step.kind {
                parse::StepKind::Lookup { ids, tools } => {
                    let mut p = prev.filter(|p| p.blobs.len() < PENDING_MAX_BLOBS).unwrap_or_else(|| Pending {
                        session: scope.session.clone(),
                        blobs: Vec::new(),
                        texts: Vec::new(),
                        thinking: Vec::new(),
                        signed: false,
                        looked_up: Vec::new(),
                        open_ids: Vec::new(),
                        at: now,
                    });
                    p.blobs.push(Arc::new(data.to_vec()));
                    p.texts.extend(step.texts);
                    p.thinking.extend(step.thinking);
                    p.signed |= step.signed;
                    p.looked_up.extend(tools);
                    p.open_ids = ids;
                    p.at = now;
                    open_pending(&mut t, rk, p, now);
                    false
                }
                parse::StepKind::Final { ids, tools, raw_ids } => {
                    // 收尾那步调的工具都查过说明才拼(别的运行残留的查说明步骤不会串进来)。
                    let prev = prev.filter(|p| {
                        tools.iter().all(|n| p.looked_up.iter().any(|l| l == n || l == parse::ANY_TOOL))
                    });
                    let (mut blobs, mut texts, mut thinking, mut signed) = match prev {
                        Some(p) => (p.blobs, p.texts, p.thinking, p.signed),
                        None => (Vec::new(), Vec::new(), Vec::new(), false),
                    };
                    blobs.push(Arc::new(data.to_vec()));
                    texts.extend(step.texts);
                    thinking.extend(step.thinking);
                    signed |= step.signed;
                    if !signed {
                        return false;
                    }
                    let texts: Vec<&str> = texts.iter().map(String::as_str).collect();
                    let Some(fp) = fingerprint(&texts, &ids) else {
                        return false;
                    };
                    insert(&mut t, scope, &fp, blobs, raw_ids, thinking.join("\n"), now);
                    true
                }
            }
        }
    }
}

/// 挂上一个组:到点扫过期的,超过上限先丢最旧的。
fn open_pending(t: &mut Table, rk: String, p: Pending, now: Instant) {
    let fresh = !t.pending.contains_key(&rk);
    t.pending.insert(rk, p);
    if !fresh {
        return;
    }
    t.pending_opened += 1;
    if t.pending_opened % PENDING_SWEEP_EVERY == 0 {
        t.pending.retain(|_, p| now.duration_since(p.at) <= PENDING_TTL);
    }
    while t.pending.len() > PENDING_MAX {
        let Some(k) = t.pending.iter().min_by_key(|(_, p)| p.at).map(|(k, _)| k.clone()) else {
            break;
        };
        t.pending.remove(&k);
    }
}

fn insert(
    t: &mut Table,
    scope: &Scope,
    fp: &str,
    blobs: Vec<Arc<Vec<u8>>>,
    raw_ids: Vec<(String, String)>,
    thinking: String,
    now: Instant,
) {
    let key = key(&scope.session, fp);
    let mut entry = Entry {
        blobs,
        session: scope.session.clone(),
        account: scope.account.clone(),
        model: scope.model.clone(),
        raw_ids,
        thinking: thinking.into(),
        ambiguous: false,
        at: now,
    };
    if let Some(old) = t.map.get(&key) {
        // 收尾那步是同一个 blob = 服务端把同一步再推了一遍(此时组的前几步已不在挂着的表里,
        // 新条目只剩收尾这一个):不算歧义,保留已有的完整组。内容不同(别的一条回复)才算歧义。
        if old.blobs.last() == entry.blobs.last() {
            if old.blobs.len() >= entry.blobs.len() {
                return;
            }
        } else {
            entry.ambiguous = true;
        }
        entry.ambiguous |= old.ambiguous;
    }
    t.bytes += entry.bytes();
    if let Some(old) = t.map.insert(key, entry) {
        t.bytes -= old.bytes();
    }
    t.inserts += 1;
    if t.inserts % SWEEP_EVERY == 0 {
        sweep(t, now);
    }
    while t.bytes > MAX_BYTES {
        if !evict_oldest(t) {
            break;
        }
    }
}

/// 按客户端历史里一条 assistant 消息的 content 找原 blob。
pub(crate) fn lookup(scope: &Scope, client_content: &Value) -> Lookup {
    lookup_at(scope, client_content, Instant::now())
}

fn lookup_at(scope: &Scope, client_content: &Value, now: Instant) -> Lookup {
    let Some(fp) = client_fingerprint(client_content) else {
        return Lookup::Miss;
    };
    let key = key(&scope.session, &fp);
    let mut t = table();
    let Some(e) = t.map.get(&key) else {
        return Lookup::Miss;
    };
    if now.duration_since(e.at) > TTL {
        let len = e.bytes();
        t.map.remove(&key);
        t.bytes -= len;
        return Lookup::Miss;
    }
    if e.ambiguous {
        return Lookup::Ambiguous;
    }
    if e.account != scope.account {
        return Lookup::OtherAccount;
    }
    if e.model != scope.model {
        return Lookup::OtherModel;
    }
    Lookup::Hit {
        blobs: e.blobs.clone(),
        raw_ids: e.raw_ids.clone(),
        thinking: e.thinking.clone(),
    }
}

/// 本会话复用的签名被上游拒绝:删掉该会话此前采集的全部条目(连同挂着的组),返回删了几条。
/// 之后新采集的照常收、照常复用。整表扫一遍:只在被拒时发生,不在热路径上。
pub(crate) fn purge_session(session: &str) -> usize {
    let mut t = table();
    let before = t.map.len();
    let mut freed = 0usize;
    t.map.retain(|_, e| {
        let keep = e.session != session;
        if !keep {
            freed += e.bytes();
        }
        keep
    });
    t.bytes -= freed;
    t.pending.retain(|_, p| p.session != session);
    before - t.map.len()
}

/// 当前条目数与总字节(观测用)。
pub(crate) fn stats() -> (usize, usize) {
    let t = table();
    (t.map.len(), t.bytes)
}

fn sweep(t: &mut Table, now: Instant) {
    let before = t.map.len();
    let mut freed = 0usize;
    t.map.retain(|_, e| {
        let keep = now.duration_since(e.at) <= TTL;
        if !keep {
            freed += e.bytes();
        }
        keep
    });
    t.bytes -= freed;
    t.pending.retain(|_, p| now.duration_since(p.at) <= PENDING_TTL);
    if t.map.len() != before {
        tracing::debug!(dropped = before - t.map.len(), "signed_turns:回收过期条目");
    }
}

fn evict_oldest(t: &mut Table) -> bool {
    let Some(k) = t.map.iter().min_by_key(|(_, e)| e.at).map(|(k, _)| *k) else {
        return false;
    };
    if let Some(e) = t.map.remove(&k) {
        t.bytes -= e.bytes();
    }
    true
}

fn key(session: &str, fingerprint: &str) -> [u8; 32] {
    let mut h = Sha256::new();
    h.update(session.as_bytes());
    h.update([0x1e]);
    h.update(fingerprint.as_bytes());
    h.finalize().into()
}

/// 指纹:正文 + 工具调用 id(客户端形态)。两边必须用同一个函数拼。
fn fingerprint(texts: &[&str], ids: &[String]) -> Option<String> {
    let text = texts
        .iter()
        .map(|t| t.trim())
        .filter(|t| !t.is_empty())
        .collect::<Vec<_>>()
        .join("\n");
    if text.is_empty() && ids.is_empty() {
        return None;
    }
    Some(format!("T\x1f{text}\x1eI\x1f{}", ids.join("\x1f")))
}

/// 客户端历史里一条 assistant 消息的 content(Anthropic 形态)→ 指纹。思考块不参与。
fn client_fingerprint(content: &Value) -> Option<String> {
    let mut texts: Vec<&str> = Vec::new();
    let mut ids: Vec<String> = Vec::new();
    match content {
        Value::String(s) => texts.push(s),
        Value::Array(blocks) => {
            for b in blocks {
                match b.get("type").and_then(Value::as_str).unwrap_or("") {
                    "text" => {
                        if let Some(t) = b.get("text").and_then(Value::as_str) {
                            texts.push(t);
                        }
                    }
                    "tool_use" => ids.push(tool_key(
                        b.get("id").and_then(Value::as_str)?,
                        b.get("name").and_then(Value::as_str).unwrap_or(""),
                    )),
                    _ => {}
                }
            }
        }
        _ => return None,
    }
    fingerprint(&texts, &ids)
}

/// 工具调用进指纹的形态:客户端 id + 工具名(去掉 MCP 全名前缀,与回给客户端的裸名一致)。
fn tool_key(id: &str, name: &str) -> String {
    let name = name.strip_prefix(crate::chat::MCP_FULL_PREFIX).unwrap_or(name);
    format!("{id}\x1d{name}")
}

/// 客户端历史里一条 assistant 消息的指纹(不含会话);重建时用它找同一份历史里的重复回复。
pub(crate) fn client_key(content: &Value) -> Option<String> {
    client_fingerprint(content)
}

fn contains(hay: &[u8], needle: &[u8]) -> bool {
    hay.windows(needle.len()).any(|w| w == needle)
}

mod parse;

#[cfg(test)]
mod tests;
