//! 重置卡操作审计与额度窗口折算边界；不改写用量或消费账目。
use gw_core::provider::{AccountQuota, QuotaWindow, ResetCardRequest, ResetGrant};
use gw_core::store::{UsageByModel, UsageFilter};
use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};

use crate::SqliteStore;

pub(crate) const RESET_CARD_SCHEMA: &str = r#"
CREATE TABLE IF NOT EXISTS reset_card_operations (
    account_id  TEXT NOT NULL,
    request_id  TEXT NOT NULL,
    grant_id    TEXT NOT NULL,
    started_at  INTEGER NOT NULL,
    finished_at INTEGER,
    result      TEXT NOT NULL DEFAULT 'pending',
    before_json TEXT NOT NULL,
    after_json  TEXT,
    source      TEXT NOT NULL DEFAULT 'admin',
    time_precision TEXT NOT NULL DEFAULT 'request_interval',
    reported_window TEXT,
    recorded_at INTEGER NOT NULL DEFAULT (strftime('%s','now')),
    PRIMARY KEY (account_id, request_id)
);
CREATE INDEX IF NOT EXISTS idx_reset_card_account_time ON reset_card_operations(account_id, started_at);
"#;

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ResetCardSnapshot {
    pub windows: Vec<QuotaWindow>,
    pub grant: Option<ResetGrant>,
}

impl ResetCardSnapshot {
    pub fn capture(quota: Option<&AccountQuota>, grant_id: &str) -> Self {
        Self {
            windows: quota.map(|q| q.windows.clone()).unwrap_or_default(),
            grant: quota.and_then(|q| q.reset_cards.as_ref())
                .and_then(|cards| cards.grants.iter().find(|g| g.id == grant_id)).cloned(),
        }
    }
}

#[derive(Debug, Clone)]
pub struct ResetCardOperation {
    pub account_id: String,
    pub request_id: String,
    pub grant_id: String,
    pub started_at: i64,
    pub finished_at: Option<i64>,
    pub result: String,
    pub before_json: String,
    pub after_json: Option<String>,
    pub source: String,
    pub time_precision: String,
    pub reported_window: Option<String>,
    pub recorded_at: i64,
}

