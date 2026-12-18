//! CLI39 附带控制调用;云配置和企业管理不阻断主推理。
//!
//! `InvokeMCP tools/list` 每账号每进程**后台**跑一次(best-effort):
//! 不阻塞任何请求,失败只记日志。

use std::collections::{HashSet, VecDeque};
use std::sync::OnceLock;
use std::time::Duration;

use gw_core::account::Account;
use serde::Serialize;

/// 后台 InvokeMCP 的单包超时;与区域探测同节奏。
const INVOKE_MCP_TIMEOUT: Duration = Duration::from_secs(3);
/// 每进程最多记 4096 个账号;满了淘汰**最旧**的并告警,不再静默跳过。
const MAX_SEEN: usize = 4096;

#[derive(Debug, Serialize)]
struct InvokeMcpBody {
    id: &'static str,
    method: &'static str,
    jsonrpc: &'static str,
    params: InvokeMcpParams,
}

#[derive(Debug, Serialize)]
struct InvokeMcpParams {
    #[serde(rename = "includeHidden")]
    include_hidden: bool,
}

pub(crate) fn invoke_mcp_tools_list_body() -> Result<String, serde_json::Error> {
    serde_json::to_string(&InvokeMcpBody {
        id: "tools_list",
        method: "tools/list",
        jsonrpc: "2.0",
        params: InvokeMcpParams {
            include_hidden: true,
        },
    })
}

/// 后台跑一次 `InvokeMCP tools/list`;**不等待**、失败只 warn、绝不把号标坏。
pub(crate) fn spawn_invoke_mcp_tools_list(
    client: &reqwest::Client,
    account: &Account,
    region: &str,
) {
    if !crate::machine_id::is_api_key_credential(account) || !mark_attempt(account) {
        return;
    }
    let Ok(handle) = tokio::runtime::Handle::try_current() else {
        tracing::debug!(account = %account.account_id, "当前无 tokio 运行时,跳过 CLI39 后台 InvokeMCP");
        return;
    };
    let client = client.clone();
    let account = account.clone();
    let region = region.to_string();
    handle.spawn(async move {
        invoke_mcp_tools_list_once(&client, &account, &region).await;
    });
}

/// 真正发一次 InvokeMCP;仅供后台任务与测试调用。
pub(crate) async fn invoke_mcp_tools_list_once(
    client: &reqwest::Client,
    account: &Account,
    region: &str,
) {
    let Some(api_key) = account.extra_str("kiro_api_key") else {
        return;
    };
    let base_url = crate::headers::env_base_override()
        .unwrap_or_else(|| format!("https://runtime.{region}.kiro.dev"));
    let body = match invoke_mcp_tools_list_body() {
        Ok(body) => body,
        Err(error) => {
            tracing::warn!(%error, "CLI39 InvokeMCP 请求体序列化失败");
            return;
        }
    };
    let request = super::wire::apply_aws_json_headers(
        client.post(format!("{base_url}/")),
        &base_url,
        api_key,
        body.len(),
        super::wire::AwsJsonOperation::InvokeMcp,
        &uuid::Uuid::new_v4().to_string(),
    )
    .body(body);
    match super::region::send_within(INVOKE_MCP_TIMEOUT, request).await {
        Some(response) if response.status().is_success() => {}
        Some(response) => {
            tracing::warn!(account = %account.account_id, status = response.status().as_u16(), "CLI39 InvokeMCP 未成功,跳过远程工具目录并继续主流程");
        }
        None => {
            tracing::warn!(account = %account.account_id, "CLI39 InvokeMCP 传输失败或超时,继续主流程");
        }
    }
}

struct SeenState {
    set: HashSet<String>,
    order: VecDeque<String>,
}

impl SeenState {
    fn insert(&mut self, key: String) -> bool {
        if self.set.contains(&key) {
            return false;
        }
        if self.set.len() >= MAX_SEEN {
            if let Some(oldest) = self.order.pop_front() {
                self.set.remove(&oldest);
                tracing::warn!(
                    capacity = MAX_SEEN,
                    "CLI39 InvokeMCP 去重表已满,已淘汰最旧账号(不再静默跳过新账号)"
                );
            }
        }
        self.set.insert(key.clone());
        self.order.push_back(key);
        true
    }
}

/// 每账号每进程只发一次;满了淘汰最旧并告警。
fn mark_attempt(account: &Account) -> bool {
    static SEEN: OnceLock<parking_lot::Mutex<SeenState>> = OnceLock::new();
    let credential = account.extra_str("kiro_api_key").unwrap_or("");
    let key = format!(
        "{}\0{}",
        account.account_id,
        crate::machine_id::sha256_hex(credential)
    );
    SEEN
        .get_or_init(|| {
            parking_lot::Mutex::new(SeenState {
                set: HashSet::new(),
                order: VecDeque::new(),
            })
        })
        .lock()
        .insert(key)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn invoke_mcp正文与实抓逐字一致() {
        assert_eq!(
            invoke_mcp_tools_list_body().unwrap(),
            r#"{"id":"tools_list","method":"tools/list","jsonrpc":"2.0","params":{"includeHidden":true}}"#
        );
        assert_eq!(invoke_mcp_tools_list_body().unwrap().len(), 89);
    }

    #[test]
    fn 去重表满时淘汰最旧而非静默跳过() {
        let mut state = SeenState {
            set: HashSet::new(),
            order: VecDeque::new(),
        };
        for index in 0..MAX_SEEN {
            assert!(state.insert(format!("k{index}")));
        }
        assert_eq!(state.set.len(), MAX_SEEN);
        // 已满后新账号仍能登记(淘汰最旧),重复账号仍被拒。
        assert!(state.insert("new".into()));
        assert_eq!(state.set.len(), MAX_SEEN);
        assert!(!state.set.contains("k0"), "最旧条目必须被淘汰");
        assert!(state.set.contains("new"));
        assert!(!state.insert("new".into()), "同账号只发一次");
        assert!(state.set.contains(&format!("k{}", MAX_SEEN - 1)));
    }
}
