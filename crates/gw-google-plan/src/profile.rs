//! 白名单客户端身份配置（默认对齐 OpenCode v2.6.3，支持环境变量覆盖）。

use std::fmt;

use gw_core::account::Account;

pub const DEFAULT_PROFILE_ID: &str = "opencode";

/// OpenCode 2.6.3 内置的 Google Desktop OAuth 客户端（RFC 8252 §8.5 公开桌面客户端）。
const OPENCODE_CLIENT_ID: &str =
    "680186431664-n77kagmc2shlutibutg718vdv027dpl1.apps.googleusercontent.com";
const OPENCODE_USER_AGENT: &str = "opencode/2.6.3";

#[derive(Clone, PartialEq, Eq)]
pub struct ClientProfile {
    pub id: String,
    pub client_id: String,
    pub client_secret: String,
    pub user_agent: String,
}

impl fmt::Debug for ClientProfile {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ClientProfile")
            .field("id", &self.id)
            .field("client_id", &self.client_id)
            .field("client_secret", &"[REDACTED]")
            .field("user_agent", &self.user_agent)
            .finish()
    }
}

impl ClientProfile {
    /// 内置默认 `opencode` profile（不受自定义 `GOOGLE_PLAN_PROFILE_ID` 覆写）。
    pub fn builtin_opencode() -> Self {
        Self {
            id: DEFAULT_PROFILE_ID.to_string(),
            client_id: OPENCODE_CLIENT_ID.to_string(),
            client_secret: non_empty_env("GOOGLE_PLAN_CLIENT_SECRET").unwrap_or_default(),
            user_agent: OPENCODE_USER_AGENT.to_string(),
        }
    }

    /// 严格解析默认 profile：拒绝半配置环境变量（例如仅配置 `CLIENT_ID` 或 `CLIENT_SECRET` 之一、
    /// 配置非 opencode 的 `PROFILE_ID` 却未配置成对凭据、或仅配异构 `USER_AGENT` 导致与内置 `client_id` 矛盾）。
    pub fn try_default_profile() -> Result<Self, String> {
        Self::default_profile_with_env_checked(
            non_empty_env("GOOGLE_PLAN_PROFILE_ID"),
            non_empty_env("GOOGLE_PLAN_CLIENT_ID"),
            non_empty_env("GOOGLE_PLAN_CLIENT_SECRET"),
            non_empty_env("GOOGLE_PLAN_USER_AGENT"),
        )
    }

    /// 默认 profile：先看环境变量覆写，未配置则用内置 `opencode`。
    /// 若环境变量存在半配置冲突，记 error 日志并安全回落内置 `opencode`（绝不拼出矛盾的 `client_id` + `User-Agent`）。
    pub fn default_profile() -> Self {
        match Self::try_default_profile() {
            Ok(p) => p,
            Err(e) => {
                tracing::error!(error = %e, "google-plan 客户端环境变量半配置冲突，回落内置 opencode profile");
                Self::builtin_opencode()
            }
        }
    }

    fn default_profile_with_env_checked(
        env_profile_id: Option<String>,
        env_client_id: Option<String>,
        env_client_secret: Option<String>,
        env_ua: Option<String>,
    ) -> Result<Self, String> {
        match (env_client_id, env_client_secret) {
            (Some(client_id), Some(client_secret)) => {
                let id = env_profile_id.unwrap_or_else(|| DEFAULT_PROFILE_ID.to_string());
                let is_opencode_id = id.eq_ignore_ascii_case(DEFAULT_PROFILE_ID);
                let user_agent = match env_ua {
                    Some(ua) => ua,
                    None if is_opencode_id => OPENCODE_USER_AGENT.to_string(),
                    None => {
                        return Err(format!(
                            "自定义 GOOGLE_PLAN_PROFILE_ID='{id}' 必须同时配置 GOOGLE_PLAN_USER_AGENT"
                        ));
                    }
                };
                Ok(Self {
                    id,
                    client_id,
                    client_secret,
                    user_agent,
                })
            }
            (Some(_), None) | (None, Some(_)) => Err(
                "GOOGLE_PLAN_CLIENT_ID 与 GOOGLE_PLAN_CLIENT_SECRET 必须成对配置，禁止半配置"
                    .to_string(),
            ),
            (None, None) => {
                if let Some(pid) = env_profile_id.as_deref() {
                    if !pid.eq_ignore_ascii_case(DEFAULT_PROFILE_ID) {
                        return Err(format!(
                            "自定义 GOOGLE_PLAN_PROFILE_ID='{pid}' 缺少成对的 GOOGLE_PLAN_CLIENT_ID / GOOGLE_PLAN_CLIENT_SECRET"
                        ));
                    }
                }
                let user_agent = match env_ua {
                    Some(ua) => {
                        if !ua.to_ascii_lowercase().starts_with("opencode/") {
                            return Err(format!(
                                "未配置自定义 CLIENT_ID/CLIENT_SECRET 时禁止将 GOOGLE_PLAN_USER_AGENT 设为非 opencode 身份 ('{ua}')"
                            ));
                        }
                        ua
                    }
                    None => OPENCODE_USER_AGENT.to_string(),
                };
                Ok(Self {
                    id: DEFAULT_PROFILE_ID.to_string(),
                    client_id: OPENCODE_CLIENT_ID.to_string(),
                    client_secret: non_empty_env("GOOGLE_PLAN_CLIENT_SECRET").unwrap_or_default(),
                    user_agent,
                })
            }
        }
    }

