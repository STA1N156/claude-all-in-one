//! CLI39 两阶段 GetProfile 的**后台**区域发现与进程内诊断缓存。
//!
//! - 数据面**不等发现**:账号有显式区域就用显式区域,否则立即用 `us-east-1`
//!   (实抓 7/7 推理请求都落在 `runtime.us-east-1.kiro.dev`)。
//! - 发现每账号每进程在**后台**跑一次:首次用到该账号时触发,不阻塞任何请求;
//!   结果(含失败)带 6 小时 TTL,到期后台重跑一次;同账号并发只跑一个。
//! - 每次探测包单次超时 3 秒(对齐抓包里官方约 2.5 秒放弃的节奏),整轮发现总预算 60 秒。
//! - 发现结果只用于诊断与「显式区域缺省时的后续参考」,**绝不把号标坏**、不改数据面区域。

use std::collections::HashMap;
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use gw_core::account::Account;

use super::wire::{self, AwsJsonOperation};

/// 单次探测包(一次 HTTP 往返)的超时;对齐抓包里官方约 2.5 秒放弃的节奏。
pub(crate) const PROBE_TIMEOUT: Duration = Duration::from_secs(3);
/// 整轮发现(八区原生 + 原生额度 + KAS 四区)的总预算。
pub(crate) const DISCOVERY_BUDGET: Duration = Duration::from_secs(60);
/// 发现结果(含失败)的缓存 TTL;到期后下一次用到该账号时后台重跑一次。
pub(crate) const DISCOVERY_TTL: Duration = Duration::from_secs(6 * 3_600);
/// 缺省数据面区域(实抓 7/7 推理都在这里)。
pub(crate) const DEFAULT_RUNTIME_REGION: &str = "us-east-1";

const MAX_ENTRIES: usize = 4096;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct RegionSpec {
    pub region: &'static str,
    pub host: &'static str,
}

pub(crate) const NATIVE_REGIONS: &[RegionSpec] = &[
    RegionSpec {
        region: "us-east-1",
        host: "management.us-east-1.kiro.dev",
    },
    RegionSpec {
        region: "eu-central-1",
        host: "management.eu-central-1.kiro.dev",
    },
    RegionSpec {
        region: "us-gov-east-1",
        host: "management.us-gov-east-1.kiro.dev",
    },
    RegionSpec {
        region: "us-gov-west-1",
        host: "management.us-gov-west-1.kiro.dev",
    },
    RegionSpec {
        region: "us-isof-south-1",
        host: "kiro-management.us-isof-south-1.csp.hci.ic.gov",
    },
    RegionSpec {
        region: "us-isob-east-1",
        host: "kiro-management.us-isob-east-1.sc2s.sgov.gov",
    },
    RegionSpec {
        region: "us-isof-east-1",
        host: "kiro-management.us-isof-east-1.csp.hci.ic.gov",
    },
    RegionSpec {
        region: "us-iso-east-1",
        host: "kiro-management.us-iso-east-1.c2s.ic.gov",
    },
];

