//! worker 进程启动:读配置、构造 provider、装载账号与成员边、起设置轮询与后台任务、挂路由。

use super::*;

/// 排空结束后等 usage/请求日志等异步落库收尾的上限(与刷新任务分开计)。
const SHUTDOWN_PENDING_WRITES_WAIT: std::time::Duration = std::time::Duration::from_secs(5);
/// 排空结束后等在途刷新任务的上限:刷新任务总时长有硬上限,按它等就一定等得到
/// (多留 5 秒给落库)。容器 `stop_grace_period` 要大于「排空 + 本等待 + 兜底落库」。
const SHUTDOWN_REFRESH_WAIT: std::time::Duration = std::time::Duration::from_secs(
    refresh_flight::REFRESH_TASK_HARD_TIMEOUT.as_secs() + 5,
);

/// SQLite 持久化 DPoP nonce 回调（Phase 3.3），供 `GooglePlanProvider::NonceCache` 跨重启保存 nonce。
struct SqliteNoncePersistence {
    store: Arc<SqliteStore>,
}

impl gw_google_plan::auth::NoncePersistence for SqliteNoncePersistence {
    fn upsert(&self, account_id: &str, key_fp: &str, nonce: &str) {
        if let Err(e) = self.store.upsert_dpop_nonce(account_id, key_fp, nonce) {
            tracing::warn!(account = %account_id, "google-plan dpop_nonce 持久化写入失败: {e}");
        }
    }

    fn delete(&self, account_id: &str, key_fp: &str) {
        if let Err(e) = self.store.delete_dpop_nonce(account_id, Some(key_fp)) {
            tracing::warn!(account = %account_id, "google-plan dpop_nonce 持久化删除失败: {e}");
        }
    }
}

/// 为 `google-plan`（独立 worker 与 AGY 嵌入式 3P）注入 SQLite 持久化思考签名根密钥（`sig_secret`），
/// 确保 worker 重启后仍能解包既有会话的 `Eg_1` AEAD 思考签名、保住上游前缀缓存。
/// 绝不在日志或错误消息中输出密钥明文。
pub(super) fn inject_google_plan_sig_secret(
    cfg: &mut serde_json::Value,
    store: Option<&Arc<SqliteStore>>,
) -> anyhow::Result<()> {
    let Some(store) = store else {
        return Ok(());
    };
    let secret = store.get_or_init_google_plan_sig_secret().map_err(|e| {
        tracing::error!("加载或初始化持久化 google_plan_sig_secret 失败: {e}");
        e
    })?;
    if !cfg.is_object() {
        *cfg = serde_json::json!({});
    }
    if let Some(map) = cfg.as_object_mut() {
        map.insert("sig_secret".into(), serde_json::Value::String(secret));
    }
    Ok(())
}

/// 启动时把 SQLite `dpop_nonces` 水合进 `GooglePlanProvider` 并挂载实时写回钩子。
pub(super) fn wire_google_plan_nonce_persistence(
    gp: &gw_google_plan::GooglePlanProvider,
    store: Option<&Arc<SqliteStore>>,
) {
    let Some(store) = store else {
        return;
    };
    match store.load_dpop_nonces() {
        Ok(rows) => {
            let count = rows.len();
            gp.import_dpop_nonce_rows(rows);
            if count > 0 {
                tracing::info!(nonces = count, "google-plan DPoP nonce 已从 SQLite 水合");
            }
        }
        Err(e) => {
            tracing::warn!("启动加载 google-plan dpop_nonce 失败(按空缓存启动): {e}");
        }
    }
    gp.set_nonce_persistence(Arc::new(SqliteNoncePersistence {
        store: store.clone(),
    }));
}

/// AGY worker 嵌入式 3P (`google-plan`) 的按需懒构造器：
/// - 仅在 `agy_third_party_enabled == true` 且存在已绑定 3P 账号（或首次 OAuth 换码）时才执行实际构造；
/// - 任意构造步骤失败只返回 `Err` 供调用方记录并降级关闭 3P，绝不阻断 `worker-agy` 启动或运行。
pub(super) struct EmbeddedThirdPartyBuilder {
    build_lock: parking_lot::Mutex<()>,
    instance: u32,
    group: String,
    egress: gw_core::config::EgressConfig,
    egress_desc: String,
    upstream_timeout_secs: u64,
    base_provider_cfg: serde_json::Value,
    db_path: std::path::PathBuf,
    control_routes_enabled: bool,
    max_body_bytes: usize,
    shared_lane_limits: Option<Arc<scheduler::SharedLaneLimits>>,
    shared_group_views: Arc<parking_lot::RwLock<std::collections::HashMap<String, scheduler::GroupView>>>,
    shared_tp_policy: Arc<parking_lot::RwLock<ThirdPartyPolicy>>,
    shared_pending_writes: Arc<PendingWrites>,
    usage_sink: Option<Arc<dyn gw_core::store::UsageSink>>,
    store: Option<Arc<SqliteStore>>,
    effective_system: parking_lot::RwLock<SystemConfig>,
    last_hot_settings: parking_lot::RwLock<Option<serde_json::Value>>,
}

impl EmbeddedThirdPartyBuilder {
    #[cfg(test)]
    #[allow(clippy::too_many_arguments)]
    pub(super) fn new_for_test(
        instance: u32,
        group: String,
        base_provider_cfg: serde_json::Value,
        db_path: std::path::PathBuf,
        shared_group_views: Arc<
            parking_lot::RwLock<std::collections::HashMap<String, scheduler::GroupView>>,
        >,
        shared_tp_policy: Arc<parking_lot::RwLock<ThirdPartyPolicy>>,
        shared_pending_writes: Arc<PendingWrites>,
        store: Option<Arc<SqliteStore>>,
    ) -> Self {
        Self {
            build_lock: parking_lot::Mutex::new(()),
            instance,
            group,
            egress: gw_core::config::EgressConfig::Direct,
            egress_desc: "direct".into(),
            upstream_timeout_secs: 60,
            base_provider_cfg,
            db_path,
            control_routes_enabled: true,
            max_body_bytes: 1024 * 1024,
            shared_lane_limits: Some(Arc::new(scheduler::SharedLaneLimits::default())),
            shared_group_views,
            shared_tp_policy,
            shared_pending_writes,
            usage_sink: None,
            store,
            effective_system: parking_lot::RwLock::new(SystemConfig::default()),
            last_hot_settings: parking_lot::RwLock::new(None),
        }
    }

    pub(super) fn lock_build(&self) -> parking_lot::MutexGuard<'_, ()> {
        self.build_lock.lock()
    }

    pub(super) fn update_settings(
        &self,
        eff: &SystemConfig,
        hot_settings_val: Option<serde_json::Value>,
    ) {
        *self.effective_system.write() = eff.clone();
        if hot_settings_val.is_some() {
            *self.last_hot_settings.write() = hot_settings_val;
        }
    }

    pub(super) fn try_build(&self, host_accounts: &[Arc<Account>]) -> anyhow::Result<Arc<WorkerState>> {
        let effective_system = self.effective_system.read().clone();
        let tp_client = egress::build_strict_client(&self.egress, self.upstream_timeout_secs)?;
        let mut tp_cfg = self.base_provider_cfg.clone();
        egress::inject_worker_egress(&mut tp_cfg, &self.egress);
        inject_google_plan_sig_secret(&mut tp_cfg, self.store.as_ref())?;
        let tp_gp = gw_google_plan::GooglePlanProvider::from_config_concrete(
            &tp_cfg,
            tp_client.clone(),
        )?;
        wire_google_plan_nonce_persistence(tp_gp.as_ref(), self.store.as_ref());
        let tp_provider: Arc<dyn Provider> = tp_gp;
        if let Some(sv) = self.last_hot_settings.read().as_ref() {
            if let Err(e) = tp_provider.apply_hot_settings(sv) {
                tracing::error!("嵌入式 3P provider 级设置启动初载未应用: {e}");
            }
        }
        let tp_accounts = project_valid_google_plan_accounts(host_accounts, tp_provider.as_ref());
        let tp_count = tp_accounts.len();
        let mut tp_scheduler = AccountScheduler::new_with_lifecycles(
            tp_accounts,
            &effective_system.scheduler,
            &std::collections::HashMap::new(),
            false,
        )
        .with_google_plan_config(&effective_system.google_plan)
        .with_quota_window_state(
            self.db_path
                .with_file_name(format!("quota-window-{}-gplan.json", self.instance)),
        );
        if let Some(shared) = &self.shared_lane_limits {
            tp_scheduler = tp_scheduler.with_shared_limits(shared.clone());
        }
        let tp_breaker = self
            .store
            .clone()
            .map(|s| {
                super::pool_breaker::Runtime::new_scoped(
                    s,
                    std::sync::Arc::new(std::sync::Mutex::new(
                        super::pool_breaker::Breaker::default(),
                    )),
                    super::pool_breaker::Scope::GooglePlan,
                )
                .map(Arc::new)
            })
            .transpose()?;
        if let Some(runtime) = &tp_breaker {
            if let Ok(handle) = tokio::runtime::Handle::try_current() {
                let weak_rt = Arc::downgrade(runtime);
                handle.spawn(async move {
                    let mut tick = tokio::time::interval(std::time::Duration::from_millis(250));
                    loop {
                        tick.tick().await;
                        let Some(rt) = weak_rt.upgrade() else {
                            break;
                        };
                        rt.sync();
                    }
                });
            }
        }
        let policy = *self.shared_tp_policy.read();
        tracing::info!(
            instance = self.instance,
            group = %self.group,
            third_party_accounts = tp_count,
            enabled = policy.enabled,
            priority = policy.priority.as_str(),
            "AGY 嵌入式 3P (google-plan) 通道已按需就绪"
        );
        Ok(Arc::new(WorkerState {
            breaker: tp_breaker,
            group_views: self.shared_group_views.clone(),
            instance: self.instance,
            egress_desc: self.egress_desc.clone(),
            group: self.group.clone(),
            provider: tp_provider,
            third_party: ThirdPartySlot::none(),
            extra_write_prefix: Some(gw_core::account::GOOGLE_PLAN_EXTRA_PREFIX),
            third_party_policy: self.shared_tp_policy.clone(),
            control_routes_enabled: self.control_routes_enabled,
            max_body_bytes: self.max_body_bytes,
            scheduler: tp_scheduler,
            refresh_locks: parking_lot::Mutex::new(std::collections::HashMap::new()),
            rejection_refresh_at: parking_lot::Mutex::new(std::collections::HashMap::new()),
            usage_sink: self.usage_sink.clone(),
            pending_writes: self.shared_pending_writes.clone(),
            refresh_flights: Arc::new(refresh_flight::RefreshFlights::new()),
            store: self.store.clone(),
            quota_cache: parking_lot::Mutex::new(std::collections::HashMap::new()),
            quota_inflight: parking_lot::Mutex::new(std::collections::HashSet::new()),
            quota_sem: Arc::new(tokio::sync::Semaphore::new(QUOTA_MAX_CONCURRENCY)),
            sync_lock: tokio::sync::Mutex::new(()),
            settings_sync: parking_lot::RwLock::new(SettingsSync::default()),
            _client: tp_client,
        }))
    }
}

