package agent

import (
	"encoding/json"
	"os"
	"reflect"
	"strings"
	"testing"
)

// 12-06 猜数字实验:Claude 工具步只回签名时下一步看不到上一步的思考(每步重想)。
// 工具步思考另存 Content.ToolThought,只在目标是 Claude 且该步带签名时渲染在 functionCall 前;
// Gemini / GPT-OSS 目标的请求字节不变。

type partView struct {
	Text      *string         `json:"text"`
	Thought   bool            `json:"thought"`
	Signature string          `json:"thoughtSignature"`
	Call      json.RawMessage `json:"functionCall"`
}

func modelParts(t *testing.T, body []byte) [][]partView {
	t.Helper()
	var v struct {
		Request struct {
			Contents []struct {
				Role  string     `json:"role"`
				Parts []partView `json:"parts"`
			} `json:"contents"`
		} `json:"request"`
	}
	if err := json.Unmarshal(body, &v); err != nil {
		t.Fatal(err)
	}
	var out [][]partView
	for _, c := range v.Request.Contents {
		if c.Role == "model" {
			out = append(out, c.Parts)
		}
	}
	return out
}

func toolStepHistory(sig, thought string) []Content {
	return []Content{
		{Role: "user", Parts: []Part{{Text: strp("q")}}},
		{Role: "model", GenNonGemini: true, ToolThought: thought, Parts: []Part{
			{Call: &FunctionCall{ID: "c1", Name: "a", Args: json.RawMessage(`{}`)}, Signature: sig},
			{Call: &FunctionCall{ID: "c2", Name: "b", Args: json.RawMessage(`{}`)}},
		}},
		{Role: "user", Parts: []Part{{Text: strp("next")}}},
	}
}

func renderTarget(t *testing.T, m ModelInfo, cs []Content) []byte {
	t.Helper()
	b, err := RenderAgent(AgentRequest{Cascade: "c", Trajectory: "t", UnixMilli: 1, StepIndex: 2,
		Model: m, System: "s", Contents: cs, Used: UsedLabels{}.With(m)})
	if err != nil {
		t.Fatal(err)
	}
	return b
}

func TestToolThoughtFor(t *testing.T) {
	c := loadClaudeCatalog(t)
	calls := []FunctionCall{{ID: "c1", Name: "a", Args: json.RawMessage(`{}`)}}
	r := &genResult{thought: "picked 587", signature: "S", calls: calls}
	if got := r.toolThoughtFor(c.Models["claude-sonnet-5-5-high"]); got != "picked 587" {
		t.Fatalf("Claude 工具步应记下思考: %q", got)
	}
	if got := r.toolThoughtFor(c.Models["gpt-oss-120b-medium"]); got != "" {
		t.Fatalf("GPT-OSS 不记: %q", got)
	}
	if got := (&genResult{thought: "x", text: "t"}).toolThoughtFor(c.Models["claude-sonnet-5-5-high"]); got != "" {
		t.Fatalf("文本步不走这里(思考已在 parts 里): %q", got)
	}
	if mc := r.modelContent(); len(mc.Parts) != 1 || mc.Parts[0].Thought {
		t.Fatalf("modelContent 的 parts 形态不变: %+v", mc.Parts)
	}
}

