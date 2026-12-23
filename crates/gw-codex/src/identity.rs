//! 每个账号冻结一套可持久化的 Codex 设备身份。

use std::collections::BTreeMap;

use serde_json::{Map, Value};
use sha2::{Digest, Sha256};
use thiserror::Error;
use uuid::Uuid;

use crate::vendor::default_client::codex_user_agent;

pub const CODEX_CLIENT_VERSION: &str = "0.178.0";
pub const DEFAULT_CODEX_ORIGINATOR: &str = "codex-tui";
/// 闭源 Codex Desktop（Electron app-server 宿主）在真实线缆头与 `initialize` 中发送的官方 originator。
/// 实证来源：本机 `OpenAI.Codex 26.1215.2850.0` `app.asar`（`app-server-host.js`）+ 开源 `login/src/auth/default_client.rs:145`。
pub const CODEX_DESKTOP_ORIGINATOR: &str = "Codex Desktop";
/// 兼容旧版配置/OTel 规范化使用的下划线形式（出站统一映射为 `CODEX_DESKTOP_ORIGINATOR`）。
pub const LEGACY_CODEX_DESKTOP_ORIGINATOR: &str = "codex_desktop";
pub const CODEX_DESKTOP_APP_VERSION: &str = "26.1215.2850.0";

/// 判断给定 originator 是否表示 Codex Desktop（兼容 `"Codex Desktop"` 与历史 `"codex_desktop"`）。
pub fn is_desktop_originator(originator: &str) -> bool {
    originator.eq_ignore_ascii_case(CODEX_DESKTOP_ORIGINATOR)
        || originator.eq_ignore_ascii_case(LEGACY_CODEX_DESKTOP_ORIGINATOR)
}

const EXTRA_PREFIX: &str = "codex_";

pub use gw_core::config::CodexClientModePolicy;

/// 账号级 `extra.codex_client_mode` 显式覆写值。
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub enum CodexAccountClientModeOverride {
    /// 该账号强制锁定为 `codex-tui` (CLI) 身份。
    Cli,
    /// 该账号强制锁定为 `Codex Desktop` 身份（仅 macOS/Windows；Linux 账号仍强制 `Cli`）。
    Desktop,
    /// 该账号允许按线程动态投影 `Cli` / `Desktop`（Linux 仍强制 `Cli`）。
    Dynamic,
}

/// 解析账号 `extra.codex_client_mode` 字段（非法/空值返回 `None`，回退全局 `CodexClientModePolicy`）。
pub fn parse_account_client_mode_override(
    raw: Option<&str>,
) -> Option<CodexAccountClientModeOverride> {
    match raw?.trim().to_ascii_lowercase().as_str() {
        "cli" | "codex-tui" | "single_cli" => Some(CodexAccountClientModeOverride::Cli),
        "desktop" | "codex_desktop" | "codex desktop" => {
            Some(CodexAccountClientModeOverride::Desktop)
        }
        "dynamic" | "auto" => Some(CodexAccountClientModeOverride::Dynamic),
        _ => None,
    }
}

/// 判断给定账号在当前全局策略下是否处于动态双模切换状态。
pub fn is_dynamic_client_mode(
    account_override: Option<CodexAccountClientModeOverride>,
    policy: CodexClientModePolicy,
) -> bool {
    match account_override {
        Some(CodexAccountClientModeOverride::Dynamic) => true,
        Some(CodexAccountClientModeOverride::Cli | CodexAccountClientModeOverride::Desktop) => {
            false
        }
        None => matches!(policy, CodexClientModePolicy::Dynamic),
    }
}

/// 单一事实源：解析推理请求在目标账号上实际生效的出站客户端模式。
/// Linux 账号在任何策略与覆写下均强制保持 `CodexClientMode::Cli`。
pub fn resolve_effective_client_mode(
    base: &CodexIdentity,
    account_override: Option<CodexAccountClientModeOverride>,
    policy: CodexClientModePolicy,
    requested: CodexClientMode,
) -> CodexClientMode {
    if !base.supports_desktop() {
        return CodexClientMode::Cli;
    }
    match account_override {
        Some(CodexAccountClientModeOverride::Cli) => CodexClientMode::Cli,
        Some(CodexAccountClientModeOverride::Desktop) => CodexClientMode::Desktop,
        Some(CodexAccountClientModeOverride::Dynamic) => requested,
        None => match policy.resolved() {
            CodexClientModePolicy::SingleCli | CodexClientModePolicy::Unknown => {
                CodexClientMode::Cli
            }
            CodexClientModePolicy::LockPerAccount => {
                if base.is_desktop_mode() {
                    CodexClientMode::Desktop
                } else {
                    CodexClientMode::Cli
                }
            }
            CodexClientModePolicy::Dynamic => requested,
        },
    }
}

/// 单一事实源：解析控制面（`wham/usage`、`wham/accounts/check`、`codex/models`、`reset_credit`、`/oauth/token`）
/// 在目标账号上使用的出站客户端模式；锁定模式下完全脱离内存态 `active_runtime`，重启不漂移。
pub fn resolve_control_plane_client_mode(
    base: &CodexIdentity,
    account_override: Option<CodexAccountClientModeOverride>,
    policy: CodexClientModePolicy,
    active_runtime: Option<CodexClientMode>,
) -> CodexClientMode {
    if !base.supports_desktop() {
        return CodexClientMode::Cli;
    }
    if is_dynamic_client_mode(account_override, policy) {
        return active_runtime.unwrap_or_else(|| {
            if base.is_desktop_mode() {
                CodexClientMode::Desktop
            } else {
                CodexClientMode::Cli
            }
        });
    }
    resolve_effective_client_mode(base, account_override, policy, CodexClientMode::Cli)
}

