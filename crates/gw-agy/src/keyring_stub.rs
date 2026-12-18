//! 内存级无头 D-Bus Secret Service(`org.freedesktop.secrets`)桩服务。
//!
//! ## 设计背景
//!
//! Linux 下的官方 `agy` 二进制使用 `zalando/go-keyring`(`godbus/dbus`)读写系统钥匙串:
//! - 服务名(`service`)固定为 `"gemini"`,用户名(`username`)固定为 `"antigravity"`;
//! - 载荷为 `StoredToken` JSON(`token.{access_token, refresh_token, token_type, expiry}`,
//!   `auth_method: "consumer"`, `id_token_email`, `writer_id`)。
//!
//! 在无桌面容器与多账号并发场景下,不能共用全局 `gnome-keyring-daemon`:
//! 1. 多个账号会争抢同一个 `(service="gemini", username="antigravity")` 槽位互相覆盖;
//! 2. 容器无需额外安装 `dbus-daemon` / `gnome-keyring`。
//!
//! 因此我们为**每个账号**在独立 `0700` 运行目录下绑定专属 Unix Socket,
//! 通过环境变量 `DBUS_SESSION_BUS_ADDRESS=unix:path=<sock>` 注入给该账号的 `agy acp` 守护进程:
//! - 启动时播种账号的 `refresh_token`(及已有 `access_token`);
//! - 当 `agy` 内部经美区代理完成 OAuth 刷新并调用 `CreateItem` 回写时,实时捕获新凭据并推入更新队列,
//!   由 `Provider::poll_token_updates()` 交还给 worker 落库 SQLite。

use std::collections::BTreeMap;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::watch;

/// 钥匙串 socket / 令牌文件路径的当前归属代号(2026-11-16)。
///
/// 令牌续期轮换守护进程时,新旧两个桩共用同一账号目录下的同一 socket 与令牌文件路径;
/// 新桩先建好文件、旧桩随后才被释放。旧桩若在 Drop 里无条件删文件,删掉的是新进程正在用的
/// 那份,新 agy 几分钟后再读令牌就报 `Authentication required`(线上连续误禁 3 个号)。
/// 所以每个路径只认最后一次 `start` 的桩,Drop 时只删仍归自己的路径。
static PATH_OWNERS: std::sync::LazyLock<Mutex<std::collections::HashMap<PathBuf, u64>>> =
    std::sync::LazyLock::new(|| Mutex::new(std::collections::HashMap::new()));
static NEXT_STUB_GEN: AtomicU64 = AtomicU64::new(1);

/// 路径归属仍是 `generation` 时撤销登记并删除文件;已被新桩接管则什么都不做。
fn release_if_owned(path: &Path, generation: u64) {
    let mut owners = PATH_OWNERS.lock();
    if owners.get(path) == Some(&generation) {
        owners.remove(path);
        let _ = std::fs::remove_file(path);
    }
}

const COLLECTION_PATH: &str = "/org/freedesktop/secrets/collection/login";
const ITEM_PATH: &str = "/org/freedesktop/secrets/collection/login/i1";
const SESSION_PATH: &str = "/org/freedesktop/secrets/session/s1";

/// `agy` 写入钥匙串的内部 JSON 结构(`StoredToken`)。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct KeyringStoredToken {
    pub token: KeyringOAuthToken,
    #[serde(default = "default_auth_method")]
    pub auth_method: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub id_token_email: String,
    #[serde(default = "default_writer_id")]
    pub writer_id: String,
    /// 1.5.30+ 个人登录(新客户端)令牌的标记。agy-wire 据此给带 antigravity UA 的请求加
    /// `X-Aicode-Account-Track: <auth_method>`(官方 1.5.30 对 unified 令牌就这么发;不带则谷歌按旧
    /// consumer 号处理:档位读成 FREE、发对话 403)。旧登录令牌为 false,序列化时省略,文件与以前逐字节相同。
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub unified: bool,
}

fn default_auth_method() -> String {
    "consumer".to_string()
}

