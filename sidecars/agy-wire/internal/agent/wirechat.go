package agent

import (
	"context"
	"crypto/rand"
	"encoding/binary"
	"encoding/json"
	"errors"
	"fmt"
	"log"
	"os"
	"path/filepath"
	"strconv"
	"strings"
	"time"

	"agywire/internal/ids"
	"agywire/internal/schema"
)

// 协议模式 v2(`_wire/chat`):网关把整理好的整段对话交给 agy-wire。
//   - 有这段对话的记录、且客户端历史与记录前缀一致 → 只追加新内容(工具结果 / 新用户输入),
//     发给谷歌的历史和 agy 连续跑下来逐字节一致;
//   - 无记录或历史分叉 → 新开 cascade,把客户端历史按 agy 记录轨迹的规则结构化直译一次发完
//     (用户 2026-11-17 选定);当前轮里缺有效签名的工具调用改成文字,避免谷歌拒收。
//   - 工具调用不走 MCP:模型调用即返回给网关翻译成客户端 tool_use;结果在下一个请求里写回。
//     安全监控照 agy 的 pre-tool 顺序:第 1 个调用返回前监控,第 2..n 个在结果回来、写回前依次监控。

type wireContentItem struct {
	Type     string `json:"type"`
	Text     string `json:"text,omitempty"`
	Data     string `json:"data,omitempty"`
	MimeType string `json:"mimeType,omitempty"`
}

type wireToolUse struct {
	ID    string          `json:"id"`
	Name  string          `json:"name"` // MCP 工具短名(已清洗)或内置工具名
	Input json.RawMessage `json:"input"`
}

type wireResult struct {
	ID      string            `json:"id"`
	Content []wireContentItem `json:"content"`
	IsError bool              `json:"isError"`
}

// wireCallMeta 随签名一起经客户端往返:恢复原始参数(toolSummary)和谷歌的调用 id。
type wireCallMeta struct {
	Summary string `json:"s,omitempty"`
	GemID   string `json:"g,omitempty"`
}

type wireTurn struct {
	Kind      string                  `json:"kind"` // user / assistant / results
	FP        string                  `json:"fp"`
	Text      string                  `json:"text"`
	Images    []InlineData            `json:"images"`
	Thinking  string                  `json:"thinking"`
	Signature string                  `json:"signature"`
	CallMeta  map[string]wireCallMeta `json:"callMeta"`
	ToolUses  []wireToolUse           `json:"toolUses"`
	Results   []wireResult            `json:"results"`
}

type wireChatParams struct {
	RouteID   string           `json:"routeId"`
	Conv      string           `json:"conv"`
	Model     string           `json:"model"`
	Cwd       string           `json:"cwd"`
	Append    string           `json:"append"`
	Tools     []schema.MCPTool `json:"tools"`
	ToolsFP   string           `json:"toolsFp"`
	Turns     []wireTurn       `json:"turns"`
	DenyTools bool             `json:"denyTools"`
	DenyReply string           `json:"denyReply"`
	// BuiltinOK:网关这一轮能翻译成客户端工具的 agy 内置工具名。nil = 旧网关没传,
	// 按旧行为一律交给网关;非 nil 时不在表里的内置调用当场写回错误,不交给网关丢弃。
	BuiltinOK *[]string `json:"builtinOk"`
	// SuspectBlock:网关记得这段对话上一轮已在本号把通用 429 重试撞满(见网关 gw-agy prompt_suspect)。
	// 为 true 时连续 promptBlockMinFails 次通用 429 就判内容拦截,不再等「同号同模型有别人被接受」。
	SuspectBlock bool `json:"suspectBlock"`
}

type wireToolCallOut struct {
	ID      string          `json:"id"`
	Name    string          `json:"name"`
	Input   json.RawMessage `json:"input"`
	Builtin bool            `json:"builtin"`
}

const wireMaxDeniedRounds = 6

// wireMaxEmptyRetries:模型一次生成什么都没给(无正文、无工具调用)时,同一请求最多再生成几次。
// 2026-11-23 实测 hydrogen 在新开 / 重建 cascade 的那一轮约 1%~1.8% 空回复,原样交回客户端
// 就是「模型突然不回复」;官方 agy 有 RETRY_REASON_MODEL_CORRECTABLE / REGENERATE。
const wireMaxEmptyRetries = 2

