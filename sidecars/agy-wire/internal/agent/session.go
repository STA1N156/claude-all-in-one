package agent

import (
	"context"
	"crypto/rand"
	"encoding/hex"
	"encoding/json"
	"fmt"
	"os"
	"strings"
	"sync"

	"agywire/internal/ids"
	"agywire/internal/mcpc"
	"agywire/internal/schema"
)

// Session 对应 agy 的一个 cascade(对话)。
type Session struct {
	ID         string // = cascade_id = ACP sessionId
	Trajectory string
	Cwd        string
	AppendText string

	MCPServer string
	mcp       *mcpc.Client
	MCPTools  []schema.MCPTool
	MCPLazy   bool

	mu             sync.Mutex
	ModelID        string
	announcedModel string // 上次在 USER_SETTINGS_CHANGE 里报过的模型显示名("" = None)
	Contents       []Content
	Steps          int // 轨迹 step 数(用户输入、模型回复、每个工具结果各算一步)
	ModelCalls     int
	lastUsage      int64
	lastExecID     string
	prompts        int
	titled         bool
	traj           []trajStep // agy 内部轨迹(监控用;下标 = 步骤号)
	used           UsedLabels // labels used_* 标记,按本会话用过的模型累积

	// cancel 单独加锁:sessionPrompt 整个回合持有 mu,cancel 若也拿 mu 会被卡到回合结束才生效。
	cancelMu sync.Mutex
	cancel   context.CancelFunc
}

func (s *Session) setCancel(c context.CancelFunc) {
	s.cancelMu.Lock()
	s.cancel = c
	s.cancelMu.Unlock()
}

func (s *Session) cancelTurn() {
	s.cancelMu.Lock()
	if s.cancel != nil {
		s.cancel()
	}
	s.cancelMu.Unlock()
}

type mcpServerParam struct {
	Name    string `json:"name"`
	Type    string `json:"type"`
	URL     string `json:"url"`
	Headers []struct {
		Name  string `json:"name"`
		Value string `json:"value"`
	} `json:"headers"`
}

type sessionNewParams struct {
	SessionID  string           `json:"sessionId"`
	Cwd        string           `json:"cwd"`
	MCPServers []mcpServerParam `json:"mcpServers"`
	Meta       struct {
		Antigravity struct {
			SystemPrompt struct {
				Append string `json:"append"`
			} `json:"systemPrompt"`
			EagerMCPServers []string `json:"eagerMcpServers"`
		} `json:"antigravity"`
	} `json:"_meta"`
}

func randHex(n int) string {
	b := make([]byte, n)
	_, _ = rand.Read(b)
	return hex.EncodeToString(b)
}

// mcpEverRegistered:本进程是否注册过任何 MCP 服务器(golden:注册过之后,无工具会话也带资源工具)。
func (d *Daemon) mcpEverRegistered() bool {
	d.mu.Lock()
	defer d.mu.Unlock()
	return len(d.mcpServers) > 0
}

// mcpServerName 照 agy:进程内第一次注册的同名服务器保留原名,之后的加 _<8 位十六进制> 后缀。
func (d *Daemon) mcpServerName(name string) string {
	d.mu.Lock()
	defer d.mu.Unlock()
	n := d.mcpServers[name]
	d.mcpServers[name] = n + 1
	if n == 0 {
		return name
	}
	// 仅离线差分回放用:按顺序指定后缀,使回放回包里的工具名能对上(生产不设此变量)
	if q := os.Getenv("AGY_WIRE_TEST_MCP_SUFFIXES"); q != "" {
		parts := strings.Split(q, ",")
		if d.testSuffixIdx < len(parts) {
			sfx := parts[d.testSuffixIdx]
			d.testSuffixIdx++
			return name + "_" + sfx
		}
	}
	return name + "_" + randHex(4)
}

// wireMCPServerName:协议模式注册 MCP 服务器时用。走 ACP 的真 agy 在网关预热会话里就把原名占掉了,
// 之后每个真实会话都是 `c_<8hex>`;wire 进程刚起、第一个请求就是 wire chat 时会拿到光秃秃的 `c`
// (2026-11-19 1.5.11 对照补跑实测,真 agy 从不出现)。拿到原名就再取一次,补上哈希后缀。
func (d *Daemon) wireMCPServerName(name string) string {
	if n := d.mcpServerName(name); n != name {
		return n
	}
	return d.mcpServerName(name)
}