/// 单账号双客户端模式投影（OS / installation_id / home_dir / arch / timezone 保持固定）。
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub enum CodexClientMode {
    /// Codex CLI / OpenCode 等通用客户端（统一映射为 `codex-tui` 与 CLI sandbox/turn_trigger）。
    Cli,
    /// Codex Desktop（仅在 macOS / Windows 账号上投影为 `codex_desktop`；Linux 账号绝不伪装）。
    Desktop,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CodexIdentity {
    pub installation_id: String,
    pub originator: String,
    pub client_version: String,
    pub os_type: String,
    pub os_version: String,
    pub arch: String,
    pub terminal: String,
    pub timezone: String,
    pub home_dir: String,
}

#[derive(Debug, Error)]
pub enum IdentityError {
    #[error("账号 extra 缺少字符串字段 {0}")]
    MissingField(&'static str),
    #[error("账号 extra 的 {key} 不受支持：{value}")]
    UnsupportedField { key: &'static str, value: String },
}

struct DeviceProfile {
    os_type: &'static str,
    os_version: &'static str,
    arch: &'static str,
    terminal: &'static str,
}

/// 无显式区域提示时的默认美国家宽时区池，避免美区代理账号随机抽到 `Asia/Tokyo` / `Europe/London`。
const DEFAULT_US_TIMEZONES: &[&str] = &[
    "America/New_York",
    "America/Chicago",
    "America/Denver",
    "America/Los_Angeles",
];

/// 新生成账号默认使用多样化的真实 macOS / Windows 设备画像（存量 DB Linux 账号原样保留，继续服务 CLI/OpenCode）。
/// 终端名、arch 与 OS 版本号严格对齐开源 `openai/codex` `rust-v0.178.0`：
/// - `terminal-detection/src/lib.rs:177-208`（Windows Terminal 真实 UA 为 `WindowsTerminal`，`Alacritty`/`kitty` 无后缀版本）；
/// - `login/src/auth/default_client.rs:155-165`（Apple Silicon macOS `os_info.architecture()` 恒为 `arm64`，绝非 `aarch64`）。
const DEVICE_PROFILES: &[DeviceProfile] = &[
    DeviceProfile {
        os_type: "Mac OS",
        os_version: "15.4.1",
        arch: "arm64",
        terminal: "iTerm.app/3.5.14",
    },
    DeviceProfile {
        os_type: "Windows",
        os_version: "10.0.26100",
        arch: "x86_64",
        terminal: "WindowsTerminal",
    },
    DeviceProfile {
        os_type: "Mac OS",
        os_version: "15.3.2",
        arch: "arm64",
        terminal: "Apple_Terminal/455",
    },
    DeviceProfile {
        os_type: "Windows",
        os_version: "10.0.26100",
        arch: "x86_64",
        terminal: "WezTerm/20240203-110809-5046fc22",
    },
    DeviceProfile {
        os_type: "Mac OS",
        os_version: "15.5.0",
        arch: "arm64",
        terminal: "ghostty/1.1.3",
    },
    DeviceProfile {
        os_type: "Windows",
        os_version: "10.0.26200",
        arch: "x86_64",
        terminal: "WindowsTerminal",
    },
    DeviceProfile {
        os_type: "Mac OS",
        os_version: "15.2.0",
        arch: "arm64",
        terminal: "WezTerm/20240203-110809-5046fc22",
    },
    DeviceProfile {
        os_type: "Windows",
        os_version: "10.0.22631",
        arch: "x86_64",
        terminal: "Alacritty",
    },
    DeviceProfile {
        os_type: "Mac OS",
        os_version: "14.7.5",
        arch: "arm64",
        terminal: "kitty",
    },
    DeviceProfile {
        os_type: "Windows",
        os_version: "10.0.26100",
        arch: "x86_64",
        terminal: "vscode/1.99.3",
    },
    DeviceProfile {
        os_type: "Mac OS",
        os_version: "15.6.0",
        arch: "arm64",
        terminal: "WarpTerminal/v0.2025.12.10.08.12.stable_03",
    },
    DeviceProfile {
        os_type: "Windows",
        os_version: "10.0.26200",
        arch: "x86_64",
        terminal: "WindowsTerminal",
    },
];

/// 判断存储的终端名是否属于历史误迁的无效 Windows UA 标识。
/// 官方 `terminal-detection/src/lib.rs:204` 的真实 UA token 是 `"WindowsTerminal"`；
/// `"windows_terminal"` 仅用于 TUI 内部遥测，绝不会出现在 HTTP/WS `User-Agent` 中。
pub fn is_legacy_invalid_terminal(terminal: &str) -> bool {
    terminal.eq_ignore_ascii_case("windows_terminal")
}

/// 从账号 `extra` 中提取显式地理/出口 IANA 时区（如 `extra["timezone"]`、`extra["egress_geo"]["iana_timezone"]`）。
pub(crate) fn explicit_geo_timezone_from_btree(
    extra: &std::collections::BTreeMap<String, Value>,
) -> Option<String> {
    let candidates = [
        extra.get("timezone").and_then(Value::as_str),
        extra
            .get("egress_geo")
            .and_then(|g| g.get("iana_timezone"))
            .and_then(Value::as_str),
        extra
            .get("geo")
            .and_then(|g| g.get("timezone"))
            .and_then(Value::as_str),
    ];
    for cand in candidates.into_iter().flatten() {
        let trimmed = cand.trim();
        if !trimmed.is_empty()
            && trimmed.len() <= 64
            && trimmed.contains('/')
            && trimmed
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'/' | b'_' | b'-' | b'+'))
        {
            return Some(trimmed.to_owned());
        }
    }
    None
}

/// 从账号 `extra` 中提取显式地理/出口 IANA 时区（如 `extra["timezone"]`、`extra["egress_geo"]["iana_timezone"]`）。
fn explicit_geo_timezone(extra: &Map<String, Value>) -> Option<String> {
    let candidates = [
        extra.get("timezone").and_then(Value::as_str),
        extra
            .get("egress_geo")
            .and_then(|g| g.get("iana_timezone"))
            .and_then(Value::as_str),
        extra
            .get("geo")
            .and_then(|g| g.get("timezone"))
            .and_then(Value::as_str),
    ];
    for cand in candidates.into_iter().flatten() {
        let trimmed = cand.trim();
        if !trimmed.is_empty()
            && trimmed.len() <= 64
            && trimmed.contains('/')
            && trimmed
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'/' | b'_' | b'-' | b'+'))
        {
            return Some(trimmed.to_owned());
        }
    }
    None
}

/// 拟真开发者用户名（避免全池撞脸 `/home/codex`、`/Users/codex` 或 `C:\Users\codex`）。
const HOME_USERNAMES: &[&str] = &[
    "alex", "dev", "david", "liam", "noah", "sam", "ryan", "lucas",
    "daniel", "kevin", "chris", "marcus", "eric", "jason", "owen", "nate",
    "evan", "ethan", "leo", "max", "ben", "jack", "adam", "cole",
    "ian", "paul", "mark", "sean", "nick", "jake", "tom", "will",
];

/// 判断路径是否属于历史硬编码水印目录（`/home/codex`、`/Users/codex` 或 `C:\Users\codex`）。
pub fn is_watermark_home_dir(path: &str) -> bool {
    let normalized = path.trim().replace('\\', "/");
    let trimmed = normalized.trim_end_matches('/');
    trimmed.eq_ignore_ascii_case("/home/codex")
        || trimmed.eq_ignore_ascii_case("/users/codex")
        || trimmed.eq_ignore_ascii_case("c:/users/codex")
}

/// 将原始 `os_type` 字符串归一化为 Rust `std::env::consts::OS`（`"macos"` / `"windows"` / `"linux"`）。
pub fn runtime_os_for_type(os_type: &str) -> &'static str {
    let lower = os_type.trim().to_ascii_lowercase();
    if lower.contains("mac") || lower.contains("darwin") {
        "macos"
    } else if lower.contains("win") {
        "windows"
    } else {
        "linux"
    }
}

/// 按目标 OS 与 `seed` 确定性生成与操作系统匹配的干净用户家目录。
pub fn default_home_dir_for_os(runtime_os: &str, seed: &str) -> String {
    let digest = Sha256::digest(format!("gw-codex/device/v1\0{seed}").as_bytes());
    let username = HOME_USERNAMES[usize::from(digest[17]) % HOME_USERNAMES.len()];
    match runtime_os {
        "macos" => format!("/Users/{username}"),
        "windows" => format!("C:\\Users\\{username}"),
        _ => format!("/home/{username}"),
    }
}

/// 根据代理 URL（仅检查非敏感的 username 与 host 中的地域标识，绝不读取密码）选择对齐的 IANA 时区；
/// 无显式地域标识时按 `seed` 确定性回落到美国家宽时区池。
pub fn timezone_for_proxy_hint(proxy_url: Option<&str>, seed: &str) -> &'static str {
    if let Some(raw) = proxy_url.map(str::trim).filter(|s| !s.is_empty()) {
        if let Some(tz) = detect_proxy_timezone(raw) {
            return tz;
        }
    }
    let digest = Sha256::digest(format!("gw-codex/tz/v1\0{seed}").as_bytes());
    DEFAULT_US_TIMEZONES[usize::from(digest[0]) % DEFAULT_US_TIMEZONES.len()]
}