// wireMaxBadToolRounds:模型调了不存在 / 客户端没有的工具时,当场写回错误让它改正的最多轮数。
const wireMaxBadToolRounds = 2

// wireError 带上重试次数,网关据此决定「重试后的 429 降级为过载」。
type wireError struct {
	err      error
	attempts int
}

func (e *wireError) Error() string {
	return fmt.Sprintf("%s [attempts=%d]", e.err.Error(), e.attempts)
}

// Unwrap 让 dispatch 能透过包装找到 *APIError,把 GatewayHint(额度重置时刻、通用 429 连续次数)
// 附给网关。2026-11-29 之前没有 Unwrap,协议模式的错误从来没带上这些提示。
func (e *wireError) Unwrap() error { return e.err }

// wireQueueWait 同一段对话的请求最多排队多久,超过就另开通道(见 wireChat)。
var wireQueueWait = 10 * time.Second

func (d *Daemon) wireChat(raw json.RawMessage) (any, error) {
	var p wireChatParams
	if err := json.Unmarshal(raw, &p); err != nil {
		return nil, err
	}
	if p.Conv == "" || p.RouteID == "" || len(p.Turns) == 0 {
		return nil, errors.New("_wire/chat 参数不全")
	}
	// 先登记取消再排队:同一段对话的上一轮卡在上游时,客户端重发的请求会在锁上排队,
	// 客户端走了网关发 _wire/cancel,排队中的请求要能直接退出,不能轮到了再去打上游。
	ctx, cancel := context.WithCancel(d.ctx)
	ctx = withRawParams(ctx, raw)
	if p.SuspectBlock {
		ctx = withSuspectBlock(ctx)
	}
	d.wire.setCancel(p.RouteID, cancel)
	defer func() { cancel(); d.wire.setCancel(p.RouteID, nil) }()

	cat, err := d.Catalog(ctx)
	if err != nil {
		if ctx.Err() != nil {
			return nil, &wireError{err: context.Canceled, attempts: 1}
		}
		return nil, err
	}
	d.touchCatalog()
	model, ok := cat.Models[p.Model]
	if !ok {
		return nil, fmt.Errorf("unknown model: %s", p.Model)
	}
	if !Supported(model) {
		return nil, unsupportedError(p.Model, model)
	}

	// 同一段对话的上一轮还在跑(常见于上一轮卡在谷歌、客户端超时重发)时最多排队
	// wireQueueWait;等不到就另开一条新通道,按结构化接手把完整历史发出去,不再干等。
	// 每个请求都自带完整历史,结果正确;代价只是这一轮少吃一些缓存。
	n := d.wire.begin(p.Conv)
	waitStart := time.Now()
	acqCtx, acqCancel := context.WithTimeout(ctx, wireQueueWait)
	release, err := d.wire.acquire(acqCtx, p.Conv)
	acqCancel()
	detached := false
	if err != nil {
		if ctx.Err() != nil {
			log.Printf("协议模式对话: 排队等同会话上一轮时客户端已取消,放弃 waited_ms=%d", time.Since(waitStart).Milliseconds())
			return nil, &wireError{err: context.Canceled, attempts: 1}
		}
		detached = true
	} else {
		defer release()
		if w := time.Since(waitStart); w > time.Second {
			log.Printf("协议模式对话: 等同会话上一轮 waited_ms=%d", w.Milliseconds())
		}
	}

	var cv *wireConv
	mode := "continue"
	why := ""
	if detached {
		mode, why = "detached", fmt.Sprintf("queue_busy(waited_ms=%d)", time.Since(waitStart).Milliseconds())
		cv = d.wireRebuild(&p, model)
	} else {
		if st := d.wire.load(p.Conv); st != nil {
			if why = wireContinueBlocker(st, &p); why == "" {
				cv = st.clone()
			}
		}
		if cv != nil {
			if n := wireRemapToolIDs(cv, &p); n > 0 {
				why = fmt.Sprintf("tool_ids_remapped(%d)", n)
			}
			d.markMCPRegistered(cv.MCPServer)
			if err := d.wireApplyContinue(ctx, cv, &p, model); err != nil {
				return nil, err
			}
		} else {
			mode = "rebuild"
			if d.wire.load(p.Conv) == nil {
				mode = "new"
			}
			cv = d.wireRebuild(&p, model)
		}
	}
	log.Printf("协议模式对话: mode=%s turns=%d steps=%d why=%s", mode, len(p.Turns), cv.Steps, why)

	res, err := d.wireLoop(ctx, cv, &p, model)
	if err != nil {
		return nil, err
	}
	cv.TurnFPs = make([]string, len(p.Turns))
	for i, t := range p.Turns {
		cv.TurnFPs[i] = t.FP
	}
	if !d.wire.saveIfNewest(cv, n) {
		log.Printf("协议模式对话: 同会话更晚的一轮已落盘,本轮结果不覆盖 mode=%s", mode)
	}
	res["mode"] = mode
	return res, nil
}

