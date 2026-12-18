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
//     安全监控照 agy 的 pre-tool 顺序:第 1 个下发调用返回前监控(它前面的内部 / 对不上的调用先就地执行并记进
//     轨迹),其后的调用在结果回来、写回前依次监控。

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
	// EvidenceConflict:网关发现这一轮里拼了两个以上不同的签名包(见 gw-agy wire_chat.rs),签名 / callMeta
	// 不能当作属于某一份记录的证据。
	EvidenceConflict bool          `json:"evidenceConflict"`
	ToolUses         []wireToolUse `json:"toolUses"`
	Results          []wireResult  `json:"results"`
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

// wireBranchAttempts:拿到分支锁后发现记录已被并发改动时最多重选几次(见 wireChat)。
const wireBranchAttempts = 3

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
		return nil, catalogMissError(p.Model)
	}
	if !Supported(model) {
		return nil, unsupportedError(p.Model, model)
	}

	// 同一段对话的上一轮还在跑(常见于上一轮卡在谷歌、客户端超时重发)时最多排队
	// wireQueueWait;等不到就另开一条新通道,按结构化接手把完整历史发出去,不再干等。
	// 每个请求都自带完整历史,结果正确;代价只是这一轮少吃一些缓存。
	// 同一个会话键下可能有几份分支记录(见 wirebranch.go):先挑出这次落在哪一份(选与预留新分支位在会话键
	// 粒度上原子完成),之后的锁、读记录、落盘都按这份的键走,两个撞键的会话互不覆盖、互不排队。
	var (
		slot      int
		slotWhy   string
		keyKnown  bool // 这个会话键下已有记录:另开分支也算重建,不算新会话(统计口径与以前一致)
		key       string
		n         uint64
		st        *wireConv
		detached  bool
		noSave    bool // 分支一直被并发改动、重选用完:本轮临时开一份,不落盘,不覆盖别人的记录
		waitStart time.Time
	)
	unreserve := func() {}
	defer func() { unreserve() }() // 新分支位预留到本轮落盘 / 返回
	releaseLock := func() {}
	defer func() { releaseLock() }()
	for attempt := 1; ; attempt++ {
		var (
			exp   wireBranchExpect
			unres func()
		)
		slot, slotWhy, keyKnown, exp, unres = d.wire.pickBranch(p.Conv, &p)
		unreserve = unres
		key = wireBranchKey(p.Conv, slot)
		n = d.wire.begin(key)
		waitStart = time.Now()
		acqCtx, acqCancel := context.WithTimeout(ctx, wireQueueWait)
		release, err := d.wire.acquire(acqCtx, key)
		acqCancel()
		if err != nil {
			if ctx.Err() != nil {
				log.Printf("协议模式对话: 排队等同会话上一轮时客户端已取消,放弃 waited_ms=%d", time.Since(waitStart).Milliseconds())
				return nil, &wireError{err: context.Canceled, attempts: 1}
			}
			detached = true
			break
		}
		if w := time.Since(waitStart); w > time.Second {
			log.Printf("协议模式对话: 等同会话上一轮 waited_ms=%d", w.Milliseconds())
		}
		st = d.wire.load(key)
		if exp.matches(st) {
			releaseLock = release
			break
		}
		// 等锁期间这份记录被别的请求改了(续写推进 / 被选作淘汰对象后又被续写):放开重选,不在上面续写或覆盖。
		release()
		unreserve()
		unreserve = func() {}
		if attempt >= wireBranchAttempts {
			detached, noSave = true, true
			slotWhy += ",contended"
			break
		}
	}

	var cv *wireConv
	mode := "continue"
	why := ""
	if detached {
		mode, why = "detached", fmt.Sprintf("queue_busy(waited_ms=%d)", time.Since(waitStart).Milliseconds())
		if noSave {
			why = "branch_contended"
		}
		cv = d.wireRebuild(key, &p, model)
	} else {
		// 只有选分支时认定「就是这份」(fits)才在上面续写 / 接续。挤掉旧记录(evict_oldest,尤其是分不清时的
		// ambiguous_evict_oldest)时,被挤的记录结构上可能也接得上,但它不是这个会话的(或认不出来):一律用
		// 本次请求的完整历史重建,不能沿用它的 cascade、更不能拿本次的工具结果去解它的挂起调用(Kimi 第五轮高 1)。
		resumable := strings.HasPrefix(slotWhy, "fits")
		if st != nil && !resumable {
			why = "branch_" + slotWhy
		}
		if st != nil && resumable {
			if why = wireContinueBlocker(st, &p); why == "" {
				cv = st.clone()
			}
		}
		catchFrom := -1
		if cv == nil && resumable {
			if k, ok := wireCatchUpFrom(st, &p, why); ok {
				if c := st.clone(); c != nil {
					cv, catchFrom = c, k
				}
			}
		}
		if cv != nil && catchFrom < 0 {
			if n := wireRemapToolIDs(cv, &p); n > 0 {
				why = fmt.Sprintf("tool_ids_remapped(%d)", n)
			}
			d.markMCPRegistered(cv.MCPServer)
			if err := d.wireApplyContinue(ctx, cv, &p, model); err != nil {
				return nil, err
			}
		} else if cv != nil {
			// 会话在别的号上答过几轮又回来:接着用本号原来的 cascade,把别处产生的轮次追加上去,
			// 系统提示与已发过的内容逐字节不变,本号在谷歌那边已缓存的前缀照样命中(见 wireCatchUpFrom)。
			mode = "catchup"
			if n := wireRemapToolIDs(cv, &p); n > 0 {
				why += fmt.Sprintf(",tool_ids_remapped(%d)", n)
			}
			d.markMCPRegistered(cv.MCPServer)
			if err := d.wireApplyTail(ctx, cv, &p, model, p.Turns[len(cv.TurnFPs)+1:catchFrom]); err != nil {
				return nil, err
			}
			d.wireAppendTurns(cv, &p, p.Turns[catchFrom:], model)
		} else {
			mode = "rebuild"
			if st == nil && !keyKnown {
				mode = "new"
			}
			cv = d.wireRebuild(key, &p, model)
		}
	}
	log.Printf("协议模式对话: mode=%s turns=%d steps=%d why=%s branch=%d(%s)", mode, len(p.Turns), cv.Steps, why, slot, slotWhy)

	res, err := d.wireLoop(ctx, cv, &p, model)
	if err != nil {
		return nil, err
	}
	cv.TurnFPs = make([]string, len(p.Turns))
	for i, t := range p.Turns {
		cv.TurnFPs[i] = t.FP
	}
	if noSave {
		log.Printf("协议模式对话: 分支一直被并发改动,本轮结果不落盘 key_slot=%d", slot)
	} else if !d.wire.saveIfNewest(cv, n) {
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

// wireCatchUpFrom:不能续写、但只是因为「会话在别的号上答过几轮又回来」(唯一阻断原因是
// extra_assistant_turn)时,返回第一个别处产生的助手轮下标 k。
//
// 这种情况下本号记录仍是客户端历史的严格前缀,记录之后是「我方上次输出 → 它的结果 → 别处的轮次」。
// 接着用原 cascade 把别处的轮次追加上去即可,不必重建:重建会新开 cascade(系统提示里带会话 ID),
// 前缀从第一个字节起就变了,本号在谷歌那边已缓存的前缀全部作废(12-11 线上重建轮次命中 1%,
// 续写 99%;重建里 607/720 是这个原因)。其它阻断原因(分叉、历史变短、工具变了)仍然重建。
func wireCatchUpFrom(st *wireConv, p *wireChatParams, why string) (int, bool) {
	if st == nil || why != "extra_assistant_turn" {
		return 0, false
	}
	m := len(st.TurnFPs)
	for k := m + 1; k < len(p.Turns); k++ {
		if p.Turns[k].Kind == "assistant" {
			return k, true
		}
	}
	return 0, false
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
	return d.wireApplyTail(ctx, cv, p, model, p.Turns[len(cv.TurnFPs)+1:])
}

// wireApplyTail 把记录之后、对我方上次输出的回应(工具结果 + 用户输入)追加到记录上。
// 续写时 tail 是全部剩余轮次;接续(catchup)时只到别处产生的第一个助手轮之前。
func (d *Daemon) wireApplyTail(ctx context.Context, cv *wireConv, p *wireChatParams, model ModelInfo, tail []wireTurn) error {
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
	var parts []Part
	for i, pc := range cv.Pending {
		if pc.Resp != nil { // 首轮已执行并记进轨迹
			parts = append(parts, Part{Resp: pc.Resp})
			continue
		}
		if !pc.Monitored {
			d.runPreToolMonitors(ctx, cv.Cascade, cv.Trajectory, cv.Traj, model, cv.PendingStep, i, pc.Call)
		}
		fr := &FunctionResponse{ID: pc.Call.ID, Name: pc.Call.Name}
		step := cv.Steps
		switch r, ok := results[pc.ToolUseID]; {
		case pc.Internal:
			d.runWireInternal(ctx, cv.Cascade, step, fr, pc.Call)
		case pc.Reject != "":
			fr.Error = strp("Encountered error in tool execution: " + pc.Reject)
		case !ok:
			fr.Error = strp("Encountered error in tool execution: User denied permission for " + pc.Call.Name + ".")
		case pc.Builtin && pc.Call.Name == "run_command":
			if out, errText := runCommandResult(wireJoinText(r.Content), r.IsError); errText != "" {
				fr.Error = strp("Encountered error in tool execution: " + errText)
			} else {
				out = d.finishToolOutput(cv.Cascade, step, out) // 官方对包装后的整段截断(R7)
				fr.Output = &out
			}
		case r.IsError:
			fr.Error = strp("Encountered error in tool execution: " + wireJoinText(r.Content))
		default:
			output := wireJoinText(r.Content)
			mediaIndex := 0
			for _, c := range r.Content {
				if c.Type != "image" || c.Data == "" {
					continue
				}
				inline, uri, offloadErr := d.offloadMCPMedia(cv.Cascade, step, mediaIndex, c.MimeType, c.Data)
				mediaIndex++
				fr.Parts = append(fr.Parts, inline)
				if offloadErr != nil {
					log.Printf("MCP 媒体落盘失败: %v", offloadErr)
				} else {
					output = appendOffloadedOutput(output, uri)
				}
			}
			out := d.finishToolOutput(cv.Cascade, step, output)
			fr.Output = &out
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
		paths, err := d.saveUploads(cv.Cascade, images, now)
		if err != nil {
			log.Printf("用户上传媒体落盘失败: %v", err)
		} else {
			u.WriteString(fmt.Sprintf("\nThe user has uploaded %d image(s):\n", len(images)))
			for _, pth := range paths {
				u.WriteString("- " + pth + "\n")
			}
			u.WriteString("You can embed this image in an artifact if you need the USER to review it.\n")
		}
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
	up := uploadImages(images) // 上行用压缩后的(agent 与标题同一份),本地落盘仍是原图
	parts := []Part{{Text: strp(u.String())}}
	for i := range up {
		parts = append(parts, Part{Inline: &up[i]})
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
		go d.generateTitle(routeID, cv.Cascade, promptText, up)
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

// wireRebuild:无记录 / 分叉时新开 cascade,把客户端历史结构化直译。key 是这份分支记录的存储键。
func (d *Daemon) wireRebuild(key string, p *wireChatParams, model ModelInfo) *wireConv {
	cv := &wireConv{Key: key, Cascade: ids.UUID(), Trajectory: ids.UUID(), Cwd: p.Cwd, AppendText: p.Append,
		Tools: p.Tools, ToolsFP: p.ToolsFP, Titled: true}
	if len(p.Tools) > 0 {
		cv.MCPServer = d.wireMCPServerName("c")
	}
	lastUserText, lastImages := d.wireAppendTurns(cv, p, p.Turns, model)
	// 新 cascade 起标题(同 agy:对话的第一条输入)
	if lastUserText != "" || len(lastImages) > 0 {
		go d.generateTitle(p.RouteID, cv.Cascade, lastUserText, uploadImages(lastImages)) // 与 agent 请求同一份压缩图
	}
	return cv
}

// wireAppendTurns 把一段客户端轮次结构化直译后追加到 cv 上(重建时是全部历史,接续时是别处产生的那段)。
// 当前轮 = 最后一条用户文字轮之后;其中第一个缺签名的工具步起改成文字。返回最后一条用户输入(起标题用)。
func (d *Daemon) wireAppendTurns(cv *wireConv, p *wireChatParams, turns []wireTurn, model ModelInfo) (lastUserText string, lastImages []InlineData) {
	server := cv.MCPServer
	// 当前轮 = 最后一条用户文字轮之后;其中第一个缺签名的工具步起,改成文字
	lastUser := -1
	for i, t := range turns {
		if t.Kind == "user" {
			lastUser = i
		}
	}
	flattenFrom := len(turns)
	for i := lastUser + 1; i < len(turns); i++ {
		if t := turns[i]; t.Kind == "assistant" && len(t.ToolUses) > 0 && t.Signature == "" {
			flattenFrom = i
			break
		}
	}

	callIDs := map[string]FunctionCall{} // tool_use id → 历史里的 functionCall
	for _, t := range turns[:flattenFrom] {
		switch t.Kind {
		case "user":
			d.wireUserStep(cv, t.Text, t.Images, model, p.RouteID)
			lastUserText, lastImages = t.Text, t.Images
		case "assistant":
			var parts []Part
			var calls []FunctionCall
			sig, genNonGemini := untagSignature(t.Signature)
			if len(t.ToolUses) > 0 {
				for j, tu := range t.ToolUses {
					meta := t.CallMeta[tu.ID]
					gid := meta.GemID
					if gid == "" {
						gid = randCallID()
					}
					name := rebuildCallName(tu.Name, server, p.Tools)
					fc := FunctionCall{ID: gid, Name: name, Args: withSummary(tu.Input, meta.Summary)}
					callIDs[tu.ID] = fc
					calls = append(calls, fc)
					pp := Part{Call: &calls[len(calls)-1]}
					if j == 0 {
						pp.Signature = sig
					}
					parts = append(parts, pp)
				}
			} else {
				if t.Thinking != "" {
					parts = append(parts, Part{Text: strp(t.Thinking), Thought: true})
				}
				parts = append(parts, Part{Text: strp(t.Text), Signature: sig})
			}
			mc := Content{Role: "model", Parts: parts, GenNonGemini: genNonGemini}
			if len(t.ToolUses) > 0 && sigFromClaude(t.Signature) {
				// Claude 工具步思考另存,只在目标是 Claude 时渲染(见 Content.ToolThought);
				// 与 live 路径 toolThoughtFor 一致:只记确定由 Claude 生成的(GPT-OSS / 旧签名不记)。
				mc.ToolThought = t.Thinking
			}
			cv.Contents = append(cv.Contents, mc)
			cv.wireRecord(trajStep{Kind: trajModel, Thought: t.Thinking, Text: t.Text, Calls: calls})
			cv.Steps++
			cv.ModelCalls++
		case "results":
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
					output := wireJoinText(r.Content)
					mediaIndex := 0
					for _, c := range r.Content {
						if c.Type != "image" || c.Data == "" {
							continue
						}
						inline, uri, offloadErr := d.offloadMCPMedia(cv.Cascade, cv.Steps, mediaIndex, c.MimeType, c.Data)
						mediaIndex++
						fr.Parts = append(fr.Parts, inline)
						if offloadErr != nil {
							log.Printf("MCP 媒体落盘失败: %v", offloadErr)
						} else {
							output = appendOffloadedOutput(output, uri)
						}
					}
					out := d.finishToolOutput(cv.Cascade, cv.Steps, output)
					fr.Output = &out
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
	if flattenFrom < len(turns) {
		d.wireUserStep(cv, flattenTurns(turns[flattenFrom:], server, p.Tools), nil, model, p.RouteID)
	}
	return lastUserText, lastImages
}

// rebuildCallName:重建历史时客户端 tool_use 名 → 发往上游的函数名。客户端声明过的工具一律还原成
// MCP 全名(agy 客户端的 run_command / read_file 等与内置工具同名,按内置名还原会把 MCP 调用错还原成内置调用,
// 下一轮还会走内置路由、丢掉客户端必填的 toolSummary);没声明的内置名照旧用裸名。
func rebuildCallName(name, server string, tools []schema.MCPTool) string {
	if server != "" && (toolDeclared(name, tools) || !isBuiltinToolName(name)) {
		return schema.DeclName(server, name)
	}
	return name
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
func flattenTurns(turns []wireTurn, server string, tools []schema.MCPTool) string {
	var b strings.Builder
	for _, t := range turns {
		switch t.Kind {
		case "assistant":
			if strings.TrimSpace(t.Text) != "" {
				b.WriteString(t.Text + "\n")
			}
			for _, tu := range t.ToolUses {
				name := rebuildCallName(tu.Name, server, tools)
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
		mc := res.modelContent()
		mc.GenNonGemini = model.IsNonGemini()
		mc.ToolThought = res.toolThoughtFor(model)
		cv.Contents = append(cv.Contents, mc)
		modelStep := cv.Steps
		cv.wireRecord(trajStep{Kind: trajModel, Thought: res.thought, Text: res.text, Calls: res.calls})
		cv.LastTextFP = wireTextFP(res.text)
		sig := tagSignature(res.signature, model)
		cv.LastSigFP = wireTextFP(sig)
		cv.Steps++
		out := map[string]any{"usage": usage.acp(), "signature": sig, "thought": res.thought != "",
			"finishReason": res.finish, "emptyRetries": emptyRetries, "badToolRetries": badRounds}
		if len(res.calls) == 0 {
			stop := "end_turn"
			if res.finish == "MAX_TOKENS" {
				stop = "max_tokens"
			}
			cv.LastStop, cv.LastToolUseIDs, cv.LastToolUseNames, cv.LastCallsFP, cv.Pending = stop, nil, nil, "", nil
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
					d.runPreToolMonitors(ctx, cv.Cascade, cv.Trajectory, cv.Traj, model, modelStep, k, fc)
				}
				fr := &FunctionResponse{ID: fc.ID, Name: fc.Name}
				switch {
				case p.DenyTools:
					fr.Error = strp("Encountered error in tool execution: " + p.DenyReply)
				case routes[k].kind == routeBad:
					fr.Error = strp("Encountered error in tool execution: " + routes[k].reject)
				default:
					d.runWireInternal(ctx, cv.Cascade, cv.Steps, fr, fc)
				}
				parts = append(parts, Part{Resp: fr})
				cv.wireRecord(trajStep{Kind: trajEnv, Call: fc, Output: fr.Output, Error: fr.Error})
				cv.Steps++
			}
			cv.Contents = append(cv.Contents, Content{Role: "model", Parts: parts})
			if p.DenyTools {
				denied++
				if denied >= wireMaxDeniedRounds {
					cv.LastStop, cv.LastToolUseIDs, cv.LastToolUseNames, cv.LastCallsFP = "end_turn", nil, nil, ""
					out["stopReason"] = "end_turn"
					return out, nil
				}
			} else if anyBad {
				badRounds++
				log.Printf("协议模式对话: 模型调了对不上的工具 %s,写回错误让它改正 第 %d 轮", badCallNames(res.calls, routes), badRounds)
			}
			continue
		}

		// 交给客户端:第 1 个**下发给客户端**的调用照 agy 在执行前监控(对不上的调用不执行、不监控、首轮写回错误;
		// 排在它前面的读附件内部调用首轮就地监控并执行;排在它后面的在结果回来后、写回前依次监控)
		first := -1
		for k, r := range routes {
			if r.kind == routeMCP || r.kind == routeBuiltin {
				first = k
				break
			}
		}
		// 它前面还有内部 / 对不上的调用时,真 agy 逐个「监控 → 执行」:先就地执行它们(读附件 / 写回错误)
		// 并记进轨迹,再监控下发调用 —— 监控时轨迹里已有前面调用的结果,且仍在交给客户端执行之前。
		var preResp []*FunctionResponse
		if first > 0 {
			preResp = d.wireRunPrefix(ctx, cv, model, modelStep, res.calls[:first], routes[:first])
		}
		if first >= 0 {
			d.runPreToolMonitors(ctx, cv.Cascade, cv.Trajectory, cv.Traj, model, modelStep, first, res.calls[first])
		}
		now := time.Now()
		var calls []wireToolCallOut
		meta := map[string]wireCallMeta{}
		cv.Pending, cv.LastToolUseIDs, cv.LastToolUseNames, cv.LastCallsFP = nil, nil, nil, ""
		var callInputs []json.RawMessage
		for k, fc := range res.calls {
			tid := randToolUseID()
			r := routes[k]
			pend := wirePending{ToolUseID: tid, Call: fc, Internal: r.kind == routeInternal, Builtin: r.kind == routeBuiltin,
				IssuedAt: now, Monitored: k == first || r.kind == routeBad}
			if k < len(preResp) {
				pend.Resp, pend.Monitored = preResp[k], true
			}
			if r.kind == routeBad {
				// 不交给客户端;续轮时按 Reject 写回错误(不再让网关丢弃后客户端历史对不上、被迫重建)
				pend.Reject = r.reject
			}
			cv.Pending = append(cv.Pending, pend)
			if r.kind == routeInternal || r.kind == routeBad {
				continue
			}
			callArgs := fc.Args
			if r.args != nil {
				callArgs = r.args
			}
			args := argsMap(callArgs)
			summary, _ := args["toolSummary"].(string)
			meta[tid] = wireCallMeta{Summary: summary, GemID: fc.ID}
			input := stripToolSummary(callArgs)
			if r.kind == routeMCP {
				input = argsForClientTool(callArgs, r.name, cv.Tools)
			}
			calls = append(calls, wireToolCallOut{ID: tid, Name: r.name, Input: input, Builtin: r.kind == routeBuiltin})
			callInputs = append(callInputs, input)
			cv.LastToolUseIDs = append(cv.LastToolUseIDs, tid)
			if r.kind == routeMCP {
				cv.LastToolUseNames = append(cv.LastToolUseNames, r.name)
			} else {
				// 内置调用由网关翻译成客户端工具,客户端回传的是翻译后的名字,这里不比名字。
				cv.LastToolUseNames = append(cv.LastToolUseNames, "")
			}
		}
		cv.PendingStep = modelStep
		cv.LastCallsFP = wireCallsFP(cv.LastToolUseNames, callInputs)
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

// wireRunPrefix 就地处理排在第一个下发调用前面的调用(只可能是内部调用或对不上的调用):内部调用照 agy
// 先监控再执行,对不上的直接写回错误(不监控);结果记进轨迹、步号前进,返回各自的 functionResponse。
func (d *Daemon) wireRunPrefix(ctx context.Context, cv *wireConv, model ModelInfo, modelStep int, calls []FunctionCall, routes []wireCallRoute) []*FunctionResponse {
	out := make([]*FunctionResponse, len(calls))
	for k, fc := range calls {
		fr := &FunctionResponse{ID: fc.ID, Name: fc.Name}
		if routes[k].kind == routeInternal {
			d.runPreToolMonitors(ctx, cv.Cascade, cv.Trajectory, cv.Traj, model, modelStep, k, fc)
			d.runWireInternal(ctx, cv.Cascade, cv.Steps, fr, fc)
		} else {
			fr.Error = strp("Encountered error in tool execution: " + routes[k].reject)
		}
		cv.wireRecord(trajStep{Kind: trajEnv, Call: fc, Output: fr.Output, Error: fr.Error})
		cv.Steps++
		out[k] = fr
	}
	return out
}

// runWireInternal 执行 agy-wire 自己处理的内置工具([`Daemon.wireInternal`] 判定的那些),
// 结果按官方形态写进 fr(超长的落盘截断)。
func (d *Daemon) runWireInternal(ctx context.Context, cascade string, step int, fr *FunctionResponse, fc FunctionCall) {
	if fc.Name == "search_web" {
		text, err := d.searchWeb(ctx, fc.Args)
		if err != nil {
			fr.Error = strp("Encountered error in tool execution: " + err.Error())
			return
		}
		out := d.finishToolOutput(cascade, step, text)
		fr.Output = &out
		return
	}
	d.readFile(fr, fc, cascade)
	if fr.Output != nil && fr.Parts == nil {
		out := d.finishToolOutput(cascade, step, *fr.Output)
		fr.Output = &out
	}
}

// wireInternal:哪些内置调用由 agy-wire 自己执行(不交给网关翻译成客户端工具)。
//   - read_file 读网关落盘的附件(本号 HOME 所在目录之内);
//   - update_steps 只更新 agy 本地的步骤面板,没有对应的客户端工具;
//   - search_web 走官方的 web_search 数据面(2026-12-10 抓包:官方总是自己搜,不问客户端)。
//     注意:这会用本号额度多发一次 flash-lite 请求,网关侧「把 search_web 翻译成客户端搜索工具」
//     对 wire2 不再生效。
func (d *Daemon) wireInternal(fc FunctionCall) bool {
	if fc.Name == "update_steps" || fc.Name == "search_web" {
		return true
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