fn default_writer_id() -> String {
    "caio".to_string()
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct KeyringOAuthToken {
    #[serde(default)]
    pub access_token: String,
    #[serde(default = "default_token_type")]
    pub token_type: String,
    #[serde(default)]
    pub refresh_token: String,
    #[serde(default)]
    pub expiry: String,
    #[serde(default)]
    pub expires_in: i64,
}

fn default_token_type() -> String {
    "Bearer".to_string()
}

/// 捕获到的一次 `agy` 钥匙串回写增量(不含敏感原文日志,供落库使用)。
#[derive(Debug, Clone)]
pub struct TokenWriteback {
    pub account_id: String,
    pub access_token: String,
    pub refresh_token: String,
    /// 归一为 RFC3339 或 Unix 秒字符串(与 caio `expires_at` 口径对齐)。
    pub expires_at: Option<String>,
    pub email: Option<String>,
    /// RT 归属客户端提示(`extra.agy_oauth_client`,见 `acp::cli_hint_value`);只有网关刷新出新令牌时才带。
    pub oauth_client_hint: Option<String>,
    /// 官方刷新器刷出的 access_token 指纹(`extra.agy_cli_at_fp`):新客户端号只信网关自己刷出的令牌。
    pub cli_at_fp: Option<String>,
}

impl TokenWriteback {
    /// 转为 `Provider::poll_token_updates` 所需的增量表。
    pub fn into_extra_delta(self) -> BTreeMap<String, serde_json::Value> {
        let mut m = BTreeMap::new();
        if !self.access_token.is_empty() {
            m.insert(
                "access_token".to_string(),
                serde_json::Value::String(self.access_token),
            );
        }
        if !self.refresh_token.is_empty() {
            m.insert(
                "refresh_token".to_string(),
                serde_json::Value::String(self.refresh_token),
            );
        }
        if let Some(exp) = self.expires_at.filter(|s| !s.is_empty()) {
            m.insert("expires_at".to_string(), serde_json::Value::String(exp));
        }
        if let Some(email) = self.email.filter(|s| !s.is_empty()) {
            m.insert("email".to_string(), serde_json::Value::String(email));
        }
        if let Some(hint) = self.oauth_client_hint.filter(|s| !s.is_empty()) {
            m.insert("agy_oauth_client".to_string(), serde_json::Value::String(hint));
        }
        if let Some(fp) = self.cli_at_fp.filter(|s| !s.is_empty()) {
            m.insert("agy_cli_at_fp".to_string(), serde_json::Value::String(fp));
        }
        m
    }
}

/// 单账号专属的无头凭据托管句柄(同时覆盖宿主机 D-Bus Secret Service 与容器环境文件存储)。
///
/// ## 双栈兼容原因
/// - 裸金属 Linux 下,`agy` 通过 `DBUS_SESSION_BUS_ADDRESS=unix:path=<sock>` 访问 D-Bus Secret Service;
/// - Docker 容器内(`/.dockerenv` 存在时),`agy`(`composite_token_storage.go`)自动切为文件存储模式,
///   跳过 D-Bus 直接读写 `$HOME/.gemini/antigravity-cli/antigravity-oauth-token`。
///
/// 同时维护两处并在 Drop 时一并擦除,即可在裸机与容器内 100% 行为一致。
pub struct AccountKeyringStub {
    sock_path: PathBuf,
    standalone_file_path: Option<PathBuf>,
    secret_bytes: Arc<Mutex<Vec<u8>>>,
    shutdown_tx: watch::Sender<bool>,
    /// agy 降权运行的 `(uid, gid)`;`None` = 不降权(本机开发)。
    owner: Option<(u32, u32)>,
    /// 本桩的归属代号(见 [`PATH_OWNERS`])。
    generation: u64,
}

fn write_private_token_file(
    path: &Path,
    raw: &[u8],
    owner: Option<(u32, u32)>,
) -> anyhow::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
        let _ = std::fs::set_permissions(parent, std::fs::Permissions::from_mode(0o700));
        if let Some((u, g)) = owner {
            std::os::unix::fs::lchown(parent, Some(u), Some(g))?;
        }
    }
    let tmp = path.with_extension("tmp");
    std::fs::write(&tmp, raw)?;
    std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600))?;
    // agy 降权运行时(见 `crate::sandbox`)令牌文件必须归它,否则读不到也写不回
    if let Some((u, g)) = owner {
        std::os::unix::fs::lchown(&tmp, Some(u), Some(g))?;
    }
    std::fs::rename(&tmp, path)?;
    Ok(())
}

impl AccountKeyringStub {
    /// 在 `sock_path` 启动异步 D-Bus Secret Service 监听,并按需同步容器模式凭据文件。
    pub fn start(
        account_id: String,
        sock_path: PathBuf,
        standalone_file_path: Option<PathBuf>,
        initial_secret: &KeyringStoredToken,
        updates_sink: Arc<Mutex<Vec<TokenWriteback>>>,
        owner: Option<(u32, u32)>,
    ) -> anyhow::Result<Self> {
        if let Some(parent) = sock_path.parent() {
            std::fs::create_dir_all(parent)?;
            let _ = std::fs::set_permissions(parent, std::fs::Permissions::from_mode(0o700));
        }
        if sock_path.exists() {
            let _ = std::fs::remove_file(&sock_path);
        }
        let listener = UnixListener::bind(&sock_path)?;
        std::fs::set_permissions(&sock_path, std::fs::Permissions::from_mode(0o600))?;
        if let Some((u, g)) = owner {
            std::os::unix::fs::lchown(&sock_path, Some(u), Some(g))?;
        }

        let initial_bytes = serde_json::to_vec(initial_secret)?;
        if let Some(ref fpath) = standalone_file_path {
            write_private_token_file(fpath, &initial_bytes, owner)?;
        }
        let generation = NEXT_STUB_GEN.fetch_add(1, Ordering::Relaxed);
        {
            let mut owners = PATH_OWNERS.lock();
            owners.insert(sock_path.clone(), generation);
            if let Some(ref fpath) = standalone_file_path {
                owners.insert(fpath.clone(), generation);
            }
        }
        let secret_bytes = Arc::new(Mutex::new(initial_bytes));
        let (shutdown_tx, mut shutdown_rx) = watch::channel(false);

        let secret_ref = secret_bytes.clone();
        let file_watch_path = standalone_file_path.clone();
        let sink_for_loop = updates_sink.clone();
        let acct_for_loop = account_id;
        tokio::spawn(async move {
            let conn_seq = AtomicU64::new(0);
            let mut file_poll = tokio::time::interval(std::time::Duration::from_secs(3));
            file_poll.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            loop {
                tokio::select! {
                    biased;
                    _ = shutdown_rx.changed() => {
                        if *shutdown_rx.borrow() {
                            break;
                        }
                    }
                    _ = file_poll.tick(), if file_watch_path.is_some() => {
                        if let Some(ref fpath) = file_watch_path {
                            if let Ok(disk_bytes) = std::fs::read(fpath) {
                                if let Ok(parsed) = serde_json::from_slice::<KeyringStoredToken>(&disk_bytes) {
                                    if !parsed.token.access_token.is_empty() {
                                        let mut cur = secret_ref.lock();
                                        let changed = serde_json::from_slice::<KeyringStoredToken>(&cur)
                                            .map(|old| old.token.access_token != parsed.token.access_token)
                                            .unwrap_or(true);
                                        if changed {
                                            *cur = disk_bytes;
                                            drop(cur);
                                            sink_for_loop.lock().push(TokenWriteback {
                                                account_id: acct_for_loop.clone(),
                                                access_token: parsed.token.access_token,
                                                refresh_token: parsed.token.refresh_token,
                                                expires_at: (!parsed.token.expiry.is_empty()).then_some(parsed.token.expiry),
                                                email: (!parsed.id_token_email.is_empty()).then_some(parsed.id_token_email),
                                                oauth_client_hint: None,
                                                cli_at_fp: None,
                                            });
                                        }
                                    }
                                }
                            }
                        }
                    }
                    res = listener.accept() => {
                        match res {
                            Ok((stream, _)) => {
                                let id = conn_seq.fetch_add(1, Ordering::Relaxed) + 1;
                                let unique_name = format!(":1.{id}");
                                let sec = secret_ref.clone();
                                let sink = sink_for_loop.clone();
                                let acct = acct_for_loop.clone();
                                let mut conn_stop = shutdown_rx.clone();
                                tokio::spawn(async move {
                                    tokio::select! {
                                        _ = conn_stop.changed() => {}
                                        _ = handle_dbus_conn(stream, &unique_name, &acct, sec, sink) => {}
                                    }
                                });
                            }
                            Err(_) => break,
                        }
                    }
                }
            }
        });

        Ok(Self {
            sock_path,
            standalone_file_path,
            secret_bytes,
            shutdown_tx,
            owner,
            generation,
        })
    }

