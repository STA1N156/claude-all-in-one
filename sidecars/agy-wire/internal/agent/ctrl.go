package agent

import (
	"context"
	"crypto/sha256"
	"encoding/hex"
	"encoding/json"
	"log"
	"strings"
	"sync"
	"sync/atomic"
	"time"
)

// ModelInfo 是模型目录(fetchAvailableModels)里的一项。
type ModelInfo struct {
	ID              string
	DisplayName     string
	Enum            string // MODEL_PLACEHOLDER_Mxxx(labels.model_enum)
	MaxTokens       int64  // 上下文窗口(usage_update.size)
	MaxOutputTokens int64
	ThinkingLevel   int
	// ThinkingBudget:目录用数字预算而不是档位的模型(gpt-oss-120b-medium = 8192);
	// 只在 ThinkingLevel 为 0 时用,写进 thinkingConfig.thinkingBudget。
	ThinkingBudget int64
	// APIProvider / ModelProvider:目录原值(如 API_PROVIDER_ANTHROPIC_VERTEX / MODEL_PROVIDER_ANTHROPIC),
	// 决定 labels 里三个 used_* 标记。Claude / GPT-OSS 在 Pro 号上照样走 cloudcode 的 Gemini 报文,
	// 这两个字段只影响 labels,不改上游协议(agy 1.5.13 静态分析:CCPA 路径不经过 Anthropic 转换器)。
	APIProvider   string
	ModelProvider string
	// TemplateOverride:目录里该模型带**未核对过**的 template__* 实验(会改写系统提示);
	// 拒绝服务以免发出与 agy 不一致的报文。
	TemplateOverride bool
	// Guidelines:已核对的 guidelines 实验(hydrogen)展开后的 <guidelines> 正文;空 = 用默认模板。
	Guidelines string
	// NeedsMonitors:目录要求该模型走安全监控(allow-experimental-monitors + 引用了带 monitors 配置的共享实验)。
	NeedsMonitors bool
	// Monitors:已核对过的监控配置;NeedsMonitors 但为 nil(配置变了/解析失败)→ 拒绝服务。
	Monitors *MonitorsConfig
	// UnverifiedMonitorsSHA:监控配置没核对过时它的摘要(monitorConfigDigest 前 16 位),拼进拒绝服务的报错,
	// 网关 worker 日志里直接看得到是哪份配置变了(2026-11-19 谷歌换配置后静默停服一个多小时)。
	UnverifiedMonitorsSHA string
}

// knownGuidelinesTemplates:guidelines 实验模板 sha256 → 展开结果。模板一变就不认(拒绝服务),
// 需要重新从线上抓包取展开结果再登记。
var knownGuidelinesTemplates = map[string]*string{
	// 2026-11-17 线上 hydrogen 全系(58 条请求展开结果唯一)
	"332984e33c92efa8de5ad75ab0fe5391ae4955263ffde60512551f4bc4cbedff": &guidelinesHydrogen,
}

type experimentValue struct {
	StringValue *string `json:"stringValue"`
	BoolValue   *bool   `json:"boolValue"`
}

// classifyExperiments 按模型自己的实验与它引用的共享实验,得出 agy-wire 要怎么处理该模型。
func classifyExperiments(own map[string]experimentValue, shared []map[string]experimentValue) (guidelines string, tmplUnknown, needsMonitors bool, monitorsCfg string) {
	for k, v := range own {
		if !strings.HasPrefix(k, "template__") {
			continue
		}
		if k == "template__system_prompts__guidelines" && v.StringValue != nil {
			sum := sha256.Sum256([]byte(*v.StringValue))
			if g, ok := knownGuidelinesTemplates[hex.EncodeToString(sum[:])]; ok {
				guidelines = *g
				continue
			}
		}
		tmplUnknown = true
	}
	allow := false
	if v, ok := own["allow-experimental-monitors"]; ok && v.BoolValue != nil && *v.BoolValue {
		allow = true
	}
	hasConfig := false
	for _, sh := range shared {
		if v, ok := sh["allow-experimental-monitors"]; ok && v.BoolValue != nil && *v.BoolValue {
			allow = true
		}
		for k, v := range sh {
			if strings.HasSuffix(k, "-monitors-config") {
				hasConfig = true
				if v.StringValue != nil {
					monitorsCfg = *v.StringValue
				}
			}
		}
	}
	return guidelines, tmplUnknown, allow && hasConfig, monitorsCfg
}

