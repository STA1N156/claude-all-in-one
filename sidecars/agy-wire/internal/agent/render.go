package agent

import (
	"bytes"
	_ "embed"
	"encoding/json"
	"strconv"
	"strings"

	"agywire/internal/ids"
	"agywire/internal/pj"
	"agywire/internal/schema"
)

//go:embed assets/system_prompt.tmpl
var systemPromptTmpl string

//go:embed assets/title_system.txt
var titleSystemPrompt string

//go:embed assets/builtin_tools.json
var builtinToolsRaw []byte

//go:embed assets/mcp_resource_tools.json
var mcpResourceToolsRaw []byte

// hydrogen 的 guidelines 实验模板(目录 template__system_prompts__guidelines)是一段按 agy 内部配置展开的
// Go 模板;线上 58 条 hydrogen 请求展开结果唯一,原样存为资产,按模板 sha256 绑定(见 ctrl.go)。
//
//go:embed assets/guidelines_hydrogen.txt
var guidelinesHydrogen string

// Project 是 consumer 账号的固定 CAIC 项目(golden / 线上一致)。
const Project = "aicode-consumers"

// TitleModel 是起标题请求用的模型(golden 一致)。
const TitleModel = "gemini-3.5-flash-lite"

// Part 是历史里的一个 content part。只用其中一类字段。
type Part struct {
	Text      *string // 文本(含思考文本)
	Thought   bool
	Signature string

	Call *FunctionCall
	Resp *FunctionResponse

	Inline *InlineData
}

// FunctionCall 是模型发起的工具调用(args 保留原始 JSON,渲染时按 Struct 规则排序键)。
type FunctionCall struct {
	ID   string
	Name string
	Args json.RawMessage
}

// FunctionResponse 是 agy 写回历史的工具结果(output 与 error 二选一)。
type FunctionResponse struct {
	ID     string
	Name   string
	Output *string
	Error  *string
	Parts  []InlineData
}

// InlineData 是图片 / PDF 等二进制内容。
type InlineData struct {
	MimeType string
	Data     string // base64
}

// Content 是一条历史(一个 trajectory step)。
type Content struct {
	Role  string // user / model
	Parts []Part
}

func strp(s string) *string { return &s }

// writePart 按 golden 的原始键序写一个 part。
func writePart(w *pj.Buf, p Part) error {
	w.ObjStart()
	switch {
	case p.Call != nil:
		w.Key("functionCall").ObjStart()
		if p.Call.ID != "" {
			w.Key("id").Str(p.Call.ID)
		}
		w.Key("name").Str(p.Call.Name)
		w.Key("args")
		if err := writeStruct(w, p.Call.Args); err != nil {
			return err
		}
		w.ObjEnd()
		if p.Signature != "" {
			w.Key("thoughtSignature").Str(p.Signature)
		}
	case p.Resp != nil:
		w.Key("functionResponse").ObjStart()
		if p.Resp.ID != "" {
			w.Key("id").Str(p.Resp.ID)
		}
		w.Key("name").Str(p.Resp.Name)
		w.Key("response").ObjStart()
		if p.Resp.Error != nil {
			w.Key("error").Str(*p.Resp.Error)
		} else if p.Resp.Output != nil {
			w.Key("output").Str(*p.Resp.Output)
		}
		w.ObjEnd()
		if len(p.Resp.Parts) > 0 {
			w.Key("parts").ArrStart()
			for _, d := range p.Resp.Parts {
				w.ObjStart().Key("inlineData").ObjStart().Key("mimeType").Str(d.MimeType).Key("data").Str(d.Data).ObjEnd().ObjEnd()
			}
			w.ArrEnd()
		}
		w.ObjEnd()
	case p.Inline != nil:
		w.Key("inlineData").ObjStart().Key("mimeType").Str(p.Inline.MimeType).Key("data").Str(p.Inline.Data).ObjEnd()
	case p.Text != nil:
		w.Key("text").Str(*p.Text)
		if p.Thought {
			w.Key("thought").Bool(true)
		}
		if p.Signature != "" {
			w.Key("thoughtSignature").Str(p.Signature)
		}
	}
	w.ObjEnd()
	return nil
}

