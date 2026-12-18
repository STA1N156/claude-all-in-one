use std::collections::BTreeMap;

use gw_core::account::{ExtraChange, ExtraChanges, GOOGLE_PLAN_REV_KEY};
use gw_core::store::{
    AccountPatch, RequestLog, RequestLogFilter, UsageRecord, UsageSink,
};

use crate::{
    AccountExtraEdit, GooglePlanBindOutcome, GooglePlanImportMergeOutcome, LaneFilter,
    PoolBreakerScope, ResetPoolBreakerOutcome, SqliteStore, UpdateAccountOutcome,
};

#[tokio::test]
async fn lane_columns_roundtrip_filter_and_usage_isolation() {
    let store = SqliteStore::open_in_memory().unwrap();
    store.create_account("agy-hybrid", "AGY", "agy", 2, "{}").unwrap();

    let log_agy = RequestLog {
        client_key_id: "k1".into(),
        account_id: "agy-hybrid".into(),
        model: "gemini-4-neon".into(),
        stream: true,
        success: true,
        status_code: Some(200),
        error_kind: None,
        duration_ms: Some(120),
        ttfb_ms: Some(40),
        input_tokens: 100,
        output_tokens: 20,
        cache_read_tokens: 0,
        cache_creation_tokens: 0,
        reported_tokens: 100,
        real_cache_read_tokens: 0,
        metering_credit: 0.0,
        client_payload: "{}".into(),
        kiro_payload: "{}".into(),
        response_payload: "{}".into(),
        blobs: Vec::new(),
        end_user: String::new(),
        lane: "agy".into(),
    };
    let mut log_gp = log_agy.clone();
    log_gp.lane = "google-plan".into();
    store.insert_request_log(&log_agy, 100).unwrap();
    store.insert_request_log(&log_gp, 100).unwrap();

    let all = store.list_request_logs(&RequestLogFilter::default(), 50).unwrap();
    assert_eq!(all.len(), 2);
    let only_gp = store
        .list_request_logs(
            &RequestLogFilter {
                lane: Some("google-plan".into()),
                ..Default::default()
            },
            50,
        )
        .unwrap();
    assert_eq!(only_gp.len(), 1);
    assert_eq!(only_gp[0].lane, "google-plan");

    store
        .record(UsageRecord {
            client_key_id: "k1".into(),
            end_user: String::new(),
            lane: "agy".into(),
            account_id: "agy-hybrid".into(),
            model: "gemini-4-neon".into(),
            service_tier: String::new(),
            input_tokens: 1000,
            output_tokens: 100,
            cache_read_tokens: 0,
            cache_creation_tokens: 0,
            real_cache_read_tokens: 0,
            metering_credit: 0.0,
            success: true,
        })
        .await
        .unwrap();
    store
        .record(UsageRecord {
            client_key_id: "k1".into(),
            end_user: String::new(),
            lane: "google-plan".into(),
            account_id: "agy-hybrid".into(),
            model: "gemini-4-neon".into(),
            service_tier: String::new(),
            input_tokens: 2000,
            output_tokens: 300,
            cache_read_tokens: 500,
            cache_creation_tokens: 0,
            real_cache_read_tokens: 500,
            metering_credit: 0.0,
            success: true,
        })
        .await
        .unwrap();

    let gp_rows = store
        .usage_by_model_for_account_with_lane(
            "agy-hybrid",
            0,
            i64::MAX,
            u64::MAX,
            LaneFilter::Include("google-plan"),
        )
        .unwrap();
    assert_eq!(gp_rows.len(), 1);
    assert_eq!(gp_rows[0].1.input_tokens, 2000);
    assert_eq!(gp_rows[0].1.output_tokens, 300);

    let non_gp_rows = store
        .usage_by_model_for_account_with_lane(
            "agy-hybrid",
            0,
            i64::MAX,
            u64::MAX,
            LaneFilter::Exclude("google-plan"),
        )
        .unwrap();
    assert_eq!(non_gp_rows.len(), 1);
    assert_eq!(non_gp_rows[0].1.input_tokens, 1000);
}

