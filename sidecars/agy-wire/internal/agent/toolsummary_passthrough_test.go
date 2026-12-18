package agent

import (
	"encoding/json"
	"regexp"
	"strings"
	"testing"

	"agywire/internal/schema"
)

// agy 客户端(及其它自带 toolSummary 的工具)经网关调用时,toolSummary 必须原样交给客户端工具。
func TestArgsForClientTool_保留客户端自带的toolSummary(t *testing.T) {
	tools := []schema.MCPTool{
		{Name: "run_command", InputSchema: json.RawMessage(`{"type":"object","properties":{"CommandLine":{"type":"string"},"toolSummary":{"type":"string"}},"required":["CommandLine","toolSummary"]}`)},
		{Name: "Bash", InputSchema: json.RawMessage(`{"type":"object","properties":{"command":{"type":"string"}}}`)},
	}
	args := json.RawMessage(`{"CommandLine":"ls","toolSummary":"List files"}`)

	var got map[string]any
	_ = json.Unmarshal(argsForClientTool(args, "run_command", tools), &got)
	if got["toolSummary"] != "List files" || got["CommandLine"] != "ls" {
		t.Fatalf("自带 toolSummary 的工具应保留参数, got %v", got)
	}

	got = nil
	_ = json.Unmarshal(argsForClientTool(json.RawMessage(`{"command":"ls","toolSummary":"List files"}`), "Bash", tools), &got)
	if _, ok := got["toolSummary"]; ok || got["command"] != "ls" {
		t.Fatalf("未声明 toolSummary 的工具应剥掉注入参数, got %v", got)
	}

	got = nil
	_ = json.Unmarshal(argsForClientTool(json.RawMessage(`{"x":1,"toolSummary":"s"}`), "unknown", tools), &got)
	if _, ok := got["toolSummary"]; ok {
		t.Fatalf("找不到工具时按旧行为剥掉, got %v", got)
	}
}

// agy 客户端的工具表:run_command 自带必填 toolSummary,且与 agy 内置工具同名。
var agyClientTools = []schema.MCPTool{
	{Name: "run_command", Description: "Run a command.", InputSchema: json.RawMessage(`{"type":"object","properties":{"CommandLine":{"type":"string"},"WaitMsBeforeAsync":{"type":"integer"},"toolSummary":{"type":"string"}},"required":["CommandLine","toolSummary","WaitMsBeforeAsync"]}`)},
}

func agyClientParams(model string, turns ...wireTurn) wireChatParams {
	p := baseParams(model, turns...)
	p.Tools = agyClientTools
	ok := []string{}
	p.BuiltinOK = &ok
	return p
}

// 端到端:模型调客户端 run_command → 交给客户端的 input 带 toolSummary;发往上游的 schema required 不重复。
func TestWireAgyClientRunCommandKeepsToolSummary(t *testing.T) {
	args := json.RawMessage(`{"CommandLine":"ls","WaitMsBeforeAsync":500,"toolSummary":"Directory listing"}`)
	fg := &fakeGen{results: []*genResult{{calls: []FunctionCall{{ID: "call_1", Name: "run_command", Args: args}}, signature: "SIG"}}}
	d := newWireTestDaemon(t, fg, nil)
	raw, _ := json.Marshal(agyClientParams("gemini-3.8-flash-high", wireTurn{Kind: "user", FP: "u1", Text: "ls"}))
	res, err := d.wireChat(raw)
	if err != nil {
		t.Fatal(err)
	}
	out, _ := json.Marshal(res)
	var r struct {
		ToolCalls []struct {
			Name  string         `json:"name"`
			Input map[string]any `json:"input"`
		} `json:"toolCalls"`
	}
	_ = json.Unmarshal(out, &r)
	if len(r.ToolCalls) != 1 || r.ToolCalls[0].Name != "run_command" || r.ToolCalls[0].Input["toolSummary"] != "Directory listing" {
		t.Fatalf("客户端 run_command 应收到 toolSummary: %s", out)
	}
	if n := strings.Count(string(fg.bodies[0]), `"toolSummary","toolSummary"`); n != 0 {
		t.Fatal("上游 schema 的 required 出现重复 toolSummary")
	}
}

// 重建:与内置同名的客户端工具要还原成 MCP 全名,参数带回 toolSummary。
func TestWireRebuildAgyClientToolUsesMCPName(t *testing.T) {
	fg := &fakeGen{results: []*genResult{{text: "ok"}}}
	d := newWireTestDaemon(t, fg, nil)
	turns := []wireTurn{
		{Kind: "user", FP: "u1", Text: "first"},
		{Kind: "assistant", FP: "a1", Signature: "SIGX", ToolUses: []wireToolUse{{ID: "toolu_a", Name: "run_command", Input: json.RawMessage(`{"CommandLine":"ls","WaitMsBeforeAsync":500,"toolSummary":"List"}`)}},
			CallMeta: map[string]wireCallMeta{"toolu_a": {Summary: "List", GemID: "call_9"}}},
		{Kind: "results", FP: "r1", Results: []wireResult{{ID: "toolu_a", Content: []wireContentItem{{Type: "text", Text: "x"}}}}},
		{Kind: "assistant", FP: "a2", Text: "seen"},
		{Kind: "user", FP: "u2", Text: "second"},
	}
	r := chat(t, d, agyClientParams("gemini-3.8-flash-high", turns...))
	if r["mode"] != "new" {
		t.Fatalf("应为结构化接手: %v", r["mode"])
	}
	all := regexp.MustCompile(`mcp_c_[0-9a-f]{8}_`).ReplaceAllString(string(fg.bodies[0]), "mcp_c_H_")
	if !strings.Contains(all, `"name":"mcp_c_H_run_command"`) || strings.Contains(all, `"functionCall":{"id":"call_9","name":"run_command"`) {
		t.Fatal("客户端声明的同名工具应还原成 MCP 全名")
	}
	if strings.Count(all, `"toolSummary":"List"`) != 1 {
		t.Fatal("还原后的参数应恰有一个 toolSummary")
	}
}
