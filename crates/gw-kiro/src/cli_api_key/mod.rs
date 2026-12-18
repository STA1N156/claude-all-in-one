//! Kiro CLI 3.9.0 API Key 独立画像；旧客户端画像不共享这里的线上身份。

pub(crate) mod control;
#[cfg(test)]
mod golden_tests;
pub(crate) mod profile;
pub(crate) mod region;
pub(crate) mod wire;

use gw_core::account::Account;

pub(crate) const ORIGIN: &str = "KIRO_CLI";
pub(crate) const EFFECTIVE_PROFILE: &str = "cli_api_key_39";
pub(crate) const DEFAULT_FEATURE_WAIT_MS: u64 = 2000;
pub(crate) const FEATURE_WAIT_KEY: &str = "kiro_cli_api_key_feature_wait_ms";

pub(crate) fn feature_wait(account: &Account) -> std::time::Duration {
    let millis = account
        .extra
        .get(FEATURE_WAIT_KEY)
        .and_then(serde_json::Value::as_u64)
        .unwrap_or(DEFAULT_FEATURE_WAIT_MS);
    std::time::Duration::from_millis(millis)
}

pub(crate) fn validate_config(account: &Account) -> Result<(), String> {
    if !crate::machine_id::is_api_key_credential(account) {
        return Ok(());
    }
    let endpoint = account
        .extra_str(crate::endpoint::ENDPOINT_KEY)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_ascii_lowercase);
    if matches!(
        endpoint.as_deref(),
        Some("legacy" | "runtime" | "q" | "q-rest")
    ) {
        return Err(format!(
            "ksk_ 账号 {} 只能使用 CLI 3.9.0 的 auto/generate/responses 端点；显式 legacy/runtime/q/q-rest 已拒绝",
            account.account_id
        ));
    }
    Ok(())
}

/// CLI39 **控制面**(额度 / 模型目录)错误分类。
///
/// ksk_ 没有 refresh_token,`InvalidRefreshToken` 那种永久禁用理由本身就是错的;而且
/// 控制面 401/403 大量来自区域回落 / 权限面抖动(实抓 GetProfile 全是 400 或无响应)。
/// 所以 401/403 一律按**普通可重试错误 + 诊断**处理,绝不映射 `TokenInvalid`、不停用账号。
pub(crate) fn control_plane_error_kind(status: u16) -> gw_core::error::UpstreamErrorKind {
    use gw_core::error::UpstreamErrorKind;
    match status {
        401 | 403 => {
            tracing::warn!(
                status,
                "CLI39 控制面返回 401/403:按可重试错误处理,只记诊断,不判凭据失效、不停用账号"
            );
            UpstreamErrorKind::Other
        }
        429 => UpstreamErrorKind::RateLimited,
        500..=599 => UpstreamErrorKind::ServerError,
        _ => UpstreamErrorKind::Other,
    }
}

pub(crate) fn warn_system_mode_conflict(account: &Account) {
    let Some(mode) = account
        .extra_str("kiro_system_mode")
        .map(str::trim)
        .filter(|mode| !mode.is_empty())
    else {
        return;
    };
    if mode != "kiro_cli_api_key" {
        tracing::warn!(
            account = %account.account_id,
            configured_mode = mode,
            effective_profile = EFFECTIVE_PROFILE,
            "ksk_ 账号强制使用 CLI 3.9.0 API Key 画像，旧 kiro_system_mode 标签不生效"
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn account(extra: serde_json::Value) -> Account {
        Account {
            account_id: "cli39-test".into(),
            provider: "kiro".into(),
            max_concurrency: 1,
            disabled: false,
            created_at: 0,
            extra: extra.as_object().unwrap().clone().into_iter().collect(),
        }
    }

    #[test]
    fn 只有合法ksk进入新画像且legacy配置明确拒绝() {
        for extra in [
            json!({"kiro_api_key":"ksk_"}),
            json!({"kiro_api_key":"placeholder"}),
            json!({"auth_method":"api_key","refresh_token":"rt"}),
            json!({"refresh_token":"rt"}),
        ] {
            let account = account(extra);
            assert!(!crate::machine_id::is_api_key_credential(&account));
            assert!(validate_config(&account).is_ok());
        }
        for endpoint in ["legacy", "runtime", "q", "q-rest"] {
            let account = account(json!({"kiro_api_key":"ksk_test","kiro_endpoint":endpoint}));
            let error = validate_config(&account).unwrap_err();
            assert!(error.contains("auto/generate/responses"));
        }
        for endpoint in [None, Some("auto"), Some("generate"), Some("responses")] {
            let account = account(json!({"kiro_api_key":"ksk_test","kiro_endpoint":endpoint}));
            assert!(validate_config(&account).is_ok());
        }
    }

    #[test]
    fn feature等待缺省两千毫秒且逐号可配() {
        let default = account(json!({"kiro_api_key":"ksk_test"}));
        assert_eq!(feature_wait(&default).as_millis(), 2000);
        let custom = account(json!({"kiro_api_key":"ksk_test",FEATURE_WAIT_KEY:25}));
        assert_eq!(feature_wait(&custom).as_millis(), 25);
    }
}
