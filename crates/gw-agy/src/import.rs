//! Antigravity 账号导入解析器:同时兼容 `sub2api` 导出包与 `CLIProxyAPI` 扁平 JSON。
//!
//! ## 支持的三种输入形态
//!
//! 1. **sub2api 导出包**(含 `proxies` 与 `accounts` 数组):
//!    - 自动将 `proxy_key`(`"http|203.0.113.10|10808|user|pass"` 或 `proxies[]` 字典)
//!      还原为标准代理 URL `"http://user:pass@203.0.113.10:10808"`;
//!    - 提取 `credentials.{refresh_token, access_token, email, expires_at, plan_type, project_id}`;
//!    - 提取 `extra.upstream_model_metadata.models` 中非禁用的 `gemini-*` 模型写入 `available_models`。
//! 2. **CLIProxyAPI / 单号扁平对象**:
//!    `{"access_token": "...", "refresh_token": "...", "email": "foo@gmail.com", "type": "antigravity"}`
//! 3. **扁平对象数组**:`[ {...}, {...} ]`

use std::collections::HashMap;

use serde_json::{Map, Value};

/// 解析出的一条待入库 Antigravity 账号记录。
#[derive(Debug, Clone)]
pub struct ImportedAgyAccount {
    pub account_id: String,
    pub max_concurrency: i64,
    pub extra: Map<String, Value>,
}

/// 快速嗅探一份导入 JSON 是否为 Antigravity 账号包(供 `/admin/api/accounts/import` 自动分流)。
pub fn looks_like_agy_export(root: &Value) -> bool {
    match root {
        Value::Object(obj) => {
            if obj
                .get("type")
                .and_then(Value::as_str)
                .is_some_and(|t| t.eq_ignore_ascii_case("antigravity"))
                || obj
                    .get("platform")
                    .and_then(Value::as_str)
                    .is_some_and(|p| p.eq_ignore_ascii_case("antigravity"))
            {
                return true;
            }
            // Google Antigravity OAuth refresh_token 特征前缀 "1//0" + 无 Kiro 特有 clientId/profileArn
            if obj
                .get("refresh_token")
                .and_then(Value::as_str)
                .is_some_and(|rt| rt.starts_with("1//"))
                && !obj.contains_key("profileArn")
                && !obj.contains_key("clientId")
            {
                return true;
            }
            if let Some(arr) = obj.get("accounts").and_then(Value::as_array) {
                return arr.iter().any(looks_like_agy_export);
            }
            false
        }
        Value::Array(arr) => arr.iter().any(looks_like_agy_export),
        _ => false,
    }
}