pub async fn run(
    instance: u32,
    instances_path: &Path,
    accounts_path: &Path,
    system_path: &Path,
    db_path: &Path,
) -> anyhow::Result<()> {
    let instances: InstancesConfig = load_yaml(instances_path)?;
    instances.validate()?; // 拓扑约束:同组多 worker 等违规直接拒绝启动。
    // accounts.yaml 自切片④起为可选:首启播种用,导入后 DB 是账号事实源。
    let accounts_cfg: Option<AccountsConfig> = match load_yaml::<AccountsConfig>(accounts_path) {
        Ok(c) => Some(c),
        Err(e) => {
            tracing::info!("accounts.yaml 不可用(账号将只来自 DB): {e}");
            None
        }
    };
    // system.yaml **缺失**是合法形态(全用默认值);但**存在却解析不了**必须当场拒绝启动。
    //
    // 原先一律 `unwrap_or_default()`:各配置段都带 `deny_unknown_fields`,所以一个拼错的字段名
    // 会让**整个** SystemConfig 静默换成默认值 —— 上游超时、调度参数、缓存计费、图像压缩、
    // 实验开关一起被重置,而线上只表现为"行为莫名其妙变了",日志里连一行指向配置的线索都没有。
    // 对抗审查 Skeptic#1 指出这条,新增 thinking 段又给它添了一个新触发点。
    let system: SystemConfig = if system_path.exists() {
        load_yaml(system_path).map_err(|e| {
            anyhow::anyhow!(
                "{} 解析失败,拒绝以默认配置启动(默认值会静默重置超时/调度/缓存/实验开关): {e}",
                system_path.display()
            )
        })?
    } else {
        tracing::info!("{} 不存在,SystemConfig 全用默认值", system_path.display());
        SystemConfig::default()
    };

    let wcfg = instances
        .worker(instance)
        .ok_or_else(|| anyhow::anyhow!("instances.yaml 中无 instance={instance}"))?
        .clone();

    // 拒答证据目录(控制面库同级 refusal-evidence/,见 gates::refusal_evidence)。
    super::gates::refusal_evidence::init(db_path);

    // 控制面库:账号事实源 + usage 落库(与 router 共享同一 SQLite,WAL 多进程并发)。
    // 打不开则降级:账号退回 yaml 启动快照、usage 仅记日志不入库。
    let store: Option<Arc<SqliteStore>> = match SqliteStore::open(db_path) {
        Ok(s) => Some(Arc::new(s)),
        Err(e) => {
            tracing::warn!("控制面库打开失败(账号回退 yaml,usage 不落库): {e}");
            None
        }
    };

    let prompt_cache_path = db_path
        .parent()
        .unwrap_or_else(|| Path::new("data"))
        .join("prompt-cache.bin");
    gw_kiro::prompt_cache::configure_persistence(prompt_cache_path);

    // DB 设置 overlay:叠在 system.yaml 基线上得"有效配置"(热调首启即生效)。
    // 必须在 YAML 账号播种/降级加载之前算好，使省略 `max_concurrency` 的 Codex YAML 账号
    // 能按「YAML + DB overlay」有效默认并发度落库/入池，而不是退回通用默认值 2。
    let mut effective_system = system.clone();
    // 启动期这次解析的结果要**带到 /health 上**,不能只进日志:退回 YAML 基线是会打出
    // 全量 503 的状态,而它原本的唯一痕迹是一行启动日志 —— 事后没人翻得到。
    let mut initial_settings_error = String::new();
    let mut initial_settings_unknown: Vec<String> = Vec::new();
    // 只读**一次**设置:读取结果同时决定 overlay 与「拒答证据能否清理」(两次读之间可能
    // 一成一败,Kimi 第三轮审查)。Ok(None) = 库里没有 overlay,也算读取成功。
    let settings_read = store.as_ref().map(|s| s.get_settings());
    let settings_read_ok = matches!(settings_read, Some(Ok(_)));
    let mut refusal_cfg_applied = false;
    let initial_default_proxy: Option<String> = match settings_read.and_then(|r| r.ok().flatten()) {
        Some(json) => match serde_json::from_str::<gw_core::config::SystemSettings>(&json) {
            Ok(s) => {
                if !s.unknown.is_empty() {
                    // 启动期没有"上一轮配置"可保持,只能忽略这几个字段继续起。
                    // 但必须喊出来:它意味着本镜像比写库的那个旧。
                    initial_settings_unknown = s.unknown_keys().into_iter().map(String::from).collect();
                    tracing::warn!(
                        keys = ?s.unknown_keys(),
                        "settings overlay 含本版本不认识的字段,已忽略这几个、其余照常生效\
                         (通常说明本进程镜像偏旧)"
                    );
                }
                s.apply_to(&mut effective_system);
                s.default_proxy.clone()
            }
            Err(e) => {
                // ⚠️ 这条是**启动期**的回落,刻意不 fail-closed:否则一次 admin 误操作
                // 就能让整套栈起不来。但级别从 warn 提到 error —— 此时全部调度参数
                // (含 429 冷却)都退回 YAML 基线,是会打出全量 503 的状态。
                initial_settings_error = format!("启动期 overlay 解析失败,已退回 YAML 基线: {e}");
                tracing::error!("settings overlay 解析失败,本次启动退回 YAML 基线(调度参数全部失去热值): {e}");
                None
            }
        },
        None => None,
    };
    let codex_default_mc = effective_system.scheduler.codex_default_max_concurrency.max(1);

    // 首启播种:yaml → DB 幂等导入(已有行不覆盖,绝不回滚已 roll 的 token)。
    if let (Some(store), Some(cfg)) = (&store, &accounts_cfg) {
        match store.import_accounts_with_codex_default(cfg, codex_default_mc) {
            Ok(0) => {}
            Ok(n) => tracing::info!(imported = n, "accounts.yaml 新账号已导入 DB"),
            Err(e) => tracing::warn!("accounts.yaml 导入失败: {e}"),
        }
    }

    // 账号集:DB 优先(admin 可管理),无库时退回 yaml。
    // YAML 降级模式下先按有效 Codex 默认并发度解析省略值，再跨全部组确立 Codex 代理归属，
    // 最后按当前 worker 组筛选，避免不同组共享同一出口。
    let accounts: Vec<Arc<Account>> = match &store {
        Some(store) => store
            .load_owned_accounts(&wcfg.account_group)?
            .into_iter()
            .map(Arc::new)
            .collect(),
        None => accounts_cfg
            .as_ref()
            .map(|c| {
                let mut resolved = c.clone();
                resolved.apply_codex_default_max_concurrency(codex_default_mc);
                load_yaml_group_accounts_with_global_codex_dedup(&resolved, &wcfg.account_group)
            })
            .unwrap_or_default(),
    };
    if accounts.is_empty() {
        tracing::warn!(group = %wcfg.account_group,
            "组内暂无账号(可经 admin 添加,30s 内生效);期间请求将报『组内无账号』");
    }

    // provider 家族:显式环境变量 `GW_WORKER_PROVIDER` / yaml 组定义优先,否则取组内首个账号的 provider,缺省 kiro。
    let env_provider = std::env::var("GW_WORKER_PROVIDER")
        .ok()
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty());
    let provider_family = env_provider
        .or_else(|| {
            accounts_cfg
                .as_ref()
                .and_then(|c| c.group(&wcfg.account_group))
                .map(|g| g.provider.clone())
        })
        .or_else(|| {
            accounts
                .first()
                .map(|a| a.provider.clone())
                .filter(|p| !p.is_empty())
        })
        .unwrap_or_else(|| "kiro".to_string());

    // 单 provider 组模型:与本 worker provider 家族不符的账号一律跳过——
    // 否则会拿 Kiro 实现去刷新/调用别家凭据(审查 Architect#2)。
    let accounts = filter_by_provider(accounts, &provider_family);

    let registry = Registry::with_builtins();
    tracing::debug!(providers = ?registry.families(), "已注册 provider");
    // 先按本 worker 的固定出口构造 egress client,注入 provider——
    // 保证该 provider 所有上游请求走同一出口 IP(防关联封号)。
    // google-plan 通道额外施加 connect_timeout(15s) 与 redirect::Policy::none() 防止鉴权头经重定向外泄。
    let client = if provider_family == "google-plan" {
        egress::build_strict_client(&wcfg.egress, system.upstream_timeout_secs)?
    } else if provider_family == "kiro" {
        // Kiro 组使用独立 client:出口配置不变,仅固定 HTTP/1.1(对齐 Kiro IDE)。
        egress::build_kiro_client(&wcfg.egress, system.upstream_timeout_secs)?
    } else {
        egress::build_client(&wcfg.egress, system.upstream_timeout_secs)?
    };
    let egress_desc = egress::describe(&wcfg.egress);

    #[allow(unused_mut)]
    let mut provider_cfg = provider_cfg(&effective_system, initial_default_proxy.as_deref());
    #[cfg(feature = "quick")]
    merge_quick_provider_config(&mut provider_cfg, system_path)?;
    let provider: Arc<dyn Provider> = if provider_family == "google-plan" {
        let mut gp_cfg = provider_cfg.clone();
        // 仅 google-plan 注入 worker 级出口元数据（worker_proxy / worker_local_ip / worker_egress），
        // 不影响 agy/kiro/codex 等既有 provider 的出口回退语义。
        egress::inject_worker_egress(&mut gp_cfg, &wcfg.egress);
        inject_google_plan_sig_secret(&mut gp_cfg, store.as_ref())?;
        let gp = gw_google_plan::GooglePlanProvider::from_config_concrete(
            &gp_cfg,
            client.clone(),
        )?;
        wire_google_plan_nonce_persistence(gp.as_ref(), store.as_ref());
        gp
    } else if provider_family == "kilo" {
        let mut kilo_cfg = provider_cfg.clone();
        egress::inject_worker_egress(&mut kilo_cfg, &wcfg.egress);
        registry.build("kilo", &kilo_cfg, client.clone())?
    } else {
        registry.build(&provider_family, &provider_cfg, client.clone())?
    };
    // 在 provider 被 move 进 WorkerState 之前取一次:这是「provider 级设置是否热生效」
    // 的唯一权威来源(见 Provider::hot_settings_supported)。
    let provider_hot_supported = provider.hot_settings_supported();

    // 启动即把"有效设置"热应用一次:实验开关等进程级全局仅由 env 初始化,DB overlay 原本要等
    // 30s 轮询(首跳被跳过)才生效。期间若 DB 已设 `thinking_signature=false`,这段窗口里 Kiro
    // 仍会发 Kiro 合成签名 → 重演跨通道 THINKING_SIGNATURE_INVALID(对抗审查 #1)。这里用与轮询
    // 同一 `from_effective` 口径先应用一次,关掉窗口。对 kiro 是幂等(cache/image/proxy 已经 from_config
    // 设过);dario 只在这里读它自己的翻译开关 `dario_cc_translate`(缓存计费等 provider 级设置
    // dario 仍不热应用,所以它的 hot_settings_supported 保持 false)。
    let initial_hot_settings_val = {
        let full = gw_core::config::SystemSettings::from_effective(
            &effective_system,
            initial_default_proxy.clone(),
        );
        // 各上游自己的设置(cache_sim、cursor 追加模型 / 护栏 / CLI 说明……)都在
        // apply_hot_settings 里读;启动即应用一次,不留 30s 内置默认的窗口。
        let sv = serde_json::to_value(&full).ok();
        if let Some(sv) = &sv {
            if let Err(e) = provider.apply_hot_settings(sv) {
                tracing::error!("provider 级设置启动初载有项未应用,该项沿用内置默认: {e}");
            }
        }
        // 报文环境标准化:各线路开关是进程级全局(dario 等不实现 apply_hot_settings),启动即载入。
        if let Err(e) = gw_core::envnorm::set_config(&effective_system.env_normalize) {
            tracing::error!("报文环境标准化配置启动初载失败,本进程保持关闭: {e}");
        }
        // 认不出的客户端系统提示的去留:进程级全局,启动即载入(不载的话头 30s 按默认 drop_unknown 跑)。
        if let Err(e) = apply_client_system_policy(&effective_system.client_system_policy) {
            tracing::error!("客户端系统提示策略启动初载失败,本进程沿用默认(drop_unknown): {e}");
        }
        // 认不出的客户端拒不拒:同样是进程级全局,启动即载入(不载的话头 30s 按默认 reject 跑)。
        if let Err(e) = apply_unknown_client_policy(&effective_system.unknown_client_policy) {
            tracing::error!("认不出的客户端放行策略启动初载失败,本进程沿用默认(reject): {e}");
        }
        // 自动模式分类器开关:同样是进程级全局,启动即载入(不载的话头 30s 按默认 off 跑)。
        if let Err(e) = gates::automode::set_config(&effective_system.auto_mode_classifier) {
            tracing::error!("自动模式分类器配置启动初载失败,本进程保持关闭: {e}");
        }
        // 批量任务拦截:同理启动即载入(否则头 30s 用内置默认 observe,而 DB 里可能已是 enforce)。
        if let Err(e) = gates::batch_guard::set_config(&effective_system.batch_guard) {
            tracing::error!("批量任务拦截配置启动初载失败,本进程沿用内置默认(observe): {e}");
        }
        // 拒答记忆:同理启动即载入。
        match gates::refusal_guard::set_config(&effective_system.refusal_guard) {
            Ok(()) => refusal_cfg_applied = true,
            Err(e) => tracing::error!("拒答记忆配置启动初载失败,本进程沿用内置默认(observe): {e}"),
        }
        // 号池熔断:同理启动即载入。
        if let Err(e) = super::pool_breaker::set_config(&effective_system.pool_breaker) {
            tracing::error!("号池熔断配置启动初载失败,本进程沿用内置默认(enforce): {e}");
        }
        sv
    };
    // 拒答证据启动清理:必须在拒答配置初载之后(保留期 / 总量上限是热设置),且只在
    // 确认拿到了有效配置时才删 —— 库打不开 / 设置读不出 / 解析失败 / 应用失败时都跳过。
    if settings_read_ok && initial_settings_error.is_empty() && refusal_cfg_applied {
        super::gates::refusal_evidence::confirm_config();
    }
    super::gates::refusal_evidence::startup_purge();

    // Fix6: For dario workers, filter out accounts that fail validate_account
    // (missing access_token + refresh_token) before they enter the scheduler.
    // Scope this to "claude-dario" only — kiro's validate_account requires
    // refresh_token + machine_id, and there may be edge-case kiro accounts
    // on-line that intentionally omit machine_id (e.g. legacy rows that rely
    // on runtime defaults).  Restricting to dario eliminates any kiro regression
    // risk while still catching dario accounts imported without credentials.
    // cursor 一并纳入(2026-08-07):它的 validate_account 除了 token 还会校验
    // **出口代理构造得出来**。代理配错的 cursor 号必须挡在池外 —— 让它进池的话,
    // 每个打到它的请求都会失败(provider 侧 fail-closed,绝不回退默认出口:回退
    // 等于把本该隔离的号并到同一 IP,已实测的封号维度)。挡在池外 + 启动告警,
    // 比"号在池里但每次都失败"好查得多。
    let accounts = if provider.validate_on_load() {
        let total = accounts.len();
        let valid: Vec<Arc<Account>> = accounts
            .into_iter()
            .filter(|a| match provider.validate_account(a.as_ref()) {
                Ok(()) => true,
                Err(e) => {
                    tracing::warn!(
                        account = %a.account_id,
                        reason = %e,
                        family = %provider_family,
                        "账号校验失败,跳过不进调度池"
                    );
                    false
                }
            })
            .collect();
        let skipped = total - valid.len();
        if skipped > 0 {
            tracing::info!(
                total,
                valid = valid.len(),
                skipped,
                family = %provider_family,
                "账号校验:部分账号未通过(缺凭据 / 出口代理非法)被跳过"
            );
        }
        valid
    } else {
        accounts
    };

    // Codex 启动/YAML 兜底防撞车：与 30s DB 同步共用同一规范化口径 `dedup_enabled_codex_proxies`。
    let accounts = if provider.family() == "codex" {
        super::dedup_enabled_codex_proxies(accounts, "启动/YAML 加载")
    } else {
        accounts
    };
    if provider.family() == "codex" {
        let enabled: Vec<Arc<Account>> =
            accounts.iter().filter(|a| !a.disabled).cloned().collect();
        provider.sync_accounts(&enabled);
    } else {
        provider.sync_accounts(&accounts);
    }

    let usage_sink: Option<Arc<dyn UsageSink>> =
        store.clone().map(|s| s as Arc<dyn UsageSink>);

    tracing::info!(
        instance,
        listen = %wcfg.listen,
        egress = %egress_desc,
        group = %wcfg.account_group,
        accounts = accounts.len(),
        provider = provider.family(),
        usage_sink = usage_sink.is_some(),
        "worker 就绪"
    );
    for w in provider.startup_warnings(&egress_desc) {
        tracing::warn!("{w}");
    }

    // 成员边**必须在开始接流量之前同步装载**。周期同步的首跳是被跳过的(见下方
    // `tick.tick().await`,注释"启动时刚加载过"只对账号成立),若在这里留空,启动后
    // 头 30 秒内每个带组名的请求都会取到空视图 → GroupEmpty/503,等于每次发版打出一个
    // 30 秒全组不可用窗口(对抗审查 Skeptic#1)。读库失败按空视图起,由周期同步补齐。
    let initial_views: std::collections::HashMap<String, scheduler::GroupView> = store
        .as_ref()
        .map(|s| s.load_group_memberships(&wcfg.account_group))
        .transpose()
        .unwrap_or_else(|e| {
            tracing::error!("启动装载成员边失败,本轮以空视图起(30s 后由周期同步补齐): {e}");
            None
        })
        .unwrap_or_default()
        .into_iter()
        .map(|(g, rank)| (g.clone(), scheduler::GroupView::new(g, rank)))
        .collect();
    tracing::info!(groups = initial_views.len(), "成员边启动装载完成");

    // suspend 生命周期(退避/观察期/退役/落库)只对 kiro 启用:0/35 不可恢复的
    // 实测数据只覆盖 Kiro 号,dario 等 provider 的 TemporarilyBlocked 语义不同,
    // 保持逐字节旧行为(平冷却、到期满血复活)。
    let lifecycle_enabled = provider.suspend_lifecycle();
    // 号池熔断只在 Kiro 号池 worker 上开(与 suspend 生命周期同口径),且必须有控制面库:
    // 恢复靠库里的 reset_at,没有库就没法手动恢复。开了之后**先从库里接一次状态**,
    // 让重启前的熔断在接第一条请求前就生效 —— 重启不能变成「自动恢复」。
    let breaker: Option<Arc<super::pool_breaker::Runtime>> = if lifecycle_enabled {
        if let Some(st) = store.as_deref() {
            super::pool_breaker::enable();
            let _ = super::pool_breaker::sync_with_store(st);
            tracing::info!(cfg = ?super::pool_breaker::current(), "号池熔断已启用");
            // 熔断告警邮件与 Qmsg 独立并行通道:配置只从环境变量读(启动时一次),缺项就关闭并打一行日志。
            super::alert_email::init_from_env();
            super::alert_qmsg::init_from_env();
        }
        None
    } else if provider.family() == "google-plan" {
        let Some(s) = store.clone() else {
            anyhow::bail!("google-plan worker 需要可用控制面库，以持久化熔断并支持人工恢复");
        };
        let rt = Arc::new(super::pool_breaker::Runtime::new_scoped(
            s,
            std::sync::Arc::new(std::sync::Mutex::new(
                super::pool_breaker::Breaker::default(),
            )),
            super::pool_breaker::Scope::GooglePlan,
        )?);
        let bg = rt.clone();
        tokio::spawn(async move {
            let mut tick = tokio::time::interval(std::time::Duration::from_millis(250));
            loop {
                tick.tick().await;
                bg.sync();
            }
        });
        super::alert_email::init_from_env();
        tracing::info!("Google Plan (3P) 号池熔断已启用");
        Some(rt)
    } else {
        if matches!(provider.family(), "agy" | "kilo") && store.is_some() {
            // AGY 嵌入式 3P / Kilo 协议守卫告警邮件与 Qmsg 初始化（幂等，缺配置时静默关闭）。
            super::alert_email::init_from_env();
            super::alert_qmsg::init_from_env();
        }
        None
    };
    // 落库的 suspend 生命周期在构造时水合:重启不丢退避进度、不重抽抖动,
    // 部署重启不会让"已退到 24h 档"的号提前复活。读库失败按空表起(=旧行为),
    // 由周期 sync 把内存里的新转换陆续落库补齐。
    let lifecycles = if lifecycle_enabled {
        store
            .as_ref()
            .map(|s| s.load_suspend_lifecycles())
            .transpose()
            .unwrap_or_else(|e| {
                tracing::error!("启动装载 suspend 生命周期失败,本轮以空表起(退避进度本轮不水合): {e}");
                None
            })
            .unwrap_or_default()
    } else {
        std::collections::HashMap::new()
    };
    if !lifecycles.is_empty() {
        tracing::info!(accounts = lifecycles.len(), "suspend 生命周期启动水合完成");
    }
    let shared_group_views = Arc::new(parking_lot::RwLock::new(initial_views));
    let shared_pending_writes = PendingWrites::new();
    let initial_tp_policy = ThirdPartyPolicy::from_system(&effective_system);
    let shared_tp_policy = Arc::new(parking_lot::RwLock::new(initial_tp_policy));
    let control_routes_enabled = control_routes_allowed(&wcfg.listen);

    // H2：AGY + 嵌入式 3P 共享同一 per-account 并发信号量与 RPM 窗口，防止同一 Google 账号双轨叠加 2× 并发/RPM。
    let shared_lane_limits: Option<Arc<scheduler::SharedLaneLimits>> =
        (provider.family() == "agy").then(|| Arc::new(scheduler::SharedLaneLimits::default()));

    // AGY worker 嵌入式 3P 通道改为按需懒构造：
    // 启动期仅挂接轻量构造器（零 IO、零 env 强失败、不启 250ms 熔断循环）；
    // 仅在 `agy_third_party_enabled == true` 且存在已绑定 3P 账号时才实际构造，且失败只降级关闭 3P、绝不阻断 AGY 启动。
    let third_party: ThirdPartySlot = if provider.family() == "agy" {
        ThirdPartySlot::lazy(Arc::new(EmbeddedThirdPartyBuilder {
            build_lock: parking_lot::Mutex::new(()),
            instance,
            group: wcfg.account_group.clone(),
            egress: wcfg.egress.clone(),
            egress_desc: egress_desc.clone(),
            upstream_timeout_secs: system.upstream_timeout_secs,
            base_provider_cfg: provider_cfg.clone(),
            db_path: db_path.to_path_buf(),
            control_routes_enabled,
            max_body_bytes: effective_system.effective_max_responses_body_bytes(),
            shared_lane_limits: shared_lane_limits.clone(),
            shared_group_views: shared_group_views.clone(),
            shared_tp_policy: shared_tp_policy.clone(),
            shared_pending_writes: shared_pending_writes.clone(),
            usage_sink: usage_sink.clone(),
            store: store.clone(),
            effective_system: parking_lot::RwLock::new(effective_system.clone()),
            last_hot_settings: parking_lot::RwLock::new(initial_hot_settings_val.clone()),
        }))
    } else {
        ThirdPartySlot::none()
    };

    let initial_accounts_for_tp: Vec<Arc<Account>> = if provider.family() == "agy" {
        accounts.clone()
    } else {
        Vec::new()
    };

    let mut scheduler = AccountScheduler::new_with_lifecycles(
        accounts,
        &effective_system.scheduler,
        &lifecycles,
        lifecycle_enabled,
    )
    .with_google_plan_config(&effective_system.google_plan)
    .with_codex_client_mode_policy(effective_system.codex_client_mode_policy);
    if let Some(shared) = &shared_lane_limits {
        scheduler = scheduler.with_shared_limits(shared.clone());
    }
    // quota-window 冷却落盘只属于 google-plan 通道(独立 worker 在此挂;嵌入式 3P 在懒挂载时挂自己的文件)。
    // 普通 AGY 等号池保持 main 口径:不落盘、重启清零,也不因文件 IO 影响 worker 启动(审查 M4)。
    let scheduler = if provider_family == "google-plan" {
        scheduler.with_quota_window_state(db_path.with_file_name(format!("quota-window-{instance}.json")))
    } else {
        scheduler
    };
    // 最优控制调度器只赋给 kiro worker:它的计费模型(冷热差价、429 规律)只在 Kiro 上标定过,
    // cursor/dario worker 即使设置为 cost_index 也恒走旧版。环境变量 `KIRO_COST_INDEX=0`
    // 可对单个 worker 急停(重启该 worker 生效),不改设置里的选择。
    let scheduler = if cost_index_allowed(provider.as_ref()) {
        let pricing = provider.clone();
        let model = cost_index::CostModel::of(provider.cost_model());
        scheduler.with_cost_index_model(
            move |a| {
                if pricing.enterprise_priced(a) {
                    cost_index::PriceClass::Enterprise
                } else {
                    cost_index::PriceClass::Personal
                }
            },
            model,
        )
    } else {
        scheduler
    };
    // 过载避让只给 codex:上游按号给 `server_is_overloaded`(retry-after 约 5 分钟),
    // 新会话该先挑没报过过载的号。Kiro/agy 的过载是模型级的,另有 model_overloaded 处理。
    let scheduler = if provider.family() == "codex" {
        scheduler.with_overload_steering()
    } else {
        scheduler
    };
    tracing::info!(
        cost_index_capable = scheduler.cost_index_capable(),
        algorithm = scheduler.active_algorithm(),
        cost_model = ?provider.cost_model(),
        "调度器就绪"
    );
    if lifecycle_enabled {
        if let Some(s) = &store {
            scheduler.set_lifecycle_store(s.clone());
        }
    }

    let state = Arc::new(WorkerState {
        breaker,
        group_views: shared_group_views,
        instance,
        egress_desc,
        group: wcfg.account_group.clone(),
        provider,
        third_party,
        extra_write_prefix: None,
        third_party_policy: shared_tp_policy,
        control_routes_enabled,
        max_body_bytes: effective_system.effective_max_responses_body_bytes(),
        scheduler,
        refresh_locks: parking_lot::Mutex::new(std::collections::HashMap::new()),
        rejection_refresh_at: parking_lot::Mutex::new(std::collections::HashMap::new()),
        usage_sink,
        pending_writes: shared_pending_writes,
        refresh_flights: Arc::new(refresh_flight::RefreshFlights::new()),
        store: store.clone(),
        quota_cache: parking_lot::Mutex::new(std::collections::HashMap::new()),
        quota_inflight: parking_lot::Mutex::new(std::collections::HashSet::new()),
        quota_sem: Arc::new(tokio::sync::Semaphore::new(QUOTA_MAX_CONCURRENCY)),
        sync_lock: tokio::sync::Mutex::new(()),
        // 启动期的同步结果照实记:此时 `effective_system` 已经叠过 overlay(或在解析失败时
        // 退回了 YAML 基线),两种情况都要能在面板上看出来 —— 启动就退回基线是最危险的
        // 状态(调度参数全失去热值),而它原本只有一行日志。
        settings_sync: parking_lot::RwLock::new(SettingsSync {
            applied_at: if initial_settings_error.is_empty() { now_unix() } else { 0 },
            // 库打不开时 30s 轮询循环**根本不会 spawn**,热调从此永久失效。
            // 不写一句的话,面板 90 秒后只会永久标红「N 秒前同步」,没有任何线索,
            // 运维会把一个按设计降级运行的进程当成同步卡死去重启(对抗审查 Architect#9)。
            error: if store.is_none() && initial_settings_error.is_empty() {
                "控制面库不可用,本 worker 的设置热调不生效(改设置必须重启它)".to_string()
            } else {
                initial_settings_error
            },
            unknown: initial_settings_unknown,
            effective: effective_view(&effective_system),
            provider_hot: provider_hot_supported,
        }),
        _client: client,
    });
    // 启动期仅在开关已开且已有绑定 3P 号时尝试构造，失败仅记日志降级、绝不阻断 AGY 启动。
    if !initial_accounts_for_tp.is_empty() {
        let _ = state.ensure_embedded_third_party(&initial_accounts_for_tp, true);
    }
    // 会话级拒答拦截 + 拒答证据只在 Kiro worker 上生效(见 gates::conv_refusal)。
    super::gates::conv_refusal::set_provider(state.provider.family());

    // 独立后台周期清扫空闲传输连接（无论 SQLite 模式还是 YAML-only 降级模式均运行，
    // 防止无新流量时已过期的空闲 H2 连接与保活任务无限常驻）。
    {
        let st = state.clone();
        tokio::spawn(async move {
            let mut tick = tokio::time::interval(std::time::Duration::from_secs(60));
            tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            tick.tick().await; // 首跳立即触发，跳过启动瞬间
            loop {
                tick.tick().await;
                st.provider.sweep_idle_transports();
            }
        });
    }

    // 账号配置 sync:30s 从 DB 重读组内账号集,admin 增删改无需重启 worker 即生效。
    // (翻转语义见 scheduler::sync_accounts;读库失败跳过本轮,不影响服务。)
    if let Some(store) = store {
        let st = state.clone();
        // YAML 基线快照:每轮把 DB overlay 叠在它之上算"有效配置"再热应用。
        let sys_base = system.clone();
        tokio::spawn(async move {
            let mut tick = tokio::time::interval(std::time::Duration::from_secs(30));
            tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            tick.tick().await; // 首跳立即触发,跳过(启动时刚加载过)。
            // 上一轮告警过的未知字段集。只在**变化时**告警,否则 30s 一条会淹掉日志。
            loop {
                tick.tick().await;
                // 账号集同步(含脏 extra 冲刷)—— 与 /sync 立即同步共用实现。
                st.sync_accounts_from_db().await;
                // 号池熔断与库对账(落库 / 接过熔断 / 管理员恢复)。放在设置解析之前、独立于它:
                // 设置 overlay 解析失败会 `continue` 跳过本轮,而熔断的恢复不能被它卡住。
                if super::pool_breaker::enabled() {
                    if let Some(trip) = super::pool_breaker::sync_with_store(&store) {
                        let text = super::pool_breaker::notify_text(&trip);
                        let store = store.clone();
                        tokio::spawn(async move { super::pool_breaker::send_notify(&store, text).await });
                        // 每次熔断一封告警邮件 + 一条独立 Qmsg 告警(后台发送,失败只记日志;未配则静默跳过)。
                        super::alert_email::spawn_trip_alert(&trip, &super::pool_breaker::current());
                        super::alert_qmsg::spawn_trip_alert(&trip);
                    }
                }
                // 巡检后台自行锁存的协议守卫（例如 GooglePlan 上游版本监控在零流量期间触发守卫），
                // 确保无需等待业务请求即可走统一去重入口派发邮件/Qmsg/Webhook（P2-05）。
                super::observe_tripped_protocol_guard(&st);
                super::flush_provider_guard_block_notifications(&st);
                if let Some(tp) = st.third_party_state() {
                    super::observe_tripped_protocol_guard(&tp);
                    super::flush_provider_guard_block_notifications(&tp);
                }
                // 热应用 DB 设置 overlay:代理/计费/图像(provider)+ 调度参数 + cache_sim。
                // 用**有效全量**(YAML 基线叠 overlay,再回灌 from_effective)喂给 provider,
                // 这样 overlay 删某字段时能正确恢复到 YAML 默认(而非停留在上次热值)。
                match store.get_settings() {
                    Ok(opt) => {
                        // ⚠️ 这里曾是 `.ok().unwrap_or_default()` —— 解析失败**静默**变成空
                        // overlay,于是全部调度参数回落 YAML 基线(冷却 300s),企业号几秒内
                        // 被全部打下线 → 全量 503,而日志一行都没有。现在:解析失败**跳过本轮**,
                        // 保持上一轮已生效的配置,并按 error 级别喊出来。
                        let overlay = match opt {
                            None => gw_core::config::SystemSettings::default(),
                            Some(j) => {
                                match serde_json::from_str::<gw_core::config::SystemSettings>(&j) {
                                    Ok(s) => s,
                                    Err(e) => {
                                        // 这一跳会**每 30s 重复发生且永不自愈**,配置就此僵在
                                        // 上一轮的值上。只记日志的话,面板上看到的是「保存成功」,
                                        // 实际再也不会生效 —— 必须让它在 /health 上冒头。
                                        st.settings_sync.write().error = format!(
                                            "overlay 解析失败,配置已僵在上一次成功的值: {}",
                                            redact_err(&e.to_string())
                                        );
                                        tracing::error!(
                                            "settings overlay 解析失败,**保持上一轮已生效配置**\
                                             (不回落 YAML 基线): {e}"
                                        );
                                        continue;
                                    }
                                }
                            }
                        };
                        // 未知字段不再作废整份 overlay(其余字段照常生效),但必须可见:
                        // 它的含义通常是「本进程的镜像比写库的那个旧」。
                        // BTreeMap → 顺序稳定,可以直接比。去重基准取自 settings_sync,
                        // 不再另存一份 warned_unknown(两份手工同步早晚会不一致)。
                        let unknown: Vec<String> =
                            overlay.unknown.keys().cloned().collect();
                        let warned_unknown = st.settings_sync.read().unknown.clone();
                        if unknown != warned_unknown {
                            if !unknown.is_empty() {
                                tracing::warn!(
                                    keys = ?unknown,
                                    "settings overlay 含本版本不认识的字段,已忽略这几个、其余照常生效\
                                     (通常说明本进程镜像偏旧)"
                                );
                            } else if !warned_unknown.is_empty() {
                                tracing::info!("settings overlay 的未知字段已消失,恢复完全识别");
                            }
                        }
                        let mut eff = sys_base.clone();
                        overlay.apply_to(&mut eff);
                        let full = gw_core::config::SystemSettings::from_effective(
                            &eff,
                            overlay.default_proxy.clone(),
                        );
                        // provider 侧应用失败必须记下来。原本这里是 `if let Ok(..)`
                        // 静默跳过:序列化一失败,provider 拿不到新值,而紧随其后的
                        // scheduler / cache_sim 照常更新,快照照记「成功」——
                        // 面板于是显示「一致」而 provider 级设置(缓存计费)根本没变。
                        // 这正是本功能要消灭的那种谎(对抗审查三视角一致指出)。
                        let mut hot_sv_for_tp: Option<serde_json::Value> = None;
                        let apply_err = match serde_json::to_value(&full) {
                            Ok(sv) => {
                                hot_sv_for_tp = Some(sv.clone());
                                let mut err = match st.provider.apply_hot_settings(&sv) {
                                    Ok(()) => String::new(),
                                    // 原因已由 provider 打日志;这里并进本轮同步错误,面板上说出来。
                                    Err(e) => e,
                                };
                                if let Some(tp) = st.third_party_state() {
                                    if let Err(e) = tp.provider.apply_hot_settings(&sv) {
                                        tracing::error!("嵌入式 3P provider 级设置未应用: {e}");
                                        let msg = format!("3P 设置未应用: {e}");
                                        err = if err.is_empty() { msg } else { format!("{err}; {msg}") };
                                    }
                                }
                                err
                            }
                            Err(e) => {
                                tracing::error!("settings 序列化失败,provider 级设置本轮未应用: {e}");
                                format!("provider 级设置未应用(序列化失败): {}", redact_err(&e.to_string()))
                            }
                        };
                        st.scheduler.update_tuning(&eff.scheduler);
                        st.scheduler.update_google_plan_config(&eff.google_plan);
                        st.scheduler
                            .update_codex_client_mode_policy(eff.codex_client_mode_policy);
                        let tp_policy = ThirdPartyPolicy::from_system(&eff);
                        *st.third_party_policy.write() = tp_policy;
                        if let Some(builder) = st.third_party.builder() {
                            builder.update_settings(&eff, hot_sv_for_tp);
                        }
                        if tp_policy.enabled && !st.third_party.is_loaded() {
                            let host_accounts = st.scheduler.accounts_snapshot();
                            let _ = st.ensure_embedded_third_party(&host_accounts, true);
                        }
                        if let Some(tp) = st.third_party_state() {
                            tp.scheduler.update_tuning(&eff.scheduler);
                            tp.scheduler.update_google_plan_config(&eff.google_plan);
                            if !Arc::ptr_eq(&st.third_party_policy, &tp.third_party_policy) {
                                *tp.third_party_policy.write() = tp_policy;
                            }
                        }
                        // 报文环境标准化:同一条原则(失败保留上一份 + 说出来)。
                        let apply_err = match gw_core::envnorm::set_config(&eff.env_normalize) {
                            Ok(()) => apply_err,
                            Err(e) => {
                                tracing::error!("报文环境标准化配置未应用(沿用上一份有效值): {e}");
                                let msg = format!("报文环境标准化未应用: {e}");
                                if apply_err.is_empty() { msg } else { format!("{apply_err}; {msg}") }
                            }
                        };
                        // 认不出的客户端系统提示的去留:同一条原则(失败保留上一份 + 说出来)。
                        let apply_err = match apply_client_system_policy(&eff.client_system_policy) {
                            Ok(()) => apply_err,
                            Err(e) => {
                                tracing::error!("客户端系统提示策略未应用(沿用上一份有效值): {e}");
                                let msg = format!("客户端系统提示策略未应用: {e}");
                                if apply_err.is_empty() { msg } else { format!("{apply_err}; {msg}") }
                            }
                        };
                        // 认不出的客户端拒不拒:同一条原则(失败保留上一份 + 说出来)。
                        let apply_err = match apply_unknown_client_policy(&eff.unknown_client_policy) {
                            Ok(()) => apply_err,
                            Err(e) => {
                                tracing::error!("认不出的客户端放行策略未应用(沿用上一份有效值): {e}");
                                let msg = format!("认不出的客户端放行策略未应用: {e}");
                                if apply_err.is_empty() { msg } else { format!("{apply_err}; {msg}") }
                            }
                        };
                        // 自动模式分类器开关:同一条原则。热切 allow/haiku/off 即时生效。
                        let apply_err = match gates::automode::set_config(&eff.auto_mode_classifier) {
                            Ok(()) => apply_err,
                            Err(e) => {
                                tracing::error!("自动模式分类器配置未应用(沿用上一份有效值): {e}");
                                let msg = format!("自动模式分类器未应用: {e}");
                                if apply_err.is_empty() { msg } else { format!("{apply_err}; {msg}") }
                            }
                        };
                        // 批量任务拦截:同一条原则(失败保留上一份 + 说出来)。不清计数状态。
                        let apply_err = match gates::batch_guard::set_config(&eff.batch_guard) {
                            Ok(()) => apply_err,
                            Err(e) => {
                                tracing::error!("批量任务拦截配置未应用(沿用上一份有效值): {e}");
                                let msg = format!("批量任务拦截未应用: {e}");
                                if apply_err.is_empty() { msg } else { format!("{apply_err}; {msg}") }
                            }
                        };
                        // 号池熔断:同一条原则(失败保留上一份 + 说出来)。不清熔断状态。
                        let apply_err = match super::pool_breaker::set_config(&eff.pool_breaker) {
                            Ok(()) => apply_err,
                            Err(e) => {
                                tracing::error!("号池熔断配置未应用(沿用上一份有效值): {e}");
                                let msg = format!("号池熔断未应用: {e}");
                                if apply_err.is_empty() { msg } else { format!("{apply_err}; {msg}") }
                            }
                        };
                        // 拒答记忆:同一条原则(失败保留上一份 + 说出来)。不清记账状态。
                        let apply_err = match gates::refusal_guard::set_config(&eff.refusal_guard) {
                            Ok(()) => {
                                // 轮询成功应用 = 有效配置已确认,证据周期清理从此可以删。
                                gates::refusal_evidence::confirm_config();
                                apply_err
                            }
                            Err(e) => {
                                tracing::error!("拒答记忆配置未应用(沿用上一份有效值): {e}");
                                let msg = format!("拒答记忆未应用: {e}");
                                if apply_err.is_empty() { msg } else { format!("{apply_err}; {msg}") }
                            }
                        };
                        // 应用成功才刷新时间戳与快照:面板上「多久前同步的」才是可信的
                        // 新鲜度指标 —— 失败时它会停住不动,一眼看出配置僵了多久。
                        *st.settings_sync.write() = SettingsSync {
                            applied_at: now_unix(),
                            error: apply_err,
                            unknown: unknown.clone(),
                            effective: effective_view(&eff),
                            // 本 provider 压根不热应用 provider 级设置(dario 就是这样):
                            // scheduler 那半边确实生效了,但缓存计费这半边要重启才动。
                            // 不说出来的话,面板会对着一份「算得出但没生效」的值报「一致」。
                            provider_hot: st.provider.hot_settings_supported(),
                        };
                    }
                    Err(e) => {
                        st.settings_sync.write().error =
                            format!("读库失败,本轮跳过: {}", redact_err(&e.to_string()));
                        tracing::warn!("settings sync 读库失败,跳过本轮: {e}");
                    }
                }
            }
        });
    }

    // static_flow 式后台配额轮询:worker 自身每 240–300s(带抖动)扫一遍,是上游配额的唯一周期
    // 来源(/health 只读缓存)。目的:① 复刻真实 Kiro IDE **开着时**每 ~5min 一次 getUsageLimits 的
    // ambient 流量(在用的号两次聊天之间对上游完全静默也是指纹);② 让配额面板保持新鲜。
    // 2026-12-12 起按活跃度分档:近 30 分钟用过的号照旧每轮查;闲置号 6 小时查一次;停用号不查,
    // 只低频保活 RT —— IDE 没开着就不该有流量(见 worker mod.rs QUOTA_IDLE_POLL_SECS)。
    // 上游并发仍受 quota_sem(3)节流。
    //
    // 启停:**始终 spawn**,每轮读 `scheduler.quota_poll_enabled()` 热开关(经 SchedulerConfig
    // + 30s settings overlay 热生效——设置面板可即时启停,无需重启;对抗审查 Architect#5/
    // Minimalist#4 取代了原 env 开关)。冷启动:首轮只等 QUOTA_POLL_WARMUP_SECS 就 sweep 一遍
    // (对抗审查 Skeptic#5),之后进入抖动节律。
    // shutdown:本任务是 daemon(同既有 30s sync loop,无独立 shutdown 协调)。安全性依据:
    // refresh_locked 刷新 token 后**同步落库**(merge_account_extra),故停机中途被 drop 也不丢
    // rolling token;sweep 唯一外部副作用是只读 getUsageLimits,被 drop 无损(对抗审查 Architect#6)。
    // 例外:quick 的 account_quota 会做记忆复查,可能关记忆开关、清空记忆条目(写操作,中途被 drop 也无害,下一轮发包前会重查)。
    {
        let st = state.clone();
        tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_secs(QUOTA_POLL_WARMUP_SECS)).await;
            loop {
                if st.scheduler.quota_poll_enabled() {
                    st.sweep_stale_quotas().await;
                }
                let secs = jittered_secs(QUOTA_POLL_MIN_SECS, QUOTA_POLL_MAX_SECS);
                tokio::time::sleep(std::time::Duration::from_secs(secs)).await;
            }
        });
        tracing::info!(
            min = QUOTA_POLL_MIN_SECS,
            max = QUOTA_POLL_MAX_SECS,
            "后台配额轮询已就绪(static_flow 式 ambient getUsageLimits;启停经设置面板热控)"
        );
    }

    // 被动额度 provider(agy)的定时主动刷新:每个号各自随机排期、到点单独触发(2026-12-11)。
    // 上面的轮询对它们只读快照;这里才会真正拉起进程查一次。provider 关闭时什么都不排。
    if state.provider.quota_is_passive() {
        state.spawn_quota_refresh_scheduler(std::time::Duration::from_secs(QUOTA_POLL_WARMUP_SECS));
        tracing::info!("被动额度定时刷新已就绪(每号随机排期,间隔由 provider 决定)");
    }

    // 启动预热:缺订阅档位的账号后台拉一次配额(getUsageLimits 只读,安全;quick 例外,
    // 它的 account_quota 是记忆复查,会关记忆开关/清空条目),
    // 让模型能力过滤(FREE 不给 opus)冷启动即有数据源,而非等 /health 被动触发。
    state.warm_subscription_titles();

    let mut app = Router::new()
        .route("/v1/models", get(models))
        .route("/health", get(health))
        // 只回显设置同步实况的**轻量**端点。
        //
        // 为什么不复用 /health:那个端点会跑全账号 status_snapshot,并对配额缓存
        // 陈旧的账号触发上游 getUsageLimits —— 也就是说「有人打开设置页」会变成
        // 「对付费账号打上游」。这个账号池对封禁很敏感,一个只读的可观测性接口
        // 不该和生产流量耦合(对抗审查三视角一致指出)。这里只读一把 RwLock。
        .route("/settings-sync", get(settings_sync));

    // Anthropic `/v1/messages` 入口按 `Provider::messages_wire()` 挂载：
    // 例如纯原生 `/v1/responses` 的 `kilo` 直接回 404 + `x-gw-endpoint-unavailable: 1`，
    // 零账号租约与零上游刷新，且允许 router 在混合分组中安全执行 capability_failover。
    if state.provider.messages_wire() {
        app = app.route("/v1/messages", post(messages));
    } else {
        app = app.route("/v1/messages", post(unsupported_anthropic_endpoint));
    }

    // OpenAI 线缆拆分为 `/v1/chat/completions` 与 `/v1/responses` 两道能力闸门：
    // 例如 Codex 仅开放 `/v1/responses`，对 `/v1/chat/completions` 返回 404 + x-gw-endpoint-unavailable: 1，
    // 供 router 在混合分组中安全执行 capability_failover。
    let mount_chat = state.provider.chat_completions_wire();
    let mount_responses = state.provider.responses_wire();
    if mount_chat {
        app = app.route("/v1/chat/completions", post(chat_completions));
    } else {
        app = app.route("/v1/chat/completions", post(unsupported_openai_endpoint));
    }
    if mount_responses {
        app = app.route(
            "/v1/responses",
            post(responses).layer(axum::extract::DefaultBodyLimit::max(
                effective_system.effective_max_responses_body_bytes(),
            )),
        );
    } else {
        app = app.route("/v1/responses", post(unsupported_openai_endpoint));
    }
    if mount_chat || mount_responses {
        tracing::info!(
            family = state.provider.family(),
            chat_completions = mount_chat,
            responses = mount_responses,
            "已挂载 OpenAI 线缆入口"
        );
    }

    // worker 不做对外鉴权、且信任 router 注入的 X-Gw-Client-Key;默认只绑 loopback 才挂载管理端点,
    // Docker bridge 等受信任内网场景需显式设置 GW_TRUST_INTERNAL_CONTROL=1/true/yes。
    let loopback = is_loopback_listen(&wcfg.listen);
    if state.control_routes_enabled {
        if !loopback {
            tracing::warn!(
                listen = %wcfg.listen,
                "worker 绑定到非 loopback 地址，但因 GW_TRUST_INTERNAL_CONTROL 已开启而挂载内网控制面路由；\
                 请确保该端口仅在受信任的 Docker 内网/router 可达，切勿暴露到公网。"
            );
        }
        // 内网管理端点(无鉴权,信任同机/内网 router):人工救号 + 人工强制刷新 token + 3P OAuth/守卫控制。
        app = app
            .route("/accounts/{id}/reset", post(reset_account))
            .route("/accounts/{id}/reset-google-plan", post(reset_google_plan_account))
            .route("/accounts/{id}/refresh", post(refresh_account))
            .route("/accounts/{id}/quota", post(quota_account))
            .route("/accounts/{id}/reset-card", post(reset_card_account))
            .route("/accounts/{id}/on-demand", post(on_demand_account))
            .route("/accounts/{id}/reset-credit", post(super::account_ops::reset_credit_account))
            .route("/accounts/{id}/test-chat", post(super::account_ops::test_chat_account))
            .route("/accounts/{id}/models", post(models_account))
            .route("/accounts/{id}/models/local", get(models_local))
            .route("/accounts/{id}/probe", post(probe_account))
            .route("/oauth/exchange", post(oauth_exchange))
            .route("/guard/google-plan/reset", post(reset_google_plan_guard))
            .route("/guard/codex/reset", post(reset_codex_guard))
            .route("/guard/kilo/reset", post(reset_kilo_guard))
            .route("/sync", post(sync_now));
    } else if state.third_party.is_loaded() || state.third_party_policy.read().enabled {
        tracing::warn!(
            listen = %wcfg.listen,
            "⚠️ worker 绑定到非 loopback 地址，内网控制面路由(/oauth/exchange、/accounts/*/reset-google-plan、\
             /guard/google-plan/reset、/sync 等)已禁用，嵌入式 3P 能力 google_plan_embedded 亦不对外宣告。\
             Docker bridge 模式请在受信任内网显式设置 GW_TRUST_INTERNAL_CONTROL=1，或改绑 127.0.0.1。"
        );
    } else {
        tracing::warn!(
            listen = %wcfg.listen,
            "⚠️ worker 绑定到非 loopback 地址:这会让客户端绕过 router 鉴权并伪造 client_key 归属;\
             管理控制面端点已禁用。请改绑 127.0.0.1，或在 Docker bridge 受信任内网显式设置 GW_TRUST_INTERNAL_CONTROL=1。"
        );
    }
    // 入站体积上限:messages 用 Json<Value> 全量缓冲,axum 默认 2MB 会在 handler 前 413。
    // 提到 effective_system.max_request_body_bytes(默认 16MB)。这是第二道入站咽喉——
    // router 放开后此处不放开仍会再 413(两处缺一不可)。管理端点无 body,层对其无害。
    // 启动日志打印有效值:与 router 日志对照即可发现两进程配置漂移(只重启一侧时原 bug
    // 会在 worker 侧复现——Architect 审查)。
    let max_body = effective_system.effective_max_request_body_bytes();
    tracing::info!(
        max_request_body_bytes = max_body,
        "worker 入站体积上限(应与 router 一致;不一致=配置漂移,大请求仍会在此 413)"
    );
    let app = app
        .layer(axum::extract::DefaultBodyLimit::max(max_body))
        .with_state(state.clone());

    let listener = tokio::net::TcpListener::bind(&wcfg.listen).await?;
    // 停机时序(2026-12-07 重启丢凭据审查):
    // 1. 收到信号**立刻**停止接新连接(graceful future 马上完成),不再放进会触发新刷新的请求;
    // 2. 同时在后台先落库一次脏凭据(登记进 pending_writes):排空可能比容器停机宽限期还长,
    //    不能等排空完才落库;
    // 3. 排空在途流式响应;期间完成的刷新在刷新任务里自己落库;
    // 4. 刷新任务表封口(配额轮询等后台任务此后不能再起新刷新),再按刷新任务总上限
    //    等在途刷新——包括客户端已断开、但还在后台等上游
    //    响应的刷新(见 `refresh_flight`),否则进程退出会把它们连同新 RT 一起掐掉;
    //    再等 usage 等普通异步落库;
    // 5. 最后兜底再落库一次。
    let shutdown_state = state.clone();
    axum::serve(listener, app)
        .with_graceful_shutdown(async move {
            crate::shutdown_signal("worker").await;
            if let Some(store) = shutdown_state.store.clone() {
                let in_flight = shutdown_state.pending_writes.enter();
                let st = shutdown_state.clone();
                tokio::spawn(async move {
                    let _in_flight = in_flight;
                    flush_dirty_extras_with_prefix(
                        &st.scheduler,
                        &store,
                        &st.refresh_locks,
                        "停机信号",
                        st.extra_write_prefix,
                    )
                    .await;
                    if let Some(tp) = st.third_party_state() {
                        flush_dirty_extras_with_prefix(
                            &tp.scheduler,
                            &store,
                            &tp.refresh_locks,
                            "停机信号(3P)",
                            tp.extra_write_prefix,
                        )
                        .await;
                    }
                });
            }
        })
        .await?;

