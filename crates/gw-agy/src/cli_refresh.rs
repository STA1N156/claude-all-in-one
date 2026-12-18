//! 1.5.30+ 个人登录签发的 RT:交给官方 agy 二进制自己刷新。
//!
//! ## 背景(2026-12-13)
//! - agy 1.5.28 及以前登录用的 OAuth 客户端就是网关里的 IDE 客户端,网关能直接刷新这类 RT;
//! - 1.5.30 个人登录换了新客户端(scope 只有 `flexible-api`),RT 绑在新客户端上,网关用 IDE 客户端刷新
//!   谷歌回 401 `unauthorized_client`。新客户端刷新要带客户端密钥,网关不持有,所以不自己刷;
//! - 官方 1.5.30 按令牌存储里的 `unified` 标记选客户端:没有它(只有 `auth_method=consumer`)时照旧用 IDE
//!   客户端(实测同样 401);1.5.30 新登录写的是 `auth_method=consumer` + `unified=true`(今天两份真实登录导出一致)。
//!
//! ## 做法
//! 每次刷新在本号运行目录下建一个一次性隔离 HOME,放好令牌文件(access_token 空、expiry 已过、`unified=true`),
//! 以本号的降权用户、经本号出口代理跑一条会真正用到令牌的官方命令([`CLI_REFRESH_ARGS`]),
//! 再读回 agy 写下的新令牌,隔离目录随即删除。拿到的令牌和 IDE 刷新的结果走同一条下游(换进程 + 回写库)。
//!
//! 实测(12-13):1.5.30 对 unified 令牌刷新后把新令牌写进同目录的 `antigravity-oauth-token-unified`,
//! 不改种子文件;`login --status` 只刷新不落盘,`usage` / `acp` 会落盘。
//! 登录当时拿到的令牌 scope 只有 `flexible-api`(拿它发对话 403、档位读成 FREE);刷新出来的令牌带常规 6 项 scope。

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use serde_json::{json, Value};
use tokio::process::Command;

/// 官方刷新器二进制默认路径(镜像里单独放一份 1.5.30+,与 ACP 驱动用的 `/usr/local/bin/agy` 互不影响)。
const DEFAULT_CLI_REFRESH_BINARY: &str = "/usr/local/bin/agy-cli-refresh";
/// 刷新等待上限:调用方持有守护进程池锁,不能等太久(官方命令要走一遍启动请求,比单纯刷新慢)。
const CLI_REFRESH_TIMEOUT: Duration = Duration::from_secs(30);
/// 用来刷新的官方命令:必须真正用到令牌(才会把新令牌落盘)。实测 `models` 与 `usage` 都会落盘、都走一遍
/// 启动请求(19 / 20 条);`models` 不碰 aicode fetchConfig,选它。`login --status` 只 1 条但不落盘,不能用。
const CLI_REFRESH_ARGS: &[&str] = &["models"];
/// 1.5.30 个人登录在令牌存储里写的登录方式(与旧登录同为 `consumer`,区别在 `unified`,见 [`seed_token_json`])。
pub(crate) const CLI_AUTH_METHOD: &str = "consumer";
/// 刷新失败时 agy 的报错(RT 被拒:过期 / 撤销 / 不属于该客户端)。
const REJECTED_MARKER: &str = "expired or revoked";

/// 官方 agy 刷新出的新令牌。
#[derive(Debug, Clone)]
pub(crate) struct CliToken {
    pub access_token: String,
    /// 谷歌换发了新 RT 时才有(目前实测不换发)。
    pub refresh_token: Option<String>,
    pub expiry_rfc3339: String,
    pub email: Option<String>,
}

#[derive(Debug)]
pub(crate) enum CliRefreshOutcome {
    Refreshed(CliToken),
    /// 谷歌拒绝了这个 RT(agy 报 "saved credentials are expired or revoked")。
    Rejected,
}

/// 刷新失败但不能断定 RT 死活(超时、拉不起进程、网络错误、输出读不懂)。
#[derive(Debug)]
pub(crate) struct CliRefreshError(pub String);

impl std::fmt::Display for CliRefreshError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

pub(crate) struct CliRefresher {
    binary: PathBuf,
}