    /// 严格按名字解析 profile（fail-closed）：
    /// - `None`/空，或与当前自定义 `GOOGLE_PLAN_PROFILE_ID` 一致时，返回 `try_default_profile()`；
    /// - 显式请求 `"opencode"` 时返回内置 `opencode`（若默认即为 `"opencode"` 则沿用默认）；
    /// - 其余未知名称一律返回 `Err`，绝不静默回退默认身份。
    pub fn try_by_name(name: Option<&str>) -> Result<Self, String> {
        let def = Self::try_default_profile()?;
        Self::try_by_name_with_default(name, def)
    }

    /// 兼容入口：未知名称时打 warn 日志并回退默认；新调用方请优先使用 fail-closed 的 [`Self::try_by_name`]。
    pub fn by_name(name: Option<&str>) -> Self {
        let def = Self::default_profile();
        match Self::try_by_name_with_default(name, def.clone()) {
            Ok(p) => p,
            Err(e) => {
                tracing::warn!(error = %e, "未知 client_profile，请迁移调用方至 ClientProfile::try_by_name");
                if def.id.eq_ignore_ascii_case(DEFAULT_PROFILE_ID) {
                    def
                } else {
                    Self::builtin_opencode()
                }
            }
        }
    }

    fn try_by_name_with_default(name: Option<&str>, def: Self) -> Result<Self, String> {
        match name.map(str::trim).filter(|s| !s.is_empty()) {
            None => Ok(def),
            Some(req) if def.id.eq_ignore_ascii_case(req) => Ok(def),
            Some(req) if req.eq_ignore_ascii_case(DEFAULT_PROFILE_ID) => Ok(Self::builtin_opencode()),
            Some(unknown) => Err(format!("未知的 google-plan client_profile: '{unknown}'")),
        }
    }

    /// 严格按账号 `extra` 解析客户端身份（未知 `client_profile` 或半配置环境变量一律 fail-closed）。
    pub fn try_for_account(account: &Account) -> Result<Self, String> {
        let mut p = Self::try_by_name(account.extra_str("client_profile"))?;
        if let Some(cid) = account.extra_str("client_id").map(str::trim).filter(|s| !s.is_empty()) {
            p.client_id = cid.to_string();
        }
        if let Some(cs) = account.extra_str("client_secret").map(str::trim).filter(|s| !s.is_empty()) {
            p.client_secret = cs.to_string();
        }
        if let Some(ua) = account.extra_str("user_agent").map(str::trim).filter(|s| !s.is_empty()) {
            p.user_agent = ua.to_string();
        }
        Ok(p)
    }

    /// 按账号 `extra` 解析该号绑定的客户端身份（兼容旧调用方；内部路径请使用 [`Self::try_for_account`]）。
    pub fn for_account(account: &Account) -> Self {
        let mut p = Self::by_name(account.extra_str("client_profile"));
        if let Some(cid) = account.extra_str("client_id").map(str::trim).filter(|s| !s.is_empty()) {
            p.client_id = cid.to_string();
        }
        if let Some(cs) = account.extra_str("client_secret").map(str::trim).filter(|s| !s.is_empty()) {
            p.client_secret = cs.to_string();
        }
        if let Some(ua) = account.extra_str("user_agent").map(str::trim).filter(|s| !s.is_empty()) {
            p.user_agent = ua.to_string();
        }
        p
    }

    /// 该 profile 是否同时使用当前默认号池的 `client_id` 与 `client_secret`
    /// （用于隔离单号自定义 `client_id` 或 `client_secret` 拼写错误，防止误触发全池熔断）。
    pub fn is_default_client(&self) -> bool {
        let def = Self::default_profile();
        self.client_id == def.client_id && self.client_secret == def.client_secret
    }
}