// writeStruct 按 google.protobuf.Struct 的 protojson 规则写 args(键排序、数字为 double)。
func writeStruct(w *pj.Buf, raw json.RawMessage) error {
	if len(raw) == 0 {
		w.ObjStart().ObjEnd()
		return nil
	}
	var v any
	dec := json.NewDecoder(strings.NewReader(string(raw)))
	dec.UseNumber()
	if err := dec.Decode(&v); err != nil {
		return err
	}
	if _, ok := v.(map[string]any); !ok {
		v = map[string]any{}
	}
	schema.WriteValue(w, v)
	return nil
}

func writeContents(w *pj.Buf, contents []Content) error {
	w.Key("contents").ArrStart()
	for _, c := range contents {
		w.ObjStart().Key("role").Str(c.Role).Key("parts").ArrStart()
		for _, p := range c.Parts {
			if err := writePart(w, p); err != nil {
				return err
			}
		}
		w.ArrEnd().ObjEnd()
	}
	w.ArrEnd()
	return nil
}

func writeSystem(w *pj.Buf, text string) {
	w.Key("systemInstruction").ObjStart().Key("role").Str("user").Key("parts").ArrStart().
		ObjStart().Key("text").Str(text).ObjEnd().ArrEnd().ObjEnd()
}

// thinkingLevelName 把目录里的 thinkingLevel 数值映射成 genai ThinkingLevel 枚举名。
// golden:flash low/medium/high = 1/2/3 → LOW/MEDIUM/HIGH。未知值按数字输出
// (agy 对新枚举值开 UseEnumNumbers,线上 hydrogen-xhigh 录到数字)。
func thinkingLevelName(level int) (string, bool) {
	switch level {
	case 1:
		return "LOW", true
	case 2:
		return "MEDIUM", true
	case 3:
		return "HIGH", true
	}
	return "", false
}

// AgentRequest 是一次 requestType=agent 生成请求所需的全部输入。
type AgentRequest struct {
	Cascade, Trajectory string
	UnixMilli           int64
	StepIndex           int // = 本次生成的 step 序号(requestId 末段)
	ModelCalls          int // 本轨迹已发起的模型调用次数(labels.request_id 后缀)
	LastExecutionID     string
	Model               ModelInfo
	System              string
	MCPServer           string
	MCPTools            []schema.MCPTool
	// ResourceTools:进程里注册过 MCP 服务器后,agy 给之后所有会话都追加 list_resources / read_resource
	ResourceTools bool
	Contents      []Content
	// Used:本轨迹的 used_* 标记(含本次模型),由调用方用 [UsedLabels.With] 累积。
	Used UsedLabels
}

// UsedLabels 是 labels 里的三个 used_* 标记。agy 按「本轨迹用过什么模型」置真并在轨迹内继承
// (Gemini→Claude 置真,Claude→Gemini 保留),所以按对话累积,不能每次只看当前模型。
//
// 取值(agy 1.5.13 GetModelRequestCustomMetadata 静态分析):
//   - used_claude:API provider 是 Anthropic Vertex;
//   - used_claude_conservative:Claude 或任何非 Google 模型(GPT-OSS 新轨迹也是 true);
//   - used_non_gemini_model:model provider 不是 Google。
//
// 目录没写 modelProvider 时按 Google 处理:现网 Gemini 号的 labels 必须保持全 false 不变。
type UsedLabels struct {
	Claude       bool `json:"claude,omitempty"`
	Conservative bool `json:"conservative,omitempty"`
	NonGemini    bool `json:"non_gemini,omitempty"`
}

const (
	apiProviderAnthropicVertex = "API_PROVIDER_ANTHROPIC_VERTEX"
	modelProviderGoogle        = "MODEL_PROVIDER_GOOGLE"
)

// IsNonGemini 该模型不是 Google 自家模型(Claude / GPT-OSS)。
func (m ModelInfo) IsNonGemini() bool {
	return m.ModelProvider != "" && m.ModelProvider != modelProviderGoogle
}

