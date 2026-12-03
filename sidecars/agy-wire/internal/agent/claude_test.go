package agent

import (
	"encoding/json"
	"os"
	"testing"
)

func loadClaudeCatalog(t *testing.T) *Catalog {
	t.Helper()
	// 2026-11-21 agy 1.5.13 目录里的 Claude 5.5 六档 + GPT-OSS(去掉了额度字段)。
	raw, err := os.ReadFile("testdata/catalog_claude_20261121.json")
	if err != nil {
		t.Fatal(err)
	}
	c, err := parseCatalog(raw)
	if err != nil {
		t.Fatal(err)
	}
	return c
}

func renderFor(t *testing.T, m ModelInfo, used UsedLabels) map[string]any {
	t.Helper()
	body, err := RenderAgent(AgentRequest{Cascade: "c", Trajectory: "t", UnixMilli: 1, StepIndex: 1,
		Model: m, System: "s", Contents: []Content{{Role: "user", Parts: []Part{{Text: strp("hi")}}}},
		Used: used.With(m)})
	if err != nil {
		t.Fatal(err)
	}
	var out map[string]any
	if err := json.Unmarshal(body, &out); err != nil {
		t.Fatal(err)
	}
	return out
}

func labelsOf(out map[string]any) map[string]any {
	return out["request"].(map[string]any)["labels"].(map[string]any)
}

func thinkingOf(out map[string]any) map[string]any {
	gc := out["request"].(map[string]any)["generationConfig"].(map[string]any)
	return gc["thinkingConfig"].(map[string]any)
}

func TestClaudeCatalogEntriesAreServable(t *testing.T) {
	c := loadClaudeCatalog(t)
	want := map[string]struct {
		enum  string
		level int
	}{
		"claude-opus-5-5-low": {"MODEL_PLACEHOLDER_M400", 1}, "claude-opus-5-5-medium": {"MODEL_PLACEHOLDER_M401", 2},
		"claude-opus-5-5-high": {"MODEL_PLACEHOLDER_M402", 3}, "claude-sonnet-5-5-low": {"MODEL_PLACEHOLDER_M403", 1},
		"claude-sonnet-5-5-medium": {"MODEL_PLACEHOLDER_M404", 2}, "claude-sonnet-5-5-high": {"MODEL_PLACEHOLDER_M405", 3},
	}
	for id, w := range want {
		m, ok := c.Models[id]
		if !ok {
			t.Fatalf("目录缺 %s", id)
		}
		if !Supported(m) {
			t.Errorf("%s 没有模板/监控实验,应可服务", id)
		}
		if m.Enum != w.enum || m.ThinkingLevel != w.level || m.MaxOutputTokens != 128000 {
			t.Errorf("%s 解析错误: %+v", id, m)
		}
		if m.APIProvider != apiProviderAnthropicVertex || !m.IsNonGemini() {
			t.Errorf("%s provider 解析错误: %q / %q", id, m.APIProvider, m.ModelProvider)
		}
	}
	g := c.Models["gpt-oss-120b-medium"]
	if g.ThinkingBudget != 8192 || g.ThinkingLevel != 0 || g.Enum != "MODEL_OPENAI_GPT_OSS_120B_MEDIUM" {
		t.Errorf("gpt-oss 解析错误: %+v", g)
	}
}

