use std::collections::BTreeMap;

use gw_core::account::Account;
use serde_json::Value;
use sha2::{Digest, Sha256};
use thiserror::Error;

use crate::auth::format_unix_utc;
use crate::config::DEFAULT_WS_PATH;

#[derive(Debug, Error)]
pub enum ImportError {
    #[error("Quick 导入 JSON 无效：{0}")]
    Json(#[from] serde_json::Error),
    #[error("Quick 导入第 {index} 条缺少字段：{field}")]
    Missing { index: usize, field: &'static str },
    #[error("Quick 导入第 {index} 条 account_id 非法")]
    AccountId { index: usize },
}

pub fn looks_like_quick_import(input: &str) -> bool {
    serde_json::from_str::<Value>(input)
        .ok()
        .is_some_and(|value| root_looks_like_quick(&value))
}

fn root_looks_like_quick(value: &Value) -> bool {
    match value {
        Value::Array(items) => items.iter().any(root_looks_like_quick),
        Value::Object(map) => {
            map.get("type").and_then(Value::as_str) == Some("quick")
                || map.get("provider").and_then(Value::as_str) == Some("quick")
                || (map.contains_key("upstream") && map.contains_key("session"))
                || map
                    .get("accounts")
                    .and_then(Value::as_array)
                    .is_some_and(|items| items.iter().any(root_looks_like_quick))
        }
        _ => false,
    }
}

pub fn import_accounts(input: &str) -> Result<Vec<Account>, ImportError> {
    let root: Value = serde_json::from_str(input)?;
    let items: Vec<&Value> = match &root {
        Value::Array(items) => items.iter().collect(),
        Value::Object(map) => match map.get("accounts").and_then(Value::as_array) {
            Some(items) => items.iter().collect(),
            None => vec![&root],
        },
        _ => Vec::new(),
    };
    if items.is_empty() {
        return Err(ImportError::Missing {
            index: 1,
            field: "accounts/upstream+session",
        });
    }
    items
        .iter()
        .enumerate()
        .map(|(index, item)| import_one(item, index + 1))
        .collect()
}

fn import_one(value: &Value, index: usize) -> Result<Account, ImportError> {
    let object = value.as_object().ok_or(ImportError::Missing {
        index,
        field: "账号对象",
    })?;
    let upstream = object.get("upstream").unwrap_or(value);
    let session = object.get("session").unwrap_or(value);
    let client = upstream.get("client").unwrap_or(upstream);
    let tokens = upstream.get("tokens").unwrap_or(upstream);

    let access_token = pick(session, &["jwt", "id_token", "access_token"])
        .or_else(|| pick(tokens, &["access_token", "accessToken"]))
        .ok_or(ImportError::Missing {
            index,
            field: "access_token",
        })?;
    let refresh_token =
        pick(tokens, &["refresh_token", "refreshToken"]).ok_or(ImportError::Missing {
            index,
            field: "refresh_token",
        })?;
    let client_id = pick(client, &["client_id", "clientId"]).ok_or(ImportError::Missing {
        index,
        field: "client_id",
    })?;
    let client_secret =
        pick(client, &["client_secret", "clientSecret"]).ok_or(ImportError::Missing {
            index,
            field: "client_secret",
        })?;
    let actor_arn = pick(session, &["actor_arn", "actorArn"]).ok_or(ImportError::Missing {
        index,
        field: "actor_arn",
    })?;
    let ws_host = pick(session, &["ws_host", "wsHost"]).ok_or(ImportError::Missing {
        index,
        field: "ws_host",
    })?;
    let tenant_url = pick(session, &["tenant_url", "tenantUrl"]).ok_or(ImportError::Missing {
        index,
        field: "tenant_url",
    })?;
    let surface = pick(session, &["surface", "surfaceType"])
        .unwrap_or_else(|| "QUICK_WORK_DESKTOP_WINDOWS".to_owned());
    // 文本工具模式不需要 outpost；有就留着，方便切回 MCP 模式。
    let outpost_id = pick(value, &["outpost_id", "outpostId"])
        .or_else(|| pick(session, &["outpost_id", "outpostId"]));
    let region = pick(upstream, &["region"]).unwrap_or_else(|| "us-east-1".to_owned());
    let ws_path =
        pick(session, &["ws_path", "wsPath"]).unwrap_or_else(|| DEFAULT_WS_PATH.to_owned());

    let identity_hash = short_hash(&actor_arn);
    let account_id = object
        .get("account_id")
        .and_then(Value::as_str)
        .map(str::to_owned)
        .unwrap_or_else(|| format!("quick-{identity_hash}"));
    if !valid_account_id(&account_id) {
        return Err(ImportError::AccountId { index });
    }

    let mut extra = BTreeMap::from([
        ("access_token".to_owned(), Value::String(access_token)),
        ("refresh_token".to_owned(), Value::String(refresh_token)),
        ("client_id".to_owned(), Value::String(client_id)),
        ("client_secret".to_owned(), Value::String(client_secret)),
        ("actor_arn".to_owned(), Value::String(actor_arn.clone())),
        ("surface".to_owned(), Value::String(surface)),
        ("ws_host".to_owned(), Value::String(ws_host)),
        ("ws_path".to_owned(), Value::String(ws_path)),
        ("tenant_url".to_owned(), Value::String(tenant_url)),
        ("region".to_owned(), Value::String(region)),
        (
            "user_id".to_owned(),
            Value::String(format!("quick:{}", short_hash(&actor_arn))),
        ),
    ]);
    if let Some(outpost_id) = outpost_id {
        extra.insert("outpost_id".to_owned(), Value::String(outpost_id));
    }
    if let Some(user_info) = upstream.get("user_info") {
        extra.insert("user_info".to_owned(), user_info.clone());
    }
    if let Some(expires_at) = session
        .get("usable_until")
        .and_then(Value::as_i64)
        .map(format_unix_utc)
        .or_else(|| pick(value, &["expires_at"]))
    {
        extra.insert("expires_at".to_owned(), Value::String(expires_at));
    }
    if let Some(proxy) = pick(value, &["proxy"]) {
        extra.insert("proxy".to_owned(), Value::String(proxy));
    }
    if let Some(tools) = object.get("quick_tools").or_else(|| object.get("tools")) {
        extra.insert("quick_tools".to_owned(), tools.clone());
    }

    Ok(Account {
        account_id,
        provider: "quick".to_owned(),
        max_concurrency: 1,
        disabled: false,
        created_at: 0,
        extra,
    })
}

fn pick(value: &Value, keys: &[&str]) -> Option<String> {
    keys.iter().find_map(|key| {
        value
            .get(*key)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|text| !text.is_empty())
            .map(ToOwned::to_owned)
    })
}

fn short_hash(value: &str) -> String {
    Sha256::digest(value.as_bytes())[..8]
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

fn valid_account_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 64
        && id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~'))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn fake_import() -> String {
        json!({
            "upstream": {
                "client": {"client_id":"fake-client","client_secret":"fake-secret"},
                "tokens": {"access_token":"fake-access","refresh_token":"fake-refresh"},
                "region": "us-east-1",
                "user_info": {"name":"测试用户"}
            },
            "session": {
                "jwt":"fake-access",
                "actor_arn":"fake-actor",
                "ws_host":"cell.dp.appintegrations.us-east-1.prod.plato.ai.aws.dev",
                "tenant_url":"https://tenant.us-east-1.enterprise.quick.aws.com",
                "surface":"QUICK_WORK_DESKTOP_WINDOWS",
                "usable_until": 1_700_000_000
            },
            "outpost_id":"fake-outpost"
        })
        .to_string()
    }

    #[test]
    fn 原始结构导入为单并发quick账号() {
        let input = fake_import();
        assert!(looks_like_quick_import(&input));
        let accounts = import_accounts(&input).unwrap();
        assert_eq!(accounts.len(), 1);
        assert_eq!(accounts[0].provider, "quick");
        assert_eq!(accounts[0].max_concurrency, 1);
        assert!(accounts[0].account_id.starts_with("quick-"));
        assert_eq!(
            accounts[0].extra_str("expires_at"),
            Some("2023-11-14T22:13:20Z")
        );
        assert!(!accounts[0].account_id.contains("fake-actor"));
    }

    #[test]
    fn 工具映射保留在extra且不进入connect帧() {
        let mut value: Value = serde_json::from_str(&fake_import()).unwrap();
        value["quick_tools"] = json!([{
            "registered_name":"connector__echo",
            "model_name":"outpost.echo",
            "client_name":"Echo",
            "connector_id":"mcp__echo",
            "input_schema":{"type":"object"}
        }]);
        let accounts = import_accounts(&value.to_string()).unwrap();
        assert!(accounts[0].extra.contains_key("quick_tools"));
    }
}
