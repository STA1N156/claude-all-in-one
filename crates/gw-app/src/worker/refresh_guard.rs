//! 凭证刷新结果校验(2026-12-07 重启/取消丢凭据审查;超时与单飞见 `refresh_flight`)。
//!
//! - 刷新结果里 access_token 为空串/null:整次刷新判失败(不判号死)。若只丢掉空 AT 而照收
//!   新的 expires_at,旧 AT 会被当成新鲜的,主动刷新被压住(审查 12-07 第 5 条)。
//! - refresh_token 为空串/null:保留旧值不覆盖(部分上游合法地不回新 RT)。
//! - 每次刷新成功记一笔「RT 是否变了」(只记布尔),用来定论各上游到底滚不滚 RT。

use std::collections::BTreeMap;

use gw_core::account::Account;
use gw_core::error::UpstreamError;

pub(super) const REFRESH_TOKEN_KEY: &str = "refresh_token";
const ACCESS_TOKEN_KEY: &str = "access_token";

fn is_blank(value: &serde_json::Value) -> bool {
    match value {
        serde_json::Value::Null => true,
        serde_json::Value::String(s) => s.trim().is_empty(),
        _ => false,
    }
}

/// 刷新结果相对刷新基底的增量。
///
/// - 结果里带了 access_token 却是空串/null → `Err`,整次刷新不提交任何字段;
/// - refresh_token 空串/null → 从增量里剔除(保留旧值)并告警;
/// - 其余字段按「与基底不同」照常进增量。
pub(super) fn refreshed_extra_delta(
    base: &Account,
    refreshed: &Account,
) -> Result<BTreeMap<String, serde_json::Value>, UpstreamError> {
    if refreshed.extra.get(ACCESS_TOKEN_KEY).is_some_and(is_blank) {
        tracing::warn!(account = %base.account_id, "刷新结果里 access_token 为空,本次刷新作废");
        return Err(UpstreamError::network("刷新结果里 access_token 为空"));
    }
    let delta = refreshed
        .extra
        .iter()
        .filter(|(key, value)| base.extra.get(*key) != Some(*value))
        .filter(|(key, value)| {
            let blank_rt = key.as_str() == REFRESH_TOKEN_KEY && is_blank(value);
            if blank_rt {
                tracing::warn!(
                    account = %base.account_id,
                    "刷新结果里 refresh_token 为空,保留旧值不覆盖"
                );
            }
            !blank_rt
        })
        .map(|(key, value)| (key.clone(), value.clone()))
        .collect();
    Ok(delta)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn account_with(extra: &[(&str, serde_json::Value)]) -> Account {
        Account {
            account_id: "acct-1".into(),
            provider: "kiro".into(),
            max_concurrency: 1,
            disabled: false,
            created_at: 0,
            extra: extra
                .iter()
                .map(|(key, value)| ((*key).to_string(), value.clone()))
                .collect(),
        }
    }

    #[test]
    fn 刷新增量_只含变化的字段() {
        let base = account_with(&[
            ("refresh_token", json!("rt-1")),
            ("access_token", json!("at-1")),
            ("profile_arn", json!("arn-1")),
        ]);
        let refreshed = account_with(&[
            ("refresh_token", json!("rt-1")),
            ("access_token", json!("at-2")),
            ("profile_arn", json!("arn-1")),
        ]);
        let delta = refreshed_extra_delta(&base, &refreshed).unwrap();
        assert_eq!(delta.len(), 1);
        assert_eq!(delta.get("access_token"), Some(&json!("at-2")));
        assert!(!delta.contains_key(REFRESH_TOKEN_KEY), "RT 未变不进增量");
    }

    #[test]
    fn 刷新增量_rt滚动时带上新rt() {
        let base = account_with(&[("refresh_token", json!("rt-1")), ("access_token", json!("at-1"))]);
        let refreshed =
            account_with(&[("refresh_token", json!("rt-2")), ("access_token", json!("at-2"))]);
        let delta = refreshed_extra_delta(&base, &refreshed).unwrap();
        assert_eq!(delta.get(REFRESH_TOKEN_KEY), Some(&json!("rt-2")));
    }

    #[test]
    fn 刷新增量_空rt保留旧值其余照写() {
        let base = account_with(&[("refresh_token", json!("rt-1")), ("access_token", json!("at-1"))]);
        for blank in [json!(""), json!("   "), serde_json::Value::Null] {
            let refreshed = account_with(&[
                ("refresh_token", blank.clone()),
                ("access_token", json!("at-2")),
                ("expires_at", json!("2026-12-07T10:00:00Z")),
            ]);
            let delta = refreshed_extra_delta(&base, &refreshed).unwrap();
            assert!(!delta.contains_key("refresh_token"), "空 RT 不得进增量: {blank}");
            assert_eq!(delta.get("access_token"), Some(&json!("at-2")));
            assert_eq!(delta.get("expires_at"), Some(&json!("2026-12-07T10:00:00Z")));
        }
    }

    #[test]
    fn 刷新增量_空at整次作废_新有效期也不提交() {
        let base = account_with(&[("refresh_token", json!("rt-1")), ("access_token", json!("at-1"))]);
        for blank in [json!(""), json!("  "), serde_json::Value::Null] {
            let refreshed = account_with(&[
                ("refresh_token", json!("rt-1")),
                ("access_token", blank.clone()),
                ("expires_at", json!("2099-01-01T00:00:00Z")),
            ]);
            let err = refreshed_extra_delta(&base, &refreshed).unwrap_err();
            assert_eq!(
                err.kind,
                gw_core::error::UpstreamErrorKind::Network,
                "空 AT 是瞬时失败,不得判号死: {blank}"
            );
        }
    }

    #[test]
    fn 刷新增量_非凭据字段为空照常写() {
        let base = account_with(&[("note", json!("old"))]);
        let refreshed = account_with(&[("note", json!(""))]);
        let delta = refreshed_extra_delta(&base, &refreshed).unwrap();
        assert_eq!(delta.get("note"), Some(&json!("")));
    }
}
