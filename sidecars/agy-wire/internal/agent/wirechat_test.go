package agent

import (
	"context"
	"encoding/json"
	"io"
	"os"
	"regexp"
	"strings"
	"testing"
	"time"

	"agywire/internal/acp"
	"agywire/internal/schema"
)

// 测试用 Daemon:真实模型目录、假生成(按脚本依次返回)、记录监控请求。
type fakeGen struct {
	bodies  [][]byte
	results []*genResult
}

func newWireTestDaemon(t *testing.T, fg *fakeGen, monitors *[][]byte) *Daemon {
	t.Helper()
	home := t.TempDir() + "/acct/home"
	_ = os.MkdirAll(home, 0o700)
	d := &Daemon{ctx: context.Background(), conn: acp.NewConn(io.Discard), home: home,
		sessions: map[string]*Session{}, mcpServers: map[string]int{}, wire: newWireStore(home)}
	raw, err := os.ReadFile("testdata/catalog_20261117.json")
	if err != nil {
		t.Fatal(err)
	}
	cat, err := parseCatalog(raw)
	if err != nil {
		t.Fatal(err)
	}
	d.ctrl.ready = make(chan struct{})
	close(d.ctrl.ready)
	d.ctrl.catalog = cat
	d.ctrl.lastRefresh = time.Now()
	d.testGen = func(body []byte) (*genResult, error) {
		fg.bodies = append(fg.bodies, body)
		if len(fg.results) == 0 {
			t.Fatal("假生成脚本用完")
		}
		r := fg.results[0]
		fg.results = fg.results[1:]
		return r, nil
	}
	d.monitorSend = func(_ context.Context, body []byte, _ time.Duration) monitorResult {
		if monitors != nil {
			*monitors = append(*monitors, body)
		}
		return monitorResult{ran: true, confidence: 1}
	}
	return d
}

func chat(t *testing.T, d *Daemon, p wireChatParams) map[string]any {
	t.Helper()
	raw, _ := json.Marshal(p)
	res, err := d.wireChat(raw)
	if err != nil {
		t.Fatal(err)
	}
	return res.(map[string]any)
}

type reqView struct {
	RequestID string `json:"requestId"`
	Request   struct {
		Contents []struct {
			Role  string            `json:"role"`
			Parts []json.RawMessage `json:"parts"`
		} `json:"contents"`
		Labels map[string]string `json:"labels"`
	} `json:"request"`
}

func view(t *testing.T, b []byte) reqView {
	var v reqView
	if err := json.Unmarshal(b, &v); err != nil {
		t.Fatal(err)
	}
	return v
}

var testTools = []schema.MCPTool{{Name: "Bash", Description: "run", InputSchema: json.RawMessage(`{"type":"object","properties":{"command":{"type":"string"}}}`)}}

func baseParams(model string, turns ...wireTurn) wireChatParams {
	return wireChatParams{RouteID: "r1", Conv: "agy-conv:test", Model: model, Cwd: "/w", Append: "APPEND",
		Tools: testTools, ToolsFP: "tfp", Turns: turns}
}

// 新对话 → 续轮:第二轮只追加,不新开 cascade;历史和 agy 连续跑下来一样(user, model, user)。
func TestWireNewThenContinue(t *testing.T) {
	fg := &fakeGen{results: []*genResult{{text: "hello", signature: "SIG1"}, {text: "again"}}}
	d := newWireTestDaemon(t, fg, nil)
	u1 := wireTurn{Kind: "user", FP: "u1", Text: "hi"}
	r1 := chat(t, d, baseParams("gemini-3.8-flash-high", u1))
	if r1["mode"] != "new" || r1["stopReason"] != "end_turn" || r1["signature"] != "SIG1" {
		t.Fatalf("首轮结果不对: %v", r1)
	}
	a1 := wireTurn{Kind: "assistant", FP: "a1", Text: "hello"}
	u2 := wireTurn{Kind: "user", FP: "u2", Text: "next"}
	r2 := chat(t, d, baseParams("gemini-3.8-flash-high", u1, a1, u2))
	if r2["mode"] != "continue" {
		t.Fatalf("第二轮应续用: %v", r2["mode"])
	}
	v1, v2 := view(t, fg.bodies[0]), view(t, fg.bodies[1])
	if strings.Split(v1.RequestID, "/")[1] != strings.Split(v2.RequestID, "/")[1] {
		t.Fatal("续轮必须同一 cascade")
	}
	if len(v2.Request.Contents) != 3 || v2.Request.Contents[1].Role != "model" {
		t.Fatalf("续轮历史应为 user/model/user, got %d", len(v2.Request.Contents))
	}
	if _, ok := v1.Request.Labels["last_execution_id"]; ok {
		t.Error("首个 prompt 不应带 last_execution_id")
	}
	if _, ok := v2.Request.Labels["last_execution_id"]; !ok {
		t.Error("第二个 prompt 应带 last_execution_id")
	}
	if !strings.Contains(string(v2.Request.Contents[1].Parts[0]), "SIG1") {
		t.Error("模型步应保留签名")
	}
}

