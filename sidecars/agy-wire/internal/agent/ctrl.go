package agent

import (
	"context"
	"crypto/sha256"
	"encoding/hex"
	"encoding/json"
	"log"
	"strings"
	"sync"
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
	DefaultAgentModelID string `json:"defaultAgentModelId"`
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
	c := &Catalog{Models: map[string]ModelInfo{}, DefaultModel: w.DefaultAgentModelID}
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

// 控制面节奏(golden 21 分钟空闲实测):
//   - listExperiments 严格每 60s;
//   - loadCodeAssist + fetchAvailableModels 成对,缓存 300s:使用中过期即后台刷新,完全空闲每 360s;
//   - 其余(userinfo、头像、fetchAdminControls、fetchUserInfo、额度、fetchConfig×2)只在启动发。
const (
	experimentsEvery = 60 * time.Second
	cacheFresh       = 300 * time.Second
	idleRefreshEvery = 360 * time.Second
	// minRefreshWait:定时器最短间隔(刷新进行中时 lastRefresh 已是新值,不会空转;这里只防 0 间隔)。
	minRefreshWait = time.Second
	// quotaCacheFresh:`_wire/quota` 复用最近一次额度汇总的时长。真 agy 只在启动时查一次额度,
	// 网关每 4~5 分钟要一次,缓存 10 分钟把上游频率压到 ≤ 每 10 分钟一次。
	quotaCacheFresh = 10 * time.Minute
)

// untilIdleRefresh 距下一次空闲刷新还要多久(最短 minRefreshWait)。
func (cs *ctrlState) untilIdleRefresh(now time.Time) time.Duration {
	cs.mu.Lock()
	last := cs.lastRefresh
	cs.mu.Unlock()
	if left := idleRefreshEvery - now.Sub(last); left > minRefreshWait {
		return left
	}
	return minRefreshWait
}

type ctrlState struct {
	mu          sync.Mutex
	catalog     *Catalog
	lastRefresh time.Time  // 最近一次目录刷新**开始**的时刻(load→load 间隔才能卡在 360s)
	lcaRaw      []byte     // 最近一次 200 的 loadCodeAssist 原文(`_wire/quota` 用,不额外打上游)
	quotaRaw    []byte     // 最近一次 200 的 retrieveUserQuotaSummary 原文
	quotaAt     time.Time  // quotaRaw 的获取时刻
	quotaFetch  sync.Mutex // 串行化 `_wire/quota` 的重查,并发查额度只打一次上游
	ready       chan struct{}
	readyOnce   sync.Once
	refreshing  bool
}

// startControlPlane 照 agy 启动顺序发控制面请求,并起两个定时器。
func (d *Daemon) startControlPlane(ctx context.Context) {
	cs := &d.ctrl
	cs.ready = make(chan struct{})
	go func() {
		project := []byte(`{"project":"` + Project + `"}`)
		var picture string
		var wg sync.WaitGroup
		wg.Add(1)
		go func() {
			defer wg.Done()
			b, code, err := d.controlCall(ctx, "GET", "https://www.googleapis.com/oauth2/v2/userinfo", nil, false)
			if err == nil && code == 200 {
				var u struct {
					Picture string `json:"picture"`
				}
				_ = json.Unmarshal(b, &u)
				picture = u.Picture
			}
		}()
		d.refreshCatalogPair(ctx)
		_, _, _ = d.controlCall(ctx, "POST", Endpoint+"/v1internal:fetchAdminControls", project, true)
		_, _, _ = d.controlCall(ctx, "POST", Endpoint+"/v1internal:listExperiments", project, true)
		wg.Wait()
		if picture != "" {
			_, _, _ = d.anonGet(ctx, picture)
		}
		_, _, _ = d.controlCall(ctx, "POST", Endpoint+"/v1internal:fetchUserInfo", project, true)
		d.fetchQuotaSummary(ctx)
		// 1.5.18 实测:启动发 2 次 fetchConfig(相隔约 1ms),不再发 fetchLicenses(2026-11-26 抓包)。
		_, _, _ = d.controlCall(ctx, "GET", "https://aicode.googleapis.com/v1alpha:fetchConfig", nil, true)
		_, _, _ = d.controlCall(ctx, "GET", "https://aicode.googleapis.com/v1alpha:fetchConfig", nil, true)

		expTick := time.NewTicker(experimentsEvery)
		// 空闲刷新按「上次刷新开始 + 360s」定时(真 agy 实测 358~360s)。以前每 30s 轮询一次,
		// 实测间隔漂到 365~390s(1.5.11 对照报告)。使用中 300s 过期的刷新(touchCatalog)会推后 lastRefresh,
		// 定时器到点发现没到期就按新的到期时刻重设。
		idleTimer := time.NewTimer(cs.untilIdleRefresh(time.Now()))
		defer expTick.Stop()
		defer idleTimer.Stop()
		for {
			select {
			case <-ctx.Done():
				return
			case <-expTick.C:
				_, _, _ = d.controlCall(ctx, "POST", Endpoint+"/v1internal:listExperiments", project, true)
			case <-idleTimer.C:
				if cs.untilIdleRefresh(time.Now()) <= minRefreshWait {
					d.refreshCatalogPair(ctx)
				}
				idleTimer.Reset(cs.untilIdleRefresh(time.Now()))
			}
		}
	}()
}

// refreshCatalogPair 发 loadCodeAssist + fetchAvailableModels(总是成对)。
func (d *Daemon) refreshCatalogPair(ctx context.Context) {
	cs := &d.ctrl
	cs.mu.Lock()
	if cs.refreshing {
		cs.mu.Unlock()
		return
	}
	cs.refreshing = true
	cs.lastRefresh = time.Now()
	cs.mu.Unlock()
	defer func() {
		cs.mu.Lock()
		cs.refreshing = false
		cs.mu.Unlock()
	}()
	var paid map[string]string
	if b, code, err := d.controlCall(ctx, "POST", Endpoint+"/v1internal:loadCodeAssist", []byte(`{"metadata":{"ideType":"ANTIGRAVITY"}}`), true); err == nil && code == 200 {
		cs.mu.Lock()
		cs.lcaRaw = b
		cs.mu.Unlock()
		var l struct {
			PaidTier map[string]any `json:"paidTier"`
		}
		if json.Unmarshal(b, &l) == nil && l.PaidTier != nil {
			paid = map[string]string{}
			for _, k := range []string{"name", "id", "upgradeSubscriptionUri"} {
				if v, ok := l.PaidTier[k].(string); ok {
					paid[k] = v
				}
			}
		}
	} else if err != nil {
		log.Printf("loadCodeAssist 失败: %v", err)
	}
	b, code, err := d.controlCall(ctx, "POST", Endpoint+"/v1internal:fetchAvailableModels", []byte(`{"project":"`+Project+`"}`), true)
	if err != nil || code != 200 {
		log.Printf("fetchAvailableModels 失败: code=%d err=%v", code, err)
		return
	}
	cat, err := parseCatalog(b)
	if err != nil {
		log.Printf("模型目录解析失败: %v", err)
		return
	}
	cat.PaidTier = paid
	cs.mu.Lock()
	cs.catalog = cat
	cs.mu.Unlock()
	cs.readyOnce.Do(func() { close(cs.ready) })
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
