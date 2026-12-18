use std::collections::BTreeMap;

use gw_core::account::Account;
use serde_json::Value;
use sha2::{Digest, Sha256};
use thiserror::Error;

use crate::auth::{jwt_email, jwt_expires_at};
use crate::identity::CodexIdentity;

#[derive(Debug, Error)]
pub enum ImportError {
    #[error("Codex 导入 JSON 无效：{0}")]
    Json(#[from] serde_json::Error),
    #[error("Codex 导入缺少字段：{0}")]
    Missing(&'static str),
}

pub fn looks_like_codex_import(input: &str) -> bool {
    let Ok(value) = serde_json::from_str::<Value>(input) else {
        return false;
    };
    if value.get("tokens").is_some() || value.get("token_data").is_some() {
        return true;
    }
    if value
        .get("type")
        .and_then(Value::as_str)
        .is_some_and(|kind| kind == "codex")
    {
        return true;
    }
    value
        .get("accounts")
        .or_else(|| value.get("data").and_then(|data| data.get("accounts")))
        .and_then(Value::as_array)
        .is_some_and(|accounts| {
            accounts.iter().any(|account| {
                account["platform"] == "openai" && account["credentials"]["id_token"].is_string()
            })
        })
}

/// 按稳定上游身份 `(email, chatgpt_account_id)` 生成确定性的本地账号 ID。
///
/// 结果与当次导入批次中是否出现同邮箱多工作区无关：单号导入与批量导入同一个
/// workspace 永远得到同一个 `account_id`，防止同一枚旋转 refresh_token 被拆成两条记录。
pub fn stable_account_id(email: &str, chatgpt_account_id: &str) -> String {
    let slug = account_id_slug(email);
    let workspace = chatgpt_account_id.trim();
    if workspace.is_empty() {
        format!("codex-{slug}")
    } else {
        format!("codex-{slug}-{}", short_hash(workspace))
    }
}

/// 历史单号导入曾生成的无 workspace 后缀 ID（`codex-{slug}`），供导入层匹配存量老记录。
pub fn legacy_account_id(email: &str) -> String {
    format!("codex-{}", account_id_slug(email))
}

pub fn import_accounts(input: &str) -> Result<Vec<Account>, ImportError> {
    import_accounts_with_default_concurrency(input, 1)
}

pub fn import_accounts_with_default_concurrency(
    input: &str,
    default_max_concurrency: usize,
) -> Result<Vec<Account>, ImportError> {
    let value: Value = serde_json::from_str(input)?;
    let mut raws = Vec::new();
    if value.get("tokens").is_some() {
        raws.push(from_codex_auth(&value)?);
    } else if value.get("token_data").is_some() || value.get("access_token").is_some() {
        raws.push(from_cli_proxy(&value)?);
    } else if let Some(accounts) = value
        .get("accounts")
        .or_else(|| value.get("data").and_then(|data| data.get("accounts")))
        .and_then(Value::as_array)
    {
        for account in accounts {
            raws.push(from_sub2api(account)?);
        }
    } else {
        return Err(ImportError::Missing("tokens/token_data/accounts"));
    }
    let max_concurrency = default_max_concurrency.clamp(1, u32::MAX as usize) as u32;
    Ok(raws
        .into_iter()
        .map(|raw| {
            let account_id = stable_account_id(&raw.email, &raw.chatgpt_account_id);
            let mut extra = raw.extra;
            // 导入时立即冻结完整 codex_* 设备身份（结合代理地域线索选择对齐时区），
            // 避免首次刷新/查额度才在内存现算且未落库。
            let proxy_hint = extra.get("proxy").and_then(Value::as_str);
            let identity = CodexIdentity::generate_for_proxy(&account_id, proxy_hint);
            for (k, v) in identity.to_extra() {
                extra.entry(k).or_insert(v);
            }
            Account {
                account_id,
                provider: "codex".to_owned(),
                max_concurrency,
                disabled: false,
                created_at: 0,
                extra,
            }
        })
        .collect())
}

/// 号 ID 里的邮箱段:网关只允许 `[A-Za-z0-9-_.~]` 且总长 ≤ 64(见 admin 的 validate_account_id)。
/// `@` 换成 `.`(保留域名,避免不同域同名邮箱撞号),其他非法字符换成 `-`,统一小写,
/// 截到 48 字符,给 `codex-` 前缀和多 workspace 时的 `-xxxxxxxx` 后缀留位置。
fn account_id_slug(email: &str) -> String {
    let slug: String = email
        .trim()
        .chars()
        .map(|c| match c {
            '@' => '.',
            c if c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | '~') => c.to_ascii_lowercase(),
            _ => '-',
        })
        .collect();
    let trimmed = slug.trim_matches(|c| c == '-' || c == '.');
    let capped: String = trimmed.chars().take(48).collect();
    if capped.is_empty() {
        "unknown".to_owned()
    } else {
        capped
    }
}

struct RawImport {
    email: String,
    chatgpt_account_id: String,
    extra: BTreeMap<String, Value>,
}

fn from_codex_auth(value: &Value) -> Result<RawImport, ImportError> {
    let tokens = &value["tokens"];
    RawImport::new(
        string(tokens, "id_token")?,
        string(tokens, "access_token")?,
        string(tokens, "refresh_token")?,
        string(tokens, "account_id")?,
        value.get("last_refresh").and_then(Value::as_str),
        None,
        None,
    )
}

fn from_cli_proxy(value: &Value) -> Result<RawImport, ImportError> {
    let tokens = value.get("token_data").unwrap_or(value);
    RawImport::new(
        string(tokens, "id_token")?,
        string(tokens, "access_token")?,
        string(tokens, "refresh_token")?,
        string(tokens, "account_id")?,
        value.get("last_refresh").and_then(Value::as_str),
        value.get("proxy_url").and_then(Value::as_str),
        tokens.get("email").and_then(Value::as_str),
    )
}

fn from_sub2api(value: &Value) -> Result<RawImport, ImportError> {
    if value["platform"] != "openai" {
        return Err(ImportError::Missing("platform=openai"));
    }
    let credentials = &value["credentials"];
    RawImport::new(
        string(credentials, "id_token")?,
        string(credentials, "access_token")?,
        string(credentials, "refresh_token")?,
        string(credentials, "account_id")?,
        credentials.get("last_refresh").and_then(Value::as_str),
        value
            .get("extra")
            .and_then(|extra| extra.get("proxy"))
            .and_then(Value::as_str),
        credentials.get("email").and_then(Value::as_str),
    )
}

impl RawImport {
    #[allow(clippy::too_many_arguments)]
    fn new(
        id_token: String,
        access_token: String,
        refresh_token: String,
        chatgpt_account_id: String,
        last_refresh: Option<&str>,
        proxy: Option<&str>,
        email: Option<&str>,
    ) -> Result<Self, ImportError> {
        let email = email
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(ToOwned::to_owned)
            .or_else(|| jwt_email(&id_token).map(|value| value.trim().to_owned()))
            .filter(|value| !value.is_empty())
            .ok_or(ImportError::Missing("email"))?;
        let expires_at = jwt_expires_at(&access_token).ok_or(ImportError::Missing("JWT exp"))?;
        let plan_type = crate::auth::jwt_plan_type(&id_token)
            .or_else(|| crate::auth::jwt_plan_type(&access_token));
        let mut extra = BTreeMap::from([
            ("id_token".to_owned(), Value::String(id_token)),
            ("access_token".to_owned(), Value::String(access_token)),
            ("refresh_token".to_owned(), Value::String(refresh_token)),
            (
                "chatgpt_account_id".to_owned(),
                Value::String(chatgpt_account_id.clone()),
            ),
            ("email".to_owned(), Value::String(email.clone())),
            ("expires_at".to_owned(), Value::String(expires_at)),
            (
                "last_refresh".to_owned(),
                Value::String(last_refresh.map(str::trim).unwrap_or_default().to_owned()),
            ),
            (
                "proxy".to_owned(),
                Value::String(proxy.map(str::trim).unwrap_or_default().to_owned()),
            ),
        ]);
        if let Some(plan) = plan_type {
            let title = crate::quota::plan_display_name(&plan);
            extra.insert("plan_type".to_owned(), Value::String(plan));
            extra.insert("subscription_title".to_owned(), Value::String(title));
        }
        Ok(Self {
            email,
            chatgpt_account_id,
            extra,
        })
    }
}

fn string(value: &Value, key: &'static str) -> Result<String, ImportError> {
    value
        .get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|trimmed| !trimmed.is_empty())
        .map(ToOwned::to_owned)
        .ok_or(ImportError::Missing(key))
}

