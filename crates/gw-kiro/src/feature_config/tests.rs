use super::*;
use std::collections::VecDeque;
use std::sync::atomic::AtomicUsize;

const IDC_FIXTURE: &str = r#"{"configuration":{"78c7d579e89236ca6c016d890379686264c8af802516761b925acef19bbf9136":false,"c92410d7d34d75d13a690064cadf4e2c0c3e3e83ae3f2c0bd8d53e662d64d375":false,"491c8b3f188ae5be961b437c73024b656d57fd347606950cc4c032c2cce8b8d3":true,"b31b5542af9c28f7b82c111c028e609a4abd5fa9e024ba3caf5a77e0eb59faa5":false,"82796ec5c42a09c7bd5340301311d3a87f4554642d505046c5f058933049a2c7":true,"8242f5d7e306898aef7ec21ccbe97fd8e9150efbe8f093b12c8dc8b7d46fb604":"create_response","ac4157e96ecaa1890597e5f56f49be47115fa81ad1f3a0d41a3e00451c4cc201":true,"6897b395e7d1967e77ea41f4fee9068b644e2da48f788ee94bae8f116a9c5f92":true,"541c32e2ff4bb59699ccfa143d8f78018e5d6ec6a115869aeac46836b150b392":true,"5d140a7bff066bbc97e2b97d9abd7f8a532b84760f59593dff7076c2d6c73daa":true,"8693a54f2456ebe8d179e7e0addc5601df205316d89b8f2e3a3d60ea449a3bab":true,"d569f7177d4ed245e41336ec6eb9bdd58d6fb56e4c4701f71ea809c9b8ffaa8e":"create_response","127672fa41e7152c7544bfeef0a3dd6f6bebe5221c32aff3a8e8efa40ccc3a51":true,"18243402108a8b76bf4537db63a2d79804fe3c604fcf09fea444c7bc9900b646":true,"a0d0fe05d166d439c0df96d2781124a5956a578ec8874d0a0ed276094c77c45d":true,"708c2cdd5ce28f0398d5f9effaa0847823b834165ef349dd4c528838c2e1e909":true,"159393879edf6312e91ab23f63054f3fe414604fc7660a06c654c6e5fc2a0381":true,"6c99124f2d8d5a3c0590f85a9c563a3f5b25e38a17fa5b9fee3013b0aac98563":true}}"#;

fn account(id: &str, token: &str) -> Account {
    let extra = serde_json::from_value(serde_json::json!({
        "access_token": token,
        "auth_method": "IdC",
        "kiro_provider": "builderid",
        "profile_arn": "arn:placeholder",
        "region": "us-east-1"
    }))
    .unwrap();
    Account {
        account_id: id.into(),
        provider: "kiro".into(),
        max_concurrency: 1,
        disabled: false,
        created_at: 0,
        extra,
    }
}

fn cli39_account(id: &str) -> Account {
    Account {
        account_id: id.into(),
        provider: "kiro".into(),
        max_concurrency: 1,
        disabled: false,
        created_at: 0,
        extra: serde_json::from_value(serde_json::json!({
            "kiro_api_key": "ksk_test",
            "kiro_endpoint": "auto"
        }))
        .unwrap(),
    }
}

fn config(main: &str, auxiliary: &str, default_v2: bool) -> FeatureConfig {
    let mut values = BTreeMap::new();
    values.insert(
        wire_key(CREATE_RESPONSE_API).unwrap(),
        Value::String(main.into()),
    );
    values.insert(
        wire_key(CREATE_RESPONSE_API_AUXILIARY).unwrap(),
        Value::String(auxiliary.into()),
    );
    values.insert(
        wire_key("vibe_to_default_v2_routing_enabled").unwrap(),
        Value::Bool(default_v2),
    );
    FeatureConfig::from_configuration(values)
}

