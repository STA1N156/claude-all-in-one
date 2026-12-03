//! 拦截审核结论表:管理员对每份拒答证据(`refusal-evidence/*.json.gz`)下的结论与备注。
//!
//! 证据文件 48 小时后会被 worker 清掉,结论单独存库、不随文件删除,事后还能按结论统计。
//! 只新增表,不改已有表:还没升级的老镜像不读它,完全不受影响。

use std::collections::HashMap;

use crate::SqliteStore;

pub(crate) const REFUSAL_REVIEWS_SCHEMA: &str = r#"
CREATE TABLE IF NOT EXISTS refusal_reviews (
    name        TEXT PRIMARY KEY,
    verdict     TEXT NOT NULL DEFAULT '',
    note        TEXT NOT NULL DEFAULT '',
    updated_at  INTEGER NOT NULL DEFAULT (strftime('%s','now'))
);
"#;

/// 一条审核结论。`verdict` 取值由 admin 层校验(violation / template / false_positive / pending)。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RefusalReviewRow {
    pub name: String,
    pub verdict: String,
    pub note: String,
    pub updated_at: i64,
}

impl SqliteStore {
    /// 全部结论,按文件名索引(条数 = 审核过的证据数,量级几千,整表读即可)。
    pub fn list_refusal_reviews(&self) -> anyhow::Result<HashMap<String, RefusalReviewRow>> {
        let conn = self.conn.lock();
        let mut st = conn.prepare("SELECT name, verdict, note, updated_at FROM refusal_reviews")?;
        let rows = st
            .query_map([], |r| {
                Ok(RefusalReviewRow {
                    name: r.get(0)?,
                    verdict: r.get(1)?,
                    note: r.get(2)?,
                    updated_at: r.get(3)?,
                })
            })?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows.into_iter().map(|r| (r.name.clone(), r)).collect())
    }

    /// 写入(覆盖)一条结论。`verdict` 为空串且备注为空 = 撤销结论(删行)。
    pub fn put_refusal_review(&self, name: &str, verdict: &str, note: &str) -> anyhow::Result<()> {
        let conn = self.conn.lock();
        if verdict.is_empty() && note.is_empty() {
            conn.execute("DELETE FROM refusal_reviews WHERE name = ?1", [name])?;
            return Ok(());
        }
        conn.execute(
            "INSERT INTO refusal_reviews (name, verdict, note, updated_at) \
             VALUES (?1, ?2, ?3, strftime('%s','now')) \
             ON CONFLICT(name) DO UPDATE SET verdict = excluded.verdict, note = excluded.note, \
             updated_at = excluded.updated_at",
            (name, verdict, note),
        )?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use crate::SqliteStore;

    #[test]
    fn 结论写入覆盖与撤销() {
        let s = SqliteStore::open_in_memory().unwrap();
        assert!(s.list_refusal_reviews().unwrap().is_empty());
        s.put_refusal_review("1-m-a.json.gz", "violation", "越狱").unwrap();
        s.put_refusal_review("1-m-a.json.gz", "template", "Chatbox 系统提示").unwrap();
        s.put_refusal_review("2-m-b.json.gz", "pending", "").unwrap();
        let all = s.list_refusal_reviews().unwrap();
        assert_eq!(all.len(), 2);
        let r = &all["1-m-a.json.gz"];
        assert_eq!((r.verdict.as_str(), r.note.as_str()), ("template", "Chatbox 系统提示"));
        s.put_refusal_review("2-m-b.json.gz", "", "").unwrap();
        assert_eq!(s.list_refusal_reviews().unwrap().len(), 1, "空结论空备注 = 撤销");
    }
}