fn detect_proxy_timezone(raw_proxy: &str) -> Option<&'static str> {
    let parsed = url::Url::parse(raw_proxy)
        .or_else(|_| url::Url::parse(&format!("http://{raw_proxy}")))
        .ok()?;
    let mut non_secret_parts = Vec::new();
    let user = parsed.username();
    if !user.is_empty() {
        non_secret_parts.push(user.to_ascii_lowercase());
    }
    if let Some(host) = parsed.host_str() {
        non_secret_parts.push(host.to_ascii_lowercase());
    }
    // 支持在纯 IP 家宽代理 URL 末尾附加 `#sg` / `#us-west` / `#tokyo` 备注（CONNECT 不发送 fragment，不影响连接或防撞车）
    if let Some(frag) = parsed.fragment() {
        if !frag.is_empty() {
            non_secret_parts.push(frag.to_ascii_lowercase());
        }
    }
    if non_secret_parts.is_empty() {
        return None;
    }
    let combined = non_secret_parts.join(" ");

    // 先检查多段复合区域标签（优先级高于泛化的 `us`）。
    let compound_rules: &[(&[&str], &str)] = &[
        (&["us-east", "us_east", "useast"], "America/New_York"),
        (&["us-central", "us_central", "uscentral"], "America/Chicago"),
        (&["us-west", "us_west", "uswest"], "America/Los_Angeles"),
        (&["ap-northeast", "ap_northeast"], "Asia/Tokyo"),
        (&["ap-southeast", "ap_southeast"], "Asia/Singapore"),
        (&["eu-central", "eu_central"], "Europe/Berlin"),
    ];
    for &(patterns, tz) in compound_rules {
        if patterns.iter().any(|pat| contains_bounded_cue(&combined, pat)) {
            return Some(tz);
        }
    }

    // 再按分词后的独立 token（去掉尾随节点编号数字，如 `jp01` -> `jp`）做精确匹配：
    // 先匹配具体城市/区域码，再回落到国家码（避免 `us-ny` 被 `us` 抢先判成西岸）。
    let tokens: Vec<&str> = combined
        .split(|c: char| !c.is_ascii_alphanumeric())
        .map(|tok| tok.trim_end_matches(|c: char| c.is_ascii_digit()))
        .filter(|tok| !tok.is_empty())
        .collect();

    for &tok in &tokens {
        if let Some(tz) = match tok {
            "ny" | "nyc" | "ewr" | "iad" | "ashburn" | "newyork" => Some("America/New_York"),
            "ord" | "chi" | "chicago" | "dal" | "dfw" | "dallas" => Some("America/Chicago"),
            "den" | "denver" => Some("America/Denver"),
            "la" | "lax" | "sjc" | "sfo" | "sea" | "seattle" => Some("America/Los_Angeles"),
            "tokyo" | "tyo" | "nrt" | "hnd" | "osaka" | "kix" => Some("Asia/Tokyo"),
            "sin" | "singapore" => Some("Asia/Singapore"),
            "lon" | "lhr" | "london" => Some("Europe/London"),
            "fra" | "berlin" | "frankfurt" => Some("Europe/Berlin"),
            "ams" | "amsterdam" => Some("Europe/Amsterdam"),
            "par" | "cdg" | "paris" => Some("Europe/Paris"),
            "tor" | "yyz" | "toronto" => Some("America/Toronto"),
            "yvr" | "vancouver" => Some("America/Vancouver"),
            "syd" | "sydney" => Some("Australia/Sydney"),
            _ => None,
        } {
            return Some(tz);
        }
    }

    for &tok in &tokens {
        if let Some(tz) = match tok {
            "us" | "usa" => Some("America/Los_Angeles"),
            "jp" | "jpn" => Some("Asia/Tokyo"),
            "sg" | "sgp" => Some("Asia/Singapore"),
            "uk" | "gb" | "gbr" => Some("Europe/London"),
            "de" | "deu" => Some("Europe/Berlin"),
            "nl" | "nld" => Some("Europe/Amsterdam"),
            "fr" => Some("Europe/Paris"),
            "ca" | "can" => Some("America/Toronto"),
            "au" | "aus" => Some("Australia/Sydney"),
            _ => None,
        } {
            return Some(tz);
        }
    }
    None
}

fn contains_bounded_cue(text: &str, cue: &str) -> bool {
    let bytes = text.as_bytes();
    let mut start = 0;
    while let Some(pos) = text[start..].find(cue) {
        let abs = start + pos;
        let end = abs + cue.len();
        let left_ok = abs == 0 || !bytes[abs - 1].is_ascii_alphabetic();
        let right_ok = end == bytes.len() || !bytes[end].is_ascii_alphabetic();
        if left_ok && right_ok {
            return true;
        }
        start = abs + 1;
    }
    false
}

impl CodexIdentity {
    /// 从账号 seed 确定性生成身份（无代理提示时默认美国家宽时区）。
    pub fn generate(seed: &str) -> Self {
        Self::generate_for_proxy(seed, None)
    }

    /// 从账号 seed 与代理 URL（非敏感区域线索）确定性生成设备身份，
    /// UUID 使用随机版本的位布局但不读取随机数。
    pub fn generate_for_proxy(seed: &str, proxy_url: Option<&str>) -> Self {
        let digest = Sha256::digest(format!("gw-codex/device/v1\0{seed}").as_bytes());
        let mut installation_bytes = [0_u8; 16];
        installation_bytes.copy_from_slice(&digest[..16]);
        installation_bytes[6] = (installation_bytes[6] & 0x0f) | 0x40;
        installation_bytes[8] = (installation_bytes[8] & 0x3f) | 0x80;
        let profile = &DEVICE_PROFILES[usize::from(digest[16]) % DEVICE_PROFILES.len()];
        let runtime_os = runtime_os_for_type(profile.os_type);
        Self {
            installation_id: Uuid::from_bytes(installation_bytes).to_string(),
            originator: DEFAULT_CODEX_ORIGINATOR.to_owned(),
            client_version: CODEX_CLIENT_VERSION.to_owned(),
            os_type: profile.os_type.to_owned(),
            os_version: profile.os_version.to_owned(),
            arch: profile.arch.to_owned(),
            terminal: profile.terminal.to_owned(),
            timezone: timezone_for_proxy_hint(proxy_url, seed).to_owned(),
            home_dir: default_home_dir_for_os(runtime_os, seed),
        }
    }

    pub fn from_extra(extra: &Map<String, Value>) -> Result<Self, IdentityError> {
        let (identity, upgraded) = Self::from_extra_upgrading(extra)?;
        if upgraded {
            let value = required_string(extra, "client_version")?;
            return Err(IdentityError::UnsupportedField {
                key: "codex_client_version",
                value,
            });
        }
        Ok(identity)
    }

    /// 解析已冻结的账号身份，采用**单调 semver 升级**：
    /// - 若 `stored < CODEX_CLIENT_VERSION`，保留原 `installation_id` 与设备画像并平滑升到
    ///   [`CODEX_CLIENT_VERSION`]，返回 `(identity, true)` 供调用方回写 DB；
    /// - 若 `stored >= CODEX_CLIENT_VERSION`（包含库里版本高于本二进制的回滚场景），原样保留
    ///   不回退、不重置，返回 `(identity, false)`。
    pub fn from_extra_upgrading(extra: &Map<String, Value>) -> Result<(Self, bool), IdentityError> {
        let stored_version = required_string(extra, "client_version")?;
        let (client_version, upgraded) = resolve_monotonic_version(&stored_version);
        let identity = Self {
            installation_id: required_string(extra, "installation_id")?,
            originator: required_string(extra, "originator")?,
            client_version,
            os_type: required_string(extra, "os_type")?,
            os_version: required_string(extra, "os_version")?,
            arch: required_string(extra, "arch")?,
            terminal: required_string(extra, "terminal")?,
            timezone: required_string(extra, "timezone")?,
            home_dir: required_string(extra, "home_dir")?,
        };
        Ok((identity, upgraded))
    }

    /// 解析或补齐账号身份，并只返回需要回写 DB 的增量字段：
    /// - 所有字段齐全时执行单调版本升级（若版本已 >= 当前版本且 `home_dir` 非历史水印则返回空增量）；
    /// - 保留已有显式 `codex_timezone` 与 `codex_installation_id`，仅在缺失时用代理地域感知结果补齐；
    /// - 历史水印目录（`/home/codex` / `/Users/codex`）会被替换为干净的拟真 Linux 家目录并写入增量。
    pub fn resolve_preserving(
        extra: &Map<String, Value>,
        seed: &str,
    ) -> (Self, BTreeMap<String, Value>) {
        let proxy_url = extra.get("proxy").and_then(Value::as_str);
        Self::resolve_preserving_with_proxy(extra, seed, proxy_url)
    }

