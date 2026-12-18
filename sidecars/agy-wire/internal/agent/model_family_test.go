package agent

import (
	"bytes"
	"context"
	"encoding/json"
	"os"
	"strings"
	"testing"

	"agywire/internal/acp"
)

func familyTestCatalog(t *testing.T) *Catalog {
	t.Helper()
	raw, err := os.ReadFile("testdata/catalog_1527_ultra_20261209.json")
	if err != nil {
		t.Fatal(err)
	}
	cat, err := parseCatalog(raw)
	if err != nil {
		t.Fatal(err)
	}
	return cat
}

func TestModelFamilyUsesServerDefaultThinkingLevel(t *testing.T) {
	cat := familyTestCatalog(t)
	concrete, family, level, model, ok := cat.resolveModel("gemini-4-carbon")
	if !ok || concrete != "gemini-4-carbon-high" || family != "gemini-4-carbon" || level != "high" {
		t.Fatalf("Carbon 家族解析 = %q/%q/%q ok=%v", concrete, family, level, ok)
	}
	if model.ThinkingLevel != 3 {
		t.Fatalf("Carbon 默认思考档位 = %d,应为 HIGH", model.ThinkingLevel)
	}
	concrete, family, level, _, ok = cat.resolveModel("gemini-4-neon-medium")
	if !ok || concrete != "gemini-4-neon-medium" || family != "gemini-4-neon" || level != "medium" {
		t.Fatalf("具体变体解析改变: %q/%q/%q ok=%v", concrete, family, level, ok)
	}
}

func TestSessionSetModelFamilyAndConfigUpdate(t *testing.T) {
	cat := familyTestCatalog(t)
	var out bytes.Buffer
	s := &Session{ID: "s", ModelID: cat.DefaultModel}
	d := &Daemon{ctx: context.Background(), conn: acp.NewConn(&out), sessions: map[string]*Session{"s": s}}
	d.ctrl.ready = make(chan struct{})
	close(d.ctrl.ready)
	d.ctrl.catalog = cat
	raw, _ := json.Marshal(map[string]string{"sessionId": "s", "modelId": "gemini-4-carbon"})
	if _, err := d.sessionSetModel(raw); err != nil {
		t.Fatal(err)
	}
	if s.ModelID != "gemini-4-carbon-high" {
		t.Fatalf("实际上行模型 = %q", s.ModelID)
	}
	var notification struct {
		Params struct {
			Update struct {
				ConfigOptions []configOption `json:"configOptions"`
			} `json:"update"`
		} `json:"params"`
	}
	if err := json.Unmarshal(bytes.TrimSpace(out.Bytes()), &notification); err != nil {
		t.Fatalf("config_option_update 解析失败: %v; %s", err, out.String())
	}
	for _, option := range notification.Params.Update.ConfigOptions {
		switch option.ID {
		case "model":
			if option.CurrentValue != "gemini-4-carbon" {
				t.Errorf("模型家族当前值 = %q", option.CurrentValue)
			}
			found := false
			for _, item := range option.Options {
				if item.Value == "gemini-4-carbon" && item.Name == "Gemini 4 Carbon" {
					found = true
				}
			}
			if !found {
				t.Errorf("模型家族选项缺 Carbon: %+v", option.Options)
			}
		case "thought_level":
			if option.CurrentValue != "high" || len(option.Options) != 3 {
				t.Errorf("Carbon 思考配置 = %+v", option)
			}
			if strings.Contains(out.String(), `"value":"xhigh"`) {
				t.Errorf("Carbon 不应出现 xhigh: %s", out.String())
			}
		}
	}
}

func TestSessionSetConfigOptionAppliesThoughtLevelAndModel(t *testing.T) {
	cat := familyTestCatalog(t)
	var out bytes.Buffer
	s := &Session{ID: "s", ModelID: "gemini-4-carbon-high"}
	d := &Daemon{ctx: context.Background(), conn: acp.NewConn(&out), sessions: map[string]*Session{"s": s}}
	d.ctrl.ready = make(chan struct{})
	close(d.ctrl.ready)
	d.ctrl.catalog = cat

	call := func(id, value string) []configOption {
		t.Helper()
		raw, _ := json.Marshal(map[string]string{"sessionId": "s", "configId": id, "value": value})
		result, err := d.sessionSetConfigOption(raw)
		if err != nil {
			t.Fatal(err)
		}
		encoded, ok := result.(map[string]any)["configOptions"].(json.RawMessage)
		if !ok {
			t.Fatalf("configOptions 回包类型不对: %#v", result)
		}
		var options []configOption
		if err := json.Unmarshal(encoded, &options); err != nil {
			t.Fatal(err)
		}
		return options
	}
	current := func(options []configOption, id string) string {
		t.Helper()
		for _, option := range options {
			if option.ID == id {
				return option.CurrentValue
			}
		}
		t.Fatalf("回包缺少配置项 %s", id)
		return ""
	}

	options := call("thought_level", "low")
	if s.ModelID != "gemini-4-carbon-low" || current(options, "thought_level") != "low" || current(options, "model") != "gemini-4-carbon" {
		t.Fatalf("思考档未实际生效或回显不符: model=%s options=%+v", s.ModelID, options)
	}
	options = call("model", "gemini-4-carbon")
	if s.ModelID != "gemini-4-carbon-high" || current(options, "thought_level") != "high" || current(options, "model") != "gemini-4-carbon" {
		t.Fatalf("模型家族未按 set_model 路径生效: model=%s options=%+v", s.ModelID, options)
	}
}