impl CliRefresher {
    /// 读 `AGY_CLI_REFRESH_BINARY`(缺省 [`DEFAULT_CLI_REFRESH_BINARY`]);文件不存在则不启用,
    /// 新客户端 RT 回到旧行为(交给 agy 原生刷新)。
    pub fn from_env() -> Option<Self> {
        let path = std::env::var("AGY_CLI_REFRESH_BINARY")
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| DEFAULT_CLI_REFRESH_BINARY.to_string());
        let binary = PathBuf::from(path);
        binary.is_file().then_some(Self { binary })
    }

    #[cfg(test)]
    pub fn with_binary(binary: PathBuf) -> Self {
        Self { binary }
    }

    /// 在 `acct_dir` 下用一次性 HOME 跑一次官方刷新。`privdrop` 为本号降权用户(root 运行时才有)。
    pub async fn refresh(
        &self,
        account_id: &str,
        refresh_token: &str,
        proxy: Option<&str>,
        acct_dir: &Path,
        privdrop: Option<(u32, u32)>,
    ) -> Result<CliRefreshOutcome, CliRefreshError> {
        let home = acct_dir.join(format!("cli-refresh-{}", uuid::Uuid::new_v4().simple()));
        let res = self.refresh_in(account_id, refresh_token, proxy, &home, privdrop).await;
        let _ = std::fs::remove_dir_all(&home);
        res
    }

    async fn refresh_in(
        &self,
        account_id: &str,
        refresh_token: &str,
        proxy: Option<&str>,
        home: &Path,
        privdrop: Option<(u32, u32)>,
    ) -> Result<CliRefreshOutcome, CliRefreshError> {
        let token_file = token_file_path(home);
        let unified_file = unified_token_file_path(home);
        write_seed(home, &token_file, refresh_token, privdrop)
            .map_err(|e| CliRefreshError(format!("准备刷新目录失败: {e}")))?;

        let mut cmd = Command::new(&self.binary);
        cmd.args(CLI_REFRESH_ARGS)
            .current_dir(home)
            .env_clear()
            .env("PATH", "/usr/local/bin:/usr/bin:/bin")
            .env("HOME", home)
            .env("XDG_CONFIG_HOME", home.join(".config"))
            .env("XDG_DATA_HOME", home.join(".local/share"))
            .env("XDG_STATE_HOME", home.join(".local/state"))
            .env("XDG_CACHE_HOME", home.join(".cache"))
            .env("LANG", "C.UTF-8")
            .env("NO_PROXY", "127.0.0.1,localhost,::1")
            .env("no_proxy", "127.0.0.1,localhost,::1")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        if let Some(p) = proxy.map(str::trim).filter(|s| !s.is_empty()) {
            for k in ["HTTPS_PROXY", "https_proxy", "HTTP_PROXY", "http_proxy", "ALL_PROXY", "all_proxy"] {
                cmd.env(k, p);
            }
        }
        if let Some((uid, gid)) = privdrop {
            cmd.uid(uid).gid(gid);
        }

        let child = cmd
            .spawn()
            .map_err(|e| CliRefreshError(format!("拉起官方刷新器 ({}) 失败: {e}", self.binary.display())))?;
        let out = match tokio::time::timeout(CLI_REFRESH_TIMEOUT, child.wait_with_output()).await {
            Ok(Ok(o)) => o,
            Ok(Err(e)) => return Err(CliRefreshError(format!("等待官方刷新器失败: {e}"))),
            Err(_) => return Err(CliRefreshError(format!("官方刷新器超时({}s)", CLI_REFRESH_TIMEOUT.as_secs()))),
        };
        let stderr = String::from_utf8_lossy(&out.stderr);
        // 新令牌落在 unified 文件;老版本行为(改写种子文件)作兜底
        let raw = std::fs::read(&unified_file)
            .ok()
            .filter(|r| parse_fresh_token(r, refresh_token, now_unix()).is_some())
            .unwrap_or_else(|| std::fs::read(&token_file).unwrap_or_default());
        let outcome = interpret(out.status.success(), &stderr, &raw, refresh_token, now_unix());
        if let Err(e) = &outcome {
            tracing::warn!(
                account = %account_id,
                exit = ?out.status.code(),
                stderr = %redact_for_log(&stderr),
                "agy 官方刷新器未拿到新令牌: {e}"
            );
        }
        outcome
    }
}

fn token_file_path(home: &Path) -> PathBuf {
    home.join(".gemini").join("antigravity-cli").join("antigravity-oauth-token")
}