    pub fn resolve_preserving_with_proxy(
        extra: &Map<String, Value>,
        seed: &str,
        proxy_url: Option<&str>,
    ) -> (Self, BTreeMap<String, Value>) {
        if let Ok((mut identity, upgraded)) = Self::from_extra_upgrading(extra) {
            let mut delta = BTreeMap::new();
            if upgraded {
                delta.insert(
                    "codex_client_version".to_owned(),
                    Value::String(identity.client_version.clone()),
                );
            }
            if is_watermark_home_dir(&identity.home_dir) {
                let replacement = default_home_dir_for_os(identity.runtime_os(), seed);
                identity.home_dir = replacement.clone();
                delta.insert("codex_home_dir".to_owned(), Value::String(replacement));
            }
            if identity.runtime_os() == "windows" && is_legacy_invalid_terminal(&identity.terminal)
            {
                identity.terminal = "WindowsTerminal".to_owned();
                delta.insert(
                    "codex_terminal".to_owned(),
                    Value::String("WindowsTerminal".to_owned()),
                );
            }
            if identity.runtime_os() == "macos" && identity.arch.eq_ignore_ascii_case("aarch64") {
                identity.arch = "arm64".to_owned();
                delta.insert("codex_arch".to_owned(), Value::String("arm64".to_owned()));
            }
            if identity
                .originator
                .eq_ignore_ascii_case(LEGACY_CODEX_DESKTOP_ORIGINATOR)
            {
                identity.originator = CODEX_DESKTOP_ORIGINATOR.to_owned();
                delta.insert(
                    "codex_originator".to_owned(),
                    Value::String(CODEX_DESKTOP_ORIGINATOR.to_owned()),
                );
            }
            // B15：若账号 extra 中存在权威出口地理时区（`egress_geo.iana_timezone` / `extra.timezone`），
            // 与已冻结的 `codex_timezone` 不一致时自动对齐并回写，防止先导入后绑纯 IP 代理时永久残留美区默认时区。
            if let Some(geo_tz) = explicit_geo_timezone(extra) {
                if identity.timezone != geo_tz {
                    identity.timezone = geo_tz.clone();
                    delta.insert("codex_timezone".to_owned(), Value::String(geo_tz));
                }
            }
            return (identity, delta);
        }

        let fallback = Self::generate_for_proxy(seed, proxy_url);
        let fallback_tz = explicit_geo_timezone(extra).unwrap_or(fallback.timezone);
        let mut delta = BTreeMap::new();
        let client_version = match optional_string(extra, "client_version") {
            Some(stored) => {
                let (resolved, upgraded) = resolve_monotonic_version(&stored);
                if upgraded {
                    delta.insert(
                        "codex_client_version".to_owned(),
                        Value::String(resolved.clone()),
                    );
                }
                resolved
            }
            None => {
                delta.insert(
                    "codex_client_version".to_owned(),
                    Value::String(fallback.client_version.clone()),
                );
                fallback.client_version
            }
        };
        let mut pick = |field: &'static str, default_val: String| -> String {
            match optional_string(extra, field) {
                Some(existing) => existing,
                None => {
                    delta.insert(format!("{EXTRA_PREFIX}{field}"), Value::String(default_val.clone()));
                    default_val
                }
            }
        };

        let installation_id = pick("installation_id", fallback.installation_id);
        let mut originator = pick("originator", fallback.originator);
        let os_type = pick("os_type", fallback.os_type);
        let os_version = pick("os_version", fallback.os_version);
        let mut arch = pick("arch", fallback.arch);
        let mut terminal = pick("terminal", fallback.terminal);
        let mut timezone = pick("timezone", fallback_tz);
        drop(pick);
        // B15：部分字段补齐路径同样对齐权威地理出口 IANA 时区（如 Tokyo 出口强制对齐 Asia/Tokyo）。
        if let Some(geo_tz) = explicit_geo_timezone(extra) {
            if timezone != geo_tz {
                timezone = geo_tz.clone();
                delta.insert("codex_timezone".to_owned(), Value::String(geo_tz));
            }
        }
        if runtime_os_for_type(&os_type) == "windows" && is_legacy_invalid_terminal(&terminal) {
            terminal = "WindowsTerminal".to_owned();
            delta.insert(
                "codex_terminal".to_owned(),
                Value::String("WindowsTerminal".to_owned()),
            );
        }
        if runtime_os_for_type(&os_type) == "macos" && arch.eq_ignore_ascii_case("aarch64") {
            arch = "arm64".to_owned();
            delta.insert("codex_arch".to_owned(), Value::String("arm64".to_owned()));
        }
        if originator.eq_ignore_ascii_case(LEGACY_CODEX_DESKTOP_ORIGINATOR) {
            originator = CODEX_DESKTOP_ORIGINATOR.to_owned();
            delta.insert(
                "codex_originator".to_owned(),
                Value::String(CODEX_DESKTOP_ORIGINATOR.to_owned()),
            );
        }
        let home_dir = match optional_string(extra, "home_dir") {
            Some(existing) if !is_watermark_home_dir(&existing) => existing,
            _ => {
                let replacement = default_home_dir_for_os(runtime_os_for_type(&os_type), seed);
                delta.insert(
                    "codex_home_dir".to_owned(),
                    Value::String(replacement.clone()),
                );
                replacement
            }
        };

        let identity = Self {
            installation_id,
            originator,
            client_version,
            os_type,
            os_version,
            arch,
            terminal,
            timezone,
            home_dir,
        };
        (identity, delta)
    }

    pub fn to_extra(&self) -> Map<String, Value> {
        let values = [
            ("installation_id", &self.installation_id),
            ("originator", &self.originator),
            ("client_version", &self.client_version),
            ("os_type", &self.os_type),
            ("os_version", &self.os_version),
            ("arch", &self.arch),
            ("terminal", &self.terminal),
            ("timezone", &self.timezone),
            ("home_dir", &self.home_dir),
        ];
        values
            .into_iter()
            .map(|(key, value)| (format!("{EXTRA_PREFIX}{key}"), Value::String(value.clone())))
            .collect()
    }

    /// 该账号的操作系统是否支持 Codex Desktop（仅 macOS / Windows；Linux 账号绝不伪装为 Desktop）。
    pub fn supports_desktop(&self) -> bool {
        matches!(self.runtime_os(), "macos" | "windows")
    }

    /// 当前身份视图是否处于 Codex Desktop 模式（必须同时满足 OS 为 macOS/Windows 且 originator 为 Desktop）。
    pub fn is_desktop_mode(&self) -> bool {
        self.supports_desktop() && is_desktop_originator(&self.originator)
    }

    /// 在不修改设备冻结信息（OS / `installation_id` / `home_dir` / `arch` / `timezone`）的前提下，
    /// 将同一账号投影为 CLI (`codex-tui`) 或 Desktop (`Codex Desktop`) 客户端视图。
    /// Linux 账号即使收到 Desktop 请求也绝不伪装为 `Codex Desktop`，强制保持 CLI 形态。
    pub fn for_client_mode(&self, mode: CodexClientMode) -> Self {
        let mut projected = self.clone();
        match mode {
            CodexClientMode::Desktop if self.supports_desktop() => {
                projected.originator = CODEX_DESKTOP_ORIGINATOR.to_owned();
                projected.terminal = "unknown".to_owned();
            }
            _ => {
                if is_desktop_originator(&projected.originator) {
                    projected.originator = DEFAULT_CODEX_ORIGINATOR.to_owned();
                }
                if projected.terminal.eq_ignore_ascii_case("dumb")
                    || projected.terminal.eq_ignore_ascii_case("unknown")
                    || (projected.runtime_os() == "windows"
                        && is_legacy_invalid_terminal(&projected.terminal))
                {
                    projected.terminal = match projected.runtime_os() {
                        "windows" => "WindowsTerminal".to_owned(),
                        "macos" => "iTerm.app/3.5.14".to_owned(),
                        _ => "xterm-256color".to_owned(),
                    };
                }
            }
        }
        projected
    }

    /// originator、UA 首段和可选客户端后缀使用对应产品名：
    /// - CLI: `codex-tui/0.178.0 (<os> <ver>; <arch>) <terminal> (codex-tui; 0.178.0)`
    /// - Desktop: `Codex Desktop/0.178.0 (<os> <ver>; <arch>) unknown (Codex Desktop; 26.1215.2850.0)`
    pub fn user_agent(&self) -> String {
        if self.is_desktop_mode() {
            codex_user_agent(
                CODEX_DESKTOP_ORIGINATOR,
                &self.client_version,
                &self.os_type,
                &self.os_version,
                &self.arch,
                "unknown",
                Some((CODEX_DESKTOP_ORIGINATOR, CODEX_DESKTOP_APP_VERSION)),
            )
        } else {
            codex_user_agent(
                &self.originator,
                &self.client_version,
                &self.os_type,
                &self.os_version,
                &self.arch,
                &self.terminal,
                Some((&self.originator, &self.client_version)),
            )
        }
    }

    /// 不带 `(originator; version)` 后缀的 UA（对齐 `0.177.3` `codex/models` 抓包）。
    pub fn user_agent_without_suffix(&self) -> String {
        if self.is_desktop_mode() {
            codex_user_agent(
                CODEX_DESKTOP_ORIGINATOR,
                &self.client_version,
                &self.os_type,
                &self.os_version,
                &self.arch,
                "unknown",
                None,
            )
        } else {
            codex_user_agent(
                &self.originator,
                &self.client_version,
                &self.os_type,
                &self.os_version,
                &self.arch,
                &self.terminal,
                None,
            )
        }
    }

    /// 对应 Rust `std::env::consts::OS`（`"linux"` / `"macos"` / `"windows"`），绝不输出发行版名或空格。
    pub fn runtime_os(&self) -> &'static str {
        runtime_os_for_type(&self.os_type)
    }

    /// 对应 Rust `std::env::consts::ARCH`（`"x86_64"` / `"aarch64"`），绝不输出 `"arm64"`。
    pub fn runtime_arch(&self) -> &'static str {
        match self.arch.trim().to_ascii_lowercase().as_str() {
            "arm64" | "aarch64" => "aarch64",
            "x86_64" | "amd64" => "x86_64",
            _ => "x86_64",
        }
    }

    /// 与操作系统及客户端模式匹配的沙箱类型（对齐官方 `0.178.0` 二进制枚举）：
    /// - Linux: `seccomp`
    /// - macOS (CLI / Desktop): `seatbelt`
    /// - Windows Desktop (`codex_desktop`): `windows_mxc`
    /// - Windows CLI (`codex-tui`): `windows_sandbox`
    pub fn sandbox_name(&self) -> &'static str {
        match self.runtime_os() {
            "macos" => "seatbelt",
            "windows" => {
                if self.is_desktop_mode() {
                    "windows_mxc"
                } else {
                    "windows_sandbox"
                }
            }
            _ => "seccomp",
        }
    }

    /// 与操作系统匹配的默认 Shell 名称。
    pub fn shell_name(&self) -> &'static str {
        match self.runtime_os() {
            "macos" => "zsh",
            "windows" => "powershell",
            _ => "bash",
        }
    }
}

