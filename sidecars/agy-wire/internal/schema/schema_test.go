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
			if got := w.String(); got != string(wantEls[i]) {
				t.Errorf("%s/%s 不一致\n got: %s\nwant: %s", kind, tool.Name, firstDiff(got, string(wantEls[i])), "")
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