    /// agy 读令牌依赖的本地文件是否都还在(socket + 容器模式令牌文件)。
    /// agy 报「未认证」时用它区分「本地钥匙串丢了」与「刷新令牌真失效」。
    pub fn files_intact(&self) -> bool {
        self.sock_path.exists()
            && self
                .standalone_file_path
                .as_ref()
                .is_none_or(|p| p.exists())
    }

    pub fn sock_path(&self) -> &Path {
        &self.sock_path
    }

    pub fn dbus_address(&self) -> String {
        format!("unix:path={}", self.sock_path.display())
    }

    /// 读取当前最新 `KeyringStoredToken`(容器模式下优先核对文件存储回写)。
    pub fn current_token(&self) -> Option<KeyringStoredToken> {
        if let Some(ref fpath) = self.standalone_file_path {
            if let Ok(raw) = std::fs::read(fpath) {
                if let Ok(tok) = serde_json::from_slice::<KeyringStoredToken>(&raw) {
                    if !tok.token.refresh_token.is_empty() || !tok.token.access_token.is_empty() {
                        *self.secret_bytes.lock() = raw;
                        return Some(tok);
                    }
                }
            }
        }
        let guard = self.secret_bytes.lock();
        serde_json::from_slice(&guard).ok()
    }

    /// 覆盖内存与容器凭据文件中的种子凭据(权限 0600 原子替换)。
    pub fn replace_seed(&self, token: &KeyringStoredToken) -> anyhow::Result<()> {
        let raw = serde_json::to_vec(token)?;
        if let Some(ref fpath) = self.standalone_file_path {
            write_private_token_file(fpath, &raw, self.owner)?;
        }
        *self.secret_bytes.lock() = raw;
        Ok(())
    }
}

impl Drop for AccountKeyringStub {
    fn drop(&mut self) {
        let _ = self.shutdown_tx.send(true);
        release_if_owned(&self.sock_path, self.generation);
        if let Some(ref fpath) = self.standalone_file_path {
            release_if_owned(fpath, self.generation);
        }
    }
}

// ─────────────────────── D-Bus v1 二进制线缆编解码 ───────────────────────

#[derive(Clone, Copy, PartialEq, Eq)]
enum Endian {
    Little,
    Big,
}

impl Endian {
    fn read_u32(self, b: &[u8]) -> anyhow::Result<u32> {
        if b.len() < 4 {
            anyhow::bail!("dbus u32 越界");
        }
        let arr: [u8; 4] = b[..4].try_into()?;
        Ok(match self {
            Self::Little => u32::from_le_bytes(arr),
            Self::Big => u32::from_be_bytes(arr),
        })
    }
}

fn align_vec(buf: &mut Vec<u8>, n: usize) {
    let rem = buf.len() % n;
    if rem != 0 {
        buf.resize(buf.len() + (n - rem), 0);
    }
}

fn pack_u32_le(buf: &mut Vec<u8>, v: u32) {
    align_vec(buf, 4);
    buf.extend_from_slice(&v.to_le_bytes());
}

fn pack_str_le(buf: &mut Vec<u8>, s: &str) {
    let bytes = s.as_bytes();
    pack_u32_le(buf, bytes.len() as u32);
    buf.extend_from_slice(bytes);
    buf.push(0);
}

fn pack_sig(buf: &mut Vec<u8>, s: &str) {
    let bytes = s.as_bytes();
    buf.push(bytes.len() as u8);
    buf.extend_from_slice(bytes);
    buf.push(0);
}

fn pack_bytes_le(buf: &mut Vec<u8>, b: &[u8]) {
    pack_u32_le(buf, b.len() as u32);
    buf.extend_from_slice(b);
}

