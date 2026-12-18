//! 单号人工运维动作的 admin 扇出(2026-12-01):用重置卡、单号对话测试。
//!
//! 与 `on-demand` / `probe` 同款顺序扇出:逐个问 worker,2xx 立即返回,404(不持有该号
//! 或 worker 版本还没有这个端点)问下一个,其余错误记首个后继续。

use std::time::Duration;

use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::IntoResponse;
use axum::Json;

use super::accounts::validate_account_id;
use super::AdminState;

/// 重置卡:worker 侧要打一次上游 consume + 回读额度,两次控制面请求。
const RESET_CREDIT_TIMEOUT: Duration = Duration::from_secs(60);
/// 对话测试:worker 侧自己有 120s 上限,另留凭据刷新与排队的余量。
const TEST_CHAT_TIMEOUT: Duration = Duration::from_secs(150);

fn api_error(status: StatusCode, msg: &str) -> axum::response::Response {
    (status, Json(serde_json::json!({"type":"error","error":{"message": msg}}))).into_response()
}

/// 扇出策略。
#[derive(Clone, Copy, PartialEq, Eq)]
enum Ambiguity {
    /// 超时 / 连接错误 / 非 404 错误后继续问下一个 worker(只读或可安全重发的动作)。
    Continue,
    /// 一旦结果不确定就**立刻停下**(不可逆写操作:上游可能已经执行,绝不能换个 worker 再来一次)。
    Stop,
}

/// 顺序扇出到持有该号的 worker。`what` 只用于报错文案。
///
/// 只有**确定的 404**(不持有该号,或旧版 worker 没有这个端点)才继续问下一个。
/// 传输错误不再被吞成「无人持有」:超时记 504,其余记 502(Kimi 审查 L3)。
async fn fan_out(
    st: &AdminState,
    id: &str,
    path: &str,
    payload: serde_json::Value,
    timeout: Duration,
    what: &str,
    ambiguity: Ambiguity,
    valid_success: fn(&serde_json::Value) -> bool,
) -> axum::response::Response {
    if let Err(msg) = validate_account_id(id) {
        return api_error(StatusCode::BAD_REQUEST, msg);
    }
    let http = match reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(timeout)
        .build()
    {
        Ok(c) => c,
        Err(e) => return super::internal_error(anyhow::anyhow!("扇出 http 客户端构造失败: {e}")),
    };
    let mut first_error: Option<(u16, String)> = None;
    for w in st.workers.iter() {
        let url = format!("http://{}/accounts/{}/{}", w.listen, id, path);
        let resp = match http.post(&url).json(&payload).send().await {
            Ok(resp) => resp,
            Err(e) => {
                tracing::warn!(instance = w.instance, "{what} 扇出出错(worker 离线或超时?): {e}");
                let err = if e.is_timeout() {
                    (504, format!("{what}:worker 未在 {}s 内返回,结果未知", timeout.as_secs()))
                } else {
                    (502, format!("{what}:与 worker 通信失败,结果未知({e})"))
                };
                if ambiguity == Ambiguity::Stop {
                    return api_error(StatusCode::from_u16(err.0).unwrap_or(StatusCode::BAD_GATEWAY), &err.1);
                }
                first_error.get_or_insert(err);
                continue;
            }
        };
        let status = resp.status().as_u16();
        if status == 404 {
            continue;
        }
        // 响应体读失败(超时/断连/截断)不能吞掉:2xx 头已到说明 worker 可能已经执行,
        // 把它伪造成成功会让面板清掉幂等键、下次换键再扣(Kimi 复审 High-2)。
        let body = match resp.json::<serde_json::Value>().await {
            Ok(v) => Some(v),
            Err(e) if (200..300).contains(&status) => {
                let msg = format!("{what}:worker 已响应但结果读取失败,结果未知({e})");
                tracing::warn!(instance = w.instance, "{msg}");
                return api_error(StatusCode::BAD_GATEWAY, &msg);
            }
            Err(_) => None,
        };
        if (200..300).contains(&status) {
            let body = body.unwrap_or(serde_json::Value::Null);
            if status != 200 || !valid_success(&body) {
                let msg = format!("{what}:worker 返回了不符合约定的成功结果(HTTP {status}),结果未知");
                tracing::warn!(instance = w.instance, "{msg}");
                return api_error(StatusCode::BAD_GATEWAY, &msg);
            }
            return Json(body).into_response();
        }
        let msg = body
            .as_ref()
            .and_then(|b| b.pointer("/error/message"))
            .and_then(|m| m.as_str())
            .unwrap_or(what)
            .to_string();
        if ambiguity == Ambiguity::Stop {
            return api_error(StatusCode::from_u16(status).unwrap_or(StatusCode::BAD_GATEWAY), &msg);
        }
        first_error.get_or_insert((status, msg));
    }
    if let Some((status, msg)) = first_error {
        return api_error(StatusCode::from_u16(status).unwrap_or(StatusCode::BAD_GATEWAY), &msg);
    }
    api_error(
        StatusCode::NOT_FOUND,
        "没有 worker 持有该账号(账号不存在、worker 离线,或其所在 worker 版本还不支持此操作)",
    )
}