// wireSameCallRenamed:客户端回传的第 i 个 tool_use 与我方交出去的 id 不同时,是否仍是同一个调用
// (下游中转把 id 换成了自己的)。要求有名字记录且名字一致;内置调用记的是空串,只按位置认。
func wireSameCallRenamed(st *wireConv, i int, tu wireToolUse) bool {
	if len(st.LastToolUseNames) != len(st.LastToolUseIDs) || tu.ID == "" {
		return false // 旧落盘记录没有名字:保持严格 id 比较
	}
	name := st.LastToolUseNames[i]
	return name == "" || name == tu.Name
}

// wireRemapToolIDs:续轮前把客户端改写过的 tool_use id(及其后结果里引用的 id)换回我方 id,
// 挂起调用按我方 id 找结果。返回换了几个。只在 wireContinueBlocker 放行后调用。
func wireRemapToolIDs(st *wireConv, p *wireChatParams) int {
	m := len(st.TurnFPs)
	if st.LastStop != "tool_use" || m >= len(p.Turns) {
		return 0
	}
	a := &p.Turns[m]
	remap := map[string]string{}
	for i := range a.ToolUses {
		if i < len(st.LastToolUseIDs) && a.ToolUses[i].ID != st.LastToolUseIDs[i] {
			remap[a.ToolUses[i].ID] = st.LastToolUseIDs[i]
			a.ToolUses[i].ID = st.LastToolUseIDs[i]
		}
	}
	if len(remap) == 0 {
		return 0
	}
	for k := m + 1; k < len(p.Turns); k++ {
		for j := range p.Turns[k].Results {
			if to, ok := remap[p.Turns[k].Results[j].ID]; ok {
				p.Turns[k].Results[j].ID = to
			}
		}
	}
	return len(remap)
}

// wireCanContinue:记录是客户端历史的前缀,后面是「我方上次输出 + 新的用户轮」。
func wireCanContinue(st *wireConv, p *wireChatParams) bool {
	return wireContinueBlocker(st, p) == ""
}

// wireContinueBlocker 返回不能续用的原因(空 = 可以续用),只含结构信息,供日志定位重建原因。
func wireContinueBlocker(st *wireConv, p *wireChatParams) string {
	if st.ToolsFP != p.ToolsFP {
		return "tools_changed"
	}
	if st.Cwd != p.Cwd {
		return "cwd_changed"
	}
	m, n := len(st.TurnFPs), len(p.Turns)
	if m == 0 {
		return "empty_record"
	}
	if n < m+2 {
		return fmt.Sprintf("history_shorter(record=%d,req=%d)", m, n)
	}
	for i := 0; i < m; i++ {
		if p.Turns[i].FP != st.TurnFPs[i] {
			return fmt.Sprintf("turn_changed(at=%d/%d,kind=%s)", i, m, p.Turns[i].Kind)
		}
	}
	a := p.Turns[m]
	if a.Kind != "assistant" {
		return "no_assistant_after_record(kind=" + a.Kind + ")"
	}
	if st.LastStop == "tool_use" {
		if len(a.ToolUses) != len(st.LastToolUseIDs) {
			return fmt.Sprintf("tool_use_count(ours=%d,client=%d)", len(st.LastToolUseIDs), len(a.ToolUses))
		}
		for i, tu := range a.ToolUses {
			if tu.ID != st.LastToolUseIDs[i] && !wireSameCallRenamed(st, i, tu) {
				return "tool_use_id_mismatch"
			}
		}
	} else if len(a.ToolUses) > 0 {
		return "unexpected_tool_use"
	}
	for _, t := range p.Turns[m+1:] {
		if t.Kind == "assistant" {
			return "extra_assistant_turn"
		}
		if t.Kind == "results" && len(st.Pending) == 0 {
			return "results_without_pending"
		}
	}
	return ""
}