fn non_empty_env(key: &str) -> Option<String> {
    std::env::var(key)
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn debug_impl_redacts_client_secret() {
        let mut p = ClientProfile::builtin_opencode();
        p.client_secret = "test-only-profile-secret".into();
        let dbg = format!("{p:?}");
        assert!(!dbg.contains(&p.client_secret), "Debug must redact client_secret: {dbg}");
        assert!(dbg.contains("[REDACTED]"));
        assert!(dbg.contains(&p.client_id));
    }

    #[test]
    fn custom_profile_id_only_overrides_none_or_matching_name_and_rejects_unknown() {
        let custom = ClientProfile::default_profile_with_env_checked(
            Some("partner-cli".into()),
            Some("custom-cid".into()),
            Some("custom-sec".into()),
            Some("partner/1.0".into()),
        )
        .expect("valid custom profile");
        assert_eq!(custom.id, "partner-cli");

        // None -> custom default
        assert_eq!(
            ClientProfile::try_by_name_with_default(None, custom.clone()).unwrap(),
            custom
        );
        // Matching custom id (case-insensitive) -> custom
        assert_eq!(
            ClientProfile::try_by_name_with_default(Some("Partner-CLI"), custom.clone()).unwrap(),
            custom
        );
        // Explicit "opencode" -> built-in opencode (not hijacked by custom profile!)
        let oc = ClientProfile::try_by_name_with_default(Some("opencode"), custom.clone()).unwrap();
        assert_eq!(oc, ClientProfile::builtin_opencode());
        assert_eq!(oc.client_id, OPENCODE_CLIENT_ID);
        // Unknown name -> fail-closed Err!
        assert!(
            ClientProfile::try_by_name_with_default(Some("other"), custom).is_err(),
            "unknown client_profile must fail closed"
        );
    }

    #[test]
    fn half_configured_env_vars_are_rejected() {
        // Only CLIENT_ID without CLIENT_SECRET
        assert!(ClientProfile::default_profile_with_env_checked(
            None,
            Some("cid-only".into()),
            None,
            Some("partner/1.0".into()),
        )
        .is_err());
        // Only CLIENT_SECRET without CLIENT_ID
        assert!(ClientProfile::default_profile_with_env_checked(
            None,
            None,
            Some("sec-only".into()),
            None,
        )
        .is_err());
        // Custom PROFILE_ID without credentials
        assert!(ClientProfile::default_profile_with_env_checked(
            Some("partner-cli".into()),
            None,
            None,
            Some("partner/1.0".into()),
        )
        .is_err());
        // Custom PROFILE_ID with credentials but missing USER_AGENT
        assert!(ClientProfile::default_profile_with_env_checked(
            Some("partner-cli".into()),
            Some("cid".into()),
            Some("sec".into()),
            None,
        )
        .is_err());
        // Non-opencode USER_AGENT with default opencode credentials
        assert!(ClientProfile::default_profile_with_env_checked(
            None,
            None,
            None,
            Some("other-cli/1.0".into()),
        )
        .is_err());
        // OpenCode version bump USER_AGENT with default opencode credentials is allowed
        let bumped = ClientProfile::default_profile_with_env_checked(
            None,
            None,
            None,
            Some("opencode/2.7.0".into()),
        )
        .expect("opencode version bump allowed");
        assert_eq!(bumped.user_agent, "opencode/2.7.0");
    }

    #[test]
    fn unset_or_opencode_profile_id_allows_opencode_override() {
        let overridden_oc = ClientProfile::default_profile_with_env_checked(
            None,
            Some("override-cid".into()),
            Some("override-sec".into()),
            Some("opencode/3.0".into()),
        )
        .expect("valid override");
        assert_eq!(overridden_oc.id, "opencode");
        assert_eq!(
            ClientProfile::try_by_name_with_default(Some("opencode"), overridden_oc.clone())
                .unwrap(),
            overridden_oc
        );
        assert_eq!(
            ClientProfile::try_by_name_with_default(None, overridden_oc.clone()).unwrap(),
            overridden_oc
        );

        let explicit_oc = ClientProfile::default_profile_with_env_checked(
            Some("opencode".into()),
            Some("override-cid".into()),
            Some("override-sec".into()),
            None,
        )
        .expect("valid explicit opencode");
        assert_eq!(
            ClientProfile::try_by_name_with_default(Some("opencode"), explicit_oc.clone()).unwrap(),
            explicit_oc
        );
    }

    #[test]
    fn is_default_client_requires_both_client_id_and_client_secret() {
        let def = ClientProfile::default_profile();
        assert!(def.is_default_client());

        let mut custom_ua = def.clone();
        custom_ua.user_agent = "custom-ua/1.0".into();
        assert!(custom_ua.is_default_client());

        let mut custom_cid = def.clone();
        custom_cid.client_id = "typo-client-id".into();
        assert!(
            !custom_cid.is_default_client(),
            "custom client_id must not be treated as default client"
        );

        let mut custom_secret = def.clone();
        custom_secret.client_secret = "fixture-profile-secret".into();
        assert!(
            !custom_secret.is_default_client(),
            "custom client_secret must not be treated as default client"
        );
    }
}