fn unified_token_file_path(home: &Path) -> PathBuf {
    home.join(".gemini").join("antigravity-cli").join("antigravity-oauth-token-unified")
}

/// 新个人登录形态的令牌存储:access_token 空、expiry 已过,agy 启动即刷新;`unified=true` 让它用新客户端。
pub(crate) fn seed_token_json(refresh_token: &str) -> Value {
    json!({
        "token": {
            "access_token": "",
            "token_type": "Bearer",
            "refresh_token": refresh_token.trim(),
            "expiry": "2000-01-01T00:00:00Z",
            "expires_in": 0
        },
        "auth_method": CLI_AUTH_METHOD,
        "unified": true,
        "id_token_email": "",
        "writer_id": "caio"
    })
}

fn write_seed(
    home: &Path,
    token_file: &Path,
    refresh_token: &str,
    privdrop: Option<(u32, u32)>,
) -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let dir = token_file.parent().expect("token file has parent");
    std::fs::create_dir_all(dir)?;
    for d in [home, &home.join(".gemini"), dir] {
        std::fs::set_permissions(d, std::fs::Permissions::from_mode(0o700))?;
    }
    let raw = serde_json::to_vec(&seed_token_json(refresh_token)).map_err(std::io::Error::other)?;
    std::fs::write(token_file, raw)?;
    std::fs::set_permissions(token_file, std::fs::Permissions::from_mode(0o600))?;
    if let Some((uid, gid)) = privdrop {
        crate::sandbox::chown_tree(home, uid, gid)?;
    }
    Ok(())
}

/// 判读一次官方刷新的结果(纯函数,便于单测)。
fn interpret(
    exit_ok: bool,
    stderr: &str,
    token_raw: &[u8],
    old_rt: &str,
    now: i64,
) -> Result<CliRefreshOutcome, CliRefreshError> {
    if let Some(tok) = parse_fresh_token(token_raw, old_rt, now) {
        return Ok(CliRefreshOutcome::Refreshed(tok));
    }
    if !exit_ok && stderr.contains(REJECTED_MARKER) {
        return Ok(CliRefreshOutcome::Rejected);
    }
    Err(CliRefreshError(if exit_ok {
        "官方刷新器正常退出但令牌文件里没有有效的新令牌".to_string()
    } else {
        "官方刷新器异常退出(非 RT 被拒)".to_string()
    }))
}

fn parse_fresh_token(raw: &[u8], old_rt: &str, now: i64) -> Option<CliToken> {
    let v: Value = serde_json::from_slice(raw).ok()?;
    let tok = v.get("token")?;
    let access_token = tok.get("access_token")?.as_str()?.trim();
    if access_token.is_empty() {
        return None;
    }
    let expiry = tok.get("expiry")?.as_str()?.trim();
    let exp_unix = crate::acp::parse_expiry_to_unix(expiry)?;
    if exp_unix <= now + 60 {
        return None;
    }
    let new_rt = tok
        .get("refresh_token")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty() && *s != old_rt.trim())
        .map(str::to_string);
    let email = v
        .get("id_token_email")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    Some(CliToken {
        access_token: access_token.to_string(),
        refresh_token: new_rt,
        expiry_rfc3339: expiry.to_string(),
        email,
    })
}

/// 日志里只留报错的头 200 字符,且去掉可能的邮箱。
fn redact_for_log(s: &str) -> String {
    let head: String = s.chars().take(200).collect();
    head.split_whitespace()
        .map(|w| if w.contains('@') { "<redacted>" } else { w })
        .collect::<Vec<_>>()
        .join(" ")
}

