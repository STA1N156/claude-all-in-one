package agent

import (
	"encoding/json"
	"strings"
)

// ThinkingOption 是 groupedModels 中一个可选择的思考档位。
type ThinkingOption struct {
	ThinkingSuffix      string `json:"thinkingSuffix"`
	ThinkingDisplayName string `json:"thinkingDisplayName"`
}

// ModelGroup 是 ACP 模型选择器中的一个模型家族。
type ModelGroup struct {
	ID                      string           `json:"-"`
	DisplayName             string           `json:"displayName"`
	DefaultModelID          string           `json:"defaultModelId"`
	DefaultThinkingSuffix   string           `json:"defaultThinkingSuffix"`
	SupportedThinkingLevels []ThinkingOption `json:"supportedThinkingLevels"`
}

func (g ModelGroup) hasThinkingSuffix(suffix string) bool {
	for _, level := range g.SupportedThinkingLevels {
		if level.ThinkingSuffix == suffix {
			return true
		}
	}
	return false
}

// familyAndLevel 找具体变体所属的家族与档位。未分组的独立模型保留自己的 ID。
func (c *Catalog) familyAndLevel(modelID string) (string, string) {
	best := ""
	level := ""
	for id, g := range c.Groups {
		if len(id) <= len(best) || !strings.HasPrefix(modelID, id+"-") {
			continue
		}
		suffix := strings.TrimPrefix(modelID, id+"-")
		if g.hasThinkingSuffix(suffix) {
			best, level = id, suffix
		}
	}
	if best != "" {
		return best, level
	}
	if m, ok := c.Models[modelID]; ok {
		switch m.ThinkingLevel {
		case 1:
			level = "low"
		case 2:
			level = "medium"
		case 3:
			level = "high"
		}
	}
	return modelID, level
}

// resolveModel 把 ACP 的具体变体或家族别名解析为实际上行模型。
func (c *Catalog) resolveModel(id string) (concrete, family, level string, model ModelInfo, ok bool) {
	if g, grouped := c.Groups[id]; grouped {
		if g.DefaultModelID != "" {
			if m, exists := c.Models[g.DefaultModelID]; exists {
				_, suffix := c.familyAndLevel(g.DefaultModelID)
				return g.DefaultModelID, id, suffix, m, true
			}
		}
		level = g.DefaultThinkingSuffix
		if level == "" {
			_, level = c.familyAndLevel(c.DefaultModel)
		}
		if !g.hasThinkingSuffix(level) {
			level = ""
		}
		if level == "" && g.hasThinkingSuffix("high") {
			level = "high"
		}
		if level == "" && len(g.SupportedThinkingLevels) > 0 {
			level = g.SupportedThinkingLevels[0].ThinkingSuffix
		}
		concrete = id + "-" + level
		model, ok = c.Models[concrete]
		return concrete, id, level, model, ok
	}
	model, ok = c.Models[id]
	family, level = c.familyAndLevel(id)
	return id, family, level, model, ok
}

type configOptionValue struct {
	Value       string `json:"value"`
	Name        string `json:"name"`
	Description string `json:"description,omitempty"`
}

type configOption struct {
	ID           string              `json:"id"`
	Name         string              `json:"name"`
	Category     string              `json:"category"`
	Type         string              `json:"type"`
	CurrentValue string              `json:"currentValue"`
	Options      []configOptionValue `json:"options"`
}

func (c *Catalog) modelOptions() []configOptionValue {
	var out []configOptionValue
	seen := map[string]bool{}
	for _, id := range c.AgentModels {
		m, exists := c.Models[id]
		if !exists || !Supported(m) {
			continue
		}
		family, _ := c.familyAndLevel(id)
		if seen[family] {
			continue
		}
		seen[family] = true
		name := m.DisplayName
		if g, ok := c.Groups[family]; ok && g.DisplayName != "" {
			name = g.DisplayName
		}
		out = append(out, configOptionValue{Value: family, Name: name})
	}
	return out
}

func (c *Catalog) thinkingOptions(family string) []configOptionValue {
	g, ok := c.Groups[family]
	if !ok {
		return nil
	}
	out := make([]configOptionValue, 0, len(g.SupportedThinkingLevels))
	for _, level := range g.SupportedThinkingLevels {
		name := level.ThinkingDisplayName
		if level.ThinkingSuffix == "xhigh" {
			name = "Extra"
		}
		out = append(out, configOptionValue{Value: level.ThinkingSuffix, Name: name})
	}
	return out
}

func (c *Catalog) configOptions(modelID string, base json.RawMessage) json.RawMessage {
	var options []configOption
	if json.Unmarshal(base, &options) != nil {
		return base
	}
	family, level := c.familyAndLevel(modelID)
	for i := range options {
		switch options[i].ID {
		case "model":
			options[i].CurrentValue = family
			options[i].Options = c.modelOptions()
		case "thought_level":
			options[i].CurrentValue = level
			if levels := c.thinkingOptions(family); levels != nil {
				options[i].Options = levels
			}
		}
	}
	out, err := json.Marshal(options)
	if err != nil {
		return base
	}
	return out
}