/// 把全局设定 `client_system_policy` 换进本进程(所有线路共用一个值,见
/// [`gw_core::clients::ClientSystemPolicy`])。值不合法时不换、返回原因;值变了才打日志。
fn apply_client_system_policy(raw: &str) -> Result<(), String> {
    let policy = gw_core::clients::ClientSystemPolicy::parse(raw)?;
    let before = gw_core::clients::ClientSystemPolicy::set_current(policy);
    if before != policy {
        tracing::info!(
            from = before.as_str(),
            to = policy.as_str(),
            "客户端系统提示策略已切换(认不出的客户端的系统提示: drop_unknown=不发上游, keep=照发)"
        );
    }
    Ok(())
}

/// 把全局设定 `unknown_client_policy` 换进本进程(所有线路共用一个值,见
/// [`gw_core::clients::UnknownClientPolicy`])。值不合法时不换、返回原因;值变了才打日志。
fn apply_unknown_client_policy(raw: &str) -> Result<(), String> {
    let policy = gw_core::clients::UnknownClientPolicy::parse(raw)?;
    let before = gw_core::clients::UnknownClientPolicy::set_current(policy);
    if before != policy {
        tracing::info!(
            from = before.as_str(),
            to = policy.as_str(),
            "认不出的客户端放行策略已切换(reject=带系统提示或工具即拒, allow=照常接单按兜底处理)"
        );
    }
    Ok(())
}

    if !state.refresh_flights.close_and_wait(SHUTDOWN_REFRESH_WAIT).await {
        tracing::warn!(
            wait_secs = SHUTDOWN_REFRESH_WAIT.as_secs(),
            "停机:仍有凭证刷新任务未完成,新凭据可能丢失"
        );
    }
    if let Some(tp) = state.third_party_state() {
        if !tp.refresh_flights.close_and_wait(SHUTDOWN_REFRESH_WAIT).await {
            tracing::warn!(
                wait_secs = SHUTDOWN_REFRESH_WAIT.as_secs(),
                "停机:仍有嵌入式 3P 凭证刷新任务未完成,新凭据可能丢失"
            );
        }
    }
    // 最后机会落盘脏 extra:30s 重试循环随进程退出被 drop,「刷新成功但 DB 回写
    // 失败」的 rolling token 若不在此落盘,退出即丢(账号下次只能拿旧 token 刷新,
    // 可能已被上游作废)。
    if let Some(store) = &state.store {
        flush_dirty_extras_with_prefix(
            &state.scheduler,
            store,
            &state.refresh_locks,
            "停机排空",
            state.extra_write_prefix,
        )
        .await;
        if let Some(tp) = state.third_party_state() {
            flush_dirty_extras_with_prefix(
                &tp.scheduler,
                store,
                &tp.refresh_locks,
                "停机排空(3P)",
                tp.extra_write_prefix,
            )
            .await;
        }
    }
    // 尽力而为排空 Drop 里 detach 的 usage/请求日志落库任务(独立于刷新排空，避免慢日志挤占 RT 落盘预算)。
    if !state.pending_writes.wait_idle(SHUTDOWN_PENDING_WRITES_WAIT).await {
        tracing::warn!(
            wait_secs = SHUTDOWN_PENDING_WRITES_WAIT.as_secs(),
            "停机:仍有后台 usage/日志落库未完成,最后一批记录可能丢失"
        );
    }
    if let Some(tp) = state.third_party_state() {
        if !Arc::ptr_eq(&state.pending_writes, &tp.pending_writes)
            && !tp.pending_writes.wait_idle(SHUTDOWN_PENDING_WRITES_WAIT).await
        {
            tracing::warn!(
                wait_secs = SHUTDOWN_PENDING_WRITES_WAIT.as_secs(),
                "停机:仍有嵌入式 3P 后台 usage/日志落库未完成"
            );
        }
    }
    Ok(())
}
/// provider 工厂 cfg:注入有效 cache(缓存计费)+ image(图像压缩,"image" 子对象)+
/// 可选 default_proxy(全局默认出口代理)+ dario 段 + 顶层的 `node_hub_url` / `dario_cc_template_path`。
/// 序列化失败退回缺省(provider 各自回退,不致命)。
///
/// provider 只看得到这里放进去的键:system.yaml 新增的顶层键必须在这里显式带上,否则
/// provider 读到的永远是空(`dario_cc_template_path` 就漏过一次,见本文件测试)。
fn provider_cfg(effective_system: &SystemConfig, default_proxy: Option<&str>) -> serde_json::Value {
    let mut cfg = serde_json::to_value(&effective_system.cache).unwrap_or(serde_json::Value::Null);
    if let serde_json::Value::Object(map) = &mut cfg {
        if let Ok(img) = serde_json::to_value(&effective_system.image) {
            map.insert("image".into(), img);
        }
        if let Some(dp) = default_proxy {
            map.insert("default_proxy".into(), serde_json::json!(dp));
        }
        if let Ok(dario) = serde_json::to_value(&effective_system.dario) {
            map.insert("dario".into(), dario);
        }
        map.insert(
            "node_hub_url".into(),
            serde_json::json!(effective_system.effective_node_hub_url()),
        );
        map.insert(
            "dario_cc_template_path".into(),
            serde_json::json!(effective_system.dario_cc_template_path),
        );
        let upstream_timeout_secs = if effective_system.upstream_timeout_secs == 0 {
            gw_core::config::DEFAULT_UPSTREAM_TIMEOUT_SECS
        } else {
            effective_system.upstream_timeout_secs
        };
        map.insert(
            "upstream_timeout_secs".into(),
            serde_json::json!(upstream_timeout_secs),
        );
        if !effective_system.agy_binary_path.trim().is_empty() {
            map.insert(
                "agy_binary_path".into(),
                serde_json::json!(effective_system.agy_binary_path),
            );
        }
        if !effective_system.agy_extra_models.is_empty() {
            map.insert(
                "agy_extra_models".into(),
                serde_json::json!(effective_system.agy_extra_models),
            );
        }
        map.insert(
            "codex_analytics_enabled".into(),
            serde_json::json!(effective_system.codex_analytics_enabled),
        );
        map.insert(
            "codex_allow_fast_tier".into(),
            serde_json::json!(effective_system.codex_allow_fast_tier),
        );
        map.insert(
            "codex_default_reasoning_effort".into(),
            serde_json::json!(effective_system.effective_codex_default_reasoning_effort()),
        );
        map.insert(
            "codex_client_mode_policy".into(),
            serde_json::json!(effective_system.codex_client_mode_policy.as_str()),
        );
        map.insert(
            "codex_max_ws_per_account".into(),
            serde_json::json!(effective_system.scheduler.codex_max_ws_per_account.max(1)),
        );
        if !effective_system.kilo_prompt_rewrites.trim().is_empty() {
            map.insert(
                "kilo_prompt_rewrites".into(),
                serde_json::json!(effective_system.kilo_prompt_rewrites),
            );
        }
        if let Some(cap) = effective_system.kilo_max_output_tokens {
            map.insert("kilo_max_output_tokens".into(), serde_json::json!(cap));
        }
    }
    cfg
}