fn now_unix() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// 测试用假「官方 agy」:令牌文件里 RT 是 `1//good` 就写回新令牌,否则按 RT 被拒退出。
#[cfg(test)]
pub(crate) fn fake_agy_binary(dir: &Path) -> PathBuf {
    use std::os::unix::fs::PermissionsExt;
    let bin = dir.join("fake-agy");
    std::fs::write(
        &bin,
        "#!/bin/sh\nf=\"$HOME/.gemini/antigravity-cli/antigravity-oauth-token\"\n\
         grep -q '\"refresh_token\":\"1//good\"' \"$f\" || { echo 'Error: not signed in (saved credentials are expired or revoked)' >&2; exit 1; }\n\
         printf '{\"token\":{\"access_token\":\"ya29.fake\",\"token_type\":\"Bearer\",\"refresh_token\":\"1//good\",\"expiry\":\"2099-01-01T00:00:00Z\"},\"auth_method\":\"consumer\",\"unified\":true,\"id_token_email\":\"\"}' > \"$f-unified\"\n",
    )
    .unwrap();
    std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
    bin
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: i64 = 1_800_000_000;

    fn file_with(at: &str, expiry: &str, rt: &str) -> Vec<u8> {
        serde_json::to_vec(&json!({
            "token": {"access_token": at, "token_type": "Bearer", "refresh_token": rt, "expiry": expiry, "expires_in": 0},
            "auth_method": CLI_AUTH_METHOD, "id_token_email": "a@b.c", "writer_id": "agy"
        }))
        .unwrap()
    }

    #[test]
    fn 刷新成功读回新令牌且_rt_未变时不回写() {
        let raw = file_with("ya29.new", "2027-03-01T00:00:00Z", "1//old");
        match interpret(true, "", &raw, "1//old", NOW).unwrap() {
            CliRefreshOutcome::Refreshed(t) => {
                assert_eq!(t.access_token, "ya29.new");
                assert_eq!(t.refresh_token, None);
                assert_eq!(t.email.as_deref(), Some("a@b.c"));
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn 谷歌换发新_rt_时带回() {
        let raw = file_with("ya29.new", "2027-03-01T00:00:00Z", "1//rotated");
        let CliRefreshOutcome::Refreshed(t) = interpret(true, "", &raw, "1//old", NOW).unwrap() else {
            panic!()
        };
        assert_eq!(t.refresh_token.as_deref(), Some("1//rotated"));
    }

    #[test]
    fn rt_被拒判为_rejected() {
        let raw = serde_json::to_vec(&seed_token_json("1//old")).unwrap();
        let stderr = "Error: not signed in (saved credentials are expired or revoked); run 'agy login' to sign in";
        assert!(matches!(interpret(false, stderr, &raw, "1//old", NOW), Ok(CliRefreshOutcome::Rejected)));
    }

    #[test]
    fn 网络错误等不判死() {
        let raw = serde_json::to_vec(&seed_token_json("1//old")).unwrap();
        assert!(interpret(false, "proxyconnect tcp: dial tcp: i/o timeout", &raw, "1//old", NOW).is_err());
        assert!(interpret(true, "", &raw, "1//old", NOW).is_err());
        assert!(interpret(false, "", b"", "1//old", NOW).is_err());
    }

    #[test]
    fn 过期令牌不算刷新成功() {
        let raw = file_with("ya29.stale", "2020-01-01T00:00:00Z", "1//old");
        assert!(interpret(true, "", &raw, "1//old", NOW).is_err());
    }

    #[test]
    fn 种子文件形态() {
        let v = seed_token_json(" 1//rt ");
        assert_eq!(v["token"]["refresh_token"], "1//rt");
        assert_eq!(v["token"]["access_token"], "");
        assert_eq!(v["auth_method"], CLI_AUTH_METHOD);
        assert_eq!(v["unified"], true);
    }

    #[test]
    fn 日志去邮箱() {
        assert_eq!(redact_for_log("signed in as a@b.c ok"), "signed in as <redacted> ok");
    }

    /// 用假二进制走一遍完整流程:写种子 → 跑「agy」→ 读回 → 删隔离目录。
    #[tokio::test]
    async fn 假二进制端到端() {
        let dir = std::env::temp_dir().join(format!("cli-refresh-test-{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(&dir).unwrap();
        let bin = fake_agy_binary(&dir);
        let r = CliRefresher::with_binary(bin);
        let acct = dir.join("acct");
        std::fs::create_dir_all(&acct).unwrap();

        let CliRefreshOutcome::Refreshed(t) = r.refresh("a", "1//good", None, &acct, None).await.unwrap() else {
            panic!()
        };
        assert_eq!(t.access_token, "ya29.fake");
        assert!(matches!(r.refresh("a", "1//bad", None, &acct, None).await, Ok(CliRefreshOutcome::Rejected)));
        // 隔离 HOME 用完即删
        assert_eq!(std::fs::read_dir(&acct).unwrap().count(), 0);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
