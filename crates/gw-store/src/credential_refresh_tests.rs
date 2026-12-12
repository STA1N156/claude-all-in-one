//! 原 `apply_account_extra_changes` 条件写的凭据刷新回归测试。

use crate::SqliteStore;
use gw_core::account::{ExtraChange, ExtraChanges};
use std::sync::{Arc, Barrier};

fn refresh_changes(access: &str, refresh: &str, expires: &str) -> ExtraChanges {
    [
        (
            "access_token",
            serde_json::json!("at-old"),
            serde_json::json!(access),
        ),
        (
            "refresh_token",
            serde_json::json!("rt-old"),
            serde_json::json!(refresh),
        ),
        (
            "expires_at",
            serde_json::json!("old"),
            serde_json::json!(expires),
        ),
    ]
    .into_iter()
    .map(|(key, previous, value)| {
        (
            key.to_string(),
            ExtraChange {
                previous: Some(previous),
                value: Some(value),
                revision: 1,
                requires_credentials: true,
            },
        )
    })
    .collect()
}

#[test]
fn 原实现_同一旧rt双刷新只有一个写入另一个读到新值() {
    let store = Arc::new(SqliteStore::open_in_memory().unwrap());
    store
        .create_account(
            "cas-test",
            "G0",
            "kiro",
            1,
            r#"{"access_token":"at-old","refresh_token":"rt-old","expires_at":"old","region":"us-east-1"}"#,
        )
        .unwrap();
    let barrier = Arc::new(Barrier::new(3));
    let mut workers = Vec::new();
    for (access, refresh, expires) in [
        ("at-a", "rt-a", "2027-01-01T00:00:00Z"),
        ("at-b", "rt-b", "2028-01-01T00:00:00Z"),
    ] {
        let store = store.clone();
        let barrier = barrier.clone();
        workers.push(std::thread::spawn(move || {
            barrier.wait();
            store
                .apply_account_extra_changes("cas-test", &refresh_changes(access, refresh, expires))
                .unwrap()
                .unwrap()
        }));
    }
    barrier.wait();
    let first = workers.remove(0).join().unwrap();
    let second = workers.remove(0).join().unwrap();
    assert_eq!(first, second, "后完成者必须读到先完成者的新值，不得覆盖");
    let winner = first["refresh_token"].as_str().unwrap();
    assert!(winner == "rt-a" || winner == "rt-b");
    let expected_access = if winner == "rt-a" { "at-a" } else { "at-b" };
    let expected_expiry = if winner == "rt-a" {
        "2027-01-01T00:00:00Z"
    } else {
        "2028-01-01T00:00:00Z"
    };
    assert_eq!(first["access_token"], expected_access);
    assert_eq!(first["expires_at"], expected_expiry);
    assert_eq!(first["region"], "us-east-1");
    let stored = store.get_account("cas-test").unwrap().unwrap();
    let stored: serde_json::Value = serde_json::from_str(&stored.extra).unwrap();
    assert_eq!(stored["refresh_token"], winner);
    assert_eq!(stored["access_token"], expected_access);
    assert_eq!(stored["expires_at"], expected_expiry);
}

#[test]
fn 原实现_rt不滚动也写入access与expires同一快照() {
    let store = SqliteStore::open_in_memory().unwrap();
    store
        .create_account(
            "same-rt-test",
            "G0",
            "kiro",
            1,
            r#"{"access_token":"at-old","refresh_token":"rt-old","expires_at":"old"}"#,
        )
        .unwrap();
    let actual = store
        .apply_account_extra_changes(
            "same-rt-test",
            &refresh_changes("at-new", "rt-old", "2029-01-01T00:00:00Z"),
        )
        .unwrap()
        .unwrap();
    assert_eq!(actual["access_token"], "at-new");
    assert_eq!(actual["refresh_token"], "rt-old");
    assert_eq!(actual["expires_at"], "2029-01-01T00:00:00Z");
    let stored = store.get_account("same-rt-test").unwrap().unwrap();
    let stored: serde_json::Value = serde_json::from_str(&stored.extra).unwrap();
    assert_eq!(
        stored,
        serde_json::json!({
            "access_token": "at-new",
            "refresh_token": "rt-old",
            "expires_at": "2029-01-01T00:00:00Z"
        })
    );
}

#[test]
fn 原实现_损坏extra报错且不覆盖旧内容() {
    let store = SqliteStore::open_in_memory().unwrap();
    store
        .create_account("broken-extra-test", "G0", "kiro", 1, "{}")
        .unwrap();
    store
        .conn
        .lock()
        .execute(
            "UPDATE accounts SET extra = ?1 WHERE account_id = ?2",
            ("not-json", "broken-extra-test"),
        )
        .unwrap();
    assert!(store
        .apply_account_extra_changes(
            "broken-extra-test",
            &refresh_changes("at-new", "rt-new", "new"),
        )
        .is_err());
    assert_eq!(
        store
            .get_account("broken-extra-test")
            .unwrap()
            .unwrap()
            .extra,
        "not-json"
    );
}
