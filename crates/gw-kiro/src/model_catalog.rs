//! 聊天路径按需、按号的模型目录缓存；在 1.6.42 与 CLI39 端点启用。

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use futures::future::{BoxFuture, Shared};
use futures::FutureExt;
use gw_core::account::Account;
use gw_core::error::UpstreamError;
use sha2::{Digest, Sha256};
use tokio::time::Instant;

use super::models_api::ModelCatalog;

const SUCCESS_TTL: Duration = Duration::from_secs(300);
const EMPTY_OR_FAILURE_TTL: Duration = Duration::from_secs(30);
const FETCH_TIMEOUT: Duration = Duration::from_secs(30);
const ENTRY_IDLE_TTL: Duration = Duration::from_secs(24 * 60 * 60);
const MAX_CACHE_ENTRIES: usize = 4096;

#[async_trait]
pub(crate) trait CatalogFetch: Send + Sync {
    async fn fetch(
        &self,
        client: &reqwest::Client,
        account: &Account,
        feature: &crate::feature_config::FeatureConfig,
    ) -> Result<ModelCatalog, UpstreamError>;
}

struct HttpCatalogFetch;

#[async_trait]
impl CatalogFetch for HttpCatalogFetch {
    async fn fetch(
        &self,
        client: &reqwest::Client,
        account: &Account,
        feature: &crate::feature_config::FeatureConfig,
    ) -> Result<ModelCatalog, UpstreamError> {
        crate::models_api::list_available_models(client, account, feature).await
    }
}

#[derive(Clone, PartialEq, Eq)]
struct CatalogIdentity {
    profile_arn: Option<String>,
    region: String,
    origin: String,
    token_sha256_prefix: String,
    effective_profile: &'static str,
}

impl CatalogIdentity {
    fn new(account: &Account) -> Self {
        let token = crate::headers::bearer_token(account).unwrap_or("");
        let digest = Sha256::digest(token.as_bytes());
        let token_sha256_prefix = digest[..8]
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect();
        Self {
            profile_arn: crate::headers::resolve_profile_arn(account),
            region: crate::feature_config::account_region(account),
            origin: if crate::machine_id::is_api_key_credential(account) {
                crate::cli_api_key::ORIGIN.into()
            } else {
                "AI_EDITOR".into()
            },
            token_sha256_prefix,
            effective_profile: if crate::machine_id::is_api_key_credential(account) {
                crate::cli_api_key::EFFECTIVE_PROFILE
            } else {
                "ide_1_6_42"
            },
        }
    }
}

struct EntryState {
    identity: CatalogIdentity,
    catalog: Option<ModelCatalog>,
    attempted: bool,
    next_refresh: Instant,
    last_resolve: Instant,
    in_flight: Option<Shared<BoxFuture<'static, ()>>>,
}

impl EntryState {
    fn new(identity: CatalogIdentity, now: Instant) -> Self {
        Self {
            identity,
            catalog: None,
            attempted: false,
            next_refresh: now,
            last_resolve: now,
            in_flight: None,
        }
    }
}

struct CacheEntry {
    state: parking_lot::Mutex<EntryState>,
}

pub(crate) struct ModelCatalogService {
    entries: parking_lot::Mutex<HashMap<String, Arc<CacheEntry>>>,
    fetcher: Arc<dyn CatalogFetch>,
}

impl ModelCatalogService {
    pub(crate) fn new() -> Arc<Self> {
        Arc::new(Self {
            entries: parking_lot::Mutex::new(HashMap::new()),
            fetcher: Arc::new(HttpCatalogFetch),
        })
    }

    #[cfg(test)]
    fn with_fetcher(fetcher: Arc<dyn CatalogFetch>) -> Arc<Self> {
        Arc::new(Self {
            entries: parking_lot::Mutex::new(HashMap::new()),
            fetcher,
        })
    }