// 渲染:Claude 目标带签名 → 思考 + 带签名调用 + 其余调用;无签名 → 不带;Gemini / GPT-OSS → 字节与无 ToolThought 完全一致。
func TestContentsForTargetToolThought(t *testing.T) {
	c := loadClaudeCatalog(t)
	sonnet := c.Models["claude-sonnet-5-5-high"]
	gptoss := c.Models["gpt-oss-120b-medium"]
	gemini := ModelInfo{ID: "gemini-4-neon-low", Enum: "MODEL_PLACEHOLDER_M60", ModelProvider: modelProviderGoogle, ThinkingLevel: 1}

	in := toolStepHistory("SIGC", "picked 587")
	got := modelParts(t, renderTarget(t, sonnet, in))[0]
	if len(got) != 3 || !got[0].Thought || got[0].Text == nil || *got[0].Text != "picked 587" || got[0].Signature != "" ||
		got[1].Call == nil || got[1].Signature != "SIGC" || got[2].Call == nil || got[2].Signature != "" {
		t.Fatalf("Claude 目标应为 思考 → 带签名的第 1 个调用 → 第 2 个调用: %+v", got)
	}
	if !reflect.DeepEqual(in, toolStepHistory("SIGC", "picked 587")) {
		t.Fatal("不能改动调用方的历史")
	}

	if got := modelParts(t, renderTarget(t, sonnet, toolStepHistory("", "picked 587")))[0]; len(got) != 2 || got[0].Thought {
		t.Fatalf("无签名时不带思考(防 400 thinking.signature): %+v", got)
	}

	for _, m := range []ModelInfo{gemini, gptoss} {
		with := renderTarget(t, m, toolStepHistory("SIGC", "picked 587"))
		without := renderTarget(t, m, toolStepHistory("SIGC", ""))
		if string(with) != string(without) {
			t.Fatalf("%s 目标的请求字节不应受 ToolThought 影响", m.ID)
		}
	}
}

// 续轮(continue):同一会话 Claude 工具步的思考随历史发给上游;落盘再读回后仍在。
func TestWireClaudeToolStepThoughtInHistory(t *testing.T) {
	t.Setenv("AGY_WIRE_TEST_MCP_SUFFIXES", "deadbeef")
	calls := []FunctionCall{{ID: "call_1", Name: "mcp_c_deadbeef_Bash", Args: json.RawMessage(`{"command":"ls","toolSummary":"List"}`)}}
	fg := &fakeGen{results: []*genResult{{thought: "picked 587", calls: calls, signature: "SIGC"}, {text: "done"}}}
	d := newWireTestDaemon(t, fg, nil)
	d.ctrl.catalog = loadClaudeCatalog(t)
	u1 := wireTurn{Kind: "user", FP: "u1", Text: "do it"}
	r1 := chat(t, d, baseParams("claude-sonnet-5-5-high", u1))
	tcs, ok := r1["toolCalls"].([]wireToolCallOut)
	if !ok || len(tcs) != 1 {
		t.Fatalf("应返回 1 个 tool_use: %v", r1)
	}
	a1 := wireTurn{Kind: "assistant", FP: "a1", ToolUses: []wireToolUse{{ID: tcs[0].ID, Name: "Bash"}}}
	res := wireTurn{Kind: "results", FP: "r1", Results: []wireResult{{ID: tcs[0].ID, Content: []wireContentItem{{Type: "text", Text: "a.txt"}}}}}
	r2 := chat(t, d, baseParams("claude-sonnet-5-5-high", u1, a1, res))
	if r2["mode"] != "continue" {
		t.Fatalf("应为续轮: %v", r2["mode"])
	}
	got := modelParts(t, fg.bodies[1])[0]
	if len(got) != 2 || !got[0].Thought || *got[0].Text != "picked 587" || got[1].Call == nil || got[1].Signature != "SIGC" {
		t.Fatalf("工具步应为 思考 + 带签名的 functionCall: %+v", got)
	}
	// 落盘读回(新的 wireStore,不走内存缓存):ToolThought 要在
	hasTT := func(cv *wireConv) bool {
		for _, c := range cv.Contents {
			if c.ToolThought == "picked 587" {
				return true
			}
		}
		return false
	}
	cv := newWireStore(d.home).load("agy-conv:test")
	if cv == nil || !hasTT(cv) {
		t.Fatal("从文件读回的历史应保留 ToolThought")
	}
	// 旧版会话文件(没有 ToolThought 字段)照常读回,字段为空
	path := d.wire.path("agy-conv:test")
	raw, err := os.ReadFile(path)
	if err != nil {
		t.Fatal(err)
	}
	var m map[string]any
	if err := json.Unmarshal(raw, &m); err != nil {
		t.Fatal(err)
	}
	for _, c := range m["Contents"].([]any) {
		delete(c.(map[string]any), "ToolThought")
	}
	old, _ := json.Marshal(m)
	if strings.Contains(string(old), "ToolThought") {
		t.Fatal("构造旧文件失败")
	}
	if err := os.WriteFile(path, old, 0o600); err != nil {
		t.Fatal(err)
	}
	cv = newWireStore(d.home).load("agy-conv:test")
	if cv == nil || hasTT(cv) || len(cv.Contents) == 0 {
		t.Fatal("旧版会话文件应能读回且无 ToolThought")
	}
}