/// `POST /accounts/{id}/reset-credit` —— 用掉该号一张重置卡(Codex)。不可逆,前端须二次确认。
///
/// body `{redeem_request_id}`:面板为一次确认生成、重试复用的幂等键,原样透传给 worker。
/// 结果不确定(超时/断连/非 404 错误)时立即停下返回,绝不再问下一个 worker(Kimi 审查 H1)。
pub(super) async fn reset_credit_account(
    State(st): State<AdminState>,
    Path(id): Path<String>,
    body: Option<Json<serde_json::Value>>,
) -> axum::response::Response {
    let payload = body.map(|Json(v)| v).unwrap_or(serde_json::Value::Null);
    fan_out(
        &st,
        &id,
        "reset-credit",
        payload,
        RESET_CREDIT_TIMEOUT,
        "使用重置卡失败",
        Ambiguity::Stop,
        valid_reset_credit_result,
    )
    .await
}

/// `POST /accounts/{id}/test-chat` body `{model, prompt}` —— 钉住该号经 caio 通道发一条测试消息。
pub(super) async fn test_chat_account(
    State(st): State<AdminState>,
    Path(id): Path<String>,
    Json(body): Json<serde_json::Value>,
) -> axum::response::Response {
    // 测试消息也是真实发包:结果不确定时同样不换 worker 重发。
    fan_out(&st, &id, "test-chat", body, TEST_CHAT_TIMEOUT, "对话测试失败", Ambiguity::Stop, valid_test_chat_result)
        .await
}

/// 重置卡的确定结果必须带 `ok:true` 与字符串 `code`;缺了就当结果未知。
fn valid_reset_credit_result(v: &serde_json::Value) -> bool {
    v.get("ok").and_then(|x| x.as_bool()) == Some(true)
        && v.get("code").and_then(|x| x.as_str()).is_some_and(|c| !c.is_empty())
}

/// 对话测试结果至少要有布尔 `ok`。
fn valid_test_chat_result(v: &serde_json::Value) -> bool {
    v.get("ok").and_then(|x| x.as_bool()).is_some()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn success_shapes_are_validated() {
        assert!(valid_reset_credit_result(&serde_json::json!({"ok": true, "code": "reset", "windows_reset": 1})));
        for bad in [
            serde_json::json!({}),
            serde_json::json!(null),
            serde_json::json!({"ok": true}),
            serde_json::json!({"ok": true, "code": ""}),
            serde_json::json!({"ok": false, "code": "reset"}),
        ] {
            assert!(!valid_reset_credit_result(&bad), "{bad}");
        }
        assert!(valid_test_chat_result(&serde_json::json!({"ok": false, "error": "x"})));
        assert!(!valid_test_chat_result(&serde_json::json!({})));
    }
}