// 工具往返:调用直接返回成 tool_use(去掉 toolSummary);结果回来后写成 functionResponse 继续生成。
// argon 要求监控:第 1 个调用在返回前监控,第 2 个在结果回来后、写回前监控。
func TestWireToolRoundTripWithMonitors(t *testing.T) {
	// 协议模式的 MCP 服务名恒带哈希后缀(wireMCPServerName);用回放变量把后缀定成 deadbeef,
	// 假模型才能按真实名字 mcp_c_deadbeef_Bash 调工具。
	t.Setenv("AGY_WIRE_TEST_MCP_SUFFIXES", "deadbeef")
	calls := []FunctionCall{
		{ID: "call_1", Name: "mcp_c_deadbeef_Bash", Args: json.RawMessage(`{"command":"ls","toolSummary":"List files"}`)},
		{ID: "call_2", Name: "mcp_c_deadbeef_Bash", Args: json.RawMessage(`{"command":"pwd","toolSummary":"Show dir"}`)},
	}
	fg := &fakeGen{results: []*genResult{{thought: "plan", calls: calls, signature: "SIGC"}, {text: "done"}}}
	var mons [][]byte
	d := newWireTestDaemon(t, fg, &mons)
	u1 := wireTurn{Kind: "user", FP: "u1", Text: "do it"}
	r1 := chat(t, d, baseParams("gemini-4-argon-high", u1))
	if r1["stopReason"] != "tool_use" {
		t.Fatalf("应返回 tool_use: %v", r1)
	}
	tcs := r1["toolCalls"].([]wireToolCallOut)
	if len(tcs) != 2 || tcs[0].Name != "Bash" || tcs[0].Builtin || strings.Contains(string(tcs[0].Input), "toolSummary") {
		t.Fatalf("tool_use 翻译不对: %+v", tcs)
	}
	meta := r1["callMeta"].(map[string]wireCallMeta)
	if meta[tcs[0].ID].Summary != "List files" || meta[tcs[0].ID].GemID != "call_1" {
		t.Fatalf("签名包元数据不对: %+v", meta)
	}
	if len(mons) != 1 {
		t.Fatalf("返回前应只监控第 1 个调用, got %d", len(mons))
	}
	a1 := wireTurn{Kind: "assistant", FP: "a1", ToolUses: []wireToolUse{{ID: tcs[0].ID, Name: "Bash"}, {ID: tcs[1].ID, Name: "Bash"}}}
	res := wireTurn{Kind: "results", FP: "r1", Results: []wireResult{
		{ID: tcs[0].ID, Content: []wireContentItem{{Type: "text", Text: "a.txt"}}},
		{ID: tcs[1].ID, Content: []wireContentItem{{Type: "text", Text: "/w"}}, IsError: true},
	}}
	r2 := chat(t, d, baseParams("gemini-4-argon-high", u1, a1, res))
	if r2["mode"] != "continue" || r2["stopReason"] != "end_turn" {
		t.Fatalf("结果续轮不对: %v", r2)
	}
	if len(mons) != 2 || !strings.Contains(string(mons[1]), "a.txt") {
		t.Fatal("第 2 个调用应在结果回来后监控,轨迹含第 1 个结果")
	}
	v := view(t, fg.bodies[1])
	last := v.Request.Contents[len(v.Request.Contents)-1]
	// 官方 1.5.28:MCP 成功结果只有工具原文,不带 Created/Completed 时间戳
	if last.Role != "model" || len(last.Parts) != 2 || !strings.Contains(string(last.Parts[0]), `"response":{"output":"a.txt"}`) ||
		strings.Contains(string(last.Parts[0]), "Created At") ||
		!strings.Contains(string(last.Parts[1]), `"error":"Encountered error in tool execution: /w"`) {
		t.Fatalf("functionResponse 写回不对: %s", last.Parts)
	}
	if !strings.Contains(string(v.Request.Contents[1].Parts[0]), `"toolSummary":"List files"`) {
		t.Error("历史里的 functionCall 应保留原始参数")
	}
}