func (d *Daemon) sessionNew(raw json.RawMessage) (any, error) {
	var p sessionNewParams
	if err := json.Unmarshal(raw, &p); err != nil {
		return nil, err
	}
	cat, err := d.Catalog(d.ctx)
	if err != nil {
		return nil, err
	}
	s := &Session{
		ID:         ids.UUID(),
		Trajectory: ids.UUID(),
		Cwd:        p.Cwd,
		AppendText: p.Meta.Antigravity.SystemPrompt.Append,
		ModelID:    cat.DefaultModel,
	}
	if p.SessionID != "" {
		if !validConversationID(p.SessionID) {
			return nil, fmt.Errorf("sessionId 含非法路径字符")
		}
		s.ID = p.SessionID
	}
	if len(p.MCPServers) > 0 {
		srv := p.MCPServers[0]
		hdr := map[string]string{}
		for _, h := range srv.Headers {
			hdr[h.Name] = h.Value
		}
		c := mcpc.New(srv.URL, hdr)
		ctx, cancel := context.WithTimeout(d.ctx, mcpc.CallTimeout)
		defer cancel()
		if err := c.Initialize(ctx); err != nil {
			return nil, fmt.Errorf("MCP 初始化失败: %w", err)
		}
		tools, err := c.ListTools(ctx)
		if err != nil {
			return nil, fmt.Errorf("MCP tools/list 失败: %w", err)
		}
		s.mcp, s.MCPTools = c, schema.NormalizeMCPTools(tools)
		s.MCPServer = d.mcpServerName(srv.Name)
		s.MCPLazy = !mcpServerEager(p.Meta.Antigravity.EagerMCPServers, srv.Name, s.MCPServer)
		if s.MCPLazy {
			if err := d.writeLazyMCPToolSchemas(s.MCPServer, s.MCPTools); err != nil {
				return nil, fmt.Errorf("MCP lazy 工具 schema 落盘失败: %w", err)
			}
		}
	}
	d.mu.Lock()
	d.sessions[s.ID] = s
	d.mu.Unlock()

	result := d.sessionResult(s, cat)
	// agy 在回复 session/new 之后紧跟两条通知(golden 顺序)
	go func() {
		d.update(s.ID, map[string]any{"sessionUpdate": "available_commands_update", "availableCommands": sessionTemplates().AvailableCommands})
		d.update(s.ID, map[string]any{"sessionUpdate": "usage_update", "used": 0, "size": d.contextSize(cat, s.ModelID)})
	}()
	return result, nil
}

type sessionTmpl struct {
	Modes             json.RawMessage `json:"modes"`
	ConfigOptions     json.RawMessage `json:"configOptions"`
	AvailableCommands json.RawMessage `json:"availableCommands"`
}

func sessionTemplates() sessionTmpl {
	var t sessionTmpl
	_ = json.Unmarshal(sessionTemplatesRaw, &t)
	return t
}

func (d *Daemon) contextSize(cat *Catalog, model string) int64 {
	if m, ok := cat.Models[model]; ok && m.MaxTokens > 0 {
		return m.MaxTokens
	}
	return 1048576
}

func (d *Daemon) sessionResult(s *Session, cat *Catalog) map[string]any {
	var avail []map[string]string
	for _, id := range cat.AgentModels {
		// 第一期不支持的模型不对网关宣告:网关据此不把这类模型派给 wire 号(自然换号)
		if m, ok := cat.Models[id]; ok && !Supported(m) {
			continue
		}
		name := id
		if m, ok := cat.Models[id]; ok && m.DisplayName != "" {
			name = m.DisplayName
		}
		avail = append(avail, map[string]string{"modelId": id, "name": name})
	}
	t := sessionTemplates()
	res := map[string]any{
		"sessionId":     s.ID,
		"models":        map[string]any{"availableModels": avail, "currentModelId": s.ModelID},
		"modes":         t.Modes,
		"configOptions": cat.configOptions(s.ModelID, t.ConfigOptions),
	}
	if cat.PaidTier != nil {
		res["_meta"] = map[string]any{"antigravity": map[string]any{"tier": map[string]string{
			"name": cat.PaidTier["name"], "id": cat.PaidTier["id"], "upgradeUri": cat.PaidTier["upgradeSubscriptionUri"],
		}}}
	}
	return res
}