// With 返回累积了模型 m 之后的标记(不改接收者)。
func (u UsedLabels) With(m ModelInfo) UsedLabels {
	claude := m.APIProvider == apiProviderAnthropicVertex
	nonGemini := m.IsNonGemini() || claude
	return UsedLabels{
		Claude:       u.Claude || claude,
		Conservative: u.Conservative || claude || nonGemini,
		NonGemini:    u.NonGemini || nonGemini,
	}
}

func boolLabel(b bool) string {
	if b {
		return "true"
	}
	return "false"
}

// declsOf 取出资产 `[{"functionDeclarations":[...]}]` 里声明列表的内部(不含外层方括号)。
func declsOf(raw []byte) []byte {
	const head, tail = `[{"functionDeclarations":[`, `]}]`
	s := bytes.TrimSpace(raw)
	if !bytes.HasPrefix(s, []byte(head)) || !bytes.HasSuffix(s, []byte(tail)) {
		panic("工具资产必须是单个 functionDeclarations 包装")
	}
	return s[len(head) : len(s)-len(tail)]
}

// RenderAgent 渲染 agent 生成请求体(字节级对齐 golden)。
func RenderAgent(r AgentRequest) ([]byte, error) {
	var w pj.Buf
	w.ObjStart()
	w.Key("project").Str(Project)
	w.Key("requestId").Str(ids.AgentRequestID(r.Cascade, r.UnixMilli, r.Trajectory, r.StepIndex))
	w.Key("request").ObjStart()
	if err := writeContents(&w, r.Contents); err != nil {
		return nil, err
	}
	writeSystem(&w, r.System)
	// 1.5.18 起 tools 只有一个元素,全部声明(内置 → MCP → 资源工具)放进同一个 functionDeclarations;
	// 1.5.11 是每个工具各包一层(2026-11-26 真 1.5.18 实验号抓包 76/76)。
	w.Key("tools").ArrStart().ObjStart().Key("functionDeclarations").ArrStart()
	w.Raw(declsOf(builtinToolsRaw))
	for _, t := range r.MCPTools {
		if err := schema.WriteToolDecl(&w, r.MCPServer, t); err != nil {
			return nil, err
		}
	}
	if r.ResourceTools || len(r.MCPTools) > 0 {
		w.Raw(declsOf(mcpResourceToolsRaw))
	}
	w.ArrEnd().ObjEnd().ArrEnd()
	// labels 是 map<string,string>:protojson 按键排序
	labels := map[string]string{
		"cascade_id":               r.Cascade,
		"last_step_index":          itoa(r.StepIndex - 1),
		"model_enum":               r.Model.Enum,
		"request_id":               r.Trajectory + "-" + itoa(r.ModelCalls),
		"root_cascade_id":          r.Cascade,
		"trajectory_id":            r.Trajectory,
		"trajectory_source":        "CORTEX_TRAJECTORY_SOURCE_CLI", // 1.5.18 新增
		"used_claude":              boolLabel(r.Used.Claude),
		"used_claude_conservative": boolLabel(r.Used.Conservative),
		"used_non_gemini_model":    boolLabel(r.Used.NonGemini),
	}
	if r.LastExecutionID != "" {
		labels["last_execution_id"] = r.LastExecutionID
	}
	w.Key("labels").ObjStart()
	for _, k := range pj.SortedKeys(labels) {
		w.Key(k).Str(labels[k])
	}
	w.ObjEnd()
	w.Key("generationConfig").ObjStart()
	if r.Model.MaxOutputTokens > 0 {
		w.Key("maxOutputTokens").Int32(r.Model.MaxOutputTokens)
	}
	w.Key("thinkingConfig").ObjStart().Key("includeThoughts").Bool(true)
	if name, ok := thinkingLevelName(r.Model.ThinkingLevel); ok {
		w.Key("thinkingLevel").Str(name)
	} else if r.Model.ThinkingLevel != 0 {
		w.Key("thinkingLevel").Int32(int64(r.Model.ThinkingLevel))
	} else if r.Model.ThinkingBudget > 0 {
		// GPT-OSS:目录给的是数字预算(genairequest 在没有 thinking level 时复制 budget)
		w.Key("thinkingBudget").Int32(r.Model.ThinkingBudget)
	}
	w.ObjEnd().ObjEnd()
	// 1.5.18:sessionId = int64(fnv1a64(cascade_id)) 的十进制;1.5.11 恒为空串的哈希。
	w.Key("sessionId").Str(ids.SessionID(r.Cascade))
	w.ObjEnd()
	w.Key("model").Str(r.Model.ID)
	w.Key("userAgent").Str("antigravity")
	w.Key("requestType").Str("agent")
	w.ObjEnd()
	return w.Bytes(), nil
}