/// 单调 semver 判定：仅当 `stored < CODEX_CLIENT_VERSION`（或无法解析为 semver）时升级。
fn resolve_monotonic_version(stored: &str) -> (String, bool) {
    let current = parse_semver(CODEX_CLIENT_VERSION).expect("静态版本号必为有效 semver");
    match parse_semver(stored) {
        Some(v) if v < current => (CODEX_CLIENT_VERSION.to_owned(), true),
        Some(_) => (stored.to_owned(), false),
        None => (CODEX_CLIENT_VERSION.to_owned(), true),
    }
}

fn parse_semver(version: &str) -> Option<(u64, u64, u64)> {
    let core = version.trim().trim_start_matches('v');
    let core = core.split(['-', '+']).next()?;
    let mut parts = core.split('.');
    let major = parts.next()?.parse().ok()?;
    let minor = parts.next()?.parse().ok()?;
    let patch = parts.next().unwrap_or("0").parse().ok()?;
    Some((major, minor, patch))
}

fn optional_string(extra: &Map<String, Value>, field: &'static str) -> Option<String> {
    required_string(extra, field).ok()
}

fn required_string(
    extra: &Map<String, Value>,
    field: &'static str,
) -> Result<String, IdentityError> {
    let key = match field {
        "installation_id" => "codex_installation_id",
        "originator" => "codex_originator",
        "client_version" => "codex_client_version",
        "os_type" => "codex_os_type",
        "os_version" => "codex_os_version",
        "arch" => "codex_arch",
        "terminal" => "codex_terminal",
        "timezone" => "codex_timezone",
        "home_dir" => "codex_home_dir",
        _ => unreachable!("字段名均为静态值"),
    };
    extra
        .get(key)
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .map(ToOwned::to_owned)
        .ok_or(IdentityError::MissingField(key))
}

#[cfg(test)]
mod tests {
    use super::{
        is_watermark_home_dir, timezone_for_proxy_hint, CodexClientMode, CodexIdentity,
        CODEX_CLIENT_VERSION, CODEX_DESKTOP_APP_VERSION, CODEX_DESKTOP_ORIGINATOR,
        DEFAULT_US_TIMEZONES, DEVICE_PROFILES,
    };

    #[test]
    fn seed_generation_is_deterministic() {
        let first = CodexIdentity::generate("account-a");
        assert_eq!(first, CodexIdentity::generate("account-a"));
        assert_ne!(
            first.installation_id,
            CodexIdentity::generate("account-b").installation_id
        );
        assert_eq!(first.client_version, CODEX_CLIENT_VERSION);
        assert_eq!(first.originator, "codex-tui");
        assert_eq!(first.installation_id.chars().nth(14), Some('4'));
        assert!(first
            .user_agent()
            .starts_with(&format!("codex-tui/{CODEX_CLIENT_VERSION} (")));
        assert!(!first.user_agent_without_suffix().ends_with(')'));
        assert!(matches!(first.runtime_os(), "macos" | "windows"));
        assert!(matches!(first.runtime_arch(), "x86_64" | "aarch64"));
        assert!(!is_watermark_home_dir(&first.home_dir));
        assert_ne!(first.timezone, "Asia/Shanghai");
    }

    #[test]
    fn generated_profiles_are_diverse_macos_and_windows_without_watermarks() {
        let mut saw_mac = false;
        let mut saw_win = false;
        for profile in DEVICE_PROFILES {
            match profile.os_type {
                "Mac OS" => {
                    saw_mac = true;
                    assert_eq!(profile.arch, "arm64");
                }
                "Windows" => {
                    saw_win = true;
                    assert_eq!(profile.arch, "x86_64");
                    assert_ne!(profile.terminal, "windows_terminal");
                }
                other => panic!("新画像应收敛到 macOS 或 Windows: {other}"),
            }
        }
        assert!(saw_mac && saw_win, "DEVICE_PROFILES 应同时包含 macOS 与 Windows 画像");

        let mut gen_mac = 0usize;
        let mut gen_win = 0usize;
        for i in 0..64 {
            let id = CodexIdentity::generate(&format!("acct-{i}"));
            assert!(!is_watermark_home_dir(&id.home_dir));
            assert!(id.supports_desktop());
            match id.runtime_os() {
                "macos" => {
                    gen_mac += 1;
                    assert_eq!(id.arch, "arm64");
                    assert_eq!(id.runtime_arch(), "aarch64");
                    assert!(id.home_dir.starts_with("/Users/"), "{}", id.home_dir);
                    assert_eq!(id.sandbox_name(), "seatbelt");
                    assert_eq!(id.shell_name(), "zsh");
                }
                "windows" => {
                    gen_win += 1;
                    assert!(id.home_dir.starts_with("C:\\Users\\"), "{}", id.home_dir);
                    assert_eq!(id.sandbox_name(), "windows_sandbox");
                    assert_eq!(id.shell_name(), "powershell");
                    assert_ne!(id.terminal, "windows_terminal");
                }
                other => panic!("新生成账号不应出现其他 OS: {other}"),
            }
            assert!(
                DEFAULT_US_TIMEZONES.contains(&id.timezone.as_str()),
                "无地域线索默认应收敛到美国家宽时区: {}",
                id.timezone
            );
        }
        assert!(gen_mac > 0 && gen_win > 0, "64 个样本应覆盖 macOS 与 Windows");
    }