fn pack_objpath_array_le(buf: &mut Vec<u8>, paths: &[&str]) {
    align_vec(buf, 4);
    let len_pos = buf.len();
    buf.extend_from_slice(&[0, 0, 0, 0]);
    let start = buf.len();
    for p in paths {
        pack_str_le(buf, p);
    }
    let arr_bytes = (buf.len() - start) as u32;
    buf[len_pos..len_pos + 4].copy_from_slice(&arr_bytes.to_le_bytes());
}

fn pack_variant_str_le(buf: &mut Vec<u8>, s: &str) {
    pack_sig(buf, "s");
    pack_str_le(buf, s);
}

fn pack_variant_objpaths_le(buf: &mut Vec<u8>, paths: &[&str]) {
    pack_sig(buf, "ao");
    pack_objpath_array_le(buf, paths);
}

fn pack_variant_dict_ss_le(buf: &mut Vec<u8>, pairs: &[(&str, &str)]) {
    pack_sig(buf, "a{ss}");
    align_vec(buf, 4);
    let len_pos = buf.len();
    buf.extend_from_slice(&[0, 0, 0, 0]);
    align_vec(buf, 8);
    let start = buf.len();
    for (k, v) in pairs {
        align_vec(buf, 8);
        pack_str_le(buf, k);
        pack_str_le(buf, v);
    }
    let arr_bytes = (buf.len() - start) as u32;
    buf[len_pos..len_pos + 4].copy_from_slice(&arr_bytes.to_le_bytes());
}

fn build_method_return(
    reply_serial: u32,
    dest: &str,
    body_sig: &str,
    body: &[u8],
    server_serial: u32,
) -> Vec<u8> {
    let mut fields = Vec::with_capacity(64);

    // field 5 = REPLY_SERIAL (u)
    align_vec(&mut fields, 8);
    fields.push(5);
    pack_sig(&mut fields, "u");
    pack_u32_le(&mut fields, reply_serial);

    // field 6 = DESTINATION (s)
    if !dest.is_empty() {
        align_vec(&mut fields, 8);
        fields.push(6);
        pack_sig(&mut fields, "s");
        pack_str_le(&mut fields, dest);
    }

    // field 7 = SENDER (s)
    align_vec(&mut fields, 8);
    fields.push(7);
    pack_sig(&mut fields, "s");
    pack_str_le(&mut fields, "org.freedesktop.secrets");

    // field 8 = SIGNATURE (g)
    if !body_sig.is_empty() {
        align_vec(&mut fields, 8);
        fields.push(8);
        pack_sig(&mut fields, "g");
        pack_sig(&mut fields, body_sig);
    }

    let mut hdr = Vec::with_capacity(16 + fields.len() + 8 + body.len());
    hdr.push(b'l'); // Little-endian
    hdr.push(2); // METHOD_RETURN
    hdr.push(1); // NO_REPLY_EXPECTED
    hdr.push(1); // Protocol v1
    hdr.extend_from_slice(&(body.len() as u32).to_le_bytes());
    hdr.extend_from_slice(&server_serial.to_le_bytes());
    hdr.extend_from_slice(&(fields.len() as u32).to_le_bytes());
    hdr.extend_from_slice(&fields);
    align_vec(&mut hdr, 8);
    hdr.extend_from_slice(body);
    hdr
}

struct Unpacker<'a> {
    buf: &'a [u8],
    pos: usize,
    endian: Endian,
}

impl<'a> Unpacker<'a> {
    fn new(buf: &'a [u8], endian: Endian) -> Self {
        Self {
            buf,
            pos: 0,
            endian,
        }
    }

    fn align(&mut self, n: usize) -> anyhow::Result<()> {
        let rem = self.pos % n;
        if rem != 0 {
            self.pos = self.pos.saturating_add(n - rem);
        }
        if self.pos > self.buf.len() {
            anyhow::bail!("dbus align 越界");
        }
        Ok(())
    }

    fn u8(&mut self) -> anyhow::Result<u8> {
        let b = *self
            .buf
            .get(self.pos)
            .ok_or_else(|| anyhow::anyhow!("dbus u8 越界"))?;
        self.pos += 1;
        Ok(b)
    }

    fn u32(&mut self) -> anyhow::Result<u32> {
        self.align(4)?;
        let v = self.endian.read_u32(&self.buf[self.pos..])?;
        self.pos += 4;
        Ok(v)
    }

    fn string(&mut self) -> anyhow::Result<String> {
        let len = self.u32()? as usize;
        let end = self
            .pos
            .checked_add(len)
            .and_then(|e| e.checked_add(1))
            .ok_or_else(|| anyhow::anyhow!("dbus string 长度溢出"))?;
        if end > self.buf.len() {
            anyhow::bail!("dbus string 越界");
        }
        let s = String::from_utf8_lossy(&self.buf[self.pos..self.pos + len]).into_owned();
        self.pos = end;
        Ok(s)
    }

    fn sig(&mut self) -> anyhow::Result<String> {
        let len = self.u8()? as usize;
        let end = self
            .pos
            .checked_add(len)
            .and_then(|e| e.checked_add(1))
            .ok_or_else(|| anyhow::anyhow!("dbus sig 长度溢出"))?;
        if end > self.buf.len() {
            anyhow::bail!("dbus sig 越界");
        }
        let s = String::from_utf8_lossy(&self.buf[self.pos..self.pos + len]).into_owned();
        self.pos = end;
        Ok(s)
    }

    fn bytes_ay(&mut self) -> anyhow::Result<Vec<u8>> {
        let len = self.u32()? as usize;
        let end = self
            .pos
            .checked_add(len)
            .ok_or_else(|| anyhow::anyhow!("dbus ay 长度溢出"))?;
        if end > self.buf.len() {
            anyhow::bail!("dbus ay 越界");
        }
        let v = self.buf[self.pos..end].to_vec();
        self.pos = end;
        Ok(v)
    }