fn short_hash(value: &str) -> String {
    Sha256::digest(value.as_bytes())[..4]
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

#[cfg(test)]
mod tests {
    #[test]
    fn 号_id_去掉邮箱里的非法字符且不超长() {
        assert_eq!(super::account_id_slug("Alice48@GMX.com"), "alice48.gmx.com");
        assert_eq!(super::account_id_slug("a+b c@x.io"), "a-b-c.x.io");
        let long = format!("{}@example.com", "x".repeat(80));
        let id = format!("codex-{}-{}", super::account_id_slug(&long), "deadbeef");
        assert!(id.len() <= 64, "{}", id.len());
        assert!(id.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~')));
    }

    use super::*;
    use base64::engine::general_purpose::URL_SAFE_NO_PAD;
    use base64::Engine;

    fn jwt(email: &str) -> String {
        let payload =
            URL_SAFE_NO_PAD.encode(format!("{{\"email\":\"{email}\",\"exp\":1763424000}}"));
        format!("x.{payload}.x")
    }

    #[test]
    fn imports_codex_auth_json() {
        let input = serde_json::json!({
            "tokens": {
                "id_token": jwt("a@example.com"),
                "access_token": jwt("a@example.com"),
                "refresh_token": "rt",
                "account_id": "acct-a"
            },
            "last_refresh": "2026-01-01T00:00:00Z"
        })
        .to_string();
        assert!(looks_like_codex_import(&input));
        let accounts = import_accounts(&input).unwrap();
        assert_eq!(
            accounts[0].account_id,
            stable_account_id("a@example.com", "acct-a")
        );
        assert!(accounts[0].account_id.starts_with("codex-a.example.com-"));
        assert_eq!(legacy_account_id("a@example.com"), "codex-a.example.com");
        assert_eq!(accounts[0].max_concurrency, 1);
        assert_eq!(accounts[0].extra_str("chatgpt_account_id"), Some("acct-a"));
        assert_eq!(accounts[0].extra_str("email"), Some("a@example.com"));
        assert_eq!(
            accounts[0].extra_str("expires_at"),
            Some("2025-11-18T00:00:00Z")
        );
        let extra_map: serde_json::Map<String, Value> = accounts[0]
            .extra
            .iter()
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        let frozen = CodexIdentity::from_extra(&extra_map).expect("导入即冻结完整 codex_* 身份");
        assert_eq!(frozen.client_version, crate::identity::CODEX_CLIENT_VERSION);
        assert!(matches!(frozen.runtime_os(), "macos" | "windows"));
        assert!(frozen.supports_desktop());
    }

    #[test]
    fn imports_cli_proxy_format() {
        let input = serde_json::json!({
            "type": "codex",
            "token_data": {
                "id_token": jwt("b@example.com"),
                "access_token": jwt("b@example.com"),
                "refresh_token": "rt-b",
                "account_id": "acct-b",
                "email": "b@example.com"
            },
            "proxy_url": "http://127.0.0.1:8080"
        })
        .to_string();
        let accounts = import_accounts(&input).unwrap();
        assert_eq!(
            accounts[0].extra_str("proxy"),
            Some("http://127.0.0.1:8080")
        );
    }

    #[test]
    fn imports_sub2api_and_distinguishes_workspaces() {
        let input = serde_json::json!({
            "accounts": [
                {"platform": "openai", "credentials": {"id_token": jwt("a@example.com"), "access_token": jwt("a@example.com"), "refresh_token": "r1", "account_id": "acct-1"}},
                {"platform": "openai", "credentials": {"id_token": jwt("a@example.com"), "access_token": jwt("a@example.com"), "refresh_token": "r2", "account_id": "acct-2"}}
            ]
        })
        .to_string();
        let accounts = import_accounts(&input).unwrap();
        assert_eq!(accounts.len(), 2);
        assert!(accounts[0].account_id.starts_with("codex-a.example.com-"));
        assert_ne!(accounts[0].account_id, accounts[1].account_id);
    }

    #[test]
    fn single_and_multi_workspace_batch_produce_identical_account_id() {
        let single = serde_json::json!({
            "tokens": {
                "id_token": jwt("a@example.com"),
                "access_token": jwt("a@example.com"),
                "refresh_token": "r1",
                "account_id": "acct-1"
            }
        })
        .to_string();
        let batch = serde_json::json!({
            "accounts": [
                {"platform": "openai", "credentials": {"id_token": jwt("a@example.com"), "access_token": jwt("a@example.com"), "refresh_token": "r1", "account_id": "acct-1"}},
                {"platform": "openai", "credentials": {"id_token": jwt("a@example.com"), "access_token": jwt("a@example.com"), "refresh_token": "r2", "account_id": "acct-2"}}
            ]
        })
        .to_string();
        let single_accounts = import_accounts(&single).unwrap();
        let batch_accounts = import_accounts(&batch).unwrap();
        assert_eq!(single_accounts[0].account_id, batch_accounts[0].account_id);
        assert_eq!(
            single_accounts[0].account_id,
            stable_account_id("a@example.com", "acct-1")
        );
    }

    #[test]
    fn import_with_default_concurrency_honors_setting_and_clamps_zero() {
        let input = serde_json::json!({
            "tokens": {
                "id_token": jwt("c@example.com"),
                "access_token": jwt("c@example.com"),
                "refresh_token": "rt-c",
                "account_id": "acct-c"
            }
        })
        .to_string();
        let configured = import_accounts_with_default_concurrency(&input, 4).unwrap();
        assert_eq!(configured[0].max_concurrency, 4);
        let clamped = import_accounts_with_default_concurrency(&input, 0).unwrap();
        assert_eq!(clamped[0].max_concurrency, 1);
    }

    #[test]
    fn import_extracts_plan_type_and_subscription_title_from_jwt() {
        let payload = URL_SAFE_NO_PAD.encode(
            r#"{"email":"plus@example.com","https://api.openai.com/auth":{"chatgpt_plan_type":"prolite"},"exp":1763424000}"#,
        );
        let id_tok = format!("x.{payload}.x");
        let input = serde_json::json!({
            "tokens": {
                "id_token": id_tok,
                "access_token": jwt("plus@example.com"),
                "refresh_token": "rt-p",
                "account_id": "acct-p"
            }
        })
        .to_string();
        let accounts = import_accounts(&input).unwrap();
        assert_eq!(accounts[0].extra_str("plan_type"), Some("prolite"));
        assert_eq!(accounts[0].extra_str("subscription_title"), Some("Pro"));
    }

    #[test]
    fn import_trims_padded_tokens_and_rejects_whitespace_only_refresh_token() {
        let id_tok = jwt("pad@example.com");
        let access_tok = jwt("pad@example.com");
        let padded = serde_json::json!({
            "tokens": {
                "id_token": format!("  {id_tok}\t"),
                "access_token": format!("\n{access_tok}  "),
                "refresh_token": "  rt-same \r\n",
                "account_id": " acct-pad "
            },
            "last_refresh": " 2026-01-01T00:00:00Z "
        })
        .to_string();
        let accounts = import_accounts(&padded).unwrap();
        assert_eq!(
            accounts[0].account_id,
            stable_account_id("pad@example.com", "acct-pad")
        );
        assert_eq!(accounts[0].extra_str("id_token"), Some(id_tok.as_str()));
        assert_eq!(
            accounts[0].extra_str("access_token"),
            Some(access_tok.as_str())
        );
        assert_eq!(accounts[0].extra_str("refresh_token"), Some("rt-same"));
        assert_eq!(
            accounts[0].extra_str("chatgpt_account_id"),
            Some("acct-pad")
        );
        assert_eq!(
            accounts[0].extra_str("last_refresh"),
            Some("2026-01-01T00:00:00Z")
        );

        let blank_rt = serde_json::json!({
            "tokens": {
                "id_token": id_tok,
                "access_token": access_tok,
                "refresh_token": "   \t\n ",
                "account_id": "acct-pad"
            }
        })
        .to_string();
        assert!(matches!(
            import_accounts(&blank_rt),
            Err(ImportError::Missing("refresh_token"))
        ));
    }

    #[test]
    fn import_freezes_proxy_region_timezone_and_clean_home_dir() {
        let input = serde_json::json!({
            "type": "codex",
            "token_data": {
                "id_token": jwt("jp@example.com"),
                "access_token": jwt("jp@example.com"),
                "refresh_token": "rt-jp",
                "account_id": "acct-jp",
                "email": "jp@example.com"
            },
            "proxy_url": "http://res-tokyo:secret@198.51.100.8:8080"
        })
        .to_string();
        let accounts = import_accounts(&input).unwrap();
        assert_eq!(accounts[0].extra_str("codex_timezone"), Some("Asia/Tokyo"));
        let home = accounts[0].extra_str("codex_home_dir").unwrap();
        assert!(!crate::identity::is_watermark_home_dir(home));
    }
}