#[test]
fn bind_reauth_unbind_and_import_merge_enforce_cas_and_proxy_alignment() {
    let store = SqliteStore::open_in_memory().unwrap();
    store
        .create_account(
            "agy-1",
            "AGY",
            "agy",
            2,
            r#"{"refresh_token":"agy-rt","proxy":"http://p1:8080"}"#,
        )
        .unwrap();
    assert!(!store.has_google_plan_bound_in_owner("AGY").unwrap());

    let row = store.get_account("agy-1").unwrap().unwrap();
    let mut gp_fields = serde_json::Map::new();
    gp_fields.insert("google_plan_refresh_token".into(), serde_json::json!("gp-rt-1"));
    gp_fields.insert("google_plan_dpop_key".into(), serde_json::json!("jwk-1"));
    gp_fields.insert("google_plan_sub".into(), serde_json::json!("sub-1"));
    gp_fields.insert("google_plan_email".into(), serde_json::json!("u@example.com"));

    // Proxy drift rejected
    let drifted = store
        .bind_google_plan_if_rev(
            "agy-1",
            "AGY",
            Some("http://wrong:8080"),
            Some(row.created_at),
            None,
            false,
            &gp_fields,
        )
        .unwrap();
    assert_eq!(drifted, GooglePlanBindOutcome::Drifted);

    // Valid initial bind succeeds
    let ok = store
        .bind_google_plan_if_rev(
            "agy-1",
            "AGY",
            Some("http://p1:8080"),
            Some(row.created_at),
            None,
            false,
            &gp_fields,
        )
        .unwrap();
    assert_eq!(ok, GooglePlanBindOutcome::Ok);
    assert!(store.has_google_plan_bound_in_owner("AGY").unwrap());

    // Stale rev rejected on re-bind
    let stale = store
        .bind_google_plan_if_rev(
            "agy-1",
            "AGY",
            Some("http://p1:8080"),
            Some(row.created_at),
            None,
            true,
            &gp_fields,
        )
        .unwrap();
    assert_eq!(stale, GooglePlanBindOutcome::Conflict);

    // Sub mismatch rejected even with current rev
    let extra: serde_json::Map<String, serde_json::Value> =
        serde_json::from_str(&store.get_account("agy-1").unwrap().unwrap().extra).unwrap();
    let cur_rev = extra[GOOGLE_PLAN_REV_KEY].as_str().unwrap().to_string();
    let mut bad_sub = gp_fields.clone();
    bad_sub.insert("google_plan_sub".into(), serde_json::json!("sub-other"));
    let mismatch = store
        .bind_google_plan_if_rev(
            "agy-1",
            "AGY",
            Some("http://p1:8080"),
            Some(row.created_at),
            Some(&cur_rev),
            true,
            &bad_sub,
        )
        .unwrap();
    assert_eq!(mismatch, GooglePlanBindOutcome::SubMismatch);

    // H2 proxy alignment conflict when AGY channel is active and admin tries to split google_plan_proxy
    let conflict = store
        .update_account_from_admin(
            "agy-1",
            &AccountPatch {
                extra: Some(r#"{"google_plan_proxy":"http://other:9090"}"#.into()),
                ..Default::default()
            },
            AccountExtraEdit::Merge,
        )
        .unwrap();
    assert!(matches!(conflict, UpdateAccountOutcome::ProxyAlignmentConflict(_)));

    // Import merge duplicate vs credential rotation
    let dup = store
        .merge_google_plan_import_if_rev_checked(
            "agy-1",
            "AGY",
            Some("http://p1:8080"),
            Some(row.created_at),
            Some(&cur_rev),
            &gp_fields,
            None,
            false,
            false,
        )
        .unwrap();
    assert_eq!(dup, GooglePlanImportMergeOutcome::Duplicate);

    let mut rotated = gp_fields.clone();
    rotated.insert("google_plan_refresh_token".into(), serde_json::json!("gp-rt-2"));
    let merged = store
        .merge_google_plan_import_if_rev_checked(
            "agy-1",
            "AGY",
            Some("http://p1:8080"),
            Some(row.created_at),
            Some(&cur_rev),
            &rotated,
            None,
            false,
            false,
        )
        .unwrap();
    assert_eq!(
        merged,
        GooglePlanImportMergeOutcome::Merged {
            credentials_rotated: true
        }
    );

    // Unbind removes all google_plan_* keys and advances rev
    assert!(store.unbind_google_plan("agy-1").unwrap());
    assert!(!store.has_google_plan_bound_in_owner("AGY").unwrap());
}

#[test]
fn apply_account_extra_changes_isolates_primary_and_google_plan_chains_and_normalizes_null() {
    let store = SqliteStore::open_in_memory().unwrap();
    store
        .create_account(
            "agy-dual",
            "AGY",
            "agy",
            2,
            r#"{"refresh_token":"agy-rt-new","access_token":"agy-at-new","google_plan_refresh_token":"gp-rt-1","google_plan_dpop_key":"jwk-1","google_plan_access_token":null}"#,
        )
        .unwrap();

    // Primary chain conflicted (stale previous), but Google Plan chain matches (null == None)
    let mut changes: ExtraChanges = BTreeMap::new();
    changes.insert(
        "access_token".into(),
        ExtraChange {
            previous: Some(serde_json::json!("agy-at-old")),
            value: Some(serde_json::json!("agy-at-stale-write")),
            requires_credentials: true,
            revision: 1,
        },
    );
    changes.insert(
        "google_plan_access_token".into(),
        ExtraChange {
            previous: None,
            value: Some(serde_json::json!("gp-at-fresh")),
            requires_credentials: true,
            revision: 1,
        },
    );
    changes.insert(
        "google_plan_expires_at".into(),
        ExtraChange {
            previous: None,
            value: Some(serde_json::json!(1_900_000_000i64)),
            requires_credentials: true,
            revision: 1,
        },
    );

    let after = store
        .apply_account_extra_changes("agy-dual", &changes)
        .unwrap()
        .unwrap();
    assert_eq!(
        after.get("access_token").and_then(|v| v.as_str()),
        Some("agy-at-new"),
        "primary conflict must not overwrite newer AGY access_token"
    );
    assert_eq!(
        after.get("google_plan_access_token").and_then(|v| v.as_str()),
        Some("gp-at-fresh"),
        "google_plan chain must succeed independently and treat stored null as absent"
    );
}

#[test]
fn dpop_nonce_crud_sig_secret_and_google_plan_pool_breaker_cas() {
    let store = SqliteStore::open_in_memory().unwrap();
    store.upsert_dpop_nonce("a1", "fp-old", "nonce-1").unwrap();
    store.upsert_dpop_nonce("a1", "fp-new", "nonce-2").unwrap();
    let rows = store.load_dpop_nonces().unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].key_fp, "fp-new");
    assert_eq!(rows[0].nonce, "nonce-2");
    assert_eq!(store.delete_dpop_nonce("a1", None).unwrap(), 1);
    assert!(store.load_dpop_nonces().unwrap().is_empty());

    // Persistent AEAD sig secret idempotent & fail-closed on corruption
    let s1 = store.get_or_init_google_plan_sig_secret().unwrap();
    let s2 = store.get_or_init_google_plan_sig_secret().unwrap();
    assert_eq!(s1, s2);
    store
        .upsert_kv(SqliteStore::KEY_GOOGLE_PLAN_SIG_SECRET, "not-valid-32-bytes")
        .unwrap();
    assert!(store.get_or_init_google_plan_sig_secret().is_err());

    // Scoped GooglePlan pool breaker generation & 2-phase CAS reset
    let scope = PoolBreakerScope::GooglePlan;
    let gen0 = store.pool_breaker_generation(scope).unwrap();
    assert_eq!(gen0, None);
    let tripped = store.pause_google_plan_pool_breaker("gp-1", gen0, 1000).unwrap();
    assert!(tripped.is_some());
    let ver1 = store.pool_breaker_version(scope).unwrap();
    assert_eq!(ver1.tripped_at, Some(1000));

    // Concurrent trip invalidates expected version
    store
        .persist_pool_breaker_state(
            scope,
            r#"{"tripped_at":2000,"events":[{"account":"gp-2","kind":"google_plan_client_disabled","at":2000}]}"#,
        )
        .unwrap();
    let stale = store.reset_pool_breaker_if_version(scope, &ver1, 2500).unwrap();
    assert!(matches!(stale, ResetPoolBreakerOutcome::Stale { .. }));

    let ver2 = store.pool_breaker_version(scope).unwrap();
    let reset = store.reset_pool_breaker_if_version(scope, &ver2, 2500).unwrap();
    assert_eq!(reset, ResetPoolBreakerOutcome::Reset { reset_at: 2500 });
    // Stale generation cannot re-trip after reset
    assert!(store.pause_google_plan_pool_breaker("gp-1", gen0, 3000).unwrap().is_none());
}