// RenderTitle 渲染起标题请求(requestType=checkpoint,flash-lite,LOW 思考)。
func RenderTitle(cascade, promptText string, images []InlineData) []byte {
	var w pj.Buf
	w.ObjStart()
	w.Key("project").Str(Project)
	w.Key("requestId").Str(ids.PrefixedRequestID("checkpoint"))
	w.Key("request").ObjStart()
	parts := []Part{{Text: strp(promptText)}}
	for i := range images {
		parts = append(parts, Part{Inline: &images[i]})
	}
	_ = writeContents(&w, []Content{{Role: "user", Parts: parts}})
	writeSystem(&w, titleSystemPrompt)
	w.Key("generationConfig").ObjStart().Key("thinkingConfig").ObjStart().
		Key("includeThoughts").Bool(true).Key("thinkingLevel").Str("LOW").ObjEnd().ObjEnd()
	w.Key("sessionId").Str(ids.SessionID(cascade))
	w.ObjEnd()
	w.Key("model").Str(TitleModel)
	w.Key("userAgent").Str("antigravity")
	w.Key("requestType").Str("checkpoint")
	w.ObjEnd()
	return w.Bytes()
}

// RenderSystemPrompt 用模板渲染 agy 的系统提示(golden 37/37 逐字节验证过模板)。
// guidelines 非空时替换模板里 <guidelines> 段的正文(模型目录的 guidelines 实验)。
func RenderSystemPrompt(home, cwd, conversationID, mcpServer string, mcpTools []schema.MCPTool, appendText, guidelines string) string {
	var sec string
	if len(mcpTools) > 0 {
		var b strings.Builder
		// 1.5.18 删去了 eager/lazy 两行说明(2026-11-26 复核抓包 10/10 个 MCP 场景)。
		b.WriteString("<mcp_servers>\nEach MCP server has a directory `<appDataDir>/mcp/<serverName>` containing tool schemas (`<toolName>.json`) and optionally an `instructions.md` file with best practices.\nThe following MCP servers and their available tools are listed below, following this format:\n```\n# <serverName>\nEager:\n<toolName>\nLazy:\n<toolName>\n```\n")
		b.WriteString("# " + mcpServer + "\nEager:\n")
		for _, t := range mcpTools {
			b.WriteString(t.Name + "\n")
		}
		b.WriteString("</mcp_servers>\n")
		sec = b.String()
	}
	s := strings.NewReplacer(
		"{{CONVERSATION_ID}}", conversationID,
		"{{HOME}}", home,
		"{{CWD}}", cwd,
		"{{MCP_SECTION}}", sec,
	).Replace(systemPromptTmpl)
	if guidelines != "" {
		s = replaceSection(s, "guidelines", guidelines)
	}
	return s + appendText
}

func itoa(n int) string { return strconv.Itoa(n) }

// replaceSection 把 "<tag>\n…\n</tag>" 的正文换成 body(模板里该段唯一)。
func replaceSection(s, tag, body string) string {
	open, closeTag := "<"+tag+">\n", "\n</"+tag+">"
	i := strings.Index(s, open)
	j := strings.Index(s, closeTag)
	if i < 0 || j < i {
		return s
	}
	return s[:i+len(open)] + body + s[j:]
}

// HydrogenGuidelines 供离线核对工具使用。
func HydrogenGuidelines() string { return guidelinesHydrogen }