/// 解析 Antigravity 导入 JSON,返回规范化后的账号列表。
pub fn parse_agy_export(root: &Value) -> Result<Vec<ImportedAgyAccount>, String> {
    let mut proxy_table: HashMap<String, String> = HashMap::new();
    if let Some(proxies) = root.get("proxies").and_then(Value::as_array) {
        for p in proxies {
            if let (Some(key), Some(url)) = (
                p.get("proxy_key").and_then(Value::as_str),
                proxy_entry_to_url(p),
            ) {
                proxy_table.insert(key.to_string(), url);
            }
        }
    }

    let raw_items: Vec<&Value> = match root {
        Value::Array(arr) => arr.iter().collect(),
        Value::Object(obj) => {
            if let Some(arr) = obj.get("accounts").and_then(Value::as_array) {
                arr.iter().collect()
            } else {
                vec![root]
            }
        }
        _ => return Err("Antigravity 导入 JSON 顶层必须是对象或数组".to_string()),
    };

    if raw_items.is_empty() {
        return Err("Antigravity 导入列表为空".to_string());
    }

    let mut out = Vec::with_capacity(raw_items.len());
    let mut used_ids: HashMap<String, u32> = HashMap::new();

    for (idx, item) in raw_items.into_iter().enumerate() {
        let Some(obj) = item.as_object() else {
            return Err(format!("第 {} 条记录不是 JSON 对象", idx + 1));
        };

        // 支持 sub2api 嵌套 credentials.{...} 或 CLIProxyAPI 顶层扁平字段
        let creds = obj
            .get("credentials")
            .and_then(Value::as_object)
            .unwrap_or(obj);

        let refresh_token = pick_str(creds, &["refresh_token", "refreshToken"])
            .or_else(|| pick_str(obj, &["refresh_token", "refreshToken"]))
            .ok_or_else(|| format!("第 {} 条 Antigravity 账号缺少 refresh_token", idx + 1))?;

        let access_token = pick_str(creds, &["access_token", "accessToken"])
            .or_else(|| pick_str(obj, &["access_token", "accessToken"]));

        let email = pick_str(creds, &["email"])
            .or_else(|| pick_str(obj, &["email", "name"]))
            .filter(|s| s.contains('@'));

        let expires_at = pick_str(creds, &["expires_at", "expired", "expiry"])
            .or_else(|| pick_str(obj, &["expires_at", "expired", "expiry"]));

        let plan_type = pick_str(creds, &["plan_type", "planType"])
            .or_else(|| pick_str(obj, &["plan_type", "planType"]));
        let project_id = pick_str(creds, &["project_id", "projectId"])
            .or_else(|| pick_str(obj, &["project_id", "projectId"]));

        let base_id = derive_agy_account_id(email.as_deref(), &refresh_token, idx);
        let count = used_ids.entry(base_id.clone()).or_insert(0);
        *count += 1;
        let account_id = if *count == 1 {
            base_id
        } else {
            format!("{base_id}-{}", *count)
        };

        let max_concurrency = obj
            .get("concurrency")
            .or_else(|| obj.get("max_concurrency"))
            .and_then(Value::as_i64)
            .unwrap_or(5)
            .clamp(1, 64);

        let mut extra = Map::new();
        extra.insert("refresh_token".into(), Value::String(refresh_token));
        if let Some(at) = access_token {
            extra.insert("access_token".into(), Value::String(at));
        }
        if let Some(em) = &email {
            extra.insert("email".into(), Value::String(em.clone()));
            // 供 admin/accounts.rs 按稳定上游身份去重合并
            extra.insert("user_id".into(), Value::String(format!("agy:{em}")));
        }
        if let Some(exp) = expires_at {
            extra.insert("expires_at".into(), Value::String(exp));
        }
        if let Some(plan) = plan_type {
            extra.insert("plan_type".into(), Value::String(plan));
        }
        if let Some(pid) = project_id {
            extra.insert("project_id".into(), Value::String(pid));
        }

        // 解析出口代理:优先取显式 proxy URL,其次查 sub2api 的 proxy_key 表或内联管道格式
        let proxy_url = pick_str(obj, &["proxy", "proxy_url"]).or_else(|| {
            let pk = pick_str(obj, &["proxy_key"])?;
            proxy_table
                .get(&pk)
                .cloned()
                .or_else(|| parse_pipe_proxy_key(&pk))
        });
        if let Some(p) = proxy_url {
            extra.insert("proxy".into(), Value::String(p));
        }

        // 若 sub2api 携带了 upstream_model_metadata.models,提取其中非 disabled 的 gemini-* 供冷启动选号参考
        if let Some(models_obj) = obj
            .get("extra")
            .and_then(|e| e.get("upstream_model_metadata"))
            .and_then(|m| m.get("models"))
            .and_then(Value::as_object)
        {
            let mut avail: Vec<Value> = models_obj
                .keys()
                .map(|k| k.trim().to_ascii_lowercase())
                .filter(|k| k.starts_with("gemini-") && !k.ends_with("-disabled"))
                .map(Value::String)
                .collect();
            avail.sort_by(|a, b| a.as_str().cmp(&b.as_str()));
            if !avail.is_empty() {
                extra.insert("available_models".into(), Value::Array(avail));
            }
        }

        out.push(ImportedAgyAccount {
            account_id,
            max_concurrency,
            extra,
        });
    }

    Ok(out)
}

fn pick_str(map: &Map<String, Value>, keys: &[&str]) -> Option<String> {
    for k in keys {
        if let Some(v) = map.get(*k) {
            match v {
                Value::String(s) if !s.trim().is_empty() => return Some(s.trim().to_string()),
                Value::Number(n) => return Some(n.to_string()),
                _ => {}
            }
        }
    }
    None
}