func (d *Daemon) setSessionModel(s *Session, cat *Catalog, requested string) (json.RawMessage, error) {
	concrete, _, _, model, ok := cat.resolveModel(requested)
	if !ok {
		return nil, catalogMissError(requested)
	}
	if !Supported(model) {
		return nil, unsupportedError(requested, model)
	}
	s.mu.Lock()
	s.ModelID = concrete
	s.mu.Unlock()
	options := cat.configOptions(concrete, sessionTemplates().ConfigOptions)
	d.update(s.ID, map[string]any{"sessionUpdate": "config_option_update", "configOptions": options})
	return options, nil
}

func (d *Daemon) sessionSetModel(raw json.RawMessage) (any, error) {
	var p struct {
		SessionID string `json:"sessionId"`
		ModelID   string `json:"modelId"`
	}
	if err := json.Unmarshal(raw, &p); err != nil {
		return nil, err
	}
	s, err := d.session(p.SessionID)
	if err != nil {
		return nil, err
	}
	cat, err := d.Catalog(d.ctx)
	if err != nil {
		return nil, err
	}
	if _, err := d.setSessionModel(s, cat, p.ModelID); err != nil {
		return nil, err
	}
	return map[string]any{}, nil
}

func (d *Daemon) sessionSetConfigOption(raw json.RawMessage) (any, error) {
	var p struct {
		SessionID string `json:"sessionId"`
		ConfigID  string `json:"configId"`
		Value     string `json:"value"`
	}
	if err := json.Unmarshal(raw, &p); err != nil {
		return nil, err
	}
	s, err := d.session(p.SessionID)
	if err != nil {
		return nil, err
	}
	cat, err := d.Catalog(d.ctx)
	if err != nil {
		return nil, err
	}
	var options json.RawMessage
	switch p.ConfigID {
	case "model":
		options, err = d.setSessionModel(s, cat, p.Value)
	case "thought_level":
		s.mu.Lock()
		current := s.ModelID
		s.mu.Unlock()
		family, _ := cat.familyAndLevel(current)
		group, grouped := cat.Groups[family]
		if !grouped || !group.hasThinkingSuffix(p.Value) {
			return nil, fmt.Errorf("unknown thought level: %s", p.Value)
		}
		options, err = d.setSessionModel(s, cat, family+"-"+p.Value)
	default:
		s.mu.Lock()
		current := s.ModelID
		s.mu.Unlock()
		options = cat.configOptions(current, sessionTemplates().ConfigOptions)
	}
	if err != nil {
		return nil, err
	}
	return map[string]any{"configOptions": options}, nil
}

func (d *Daemon) sessionCancel(raw json.RawMessage) {
	var p struct {
		SessionID string `json:"sessionId"`
	}
	if json.Unmarshal(raw, &p) != nil {
		return
	}
	if s, err := d.session(p.SessionID); err == nil {
		s.cancelTurn()
	}
}

func (d *Daemon) sessionClose(raw json.RawMessage) (any, error) {
	var p struct {
		SessionID string `json:"sessionId"`
	}
	if err := json.Unmarshal(raw, &p); err != nil {
		return nil, err
	}
	d.mu.Lock()
	s := d.sessions[p.SessionID]
	delete(d.sessions, p.SessionID)
	d.mu.Unlock()
	if s != nil {
		s.cancelTurn()
	}
	return map[string]any{}, nil
}

// sessionResume:第一期只恢复本进程内仍在内存里的会话;进程重启后的会话由网关按既有逻辑重铺。
func (d *Daemon) sessionResume(raw json.RawMessage) (any, error) {
	var p sessionNewParams
	if err := json.Unmarshal(raw, &p); err != nil {
		return nil, err
	}
	s, err := d.session(p.SessionID)
	if err != nil {
		return nil, err
	}
	cat, err := d.Catalog(d.ctx)
	if err != nil {
		return nil, err
	}
	return d.sessionResult(s, cat), nil
}