    fn sweep(&self, now: Instant) {
        let mut entries = self.entries.lock();
        entries.retain(|_, entry| {
            now.duration_since(entry.state.lock().last_resolve) < ENTRY_IDLE_TTL
        });
        while entries.len() >= MAX_CACHE_ENTRIES {
            let oldest = entries
                .iter()
                .min_by_key(|(_, entry)| entry.state.lock().last_resolve)
                .map(|(account_id, _)| account_id.clone());
            let Some(oldest) = oldest else { break };
            entries.remove(&oldest);
        }
    }

    /// `wait` 是与 feature 共享后剩余的聊天同步预算；后台拉取本身最长 30 秒。
    pub(crate) async fn resolve(
        self: &Arc<Self>,
        account: &Account,
        client: reqwest::Client,
        feature: crate::feature_config::FeatureConfig,
        wait: Duration,
    ) -> Option<ModelCatalog> {
        let now = Instant::now();
        let deadline = now + wait;
        self.sweep(now);
        let identity = CatalogIdentity::new(account);
        let entry = self
            .entries
            .lock()
            .entry(account.account_id.clone())
            .or_insert_with(|| {
                Arc::new(CacheEntry {
                    state: parking_lot::Mutex::new(EntryState::new(identity.clone(), now)),
                })
            })
            .clone();
        let (future, cold, cached) = {
            let mut state = entry.state.lock();
            if state.identity != identity {
                *state = EntryState::new(identity.clone(), now);
            }
            state.last_resolve = now;
            if state.attempted && now < state.next_refresh {
                let cached = state.catalog.clone();
                return cached;
            }
            let cold = !state.attempted;
            let cached = state.catalog.clone();
            let future = state
                .in_flight
                .get_or_insert_with(|| {
                    self.clone()
                        .fetch_entry(entry.clone(), account.clone(), client, feature)
                        .boxed()
                        .shared()
                })
                .clone();
            (future, cold, cached)
        };
        if !cold || wait.is_zero() {
            tokio::spawn(future);
            return cached;
        }
        if tokio::time::timeout_at(deadline, future.clone())
            .await
            .is_err()
        {
            tokio::spawn(future);
        }
        let state = entry.state.lock();
        state.catalog.clone()
    }

    async fn fetch_entry(
        self: Arc<Self>,
        entry: Arc<CacheEntry>,
        account: Account,
        client: reqwest::Client,
        feature: crate::feature_config::FeatureConfig,
    ) {
        let identity = CatalogIdentity::new(&account);
        let result = tokio::time::timeout(
            FETCH_TIMEOUT,
            self.fetcher.fetch(&client, &account, &feature),
        )
        .await
        .map_err(|_| UpstreamError::network("模型目录拉取超过 30 秒".to_string()))
        .and_then(|result| result);
        let mut state = entry.state.lock();
        if state.identity != identity {
            return;
        }
        match result {
            Ok(catalog) => {
                let ttl = if catalog.models.is_empty() {
                    EMPTY_OR_FAILURE_TTL
                } else {
                    SUCCESS_TTL
                };
                state.next_refresh = Instant::now() + ttl;
                state.catalog = Some(catalog);
            }
            Err(error) => {
                tracing::warn!(account = %account.account_id, %error, "模型目录拉取失败，沿用旧快照或静态策略");
                state.next_refresh = Instant::now() + EMPTY_OR_FAILURE_TTL;
            }
        }
        state.attempted = true;
        state.in_flight = None;
    }

    /// 请求日志只读快照；绝不因日志渲染补拉目录。
    pub(crate) fn cached(&self, account: &Account) -> Option<ModelCatalog> {
        let identity = CatalogIdentity::new(account);
        self.entries
            .lock()
            .get(&account.account_id)
            .and_then(|entry| {
                let state = entry.state.lock();
                (state.identity == identity)
                    .then(|| state.catalog.clone())
                    .flatten()
            })
    }
}

pub(crate) fn model_for_request<'a>(
    catalog: Option<&'a ModelCatalog>,
    requested: &str,
) -> Option<&'a crate::models_api::UpstreamModel> {
    let catalog = catalog?;
    let mapped = crate::converter::map_model(requested).unwrap_or_else(|| requested.to_string());
    catalog.models.iter().find(|model| model.model_id == mapped)
}

#[cfg(test)]
mod tests;
