use super::*;

use std::sync::atomic::{AtomicUsize, Ordering};

use crate::models_api::UpstreamModel;

fn model(id: &str, default: Option<&str>) -> UpstreamModel {
    UpstreamModel {
        model_id: id.into(),
        model_name: None,
        provider: None,
        rate_multiplier: None,
        rate_unit: None,
        max_input_tokens: None,
        max_output_tokens: None,
        effort_levels: default.map(|value| vec![value.into()]).unwrap_or_default(),
        effort_schema_path: default.map(|_| "output_config".into()),
        default_effort_level: default.map(str::to_string),
        status: None,
        consent_status: None,
        refusal_fallback_models: Vec::new(),
        thinking_toggleable: None,
        default_thinking_enabled: None,
    }
}

fn catalog(models: Vec<UpstreamModel>) -> ModelCatalog {
    ModelCatalog {
        models,
        default_model: None,
        fetched_at: 0,
        fetched_by: "account-1".into(),
    }
}

fn account() -> Account {
    Account {
        account_id: "account-1".into(),
        provider: "kiro".into(),
        max_concurrency: 1,
        disabled: false,
        created_at: 0,
        extra: Default::default(),
    }
}

struct MockFetch {
    calls: AtomicUsize,
    delay: Duration,
    catalog: ModelCatalog,
}

#[async_trait]
impl CatalogFetch for MockFetch {
    async fn fetch(
        &self,
        _client: &reqwest::Client,
        _account: &Account,
        _feature: &crate::feature_config::FeatureConfig,
    ) -> Result<ModelCatalog, UpstreamError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        tokio::time::sleep(self.delay).await;
        Ok(self.catalog.clone())
    }
}

fn service(delay: Duration, catalog: ModelCatalog) -> (Arc<ModelCatalogService>, Arc<MockFetch>) {
    let fetcher = Arc::new(MockFetch {
        calls: AtomicUsize::new(0),
        delay,
        catalog,
    });
    (ModelCatalogService::with_fetcher(fetcher.clone()), fetcher)
}

#[tokio::test(start_paused = true)]
async fn 非空目录按号缓存三百秒() {
    let (service, fetcher) = service(
        Duration::ZERO,
        catalog(vec![model("claude-sonnet-5.5", Some("high"))]),
    );
    let account = account();
    let first = service
        .resolve(
            &account,
            reqwest::Client::new(),
            Default::default(),
            Duration::from_secs(5),
        )
        .await;
    assert_eq!(first.unwrap().models.len(), 1);
    tokio::time::advance(Duration::from_secs(299)).await;
    service
        .resolve(
            &account,
            reqwest::Client::new(),
            Default::default(),
            Duration::from_secs(5),
        )
        .await;
    assert_eq!(fetcher.calls.load(Ordering::SeqCst), 1);
}

#[tokio::test(start_paused = true)]
async fn 空目录三十秒后后台重取() {
    let (service, fetcher) = service(Duration::ZERO, catalog(Vec::new()));
    let account = account();
    service
        .resolve(
            &account,
            reqwest::Client::new(),
            Default::default(),
            Duration::from_secs(5),
        )
        .await;
    tokio::time::advance(Duration::from_secs(29)).await;
    service
        .resolve(
            &account,
            reqwest::Client::new(),
            Default::default(),
            Duration::from_secs(5),
        )
        .await;
    assert_eq!(fetcher.calls.load(Ordering::SeqCst), 1);
    tokio::time::advance(Duration::from_secs(2)).await;
    service
        .resolve(
            &account,
            reqwest::Client::new(),
            Default::default(),
            Duration::from_secs(5),
        )
        .await;
    tokio::task::yield_now().await;
    assert_eq!(fetcher.calls.load(Ordering::SeqCst), 2);
}

#[tokio::test(start_paused = true)]
async fn 冷拉取五秒转后台且同号不重复请求() {
    let (service, fetcher) = service(
        Duration::from_secs(10),
        catalog(vec![model("claude-sonnet-5.5", Some("high"))]),
    );
    let account = account();
    let first = service
        .resolve(
            &account,
            reqwest::Client::new(),
            Default::default(),
            Duration::from_secs(5),
        )
        .await;
    assert!(first.is_none());
    assert_eq!(fetcher.calls.load(Ordering::SeqCst), 1);
    let second = service
        .resolve(
            &account,
            reqwest::Client::new(),
            Default::default(),
            Duration::from_secs(5),
        )
        .await;
    assert_eq!(second.unwrap().models.len(), 1);
    assert_eq!(
        fetcher.calls.load(Ordering::SeqCst),
        1,
        "必须共享同一在途拉取"
    );
}

#[test]
fn auto按目录原始id查找且无需静态模型表() {
    let catalog = catalog(vec![model("auto", None)]);
    assert!(model_for_request(Some(&catalog), "auto").is_some());
    assert!(model_for_request(None, "auto").is_none());
}