// Catalog 是解析后的模型目录。
type Catalog struct {
	Models       map[string]ModelInfo
	Groups       map[string]ModelGroup
	DefaultModel string
	AgentModels  []string // ACP availableModels 的顺序(agentModelSorts,去掉 -disabled)
	PaidTier     map[string]string
}

type catalogWire struct {
	Models map[string]struct {
		DisplayName     string   `json:"displayName"`
		Model           string   `json:"model"`
		MaxTokens       int64    `json:"maxTokens"`
		MaxOutputTokens int64    `json:"maxOutputTokens"`
		ThinkingLevel   int      `json:"thinkingLevel"`
		ThinkingBudget  int64    `json:"thinkingBudget"`
		APIProvider     string   `json:"apiProvider"`
		ModelProvider   string   `json:"modelProvider"`
		ExperimentIDs   []string `json:"modelExperimentIds"`
		Experiments     struct {
			Experiments map[string]experimentValue `json:"experiments"`
		} `json:"modelExperiments"`
	} `json:"models"`
	SharedExperiments map[string]struct {
		Experiments map[string]experimentValue `json:"experiments"`
	} `json:"sharedModelExperiments"`
	DefaultAgentModelID string                `json:"defaultAgentModelId"`
	GroupedModels       map[string]ModelGroup `json:"groupedModels"`
	AgentModelSorts     []struct {
		Groups []struct {
			ModelIDs []string `json:"modelIds"`
		} `json:"groups"`
	} `json:"agentModelSorts"`
}

func parseCatalog(raw []byte) (*Catalog, error) {
	var w catalogWire
	if err := json.Unmarshal(raw, &w); err != nil {
		return nil, err
	}
	c := &Catalog{Models: map[string]ModelInfo{}, Groups: map[string]ModelGroup{}, DefaultModel: w.DefaultAgentModelID}
	for id, group := range w.GroupedModels {
		group.ID = id
		c.Groups[id] = group
	}
	parsedMonitors := map[string]*MonitorsConfig{}
	for id, m := range w.Models {
		var shared []map[string]experimentValue
		for _, eid := range m.ExperimentIDs {
			if sh, ok := w.SharedExperiments[eid]; ok {
				shared = append(shared, sh.Experiments)
			}
		}
		g, tmpl, mon, monCfg := classifyExperiments(m.Experiments.Experiments, shared)
		info := ModelInfo{ID: id, DisplayName: m.DisplayName, Enum: m.Model, MaxTokens: m.MaxTokens,
			MaxOutputTokens: m.MaxOutputTokens, ThinkingLevel: m.ThinkingLevel, ThinkingBudget: m.ThinkingBudget,
			APIProvider: m.APIProvider, ModelProvider: m.ModelProvider,
			TemplateOverride: tmpl, Guidelines: g, NeedsMonitors: mon}
		if mon {
			if cached, ok := parsedMonitors[monCfg]; ok {
				info.Monitors = cached
			} else {
				info.Monitors = parseMonitorsConfig(monCfg)
				parsedMonitors[monCfg] = info.Monitors
			}
			if info.Monitors == nil {
				info.UnverifiedMonitorsSHA = monitorConfigDigest(monCfg)[:16]
			}
		}
		c.Models[id] = info
	}
	for _, s := range w.AgentModelSorts {
		for _, g := range s.Groups {
			for _, id := range g.ModelIDs {
				if len(id) > 9 && id[len(id)-9:] == "-disabled" {
					continue
				}
				c.AgentModels = append(c.AgentModels, id)
			}
		}
		break
	}
	return c, nil
}