func TestSignatureTagClaude(t *testing.T) {
	c := loadClaudeCatalog(t)
	cl := tagSignature("S", c.Models["claude-sonnet-5-5-high"])
	ng := tagSignature("S", c.Models["gpt-oss-120b-medium"])
	if !sigFromClaude(cl) || sigFromClaude(ng) || sigFromClaude("S") || sigFromClaude(sigNonGeminiPrefix+"S") {
		t.Fatalf("只有 Claude 签名带 Claude 标记: %q %q", cl, ng)
	}
	for _, s := range []string{cl, ng} {
		if sig, nonGemini := untagSignature(s); sig != "S" || !nonGemini {
			t.Fatalf("剥标记: %q → %q %v", s, sig, nonGemini)
		}
	}
}

// 重建(rebuild):带签名的 Claude 工具步还原思考;无签名不带;重建目标是 GPT-OSS 时不带。
func TestWireRebuildClaudeToolStepThought(t *testing.T) {
	for _, tc := range []struct {
		name, model, sig string
		wantThought      bool
	}{
		{"Claude 签名", "claude-sonnet-5-5-high", sigClaudePrefix + "SIGC", true},
		{"Claude 无签名", "claude-sonnet-5-5-high", "", false},
		{"旧版/GPT-OSS 签名(来源不确定)", "claude-sonnet-5-5-high", sigNonGeminiPrefix + "SIGC", false},
		{"目标 GPT-OSS", "gpt-oss-120b-medium", sigClaudePrefix + "SIGC", false},
	} {
		fg := &fakeGen{results: []*genResult{{text: "ok"}}}
		d := newWireTestDaemon(t, fg, nil)
		d.ctrl.catalog = loadClaudeCatalog(t)
		turns := []wireTurn{
			{Kind: "user", FP: "u1", Text: "first"},
			{Kind: "assistant", FP: "a1", Thinking: "picked 587", Signature: tc.sig,
				ToolUses: []wireToolUse{
					{ID: "toolu_a", Name: "Bash", Input: json.RawMessage(`{"command":"ls"}`)},
					{ID: "toolu_b", Name: "Bash", Input: json.RawMessage(`{"command":"pwd"}`)},
				},
				CallMeta: map[string]wireCallMeta{"toolu_a": {GemID: "call_9"}, "toolu_b": {GemID: "call_10"}}},
			{Kind: "results", FP: "r1", Results: []wireResult{
				{ID: "toolu_a", Content: []wireContentItem{{Type: "text", Text: "x"}}},
				{ID: "toolu_b", Content: []wireContentItem{{Type: "text", Text: "y"}}},
			}},
			{Kind: "assistant", FP: "a2", Text: "seen"},
			{Kind: "user", FP: "u2", Text: "second"},
		}
		r := chat(t, d, baseParams(tc.model, turns...))
		if r["mode"] != "new" {
			t.Fatalf("%s: 应为结构化接手: %v", tc.name, r["mode"])
		}
		got := modelParts(t, fg.bodies[0])[0]
		if tc.wantThought {
			if len(got) != 3 || !got[0].Thought || *got[0].Text != "picked 587" || got[0].Signature != "" ||
				got[1].Call == nil || got[1].Signature != "SIGC" || got[2].Call == nil || got[2].Signature != "" {
				t.Fatalf("%s: 应为 思考 → 带签名调用 → 第 2 个调用: %+v", tc.name, got)
			}
		} else if len(got) != 2 || got[0].Thought {
			t.Fatalf("%s: 不应带思考: %+v", tc.name, got)
		}
	}
}
