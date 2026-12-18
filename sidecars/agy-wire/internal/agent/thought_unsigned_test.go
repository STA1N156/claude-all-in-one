package agent

import (
	"strings"
	"testing"
)

// Claude 上游要求 thinking 块带签名:整段无签名的 model 内容发往 Claude 时要去掉思考文本,
// 否则 400「messages.N.content.0.thinking.signature: Field required」(12-05 线上 opus 会话换号后连续失败)。
func TestUnsignedThoughtDroppedForClaudeTarget(t *testing.T) {
	c := loadClaudeCatalog(t)
	sonnet := c.Models["claude-sonnet-5-5-high"]
	gemini := ModelInfo{ID: "gemini-4-neon-low", Enum: "MODEL_PLACEHOLDER_M60", ModelProvider: modelProviderGoogle, ThinkingLevel: 1}
	render := func(m ModelInfo, cs []Content) string {
		b, err := RenderAgent(AgentRequest{Cascade: "c", Trajectory: "t", UnixMilli: 1, StepIndex: 2,
			Model: m, System: "s", Contents: cs, Used: UsedLabels{}.With(m)})
		if err != nil {
			t.Fatal(err)
		}
		return string(b)
	}
	thoughtCount := func(s string) int { return strings.Count(s, `"thought":true`) }

	// 1. 重建时签名验不过:Claude 生成、整段无签名
	unsigned := []Content{
		{Role: "user", Parts: []Part{{Text: strp("q1")}}},
		{Role: "model", GenNonGemini: true, Parts: []Part{{Text: strp("think"), Thought: true}, {Text: strp("a1")}}},
		{Role: "user", Parts: []Part{{Text: strp("q2")}}},
	}
	got := render(sonnet, unsigned)
	if thoughtCount(got) != 0 || !strings.Contains(got, `"a1"`) {
		t.Fatalf("无签名的思考文本应去掉、正文保留: %s", got)
	}
	if !unsigned[1].Parts[0].Thought || len(unsigned[1].Parts) != 2 {
		t.Fatal("不能改动调用方的历史")
	}
	if thoughtCount(render(gemini, unsigned)) != 1 {
		t.Fatal("目标是 Gemini 时不动")
	}

	// 2. Claude 自己的带签名历史:思考与签名都保留(同号续聊 12-05 实测可用)
	signed := []Content{
		{Role: "user", Parts: []Part{{Text: strp("q1")}}},
		{Role: "model", GenNonGemini: true, Parts: []Part{{Text: strp("think"), Thought: true}, {Text: strp("a1"), Signature: "CSIG"}}},
		{Role: "user", Parts: []Part{{Text: strp("q2")}}},
	}
	got = render(sonnet, signed)
	if thoughtCount(got) != 1 || !strings.Contains(got, `"thoughtSignature":"CSIG"`) {
		t.Fatalf("带签名的 Claude 历史应原样保留: %s", got)
	}

	// 3. Gemini→Claude:剥掉 Gemini 签名后整段无签名,思考文本一并去掉
	gem := []Content{
		{Role: "user", Parts: []Part{{Text: strp("q1")}}},
		{Role: "model", Parts: []Part{{Text: strp("think"), Thought: true}, {Text: strp("a1"), Signature: "GEMSIG"}}},
		{Role: "user", Parts: []Part{{Text: strp("q2")}}},
	}
	got = render(sonnet, gem)
	if thoughtCount(got) != 0 || strings.Contains(got, "GEMSIG") {
		t.Fatalf("Gemini 历史切到 Claude:签名与思考文本都不应带上: %s", got)
	}
}

// 端到端:重建路径(客户端签名验不过)发往 Claude 的请求里不应出现无签名的思考 part。
func TestWireRebuildUnsignedThinkingForClaude(t *testing.T) {
	fg := &fakeGen{results: []*genResult{{text: "ok"}}}
	d := newWireTestDaemon(t, fg, nil)
	d.ctrl.catalog = loadClaudeCatalog(t)
	turns := []wireTurn{
		{Kind: "user", FP: "u1", Text: "1+1?"},
		{Kind: "assistant", FP: "a1", Thinking: "user asks 1+1", Text: "2"},
		{Kind: "user", FP: "u2", Text: "+3?"},
	}
	r := chat(t, d, baseParams("claude-sonnet-5-5-high", turns...))
	if r["mode"] != "new" {
		t.Fatalf("应为结构化接手: %v", r["mode"])
	}
	if strings.Contains(string(fg.bodies[0]), `"thought":true`) {
		t.Fatal("无签名的思考文本不应发往 Claude")
	}
}

// 只有思考(或思考 + 空正文)且无签名:不能发空 parts / 空文本,思考文本转成普通正文。
func TestUnsignedThoughtOnlyBecomesText(t *testing.T) {
	c := loadClaudeCatalog(t)
	sonnet := c.Models["claude-sonnet-5-5-high"]
	for name, parts := range map[string][]Part{
		"只有思考":    {{Text: strp("only think"), Thought: true}},
		"思考+空正文": {{Text: strp("only think"), Thought: true}, {Text: strp("")}},
	} {
		hist := []Content{
			{Role: "user", Parts: []Part{{Text: strp("q1")}}},
			{Role: "model", GenNonGemini: true, Parts: parts},
			{Role: "user", Parts: []Part{{Text: strp("q2")}}},
		}
		out := contentsForTarget(hist, sonnet)
		ps := out[1].Parts
		if len(ps) != 1 || ps[0].Thought || ps[0].Text == nil || *ps[0].Text != "only think" {
			t.Fatalf("%s:应转成一个普通正文 part, got %+v", name, ps)
		}
		if !hist[1].Parts[0].Thought {
			t.Fatalf("%s:不能改动调用方的历史", name)
		}
	}
}