func (d *Daemon) markMCPRegistered(server string) {
	if server == "" {
		return
	}
	d.mu.Lock()
	if d.mcpServers["c"] == 0 {
		d.mcpServers["c"] = 1
	}
	d.mu.Unlock()
}

// wireApplyContinue 把「待回的工具结果 + 新用户输入」追加到记录上。
func (d *Daemon) wireApplyContinue(ctx context.Context, cv *wireConv, p *wireChatParams, model ModelInfo) error {
	tail := p.Turns[len(cv.TurnFPs)+1:]
	results := map[string]wireResult{}
	var userText []string
	var images []InlineData
	for _, t := range tail {
		switch t.Kind {
		case "results":
			for _, r := range t.Results {
				results[r.ID] = r
			}
		case "user":
			if strings.TrimSpace(t.Text) != "" {
				userText = append(userText, t.Text)
			}
			images = append(images, t.Images...)
		}
	}
	if len(cv.Pending) > 0 {
		d.wireResolvePending(ctx, cv, model, results)
	}
	if len(userText) > 0 || len(images) > 0 {
		d.wireUserStep(cv, strings.Join(userText, "\n\n"), images, model, p.RouteID)
	}
	return nil
}

// wireResolvePending 按 agy 的顺序处理挂起的调用:第 2..n 个先跑监控,再写回结果。
func (d *Daemon) wireResolvePending(ctx context.Context, cv *wireConv, model ModelInfo, results map[string]wireResult) {
	now := time.Now()
	var parts []Part
	for i, pc := range cv.Pending {
		if !pc.Monitored {
			d.runPreToolMonitors(ctx, cv.Cascade, cv.Traj, model, cv.PendingStep, i, pc.Call)
		}
		fr := &FunctionResponse{ID: pc.Call.ID, Name: pc.Call.Name}
		step := cv.Steps
		switch r, ok := results[pc.ToolUseID]; {
		case pc.Internal:
			d.readFile(fr, pc.Call, now)
			if fr.Output != nil && fr.Parts == nil {
				out := d.finishToolOutput(cv.Cascade, step, *fr.Output)
				fr.Output = &out
			}
		case pc.Reject != "":
			fr.Error = strp("Encountered error in tool execution: " + pc.Reject)
		case !ok:
			fr.Error = strp("Encountered error in tool execution: User denied permission for " + pc.Call.Name + ".")
		case r.IsError:
			fr.Error = strp("Encountered error in tool execution: " + wireJoinText(r.Content))
		default:
			out := d.finishToolOutput(cv.Cascade, step, "Created At: "+utcStamp(pc.IssuedAt)+"\nCompleted At: "+utcStamp(now)+"\n"+wireJoinText(r.Content))
			fr.Output = &out
			for _, c := range r.Content {
				if c.Type == "image" && c.Data != "" {
					fr.Parts = append(fr.Parts, InlineData{MimeType: c.MimeType, Data: c.Data})
				}
			}
		}
		parts = append(parts, Part{Resp: fr})
		cv.wireRecord(trajStep{Kind: trajEnv, Call: pc.Call, Output: fr.Output, Error: fr.Error})
		cv.Steps++
	}
	cv.Contents = append(cv.Contents, Content{Role: "model", Parts: parts})
	cv.Pending = nil
}

func wireJoinText(cs []wireContentItem) string {
	var b strings.Builder
	for _, c := range cs {
		if c.Type == "text" {
			b.WriteString(c.Text)
		}
	}
	return b.String()
}

func (c *wireConv) wireRecord(st trajStep) {
	if len(c.Traj) == c.Steps {
		c.Traj = append(c.Traj, st)
	}
}