#[test]
fn 真机_1_6_42_响应解析与声明默认值() {
    let parsed = FeatureConfig::from_response(IDC_FIXTURE).unwrap();
    assert!(parsed.uses_responses(CREATE_RESPONSE_API));
    assert!(parsed.uses_responses(CREATE_RESPONSE_API_AUXILIARY));
    assert!(parsed.default_v2_mode());
    assert!(!parsed.system_field_injection());
    assert_eq!(parsed.ua_group(), UaGroup::Control);
    assert_eq!(parsed.configuration.len(), 18);
    assert_eq!(FeatureConfig::declarations_len(), 43);
    assert_eq!(
        FeatureConfig::default().protocol_group(CREATE_RESPONSE_API),
        ProtocolGroup::Disabled
    );
}

#[test]
fn 真机_哈希键证明盐拼接与大小写正确() {
    assert_eq!(
        wire_key(CREATE_RESPONSE_API).as_deref(),
        Some("8242f5d7e306898aef7ec21ccbe97fd8e9150efbe8f093b12c8dc8b7d46fb604")
    );
    assert_eq!(
        wire_key(CREATE_RESPONSE_API_AUXILIARY).as_deref(),
        Some("d569f7177d4ed245e41336ec6eb9bdd58d6fb56e4c4701f71ea809c9b8ffaa8e")
    );
    assert_eq!(
        wire_key("validation").as_deref(),
        Some("78c7d579e89236ca6c016d890379686264c8af802516761b925acef19bbf9136")
    );
    assert_eq!(
        wire_key("user_agent_refactoring_enabled").as_deref(),
        Some("a5b6a425413d2d7113ac71a60ba25a5e1083da0ad9a3f66da1ea172333e30790")
    );
    assert_eq!(
        wire_key("system_field_injection").as_deref(),
        Some("2baac88264069c460f17175771938783595b0a429862b257a97735a0c6e7c03a")
    );
    for key in [
        "8242f5d7e306898aef7ec21ccbe97fd8e9150efbe8f093b12c8dc8b7d46fb604",
        "d569f7177d4ed245e41336ec6eb9bdd58d6fb56e4c4701f71ea809c9b8ffaa8e",
    ] {
        assert!(FeatureConfig::from_response(IDC_FIXTURE)
            .unwrap()
            .configuration
            .contains_key(key));
    }
}

#[test]
fn feature_body成员序与真机一致() {
    assert_eq!(
        feature_request_body(Some("<redacted>")).unwrap(),
        r#"{"origin":"AI_EDITOR","version":"1.6.42","profileArn":"<redacted>"}"#
    );
    assert_eq!(
        feature_request_body(None).unwrap(),
        r#"{"origin":"AI_EDITOR","version":"1.6.42"}"#
    );
    assert_eq!(
        cli39_feature_request_body().unwrap(),
        r#"{"origin":"KIRO_CLI","version":"3.9.0"}"#
    );
}

#[test]
fn 协议精确比较_env布尔覆盖优先且不伪造字符串开关() {
    let parsed = FeatureConfig::from_response(IDC_FIXTURE).unwrap();
    let env = |name: &str| {
        (name == "KIRO_FEATURE_USER_AGENT_REFACTORING_ENABLED").then(|| " true ".to_string())
    };
    assert_eq!(
        parsed.resolve_with_env("user_agent_refactoring_enabled", env),
        Value::Bool(true)
    );
    let invalid = |_: &str| Some("create_response".to_string());
    assert_eq!(
        FeatureConfig::default().resolve_with_env(CREATE_RESPONSE_API, invalid),
        Value::String("disabled".into()),
        "协议开关不接受伪造的字符串 env；非法值应落本地默认"
    );
}

#[derive(Clone)]
enum Outcome {
    Config(FeatureConfig),
    Failure,
    Delay(Duration, FeatureConfig),
}

struct MockFetch {
    calls: AtomicUsize,
    outcomes: parking_lot::Mutex<VecDeque<Outcome>>,
}