impl ResetCardOperation {
    pub fn is_final(&self) -> bool {
        !matches!(self.result.as_str(), "pending" | "unconfirmed")
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QuotaResetCutoff {
    pub since: i64,
    /// 空前缀表示此窗口的所有模型；模型子限额只清除该模型族。
    pub model_prefix: String,
    pub approximate: bool,
}

#[derive(Debug, Default, Clone, Copy)]
pub struct QuotaResetAdjustment {
    pub applied: bool,
    pub approximate: bool,
}

const COLS: &str = "account_id,request_id,grant_id,started_at,finished_at,result,before_json,after_json,source,time_precision,reported_window,recorded_at";

fn operation_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<ResetCardOperation> {
    Ok(ResetCardOperation {
        account_id: row.get(0)?, request_id: row.get(1)?, grant_id: row.get(2)?,
        started_at: row.get(3)?, finished_at: row.get(4)?, result: row.get(5)?,
        before_json: row.get(6)?, after_json: row.get(7)?,
        source: row.get(8)?, time_precision: row.get(9)?, reported_window: row.get(10)?, recorded_at: row.get(11)?,
    })
}

fn get_operation(conn: &Connection, account: &str, request: &str) -> rusqlite::Result<Option<ResetCardOperation>> {
    conn.query_row(&format!("SELECT {COLS} FROM reset_card_operations WHERE account_id=?1 AND request_id=?2"),
                   params![account, request], operation_row).optional()
}

impl SqliteStore {
    /// 在提交上游前持久化；同一 request_id 的重试保留首次时间、卡片和原始快照。
    pub fn begin_reset_card_operation(
        &self, account: &str, request: &ResetCardRequest, at: i64, before: &ResetCardSnapshot,
    ) -> anyhow::Result<ResetCardOperation> {
        let conn = self.conn.lock();
        conn.execute(
            "INSERT OR IGNORE INTO reset_card_operations
             (account_id,request_id,grant_id,started_at,before_json) VALUES (?1,?2,?3,?4,?5)",
            params![account, request.request_id, request.grant_id, at, serde_json::to_string(before)?],
        )?;
        let operation = get_operation(&conn, account, &request.request_id)?.unwrap();
        anyhow::ensure!(operation.grant_id == request.grant_id, "同一重置请求不能更换卡片");
        Ok(operation)
    }

    pub fn finish_reset_card_operation(
        &self, account: &str, request: &str, result: &str, at: i64, after: Option<&ResetCardSnapshot>,
    ) -> anyhow::Result<()> {
        self.conn.lock().execute(
            "UPDATE reset_card_operations SET result=?3,finished_at=?4,after_json=?5
             WHERE account_id=?1 AND request_id=?2 AND result<>'reset'",
            params![account, request, result, at, after.map(serde_json::to_string).transpose()?],
        )?;
        Ok(())
    }

    pub fn get_reset_card_operation(&self, account: &str, request: &str) -> anyhow::Result<Option<ResetCardOperation>> {
        Ok(get_operation(&self.conn.lock(), account, request)?)
    }

    pub fn save_reset_card_after_snapshot(
        &self, account: &str, request: &str, after: &ResetCardSnapshot,
    ) -> anyhow::Result<()> {
        self.conn.lock().execute(
            "UPDATE reset_card_operations SET after_json=?3
             WHERE account_id=?1 AND request_id=?2 AND finished_at IS NOT NULL AND after_json IS NULL",
            params![account, request, serde_json::to_string(after)?],
        )?;
        Ok(())
    }

    pub fn list_reset_card_operations(&self, account: &str) -> anyhow::Result<Vec<ResetCardOperation>> {
        let conn = self.conn.lock();
        let mut stmt = conn.prepare(&format!(
            "SELECT {COLS} FROM reset_card_operations WHERE account_id=?1 ORDER BY started_at,request_id"))?;
        let rows = stmt.query_map([account], operation_row)?.collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    /// 人工确认的历史事件按整天补录；两个时间端点是日期范围，不是伪造的兑换时间。
    pub fn record_reported_quota_reset(
        &self, account: &str, report_id: &str, window: &str, day_start: i64, day_end: i64,
    ) -> anyhow::Result<()> {
        anyhow::ensure!(day_start < day_end, "补录需要有效的日期范围");
        anyhow::ensure!(matches!(window, "5h" | "7d" | "7d Opus" | "7d Sonnet" | "7d Fable"), "未知的额度窗口");
        let conn = self.conn.lock();
        conn.execute(
            "INSERT OR IGNORE INTO reset_card_operations
             (account_id,request_id,grant_id,started_at,finished_at,result,before_json,source,time_precision,reported_window)
             VALUES (?1,?2,'',?3,?4,'reported_reset',?5,'user_report','day',?6)",
            params![account, report_id, day_start, day_end, serde_json::to_string(&ResetCardSnapshot::default())?, window],
        )?;
        let saved = get_operation(&conn, account, report_id)?.unwrap();
        anyhow::ensure!(saved.source == "user_report" && saved.reported_window.as_deref() == Some(window)
            && saved.started_at == day_start && saved.finished_at == Some(day_end), "补录编号已用于其他事件");
        Ok(())
    }

    /// 成功兑换或明确标注的日期补录改变折算边界；already_used/投递不明不产生新边界。
    pub fn quota_reset_cutoffs(
        &self, account: &str, window_label: &str, since: i64, until: i64,
    ) -> anyhow::Result<Vec<QuotaResetCutoff>> {
        let seconds = match window_label {
            "5h" => 18_000,
            "7d" | "7d Opus" | "7d Sonnet" | "7d Fable" => 604_800,
            _ => return Ok(vec![]),
        };
        let records = {
            let conn = self.stats_conn.lock();
            let mut stmt = conn.prepare(&format!(
                "SELECT {COLS} FROM reset_card_operations WHERE account_id=?1 AND result IN ('reset','reported_reset')
                 AND started_at>=?2 AND started_at<?3 AND finished_at<=?3 ORDER BY started_at"))?;
            let rows = stmt.query_map(params![account, since, until], operation_row)?.collect::<Result<Vec<_>, _>>()?;
            rows
        };
        let mut cutoffs = vec![];
        for record in records {
            if record.source == "user_report" {
                let reported = record.reported_window.as_deref().unwrap_or_default();
                let prefix = match reported {
                    "7d Opus" => "claude-opus-",
                    "7d Sonnet" => "claude-sonnet-",
                    "7d Fable" => "claude-fable-",
                    _ => "",
                };
                if window_label == reported || (window_label == "7d" && !prefix.is_empty()) {
                    cutoffs.push(QuotaResetCutoff {
                        since: record.started_at, model_prefix: prefix.into(), approximate: true,
                    });
                }
                continue;
            }
            let before: ResetCardSnapshot = serde_json::from_str(&record.before_json)?;
            let Some(grant) = before.grant else { continue };
            let fable = grant.clears.iter().any(|s| s == "seven_day_fable")
                || grant.label.as_deref().unwrap_or_default()
                    .split(|c: char| !c.is_ascii_alphanumeric()).any(|s| s.eq_ignore_ascii_case("fable"));
            for scope in grant.clears {
                let (scope_secs, prefix) = match scope.as_str() {
                    "five_hour" => (18_000, ""),
                    "seven_day" if fable => (604_800, "claude-fable-"),
                    "seven_day" => (604_800, ""),
                    "seven_day_fable" => (604_800, "claude-fable-"),
                    "seven_day_opus" => (604_800, "claude-opus-"),
                    "seven_day_sonnet" => (604_800, "claude-sonnet-"),
                    _ => continue,
                };
                let scoped_label = match prefix {
                    "claude-fable-" => "7d Fable",
                    "claude-opus-" => "7d Opus",
                    "claude-sonnet-" => "7d Sonnet",
                    _ => "7d",
                };
                if seconds == scope_secs && (seconds == 18_000 || window_label == "7d" || window_label == scoped_label) {
                    let cutoff = QuotaResetCutoff { since: record.started_at, model_prefix: prefix.into(), approximate: false };
                    if !cutoffs.contains(&cutoff) { cutoffs.push(cutoff); }
                }
            }
        }
        Ok(cutoffs)
    }

    pub fn usage_by_model_for_quota_window(
        &self, filter: &UsageFilter, account: &str, window_label: Option<&str>,
        prices: &std::collections::BTreeMap<String, gw_core::config::CodexPriceSpec>,
    ) -> anyhow::Result<(Vec<UsageByModel>, QuotaResetAdjustment)> {
        self.usage_by_model_for_quota_window_with_lane(filter, account, window_label, None, prices)
    }

    pub fn usage_by_model_for_quota_window_with_lane(
        &self, filter: &UsageFilter, account: &str, window_label: Option<&str>, lane: Option<&str>,
        prices: &std::collections::BTreeMap<String, gw_core::config::CodexPriceSpec>,
    ) -> anyhow::Result<(Vec<UsageByModel>, QuotaResetAdjustment)> {
        let since = filter.since_unix.unwrap_or(0);
        let explicit_lane = lane.map(str::trim).filter(|s| !s.is_empty());
        let cutoffs = if explicit_lane.is_some() {
            vec![]
        } else {
            match window_label {
                Some(label) => self.quota_reset_cutoffs(account, label, since, filter.until_unix.unwrap_or(i64::MAX))?,
                None => vec![],
            }
        };
        // 指定 lane（如 3P 30 天额度统计传 `google-plan`）时仅汇总该 lane；
        // 未指定时保持原语义：仅对 AGY 账号排除嵌入式 3P (`lane = 'google-plan'`) 流量，
        // 避免双通道 AGY 把 3P 用量混入 AGY 配额窗口折算。
        let lane_filter = if let Some(only) = explicit_lane {
            crate::LaneFilter::Include(only)
        } else {
            match self.get_account(account)? {
                Some(row) if row.provider == "agy" => crate::LaneFilter::Exclude("google-plan"),
                _ => crate::LaneFilter::All,
            }
        };
        let mut adjusted = std::collections::HashMap::new();
        let mut rows = vec![];
        let mut reset_adjustment = QuotaResetAdjustment::default();
        for original in self.usage_by_model_with_prices_inner(filter, Some(account), lane_filter, prices)? {
            let lower = original.model.to_ascii_lowercase();
            let model = lower.strip_prefix("models/").unwrap_or(&lower);
            let boundary = cutoffs.iter().filter(|c| model.starts_with(&c.model_prefix)).max_by_key(|c| c.since);
            let cutoff = boundary.map(|c| c.since).unwrap_or(since);
            if cutoff > since {
                reset_adjustment.applied = true;
                reset_adjustment.approximate |= boundary.unwrap().approximate;
                if !adjusted.contains_key(&cutoff) {
                    let scoped = UsageFilter { since_unix: Some(cutoff), ..filter.clone() };
                    adjusted.insert(
                        cutoff,
                        self.usage_by_model_with_prices_inner(&scoped, Some(account), lane_filter, prices)?,
                    );
                }
                if let Some(row) = adjusted[&cutoff].iter().find(|r| r.model == original.model) {
                    rows.push(row.clone());
                }
            } else {
                rows.push(original);
            }
        }
        Ok((rows, reset_adjustment))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn request() -> ResetCardRequest {
        ResetCardRequest { confirmed: true, grant_id: "gift".into(), request_id: "attempt".into() }
    }

    fn snapshot(scopes: &[&str], label: &str) -> ResetCardSnapshot {
        ResetCardSnapshot { windows: vec![QuotaWindow {
            label: "7d".into(), percent_used: 100.0, reset_at: Some(700_000), ..Default::default()
        }], grant: Some(ResetGrant {
            id: "gift".into(), clears: scopes.iter().map(|s| s.to_string()).collect(),
            label: Some(label.into()), resets_left: 1, starts_at: None, expires_at: None,
            paused: false, usable_now: true,
        }) }
    }

    #[test]
    fn attempts_preserve_original_identity_time_and_snapshots_across_reopen() {
        let stamp = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
        let path = std::env::temp_dir().join(format!("reset-card-{}-{stamp}.db", std::process::id()));
        let before = snapshot(&["five_hour", "seven_day"], "Gift");
        {
            let old = SqliteStore::open(&path).unwrap();
            old.conn.lock().execute_batch(
                "INSERT INTO usage_records (account_id,model,input_tokens,created_at)
                 VALUES ('existing','claude-opus-5-5',123,50);
                 DROP TABLE reset_card_operations;"
            ).unwrap();
        }
        {
            let store = SqliteStore::open(&path).unwrap();
            assert_eq!(store.usage_summary(&UsageFilter::default()).unwrap().input_tokens, 123);
            let first = store.begin_reset_card_operation("account", &request(), 100, &before).unwrap();
            assert_eq!(first.result, "pending");
            store.finish_reset_card_operation("account", "attempt", "unconfirmed", 110, None).unwrap();
        }
        {
            let store = SqliteStore::open(&path).unwrap();
            let retry = store.begin_reset_card_operation("account", &request(), 200, &ResetCardSnapshot::default()).unwrap();
            assert_eq!(retry.started_at, 100);
            assert_eq!(retry.result, "unconfirmed");
            assert!(!retry.is_final());
            let mut after = before.clone();
            after.windows[0].percent_used = 0.0;
            after.grant.as_mut().unwrap().resets_left = 0;
            store.finish_reset_card_operation("account", "attempt", "reset", 210, None).unwrap();
            let committed = store.get_reset_card_operation("account", "attempt").unwrap().unwrap();
            assert_eq!(committed.result, "reset");
            assert!(committed.after_json.is_none(), "先保存成功，再等待额度回读");
            store.save_reset_card_after_snapshot("account", "attempt", &after).unwrap();
            store.finish_reset_card_operation("account", "attempt", "already_used", 300, None).unwrap();
            let saved = store.get_reset_card_operation("account", "attempt").unwrap().unwrap();
            assert!(saved.is_final());
            assert_eq!(saved.result, "reset");
            assert_eq!(saved.finished_at, Some(210));
            let before: ResetCardSnapshot = serde_json::from_str(&saved.before_json).unwrap();
            let after: ResetCardSnapshot = serde_json::from_str(saved.after_json.as_ref().unwrap()).unwrap();
            assert_eq!(before.windows[0].percent_used, 100.0);
            assert_eq!(after.windows[0].percent_used, 0.0);
            let mut wrong = request();
            wrong.grant_id = "different".into();
            assert!(store.begin_reset_card_operation("account", &wrong, 400, &after).is_err());
            assert_eq!(store.list_reset_card_operations("account").unwrap().len(), 1);
            assert_eq!(store.quota_reset_cutoffs("account", "7d", 0, 500).unwrap(),
                       [QuotaResetCutoff { since: 100, model_prefix: "".into(), approximate: false }]);
        }
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn partial_model_resets_do_not_clear_other_models_or_unrelated_windows() {
        let store = SqliteStore::open_in_memory().unwrap();
        store.begin_reset_card_operation("account", &request(), 100,
            &snapshot(&["five_hour", "seven_day"], "Fable launch reset")).unwrap();
        store.finish_reset_card_operation("account", "attempt", "reset", 110, None).unwrap();
        assert_eq!(store.quota_reset_cutoffs("account", "5h", 0, 200).unwrap(),
                   [QuotaResetCutoff { since: 100, model_prefix: "".into(), approximate: false }]);
        for label in ["7d", "7d Fable"] {
            assert_eq!(store.quota_reset_cutoffs("account", label, 0, 200).unwrap(),
                       [QuotaResetCutoff { since: 100, model_prefix: "claude-fable-".into(), approximate: false }]);
        }
        assert!(store.quota_reset_cutoffs("other", "7d", 0, 200).unwrap().is_empty());
        assert!(store.quota_reset_cutoffs("account", "7d Opus", 0, 200).unwrap().is_empty());
        assert!(store.quota_reset_cutoffs("account", "7d", 0, 105).unwrap().is_empty());
        assert!(store.quota_reset_cutoffs("account", "7d", 101, 200).unwrap().is_empty());
        assert!(store.quota_reset_cutoffs("account", "unknown", 0, 200).unwrap().is_empty());
    }

    #[test]
    fn failed_unknown_and_already_used_results_never_create_a_new_reset_boundary() {
        for result in ["pending", "unconfirmed", "already_used", "cooldown", "rate_limited", "ineligible"] {
            let store = SqliteStore::open_in_memory().unwrap();
            store.begin_reset_card_operation("account", &request(), 100, &snapshot(&["seven_day"], "Gift")).unwrap();
            if result != "pending" {
                store.finish_reset_card_operation("account", "attempt", result, 110, None).unwrap();
            }
            assert!(store.quota_reset_cutoffs("account", "7d", 0, 200).unwrap().is_empty(), "{result}");
        }
    }

    #[test]
    fn window_amounts_follow_full_and_model_only_resets_without_rewriting_usage() {
        let store = SqliteStore::open_in_memory().unwrap();
        store.create_account("account", "DARIO", "claude-dario", 1, "{}").unwrap();
        for time in [100, 200] {
            for model in ["claude-opus-5-5", "claude-fable-5-2"] {
                store.conn.lock().execute(
                    "INSERT INTO usage_records (account_id,model,input_tokens,created_at) VALUES (?1,?2,1000000,?3)",
                    params!["account", model, time],
                ).unwrap();
            }
        }
        let filter = UsageFilter { since_unix: Some(0), until_unix: Some(300), ..Default::default() };
        let cost = |label| {
            let (rows, adjusted) = store.usage_by_model_for_quota_window(&filter, "account", label, &Default::default()).unwrap();
            (rows.iter().map(|r| r.cost_real_usd).sum::<f64>(), rows.iter().map(|r| r.requests).sum::<u64>(), adjusted.applied)
        };
        assert_eq!(cost(Some("7d")), (24.0, 4, false));
        store.begin_reset_card_operation("account", &request(), 150,
            &snapshot(&["five_hour", "seven_day_fable"], "Fable reset")).unwrap();
        store.finish_reset_card_operation("account", "attempt", "reset", 160, None).unwrap();
        assert_eq!(cost(Some("7d")), (16.0, 3, true), "Opus 的重置前消费应保留");
        assert_eq!(cost(Some("5h")), (12.0, 2, true), "5h 清除所有模型的重置前消费");
        assert_eq!(cost(None), (24.0, 4, false), "原有用量页与计费统计不变");
        let second = ResetCardRequest { request_id: "second".into(), ..request() };
        store.begin_reset_card_operation("account", &second, 180, &snapshot(&["seven_day"], "Gift")).unwrap();
        store.finish_reset_card_operation("account", "second", "reset", 190, None).unwrap();
        assert_eq!(cost(Some("7d")), (12.0, 2, true));
        assert_eq!(store.quota_reset_cutoffs("account", "7d Fable", 0, 300).unwrap(),
            [QuotaResetCutoff { since: 150, model_prefix: "claude-fable-".into(), approximate: false }],
            "只声明全模型周窗口的卡不擅自清空独立模型子限额");
        assert_eq!(cost(None), (24.0, 4, false));
    }

    #[test]
    fn day_only_backfill_is_explicit_approximate_and_does_not_claim_a_successful_redemption() {
        let store = SqliteStore::open_in_memory().unwrap();
        store.create_account("account", "DARIO", "claude-dario", 1, "{}").unwrap();
        for time in [50, 150] {
            store.conn.lock().execute(
                "INSERT INTO usage_records (account_id,model,input_tokens,created_at)
                 VALUES ('account','claude-opus-5-5',1000000,?1)", [time]).unwrap();
        }
        store.record_reported_quota_reset("account", "reported-day", "7d", 100, 200).unwrap();
        store.record_reported_quota_reset("account", "reported-day", "7d", 100, 200).unwrap();
        let saved = store.get_reset_card_operation("account", "reported-day").unwrap().unwrap();
        assert_eq!(saved.source, "user_report");
        assert_eq!(saved.time_precision, "day");
        assert_eq!(saved.result, "reported_reset");
        assert_eq!(saved.grant_id, "");
        assert!(saved.recorded_at > 0);
        assert_eq!(store.list_reset_card_operations("account").unwrap().len(), 1);
        assert!(store.quota_reset_cutoffs("account", "7d", 0, 150).unwrap().is_empty());
        assert_eq!(store.quota_reset_cutoffs("account", "7d", 0, 300).unwrap(),
                   [QuotaResetCutoff { since: 100, model_prefix: "".into(), approximate: true }]);
        assert!(store.quota_reset_cutoffs("account", "5h", 0, 300).unwrap().is_empty());
        assert!(store.record_reported_quota_reset("account", "reported-day", "5h", 100, 200).is_err());
        let filter = UsageFilter { since_unix: Some(0), until_unix: Some(300), ..Default::default() };
        let (rows, adjustment) = store.usage_by_model_for_quota_window(
            &filter, "account", Some("7d"), &Default::default()).unwrap();
        assert_eq!(rows[0].cost_real_usd, 4.0);
        assert!(adjustment.applied && adjustment.approximate);
        assert_eq!(store.usage_by_model_with_prices(&filter, Some("account"), &Default::default())
            .unwrap()[0].cost_real_usd, 8.0);
    }

    #[test]
    fn quota_window_excludes_google_plan_lane_only_for_agy_accounts() {
        let store = SqliteStore::open_in_memory().unwrap();
        store.create_account("agy-1", "AGY", "agy", 1, "{}").unwrap();
        store.create_account("gp-1", "GP", "google-plan", 1, "{}").unwrap();
        {
            let conn = store.conn.lock();
            conn.execute(
                "INSERT INTO usage_records (account_id,model,input_tokens,created_at,lane) VALUES ('agy-1','gemini-4-neon',1000,100,'agy')",
                [],
            ).unwrap();
            conn.execute(
                "INSERT INTO usage_records (account_id,model,input_tokens,created_at,lane) VALUES ('agy-1','gemini-4-neon',5000,110,'google-plan')",
                [],
            ).unwrap();
            conn.execute(
                "INSERT INTO usage_records (account_id,model,input_tokens,created_at,lane) VALUES ('gp-1','gemini-4-neon',7000,120,'google-plan')",
                [],
            ).unwrap();
        }
        let filter = UsageFilter { since_unix: Some(0), until_unix: Some(300), ..Default::default() };
        let (agy_rows, _) = store
            .usage_by_model_for_quota_window(&filter, "agy-1", None, &Default::default())
            .unwrap();
        assert_eq!(agy_rows.len(), 1);
        assert_eq!(agy_rows[0].input_tokens, 1000, "AGY 账号应排除嵌入式 google-plan lane 流量");

        let (gp_rows, _) = store
            .usage_by_model_for_quota_window(&filter, "gp-1", None, &Default::default())
            .unwrap();
        assert_eq!(gp_rows.len(), 1);
        assert_eq!(gp_rows[0].input_tokens, 7000, "独立 google-plan 账号应保留自身 google-plan lane 流量");

        let (agy_3p_rows, _) = store
            .usage_by_model_for_quota_window_with_lane(
                &filter, "agy-1", None, Some("google-plan"), &Default::default(),
            )
            .unwrap();
        assert_eq!(agy_3p_rows.len(), 1);
        assert_eq!(agy_3p_rows[0].input_tokens, 5000, "显式指定 lane=google-plan 应仅汇总 3P 通道流量");
    }
}