// wireUserStep 照 agy 拼一条用户输入步(同 sessionPrompt 的第 3 步)。
func (d *Daemon) wireUserStep(cv *wireConv, promptText string, images []InlineData, model ModelInfo, routeID string) {
	now := time.Now()
	var u strings.Builder
	u.WriteString("<USER_REQUEST>\n" + promptText + "\n</USER_REQUEST>\n<ADDITIONAL_METADATA>\nThe current local time is: " + utcStamp(now) + ".\n")
	if len(images) > 0 {
		paths := d.saveUploads(cv.Cascade, images, now)
		u.WriteString(fmt.Sprintf("\nThe user has uploaded %d image(s):\n", len(images)))
		for _, pth := range paths {
			u.WriteString("- " + pth + "\n")
		}
		u.WriteString("You can embed this image in an artifact if you need the USER to review it.\n")
	}
	u.WriteString("</ADDITIONAL_METADATA>")
	if model.DisplayName != cv.AnnouncedModel {
		from := cv.AnnouncedModel
		if from == "" {
			from = "None"
		}
		u.WriteString("\n<USER_SETTINGS_CHANGE>\nThe user changed setting `Model Selection` from " + from + " to " + model.DisplayName + settingsChangeTail)
		cv.AnnouncedModel = model.DisplayName
	}
	parts := []Part{{Text: strp(u.String())}}
	for i := range images {
		parts = append(parts, Part{Inline: &images[i]})
	}
	cv.Contents = append(cv.Contents, Content{Role: "user", Parts: parts})
	cv.wireRecord(trajStep{Kind: trajUser, Text: promptText})
	cv.Steps++
	cv.CurLastExec = ""
	if cv.Prompts > 0 {
		cv.CurLastExec = cv.LastExecID
	}
	cv.Prompts++
	cv.LastExecID = ids.UUID()
	if !cv.Titled {
		cv.Titled = true
		go d.generateTitle(routeID, cv.Cascade, promptText, images)
	}
}

func randCallID() string {
	var b [8]byte
	_, _ = rand.Read(b[:])
	return "call_" + strconv.FormatUint(binary.BigEndian.Uint64(b[:]), 10)
}

func randToolUseID() string {
	return "toolu_" + randHex(12)
}

// withSummary 把客户端 tool_use 的 input 补回 agy 注入的 toolSummary。
func withSummary(input json.RawMessage, summary string) json.RawMessage {
	if summary == "" {
		return input
	}
	m := map[string]json.RawMessage{}
	_ = json.Unmarshal(input, &m)
	s, _ := json.Marshal(summary)
	m["toolSummary"] = s
	b, _ := json.Marshal(m)
	return b
}

// wireRebuild:无记录 / 分叉时新开 cascade,把客户端历史结构化直译。
func (d *Daemon) wireRebuild(p *wireChatParams, model ModelInfo) *wireConv {
	cv := &wireConv{Key: p.Conv, Cascade: ids.UUID(), Trajectory: ids.UUID(), Cwd: p.Cwd, AppendText: p.Append,
		Tools: p.Tools, ToolsFP: p.ToolsFP, Titled: true}
	if len(p.Tools) > 0 {
		cv.MCPServer = d.wireMCPServerName("c")
	}
	server := cv.MCPServer

	// 当前轮 = 最后一条用户文字轮之后;其中第一个缺签名的工具步起,改成文字
	lastUser := -1
	for i, t := range p.Turns {
		if t.Kind == "user" {
			lastUser = i
		}
	}
	flattenFrom := len(p.Turns)
	for i := lastUser + 1; i < len(p.Turns); i++ {
		if t := p.Turns[i]; t.Kind == "assistant" && len(t.ToolUses) > 0 && t.Signature == "" {
			flattenFrom = i
			break
		}
	}

	callIDs := map[string]FunctionCall{} // tool_use id → 历史里的 functionCall
	var lastUserText string
	var lastImages []InlineData
	for _, t := range p.Turns[:flattenFrom] {
		switch t.Kind {
		case "user":
			d.wireUserStep(cv, t.Text, t.Images, model, p.RouteID)
			lastUserText, lastImages = t.Text, t.Images
		case "assistant":
			var parts []Part
			var calls []FunctionCall
			if len(t.ToolUses) > 0 {
				for j, tu := range t.ToolUses {
					meta := t.CallMeta[tu.ID]
					gid := meta.GemID
					if gid == "" {
						gid = randCallID()
					}
					name := tu.Name
					if server != "" && !isBuiltinToolName(name) {
						name = schema.DeclName(server, tu.Name)
					}
					fc := FunctionCall{ID: gid, Name: name, Args: withSummary(tu.Input, meta.Summary)}
					callIDs[tu.ID] = fc
					calls = append(calls, fc)
					pp := Part{Call: &calls[len(calls)-1]}
					if j == 0 {
						pp.Signature = t.Signature
					}
					parts = append(parts, pp)
				}
			} else {
				if t.Thinking != "" {
					parts = append(parts, Part{Text: strp(t.Thinking), Thought: true})
				}
				parts = append(parts, Part{Text: strp(t.Text), Signature: t.Signature})
			}
			cv.Contents = append(cv.Contents, Content{Role: "model", Parts: parts})
			cv.wireRecord(trajStep{Kind: trajModel, Thought: t.Thinking, Text: t.Text, Calls: calls})
			cv.Steps++
			cv.ModelCalls++
		case "results":
			now := time.Now()
			var parts []Part
			for _, r := range t.Results {
				fc, ok := callIDs[r.ID]
				if !ok {
					continue
				}
				fr := &FunctionResponse{ID: fc.ID, Name: fc.Name}
				if r.IsError {
					fr.Error = strp("Encountered error in tool execution: " + wireJoinText(r.Content))
				} else {
					out := d.finishToolOutput(cv.Cascade, cv.Steps, "Created At: "+utcStamp(now)+"\nCompleted At: "+utcStamp(now)+"\n"+wireJoinText(r.Content))
					fr.Output = &out
					for _, c := range r.Content {
						if c.Type == "image" && c.Data != "" {
							fr.Parts = append(fr.Parts, InlineData{MimeType: c.MimeType, Data: c.Data})
						}
					}
				}
				parts = append(parts, Part{Resp: fr})
				cv.wireRecord(trajStep{Kind: trajEnv, Call: fc, Output: fr.Output, Error: fr.Error})
				cv.Steps++
			}
			if len(parts) > 0 {
				cv.Contents = append(cv.Contents, Content{Role: "model", Parts: parts})
			}
		}
	}
	if flattenFrom < len(p.Turns) {
		d.wireUserStep(cv, flattenTurns(p.Turns[flattenFrom:], server), nil, model, p.RouteID)
	}
	// 新 cascade 起标题(同 agy:对话的第一条输入)
	if lastUserText != "" || len(lastImages) > 0 {
		go d.generateTitle(p.RouteID, cv.Cascade, lastUserText, lastImages)
	}
	return cv
}