// 控制面节奏(2026-12-09/10 官方 agy 1.5.27 ACP 抓包,正常 Ultra 号;见 .claude-work/agy-1527-handoff
// 与 agy-1527-idle 的 30 分钟空闲长样本):
//   - 进程起来后**什么都不发**,收到 initialize 才开始(冷启动静置 180s 零请求);60s 节拍在 initialize
//     时就建好,第一个请求要再等 0.4~2.3s(本地初始化),见 pace.go 的 paceInit;
//   - 启动(1.5.28,12-10 抓包):userinfo → loadCodeAssist → fetchAvailableModels 一条链(目录比 1.5.27 提前);
//     目录还在路上时发额度,随后 fetchAdminControls / listExperiments / fetchUserInfo 依次重叠发出;头像在
//     userinfo 回来后由独立协程拉。先后由网络延迟决定,每次启动都不一样。
//     (1.5.27 是 userinfo → load → 额度 → listExperiments 一条链,之后 admin / 目录 / userInfo 并发。)
//   - 这几个都回来后发 **1 次 fetchConfig**(1.6.0 起;1.5.28~1.5.32 正常 200 是 2 次),发出后 session/new 才回包;
//   - 之后每 60s 一次 fetchConfig,相位从 initialize 起算(长样本 25 拍全是 60.000s±6ms),会话关掉后照发;
//   - **目录刷新锁在 fetchConfig 节拍上**:第 6/12/18/24/30 拍的 fetchConfig 回来后约 0.3~1.4s,成对发
//     loadCodeAssist + fetchAvailableModels(先后不定;1.5.28 两个重叠发出,1.5.27 是一个回来再发另一个)。间隔 357.5~361.1s 不累积
//     漂移,说明是跟着 60s 节拍走,而不是自己一个 360s 定时器;关掉会话后照发;
//   - listExperiments、额度、userinfo、fetchUserInfo、fetchAdminControls 只在启动发,**不再周期发**。
//   - fetchConfig 回 403(号池 IDE 令牌缺 aicode 授权)的号走另一条路:启动只发 1 份,节拍上改发
//     listExperiments,见 cfgfallback.go(2026-12-13 官方 1.5.30 PRO 号抓包)。
//   - 节拍上的目录刷新按缓存年龄判:到拍时目录已超过 5 拍(300s)才刷。空闲时就是第 6/12/18… 拍;
//     使用中刚按 300s 过期刷过的,这一拍就不再刷(1.5.30 抓包:使用中 312s/319s 刚刷过,第 6 拍 368s 只发节拍请求)。
//
// 旧版(1.5.9~1.5.23,golden 21 分钟空闲实测)是 listExperiments 每 60s、fetchConfig 启动连发 2 次;
// 1.5.27 已经不这样了,我们 12-09 前仍按旧节奏发,是号池整批被识别的嫌疑之一(全天候、与对话量无关)。
//
// 使用中目录缓存超过 300s 即后台成对刷新(1.5.9 实测;1.5.27 的样本里对话都在刷新后 1 分钟内,
// 没法确认,保持原样)。
const (
	cacheFresh = 300 * time.Second
	// catalogEveryTicks:每多少拍 fetchConfig 跟一次目录刷新(6 × 60s = 360s)。
	catalogEveryTicks = 6
)

// fetchConfigEvery:initialize 之后 fetchConfig 的周期(精确 60s,不加抖动)。是变量只为测试能调短;
// 改它的测试都不能标 t.Parallel()。
var fetchConfigEvery = 60 * time.Second

const fetchConfigURL = "https://aicode.googleapis.com/v1alpha:fetchConfig"

type ctrlState struct {
	mu          sync.Mutex
	catalog     *Catalog
	lastRefresh time.Time // 最近一次目录请求**开始**的时刻(使用中 300s 过期判定用)
	lastPairTry time.Time // 最近一次成对刷新开始的时刻,不论成败(节拍上的刷新据此限频,失败也隔满 5 拍再试)
	lcaRaw      []byte    // 最近一次 200 的 loadCodeAssist 原文(`_wire/quota` 用,不额外打上游)
	quotaRaw    []byte    // 启动时那次 retrieveUserQuotaSummary 的原文(`_wire/quota` 只读它,不重查)
	quotaAt     time.Time // quotaRaw 的获取时刻
	ready       chan struct{}
	readyOnce   sync.Once
	refreshing  bool
	startOnce   sync.Once // 控制面只在第一次 initialize 时启动
	// cfgForbidden:fetchConfig 回过 403,走 listExperiments 退路(见 cfgfallback.go)。
	cfgForbidden atomic.Bool
}