    #[test]
    fn dual_client_mode_keeps_device_fixed_and_never_pretends_linux_is_desktop() {
        let mut win = CodexIdentity::generate("dual-win");
        win.os_type = "Windows".to_owned();
        win.os_version = "10.0.26100".to_owned();
        win.arch = "x86_64".to_owned();
        win.terminal = "WindowsTerminal".to_owned();
        win.home_dir = "C:\\Users\\alex".to_owned();

        let win_cli = win.for_client_mode(CodexClientMode::Cli);
        assert!(!win_cli.is_desktop_mode());
        assert_eq!(win_cli.originator, "codex-tui");
        assert_eq!(win_cli.sandbox_name(), "windows_sandbox");
        assert_eq!(
            win_cli.user_agent(),
            format!("codex-tui/{CODEX_CLIENT_VERSION} (Windows 10.0.26100; x86_64) WindowsTerminal (codex-tui; {CODEX_CLIENT_VERSION})")
        );

        let win_desktop = win.for_client_mode(CodexClientMode::Desktop);
        assert!(win_desktop.is_desktop_mode());
        assert_eq!(win_desktop.originator, CODEX_DESKTOP_ORIGINATOR);
        assert_eq!(win_desktop.sandbox_name(), "windows_mxc");
        assert_eq!(win_desktop.installation_id, win.installation_id);
        assert_eq!(win_desktop.os_type, win.os_type);
        assert_eq!(win_desktop.os_version, win.os_version);
        assert_eq!(win_desktop.arch, win.arch);
        assert_eq!(win_desktop.home_dir, win.home_dir);
        assert_eq!(win_desktop.timezone, win.timezone);
        assert_eq!(
            win_desktop.user_agent(),
            format!(
                "Codex Desktop/{CODEX_CLIENT_VERSION} (Windows 10.0.26100; x86_64) unknown (Codex Desktop; {CODEX_DESKTOP_APP_VERSION})"
            )
        );
        assert_eq!(
            win_desktop.user_agent_without_suffix(),
            format!("Codex Desktop/{CODEX_CLIENT_VERSION} (Windows 10.0.26100; x86_64) unknown")
        );
        // 从 Desktop 视图切回 CLI 视图时不得残留 unknown/dumb 终端
        let win_back_to_cli = win_desktop.for_client_mode(CodexClientMode::Cli);
        assert!(!win_back_to_cli.is_desktop_mode());
        assert_eq!(win_back_to_cli.originator, "codex-tui");
        assert_eq!(win_back_to_cli.terminal, "WindowsTerminal");
        assert!(!win_back_to_cli.user_agent().contains(" unknown "));
        assert!(!win_back_to_cli.user_agent().contains(" dumb "));

        let mut mac = CodexIdentity::generate("dual-mac");
        mac.os_type = "Mac OS".to_owned();
        mac.os_version = "15.4.1".to_owned();
        mac.arch = "arm64".to_owned();
        mac.terminal = "iTerm.app/3.5.11".to_owned();
        mac.home_dir = "/Users/liam".to_owned();
        let mac_desktop = mac.for_client_mode(CodexClientMode::Desktop);
        assert!(mac_desktop.is_desktop_mode());
        assert_eq!(mac_desktop.originator, CODEX_DESKTOP_ORIGINATOR);
        assert_eq!(mac_desktop.sandbox_name(), "seatbelt");
        assert_eq!(mac_desktop.installation_id, mac.installation_id);
        assert_eq!(mac_desktop.home_dir, "/Users/liam");
        assert_eq!(
            mac_desktop.user_agent(),
            format!(
                "Codex Desktop/{CODEX_CLIENT_VERSION} (Mac OS 15.4.1; arm64) unknown (Codex Desktop; {CODEX_DESKTOP_APP_VERSION})"
            )
        );

        // 存量 Linux 账号绝不伪装为 Codex Desktop
        let mut linux = CodexIdentity::generate("legacy-linux");
        linux.os_type = "Ubuntu".to_owned();
        linux.os_version = "24.04".to_owned();
        linux.arch = "x86_64".to_owned();
        linux.terminal = "xterm-256color".to_owned();
        linux.home_dir = "/home/dev".to_owned();
        assert!(!linux.supports_desktop());
        let linux_after_desktop_req = linux.for_client_mode(CodexClientMode::Desktop);
        assert!(!linux_after_desktop_req.is_desktop_mode());
        assert_eq!(linux_after_desktop_req.originator, "codex-tui");
        assert_eq!(linux_after_desktop_req.sandbox_name(), "seccomp");
        assert_eq!(linux_after_desktop_req.terminal, "xterm-256color");
        assert!(linux_after_desktop_req.user_agent().starts_with("codex-tui/"));
    }

    #[test]
    fn legacy_linux_db_accounts_are_preserved_including_watermark_home_repair() {
        let mut linux = CodexIdentity::generate("legacy-db-linux");
        linux.os_type = "Ubuntu".to_owned();
        linux.os_version = "24.04".to_owned();
        linux.arch = "x86_64".to_owned();
        linux.terminal = "VTE/7600".to_owned();
        linux.home_dir = "/home/codex".to_owned();
        let extra = linux.to_extra();
        let (resolved, delta) = CodexIdentity::resolve_preserving(&extra, "legacy-db-linux");
        assert_eq!(resolved.os_type, "Ubuntu");
        assert_eq!(resolved.runtime_os(), "linux");
        assert_eq!(resolved.sandbox_name(), "seccomp");
        assert!(
            resolved.home_dir.starts_with("/home/") && !is_watermark_home_dir(&resolved.home_dir),
            "存量 Linux 账号修复水印目录时必须保留 /home/<user> 风格: {}",
            resolved.home_dir
        );
        assert_eq!(
            delta.get("codex_home_dir").and_then(serde_json::Value::as_str),
            Some(resolved.home_dir.as_str())
        );
        assert!(!delta.contains_key("codex_os_type"));
    }

    #[test]
    fn runtime_os_and_arch_map_legacy_profiles_safely() {
        let mut mac = CodexIdentity::generate("mac-legacy");
        mac.os_type = "Mac OS".to_owned();
        mac.arch = "arm64".to_owned();
        assert_eq!(mac.runtime_os(), "macos");
        assert_eq!(mac.runtime_arch(), "aarch64");
        assert_eq!(mac.sandbox_name(), "seatbelt");
        assert_eq!(mac.shell_name(), "zsh");

        let mut win = CodexIdentity::generate("win-legacy");
        win.os_type = "Windows".to_owned();
        win.arch = "amd64".to_owned();
        assert_eq!(win.runtime_os(), "windows");
        assert_eq!(win.runtime_arch(), "x86_64");
        assert_eq!(win.sandbox_name(), "windows_sandbox");
    }

    #[test]
    fn extra_round_trip_freezes_every_field() {
        let identity = CodexIdentity::generate("account-a");
        let extra = identity.to_extra();
        assert!(extra.keys().all(|key| key.starts_with("codex_")));
        assert_eq!(CodexIdentity::from_extra(&extra).unwrap(), identity);
    }

    #[test]
    fn upgrading_from_old_client_version_preserves_device_fingerprint() {
        let mut identity = CodexIdentity::generate("account-a");
        identity.installation_id = "11111111-2222-4333-8444-555555555555".to_owned();
        identity.client_version = "0.170.0".to_owned();
        let extra = identity.to_extra();
        assert!(CodexIdentity::from_extra(&extra).is_err());
        let (upgraded, changed) = CodexIdentity::from_extra_upgrading(&extra).unwrap();
        assert!(changed);
        assert_eq!(upgraded.client_version, CODEX_CLIENT_VERSION);
        assert_eq!(upgraded.installation_id, "11111111-2222-4333-8444-555555555555");
        assert_eq!(upgraded.terminal, identity.terminal);
    }