func isBuiltinToolName(name string) bool {
	switch name {
	case "read_file", "run_command", "manage_task", "send_message", "schedule", "invoke_subagent", "define_subagent",
		"manage_subagents", "write_file", "edit_file", "search_web", "run_workflow", "swarm", "ask_question",
		"list_resources", "read_resource":
		return true
	}
	return false
}

// flattenTurns 把缺签名的当前轮工具往返写成文字(格式同网关 ACP 路径的历史折叠)。
// 工具名写成声明里的全名(`mcp_<server>_<短名>`):2026-11-23 起写短名时,模型照着文字用裸名
// (如 `run_code`、`read`)调工具,对不上任何声明,调用被丢、本轮静默结束。
func flattenTurns(turns []wireTurn, server string) string {
	var b strings.Builder
	for _, t := range turns {
		switch t.Kind {
		case "assistant":
			if strings.TrimSpace(t.Text) != "" {
				b.WriteString(t.Text + "\n")
			}
			for _, tu := range t.ToolUses {
				name := tu.Name
				if server != "" && !isBuiltinToolName(name) {
					name = schema.DeclName(server, name)
				}
				b.WriteString("[Tool Call: " + name + " (id=" + tu.ID + ") input=" + string(tu.Input) + "]\n")
			}
		case "results":
			for _, r := range t.Results {
				status := "OK"
				if r.IsError {
					status = "ERROR"
				}
				b.WriteString("[Tool Result (id=" + r.ID + ", status=" + status + ")]:\n" + wireJoinText(r.Content) + "\n")
			}
		case "user":
			b.WriteString(t.Text + "\n")
		}
	}
	return strings.TrimRight(b.String(), "\n")
}