fn proxy_entry_to_url(p: &Value) -> Option<String> {
    let proto = p
        .get("protocol")
        .and_then(Value::as_str)
        .unwrap_or("http")
        .trim();
    let host = p.get("host").and_then(Value::as_str)?.trim();
    let port = p.get("port").and_then(Value::as_u64)?;
    if host.is_empty() || port == 0 {
        return None;
    }
    let user = p
        .get("username")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim();
    let pass = p
        .get("password")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim();
    if !user.is_empty() {
        Some(format!("{proto}://{user}:{pass}@{host}:{port}"))
    } else {
        Some(format!("{proto}://{host}:{port}"))
    }
}

/// 解析 sub2api `proxy_key` 管道串:`"http|203.0.113.10|10808|user|pass"` → `"http://user:pass@203.0.113.10:10808"`。
pub fn parse_pipe_proxy_key(pk: &str) -> Option<String> {
    let parts: Vec<&str> = pk.split('|').collect();
    if parts.len() < 3 {
        return None;
    }
    let proto = parts[0].trim();
    let host = parts[1].trim();
    let port: u16 = parts[2].trim().parse().ok()?;
    if proto.is_empty() || host.is_empty() {
        return None;
    }
    let user = parts.get(3).copied().unwrap_or("").trim();
    let pass = parts.get(4).copied().unwrap_or("").trim();
    if !user.is_empty() {
        Some(format!("{proto}://{user}:{pass}@{host}:{port}"))
    } else {
        Some(format!("{proto}://{host}:{port}"))
    }
}

fn derive_agy_account_id(email: Option<&str>, refresh_token: &str, idx: usize) -> String {
    if let Some(em) = email {
        let local = em.split('@').next().unwrap_or(em);
        let slug: String = local
            .chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() {
                    c.to_ascii_lowercase()
                } else {
                    '-'
                }
            })
            .collect();
        let trimmed = slug.trim_matches('-');
        if !trimmed.is_empty() {
            let capped: String = trimmed.chars().take(40).collect();
            return format!("agy-{}", capped.trim_end_matches('-'));
        }
    }
    use sha2::{Digest, Sha256};
    let mut h = Sha256::new();
    h.update(refresh_token.as_bytes());
    let hex: String = h.finalize()[..4]
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    format!("agy-{}-{hex}", idx + 1)
}

/// 快速嗅探原始文本是否为 `----` 分隔的 Antigravity 批量号行(如 `email----pwd--------totp----1//0e...`)。
pub fn looks_like_agy_text(raw: &str) -> bool {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.starts_with('{') || trimmed.starts_with('[') {
        return false;
    }
    trimmed.lines().any(|line| {
        let l = line.trim();
        !l.is_empty()
            && !l.starts_with('#')
            && (l.contains("----1//") || (l.starts_with("1//") && l.len() > 24))
    })
}

