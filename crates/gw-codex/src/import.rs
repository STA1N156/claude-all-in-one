use std::collections::{BTreeMap, HashMap};

use gw_core::account::Account;
use serde_json::Value;
use sha2::{Digest, Sha256};
use thiserror::Error;

use crate::auth::{jwt_email, jwt_expires_at};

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

pub fn import_accounts(input: &str) -> Result<Vec<Account>, ImportError> {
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
    let mut email_counts = HashMap::new();
    for raw in &raws {
        *email_counts.entry(raw.email.clone()).or_insert(0_usize) += 1;
    }
    Ok(raws
        .into_iter()
        .map(|raw| {
            let suffix = if email_counts.get(&raw.email).copied() == Some(1) {
                String::new()
            } else {
                format!("-{}", short_hash(&raw.chatgpt_account_id))
            };
            Account {
                account_id: format!("codex-{}{suffix}", account_id_slug(&raw.email)),
                provider: "codex".to_owned(),
                max_concurrency: 2,
                disabled: false,
                created_at: 0,
                extra: raw.extra,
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
            .map(ToOwned::to_owned)
            .or_else(|| jwt_email(&id_token))
            .ok_or(ImportError::Missing("email"))?;
        let expires_at = jwt_expires_at(&access_token).ok_or(ImportError::Missing("JWT exp"))?;
        let extra = BTreeMap::from([
            ("id_token".to_owned(), Value::String(id_token)),
            ("access_token".to_owned(), Value::String(access_token)),
            ("refresh_token".to_owned(), Value::String(refresh_token)),
            (
                "chatgpt_account_id".to_owned(),
                Value::String(chatgpt_account_id.clone()),
            ),
            ("expires_at".to_owned(), Value::String(expires_at)),
            (
                "last_refresh".to_owned(),
                Value::String(last_refresh.unwrap_or_default().to_owned()),
            ),
            (
                "proxy".to_owned(),
                Value::String(proxy.unwrap_or_default().to_owned()),
            ),
        ]);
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
        assert_eq!(accounts[0].account_id, "codex-a.example.com");
        assert_eq!(accounts[0].extra_str("chatgpt_account_id"), Some("acct-a"));
        assert_eq!(
            accounts[0].extra_str("expires_at"),
            Some("2025-11-18T00:00:00Z")
        );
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
}
