package agent

import (
	"strings"
	"testing"

	"agywire/internal/pj"
)

// sp 把按 1.5.22 及更早版本抓的紧凑 golden 片段换算成当前对齐版本(1.5.23)的逗号分隔风格。
// 1.5.23 与 1.5.22 的生成请求去掉 JSON 结构空白后逐字节相同(2026-12-05 真机抓包),
// 所以旧 golden 加上分隔空格仍是有效的标准答案。
func sp(s string) string { return string(pj.AppendRawSpaced(nil, []byte(s))) }

// 2026-12-05 真 1.5.23 model_switch:同一轨迹 neon 一轮后切 sonnet,历史里 Gemini 的签名不再回传;
// 切回 Gemini、或签名来自非 Google 模型时照常回传;used_* 继承不受影响;入参历史不被改动。
func TestGeminiSignatureDroppedWhenSwitchingToClaude(t *testing.T) {
	c := loadClaudeCatalog(t)
	sonnet := c.Models["claude-sonnet-5-5-high"]
	gemini := ModelInfo{ID: "gemini-4-neon-low", Enum: "MODEL_PLACEHOLDER_M60", ModelProvider: modelProviderGoogle, ThinkingLevel: 1}
	hist := []Content{
		{Role: "user", Parts: []Part{{Text: strp("q1")}}},
		{Role: "model", Parts: []Part{{Text: strp("think"), Thought: true}, {Text: strp("a1"), Signature: "GEMSIG"}}},
		{Role: "user", Parts: []Part{{Text: strp("q2")}}},
	}
	render := func(m ModelInfo, cs []Content) string {
		b, err := RenderAgent(AgentRequest{Cascade: "c", Trajectory: "t", UnixMilli: 1, StepIndex: 2,
			Model: m, System: "s", Contents: cs, Used: UsedLabels{}.With(gemini).With(m)})
		if err != nil {
			t.Fatal(err)
		}
		return string(b)
	}
	got := render(sonnet, hist)
	if strings.Contains(got, "thoughtSignature") {
		t.Fatal("切到 Claude 后不应回传 Gemini 的 thoughtSignature")
	}
	if !strings.Contains(got, sp(`"used_claude":"true","used_claude_conservative":"true","used_non_gemini_model":"true"`)) {
		t.Fatal("used_* 继承不应受签名丢弃影响")
	}
	if hist[1].Parts[1].Signature != "GEMSIG" {
		t.Fatal("不能改动调用方的历史")
	}
	if !strings.Contains(render(gemini, hist), `"thoughtSignature":"GEMSIG"`) {
		t.Fatal("目标是 Gemini 时签名照常回传")
	}
	own := append([]Content(nil), hist...)
	own[1].GenNonGemini = true
	if !strings.Contains(render(sonnet, own), `"thoughtSignature":"GEMSIG"`) {
		t.Fatal("非 Google 模型自己生成的签名不在丢弃范围内")
	}
}

// 重建对话时:非 Google 模型生成的签名带来源前缀往返,剥掉前缀后对同类目标照常回传;无前缀(Gemini/旧版)的仍按来源不明处理。
func TestSignatureProvenanceRoundTrip(t *testing.T) {
	c := loadClaudeCatalog(t)
	sonnet := c.Models["claude-sonnet-5-5-high"]
	gem := ModelInfo{ID: "g", ModelProvider: modelProviderGoogle}
	if got := tagSignature("S", gem); got != "S" {
		t.Fatalf("Gemini 签名不加前缀: %s", got)
	}
	tagged := tagSignature("S", sonnet)
	if sig, ng := untagSignature(tagged); sig != "S" || !ng {
		t.Fatalf("往返不对: %q %v", sig, ng)
	}
	if sig, ng := untagSignature("S"); sig != "S" || ng {
		t.Fatal("无前缀签名按来源不明处理")
	}
	if tagSignature("", sonnet) != "" {
		t.Fatal("空签名不加前缀")
	}
}