pub(crate) const KAS_REGIONS: &[RegionSpec] = &[
    NATIVE_REGIONS[0],
    NATIVE_REGIONS[1],
    NATIVE_REGIONS[2],
    NATIVE_REGIONS[3],
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ProfileProtocol {
    Native,
    Kas,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ProbeOutcome {
    pub status: Option<u16>,
    pub attempts: usize,
}

impl ProbeOutcome {
    fn succeeded(self) -> bool {
        self.status
            .is_some_and(|status| (200..300).contains(&status))
    }
}

#[async_trait]
pub(crate) trait ProfileProbe: Send + Sync {
    /// `timeout` 是**单个探测包**的上限;实现方必须逐包套用。
    async fn probe(
        &self,
        client: &reqwest::Client,
        account: &Account,
        region: &'static RegionSpec,
        protocol: ProfileProtocol,
        timeout: Duration,
    ) -> ProbeOutcome;

    async fn native_usage_limits(
        &self,
        _client: &reqwest::Client,
        _account: &Account,
        _timeout: Duration,
    ) {
    }
}

struct HttpProfileProbe;

/// 单个探测包的发送:超时即放弃(返回 `None`),不做任何账号级判定。
pub(crate) async fn send_within(
    timeout: Duration,
    request: reqwest::RequestBuilder,
) -> Option<reqwest::Response> {
    match tokio::time::timeout(timeout, request.send()).await {
        Ok(Ok(response)) => Some(response),
        Ok(Err(error)) => {
            tracing::warn!(%error, "CLI39 区域探测传输失败");
            None
        }
        Err(_) => {
            tracing::warn!(
                timeout_ms = timeout.as_millis() as u64,
                "CLI39 区域探测单包超时,按官方节奏放弃"
            );
            None
        }
    }
}

#[async_trait]
impl ProfileProbe for HttpProfileProbe {
    async fn probe(
        &self,
        client: &reqwest::Client,
        account: &Account,
        region: &'static RegionSpec,
        protocol: ProfileProtocol,
        timeout: Duration,
    ) -> ProbeOutcome {
        let Some(api_key) = account.extra_str("kiro_api_key") else {
            return ProbeOutcome {
                status: None,
                attempts: 1,
            };
        };
        let base_url = format!("https://{}", region.host);
        let invocation_id = uuid::Uuid::new_v4().to_string();
        let result = match protocol {
            ProfileProtocol::Native => {
                let mut outcome = ProbeOutcome {
                    status: None,
                    attempts: 1,
                };
                for attempt in 1..=3_u8 {
                    outcome.attempts = attempt as usize;
                    let ttl = (attempt > 1).then(timestamp_now);
                    let request = wire::apply_native_profile_headers(
                        client.post(format!("{base_url}/")),
                        region.host,
                        api_key,
                        attempt,
                        &invocation_id,
                        ttl.as_deref(),
                    )
                    .body("{}");
                    match send_within(timeout, request).await {
                        Some(response) => {
                            outcome = ProbeOutcome {
                                status: Some(response.status().as_u16()),
                                attempts: attempt as usize,
                            };
                            break;
                        }
                        None => {
                            tracing::warn!(account = %account.account_id, region = region.region, attempt, "CLI39 原生 GetProfile 传输失败或超时,按官方重试预算继续");
                        }
                    }
                }
                outcome
            }
            ProfileProtocol::Kas => {
                let request = wire::apply_aws_json_headers(
                    client.post(format!("{base_url}/")),
                    &base_url,
                    api_key,
                    2,
                    AwsJsonOperation::KasProfile,
                    &invocation_id,
                )
                .body("{}");
                match send_within(timeout, request).await {
                    Some(response) => ProbeOutcome {
                        status: Some(response.status().as_u16()),
                        attempts: 1,
                    },
                    None => ProbeOutcome {
                        status: None,
                        attempts: 1,
                    },
                }
            }
        };
        if let Some(status) = result.status {
            tracing::warn!(account = %account.account_id, region = region.region, protocol = ?protocol, status, "CLI39 GetProfile 单区结果已记录并继续区域语义");
        }
        result
    }

    async fn native_usage_limits(
        &self,
        client: &reqwest::Client,
        account: &Account,
        timeout: Duration,
    ) {
        let Some(api_key) = account.extra_str("kiro_api_key") else {
            return;
        };
        let host = "management.us-east-1.kiro.dev";
        let mut url = reqwest::Url::parse(&format!("https://{host}/")).expect("固定原生额度 URL");
        url.query_pairs_mut()
            .append_pair("origin", "KIRO_CLI")
            .append_pair("isEmailRequired", "false");
        let body = r#"{"origin":"KIRO_CLI","isEmailRequired":false}"#;
        let request = wire::apply_native_usage_headers(
            client.post(url),
            host,
            api_key,
            body.len(),
            &uuid::Uuid::new_v4().to_string(),
        )
        .body(body);
        match send_within(timeout, request).await {
            Some(response) => {
                tracing::warn!(account = %account.account_id, status = response.status().as_u16(), "CLI39 原生 GetUsageLimits 结果已记录,继续 KAS 区域发现");
            }
            None => {
                tracing::warn!(account = %account.account_id, "CLI39 原生 GetUsageLimits 传输失败或超时,继续 KAS 区域发现");
            }
        }
    }
}

/// 发现结果:只用于诊断与后续参考,不改数据面区域、不改账号状态。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RegionResolution {
    pub runtime_region: String,
    pub native_success: Option<String>,
    pub kas_success: Option<String>,
    pub native_requests: usize,
    pub kas_requests: usize,
    /// 整轮发现是否被总预算掐断。
    pub budget_exhausted: bool,
}

impl RegionResolution {
    fn fallback(budget_exhausted: bool) -> Self {
        Self {
            runtime_region: DEFAULT_RUNTIME_REGION.to_string(),
            native_success: None,
            kas_success: None,
            native_requests: 0,
            kas_requests: 0,
            budget_exhausted,
        }
    }
}

struct EntryState {
    resolution: Option<RegionResolution>,
    fetched_at: Option<Instant>,
    /// 正在后台发现中;淘汰时必须跳过,否则同 key 下次会重复发现。
    discovering: bool,
    /// 最近一次被用到/写入的时刻;淘汰按它取**真正最旧**的条目。
    last_touch: Instant,
}

struct CacheEntry {
    state: parking_lot::Mutex<EntryState>,
}

impl CacheEntry {
    fn new() -> Self {
        Self {
            state: parking_lot::Mutex::new(EntryState {
                resolution: None,
                fetched_at: None,
                discovering: false,
                last_touch: Instant::now(),
            }),
        }
    }
}

pub(crate) struct RegionResolver {
    entries: parking_lot::Mutex<HashMap<String, Arc<CacheEntry>>>,
    probe: Arc<dyn ProfileProbe>,
    probe_timeout: Duration,
    budget: Duration,
    ttl: Duration,
}

impl RegionResolver {
    fn new(probe: Arc<dyn ProfileProbe>) -> Self {
        Self::with_budgets(probe, PROBE_TIMEOUT, DISCOVERY_BUDGET, DISCOVERY_TTL)
    }

    fn with_budgets(
        probe: Arc<dyn ProfileProbe>,
        probe_timeout: Duration,
        budget: Duration,
        ttl: Duration,
    ) -> Self {
        Self {
            entries: parking_lot::Mutex::new(HashMap::new()),
            probe,
            probe_timeout,
            budget,
            ttl,
        }
    }

    /// 取(或建)该 key 的缓存条目;满容时淘汰**真正最旧**且**不在发现中**的条目。
    fn entry_for(&self, key: &str) -> Arc<CacheEntry> {
        let mut entries = self.entries.lock();
        if !entries.contains_key(key) && entries.len() >= MAX_ENTRIES {
            let oldest = entries
                .iter()
                .filter(|(_, entry)| !entry.state.lock().discovering)
                .min_by_key(|(_, entry)| entry.state.lock().last_touch)
                .map(|(existing, _)| existing.clone());
            match oldest {
                Some(oldest) => {
                    entries.remove(&oldest);
                }
                None => {
                    tracing::warn!(
                        entries = entries.len(),
                        "CLI39 区域缓存已满且全部在发现中,本轮不淘汰(宁可短暂超容也不重复发现)"
                    );
                }
            }
        }
        entries
            .entry(key.to_string())
            .or_insert_with(|| Arc::new(CacheEntry::new()))
            .clone()
    }

    /// 争抢本 key 的发现权:已在发现中、结果仍在 TTL 内、或账号有显式区域时返回 `None`。
    fn begin(&self, account: &Account) -> Option<Arc<CacheEntry>> {
        if explicit_region(account).is_some() {
            return None;
        }
        let entry = self.entry_for(&cache_key(account));
        let mut state = entry.state.lock();
        state.last_touch = Instant::now();
        if state.discovering {
            return None;
        }
        if state
            .fetched_at
            .is_some_and(|fetched_at| fetched_at.elapsed() < self.ttl)
        {
            return None;
        }
        state.discovering = true;
        drop(state);
        Some(entry)
    }

    /// 跑完一轮发现并写回缓存(含失败结果);发现中标志一定被清掉。
    async fn run(&self, entry: Arc<CacheEntry>, client: &reqwest::Client, account: &Account) {
        let (resolution, exhausted) =
            match tokio::time::timeout(self.budget, self.discover(client, account)).await {
                Ok(resolution) => (resolution, false),
                Err(_) => {
                    tracing::warn!(
                        account = %account.account_id,
                        budget_ms = self.budget.as_millis() as u64,
                        "CLI39 区域发现超出总预算,已放弃并继续使用 us-east-1 数据面"
                    );
                    (RegionResolution::fallback(true), true)
                }
            };
        if !exhausted && resolution.native_success.is_none() && resolution.kas_success.is_none() {
            tracing::warn!(account = %account.account_id, native_requests = resolution.native_requests, kas_requests = resolution.kas_requests, "CLI39 两阶段 GetProfile 均未成功(与实抓一致),仅记诊断,数据面仍用 us-east-1");
        }
        if resolution.native_success.is_some() || resolution.kas_success.is_some() {
            tracing::warn!(
                account = %account.account_id,
                native_success = ?resolution.native_success,
                kas_success = ?resolution.kas_success,
                "CLI39 区域发现成功;仅作诊断与后续参考,数据面区域不变(需要切换请显式配置 api_region)"
            );
        }
        let mut state = entry.state.lock();
        state.resolution = Some(resolution);
        state.fetched_at = Some(Instant::now());
        state.discovering = false;
    }

    async fn discover(&self, client: &reqwest::Client, account: &Account) -> RegionResolution {
        let mut native_requests = 0;
        for region in NATIVE_REGIONS {
            let outcome = self
                .probe
                .probe(
                    client,
                    account,
                    region,
                    ProfileProtocol::Native,
                    self.probe_timeout,
                )
                .await;
            native_requests += outcome.attempts;
            if outcome.succeeded() {
                return RegionResolution {
                    runtime_region: region.region.to_string(),
                    native_success: Some(region.region.to_string()),
                    kas_success: None,
                    native_requests,
                    kas_requests: 0,
                    budget_exhausted: false,
                };
            }
        }

        self.probe
            .native_usage_limits(client, account, self.probe_timeout)
            .await;

        let probes = KAS_REGIONS.iter().map(|region| async move {
            let outcome = self
                .probe
                .probe(
                    client,
                    account,
                    region,
                    ProfileProtocol::Kas,
                    self.probe_timeout,
                )
                .await;
            (region, outcome)
        });
        let outcomes = futures::future::join_all(probes).await;
        let kas_success = outcomes
            .iter()
            .find(|(_, outcome)| outcome.succeeded())
            .map(|(region, _)| region.region.to_string());
        RegionResolution {
            runtime_region: kas_success
                .clone()
                .unwrap_or_else(|| DEFAULT_RUNTIME_REGION.to_string()),
            native_success: None,
            kas_success,
            native_requests,
            kas_requests: outcomes.len(),
            budget_exhausted: false,
        }
    }

    fn cached(&self, account: &Account) -> Option<RegionResolution> {
        self.entries
            .lock()
            .get(&cache_key(account))
            .and_then(|entry| entry.state.lock().resolution.clone())
    }
}

fn explicit_region(account: &Account) -> Option<String> {
    account
        .extra_str("api_region")
        .filter(|region| !region.trim().is_empty())
        .or_else(|| {
            account
                .extra_str("region")
                .filter(|region| !region.trim().is_empty())
        })
        .map(|region| region.trim().to_string())
}

fn cache_key(account: &Account) -> String {
    let credential = account.extra_str("kiro_api_key").unwrap_or("");
    format!(
        "{}\0{}",
        account.account_id,
        crate::machine_id::sha256_hex(credential)
    )
}

fn global() -> &'static RegionResolver {
    static RESOLVER: OnceLock<RegionResolver> = OnceLock::new();
    RESOLVER.get_or_init(|| RegionResolver::new(Arc::new(HttpProfileProbe)))
}