// startControlPlane 在收到 initialize 时调用(只生效一次):按 1.5.28 的机制发启动请求,
// 再按 60s 节拍发 fetchConfig、每 6 拍跟一次目录刷新。
func (d *Daemon) startControlPlane(ctx context.Context) {
	cs := &d.ctrl
	cs.startOnce.Do(func() {
		if cs.ready == nil {
			cs.ready = make(chan struct{})
		}
		d.loadCfgForbidden()
		// 节拍器在 initialize 这一刻建,相位才和官方一致(长样本:节拍 = initialize 回包 + 0.02s)。
		start, every := time.Now(), fetchConfigEvery // 周期只在这里读一次(测试会改这个包级变量)
		cfgTick := time.NewTicker(every)
		go d.runControlPlane(ctx, cfgTick, start, every)
	})
}

func (d *Daemon) runControlPlane(ctx context.Context, cfgTick *time.Ticker, start time.Time, every time.Duration) {
	defer cfgTick.Stop()
	d.runStartup(ctx)
	for {
		select {
		case <-ctx.Done():
			return
		case <-cfgTick.C:
			d.beatCall(ctx)
			// 第几拍按墙钟算,不按收到几个 tick 算:time.Ticker 只缓冲 1 拍,某拍处理超过 60s
			// 就会丢拍。目录年龄按这一拍的名义时刻算,tick 晚到几毫秒也不会让第 11 拍误刷。
			beat := beatIndex(time.Since(start), every)
			at := start.Add(time.Duration(beat) * every)
			// 启动时目录没拿到(还没放行):下一拍就补,不必等满 6 拍(期间 session/new 都在等)。
			if d.catalogStaleAt(at, every) || !d.hasCatalog() {
				d.sleepPace(ctx, pacePair)
				d.refreshCatalogPair(ctx)
			}
		}
	}
}

// catalogStaleAt 到 at 这一拍时目录是否已超过 5 拍(catalogEveryTicks-1 拍,300s)没刷新。
// lastRefresh 记的是目录请求开始的时刻:启动目录在节拍起点后 1~3s 才发,所以第 5 拍差一点不到、
// 第 6 拍才刷;刷新又在拍后 pacePair 才开始,下一轮同样落在第 12 拍。
func (d *Daemon) catalogStaleAt(at time.Time, every time.Duration) bool {
	cs := &d.ctrl
	cs.mu.Lock()
	last := cs.lastRefresh
	if cs.lastPairTry.After(last) {
		last = cs.lastPairTry
	}
	cs.mu.Unlock()
	return last.IsZero() || at.Sub(last) > time.Duration(catalogEveryTicks-1)*every
}

// beatIndex 距节拍起点 elapsed 时是第几拍(四舍五入,容忍几百毫秒的调度抖动)。
func beatIndex(elapsed, every time.Duration) int {
	return int((elapsed + every/2) / every)
}

func (d *Daemon) hasCatalog() bool {
	cs := &d.ctrl
	cs.mu.Lock()
	defer cs.mu.Unlock()
	return cs.catalog != nil
}

