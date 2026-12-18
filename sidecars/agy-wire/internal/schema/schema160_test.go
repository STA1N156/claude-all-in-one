package schema

import (
	"encoding/json"
	"strings"
	"testing"

	"agywire/internal/pj"
)

func TestTopLevelBooleanTrueGetsEmptyObjectAndToolSummary(t *testing.T) {
	tool := MCPTool{Name: "a_boolean_schema", Description: "probe", InputSchema: json.RawMessage(`true`)}
	var w pj.Buf
	if err := WriteToolDecl(&w, "ua_probe", tool); err != nil {
		t.Fatal(err)
	}
	var got struct {
		Parameters struct {
			Type       string `json:"type"`
			Properties map[string]struct {
				Type string `json:"type"`
			} `json:"properties"`
			Required []string `json:"required"`
		} `json:"parameters"`
	}
	if err := json.Unmarshal(w.Bytes(), &got); err != nil {
		t.Fatal(err)
	}
	if got.Parameters.Type != "OBJECT" || len(got.Parameters.Properties) != 1 || got.Parameters.Properties["toolSummary"].Type != "STRING" {
		t.Fatalf("顶层 true 规范化不对: %s", w.String())
	}
	if len(got.Parameters.Required) != 1 || got.Parameters.Required[0] != "toolSummary" {
		t.Fatalf("required = %v", got.Parameters.Required)
	}
}

func TestNullSchemaKeepsEmptyObjectCompatibility(t *testing.T) {
	root, err := toolRoot(MCPTool{Name: "null", InputSchema: json.RawMessage(`null`)})
	if err != nil || root["type"] != "object" {
		t.Fatalf("inputSchema:null 应按空对象处理: %v %v", root, err)
	}
}

func TestMCPSchemaEligibilityAndStableSorting(t *testing.T) {
	tools := []MCPTool{
		{Name: "z_tuple_schema", InputSchema: json.RawMessage(`{"type":"object","properties":{"payload":{"type":"array","items":[{"type":"string"}]}}}`)},
		{Name: "Write", InputSchema: json.RawMessage(`{"type":"object"}`)},
		{Name: "duplicate_required", InputSchema: json.RawMessage(`{"type":"object","properties":{"x":{"type":"object","required":["v","v"]}}}`)},
		{Name: "Bash", InputSchema: json.RawMessage(`{"type":"object"}`)},
		{Name: "a_boolean_schema", InputSchema: json.RawMessage(`true`)},
		{Name: "non_string_required", InputSchema: json.RawMessage(`{"type":"object","required":["x",1]}`)},
		{Name: "top_level_array", InputSchema: json.RawMessage(`[]`)},
		{Name: "prefix_items", InputSchema: json.RawMessage(`{"type":"object","properties":{"payload":{"type":"array","prefixItems":[{"type":"string"}],"items":{"type":"string"}}}}`)},
	}
	got := NormalizeMCPTools(tools)
	var names []string
	for _, tool := range got {
		names = append(names, tool.Name)
	}
	if strings.Join(names, ",") != "Bash,Write,a_boolean_schema,prefix_items" {
		t.Fatalf("过滤或排序不对: %v", names)
	}
	for _, tool := range tools[:1] {
		var w pj.Buf
		if err := WriteToolDecl(&w, "s", tool); err == nil || !strings.Contains(err.Error(), "tuple") {
			t.Fatalf("tuple 不应被静默改写: %v", err)
		}
	}
}