impl MockFetch {
    fn new(outcomes: impl IntoIterator<Item = Outcome>) -> Arc<Self> {
        Arc::new(Self {
            calls: AtomicUsize::new(0),
            outcomes: parking_lot::Mutex::new(outcomes.into_iter().collect()),
        })
    }

    fn calls(&self) -> usize {
        self.calls.load(Ordering::Relaxed)
    }
}

#[async_trait]
impl FeatureFetch for MockFetch {
    async fn fetch(
        &self,
        _: &reqwest::Client,
        _: &Account,
    ) -> Result<FeatureConfig, FeatureFetchError> {
        self.calls.fetch_add(1, Ordering::Relaxed);
        let outcome = { self.outcomes.lock().pop_front().unwrap_or(Outcome::Failure) };
        match outcome {
            Outcome::Config(config) => Ok(config),
            Outcome::Failure => Err(FeatureFetchError::new("mock", "注入失败".into())),
            Outcome::Delay(duration, config) => {
                tokio::time::sleep(duration).await;
                Ok(config)
            }
        }
    }
}

async fn settle() {
    for _ in 0..8 {
        tokio::task::yield_now().await;
    }
}

#[tokio::test(start_paused = true)]
async fn 缓存_TTL到期后台刷新且本次沿用旧值() {
    let fetcher = MockFetch::new([
        Outcome::Config(config("disabled", "disabled", false)),
        Outcome::Config(config("create_response", "create_response", true)),
    ]);
    let service = FeatureConfigService::with_fetcher(fetcher.clone());
    let acc = account("ttl", "token-a");
    let client = reqwest::Client::new();
    let first = service.resolve(&acc, client.clone()).await;
    assert_eq!(
        first.protocol_group(CREATE_RESPONSE_API),
        ProtocolGroup::Disabled
    );
    assert_eq!(fetcher.calls(), 1);
    tokio::time::advance(Duration::from_secs(899)).await;
    service.resolve(&acc, client.clone()).await;
    assert_eq!(fetcher.calls(), 1);
    tokio::time::advance(Duration::from_secs(2)).await;
    let stale = service.resolve(&acc, client.clone()).await;
    assert_eq!(
        stale.protocol_group(CREATE_RESPONSE_API),
        ProtocolGroup::Disabled
    );
    settle().await;
    assert_eq!(fetcher.calls(), 2);
    let fresh = service.resolve(&acc, client).await;
    assert_eq!(
        fresh.protocol_group(CREATE_RESPONSE_API),
        ProtocolGroup::CreateResponse
    );
}

#[tokio::test(start_paused = true)]
async fn 缓存_失败60秒退避并沿用上次成功值() {
    let fetcher = MockFetch::new([
        Outcome::Config(config("create_response", "disabled", true)),
        Outcome::Failure,
        Outcome::Config(config("disabled", "disabled", false)),
    ]);
    let service = FeatureConfigService::with_fetcher(fetcher.clone());
    let acc = account("backoff", "token-a");
    let client = reqwest::Client::new();
    service.resolve(&acc, client.clone()).await;
    tokio::time::advance(Duration::from_secs(901)).await;
    service.resolve(&acc, client.clone()).await;
    settle().await;
    assert_eq!(fetcher.calls(), 2);
    let retained = service.resolve(&acc, client.clone()).await;
    assert!(retained.uses_responses(CREATE_RESPONSE_API));
    tokio::time::advance(Duration::from_secs(59)).await;
    service.resolve(&acc, client.clone()).await;
    settle().await;
    assert_eq!(fetcher.calls(), 2);
    tokio::time::advance(Duration::from_secs(2)).await;
    service.resolve(&acc, client).await;
    settle().await;
    assert_eq!(fetcher.calls(), 3);
}

