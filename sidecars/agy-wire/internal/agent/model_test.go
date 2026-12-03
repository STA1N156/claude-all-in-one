package agent

import (
	"encoding/json"
	"os"
	"strings"
	"testing"
)

func TestSupportedOnlyPhaseOneModels(t *testing.T) {
	raw := []byte(`{"models":{
	 "gemini-3.8-flash-high":{"displayName":"Gemini 3.8 Flash (High)","model":"MODEL_PLACEHOLDER_M318","maxTokens":1048576,"maxOutputTokens":65536,"thinkingLevel":3,
	   "modelExperiments":{"experiments":{"retry_model_capacity_exhausted":{"boolValue":true}}}},
	 "gemini-4-hydrogen-xhigh":{"displayName":"Gemini 4 Hydrogen","model":"MODEL_PLACEHOLDER_M529","maxOutputTokens":262144,
	   "modelExperiments":{"experiments":{"template__system_prompts__guidelines":{"stringValue":"x"}}}},
	 "x-tmpl":{"model":"M","modelExperiments":{"experiments":{"template__foo":{}}}}
	},"defaultAgentModelId":"gemini-3.8-flash-high","agentModelSorts":[{"groups":[{"modelIds":["gemini-3.8-flash-high","gemini-4-argon-disabled"]}]}]}`)
	c, err := parseCatalog(raw)
	if err != nil {
		t.Fatal(err)
	}
	if !Supported(c.Models["gemini-3.8-flash-high"]) {
		t.Fatal("flash 应支持")
	}
	if Supported(c.Models["gemini-4-hydrogen-xhigh"]) || Supported(c.Models["x-tmpl"]) {
		t.Fatal("gemini-4 / 模板实验模型第一期必须拒绝")
	}
	if len(c.AgentModels) != 1 || c.AgentModels[0] != "gemini-3.8-flash-high" {
		t.Fatalf("availableModels 应去掉 -disabled: %v", c.AgentModels)
	}
	if c.Models["gemini-3.8-flash-high"].Enum != "MODEL_PLACEHOLDER_M318" {
		t.Fatal("model_enum 解析错误")
	}
}

func TestRenderSystemPromptMCPSection(t *testing.T) {
	s := RenderSystemPrompt("/h", "/w", "conv-1", "c_ab12cd34", nil, "APPEND", "")
	if want := "Conversation ID: conv-1\n"; !contains(s, want) || contains(s, "<mcp_servers>") || s[len(s)-6:] != "APPEND" {
		t.Fatal("无工具时不应有 mcp_servers 段,且追加段在末尾")
	}
}

func contains(s, sub string) bool {
	for i := 0; i+len(sub) <= len(s); i++ {
		if s[i:i+len(sub)] == sub {
			return true
		}
	}
	return false
}

// 线上真实模型目录(2026-11-17 fetchAvailableModels):hydrogen 认出 guidelines 模板,
// gemini-4 全系要求安全监控,flash 不要求,claude(planning_mode_artifacts 模板)拒绝。
func TestCatalogClassificationOnRealCatalog(t *testing.T) {
	raw, err := os.ReadFile("testdata/catalog_20261117.json")
	if err != nil {
		t.Fatal(err)
	}
	c, err := parseCatalog(raw)
	if err != nil {
		t.Fatal(err)
	}
	var w struct {
		Models map[string]struct {
			IDs []string `json:"modelExperimentIds"`
			Exp struct {
				E map[string]json.RawMessage `json:"experiments"`
			} `json:"modelExperiments"`
		} `json:"models"`
	}
	_ = json.Unmarshal(raw, &w)
	for id, m := range c.Models {
		wantMon := false
		for _, e := range w.Models[id].IDs {
			wantMon = wantMon || e == "sonar"
		}
		_, hasG := w.Models[id].Exp.E["template__system_prompts__guidelines"]
		if wantMon != m.NeedsMonitors {
			t.Errorf("%s NeedsMonitors=%v, want %v", id, m.NeedsMonitors, wantMon)
		}
		if hasG != (m.Guidelines == guidelinesHydrogen) {
			t.Errorf("%s guidelines 识别错误", id)
		}
		if strings.HasPrefix(id, "gemini-4-hydrogen-") && id != "gemini-4-hydrogen-sonar" && !hasG {
			t.Errorf("%s 应带 guidelines 实验", id)
		}
		if strings.HasPrefix(id, "gemini-3.8") && !Supported(m) {
			t.Errorf("%s 应支持", id)
		}
		if strings.HasPrefix(id, "gemini-4-") && !Supported(m) {
			t.Errorf("%s 监控配置已核对,应支持", id)
		}
		if m.NeedsMonitors && m.Monitors == nil {
			t.Errorf("%s 监控配置解析失败", id)
		}
		if strings.HasPrefix(id, "claude-") && !m.TemplateOverride {
			t.Errorf("%s 带未核对模板,应拒绝", id)
		}
	}
	if !strings.Contains(RenderSystemPrompt("/h", "/w", "c", "", nil, "", guidelinesHydrogen), "<guidelines>\n"+guidelinesHydrogen+"\n</guidelines>") {
		t.Fatal("guidelines 段替换失败")
	}
}
