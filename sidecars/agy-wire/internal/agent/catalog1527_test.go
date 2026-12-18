package agent

import (
	"os"
	"testing"
)

// 2026-12-09 官方 agy 1.5.27 抓包(正常 Ultra 号)拿到的完整模型目录:顶层有 groupedModels、
// 没有 sharedModelExperiments。agy-wire 不用 groupedModels(那是官方界面的思考档位菜单),
// 这里只锁住「新目录照样能解析、ACP 暴露的 20 个模型都能正常服务」。
func TestCatalog1527Ultra(t *testing.T) {
	raw, err := os.ReadFile("testdata/catalog_1527_ultra_20261209.json")
	if err != nil {
		t.Fatal(err)
	}
	c, err := parseCatalog(raw)
	if err != nil {
		t.Fatalf("1.5.27 目录解析失败: %v", err)
	}
	if c.DefaultModel != "gemini-4-neon-high" {
		t.Errorf("默认模型 = %q,抓包里是 gemini-4-neon-high", c.DefaultModel)
	}
	if len(c.AgentModels) != 20 {
		t.Fatalf("ACP 暴露模型数 = %d,抓包里是 20: %v", len(c.AgentModels), c.AgentModels)
	}
	for _, id := range c.AgentModels {
		m, ok := c.Models[id]
		if !ok {
			t.Errorf("%s 在 agentModelSorts 里但目录里没有", id)
			continue
		}
		if m.TemplateOverride {
			t.Errorf("%s 被判成带未核对模板(会拒绝服务)", id)
		}
		if m.NeedsMonitors {
			t.Errorf("%s 被判成要安全监控(抓包里监控配置为空、全部关闭)", id)
		}
	}
	for _, id := range []string{"gemini-4-hydrogen-high", "gemini-4-hydrogen-medium", "gemini-4-hydrogen-low"} {
		if c.Models[id].Guidelines == "" {
			t.Errorf("%s 的 guidelines 模板没认出来(模板变了会拒绝服务)", id)
		}
	}
	for _, id := range []string{"gemini-4-neon-medium", "gemini-4-carbon-medium", "claude-opus-5-5-medium"} {
		if c.Models[id].Guidelines != "" {
			t.Errorf("%s 不该带 hydrogen 的 guidelines", id)
		}
	}
}
