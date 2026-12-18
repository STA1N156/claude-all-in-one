use gw_core::provider::{AccountQuota, QuotaWindow, ResetCards};
use crate::chat::DarioRateLimit;

/// supervisor 已按账号出口读取并按小时缓存；不含凭据，grant ID 仅供显式兑换使用。
#[derive(Debug, serde::Deserialize)]
pub(crate) struct UsageSnapshot {
    pub checked_at: i64,
    pub windows: Vec<QuotaWindow>,
    pub reset_cards: Option<ResetCards>,
}

impl UsageSnapshot {
    pub fn into_quota(mut self, chat: Option<&DarioRateLimit>) -> AccountQuota {
        for window in &mut self.windows {
            window.observed_at = Some(self.checked_at);
        }
        if let Some(chat) = chat {
            for (label, utilization, reset, observed) in [
                ("5h", chat.util5h, chat.reset5h, chat.observed5h),
                ("7d", chat.util7d, chat.reset7d, chat.observed7d),
            ] {
                let Some(u) = utilization else { continue };
                let old = self.windows.iter_mut().find(|w| w.label == label);
                match old {
                    Some(w) if observed >= self.checked_at => {
                        w.percent_used = u * 100.0;
                        w.reset_at = reset.or(w.reset_at.filter(|t| *t > observed));
                        w.observed_at = Some(observed);
                    }
                    None => self.windows.push(QuotaWindow {
                        label: label.into(), percent_used: u * 100.0, reset_at: reset, observed_at: Some(observed),
                        ..Default::default()
                    }),
                    _ => {}
                }
            }
        }
        let mut q = AccountQuota::from_windows(self.windows, None);
        q.reset_cards = self.reset_cards;
        q
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn supervisor_snapshot_keeps_distinct_resets_and_cards() {
        let s: UsageSnapshot = serde_json::from_value(serde_json::json!({
            "checked_at": 100,
            "windows": [
                {"label":"5h", "percent_used":12, "reset_at":500},
                {"label":"7d", "percent_used":34, "reset_at":7000},
                {"label":"7d Fable", "percent_used":84, "reset_at":7100}
            ],
            "reset_cards": {"eligible":true,"ineligible_reason":null,"checked_at":100,
                "grants":[{"label":"Fable launch reset","clears":["five_hour","seven_day_fable"],"resets_left":2,"starts_at":10,
                    "expires_at":9000,"paused":false,"usable_now":false}]}
        })).unwrap();
        let q = s.into_quota(None);
        assert_eq!(q.windows[0].reset_at, Some(500));
        assert_eq!(q.windows[1].reset_at, Some(7000));
        assert_eq!(q.windows[2].percent_used, 84.0);
        assert_eq!(q.windows[2].reset_at, Some(7100));
        let cards = q.reset_cards.unwrap();
        assert_eq!(cards.grants[0].resets_left, 2);
        assert_eq!(cards.grants[0].clears, ["five_hour", "seven_day_fable"]);
        assert_eq!(cards.grants[0].label.as_deref(), Some("Fable launch reset"));
        assert!(!cards.grants[0].usable_now, "暂不能兑换不等于没有卡");
    }

    #[test]
    fn newer_chat_updates_only_observed_window_without_stale_reset() {
        let snapshot = || UsageSnapshot { checked_at: 100, reset_cards: None, windows: vec![
            QuotaWindow { label: "5h".into(), percent_used: 10.0, reset_at: Some(150), ..Default::default() },
            QuotaWindow { label: "7d".into(), percent_used: 20.0, reset_at: Some(7000), ..Default::default() },
            QuotaWindow { label: "7d Fable".into(), percent_used: 84.0, reset_at: Some(7100), ..Default::default() },
        ] };
        let chat = DarioRateLimit { util5h: Some(0.6), util7d: Some(0.9),
            observed5h: 200, observed7d: 50, ..Default::default() };
        let q = snapshot().into_quota(Some(&chat));
        assert_eq!(q.windows[0].percent_used, 60.0);
        assert_eq!(q.windows[0].reset_at, None);
        assert_eq!(q.windows[1].percent_used, 20.0);
        assert_eq!(q.windows[1].reset_at, Some(7000));
        assert_eq!(q.windows[2].percent_used, 84.0, "shared chat headers cannot overwrite Fable usage");
        assert_eq!(q.windows[0].observed_at, Some(200));
        assert_eq!(q.windows[1].observed_at, Some(100));
        assert_eq!(q.windows[2].observed_at, Some(100));
        assert!(q.reset_cards.is_none());
    }
}