#[tokio::test(start_paused = true)]
async fn 缓存_首次失败用默认且身份变化重新同步拉取() {
    let fetcher = MockFetch::new([
        Outcome::Failure,
        Outcome::Config(config("create_response", "create_response", true)),
    ]);
    let service = FeatureConfigService::with_fetcher(fetcher.clone());
    let client = reqwest::Client::new();
    let first = service
        .resolve(&account("identity", "old-token"), client.clone())
        .await;
    assert_eq!(
        first.protocol_group(CREATE_RESPONSE_API),
        ProtocolGroup::Disabled
    );
    assert_eq!(fetcher.calls(), 1);
    let changed = service
        .resolve(&account("identity", "new-token"), client)
        .await;
    assert_eq!(fetcher.calls(), 2);
    assert!(changed.uses_responses(CREATE_RESPONSE_API));
}

#[tokio::test(start_paused = true)]
async fn 缓存_同身份首次在途去重() {
    let fetcher = MockFetch::new([Outcome::Delay(
        Duration::from_secs(1),
        config("create_response", "create_response", true),
    )]);
    let service = FeatureConfigService::with_fetcher(fetcher.clone());
    let client = reqwest::Client::new();
    let acc = account("singleflight", "token-a");
    let (a, b) = tokio::join!(
        service.resolve(&acc, client.clone()),
        service.resolve(&acc, client)
    );
    assert_eq!(fetcher.calls(), 1);
    assert!(a.uses_responses(CREATE_RESPONSE_API));
    assert!(b.uses_responses(CREATE_RESPONSE_API));
}

#[tokio::test(start_paused = true)]
async fn 缓存_旧身份在途结果不得覆盖新身份() {
    let fetcher = MockFetch::new([
        Outcome::Delay(
            Duration::from_secs(1),
            config("disabled", "disabled", false),
        ),
        Outcome::Config(config("create_response", "create_response", true)),
    ]);
    let service = FeatureConfigService::with_fetcher(fetcher.clone());
    let old_service = service.clone();
    let old = tokio::spawn(async move {
        old_service
            .resolve(&account("epoch", "old-token"), reqwest::Client::new())
            .await
    });
    settle().await;
    assert_eq!(fetcher.calls(), 1);
    let new_service = service.clone();
    let newer = tokio::spawn(async move {
        new_service
            .resolve(&account("epoch", "new-token"), reqwest::Client::new())
            .await
    });
    let _ = tokio::join!(old, newer);
    assert_eq!(fetcher.calls(), 2);
    let current = service.cached(&account("epoch", "new-token"));
    assert!(current.uses_responses(CREATE_RESPONSE_API));
}

#[tokio::test(start_paused = true)]
async fn 缓存_旧epoch等待与新fetch共用五秒总deadline() {
    let fetcher = MockFetch::new([
        Outcome::Delay(
            Duration::from_secs(4),
            config("disabled", "disabled", false),
        ),
        Outcome::Delay(
            Duration::from_secs(4),
            config("create_response", "create_response", true),
        ),
        Outcome::Config(config("create_response", "create_response", true)),
    ]);
    let service = FeatureConfigService::with_fetcher(fetcher.clone());
    let old_service = service.clone();
    let old = tokio::spawn(async move {
        old_service
            .resolve(
                &account("deadline-epoch", "old-token"),
                reqwest::Client::new(),
            )
            .await
    });
    settle().await;
    assert_eq!(fetcher.calls(), 1);
    let started = Instant::now();
    let timed_out = service
        .resolve(
            &account("deadline-epoch", "new-token"),
            reqwest::Client::new(),
        )
        .await;
    assert!(started.elapsed() <= Duration::from_secs(5));
    assert_eq!(started.elapsed(), Duration::from_secs(5));
    assert_eq!(
        timed_out.protocol_group(CREATE_RESPONSE_API),
        ProtocolGroup::Disabled
    );
    assert_eq!(fetcher.calls(), 2);
    old.await.unwrap();
    tokio::time::advance(Duration::from_secs(1)).await;
    settle().await;
    assert_eq!(fetcher.calls(), 3, "超时后的新 identity 应转入后台刷新");
    let refreshed = service.cached(&account("deadline-epoch", "new-token"));
    assert!(refreshed.uses_responses(CREATE_RESPONSE_API));
}