/// 解析 `----` 分隔的 Antigravity 文本行格式。
///
/// 安全铁律:**仅提取 `email`、`refresh_token`(`1//...`)与可选出口代理 URL**,
/// 绝对禁止将文本行中附带的账号密码或 2FA TOTP 种子写入 `extra` 落库!
pub fn parse_agy_text(raw: &str) -> Result<Vec<ImportedAgyAccount>, String> {
    let mut out = Vec::new();
    let mut used_ids: HashMap<String, u32> = HashMap::new();

    for (line_no, raw_line) in raw.lines().enumerate() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let segs: Vec<&str> = line
            .split("----")
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .collect();
        let Some(rt) = segs
            .iter()
            .copied()
            .find(|s| s.starts_with("1//") && s.len() > 16)
        else {
            return Err(format!(
                "第 {} 行未找到合法的 Google refresh_token (1//...)",
                line_no + 1
            ));
        };

        let email = segs
            .iter()
            .copied()
            .find(|s| {
                !s.starts_with("1//")
                    && !s.starts_with("http://")
                    && !s.starts_with("https://")
                    && !s.starts_with("socks5://")
                    && s.contains('@')
            })
            .map(str::to_string);

        let proxy = segs.iter().copied().find_map(|s| {
            if s.starts_with("http://") || s.starts_with("https://") || s.starts_with("socks5://") {
                Some(s.to_string())
            } else {
                parse_pipe_proxy_key(s)
            }
        });

        let idx = out.len();
        let base_id = derive_agy_account_id(email.as_deref(), rt, idx);
        let count = used_ids.entry(base_id.clone()).or_insert(0);
        *count += 1;
        let account_id = if *count == 1 {
            base_id
        } else {
            format!("{base_id}-{}", *count)
        };

        let mut extra = Map::new();
        extra.insert("refresh_token".into(), Value::String(rt.to_string()));
        if let Some(em) = &email {
            extra.insert("email".into(), Value::String(em.clone()));
            extra.insert("user_id".into(), Value::String(format!("agy:{em}")));
        }
        if let Some(p) = proxy {
            extra.insert("proxy".into(), Value::String(p));
        }

        out.push(ImportedAgyAccount {
            account_id,
            max_concurrency: 5,
            extra,
        });
    }

    if out.is_empty() {
        return Err("Antigravity 文本导入列表为空".to_string());
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn 兼容_sub2api_导出包与_cliproxy_扁平格式() {
        let sub2api = json!({
            "proxies": [
                {
                    "proxy_key": "http|203.0.113.10|10808|u1|p1",
                    "protocol": "http",
                    "host": "203.0.113.10",
                    "port": 10808,
                    "username": "u1",
                    "password": "p1"
                }
            ],
            "accounts": [
                {
                    "name": "demo.user@gmail.com",
                    "platform": "antigravity",
                    "type": "oauth",
                    "concurrency": 10,
                    "proxy_key": "http|203.0.113.10|10808|u1|p1",
                    "credentials": {
                        "access_token": "ya29.test",
                        "refresh_token": "1//06test_rt",
                        "email": "demo.user@gmail.com",
                        "expires_at": "1794682095",
                        "plan_type": "Pro",
                        "project_id": "aicode-consumers"
                    },
                    "extra": {
                        "upstream_model_metadata": {
                            "models": {
                                "gemini-3.8-flash-high": { "id": "gemini-3.8-flash-high" },
                                "gemini-2.5-pro-disabled": { "id": "gemini-2.5-pro-disabled" }
                            }
                        }
                    }
                }
            ]
        });

        assert!(looks_like_agy_export(&sub2api));
        let parsed = parse_agy_export(&sub2api).unwrap();
        assert_eq!(parsed.len(), 1);
        assert_eq!(parsed[0].account_id, "agy-demo-user");
        assert_eq!(parsed[0].max_concurrency, 10);
        assert_eq!(parsed[0].extra["proxy"], "http://u1:p1@203.0.113.10:10808");
        assert_eq!(
            parsed[0].extra["available_models"],
            json!(["gemini-3.8-flash-high"])
        );

        let flat = json!({
            "access_token": "ya29.flat",
            "refresh_token": "1//06flat_rt",
            "email": "alice.example@gmail.com",
            "expired": "2026-11-14T13:36:26+08:00",
            "type": "antigravity"
        });
        assert!(looks_like_agy_export(&flat));
        let parsed_flat = parse_agy_export(&flat).unwrap();
        assert_eq!(parsed_flat[0].account_id, "agy-alice-example");
        assert_eq!(parsed_flat[0].extra["refresh_token"], "1//06flat_rt");
    }

    #[test]
    fn 兼容分隔行文本导入且绝不落库账号密码与_totp() {
        let raw = "\
            demo1@example.com----never_store_pwd_1--------DUMMYTOTPSECRET1----1//0edummy_refresh_token_alpha_123456\n\
            \n\
            demo2@example.com----never_store_pwd_2--------DUMMYTOTPSECRET2----1//0edummy_refresh_token_beta_789012----http://u:p@203.0.113.20:23130\n\
        ";
        assert!(looks_like_agy_text(raw));
        let rows = parse_agy_text(raw).unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].account_id, "agy-demo1");
        assert_eq!(rows[0].extra["email"], "demo1@example.com");
        assert_eq!(
            rows[0].extra["refresh_token"],
            "1//0edummy_refresh_token_alpha_123456"
        );
        assert_eq!(rows[1].account_id, "agy-demo2");
        assert_eq!(rows[1].extra["proxy"], "http://u:p@203.0.113.20:23130");

        let serialized = serde_json::to_string(&rows[0].extra).unwrap();
        assert!(!serialized.contains("never_store_pwd"));
        assert!(!serialized.contains("DUMMYTOTPSECRET"));
    }
}