// runStartup 启动那一串请求(1.5.28 机制,见上面的节奏说明)。
func (d *Daemon) runStartup(ctx context.Context) {
	cs := &d.ctrl
	project := []byte(`{"project":"` + Project + `"}`)
	cs.mu.Lock()
	cs.refreshing = true // 启动期间别让 touchCatalog 另起一轮目录刷新
	cs.mu.Unlock()
	defer func() {
		cs.mu.Lock()
		cs.refreshing = false
		cs.mu.Unlock()
	}()

	d.sleepPace(ctx, paceInit)
	if picture := d.callUserinfo(ctx); picture != "" {
		go func() {
			d.sleepPace(ctx, paceAvatar)
			_, _, _ = d.anonGet(ctx, picture)
		}()
	}
	d.sleepPace(ctx, paceLCA)
	paid := d.callLoadCodeAssist(ctx)

	// 目录紧跟 loadCodeAssist;额度在目录还在路上时就发,随后管理 / 实验 / 用户信息依次重叠发出。
	var wg sync.WaitGroup
	launch := func(step paceStep, call func(context.Context)) {
		sctx, sent := withSentSignal(ctx)
		wg.Add(1)
		go func() {
			defer wg.Done()
			call(sctx)
		}()
		waitSent(ctx, sent)
		if step >= 0 {
			d.sleepPace(ctx, step)
		}
	}
	d.sleepPace(ctx, paceChain)
	launch(paceQuota, func(c context.Context) {
		catStart := time.Now()
		if d.callFetchCatalog(c, paid, false) {
			cs.mu.Lock()
			cs.lastRefresh = catStart
			cs.mu.Unlock()
		}
	})
	launch(paceFanout, func(c context.Context) {
		if _, err := d.fetchQuotaSummary(c); err != nil {
			log.Printf("启动额度查询失败(`_wire/quota` 暂无数据,不补查): %v", err)
		}
	})
	launch(paceFanoutTail, func(c context.Context) {
		_, _, _ = d.controlCall(c, "POST", Endpoint+"/v1internal:fetchAdminControls", project, true)
	})
	launch(-1, func(c context.Context) {
		_, _, _ = d.controlCall(c, "POST", Endpoint+"/v1internal:listExperiments", project, true)
	})
	launch(-1, func(c context.Context) {
		_, _, _ = d.controlCall(c, "POST", Endpoint+"/v1internal:fetchUserInfo", project, true)
	})
	wg.Wait()

	// 全部回来后发一份 fetchConfig(1.6.0 起),写出后再放行;403 退路也是 1 份。
	d.sleepPace(ctx, paceConfig)
	var sents []<-chan struct{}
	for k := 0; k < d.startupConfigCount(); k++ {
		cfgCtx, sent := withSentSignal(ctx)
		sents = append(sents, sent)
		go d.fetchConfig(cfgCtx)
	}
	for _, sent := range sents {
		waitSent(ctx, sent)
	}
	d.sleepPace(ctx, paceReady)
	d.markReadyIfCatalog()
}

// callUserinfo 发 oauth2 userinfo,返回头像地址(拿不到为空)。
func (d *Daemon) callUserinfo(ctx context.Context) string {
	b, code, err := d.controlCall(ctx, "GET", "https://www.googleapis.com/oauth2/v2/userinfo", nil, false)
	if err != nil || code != 200 {
		return ""
	}
	var u struct {
		Picture string `json:"picture"`
	}
	_ = json.Unmarshal(b, &u)
	return u.Picture
}

// markReadyIfCatalog 目录已经有了就放行等目录的调用(session/new、对话、`_wire/quota`)。
// 启动时目录没拿到的话不放行,等之后的目录刷新成功再放行。
func (d *Daemon) markReadyIfCatalog() {
	cs := &d.ctrl
	cs.mu.Lock()
	have := cs.catalog != nil
	cs.mu.Unlock()
	if have {
		cs.readyOnce.Do(func() { close(cs.ready) })
	}
}

// callLoadCodeAssist 发一次 loadCodeAssist,200 时缓存原文并返回付费档位信息。
func (d *Daemon) callLoadCodeAssist(ctx context.Context) map[string]string {
	cs := &d.ctrl
	b, code, err := d.controlCall(ctx, "POST", Endpoint+"/v1internal:loadCodeAssist", []byte(`{"metadata":{"ideType":"ANTIGRAVITY"}}`), true)
	if err != nil {
		log.Printf("loadCodeAssist 失败: %v", err)
		return nil
	}
	if code != 200 {
		return nil
	}
	cs.mu.Lock()
	cs.lcaRaw = b
	cs.mu.Unlock()
	return paidFromLCA(b)
}

// paidFromLCA 从 loadCodeAssist 原文里取付费档位(没有则 nil)。
func paidFromLCA(b []byte) map[string]string {
	var l struct {
		PaidTier map[string]any `json:"paidTier"`
	}
	if len(b) == 0 || json.Unmarshal(b, &l) != nil || l.PaidTier == nil {
		return nil
	}
	paid := map[string]string{}
	for _, k := range []string{"name", "id", "upgradeSubscriptionUri"} {
		if v, ok := l.PaidTier[k].(string); ok {
			paid[k] = v
		}
	}
	return paid
}