#[tokio::test(start_paused = true)]
async fn 缓存_首次拉取五秒超时后落默认() {
    let fetcher = MockFetch::new([Outcome::Delay(
        Duration::from_secs(10),
        config("create_response", "create_response", true),
    )]);
    let service = FeatureConfigService::with_fetcher(fetcher.clone());
    let started = Instant::now();
    let resolved = service
        .resolve(&account("timeout", "token-a"), reqwest::Client::new())
        .await;
    assert_eq!(started.elapsed(), Duration::from_secs(5));
    assert_eq!(
        resolved.protocol_group(CREATE_RESPONSE_API),
        ProtocolGroup::Disabled
    );
    assert_eq!(fetcher.calls(), 1);
    assert_eq!(service.health_snapshot()["last_error_type"], "timeout");
}

#[tokio::test(start_paused = true)]
async fn cli39首次两秒未决走generate且后续就绪可换responses() {
    let enabled = config("create_response", "create_response", false);
    let fetcher = MockFetch::new([
        Outcome::Delay(Duration::from_secs(3), enabled.clone()),
        Outcome::Config(enabled),
    ]);
    let service = FeatureConfigService::with_fetcher(fetcher.clone());
    let account = cli39_account("cli39-feature-gate");
    let client = reqwest::Client::new();
    let started = Instant::now();
    let first = service.resolve(&account, client.clone()).await;
    assert_eq!(started.elapsed(), Duration::from_secs(2));
    assert_eq!(first.protocol_group(CREATE_RESPONSE_API), ProtocolGroup::Disabled);
    assert_eq!(
        crate::protocol::uses_responses(
            &account,
            "same-session",
            crate::endpoint::CallPath::Main,
            &first,
        ),
        Some(false)
    );
    settle().await;
    assert_eq!(fetcher.calls(), 2);
    let ready = service.resolve(&account, client).await;
    assert_eq!(
        crate::protocol::uses_responses(
            &account,
            "same-session",
            crate::endpoint::CallPath::Main,
            &ready,
        ),
        Some(true),
        "同会话后续调用应按最新就绪结果换臂，不能沿用第一次 pin"
    );
}

#[tokio::test(start_paused = true)]
async fn 缓存_24小时未resolve被清扫且health不再统计() {
    let fetcher = MockFetch::new([
        Outcome::Config(config("create_response", "create_response", true)),
        Outcome::Config(config("create_response", "create_response", true)),
    ]);
    let service = FeatureConfigService::with_fetcher(fetcher);
    service
        .resolve(&account("idle-entry", "token-a"), reqwest::Client::new())
        .await;
    assert_eq!(service.health_snapshot()["fetched_accounts"], 1);
    tokio::time::advance(ENTRY_IDLE_TTL).await;
    let idle_health = service.health_snapshot();
    assert_eq!(idle_health["fetched_accounts"], 0);
    assert_eq!(idle_health["create_response_api"]["create_response"], 0);
    service
        .resolve(&account("active-entry", "token-b"), reqwest::Client::new())
        .await;
    assert!(!service.entries.lock().contains_key("idle-entry"));
    assert!(service.entries.lock().contains_key("active-entry"));
    assert_eq!(service.health_snapshot()["fetched_accounts"], 1);
}