// 结构化接手:有签名的工具步按原样还原(谷歌 id + toolSummary);当前轮缺签名的工具步改成文字。
func TestWireRebuildRestoresSignedHistoryAndFlattensUnsigned(t *testing.T) {
	fg := &fakeGen{results: []*genResult{{text: "ok"}}}
	d := newWireTestDaemon(t, fg, nil)
	turns := []wireTurn{
		{Kind: "user", FP: "u1", Text: "first"},
		{Kind: "assistant", FP: "a1", Signature: "SIGX", ToolUses: []wireToolUse{{ID: "toolu_a", Name: "Bash", Input: json.RawMessage(`{"command":"ls"}`)}},
			CallMeta: map[string]wireCallMeta{"toolu_a": {Summary: "List", GemID: "call_777"}}},
		{Kind: "results", FP: "r1", Results: []wireResult{{ID: "toolu_a", Content: []wireContentItem{{Type: "text", Text: "x"}}}}},
		{Kind: "assistant", FP: "a2", Text: "seen"},
		{Kind: "user", FP: "u2", Text: "second"},
		{Kind: "assistant", FP: "a3", ToolUses: []wireToolUse{{ID: "toolu_b", Name: "Bash", Input: json.RawMessage(`{"command":"pwd"}`)}}},
		{Kind: "results", FP: "r2", Results: []wireResult{{ID: "toolu_b", Content: []wireContentItem{{Type: "text", Text: "/w"}}}}},
	}
	r := chat(t, d, baseParams("gemini-3.8-flash-high", turns...))
	if r["mode"] != "new" {
		t.Fatalf("应为结构化接手: %v", r["mode"])
	}
	v := view(t, fg.bodies[0])
	all := ""
	for _, c := range v.Request.Contents {
		for _, p := range c.Parts {
			all += string(p)
		}
	}
	if !strings.Contains(all, `"id":"call_777"`) || !strings.Contains(all, `"toolSummary":"List"`) || !strings.Contains(all, `"thoughtSignature":"SIGX"`) {
		t.Fatal("有签名的工具步应按原样还原")
	}
	all = regexp.MustCompile(`mcp_c_[0-9a-f]{8}_`).ReplaceAllString(all, "mcp_c_H_")
	if strings.Contains(all, `"name":"mcp_c_H_Bash","args":{"command":"pwd"`) || strings.Contains(all, `"name":"mcp_c_Bash","args":{"command":"pwd"`) {
		t.Fatal("当前轮缺签名的工具步不应以 functionCall 发出")
	}
	// 文字里写声明的全名:写短名时模型会照着用裸名调工具(11-23 线上 run_code/read 被丢)
	if !strings.Contains(all, "[Tool Call: mcp_c_H_Bash (id=toolu_b)") {
		t.Fatal("缺签名的当前轮应改成文字,且用声明的全名")
	}
}

// 落盘后新进程(新 store)照样续上。
func TestWireStatePersists(t *testing.T) {
	fg := &fakeGen{results: []*genResult{{text: "hello"}, {text: "again"}}}
	d := newWireTestDaemon(t, fg, nil)
	u1 := wireTurn{Kind: "user", FP: "u1", Text: "hi"}
	chat(t, d, baseParams("gemini-3.8-flash-high", u1))
	d.wire = newWireStore(d.home) // 模拟进程重启:内存缓存清空
	r := chat(t, d, baseParams("gemini-3.8-flash-high", u1, wireTurn{Kind: "assistant", FP: "a1", Text: "hello"}, wireTurn{Kind: "user", FP: "u2", Text: "x"}))
	if r["mode"] != "continue" {
		t.Fatalf("重启后应从落盘记录续上: %v", r["mode"])
	}
}

// 客户端历史分叉(改写了早先的消息)→ 新开 cascade。
func TestWireDivergedHistoryRebuilds(t *testing.T) {
	fg := &fakeGen{results: []*genResult{{text: "hello"}, {text: "again"}}}
	d := newWireTestDaemon(t, fg, nil)
	chat(t, d, baseParams("gemini-3.8-flash-high", wireTurn{Kind: "user", FP: "u1", Text: "hi"}))
	r := chat(t, d, baseParams("gemini-3.8-flash-high", wireTurn{Kind: "user", FP: "u1x", Text: "hi!"},
		wireTurn{Kind: "assistant", FP: "a1", Text: "hello"}, wireTurn{Kind: "user", FP: "u2", Text: "x"}))
	if r["mode"] != "rebuild" {
		t.Fatalf("历史改写应新开 cascade: %v", r["mode"])
	}
	if strings.Split(view(t, fg.bodies[0]).RequestID, "/")[1] == strings.Split(view(t, fg.bodies[1]).RequestID, "/")[1] {
		t.Fatal("分叉后必须换 cascade")
	}
}