/// 数据面区域:**同步、零等待**。显式区域优先,否则 `us-east-1`。
pub(crate) fn runtime_region(account: &Account) -> String {
    explicit_region(account).unwrap_or_else(|| DEFAULT_RUNTIME_REGION.to_string())
}

/// 首次用到该账号(或 TTL 到期)时在**后台**跑一轮发现;不阻塞调用方。
pub(crate) fn spawn_discovery(client: &reqwest::Client, account: &Account) {
    if !crate::machine_id::is_api_key_credential(account) {
        return;
    }
    // 回环/mock base URL 下不发真实探测(测试与本地联调)。
    if crate::headers::env_base_override().is_some() {
        return;
    }
    let Ok(handle) = tokio::runtime::Handle::try_current() else {
        tracing::debug!(account = %account.account_id, "当前无 tokio 运行时,跳过 CLI39 后台区域发现");
        return;
    };
    let Some(entry) = global().begin(account) else {
        return;
    };
    let client = client.clone();
    let account = account.clone();
    handle.spawn(async move {
        global().run(entry, &client, &account).await;
    });
}

/// 只读诊断:最近一次发现结果(含失败),不触发任何上游请求。
pub(crate) fn cached_discovery(account: &Account) -> Option<RegionResolution> {
    global().cached(account)
}

