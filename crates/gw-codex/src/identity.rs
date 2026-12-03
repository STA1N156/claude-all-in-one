//! 每个账号冻结一套可持久化的 Codex 设备身份。

use serde_json::{Map, Value};
use sha2::{Digest, Sha256};
use thiserror::Error;
use uuid::Uuid;

use crate::vendor::default_client::codex_user_agent;

pub const CODEX_CLIENT_VERSION: &str = "0.170.0";
pub const DEFAULT_CODEX_ORIGINATOR: &str = "codex-tui";

const EXTRA_PREFIX: &str = "codex_";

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
    timezone: &'static str,
    home_dir: &'static str,
}

const DEVICE_PROFILES: &[DeviceProfile] = &[
    DeviceProfile {
        os_type: "Ubuntu",
        os_version: "22.04",
        arch: "x86_64",
        terminal: "xterm-256color",
        timezone: "Etc/UTC",
        home_dir: "/home/codex",
    },
    DeviceProfile {
        os_type: "Ubuntu",
        os_version: "24.04",
        arch: "x86_64",
        terminal: "VTE/7600",
        timezone: "Asia/Singapore",
        home_dir: "/home/codex",
    },
    DeviceProfile {
        os_type: "Ubuntu",
        os_version: "24.04",
        arch: "aarch64",
        terminal: "xterm-256color",
        timezone: "Etc/UTC",
        home_dir: "/home/codex",
    },
    DeviceProfile {
        os_type: "Mac OS",
        os_version: "15.3.1",
        arch: "arm64",
        terminal: "iTerm.app/3.5.11",
        timezone: "America/Los_Angeles",
        home_dir: "/Users/codex",
    },
    DeviceProfile {
        os_type: "Mac OS",
        os_version: "14.6.1",
        arch: "arm64",
        terminal: "Apple_Terminal/453.1",
        timezone: "Asia/Shanghai",
        home_dir: "/Users/codex",
    },
];

impl CodexIdentity {
    /// 从账号 seed 确定性生成身份，UUID 使用随机版本的位布局但不读取随机数。
    pub fn generate(seed: &str) -> Self {
        let digest = Sha256::digest(format!("gw-codex/device/v1\0{seed}").as_bytes());
        let mut installation_bytes = [0_u8; 16];
        installation_bytes.copy_from_slice(&digest[..16]);
        installation_bytes[6] = (installation_bytes[6] & 0x0f) | 0x40;
        installation_bytes[8] = (installation_bytes[8] & 0x3f) | 0x80;
        let profile = &DEVICE_PROFILES[usize::from(digest[16]) % DEVICE_PROFILES.len()];
        Self {
            installation_id: Uuid::from_bytes(installation_bytes).to_string(),
            originator: DEFAULT_CODEX_ORIGINATOR.to_owned(),
            client_version: CODEX_CLIENT_VERSION.to_owned(),
            os_type: profile.os_type.to_owned(),
            os_version: profile.os_version.to_owned(),
            arch: profile.arch.to_owned(),
            terminal: profile.terminal.to_owned(),
            timezone: profile.timezone.to_owned(),
            home_dir: profile.home_dir.to_owned(),
        }
    }

    pub fn from_extra(extra: &Map<String, Value>) -> Result<Self, IdentityError> {
        let client_version = required_string(extra, "client_version")?;
        if client_version != CODEX_CLIENT_VERSION {
            return Err(IdentityError::UnsupportedField {
                key: "codex_client_version",
                value: client_version,
            });
        }
        Ok(Self {
            installation_id: required_string(extra, "installation_id")?,
            originator: required_string(extra, "originator")?,
            client_version,
            os_type: required_string(extra, "os_type")?,
            os_version: required_string(extra, "os_version")?,
            arch: required_string(extra, "arch")?,
            terminal: required_string(extra, "terminal")?,
            timezone: required_string(extra, "timezone")?,
            home_dir: required_string(extra, "home_dir")?,
        })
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

    /// originator、UA 首段和可选客户端后缀使用同一个产品名。
    pub fn user_agent(&self) -> String {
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
    use super::{CodexIdentity, CODEX_CLIENT_VERSION};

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
        assert!(first.user_agent().starts_with("codex-tui/0.170.0 ("));
    }

    #[test]
    fn extra_round_trip_freezes_every_field() {
        let identity = CodexIdentity::generate("account-a");
        let extra = identity.to_extra();
        assert!(extra.keys().all(|key| key.starts_with("codex_")));
        assert_eq!(CodexIdentity::from_extra(&extra).unwrap(), identity);
    }
}