// callFetchCatalog 发一次 fetchAvailableModels,解析成功后替换目录,返回是否成功。`release` 为 true
// 时顺带放行等目录的调用(启动序列和成对刷新都传 false,自己挑放行时机)。
func (d *Daemon) callFetchCatalog(ctx context.Context, paid map[string]string, release bool) bool {
	cs := &d.ctrl
	b, code, err := d.controlCall(ctx, "POST", Endpoint+"/v1internal:fetchAvailableModels", []byte(`{"project":"`+Project+`"}`), true)
	if err != nil || code != 200 {
		log.Printf("fetchAvailableModels 失败: code=%d err=%v", code, err)
		return false
	}
	cat, err := parseCatalog(b)
	if err != nil {
		log.Printf("模型目录解析失败: %v", err)
		return false
	}
	cat.PaidTier = paid
	cs.mu.Lock()
	cs.catalog = cat
	cs.mu.Unlock()
	if release {
		cs.readyOnce.Do(func() { close(cs.ready) })
	}
	return true
}

// refreshCatalogPair 成对刷新 loadCodeAssist + fetchAvailableModels。1.5.28 两个请求重叠发出(先发的随机,
// 相隔几十毫秒,不等前一个回来;1.5.27 是一个回来再发另一个)。目录用上一次 loadCodeAssist 的档位,
// 这次的 loadCodeAssist 回来后再换成新的;整对做完才放行。
func (d *Daemon) refreshCatalogPair(ctx context.Context) {
	cs := &d.ctrl
	cs.mu.Lock()
	if cs.refreshing {
		cs.mu.Unlock()
		return
	}
	cs.refreshing = true
	prevLCA := cs.lcaRaw
	cs.mu.Unlock()
	start := time.Now()
	cs.mu.Lock()
	cs.lastPairTry = start
	cs.mu.Unlock()
	var ok bool
	var paid map[string]string
	defer func() {
		cs.mu.Lock()
		cs.refreshing = false
		if ok {
			cs.lastRefresh = start // 失败不推后过期时钟,让使用中的刷新能尽早重试
		}
		cs.mu.Unlock()
		d.markReadyIfCatalog()
	}()
	var wg sync.WaitGroup
	catalog := func(c context.Context) { ok = d.callFetchCatalog(c, paidFromLCA(prevLCA), false) }
	lca := func(c context.Context) { paid = d.callLoadCodeAssist(c) }
	first, second := catalog, lca
	if pairLCAFirst() {
		first, second = lca, catalog
	}
	sctx, sent := withSentSignal(ctx)
	wg.Add(2)
	go func() { defer wg.Done(); first(sctx) }()
	waitSent(ctx, sent)
	d.sleepPace(ctx, pacePairGap)
	go func() { defer wg.Done(); second(ctx) }()
	wg.Wait()
	if paid != nil {
		d.setCatalogPaid(paid)
	}
}

// setCatalogPaid 换掉当前目录的付费档位(复制一份再换,不改别人手里的旧目录)。
func (d *Daemon) setCatalogPaid(paid map[string]string) {
	cs := &d.ctrl
	cs.mu.Lock()
	defer cs.mu.Unlock()
	if cs.catalog == nil {
		return
	}
	c := *cs.catalog
	c.PaidTier = paid
	cs.catalog = &c
}

// touchCatalog 在使用时调用:缓存超过 300s 则后台刷新(stale-while-revalidate)。
func (d *Daemon) touchCatalog() {
	cs := &d.ctrl
	cs.mu.Lock()
	stale := time.Since(cs.lastRefresh) >= cacheFresh && !cs.lastRefresh.IsZero()
	cs.mu.Unlock()
	if stale {
		go d.refreshCatalogPair(d.ctx)
	}
}

// Catalog 等待首次目录就绪后返回当前目录。
func (d *Daemon) Catalog(ctx context.Context) (*Catalog, error) {
	select {
	case <-d.ctrl.ready:
	case <-ctx.Done():
		return nil, ctx.Err()
	case <-time.After(60 * time.Second):
		return nil, ErrAuth
	}
	d.ctrl.mu.Lock()
	defer d.ctrl.mu.Unlock()
	return d.ctrl.catalog, nil
}