    #[test]
    fn newer_db_version_is_never_downgraded() {
        let mut identity = CodexIdentity::generate("account-future");
        identity.installation_id = "aaaaaaaa-bbbb-4ccc-8ddd-eeeeeeeeeeee".to_owned();
        identity.client_version = "0.180.0".to_owned();
        let extra = identity.to_extra();
        let (parsed, changed) = CodexIdentity::from_extra_upgrading(&extra).unwrap();
        assert!(!changed, "库中版本更高时不得降级");
        assert_eq!(parsed.client_version, "0.180.0");
        assert_eq!(parsed.installation_id, "aaaaaaaa-bbbb-4ccc-8ddd-eeeeeeeeeeee");
        assert_eq!(CodexIdentity::from_extra(&extra).unwrap().client_version, "0.180.0");
    }

    #[test]
    fn resolve_preserving_keeps_existing_installation_id_when_other_fields_missing() {
        let mut extra = serde_json::Map::new();
        extra.insert(
            "codex_installation_id".to_owned(),
            serde_json::Value::String("99999999-8888-4777-8666-555555555555".to_owned()),
        );
        extra.insert(
            "codex_client_version".to_owned(),
            serde_json::Value::String("0.170.0".to_owned()),
        );
        let (resolved, delta) = CodexIdentity::resolve_preserving(&extra, "account-partial");
        assert_eq!(resolved.installation_id, "99999999-8888-4777-8666-555555555555");
        assert_eq!(resolved.client_version, CODEX_CLIENT_VERSION);
        assert!(!delta.contains_key("codex_installation_id"), "已有 installation_id 不应被覆盖");
        assert_eq!(
            delta.get("codex_client_version").and_then(serde_json::Value::as_str),
            Some(CODEX_CLIENT_VERSION)
        );
        assert!(delta.contains_key("codex_os_type"));
        assert!(delta.contains_key("codex_home_dir"));
    }

    #[test]
    fn proxy_region_hint_selects_matching_timezone_and_preserves_explicit_timezone() {
        assert_eq!(
            timezone_for_proxy_hint(Some("http://user-jp01:secret_ny@198.51.100.1:8080"), "s1"),
            "Asia/Tokyo",
            "仅检查 username/host，绝不读取 password 中的线索"
        );
        assert_eq!(
            timezone_for_proxy_hint(Some("http://u:p@us-east-ny02.proxy.example:8080"), "s1"),
            "America/New_York"
        );
        assert_eq!(
            timezone_for_proxy_hint(Some("http://res-lax:p@198.51.100.2:8080"), "s1"),
            "America/Los_Angeles"
        );
        assert_eq!(
            timezone_for_proxy_hint(Some("http://u:p@ord-res.proxy.example:8080"), "s1"),
            "America/Chicago"
        );
        assert_eq!(
            timezone_for_proxy_hint(Some("http://sg-node1:p@198.51.100.3:8080"), "s1"),
            "Asia/Singapore"
        );
        assert_eq!(
            timezone_for_proxy_hint(Some("http://u:p@lon01.proxy.example:8080"), "s1"),
            "Europe/London"
        );
        assert_eq!(
            timezone_for_proxy_hint(Some("http://u:p@fra-de.proxy.example:8080"), "s1"),
            "Europe/Berlin"
        );
        assert_eq!(
            timezone_for_proxy_hint(Some("http://u:p@yvr01.proxy.example:8080"), "s1"),
            "America/Vancouver"
        );
        assert_eq!(
            timezone_for_proxy_hint(Some("http://vancouver-res:p@198.51.100.9:8080"), "s1"),
            "America/Vancouver"
        );
        assert_eq!(
            timezone_for_proxy_hint(Some("http://u:p@tor01.proxy.example:8080"), "s1"),
            "America/Toronto"
        );
        assert_eq!(
            timezone_for_proxy_hint(Some("http://u:p@ams.proxy.example:8080"), "s1"),
            "Europe/Amsterdam"
        );
        assert_eq!(
            timezone_for_proxy_hint(Some("http://u:p@paris.proxy.example:8080"), "s1"),
            "Europe/Paris"
        );
        assert_eq!(
            timezone_for_proxy_hint(Some("http://u:p@tor.proxy.example:8080"), "s1"),
            "America/Toronto"
        );
        assert_eq!(
            timezone_for_proxy_hint(Some("http://u:p@syd.proxy.example:8080"), "s1"),
            "Australia/Sydney"
        );
        // 纯 IP 家宽代理支持通过 URL `#fragment` 标注地区（CONNECT 不发 fragment）
        assert_eq!(
            timezone_for_proxy_hint(Some("https://user:pass@61.13.170.212:443#sg"), "s1"),
            "Asia/Singapore"
        );
        assert_eq!(
            timezone_for_proxy_hint(Some("https://user:pass@130.12.42.165:443#us-west"), "s1"),
            "America/Los_Angeles"
        );
        let no_cue = timezone_for_proxy_hint(Some("http://user123:pass@198.51.100.9:8080"), "s1");
        assert!(DEFAULT_US_TIMEZONES.contains(&no_cue));

        // 已有显式 codex_timezone 不得被代理线索覆盖；但历史 /Users/codex 水印会被替换。
        let mut full = CodexIdentity::generate_for_proxy("acct-full", None);
        full.timezone = "Europe/London".to_owned();
        full.home_dir = "/Users/codex".to_owned();
        let extra = full.to_extra();
        let (resolved, delta) = CodexIdentity::resolve_preserving_with_proxy(
            &extra,
            "acct-full",
            Some("http://u:p@tokyo.proxy.example:8080"),
        );
        assert_eq!(resolved.timezone, "Europe/London");
        assert!(!delta.contains_key("codex_timezone"));
        assert!(!is_watermark_home_dir(&resolved.home_dir));
        assert_eq!(
            delta.get("codex_home_dir").and_then(serde_json::Value::as_str),
            Some(resolved.home_dir.as_str())
        );

        // 缺少 codex_timezone 时按代理线索补齐。
        let mut partial = serde_json::Map::new();
        partial.insert(
            "codex_installation_id".to_owned(),
            serde_json::Value::String("99999999-8888-4777-8666-555555555555".to_owned()),
        );
        let (resolved_jp, delta_jp) = CodexIdentity::resolve_preserving_with_proxy(
            &partial,
            "acct-jp",
            Some("http://u:p@tokyo.proxy.example:8080"),
        );
        assert_eq!(resolved_jp.timezone, "Asia/Tokyo");
        assert_eq!(
            delta_jp.get("codex_timezone").and_then(serde_json::Value::as_str),
            Some("Asia/Tokyo")
        );

        // 缺少 codex_timezone 且纯 IP 代理无线索时，优先采信账号 extra.egress_geo.iana_timezone / extra.timezone
        let mut geo_extra = serde_json::Map::new();
        geo_extra.insert(
            "egress_geo".to_owned(),
            serde_json::json!({"iana_timezone": "Asia/Tokyo"}),
        );
        let (resolved_geo, delta_geo) = CodexIdentity::resolve_preserving_with_proxy(
            &geo_extra,
            "acct-geo-ip",
            Some("http://u:p@198.51.100.10:443"),
        );
        assert_eq!(resolved_geo.timezone, "Asia/Tokyo");
        assert_eq!(
            delta_geo.get("codex_timezone").and_then(serde_json::Value::as_str),
            Some("Asia/Tokyo")
        );

        // 存量 Windows DB 账号若含历史误迁终端 `windows_terminal`，平滑迁回官方真实 `WindowsTerminal`；
        // 同时 `mintty/...` 保持原样不误杀。
        let mut legacy_win = CodexIdentity::generate("legacy-win-term");
        legacy_win.os_type = "Windows".to_owned();
        legacy_win.terminal = "windows_terminal".to_owned();
        let legacy_extra = legacy_win.to_extra();
        let (migrated, mig_delta) = CodexIdentity::resolve_preserving(&legacy_extra, "legacy-win-term");
        assert_eq!(migrated.terminal, "WindowsTerminal");
        assert_eq!(migrated.installation_id, legacy_win.installation_id);
        assert_eq!(
            mig_delta.get("codex_terminal").and_then(serde_json::Value::as_str),
            Some("WindowsTerminal")
        );

        // 存量 macOS DB 账号若含 `aarch64` 或 `codex_desktop`，平滑迁移至 `arm64` 与 `Codex Desktop`
        let mut legacy_mac = CodexIdentity::generate("legacy-mac-arch");
        legacy_mac.os_type = "Mac OS".to_owned();
        legacy_mac.arch = "aarch64".to_owned();
        legacy_mac.originator = "codex_desktop".to_owned();
        let mac_extra = legacy_mac.to_extra();
        let (mac_mig, mac_delta) = CodexIdentity::resolve_preserving(&mac_extra, "legacy-mac-arch");
        assert_eq!(mac_mig.arch, "arm64");
        assert_eq!(mac_mig.runtime_arch(), "aarch64");
        assert_eq!(mac_mig.originator, "Codex Desktop");
        assert_eq!(
            mac_delta.get("codex_arch").and_then(serde_json::Value::as_str),
            Some("arm64")
        );
        assert_eq!(
            mac_delta.get("codex_originator").and_then(serde_json::Value::as_str),
            Some("Codex Desktop")
        );

        // B15：已有冻结的 codex_timezone（如无代理线索导入时落入美区）在账号写入权威 egress_geo.iana_timezone 后必须自动对齐并回写
        let mut frozen = CodexIdentity::generate_for_proxy("acct-tokyo-egress", None);
        frozen.timezone = "America/Los_Angeles".to_owned();
        let mut frozen_extra = frozen.to_extra();
        frozen_extra.insert(
            "egress_geo".to_owned(),
            serde_json::json!({"iana_timezone": "Asia/Tokyo"}),
        );
        let (aligned, aligned_delta) = CodexIdentity::resolve_preserving_with_proxy(
            &frozen_extra,
            "acct-tokyo-egress",
            Some("http://160.21.115.211:443"),
        );
        assert_eq!(aligned.timezone, "Asia/Tokyo");
        assert_eq!(
            aligned_delta
                .get("codex_timezone")
                .and_then(serde_json::Value::as_str),
            Some("Asia/Tokyo")
        );
    }

