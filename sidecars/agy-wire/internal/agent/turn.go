package agent

import (
	"context"
	"encoding/base64"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"log"
	"mime"
	"os"
	"path/filepath"
	"strconv"
	"strings"
	"time"

	"agywire/internal/ids"
	"agywire/internal/mcpc"
	"agywire/internal/schema"
	"agywire/internal/upsse"
)

// Supported 报告 agy-wire 能否逐字节模仿该模型的请求:
//   - 带未核对过的 template__ 实验(或 guidelines 模板哈希变了)→ 不支持;
//   - 目录要求安全监控但监控配置未核对过(哈希变了)→ 不支持
//     (真 agy 每个工具调用都会发 agent_monitoring,发错或缺了都是明显异常)。
func Supported(m ModelInfo) bool {
	return !m.TemplateOverride && (!m.NeedsMonitors || m.Monitors != nil)
}

// catalogMissMark 标出「本号此刻的模型目录里没有这个模型」(目录按节拍刷新,某一拍可能短暂不全)。
// 网关(gw-agy CATALOG_MISS_MARK)认这个标记,只把 (号,模型) 短停几分钟,而不是按「号没有该模型」停 6 小时。
// 不在这里临时补拉目录:那会多发官方客户端不会发的 fetchAvailableModels,破坏节拍对齐。
const catalogMissMark = "not in account catalog"

// catalogMissError 保留 "unknown model" 前缀(网关据此判 ModelNotAvailable、换号)。
func catalogMissError(id string) error {
	return fmt.Errorf("unknown model: %s (%s)", id, catalogMissMark)
}

// unsupportedError 是 Supported 为假时给网关的报错:保留 "unknown model" 前缀(网关据此判
// ModelNotAvailable、NotSubmitted → 换号),括号里写明原因,worker 日志里一眼能看到是谁变了。
func unsupportedError(id string, m ModelInfo) error {
	reason := "未知原因"
	switch {
	case m.TemplateOverride:
		reason = "目录里的系统提示模板未核对"
	case m.NeedsMonitors && m.Monitors == nil:
		reason = "目录里的安全监控配置未核对 sha256=" + m.UnverifiedMonitorsSHA
	}
	return fmt.Errorf("unknown model: %s(%s)", id, reason)
}

type promptBlock struct {
	Type     string `json:"type"`
	Text     string `json:"text"`
	MimeType string `json:"mimeType"`
	Data     string `json:"data"`
	Resource *struct {
		URI      string `json:"uri"`
		MimeType string `json:"mimeType"`
		Blob     string `json:"blob"`
	} `json:"resource"`
}

type turnUsage struct {
	Input, Output, CachedRead, Thought, Total int64
}

func (u turnUsage) acp() map[string]any {
	return map[string]any{
		"inputTokens": u.Input, "outputTokens": u.Output, "cachedReadTokens": u.CachedRead,
		"cachedWriteTokens": 0, "thoughtTokens": u.Thought, "totalTokens": u.Total,
	}
}

func (u *turnUsage) add(m *upsse.Usage) {
	if m == nil {
		return
	}
	u.Input += m.PromptTokenCount - m.CachedContentTokenCount
	u.CachedRead += m.CachedContentTokenCount
	// outputTokens 与 ACP 收尾同口径:只含正文(candidates),思考另报 thoughtTokens。
	// 网关结算是 outputTokens + thoughtTokens;这里再把思考并进来就会算两遍
	// (12-11 线上对账:谷歌 total − 输入 恰等于旧 outputTokens,计费输出多出 52%)。
	u.Output += m.CandidatesTokenCount
	u.Thought += m.ThoughtsTokenCount
	u.Total += m.TotalTokenCount
}

const settingsChangeTail = ". No need to comment on this change if the user doesn't ask about it. If reporting what model you are, please use a human readable name instead of the exact string.\n</USER_SETTINGS_CHANGE>"

func utcStamp(t time.Time) string { return t.UTC().Format("2006-01-02T15:04:05Z") }