// 契约:网关(Rust)真实整理代码产出的 `_wire/chat` 参数(testdata/rust_wire_params.json,由
// gw-agy 的 wire_contract_fixture 测试生成)能被 agy-wire 正确处理:签名、谷歌调用 id、toolSummary、
// 图片、工具结果都还原到历史里。
func TestWireContractWithRustFixture(t *testing.T) {
	raw, err := os.ReadFile("testdata/rust_wire_params.json")
	if err != nil {
		t.Fatal(err)
	}
	fg := &fakeGen{results: []*genResult{{text: "done"}}}
	d := newWireTestDaemon(t, fg, nil)
	res, err := d.wireChat(raw)
	if err != nil {
		t.Fatal(err)
	}
	if r := res.(map[string]any); r["mode"] != "new" || r["stopReason"] != "end_turn" {
		t.Fatalf("结果不对: %v", r)
	}
	// MCP 服务名在协议模式下恒带 8 位十六进制后缀(见 wireMCPServerName),比对前归一成 H。
	if strings.Contains(string(fg.bodies[0]), `"mcp_c_Bash"`) {
		t.Fatal("协议模式不应出现不带哈希的 MCP 服务名 c")
	}
	body := regexp.MustCompile(`mcp_c_[0-9a-f]{8}_`).ReplaceAllString(string(fg.bodies[0]), "mcp_c_H_")
	for _, want := range []string{
		`<client_system_instructions>\nYou are a CLI.`, // 首条用户输入带客户端系统提示
		`"inlineData":{"mimeType":"image/png"`,         // 图片
		`"functionCall":{"id":"call_9","name":"mcp_c_H_Bash","args":{"command":"ls","toolSummary":"List files"}}`,
		`"thoughtSignature":"GSIG"`,
		`"functionResponse":{"id":"call_9","name":"mcp_c_H_Bash","response":{"output":"a.txt"}}`, // 不带时间戳(1.5.28)
		`},{"name":"mcp_c_H_Bash","description":"This is a tool from the`,                        // 1.5.18:MCP 工具接在内置工具后面,同一个包装里
	} {
		if !strings.Contains(body, sp(want)) {
			t.Errorf("请求里缺少 %q", sp(want))
		}
	}
}

// 下游中转把 tool_use id 换成自己的 call_xxx(2026-11-26 线上实测):名字和位置对得上就续用,
// 结果按我方 id 写回;名字也对不上才重建。
func TestWireContinueWhenClientRenamesToolIDs(t *testing.T) {
	t.Setenv("AGY_WIRE_TEST_MCP_SUFFIXES", "deadbeef")
	calls := []FunctionCall{{ID: "g1", Name: "mcp_c_deadbeef_Bash", Args: json.RawMessage(`{"command":"ls"}`)}}
	fg := &fakeGen{results: []*genResult{{calls: calls, signature: "S"}, {text: "done"}}}
	d := newWireTestDaemon(t, fg, nil)
	u1 := wireTurn{Kind: "user", FP: "u1", Text: "do it"}
	r1 := chat(t, d, baseParams("gemini-3.8-flash-high", u1))
	tcs := r1["toolCalls"].([]wireToolCallOut)
	if len(tcs) != 1 {
		t.Fatalf("应有 1 个调用: %v", r1)
	}
	a1 := wireTurn{Kind: "assistant", FP: "a1", ToolUses: []wireToolUse{{ID: "call_RENAMED", Name: "Bash"}}}
	res := wireTurn{Kind: "results", FP: "r1", Results: []wireResult{{ID: "call_RENAMED", Content: []wireContentItem{{Type: "text", Text: "a.txt"}}}}}
	r2 := chat(t, d, baseParams("gemini-3.8-flash-high", u1, a1, res))
	if r2["mode"] != "continue" {
		t.Fatalf("改名的 id 应续用, got %v", r2["mode"])
	}
	v := view(t, fg.bodies[1])
	last := v.Request.Contents[len(v.Request.Contents)-1]
	if !strings.Contains(string(last.Parts[0]), "a.txt") || strings.Contains(string(last.Parts[0]), "User denied") {
		t.Fatalf("结果应按我方 id 写回: %s", last.Parts[0])
	}

	st := d.wire.load("agy-conv:test")
	bad := wireChatParams{Cwd: st.Cwd, ToolsFP: st.ToolsFP, Turns: []wireTurn{u1, {Kind: "assistant", ToolUses: []wireToolUse{{ID: "call_X", Name: "Other"}}}, res}}
	st.TurnFPs, st.LastStop, st.LastToolUseIDs, st.LastToolUseNames = []string{"u1"}, "tool_use", []string{"toolu_a"}, []string{"Bash"}
	bad.Turns[0].FP = "u1"
	if why := wireContinueBlocker(st, &bad); why != "tool_use_id_mismatch" {
		t.Fatalf("名字也不同应重建, got %q", why)
	}
	st.LastToolUseNames = nil
	bad.Turns[1].ToolUses[0].Name = "Bash"
	if why := wireContinueBlocker(st, &bad); why != "tool_use_id_mismatch" {
		t.Fatalf("旧记录没有名字应保持严格比较, got %q", why)
	}
}