#[cfg(feature = "quick")]
fn merge_quick_provider_config(
    cfg: &mut serde_json::Value,
    system_path: &Path,
) -> anyhow::Result<()> {
    if !system_path.exists() {
        return Ok(());
    }
    let raw: serde_yaml::Value = load_yaml(system_path)?;
    merge_quick_provider_config_value(cfg, &raw)
}

#[cfg(feature = "quick")]
fn merge_quick_provider_config_value(
    cfg: &mut serde_json::Value,
    raw: &serde_yaml::Value,
) -> anyhow::Result<()> {
    let Some(map) = cfg.as_object_mut() else {
        return Ok(());
    };
    for key in [
        "quick_app_version",
        "quick_connection_idle_secs",
        "quick_session_idle_secs",
    ] {
        if let Some(value) = raw.get(key) {
            map.insert(key.to_owned(), serde_json::to_value(value)?);
        }
    }
    Ok(())
}

/// YAML 降级模式下加载指定分组的账号：先在完整 `accounts.yaml` 跨全部组确立启用中 Codex 账号的
/// 出口代理归属（按 `(account_id, group_name)` 升序确定性选主），再筛选目标组账号，防止不同
/// worker 分组在无 DB 降级时各自放行共享同一代理的 Codex 账号。
fn load_yaml_group_accounts_with_global_codex_dedup(
    cfg: &AccountsConfig,
    group_name: &str,
) -> Vec<Arc<Account>> {
    let mut global_codex_claims: Vec<(String, String, String)> = Vec::new();
    for (gname, grp) in &cfg.groups {
        for acct in &grp.accounts {
            if acct.disabled {
                continue;
            }
            let effective_provider = if acct.provider.is_empty() {
                grp.provider.as_str()
            } else {
                acct.provider.as_str()
            };
            if !effective_provider.eq_ignore_ascii_case("codex") {
                continue;
            }
            if let Some(key) = acct
                .extra_str("proxy")
                .and_then(gw_store::normalize_codex_proxy_key)
            {
                global_codex_claims.push((acct.account_id.clone(), gname.clone(), key));
            }
        }
    }
    global_codex_claims.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
    let mut proxy_owners: std::collections::HashMap<String, (String, String)> =
        std::collections::HashMap::new();
    for (acct_id, gname, key) in global_codex_claims {
        proxy_owners.entry(key).or_insert((acct_id, gname));
    }

    cfg.group_accounts_with_provider(group_name)
        .unwrap_or_default()
        .into_iter()
        .filter(|acct| {
            if acct.disabled || !acct.provider.eq_ignore_ascii_case("codex") {
                return true;
            }
            let Some(key) = acct
                .extra_str("proxy")
                .and_then(gw_store::normalize_codex_proxy_key)
            else {
                return true;
            };
            match proxy_owners.get(&key) {
                Some((owner_id, owner_group))
                    if owner_id != &acct.account_id || owner_group != group_name =>
                {
                    tracing::error!(
                        account = %acct.account_id,
                        group = group_name,
                        owner = %owner_id,
                        owner_group = %owner_group,
                        proxy_host = %key,
                        "YAML 降级加载检测到跨组 Codex 出口代理撞车，跳过后加载账号"
                    );
                    false
                }
                _ => true,
            }
        })
        .map(Arc::new)
        .collect()
}