// wireLoop 生成循环:工具调用交给客户端时返回;全是内置 read_file 时自己执行并继续。
func (d *Daemon) wireLoop(ctx context.Context, cv *wireConv, p *wireChatParams, model ModelInfo) (map[string]any, error) {
	var usage turnUsage
	system := RenderSystemPrompt(d.home, cv.Cwd, cv.Cascade, cv.MCPServer, cv.Tools, cv.AppendText, model.Guidelines)
	denied, emptyRetries, badRounds := 0, 0, 0
	for {
		if ctx.Err() != nil {
			return nil, &wireError{err: context.Canceled, attempts: 1}
		}
		body, err := RenderAgent(AgentRequest{
			Cascade: cv.Cascade, Trajectory: cv.Trajectory, UnixMilli: time.Now().UnixMilli(),
			StepIndex: cv.Steps, ModelCalls: cv.ModelCalls, LastExecutionID: cv.CurLastExec,
			Model: model, System: system, MCPServer: cv.MCPServer, MCPTools: cv.Tools, Contents: cv.Contents,
			ResourceTools: d.mcpEverRegistered(), Used: cv.Used.With(model),
		})
		if err != nil {
			return nil, err
		}
		cv.ModelCalls++
		cv.Used = cv.Used.With(model)
		res, attempts, err := d.generateCounted(ctx, p.RouteID, body)
		if err != nil {
			if errors.Is(err, ErrAuth) {
				return nil, ErrAuth
			}
			var ae *APIError
			if errors.As(err, &ae) && ae.HTTPStatus == 401 {
				return nil, ErrAuth
			}
			return nil, &wireError{err: err, attempts: attempts}
		}
		if wireEmptyResult(res) && emptyRetries < wireMaxEmptyRetries {
			// 空回复不进历史、不计用量,同一请求重新生成(客户端可能已收到这次的思考片段,不撤回)
			emptyRetries++
			log.Printf("协议模式对话: 模型空回复 finish=%q thought_chars=%d,重新生成 第 %d 次", res.finish, len(res.thought), emptyRetries)
			continue
		}
		usage.add(res.usage)
		if res.usage != nil {
			d.update(p.RouteID, map[string]any{"sessionUpdate": "usage_update", "used": res.usage.TotalTokenCount, "size": model.MaxTokens})
		}
		cv.Contents = append(cv.Contents, res.modelContent())
		modelStep := cv.Steps
		cv.wireRecord(trajStep{Kind: trajModel, Thought: res.thought, Text: res.text, Calls: res.calls})
		cv.Steps++
		out := map[string]any{"usage": usage.acp(), "signature": res.signature, "thought": res.thought != "",
			"finishReason": res.finish, "emptyRetries": emptyRetries, "badToolRetries": badRounds}
		if len(res.calls) == 0 {
			stop := "end_turn"
			if res.finish == "MAX_TOKENS" {
				stop = "max_tokens"
			}
			cv.LastStop, cv.LastToolUseIDs, cv.LastToolUseNames, cv.Pending = stop, nil, nil, nil
			out["stopReason"] = stop
			return out, nil
		}

		prefix := ""
		if cv.MCPServer != "" {
			prefix = "mcp_" + cv.MCPServer + "_"
		}
		routes := make([]wireCallRoute, len(res.calls))
		deliverable, anyBad := false, false
		for k, fc := range res.calls {
			routes[k] = d.routeWireCall(fc, prefix, cv.Tools, p.BuiltinOK)
			switch routes[k].kind {
			case routeMCP, routeBuiltin:
				deliverable = true
			case routeBad:
				anyBad = true
			}
		}
		if p.DenyTools || (!deliverable && (!anyBad || badRounds < wireMaxBadToolRounds)) {
			// 压缩轮拒绝工具 / 全是读附件 / 全是对不上的调用(写回错误让模型改正):
			// 自己写回结果并继续(照 agy:逐个「监控 → 执行」)
			var parts []Part
			for k, fc := range res.calls {
				if p.DenyTools || routes[k].kind != routeBad {
					// 对不上的调用不会执行,不跑执行前监控
					d.runPreToolMonitors(ctx, cv.Cascade, cv.Traj, model, modelStep, k, fc)
				}
				fr := &FunctionResponse{ID: fc.ID, Name: fc.Name}
				switch {
				case p.DenyTools:
					fr.Error = strp("Encountered error in tool execution: " + p.DenyReply)
				case routes[k].kind == routeBad:
					fr.Error = strp("Encountered error in tool execution: " + routes[k].reject)
				default:
					d.readFile(fr, fc, time.Now())
					if fr.Output != nil && fr.Parts == nil {
						o := d.finishToolOutput(cv.Cascade, cv.Steps, *fr.Output)
						fr.Output = &o
					}
				}
				parts = append(parts, Part{Resp: fr})
				cv.wireRecord(trajStep{Kind: trajEnv, Call: fc, Output: fr.Output, Error: fr.Error})
				cv.Steps++
			}
			cv.Contents = append(cv.Contents, Content{Role: "model", Parts: parts})
			if p.DenyTools {
				denied++
				if denied >= wireMaxDeniedRounds {
					cv.LastStop, cv.LastToolUseIDs, cv.LastToolUseNames = "end_turn", nil, nil
					out["stopReason"] = "end_turn"
					return out, nil
				}
			} else if anyBad {
				badRounds++
				log.Printf("协议模式对话: 模型调了对不上的工具 %s,写回错误让它改正 第 %d 轮", badCallNames(res.calls, routes), badRounds)
			}
			continue
		}

		// 交给客户端:第 1 个**下发给客户端**的调用照 agy 在执行前监控(对不上的调用不执行、不监控;
		// 读附件的内部调用不占这个名额,续轮执行前照常监控;其余在结果回来后、写回前依次监控)
		first := -1
		for k, r := range routes {
			if r.kind == routeMCP || r.kind == routeBuiltin {
				first = k
				break
			}
		}
		if first >= 0 {
			d.runPreToolMonitors(ctx, cv.Cascade, cv.Traj, model, modelStep, first, res.calls[first])
		}
		now := time.Now()
		var calls []wireToolCallOut
		meta := map[string]wireCallMeta{}
		cv.Pending, cv.LastToolUseIDs, cv.LastToolUseNames = nil, nil, nil
		for k, fc := range res.calls {
			tid := randToolUseID()
			r := routes[k]
			pend := wirePending{ToolUseID: tid, Call: fc, Internal: r.kind == routeInternal, IssuedAt: now, Monitored: k == first || r.kind == routeBad}
			if r.kind == routeBad {
				// 不交给客户端;续轮时按 Reject 写回错误(不再让网关丢弃后客户端历史对不上、被迫重建)
				pend.Reject = r.reject
			}
			cv.Pending = append(cv.Pending, pend)
			if r.kind == routeInternal || r.kind == routeBad {
				continue
			}
			args := argsMap(fc.Args)
			summary, _ := args["toolSummary"].(string)
			meta[tid] = wireCallMeta{Summary: summary, GemID: fc.ID}
			calls = append(calls, wireToolCallOut{ID: tid, Name: r.name, Input: stripToolSummary(fc.Args), Builtin: r.kind == routeBuiltin})
			cv.LastToolUseIDs = append(cv.LastToolUseIDs, tid)
			if r.kind == routeMCP {
				cv.LastToolUseNames = append(cv.LastToolUseNames, r.name)
			} else {
				// 内置调用由网关翻译成客户端工具,客户端回传的是翻译后的名字,这里不比名字。
				cv.LastToolUseNames = append(cv.LastToolUseNames, "")
			}
		}
		cv.PendingStep = modelStep
		if len(calls) == 0 {
			// 改正轮数用完仍全是对不上的调用:本轮按 end_turn 交回,这些调用续轮时写回错误。
			log.Printf("协议模式对话: 改正 %d 轮后仍调对不上的工具 %s,本轮结束", badRounds, badCallNames(res.calls, routes))
			cv.LastStop = "end_turn"
			out["stopReason"] = "end_turn"
			return out, nil
		}
		cv.LastStop = "tool_use"
		out["stopReason"] = "tool_use"
		out["toolCalls"] = calls
		out["callMeta"] = meta
		return out, nil
	}
}

// wireInternal:内置 read_file 读网关落盘的附件(本号 HOME 所在目录之内)由 agy-wire 自己执行。
func (d *Daemon) wireInternal(fc FunctionCall) bool {
	if fc.Name == "update_steps" {
		return true // 1.5.18 新内置工具:只更新 agy 本地的步骤面板,没有对应的客户端工具,自己回成功
	}
	if fc.Name != "read_file" {
		return false
	}
	var a struct {
		Path string `json:"Path"`
	}
	_ = json.Unmarshal(fc.Args, &a)
	root := filepath.Dir(d.home) + string(os.PathSeparator)
	return a.Path != "" && strings.HasPrefix(filepath.Clean(a.Path), root)
}

// generateCounted 同 generateWithRetry,另外返回尝试次数。
func (d *Daemon) generateCounted(ctx context.Context, routeID string, body []byte) (*genResult, int, error) {
	attempts := 0
	res, err := d.generateWithRetryHook(ctx, routeID, body, func() { attempts++ })
	return res, attempts, err
}