func (d *Daemon) sessionPrompt(raw json.RawMessage) (any, error) {
	var p struct {
		SessionID string        `json:"sessionId"`
		Prompt    []promptBlock `json:"prompt"`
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
	d.touchCatalog()

	s.mu.Lock()
	defer s.mu.Unlock()
	ctx, cancel := context.WithCancel(d.ctx)
	s.setCancel(cancel)
	defer func() { cancel(); s.setCancel(nil) }()

	model, ok := cat.Models[s.ModelID]
	if !ok {
		// 目录此刻没有这个模型(可能是某拍刷新不全):带短停标记,网关只停几分钟
		return nil, catalogMissError(s.ModelID)
	}
	if !Supported(model) {
		// 网关把 "unknown model" 判为 ModelNotAvailable、NotSubmitted → 换号,绝不发未对齐的报文
		return nil, fmt.Errorf("unknown model: %s (agy-wire 第一期不支持)", s.ModelID)
	}

	if len(p.Prompt) == 1 && p.Prompt[0].Type == "text" && strings.TrimSpace(p.Prompt[0].Text) == "/usage" {
		d.update(s.ID, map[string]any{"sessionUpdate": "usage_update", "used": s.lastUsage, "size": d.contextSize(cat, s.ModelID)})
		return map[string]any{"stopReason": "end_turn", "usage": (turnUsage{}).acp()}, nil
	}

	// 1) 回显用户输入块并收集图片、resource/PDF 附件
	var text strings.Builder
	var mediaItems []InlineData
	for _, b := range p.Prompt {
		switch b.Type {
		case "text":
			text.WriteString(b.Text)
			d.update(s.ID, map[string]any{"sessionUpdate": "user_message_chunk", "content": map[string]any{"type": "text", "text": b.Text}})
		case "image":
			mediaItems = append(mediaItems, InlineData{MimeType: b.MimeType, Data: b.Data, UserUpload: true})
		case "resource":
			if b.Resource != nil && b.Resource.Blob != "" && strings.EqualFold(b.Resource.MimeType, "application/pdf") {
				mediaItems = append(mediaItems, InlineData{MimeType: b.Resource.MimeType, Data: b.Resource.Blob,
					Name: attachmentName(b.Resource.URI), UserUpload: true})
			}
		}
	}
	promptText := text.String()
	now := time.Now()
	paths, err := d.saveUploads(s.ID, mediaItems, now)
	if err != nil {
		return nil, err
	}
	var imagePaths []string
	for i := range mediaItems {
		mediaItems[i].Path = paths[i]
		if mediaItems[i].Name == "" {
			mediaItems[i].Name = filepath.Base(paths[i])
		}
		if strings.HasPrefix(mediaItems[i].MimeType, "image/") {
			imagePaths = append(imagePaths, paths[i])
		}
	}
	up := uploadMedia(mediaItems) // 本地落盘保留原件;agent 与标题共用压缩后的图片和原始 PDF

	// 2) 新对话先起标题(与第一轮生成并发,同 agy)
	if !s.titled {
		s.titled = true
		go d.generateTitle(s.ID, s.ID, promptText, up)
	}

	// 3) 拼 agy 的用户输入
	var u strings.Builder
	u.WriteString("<USER_REQUEST>\n" + promptText + "\n</USER_REQUEST>\n<ADDITIONAL_METADATA>\nThe current local time is: " + utcStamp(now) + ".\n")
	if len(imagePaths) > 0 {
		u.WriteString(fmt.Sprintf("\nThe user has uploaded %d image(s):\n", len(imagePaths)))
		for _, pth := range imagePaths {
			u.WriteString("- " + pth + "\n")
		}
		u.WriteString("You can embed this image in an artifact if you need the USER to review it.\n")
	}
	u.WriteString("</ADDITIONAL_METADATA>")
	if model.DisplayName != s.announcedModel {
		from := s.announcedModel
		if from == "" {
			from = "None"
		}
		u.WriteString("\n<USER_SETTINGS_CHANGE>\nThe user changed setting `Model Selection` from " + from + " to " + model.DisplayName + settingsChangeTail)
		s.announcedModel = model.DisplayName
	}
	userParts := []Part{{Text: strp(u.String())}}
	for i := range up {
		userParts = append(userParts, Part{Inline: &up[i]})
	}
	s.Contents = append(s.Contents, Content{Role: "user", Parts: userParts})
	enforceUserMediaBudget(s.Contents)
	s.recordStep(trajStep{Kind: trajUser, Text: promptText})
	s.Steps++
	lastExec := ""
	if s.prompts > 0 {
		lastExec = s.lastExecID
	}
	s.prompts++
	s.lastExecID = ids.UUID()

	var usage turnUsage
	system := RenderSystemPromptMode(d.home, s.Cwd, s.ID, s.MCPServer, s.MCPTools, s.AppendText, model.Guidelines, s.MCPLazy)
	for {
		if ctx.Err() != nil {
			return map[string]any{"stopReason": "cancelled", "usage": usage.acp()}, nil
		}
		body, err := RenderAgent(AgentRequest{
			Cascade: s.ID, Trajectory: s.Trajectory, UnixMilli: time.Now().UnixMilli(),
			StepIndex: s.Steps, ModelCalls: s.ModelCalls, LastExecutionID: lastExec,
			Model: model, System: system, MCPServer: s.MCPServer, MCPTools: s.MCPTools, MCPLazy: s.MCPLazy, Contents: s.Contents,
			ResourceTools: d.mcpEverRegistered(), Used: s.used.With(model),
		})
		if err != nil {
			return nil, err
		}
		s.ModelCalls++
		s.used = s.used.With(model)
		res, err := d.generateWithRetry(ctx, s.ID, body)
		if err != nil {
			if errors.Is(err, context.Canceled) {
				return map[string]any{"stopReason": "cancelled", "usage": usage.acp()}, nil
			}
			if errors.Is(err, ErrAuth) {
				return nil, ErrAuth
			}
			var ae *APIError
			if errors.As(err, &ae) {
				if ae.HTTPStatus == 401 {
					return nil, ErrAuth
				}
				// agy:重试用尽 / 不可重试 → 行内报错后正常收尾(网关的 classify_inline_error 解析此行)
				d.update(s.ID, map[string]any{"sessionUpdate": "agent_message_chunk", "content": map[string]any{"type": "text",
					"text": "\n⚠ " + ae.Error() + "\n"}})
				return map[string]any{"stopReason": "end_turn", "usage": usage.acp()}, nil
			}
			return nil, err
		}
		usage.add(res.usage)
		if res.usage != nil {
			s.lastUsage = res.usage.TotalTokenCount
			d.update(s.ID, map[string]any{"sessionUpdate": "usage_update", "used": res.usage.TotalTokenCount, "size": model.MaxTokens})
		}
		mc := res.modelContent()
		mc.GenNonGemini = model.IsNonGemini()
		mc.ToolThought = res.toolThoughtFor(model)
		s.Contents = append(s.Contents, mc)
		modelStep := s.Steps
		s.recordStep(trajStep{Kind: trajModel, Thought: res.thought, Text: res.text, Calls: res.calls})
		s.Steps++
		if len(res.calls) == 0 {
			stop := "end_turn"
			if res.finish == "MAX_TOKENS" {
				stop = "max_tokens"
			}
			return map[string]any{"stopReason": stop, "usage": usage.acp()}, nil
		}
		var respParts []Part
		for k, fc := range res.calls {
			// agy 的 pre-tool hook:先跑安全监控(目录要求时),再请求权限、执行
			d.runPreToolMonitors(ctx, s.ID, s.Trajectory, s.traj, model, modelStep, k, fc)
			fr := d.runTool(ctx, s, fc, s.Steps)
			respParts = append(respParts, Part{Resp: fr})
			s.recordStep(trajStep{Kind: trajEnv, Call: fc, Output: fr.Output, Error: fr.Error})
			s.Steps++
		}
		s.Contents = append(s.Contents, Content{Role: "model", Parts: respParts})
	}
}

// recordStep 追加一条内部轨迹;下标必须与步骤号一致(否则监控渲染会错位,宁可不记)。
func (s *Session) recordStep(st trajStep) {
	if len(s.traj) == s.Steps {
		s.traj = append(s.traj, st)
	}
}

// genResult 是一次模型调用的聚合结果。
type genResult struct {
	thought   string
	text      string
	calls     []FunctionCall
	signature string
	sigOnText bool
	usage     *upsse.Usage
	finish    string
}

// modelContent 按 agy 规则写回历史:工具步只保留 functionCall(签名挂第一个);
// 文本步保留非空思考文本 + 带签名的正文。工具步的思考文本另存 Content.ToolThought(见 toolThoughtFor)。
func (r *genResult) modelContent() Content {
	var parts []Part
	if len(r.calls) > 0 {
		for i := range r.calls {
			p := Part{Call: &r.calls[i]}
			if i == 0 {
				p.Signature = r.signature
			}
			parts = append(parts, p)
		}
		return Content{Role: "model", Parts: parts}
	}
	if r.thought != "" {
		parts = append(parts, Part{Text: strp(r.thought), Thought: true})
	}
	parts = append(parts, Part{Text: strp(r.text), Signature: r.signature})
	return Content{Role: "model", Parts: parts}
}

// toolThoughtFor:Claude 生成的工具步的思考文本(存进 Content.ToolThought);其它情况为空。
func (r *genResult) toolThoughtFor(m ModelInfo) string {
	if len(r.calls) == 0 || !m.IsClaude() {
		return ""
	}
	return r.thought
}

func (d *Daemon) generateWithRetry(ctx context.Context, sessionID string, body []byte) (*genResult, error) {
	return d.generateWithRetryHook(ctx, sessionID, body, nil)
}

// generateWithRetryHook 同 generateWithRetry;onAttempt 每次发请求前调用(统计尝试次数)。
func (d *Daemon) generateWithRetryHook(ctx context.Context, sessionID string, body []byte, onAttempt func()) (*genResult, error) {
	attempt := 0
	model := bodyModel(body)
	// 本请求连续收到通用 429 的次数与第一次的时刻(谷歌内容风控识别,见 promptblock.go)。
	genericFails := 0
	var firstGeneric time.Time
	sawGeneric := false // 本请求收到过通用 429(不随「连续」计数清零,用于记恢复)
	for {
		attempt++
		if onAttempt != nil {
			onAttempt()
		}
		if d.testGen != nil {
			return d.testGen(body)
		}
		t0 := time.Now()
		var res *genResult
		var err error
		if d.testGenRetry != nil {
			res, err = d.testGenRetry(body)
		} else {
			res, err = d.generateOnce(ctx, sessionID, body)
		}
		if err == nil {
			if sawGeneric {
				// 收到过通用 429 又成功了:这段时间是真限流,暂停本模型的内容判定(见 promptblock.go)
				d.health.markRecovered(model, time.Now())
			}
			log.Printf("生成成功: bytes=%d attempt=%d ms=%d", len(body), attempt, time.Since(t0).Milliseconds())
			return res, nil
		}
		var ae *APIError
		if errors.As(err, &ae) {
			raw := strings.Join(strings.Fields(ae.Raw), " ")
			if len(raw) > 1500 {
				raw = raw[:1500]
			}
			log.Printf("生成失败: bytes=%d attempt=%d http=%d status=%s reason=%s retryDelay=%s retryAfter=%s raw=%s",
				len(body), attempt, ae.HTTPStatus, ae.Status, ae.Reason, ae.RetryDelay, ae.RetryAfter, raw)
		} else {
			log.Printf("生成失败: bytes=%d attempt=%d err=%v", len(body), attempt, err)
		}
		// 401:真 agy 会换令牌再试。重新读令牌文件(网关可能刚续期)再试一次,仍 401 才报未认证。
		if errors.As(err, &ae) && ae.HTTPStatus == 401 && attempt == 1 {
			d.tokens.invalidate()
			continue
		}
		if errors.As(err, &ae) && isGenericExhausted(ae) {
			if genericFails == 0 {
				firstGeneric = time.Now()
			}
			genericFails++
			sawGeneric = true
			suspect := suspectBlock(ctx)
			if d.health.promptBlocked(model, firstGeneric, genericFails, time.Now(), suspect) {
				log.Printf("判定内容被上游风控拦截: model=%s generic429=%d suspect=%v first_ago_ms=%d other_admitted_ago_ms=%d",
					model, genericFails, suspect, time.Since(firstGeneric).Milliseconds(), time.Since(d.health.lastAdmitted(model)).Milliseconds())
				return nil, promptBlockedError(ae)
			}
		} else {
			genericFails = 0 // 「连续」被打断:中间夹了别的错误就重新计数
		}
		if !errors.As(err, &ae) || !ae.Retryable() || attempt > retryMaxRetries {
			if ae != nil && genericFails > 0 && isGenericExhausted(ae) {
				// 重试用尽、结尾是一串通用 429:告诉网关连续几次、护栏是否按住了判定(见 APIError.GenericRun)
				ae.GenericRun = genericFails
				ae.GuardHeld = d.health.recoveryActive(model, time.Now())
			}
			return nil, err
		}
		d.update(sessionID, map[string]any{"sessionUpdate": "agent_message_chunk", "content": map[string]any{"type": "text",
			"text": fmt.Sprintf("\n⚠ API error (attempt %d): %s\n", attempt, ae.Error())}})
		wait := backoff(attempt)
		if d.testBackoff != nil {
			wait = d.testBackoff(attempt)
		}
		if ae.RetryDelay > wait {
			wait = ae.RetryDelay
		}
		if ae.RetryAfter > wait {
			wait = ae.RetryAfter
		}
		select {
		case <-ctx.Done():
			return nil, ctx.Err()
		case <-time.After(wait):
		}
	}
}

func (d *Daemon) generateOnce(ctx context.Context, sessionID string, body []byte) (*genResult, error) {
	rd, closer, err := d.streamGenerate(ctx, body)
	if err != nil {
		return nil, err
	}
	// 谷歌接受了这次请求(200):记「本号这个模型此刻没在拦/限」,按接受时刻而非生成结束时刻(promptblock.go)
	d.health.markAdmitted(bodyModel(body), time.Now())
	defer closer.Close()
	res := &genResult{}
	for {
		ch, err := rd.Next()
		if err == io.EOF {
			break
		}
		if err != nil {
			return nil, err
		}
		if ch.Usage != nil {
			res.usage = ch.Usage
		}
		if ch.FinishReason != "" {
			res.finish = ch.FinishReason
		}
		for _, p := range ch.Parts {
			if p.ThoughtSignature != "" && res.signature == "" {
				res.signature = p.ThoughtSignature
			}
			switch {
			case p.FunctionCall != nil:
				res.calls = append(res.calls, FunctionCall{ID: p.FunctionCall.ID, Name: p.FunctionCall.Name, Args: p.FunctionCall.Args})
			case p.Thought:
				if p.Text != "" {
					res.thought += p.Text
					d.update(sessionID, map[string]any{"sessionUpdate": "agent_thought_chunk", "content": map[string]any{"type": "text", "text": p.Text}})
				}
			default:
				if p.Text != "" {
					res.text += p.Text
					d.update(sessionID, map[string]any{"sessionUpdate": "agent_message_chunk", "content": map[string]any{"type": "text", "text": p.Text}})
				}
			}
		}
	}
	return res, nil
}

// generateTitle 发起标题请求(requestType=checkpoint),成功后通知 session_info_update。
// cascade 用于 1.5.18 的按会话 sessionId(ACP 路径 sessionID 就是 cascade_id)。
func (d *Daemon) generateTitle(sessionID, cascade, promptText string, images []InlineData) {
	if d.testGen != nil {
		return
	}
	body := RenderTitle(cascade, promptText, titleMediaWithinBudget(images))
	ctx, cancel := context.WithTimeout(d.ctx, 2*time.Minute)
	defer cancel()
	rd, closer, err := d.streamGenerate(ctx, body)
	if err != nil {
		return
	}
	defer closer.Close()
	var title strings.Builder
	for {
		ch, err := rd.Next()
		if err != nil {
			break
		}
		for _, p := range ch.Parts {
			if !p.Thought {
				title.WriteString(p.Text)
			}
		}
	}
	if t := strings.TrimSpace(title.String()); t != "" {
		d.update(sessionID, map[string]any{"sessionUpdate": "session_info_update", "title": t})
	}
}

func validPathComponent(s string) bool {
	return s != "" && !strings.ContainsAny(s, "/\\") && !strings.Contains(s, "..")
}

func validConversationID(conv string) bool {
	return validPathComponent(conv)
}

func (d *Daemon) saveUploads(conv string, images []InlineData, now time.Time) ([]string, error) {
	if !validConversationID(conv) {
		return nil, fmt.Errorf("会话 ID 含非法路径字符")
	}
	dir := filepath.Join(d.home, ".gemini", "antigravity-cli", "brain", conv, ".user_uploaded")
	if err := os.MkdirAll(dir, 0o700); err != nil {
		return nil, err
	}
	var paths []string
	for i, img := range images {
		ext := ".png"
		if exts, _ := mime.ExtensionsByType(img.MimeType); len(exts) > 0 {
			ext = exts[0]
			if img.MimeType == "image/jpeg" {
				ext = ".jpg"
			}
		}
		name := fmt.Sprintf("uploaded_media_%d_%d%s", i, now.UnixMilli(), ext)
		pth := filepath.Join(dir, name)
		if raw, err := base64.StdEncoding.DecodeString(img.Data); err == nil {
			_ = os.WriteFile(pth, raw, 0o600)
		}
		paths = append(paths, pth)
	}
	return paths, nil
}

// ---- 工具执行 ----

func (d *Daemon) toolCallUpdate(sessionID, kind string, fc FunctionCall, status string) map[string]any {
	args := fc.Args
	if len(args) == 0 {
		args = json.RawMessage("{}")
	}
	return map[string]any{
		"sessionUpdate": kind, "toolCallId": fc.ID, "name": fc.Name, "args": args,
		"status": status, "kind": "other", "title": "Run " + fc.Name, "rawInput": args,
	}
}

func (d *Daemon) requestPermission(ctx context.Context, sessionID string, fc FunctionCall) bool {
	params := map[string]any{
		"sessionId": sessionID,
		"toolCall":  d.toolCallUpdate(sessionID, "tool_call", fc, "pending"),
		"options": []map[string]string{
			{"optionId": "allow", "name": "Allow", "kind": "allow_once"},
			{"optionId": "deny", "name": "Deny", "kind": "reject_once"},
		},
	}
	raw, err := d.conn.Call(ctx, "session/request_permission", params)
	if err != nil {
		return false
	}
	var r struct {
		Outcome struct {
			OptionID string `json:"optionId"`
		} `json:"outcome"`
	}
	_ = json.Unmarshal(raw, &r)
	return r.Outcome.OptionID == "allow"
}

// argsForClientTool:交给客户端 MCP 工具的参数。toolSummary 是 agy 注入的,默认剥掉;
// 客户端工具自己声明了 toolSummary 时保留(对齐 agy 1.5.2「Fixed MCP tools that declare their own
// explanation, toolSummary, toolAction, or waitForPreviousTools parameter receiving calls without
// that argument」;否则 agy 客户端的 run_command 等必填 toolSummary 的工具会报 missing property)。
func argsForClientTool(args json.RawMessage, short string, tools []schema.MCPTool) json.RawMessage {
	for _, t := range tools {
		if t.Name == short && schema.DeclaresProperty(t, "toolSummary") {
			return args
		}
	}
	return stripToolSummary(args)
}

func stripToolSummary(args json.RawMessage) json.RawMessage {
	var m map[string]json.RawMessage
	if json.Unmarshal(args, &m) != nil {
		return args
	}
	delete(m, "toolSummary")
	b, _ := json.Marshal(m)
	return b
}

// step = 该工具结果在轨迹里的步骤号(截断落盘路径用)。
func (d *Daemon) runTool(ctx context.Context, s *Session, fc FunctionCall, step int) *FunctionResponse {
	d.update(s.ID, d.toolCallUpdate(s.ID, "tool_call", fc, "in_progress"))
	d.update(s.ID, d.toolCallUpdate(s.ID, "tool_call_update", fc, "pending"))
	fr := &FunctionResponse{ID: fc.ID, Name: fc.Name}
	prefix := "mcp_" + s.MCPServer + "_"
	lazyMCP := s.mcp != nil && s.MCPLazy && fc.Name == "call_mcp_tool"
	isMCP := s.mcp != nil && (strings.HasPrefix(fc.Name, prefix) || lazyMCP)

	if isMCP || !isReadOnlyBuiltin(fc.Name) {
		if !d.requestPermission(ctx, s.ID, fc) {
			// TODO(golden 待补录):agy 被拒后写回历史的确切文案;二进制候选 "User denied permission for %s."
			fr.Error = strp("Encountered error in tool execution: User denied permission for " + fc.Name + ".")
			d.update(s.ID, d.toolCallUpdate(s.ID, "tool_call_update", fc, "failed"))
			return fr
		}
	}
	d.update(s.ID, d.toolCallUpdate(s.ID, "tool_call_update", fc, "in_progress"))

	switch {
	case isMCP:
		name := strings.TrimPrefix(fc.Name, prefix)
		args := argsForClientTool(fc.Args, name, s.MCPTools)
		if lazyMCP {
			var parseErr error
			name, args, parseErr = parseLazyMCPCall(fc.Args, s.MCPServer, s.MCPTools)
			if parseErr != nil {
				fr.Error = strp("Encountered error in tool execution: " + parseErr.Error())
				break
			}
			args = argsForClientTool(args, name, s.MCPTools)
		}
		meta := mcpc.CallMetadata{
			ArtifactsDir:       filepath.Join(d.home, ".gemini", "antigravity-cli", "brain", s.ID),
			ConversationID:     s.ID,
			RootConversationID: s.ID,
			ProgressToken:      s.Trajectory + ":" + strconv.Itoa(step),
		}
		res, err := s.mcp.CallTool(ctx, name, args, meta)
		switch {
		case err != nil && errors.Is(err, context.DeadlineExceeded):
			fr.Error = strp(fmt.Sprintf("Encountered error in tool execution: MCP tool call to server %q timed out after %s: context deadline exceeded", s.MCPServer, mcpc.CallTimeout))
		case err != nil:
			fr.Error = strp("Encountered error in tool execution: " + err.Error())
		case res.IsError:
			fr.Error = strp("Encountered error in tool execution: " + joinText(res.Content))
		default:
			// MCP 结果只有工具原文和 artifact URI,不带时间戳或结果 _meta。
			output := joinText(res.Content)
			mediaIndex := 0
			for _, c := range res.Content {
				if c.Type != "image" || c.Data == "" {
					continue
				}
				inline, uri, offloadErr := d.offloadMCPMedia(s.ID, step, mediaIndex, c.MimeType, c.Data)
				mediaIndex++
				fr.Parts = append(fr.Parts, inline)
				if offloadErr != nil {
					log.Printf("MCP 媒体落盘失败: %v", offloadErr)
				} else {
					output = appendOffloadedOutput(output, uri)
				}
			}
			out := d.finishToolOutput(s.ID, step, output)
			fr.Output = &out
		}
	case fc.Name == "read_file", fc.Name == "update_steps":
		d.readFile(fr, fc, s.ID)
		if fr.Output != nil && fr.Parts == nil {
			out := d.finishToolOutput(s.ID, step, *fr.Output)
			fr.Output = &out
		}
	case fc.Name == "search_web":
		// 官方自己发一次 web_search 数据面请求(用本号额度),把 grounding 折成带引用的文本。
		text, err := d.searchWeb(ctx, fc.Args)
		if err != nil {
			fr.Error = strp("Encountered error in tool execution: " + err.Error())
		} else {
			out := d.finishToolOutput(s.ID, step, text)
			fr.Output = &out
		}
	default:
		fr.Error = strp("Encountered error in tool execution: tool " + fc.Name + " is not available")
	}
	status := "completed"
	if fr.Error != nil {
		status = "failed"
	}
	d.update(s.ID, d.toolCallUpdate(s.ID, "tool_call_update", fc, status))
	return fr
}

// isReadOnlyBuiltin:不向客户端请权限的内置工具。依据 2026-12-10 官方 1.5.28 抓包的权限请求记录:
// 20 次请求里只有 call_mcp_tool / run_command / write_file,同一批会话里的 read_file(2 次)、
// search_web(3 次)、update_steps(多次)都没有请求过权限。
func isReadOnlyBuiltin(name string) bool {
	switch name {
	case "read_file", "search_web", "update_steps":
		return true
	}
	return false
}

func joinText(cs []mcpc.Content) string {
	var b strings.Builder
	for _, c := range cs {
		if c.Type == "text" {
			b.WriteString(c.Text)
		}
	}
	return b.String()
}