func TestClaudeRequestKeepsGeminiWireShape(t *testing.T) {
	c := loadClaudeCatalog(t)
	out := renderFor(t, c.Models["claude-opus-5-5-low"], UsedLabels{})
	if out["model"] != "claude-opus-5-5-low" || out["requestType"] != "agent" || out["userAgent"] != "antigravity" {
		t.Fatalf("外壳错误: model=%v type=%v", out["model"], out["requestType"])
	}
	req := out["request"].(map[string]any)
	for _, k := range []string{"contents", "systemInstruction", "tools", "labels", "generationConfig", "sessionId"} {
		if _, ok := req[k]; !ok {
			t.Errorf("request 缺 %s", k)
		}
	}
	for _, k := range []string{"messages", "anthropic_version", "thinking", "output_config", "cache_control"} {
		if _, ok := req[k]; ok {
			t.Errorf("CCPA 路径不应出现 Anthropic 字段 %s", k)
		}
	}
	l := labelsOf(out)
	if l["model_enum"] != "MODEL_PLACEHOLDER_M400" || l["used_claude"] != "true" ||
		l["used_claude_conservative"] != "true" || l["used_non_gemini_model"] != "true" {
		t.Fatalf("Claude labels 错误: %v", l)
	}
	gc := req["generationConfig"].(map[string]any)
	if gc["maxOutputTokens"] != float64(128000) {
		t.Fatalf("maxOutputTokens=%v", gc["maxOutputTokens"])
	}
	if tc := thinkingOf(out); tc["thinkingLevel"] != "LOW" || tc["includeThoughts"] != true || tc["thinkingBudget"] != nil {
		t.Fatalf("thinkingConfig 错误: %v", tc)
	}
}

func TestGptOssUsesThinkingBudgetAndLabels(t *testing.T) {
	c := loadClaudeCatalog(t)
	out := renderFor(t, c.Models["gpt-oss-120b-medium"], UsedLabels{})
	if tc := thinkingOf(out); tc["thinkingBudget"] != float64(8192) || tc["thinkingLevel"] != nil {
		t.Fatalf("gpt-oss thinkingConfig 错误: %v", tc)
	}
	l := labelsOf(out)
	if l["used_claude"] != "false" || l["used_claude_conservative"] != "true" || l["used_non_gemini_model"] != "true" {
		t.Fatalf("gpt-oss labels 错误: %v", l)
	}
}

// 现网 Gemini:labels 必须仍是全 false;切过 Claude 的对话再用 Gemini 时标记保留(与 agy 继承一致)。
func TestGeminiLabelsUnchangedAndClaudeIsSticky(t *testing.T) {
	raw, err := os.ReadFile("testdata/catalog_20261117.json")
	if err != nil {
		t.Fatal(err)
	}
	gcat, err := parseCatalog(raw)
	if err != nil {
		t.Fatal(err)
	}
	flash := gcat.Models["gemini-3.8-flash-high"]
	if flash.ID == "" {
		t.Fatal("目录缺 gemini-3.8-flash-high")
	}
	for k, v := range labelsOf(renderFor(t, flash, UsedLabels{})) {
		if len(k) > 5 && k[:5] == "used_" && v != "false" {
			t.Errorf("Gemini 新对话 %s=%v,应为 false", k, v)
		}
	}
	// 目录没写 provider 的老条目也按 Google 处理
	if (UsedLabels{}).With(ModelInfo{ID: "x"}) != (UsedLabels{}) {
		t.Error("缺 provider 的模型不应置任何 used_* 标记")
	}
	claude := loadClaudeCatalog(t).Models["claude-sonnet-5-5-high"]
	l := labelsOf(renderFor(t, flash, UsedLabels{}.With(claude)))
	if l["used_claude"] != "true" || l["used_non_gemini_model"] != "true" {
		t.Fatalf("Claude→Gemini 应保留标记: %v", l)
	}
}

func TestWireConvPersistsUsedLabels(t *testing.T) {
	cv := &wireConv{Key: "k", Used: UsedLabels{Claude: true, Conservative: true, NonGemini: true}}
	if got := cv.clone(); got == nil || got.Used != cv.Used {
		t.Fatalf("Used 未随对话持久化: %+v", got)
	}
	var old wireConv
	if err := json.Unmarshal([]byte(`{"Key":"k","Steps":3}`), &old); err != nil || old.Used != (UsedLabels{}) {
		t.Fatalf("老存档应读成全 false: %+v %v", old.Used, err)
	}
}