#[tokio::test(start_paused = true)]
async fn 缓存_条目满4096时淘汰最久未resolve项() {
    let fetcher = MockFetch::new([Outcome::Config(config(
        "create_response",
        "create_response",
        true,
    ))]);
    let service = FeatureConfigService::with_fetcher(fetcher);
    let start = Instant::now() - Duration::from_secs(MAX_CACHE_ENTRIES as u64);
    for index in 0..MAX_CACHE_ENTRIES {
        let account_id = format!("capacity-{index}");
        let identity = FeatureIdentity::new(&account(&account_id, "token-a"));
        let entry = Arc::new(CacheEntry::new(
            identity,
            start + Duration::from_secs(index as u64),
        ));
        service.entries.lock().insert(account_id, entry);
    }
    service
        .resolve(
            &account("capacity-overflow", "token-b"),
            reqwest::Client::new(),
        )
        .await;
    assert_eq!(service.entries.lock().len(), MAX_CACHE_ENTRIES);
    assert!(!service.entries.lock().contains_key("capacity-0"));
    assert!(service.entries.lock().contains_key("capacity-overflow"));
}

/// 并发首请求:leader 还在发请求时,跟随者先超时 —— 跟随者**不得**把 entry 写成 timeout,
/// 也不得额外触发后台补拉;leader 随后成功的结果必须落地。
#[tokio::test(start_paused = true)]
async fn 并发首请求_跟随者超时不改共享状态且leader结果落地() {
    let enabled = config("create_response", "create_response", false);
    let fetcher = MockFetch::new([Outcome::Delay(Duration::from_millis(300), enabled.clone())]);
    let service = FeatureConfigService::with_fetcher(fetcher.clone());
    let account = cli39_account("cli39-follower");
    let client = reqwest::Client::new();

    let leader_service = service.clone();
    let leader_account = account.clone();
    let leader_client = client.clone();
    let leader = tokio::spawn(async move {
        leader_service
            .resolve(&leader_account, leader_client)
            .await
    });
    settle().await;
    assert_eq!(fetcher.calls(), 1, "leader 已真正发出请求");

    // 跟随者:同一账号、更短的等待窗口(10ms),在 leader 完成前超时。
    let mut follower_account = account.clone();
    follower_account.extra.insert(
        crate::cli_api_key::FEATURE_WAIT_KEY.into(),
        serde_json::json!(10),
    );
    let follower = service.resolve(&follower_account, client.clone()).await;
    assert_eq!(
        follower.protocol_group(CREATE_RESPONSE_API),
        ProtocolGroup::Disabled,
        "跟随者超时只返回当前快照"
    );
    // 共享状态不得被跟随者污染:没有 timeout 错误、没有额外后台补拉。
    assert_eq!(
        service.health_snapshot()["last_error_type"],
        serde_json::Value::Null,
        "跟随者超时不得写 last_error"
    );
    assert_eq!(fetcher.calls(), 1, "跟随者不得触发后台补拉");

    let resolved = leader.await.unwrap();
    assert!(resolved.uses_responses(CREATE_RESPONSE_API));
    assert_eq!(fetcher.calls(), 1, "leader 成功即可,不应有第二次拉取");
    let cached = service.cached(&account);
    assert!(cached.uses_responses(CREATE_RESPONSE_API));
    assert_eq!(
        service.health_snapshot()["last_error_type"],
        serde_json::Value::Null
    );
}

#[tokio::test]
async fn 健康汇总只有分组计数和错误类型() {
    let fetcher = MockFetch::new([Outcome::Config(config("create_response", "unknown", true))]);
    let service = FeatureConfigService::with_fetcher(fetcher);
    service
        .resolve(
            &account("health", "never-print-this-token"),
            reqwest::Client::new(),
        )
        .await;
    let health = service.health_snapshot();
    assert_eq!(health["fetched_accounts"], 1);
    assert_eq!(health["create_response_api"]["create_response"], 1);
    assert_eq!(health["create_response_api_auxiliary"]["unknown"], 1);
    let text = health.to_string();
    assert!(!text.contains("never-print-this-token"));
    assert!(!text.contains("arn:placeholder"));
    assert!(!text.contains("health"));
}