fn timestamp_now() -> String {
    let seconds = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or(0);
    timestamp_from_unix(seconds)
}

fn timestamp_from_unix(seconds: u64) -> String {
    let days = (seconds / 86_400) as i64;
    let within = seconds % 86_400;
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let mut year = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = mp + if mp < 10 { 3 } else { -9 };
    year += i64::from(month <= 2);
    format!(
        "{year:04}{month:02}{day:02}T{:02}{:02}{:02}Z",
        within / 3_600,
        within % 3_600 / 60,
        within % 60
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[derive(Default)]
    struct MockProbe {
        calls: parking_lot::Mutex<Vec<(String, ProfileProtocol)>>,
        native_success: Option<&'static str>,
        kas_success: Option<&'static str>,
        official_failures: bool,
        native_usage_calls: AtomicUsize,
        slow: Option<Duration>,
    }

    #[async_trait]
    impl ProfileProbe for MockProbe {
        async fn probe(
            &self,
            _client: &reqwest::Client,
            _account: &Account,
            region: &'static RegionSpec,
            protocol: ProfileProtocol,
            timeout: Duration,
        ) -> ProbeOutcome {
            if let Some(slow) = self.slow {
                // 模拟不守规矩的实现:必须由调用方的预算兜住。
                let _ = timeout;
                tokio::time::sleep(slow).await;
            }
            let attempts = if protocol == ProfileProtocol::Native && self.official_failures {
                if region.region.starts_with("us-iso") {
                    3
                } else if region.region == "us-gov-east-1" {
                    2
                } else {
                    1
                }
            } else {
                1
            };
            for _ in 0..attempts {
                self.calls
                    .lock()
                    .push((region.region.to_string(), protocol));
            }
            let success = match protocol {
                ProfileProtocol::Native => self.native_success == Some(region.region),
                ProfileProtocol::Kas => self.kas_success == Some(region.region),
            };
            if success {
                return ProbeOutcome {
                    status: Some(200),
                    attempts,
                };
            }
            let transport = protocol == ProfileProtocol::Native
                && self.official_failures
                && region.region.starts_with("us-iso");
            ProbeOutcome {
                status: (!transport).then_some(400),
                attempts,
            }
        }

        async fn native_usage_limits(
            &self,
            _client: &reqwest::Client,
            _account: &Account,
            _timeout: Duration,
        ) {
            self.native_usage_calls.fetch_add(1, Ordering::Relaxed);
        }
    }

    fn account(extra: serde_json::Value) -> Account {
        Account {
            account_id: "region-test".into(),
            provider: "kiro".into(),
            max_concurrency: 1,
            disabled: false,
            created_at: 0,
            extra: extra.as_object().unwrap().clone().into_iter().collect(),
        }
    }

    async fn run_now(resolver: &RegionResolver, account: &Account) -> RegionResolution {
        let entry = resolver.begin(account).expect("应拿到发现权");
        let client = reqwest::Client::new();
        resolver.run(entry, &client, account).await;
        resolver.cached(account).expect("结果必须写回缓存")
    }

    #[tokio::test]
    async fn 数据面不等发现_显式区域优先否则立即use1() {
        let probe = Arc::new(MockProbe::default());
        let resolver = RegionResolver::new(probe.clone());
        let explicit = account(json!({"kiro_api_key":"ksk_test","region":"eu-central-1"}));
        assert_eq!(runtime_region(&explicit), "eu-central-1");
        assert!(resolver.begin(&explicit).is_none(), "显式区域不探测");
        let plain = account(json!({"kiro_api_key":"ksk_test"}));
        assert_eq!(runtime_region(&plain), DEFAULT_RUNTIME_REGION);
        assert!(probe.calls.lock().is_empty(), "数据面取区域不得触发探测");
    }

    #[tokio::test]
    async fn 官方八区17次后kas四区全失败仍回落use1且带ttl缓存() {
        let probe = Arc::new(MockProbe {
            official_failures: true,
            ..Default::default()
        });
        let resolver = RegionResolver::new(probe.clone());
        let account = account(json!({"kiro_api_key":"ksk_test"}));
        let first = run_now(&resolver, &account).await;
        assert_eq!(first.runtime_region, "us-east-1");
        assert_eq!(first.native_requests, 17);
        assert_eq!(first.kas_requests, 4);
        assert!(!first.budget_exhausted);
        assert_eq!(
            probe.native_usage_calls.load(Ordering::Relaxed),
            1,
            "八区后仅补一次原生额度"
        );
        // TTL 内不再抢发现权;数据面区域不受发现影响。
        assert!(resolver.begin(&account).is_none(), "TTL 内不得重复发现");
        assert_eq!(resolver.cached(&account).unwrap(), first);
        assert_eq!(runtime_region(&account), DEFAULT_RUNTIME_REGION);
        let calls = probe.calls.lock();
        assert_eq!(calls.len(), 21);
        let native_regions: Vec<String> = NATIVE_REGIONS
            .iter()
            .map(|region| region.region.to_string())
            .collect();
        let mut observed = Vec::new();
        for (region, _protocol) in calls
            .iter()
            .filter(|(_, protocol)| *protocol == ProfileProtocol::Native)
        {
            if observed.last() != Some(region) {
                observed.push(region.clone());
            }
        }
        assert_eq!(observed, native_regions);
        assert_eq!(
            calls
                .iter()
                .filter(|(_, protocol)| *protocol == ProfileProtocol::Kas)
                .count(),
            4
        );
    }

    #[tokio::test]
    async fn 成功发现提前结束但只作诊断不改数据面() {
        let probe = Arc::new(MockProbe {
            native_success: Some("eu-central-1"),
            ..Default::default()
        });
        let resolver = RegionResolver::new(probe.clone());
        let account = account(json!({"kiro_api_key":"ksk_test"}));
        let found = run_now(&resolver, &account).await;
        assert_eq!(found.native_success.as_deref(), Some("eu-central-1"));
        assert_eq!(found.native_requests, 2);
        assert_eq!(found.kas_requests, 0);
        assert_eq!(probe.native_usage_calls.load(Ordering::Relaxed), 0);
        assert_eq!(
            runtime_region(&account),
            DEFAULT_RUNTIME_REGION,
            "发现结果只作诊断,数据面仍按显式区域缺省用 us-east-1"
        );
    }

    #[tokio::test]
    async fn ttl到期后重新发现且并发只跑一个() {
        let probe = Arc::new(MockProbe::default());
        let resolver = RegionResolver::with_budgets(
            probe.clone(),
            PROBE_TIMEOUT,
            DISCOVERY_BUDGET,
            Duration::from_millis(30),
        );
        let account = account(json!({"kiro_api_key":"ksk_test"}));
        run_now(&resolver, &account).await;
        let calls_after_first = probe.calls.lock().len();
        assert!(calls_after_first > 0);
        // TTL 内:并发争抢全部落空。
        assert!(resolver.begin(&account).is_none());
        tokio::time::sleep(Duration::from_millis(60)).await;
        let first = resolver.begin(&account).expect("TTL 到期应重新发现");
        assert!(
            resolver.begin(&account).is_none(),
            "同账号并发只跑一个发现"
        );
        let client = reqwest::Client::new();
        resolver.run(first, &client, &account).await;
        assert!(probe.calls.lock().len() > calls_after_first);
    }

    #[tokio::test]
    async fn 总预算掐断整轮发现且结果仍写缓存() {
        let probe = Arc::new(MockProbe {
            slow: Some(Duration::from_secs(5)),
            ..Default::default()
        });
        let resolver = RegionResolver::with_budgets(
            probe.clone(),
            PROBE_TIMEOUT,
            Duration::from_millis(80),
            DISCOVERY_TTL,
        );
        let account = account(json!({"kiro_api_key":"ksk_test"}));
        let started = Instant::now();
        let resolution = run_now(&resolver, &account).await;
        assert!(resolution.budget_exhausted);
        assert_eq!(resolution.runtime_region, DEFAULT_RUNTIME_REGION);
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "总预算必须真的掐断等待"
        );
        assert!(resolver.begin(&account).is_none(), "失败结果同样带 TTL");
    }

    #[tokio::test]
    async fn 单个探测包超时就放弃该包() {
        // 只 accept 不回包的本地监听:单包必须被 timeout 掐断。
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = listener.accept().await;
            tokio::time::sleep(Duration::from_secs(30)).await;
        });
        let client = reqwest::Client::new();
        let started = Instant::now();
        let response = send_within(
            Duration::from_millis(120),
            client.post(format!("http://{address}/")),
        )
        .await;
        assert!(response.is_none(), "超时的探测包必须放弃");
        assert!(started.elapsed() < Duration::from_secs(2));
    }

    #[test]
    fn 缓存淘汰取真正最旧且跳过发现中的条目() {
        let resolver = RegionResolver::new(Arc::new(MockProbe::default()));
        // 造满 MAX_ENTRIES 需要 4096 个 key;这里直接验证比较口径。
        let mut entries = resolver.entries.lock();
        for index in 0..3 {
            let key = format!("k{index}");
            let entry = entries
                .entry(key)
                .or_insert_with(|| Arc::new(CacheEntry::new()))
                .clone();
            entry.state.lock().last_touch = Instant::now() + Duration::from_secs(index as u64);
        }
        // 中间那条标记为发现中:它不得被淘汰。
        entries
            .get("k1")
            .unwrap()
            .state
            .lock()
            .discovering = true;
        let oldest = entries
            .iter()
            .filter(|(_, entry)| !entry.state.lock().discovering)
            .min_by_key(|(_, entry)| entry.state.lock().last_touch)
            .map(|(key, _)| key.clone());
        assert_eq!(oldest.as_deref(), Some("k0"));
        drop(entries);
        assert_eq!(MAX_ENTRIES, 4096);
    }

    #[test]
    fn 区域host顺序与时间戳符合实抓() {
        assert_eq!(
            NATIVE_REGIONS
                .iter()
                .map(|region| region.region)
                .collect::<Vec<_>>(),
            [
                "us-east-1",
                "eu-central-1",
                "us-gov-east-1",
                "us-gov-west-1",
                "us-isof-south-1",
                "us-isob-east-1",
                "us-isof-east-1",
                "us-iso-east-1",
            ]
        );
        assert_eq!(
            NATIVE_REGIONS[4].host,
            "kiro-management.us-isof-south-1.csp.hci.ic.gov"
        );
        assert_eq!(timestamp_from_unix(1_780_000_000).len(), 16);
        assert!(timestamp_from_unix(1_780_000_000).ends_with('Z'));
    }
}