    fn skip_value(&mut self, sig: &str) -> anyhow::Result<()> {
        let bytes = sig.as_bytes();
        let mut i = 0;
        while i < bytes.len() {
            match bytes[i] {
                b'y' => {
                    self.pos = self
                        .pos
                        .checked_add(1)
                        .ok_or_else(|| anyhow::anyhow!("y 溢出"))?;
                    i += 1;
                }
                b'b' | b'i' | b'u' | b'h' => {
                    self.align(4)?;
                    self.pos += 4;
                    i += 1;
                }
                b'n' | b'q' => {
                    self.align(2)?;
                    self.pos += 2;
                    i += 1;
                }
                b'x' | b't' | b'd' => {
                    self.align(8)?;
                    self.pos += 8;
                    i += 1;
                }
                b's' | b'o' => {
                    let _ = self.string()?;
                    i += 1;
                }
                b'g' => {
                    let _ = self.sig()?;
                    i += 1;
                }
                b'v' => {
                    let vs = self.sig()?;
                    self.skip_value(&vs)?;
                    i += 1;
                }
                b'a' => {
                    let elem = next_complete_type(sig, i + 1)?;
                    let arr_len = self.u32()? as usize;
                    if elem.starts_with('{')
                        || elem.starts_with('(')
                        || matches!(elem.as_str(), "x" | "t" | "d")
                    {
                        self.align(8)?;
                    }
                    let end = self
                        .pos
                        .checked_add(arr_len)
                        .ok_or_else(|| anyhow::anyhow!("array 溢出"))?;
                    if end > self.buf.len() {
                        anyhow::bail!("array 越界");
                    }
                    if elem == "y" {
                        self.pos = end;
                    } else {
                        while self.pos < end {
                            self.skip_value(&elem)?;
                        }
                    }
                    i += 1 + elem.len();
                }
                b'{' => {
                    let close_rel = sig[i..]
                        .find('}')
                        .ok_or_else(|| anyhow::anyhow!("dict 缺闭合括号"))?;
                    let inner = &sig[i + 1..i + close_rel];
                    self.align(8)?;
                    let kt = next_complete_type(inner, 0)?;
                    let vt = next_complete_type(inner, kt.len())?;
                    self.skip_value(&kt)?;
                    self.skip_value(&vt)?;
                    i += close_rel + 1;
                }
                b'(' => {
                    let full = next_complete_type(sig, i)?;
                    let inner = &full[1..full.len() - 1];
                    self.align(8)?;
                    let mut k = 0;
                    while k < inner.len() {
                        let t = next_complete_type(inner, k)?;
                        self.skip_value(&t)?;
                        k += t.len();
                    }
                    i += full.len();
                }
                other => anyhow::bail!("不支持的 dbus 签名字符: {}", other as char),
            }
            if self.pos > self.buf.len() {
                anyhow::bail!("dbus skip 越界");
            }
        }
        Ok(())
    }
}

fn next_complete_type(sig: &str, idx: usize) -> anyhow::Result<String> {
    let bytes = sig.as_bytes();
    let c = *bytes
        .get(idx)
        .ok_or_else(|| anyhow::anyhow!("dbus 类型签名截断"))?;
    if c == b'a' {
        let sub = next_complete_type(sig, idx + 1)?;
        return Ok(format!("a{sub}"));
    }
    if c == b'(' || c == b'{' {
        let close = if c == b'(' { b')' } else { b'}' };
        let mut depth = 0usize;
        for (off, &ch) in bytes[idx..].iter().enumerate() {
            if ch == c {
                depth += 1;
            } else if ch == close {
                depth -= 1;
                if depth == 0 {
                    return Ok(sig[idx..=idx + off].to_string());
                }
            }
        }
        anyhow::bail!("dbus 复合类型未闭合");
    }
    Ok((c as char).to_string())
}

async fn read_crlf_line(stream: &mut UnixStream) -> anyhow::Result<Vec<u8>> {
    let mut line = Vec::with_capacity(64);
    let mut byte = [0u8; 1];
    while !line.ends_with(b"\r\n") {
        if line.len() > 4096 {
            anyhow::bail!("SASL 行过长");
        }
        let n = stream.read(&mut byte).await?;
        if n == 0 {
            anyhow::bail!("EOF");
        }
        line.push(byte[0]);
    }
    Ok(line)
}

