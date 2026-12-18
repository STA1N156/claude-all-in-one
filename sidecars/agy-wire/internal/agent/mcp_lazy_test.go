package agent

import (
	"encoding/json"
	"os"
	"path/filepath"
	"strings"
	"testing"

	"agywire/internal/schema"
)

func TestLazyMCPDeclarationAndSortedSystemList(t *testing.T) {
	tools := []schema.MCPTool{
		{Name: "Write", InputSchema: json.RawMessage(`{"type":"object"}`)},
		{Name: "Bash", InputSchema: json.RawMessage(`{"type":"object"}`)},
		{Name: "bad", InputSchema: json.RawMessage(`{"type":"object","required":["x","x"]}`)},
	}
	body, err := RenderAgent(AgentRequest{Cascade: "c", Trajectory: "t", Model: ModelInfo{ID: "m"},
		MCPServer: "c", MCPTools: tools, MCPLazy: true, Contents: []Content{{Role: "user", Parts: []Part{{Text: strp("x")}}}}})
	if err != nil {
		t.Fatal(err)
	}
	var v struct {
		Request struct {
			Tools []struct {
				FunctionDeclarations []struct {
					Name string `json:"name"`
				} `json:"functionDeclarations"`
			} `json:"tools"`
		} `json:"request"`
	}
	if err := json.Unmarshal(body, &v); err != nil {
		t.Fatal(err)
	}
	var names []string
	for _, d := range v.Request.Tools[0].FunctionDeclarations {
		names = append(names, d.Name)
	}
	joined := strings.Join(names, ",")
	if !strings.Contains(joined, "swarm,ask_question,call_mcp_tool,list_resources,read_resource") {
		t.Fatalf("lazy 声明顺序不对: %s", joined)
	}
	if strings.Contains(joined, "mcp_c_") {
		t.Fatalf("lazy 不应上行逐工具 schema: %s", joined)
	}
	system := RenderSystemPromptMode("/h", "/w", "c", "c", tools, "", "", true)
	if !strings.Contains(system, "# c\nLazy:\nBash\nWrite\n</mcp_servers>") || strings.Contains(system, "bad\n") {
		t.Fatalf("lazy 系统清单不对: %s", system)
	}
}

func TestLazyMCPCallParsingAndEagerWireRejection(t *testing.T) {
	tools := []schema.MCPTool{{Name: "Bash", InputSchema: json.RawMessage(`{"type":"object"}`)}}
	fc := FunctionCall{ID: "call1", Name: "call_mcp_tool", Args: json.RawMessage(`{"ServerName":"c","ToolName":"Bash","Arguments":{"command":"pwd","toolSummary":"run"}}`)}
	name, args, err := parseLazyMCPCall(fc.Args, "c", tools)
	if err != nil || name != "Bash" || string(argsForClientTool(args, name, tools)) != `{"command":"pwd"}` {
		t.Fatalf("lazy 参数路由不对: name=%q args=%s err=%v", name, args, err)
	}
	d := &Daemon{}
	route := d.routeWireCall(fc, "mcp_c_", tools, &[]string{})
	if route.kind != routeBad || !strings.Contains(route.reject, "call_mcp_tool") {
		t.Fatalf("eager/_wire/chat 不应执行 call_mcp_tool: %+v", route)
	}
	if _, _, err := parseLazyMCPCall(fc.Args, "other", tools); err == nil {
		t.Fatal("错误 ServerName 应拒绝")
	}
}

func TestEagerMCPDeclarationsStaySorted(t *testing.T) {
	tools := []schema.MCPTool{
		{Name: "Write", InputSchema: json.RawMessage(`{"type":"object"}`)},
		{Name: "Bash", InputSchema: json.RawMessage(`{"type":"object"}`)},
	}
	body, err := RenderAgent(AgentRequest{Cascade: "c", Trajectory: "t", Model: ModelInfo{ID: "m"}, MCPServer: "c", MCPTools: tools,
		Contents: []Content{{Role: "user", Parts: []Part{{Text: strp("x")}}}}})
	if err != nil {
		t.Fatal(err)
	}
	text := string(body)
	bash := strings.Index(text, `"name":"mcp_c_Bash"`)
	write := strings.Index(text, `"name":"mcp_c_Write"`)
	if bash < 0 || write < 0 || bash > write {
		t.Fatalf("eager 声明未按名称排序: bash=%d write=%d", bash, write)
	}
	system := RenderSystemPrompt("/h", "/w", "c", "c", tools, "", "")
	if !strings.Contains(system, "# c\nEager:\nBash\nWrite\n</mcp_servers>") {
		t.Fatalf("eager 系统清单未排序: %s", system)
	}
}

func TestMCPServerEagerMatchesOriginalAndRegisteredNames(t *testing.T) {
	for _, name := range []string{"c", "c_deadbeef"} {
		if !mcpServerEager([]string{name}, "c", "c_deadbeef") {
			t.Errorf("eager 名称 %q 未匹配", name)
		}
	}
	if mcpServerEager([]string{"c_other"}, "c", "c_deadbeef") {
		t.Fatal("相似名称不应误判为 eager")
	}
}

func TestLazyMCPToolSchemasUseRegisteredServerDirectory(t *testing.T) {
	d := &Daemon{home: t.TempDir()}
	raw := json.RawMessage(`{"type":"object","properties":{"command":{"type":"string"}},"required":["command"]}`)
	if err := d.writeLazyMCPToolSchemas("c_deadbeef", []schema.MCPTool{{Name: "Bash", InputSchema: raw}}); err != nil {
		t.Fatal(err)
	}
	path := filepath.Join(d.home, ".gemini", "antigravity-cli", "mcp", "c_deadbeef", "Bash.json")
	got, err := os.ReadFile(path)
	if err != nil {
		t.Fatal(err)
	}
	if string(got) != string(raw) {
		t.Fatalf("lazy schema 文件不是原始 inputSchema: %s", got)
	}
}