    #[test]
    fn client_mode_policy_and_account_override_matrix() {
        use super::{
            is_dynamic_client_mode, parse_account_client_mode_override,
            resolve_control_plane_client_mode, resolve_effective_client_mode,
            CodexAccountClientModeOverride, CodexClientModePolicy,
        };

        // 1) 账号覆写解析（含别名、空白、大小写与脏值回退）
        assert_eq!(
            parse_account_client_mode_override(Some("cli")),
            Some(CodexAccountClientModeOverride::Cli)
        );
        assert_eq!(
            parse_account_client_mode_override(Some("  Codex-TUI ")),
            Some(CodexAccountClientModeOverride::Cli)
        );
        assert_eq!(
            parse_account_client_mode_override(Some("desktop")),
            Some(CodexAccountClientModeOverride::Desktop)
        );
        assert_eq!(
            parse_account_client_mode_override(Some("Codex Desktop")),
            Some(CodexAccountClientModeOverride::Desktop)
        );
        assert_eq!(
            parse_account_client_mode_override(Some("dynamic")),
            Some(CodexAccountClientModeOverride::Dynamic)
        );
        assert_eq!(parse_account_client_mode_override(Some("auto")), Some(CodexAccountClientModeOverride::Dynamic));
        assert_eq!(parse_account_client_mode_override(Some("")), None);
        assert_eq!(parse_account_client_mode_override(Some("unknown_mode")), None);
        assert_eq!(parse_account_client_mode_override(None), None);

        let mut win_cli = CodexIdentity::generate("mode-win-cli");
        win_cli.os_type = "Windows".to_owned();
        win_cli.originator = "codex-tui".to_owned();

        let mut mac_desktop = CodexIdentity::generate("mode-mac-desk");
        mac_desktop.os_type = "Mac OS".to_owned();
        mac_desktop.originator = "Codex Desktop".to_owned();

        let mut linux_cli = CodexIdentity::generate("mode-linux-cli");
        linux_cli.os_type = "Ubuntu".to_owned();
        linux_cli.originator = "codex-tui".to_owned();

        // 2) 默认 SingleCli：无论来流是 Desktop 还是 CLI，也无论 base.originator 历史值，一律锁定 Cli
        assert_eq!(
            resolve_effective_client_mode(&win_cli, None, CodexClientModePolicy::SingleCli, CodexClientMode::Desktop),
            CodexClientMode::Cli
        );
        assert_eq!(
            resolve_effective_client_mode(&mac_desktop, None, CodexClientModePolicy::SingleCli, CodexClientMode::Desktop),
            CodexClientMode::Cli
        );
        assert_eq!(
            resolve_control_plane_client_mode(
                &mac_desktop,
                None,
                CodexClientModePolicy::SingleCli,
                Some(CodexClientMode::Desktop)
            ),
            CodexClientMode::Cli
        );

        // 3) SingleCli 下单号覆写 desktop：Windows/macOS 生效（含控制面），但 Linux 依然硬锁 Cli
        assert_eq!(
            resolve_effective_client_mode(
                &win_cli,
                Some(CodexAccountClientModeOverride::Desktop),
                CodexClientModePolicy::SingleCli,
                CodexClientMode::Cli
            ),
            CodexClientMode::Desktop
        );
        assert_eq!(
            resolve_control_plane_client_mode(
                &win_cli,
                Some(CodexAccountClientModeOverride::Desktop),
                CodexClientModePolicy::SingleCli,
                Some(CodexClientMode::Cli)
            ),
            CodexClientMode::Desktop
        );
        assert_eq!(
            resolve_effective_client_mode(
                &linux_cli,
                Some(CodexAccountClientModeOverride::Desktop),
                CodexClientModePolicy::SingleCli,
                CodexClientMode::Desktop
            ),
            CodexClientMode::Cli
        );
        assert_eq!(
            resolve_control_plane_client_mode(
                &linux_cli,
                Some(CodexAccountClientModeOverride::Desktop),
                CodexClientModePolicy::SingleCli,
                Some(CodexClientMode::Desktop)
            ),
            CodexClientMode::Cli
        );

        // 4) LockPerAccount：跟随 base.is_desktop_mode()，不受来流与内存态影响
        assert_eq!(
            resolve_effective_client_mode(&win_cli, None, CodexClientModePolicy::LockPerAccount, CodexClientMode::Desktop),
            CodexClientMode::Cli
        );
        assert_eq!(
            resolve_effective_client_mode(&mac_desktop, None, CodexClientModePolicy::LockPerAccount, CodexClientMode::Cli),
            CodexClientMode::Desktop
        );
        assert_eq!(
            resolve_control_plane_client_mode(
                &mac_desktop,
                None,
                CodexClientModePolicy::LockPerAccount,
                Some(CodexClientMode::Cli)
            ),
            CodexClientMode::Desktop
        );

        // 5) Dynamic：推理跟随来流，控制面跟随 active_runtime；单号覆写 cli 可覆盖全局 Dynamic
        assert!(is_dynamic_client_mode(None, CodexClientModePolicy::Dynamic));
        assert!(!is_dynamic_client_mode(
            Some(CodexAccountClientModeOverride::Cli),
            CodexClientModePolicy::Dynamic
        ));
        assert_eq!(
            resolve_effective_client_mode(&win_cli, None, CodexClientModePolicy::Dynamic, CodexClientMode::Desktop),
            CodexClientMode::Desktop
        );
        assert_eq!(
            resolve_control_plane_client_mode(
                &win_cli,
                None,
                CodexClientModePolicy::Dynamic,
                Some(CodexClientMode::Desktop)
            ),
            CodexClientMode::Desktop
        );
        assert_eq!(
            resolve_effective_client_mode(
                &win_cli,
                Some(CodexAccountClientModeOverride::Cli),
                CodexClientModePolicy::Dynamic,
                CodexClientMode::Desktop
            ),
            CodexClientMode::Cli
        );
    }
}