pub(super) fn load_yaml<T: serde::de::DeserializeOwned>(path: &Path) -> anyhow::Result<T> {
    let text = std::fs::read_to_string(path)
        .map_err(|e| anyhow::anyhow!("读取 {} 失败: {e}", path.display()))?;
    Ok(serde_yaml::from_str(&text)?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn yaml_fallback_isolates_codex_proxy_across_groups() {
        let cfg: AccountsConfig = serde_yaml::from_str(
            r#"
groups:
  codex-a:
    provider: codex
    accounts:
      - account_id: cx-a
        proxy: http://10.0.0.1:8080
      - account_id: cx-c
        proxy: http://10.0.0.2:8080
  codex-b:
    provider: codex
    accounts:
      - account_id: cx-b
        proxy: http://user:pass@10.0.0.1:8080
      - account_id: cx-d
        proxy: http://10.0.0.3:8080
"#,
        )
        .unwrap();
        let mut resolved = cfg.clone();
        resolved.apply_codex_default_max_concurrency(1);
        let a_accounts = load_yaml_group_accounts_with_global_codex_dedup(&resolved, "codex-a");
        let b_accounts = load_yaml_group_accounts_with_global_codex_dedup(&resolved, "codex-b");
        let a_ids: Vec<&str> = a_accounts.iter().map(|a| a.account_id.as_str()).collect();
        let b_ids: Vec<&str> = b_accounts.iter().map(|a| a.account_id.as_str()).collect();
        assert_eq!(a_ids, vec!["cx-a", "cx-c"]);
        assert_eq!(b_ids, vec!["cx-d"], "跨组共享 10.0.0.1:8080 的 cx-b 必须被剔除");
        assert_eq!(a_accounts[0].max_concurrency, 1, "YAML 省略 max_concurrency 应解析为有效 Codex 默认值");
    }

    /// 2026-11-01 上线后发现:`dario_cc_template_path` 没进 provider 工厂 cfg,dario 拿到空路径,
    /// 开关切到 on 也不翻译(模板指纹恒为 null)。顶层键都得在这里显式带上。
    #[test]
    fn provider_cfg_带上顶层的子机与模板键() {
        let mut sys = SystemConfig::default();
        sys.dario_cc_template_path = "/app/dario/cc-template-data.json".into();
        sys.node_hub_url = "http://127.0.0.1:8790".into();
        sys.scheduler.codex_max_ws_per_account = 4;
        let cfg = provider_cfg(&sys, Some("http://proxy:1"));
        assert_eq!(cfg["dario_cc_template_path"], "/app/dario/cc-template-data.json");
        assert_eq!(cfg["node_hub_url"], "http://127.0.0.1:8790");
        assert_eq!(cfg["default_proxy"], "http://proxy:1");
        assert_eq!(cfg["codex_max_ws_per_account"], 4);
        assert_eq!(cfg["upstream_timeout_secs"], gw_core::config::DEFAULT_UPSTREAM_TIMEOUT_SECS);
        assert!(cfg.get("dario").is_some() && cfg.get("image").is_some());

        sys.upstream_timeout_secs = 900;
        let cfg2 = provider_cfg(&sys, None);
        assert_eq!(cfg2["upstream_timeout_secs"], 900);
    }

    #[cfg(feature = "quick")]
    #[test]
    fn provider_cfg保留quick启动参数() {
        let sys = SystemConfig::default();
        let mut cfg = provider_cfg(&sys, None);
        let raw: serde_yaml::Value = serde_yaml::from_str(
            "quick_app_version: 1.2.3\nquick_connection_idle_secs: 5\nquick_session_idle_secs: 60\n",
        )
        .unwrap();
        merge_quick_provider_config_value(&mut cfg, &raw).unwrap();
        assert_eq!(cfg["quick_app_version"], "1.2.3");
        assert_eq!(cfg["quick_connection_idle_secs"], 5);
        assert_eq!(cfg["quick_session_idle_secs"], 60);
    }
}