async fn handle_dbus_conn(
    mut stream: UnixStream,
    unique_name: &str,
    account_id: &str,
    secret_bytes: Arc<Mutex<Vec<u8>>>,
    updates_sink: Arc<Mutex<Vec<TokenWriteback>>>,
) -> anyhow::Result<()> {
    // 1. SASL 握手(首字节可能是 \0 凭据帧)
    loop {
        let raw = read_crlf_line(&mut stream).await?;
        let trimmed = raw
            .iter()
            .copied()
            .skip_while(|&b| b == 0)
            .collect::<Vec<u8>>();
        let text = String::from_utf8_lossy(&trimmed);
        let cmd = text.trim();
        if cmd.starts_with("AUTH EXTERNAL") || cmd.starts_with("DATA") {
            stream
                .write_all(b"OK 0123456789abcdef0123456789abcdef\r\n")
                .await?;
        } else if cmd.starts_with("AUTH") {
            stream.write_all(b"REJECTED EXTERNAL\r\n").await?;
        } else if cmd.starts_with("NEGOTIATE_UNIX_FD") {
            stream
                .write_all(b"ERROR \"fd passing disabled\"\r\n")
                .await?;
        } else if cmd == "BEGIN" {
            break;
        } else {
            stream.write_all(b"ERROR \"unknown\"\r\n").await?;
        }
    }

    // 2. D-Bus 消息循环
    let mut server_serial = 1u32;
    loop {
        let mut fixed = [0u8; 16];
        if stream.read_exact(&mut fixed).await.is_err() {
            break;
        }
        let endian = if fixed[0] == b'b' {
            Endian::Big
        } else {
            Endian::Little
        };
        let msg_type = fixed[1];
        let flags = fixed[2];
        let body_len = endian.read_u32(&fixed[4..8])? as usize;
        let serial = endian.read_u32(&fixed[8..12])?;
        let hdr_arr_len = endian.read_u32(&fixed[12..16])? as usize;
        if hdr_arr_len > 1024 * 1024 || body_len > 4 * 1024 * 1024 {
            anyhow::bail!("dbus 报文超限");
        }
        let hdr_pad = (8 - (hdr_arr_len % 8)) % 8;
        let total_rest = hdr_arr_len + hdr_pad + body_len;
        let mut rest = vec![0u8; total_rest];
        stream.read_exact(&mut rest).await?;
        let hdr_bytes = &rest[..hdr_arr_len];
        let body_bytes = &rest[hdr_arr_len + hdr_pad..];

        let mut u = Unpacker::new(hdr_bytes, endian);
        let mut iface = String::new();
        let mut member = String::new();
        while u.pos < hdr_bytes.len() {
            u.align(8)?;
            if u.pos >= hdr_bytes.len() {
                break;
            }
            let code = u.u8()?;
            let vsig = u.sig()?;
            match code {
                2 => iface = u.string()?,
                3 => member = u.string()?,
                _ => u.skip_value(&vsig)?,
            }
        }

        if msg_type != 1 {
            // 只响应 METHOD_CALL
            continue;
        }
        if (flags & 0x1) != 0 {
            // NO_REPLY_EXPECTED
            continue;
        }

        let (reply_sig, reply_body) = dispatch_method(
            &iface,
            &member,
            body_bytes,
            endian,
            unique_name,
            account_id,
            &secret_bytes,
            &updates_sink,
        )?;
        let pkt = build_method_return(serial, unique_name, &reply_sig, &reply_body, server_serial);
        server_serial = server_serial.wrapping_add(1).max(1);
        stream.write_all(&pkt).await?;
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn dispatch_method(
    iface: &str,
    member: &str,
    body: &[u8],
    endian: Endian,
    unique_name: &str,
    account_id: &str,
    secret_bytes: &Arc<Mutex<Vec<u8>>>,
    updates_sink: &Arc<Mutex<Vec<TokenWriteback>>>,
) -> anyhow::Result<(String, Vec<u8>)> {
    let mut out = Vec::with_capacity(256);
    match member {
        "Hello" => {
            pack_str_le(&mut out, unique_name);
            Ok(("s".into(), out))
        }
        "AddMatch" | "RemoveMatch" | "Close" => Ok((String::new(), out)),
        "Get" if iface == "org.freedesktop.DBus.Properties" => {
            let mut bu = Unpacker::new(body, endian);
            let _target_iface = bu.string()?;
            let prop = bu.string()?;
            match prop.as_str() {
                "Collections" => {
                    pack_variant_objpaths_le(&mut out, &[COLLECTION_PATH]);
                    Ok(("v".into(), out))
                }
                "Attributes" => {
                    pack_variant_dict_ss_le(
                        &mut out,
                        &[("service", "gemini"), ("username", "antigravity")],
                    );
                    Ok(("v".into(), out))
                }
                _ => {
                    pack_variant_str_le(&mut out, "");
                    Ok(("v".into(), out))
                }
            }
        }
        "OpenSession" => {
            pack_variant_str_le(&mut out, "");
            pack_str_le(&mut out, SESSION_PATH);
            Ok(("vo".into(), out))
        }
        "Unlock" => {
            let mut bu = Unpacker::new(body, endian);
            let arr_len = bu.u32()? as usize;
            let end = bu.pos + arr_len;
            let mut objs = Vec::new();
            while bu.pos < end {
                objs.push(bu.string()?);
            }
            let refs: Vec<&str> = objs.iter().map(String::as_str).collect();
            pack_objpath_array_le(&mut out, &refs);
            pack_str_le(&mut out, "/");
            Ok(("aoo".into(), out))
        }
        "SearchItems" => {
            let mut bu = Unpacker::new(body, endian);
            let arr_len = bu.u32()? as usize;
            bu.align(8)?;
            let end = bu.pos + arr_len;
            let mut service = String::new();
            let mut username = String::new();
            while bu.pos < end {
                bu.align(8)?;
                let k = bu.string()?;
                let v = bu.string()?;
                if k == "service" {
                    service = v;
                } else if k == "username" {
                    username = v;
                }
            }
            let has_secret = !secret_bytes.lock().is_empty();
            if service == "gemini" && username == "antigravity" && has_secret {
                pack_objpath_array_le(&mut out, &[ITEM_PATH]);
            } else {
                pack_objpath_array_le(&mut out, &[]);
            }
            Ok(("ao".into(), out))
        }
        "GetSecret" => {
            let cur = secret_bytes.lock().clone();
            align_vec(&mut out, 8);
            pack_str_le(&mut out, SESSION_PATH);
            pack_bytes_le(&mut out, b"");
            pack_bytes_le(&mut out, &cur);
            pack_str_le(&mut out, "text/plain; charset=utf-8");
            Ok(("(oayays)".into(), out))
        }
        "CreateItem" => {
            // 参数签名: a{sv}(oayays)b
            let mut bu = Unpacker::new(body, endian);
            bu.skip_value("a{sv}")?;
            bu.align(8)?;
            let _sess = bu.string()?;
            let _params = bu.bytes_ay()?;
            let val = bu.bytes_ay()?;
            let _ct = bu.string()?;

            *secret_bytes.lock() = val.clone();
            if let Ok(parsed) = serde_json::from_slice::<KeyringStoredToken>(&val) {
                if !parsed.token.access_token.is_empty() || !parsed.token.refresh_token.is_empty() {
                    tracing::debug!(
                        account = %account_id,
                        expiry = %parsed.token.expiry,
                        has_email = !parsed.id_token_email.is_empty(),
                        "gw-agy 捕获钥匙串 token 回写"
                    );
                    updates_sink.lock().push(TokenWriteback {
                        account_id: account_id.to_string(),
                        access_token: parsed.token.access_token,
                        refresh_token: parsed.token.refresh_token,
                        expires_at: (!parsed.token.expiry.is_empty())
                            .then_some(parsed.token.expiry),
                        email: (!parsed.id_token_email.is_empty()).then_some(parsed.id_token_email),
                        oauth_client_hint: None,
                        cli_at_fp: None,
                    });
                }
            }

            pack_str_le(&mut out, ITEM_PATH);
            pack_str_le(&mut out, "/");
            Ok(("oo".into(), out))
        }
        "Delete" => {
            secret_bytes.lock().clear();
            pack_str_le(&mut out, "/");
            Ok(("o".into(), out))
        }
        _ => Ok((String::new(), out)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn build_call_msg(
        serial: u32,
        path: &str,
        iface: &str,
        member: &str,
        sig: &str,
        body: &[u8],
    ) -> Vec<u8> {
        let mut fields = Vec::new();
        align_vec(&mut fields, 8);
        fields.push(1);
        pack_sig(&mut fields, "o");
        pack_str_le(&mut fields, path);

        align_vec(&mut fields, 8);
        fields.push(2);
        pack_sig(&mut fields, "s");
        pack_str_le(&mut fields, iface);

        align_vec(&mut fields, 8);
        fields.push(3);
        pack_sig(&mut fields, "s");
        pack_str_le(&mut fields, member);

        if !sig.is_empty() {
            align_vec(&mut fields, 8);
            fields.push(8);
            pack_sig(&mut fields, "g");
            pack_sig(&mut fields, sig);
        }

        let mut pkt = vec![b'l', 1, 0, 1]; // METHOD_CALL
        pkt.extend_from_slice(&(body.len() as u32).to_le_bytes());
        pkt.extend_from_slice(&serial.to_le_bytes());
        pkt.extend_from_slice(&(fields.len() as u32).to_le_bytes());
        pkt.extend_from_slice(&fields);
        align_vec(&mut pkt, 8);
        pkt.extend_from_slice(body);
        pkt
    }

    async fn read_reply_body(stream: &mut UnixStream) -> Vec<u8> {
        let mut fixed = [0u8; 16];
        stream.read_exact(&mut fixed).await.unwrap();
        assert_eq!(fixed[1], 2, "应返回 METHOD_RETURN");
        let body_len = u32::from_le_bytes(fixed[4..8].try_into().unwrap()) as usize;
        let hdr_len = u32::from_le_bytes(fixed[12..16].try_into().unwrap()) as usize;
        let pad = (8 - (hdr_len % 8)) % 8;
        let mut rest = vec![0u8; hdr_len + pad + body_len];
        stream.read_exact(&mut rest).await.unwrap();
        rest[hdr_len + pad..].to_vec()
    }

    #[tokio::test]
    async fn 钥匙串桩_完整握手查询读取与回写() {
        let dir = std::env::temp_dir().join(format!("gw-agy-kr-test-{}", uuid::Uuid::new_v4()));
        let sock = dir.join("bus.sock");
        let sink = Arc::new(Mutex::new(Vec::new()));
        let seed = KeyringStoredToken {
            token: KeyringOAuthToken {
                access_token: "at-seed".into(),
                token_type: "Bearer".into(),
                refresh_token: "rt-seed".into(),
                expiry: "2026-01-01T00:00:00Z".into(),
                expires_in: 3600,
            },
            auth_method: "consumer".into(),
            id_token_email: "test@example.com".into(),
            writer_id: "caio".into(),
            unified: false,
        };

        let standalone_file = dir.join(".gemini").join("jetski-standalone-oauth-token");
        let stub = AccountKeyringStub::start(
            "acc-1".into(),
            sock.clone(),
            Some(standalone_file.clone()),
            &seed,
            sink.clone(),
            None,
        )
        .unwrap();
        let mode = std::fs::metadata(&sock).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "socket 权限必须严格为 0600");
        let fmode = std::fs::metadata(&standalone_file)
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(fmode, 0o600, "容器模式凭据文件权限必须严格为 0600");

        let mut cli = UnixStream::connect(&sock).await.unwrap();
        cli.write_all(b"\0AUTH EXTERNAL 31303030\r\n")
            .await
            .unwrap();
        let ok_line = read_crlf_line(&mut cli).await.unwrap();
        assert!(ok_line.starts_with(b"OK "));
        cli.write_all(b"BEGIN\r\n").await.unwrap();

        // 1. Hello
        let hello = build_call_msg(
            1,
            "/org/freedesktop/DBus",
            "org.freedesktop.DBus",
            "Hello",
            "",
            b"",
        );
        cli.write_all(&hello).await.unwrap();
        let b1 = read_reply_body(&mut cli).await;
        let mut u1 = Unpacker::new(&b1, Endian::Little);
        assert_eq!(u1.string().unwrap(), ":1.1");

        // 2. SearchItems({"service": "gemini", "username": "antigravity"})
        let mut sbody = Vec::new();
        let len_pos = 0;
        sbody.extend_from_slice(&[0, 0, 0, 0]);
        align_vec(&mut sbody, 8);
        let start = sbody.len();
        pack_str_le(&mut sbody, "service");
        pack_str_le(&mut sbody, "gemini");
        align_vec(&mut sbody, 8);
        pack_str_le(&mut sbody, "username");
        pack_str_le(&mut sbody, "antigravity");
        let alen = (sbody.len() - start) as u32;
        sbody[len_pos..len_pos + 4].copy_from_slice(&alen.to_le_bytes());

        let search = build_call_msg(
            2,
            "/org/freedesktop/secrets",
            "org.freedesktop.Secret.Service",
            "SearchItems",
            "a{ss}",
            &sbody,
        );
        cli.write_all(&search).await.unwrap();
        let b2 = read_reply_body(&mut cli).await;
        let mut u2 = Unpacker::new(&b2, Endian::Little);
        let arr_bytes = u2.u32().unwrap() as usize;
        assert!(arr_bytes > 0);
        assert_eq!(u2.string().unwrap(), ITEM_PATH);

        // 3. GetSecret
        let mut gbody = Vec::new();
        pack_str_le(&mut gbody, SESSION_PATH);
        let get_sec = build_call_msg(
            3,
            ITEM_PATH,
            "org.freedesktop.Secret.Item",
            "GetSecret",
            "o",
            &gbody,
        );
        cli.write_all(&get_sec).await.unwrap();
        let b3 = read_reply_body(&mut cli).await;
        let mut u3 = Unpacker::new(&b3, Endian::Little);
        u3.align(8).unwrap();
        assert_eq!(u3.string().unwrap(), SESSION_PATH);
        let _ = u3.bytes_ay().unwrap();
        let raw_sec = u3.bytes_ay().unwrap();
        let decoded: KeyringStoredToken = serde_json::from_slice(&raw_sec).unwrap();
        assert_eq!(decoded.token.refresh_token, "rt-seed");

        // 4. CreateItem 回写新 token
        let refreshed = KeyringStoredToken {
            token: KeyringOAuthToken {
                access_token: "at-fresh".into(),
                token_type: "Bearer".into(),
                refresh_token: "rt-fresh".into(),
                expiry: "2026-12-01T00:00:00Z".into(),
                expires_in: 3600,
            },
            auth_method: "consumer".into(),
            id_token_email: "fresh@example.com".into(),
            writer_id: "agy".into(),
            unified: false,
        };
        let refreshed_bytes = serde_json::to_vec(&refreshed).unwrap();
        let mut cbody = Vec::new();
        // 空 a{sv}
        cbody.extend_from_slice(&0u32.to_le_bytes());
        align_vec(&mut cbody, 8);
        // (oayays)
        align_vec(&mut cbody, 8);
        pack_str_le(&mut cbody, SESSION_PATH);
        pack_bytes_le(&mut cbody, b"");
        pack_bytes_le(&mut cbody, &refreshed_bytes);
        pack_str_le(&mut cbody, "text/plain");
        // replace: b (u32 = 1)
        align_vec(&mut cbody, 4);
        cbody.extend_from_slice(&1u32.to_le_bytes());

        let create = build_call_msg(
            4,
            COLLECTION_PATH,
            "org.freedesktop.Secret.Collection",
            "CreateItem",
            "a{sv}(oayays)b",
            &cbody,
        );
        cli.write_all(&create).await.unwrap();
        let _ = read_reply_body(&mut cli).await;

        let updates = sink.lock();
        assert_eq!(updates.len(), 1);
        assert_eq!(updates[0].access_token, "at-fresh");
        assert_eq!(updates[0].refresh_token, "rt-fresh");
        assert_eq!(updates[0].email.as_deref(), Some("fresh@example.com"));

        drop(updates);
        drop(stub);
        assert!(!sock.exists(), "Drop 后应自动清理 socket 文件");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn 轮换守护进程时旧桩释放不删新桩的socket和令牌文件() {
        let dir = std::env::temp_dir().join(format!("gw-agy-kr-rot-{}", uuid::Uuid::new_v4()));
        let sock = dir.join("keyring.sock");
        let file = dir.join(".gemini").join("antigravity-cli").join("antigravity-oauth-token");
        let sink = Arc::new(Mutex::new(Vec::new()));
        let seed = KeyringStoredToken {
            token: KeyringOAuthToken {
                access_token: "at".into(),
                token_type: "Bearer".into(),
                refresh_token: "rt".into(),
                expiry: "2026-01-01T00:00:00Z".into(),
                expires_in: 0,
            },
            auth_method: "consumer".into(),
            id_token_email: String::new(),
            writer_id: "acp".into(),
            unified: false,
        };
        let start = || {
            AccountKeyringStub::start(
                "acc-rot".into(),
                sock.clone(),
                Some(file.clone()),
                &seed,
                sink.clone(),
                None,
            )
            .unwrap()
        };
        let old = start();
        let new = start();
        drop(old);
        assert!(sock.exists() && file.exists(), "旧桩释放后新桩的文件必须还在");
        assert!(new.files_intact());
        drop(new);
        assert!(!sock.exists() && !file.exists(), "最后一个桩释放时清理文件");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
