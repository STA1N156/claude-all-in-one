package schema

import (
	"encoding/json"
	"os"
	"strings"
	"testing"

	"agywire/internal/pj"
)

// golden:网关 MCP 中转对 Claude Code / opencode 工具的 tools/list 输出,
// 与真 agy 1.5.9 发往 Google 的对应 functionDeclarations 原始字节。
func TestMatchesGoldenByteForByte(t *testing.T) {
	for _, kind := range []string{"cc", "oc"} {
		var tools []MCPTool
		raw, err := os.ReadFile("testdata/bridge_" + kind + ".json")
		if err != nil {
			t.Fatal(err)
		}
		if err := json.Unmarshal(raw, &tools); err != nil {
			t.Fatal(err)
		}
		server, _ := os.ReadFile("testdata/server_" + kind + ".txt")
		want, _ := os.ReadFile("testdata/golden_" + kind + ".json")
		var wantEls []json.RawMessage
		if err := json.Unmarshal(want, &wantEls); err != nil {
			t.Fatal(err)
		}
		if len(wantEls) != len(tools) {
			t.Fatalf("%s: 工具数 %d vs golden %d", kind, len(tools), len(wantEls))
		}
		for i, tool := range tools {
			var w pj.Buf
			if err := WriteToolElement(&w, strings.TrimSpace(string(server)), tool); err != nil {
				t.Fatal(err)
			}
			// golden 是 1.5.18 抓的紧凑格式,换算成当前对齐版本的逗号分隔风格再比
			wantEl := string(pj.AppendRawSpaced(nil, wantEls[i]))
			if got := w.String(); got != wantEl {
				t.Errorf("%s/%s 不一致\n got: %s\nwant: %s", kind, tool.Name, firstDiff(got, wantEl), "")
			}
		}
	}
}

func firstDiff(a, b string) string {
	n := len(a)
	if len(b) < n {
		n = len(b)
	}
	for i := 0; i < n; i++ {
		if a[i] != b[i] {
			lo := i - 80
			if lo < 0 {
				lo = 0
			}
			hiA, hiB := i+80, i+80
			if hiA > len(a) {
				hiA = len(a)
			}
			if hiB > len(b) {
				hiB = len(b)
			}
			return "…" + a[lo:hiA] + "\n  golden: …" + b[lo:hiB]
		}
	}
	return "长度不同"
}

// 客户端已把 toolSummary 列为必填时不能再追加一次:Claude 上游按 JSON Schema 2020-12 校验,required 重复直接 400。
func TestWithToolSummary_客户端自带必填不重复(t *testing.T) {
	root := map[string]any{
		"type":       "object",
		"properties": map[string]any{"CommandLine": map[string]any{"type": "string"}, "toolSummary": map[string]any{"type": "string"}},
		"required":   []any{"CommandLine", "toolSummary"},
	}
	out := withToolSummary(root)
	req := out["required"].([]any)
	n := 0
	for _, v := range req {
		if v == "toolSummary" {
			n++
		}
	}
	if n != 1 || len(req) != 2 {
		t.Fatalf("required 应为 [CommandLine toolSummary], got %v", req)
	}
	if len(root["required"].([]any)) != 2 {
		t.Fatalf("不应改动入参")
	}
	plain := withToolSummary(map[string]any{"type": "object", "required": []any{"a"}})
	if r := plain["required"].([]any); len(r) != 2 || r[1] != "toolSummary" {
		t.Fatalf("未声明时照旧追加到末尾, got %v", r)
	}
}

func TestDeclaresProperty(t *testing.T) {
	yes := MCPTool{Name: "a", InputSchema: []byte(`{"properties":{"toolSummary":{"type":"string"}}}`)}
	no := MCPTool{Name: "b", InputSchema: []byte(`{"properties":{"x":{}}}`)}
	bad := MCPTool{Name: "c", InputSchema: []byte(`[1]`)}
	if !DeclaresProperty(yes, "toolSummary") || DeclaresProperty(no, "toolSummary") || DeclaresProperty(bad, "toolSummary") || DeclaresProperty(MCPTool{}, "toolSummary") {
		t.Fatal("DeclaresProperty 判定不对")
	}
}
