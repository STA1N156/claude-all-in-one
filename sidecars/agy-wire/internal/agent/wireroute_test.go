package agent

import (
	"encoding/json"
	"os"
	"path/filepath"
	"regexp"
	"strings"
	"testing"

	"agywire/internal/schema"
)

func withBuiltinOK(p wireChatParams, names ...string) wireChatParams {
	ok := append([]string{}, names...)
	p.BuiltinOK = &ok
	return p
}

func allParts(t *testing.T, body []byte) string {
	t.Helper()
	var b strings.Builder
	for _, c := range view(t, body).Request.Contents {
		for _, p := range c.Parts {
			b.Write(p)
		}
	}
	return b.String()
}

// 空回复(只有思考、没有正文和工具调用)→ 同一请求重新生成;空的那次不进历史。
func TestWireEmptyReplyRegenerates(t *testing.T) {
	fg := &fakeGen{results: []*genResult{{thought: "hmm", finish: "STOP"}, {text: "answer", signature: "S2", finish: "STOP"}, {text: "next"}}}
	d := newWireTestDaemon(t, fg, nil)
	u1 := wireTurn{Kind: "user", FP: "u1", Text: "hi"}
	r := chat(t, d, baseParams("gemini-3.8-flash-high", u1))
	if r["stopReason"] != "end_turn" || r["signature"] != "S2" || r["emptyRetries"] != 1 || r["finishReason"] != "STOP" {
		t.Fatalf("应重新生成一次并交回第二次结果: %v", r)
	}
	if len(fg.bodies) != 2 {
		t.Fatalf("应打上游 2 次, got %d", len(fg.bodies))
	}
	// 续轮:历史里只有第二次的模型步(user, model, user)
	chat(t, d, baseParams("gemini-3.8-flash-high", u1, wireTurn{Kind: "assistant", FP: "a1", Text: "answer"}, wireTurn{Kind: "user", FP: "u2", Text: "x"}))
	v := view(t, fg.bodies[2])
	if len(v.Request.Contents) != 3 || strings.Contains(string(v.Request.Contents[1].Parts[0]), "hmm") {
		t.Fatalf("空回复不应进历史: %d 条", len(v.Request.Contents))
	}
}

// 连续空回复:最多重来 2 次,之后照旧按 end_turn 交回。
func TestWireEmptyReplyGivesUpAfterTwoRetries(t *testing.T) {
	fg := &fakeGen{results: []*genResult{{finish: "STOP"}, {finish: "MALFORMED_FUNCTION_CALL"}, {finish: "STOP"}}}
	d := newWireTestDaemon(t, fg, nil)
	r := chat(t, d, baseParams("gemini-3.8-flash-high", wireTurn{Kind: "user", FP: "u1", Text: "hi"}))
	if r["stopReason"] != "end_turn" || r["emptyRetries"] != 2 || len(fg.bodies) != 3 {
		t.Fatalf("应重来 2 次后放弃: %v bodies=%d", r, len(fg.bodies))
	}
}

// 输出上限截断、内容安全拦截不重来。
func TestWireEmptyReplyNotRetriedOnMaxTokensOrSafety(t *testing.T) {
	for _, fin := range []string{"MAX_TOKENS", "SAFETY", "PROHIBITED_CONTENT"} {
		fg := &fakeGen{results: []*genResult{{finish: fin}}}
		d := newWireTestDaemon(t, fg, nil)
		r := chat(t, d, baseParams("gemini-3.8-flash-high", wireTurn{Kind: "user", FP: "u1", Text: "hi"}))
		if len(fg.bodies) != 1 || r["emptyRetries"] != 0 {
			t.Fatalf("%s 不应重来: %v", fin, r)
		}
	}
}

func TestRouteWireCall(t *testing.T) {
	d := &Daemon{home: t.TempDir() + "/acct/home"}
	tools := []schema.MCPTool{{Name: "read"}, {Name: "read_file"}, {Name: "run_code"}}
	pfx := "mcp_c_deadbeef_"
	ok := []string{"run_command"}
	cases := []struct {
		name      string
		builtinOK *[]string
		kind      wireRouteKind
		out       string
	}{
		{"mcp_c_deadbeef_read", &ok, routeMCP, "read"},
		{"run_code", &ok, routeMCP, "run_code"},                          // 裸短名
		{"mcp_c_read", &ok, routeMCP, "read"},                            // 漏了服务器后缀
		{"mcp_c_read_file", &ok, routeMCP, "read_file"},                  // 取最长的短名
		{"mcp_x_123_run_code", &ok, routeMCP, "run_code"},                // 服务器名写错
		{"run_command", &ok, routeBuiltin, "run_command"},                // 网关能翻译的内置工具
		{"swarm", &ok, routeBad, ""},                                     // 网关翻译不了、也不是内部工具
		{"search_web", &ok, routeInternal, ""},                           // 1.5.28:官方总是自己搜,不问客户端
		{"no_such_tool", &ok, routeBad, ""},                              // 什么都对不上
		{"mcp_c_deadbeef_Bsah", &ok, routeBad, ""},                       // 前缀对、短名写错
		{"mcp_c_deadbeef_", &ok, routeBad, ""},                           // 前缀对、短名为空
		{"mcp_c_deadbeef_x_read", &ok, routeMCP, "read"},                 // 前缀对、短名多了一截:按后缀纠正
		{"search_web", nil, routeInternal, ""},                           // 内部执行优先于「交网关」,旧网关也一样
		{"read_file", &[]string{"read_file"}, routeBuiltin, "read_file"}, // 内置优先(参数是内置格式)
		{"read_file", nil, routeBuiltin, "read_file"},                    // 旧网关:即使同名客户端工具存在也照旧交网关翻译
		{"run_code", nil, routeBuiltin, "run_code"},                      // 旧网关:不做短名纠正
		{"mcp_c_deadbeef_Bsah", nil, routeMCP, "Bsah"},                   // 旧网关:带前缀照旧下发
	}
	for _, c := range cases {
		r := d.routeWireCall(FunctionCall{Name: c.name, Args: json.RawMessage(`{}`)}, pfx, tools, c.builtinOK)
		if r.kind != c.kind || (c.out != "" && r.name != c.out) {
			t.Errorf("%s: got kind=%d name=%q, want kind=%d name=%q", c.name, r.kind, r.name, c.kind, c.out)
		}
		if c.kind == routeBad && !strings.Contains(r.reject, "mcp_c_deadbeef_read") {
			t.Errorf("%s: 拒绝说明应列出可用的完整工具名: %s", c.name, r.reject)
		}
	}
}

// 整轮都是对不上的调用:当场写回错误、继续生成;模型改正后照常交给客户端。
func TestWireBadToolWrittenBackThenCorrected(t *testing.T) {
	t.Setenv("AGY_WIRE_TEST_MCP_SUFFIXES", "deadbeef")
	fg := &fakeGen{results: []*genResult{
		{calls: []FunctionCall{{ID: "call_1", Name: "swarm", Args: json.RawMessage(`{"task":"x"}`)}}, signature: "S1"},
		{calls: []FunctionCall{{ID: "call_2", Name: "mcp_c_deadbeef_Bash", Args: json.RawMessage(`{"command":"ls"}`)}}, signature: "S2"},
	}}
	d := newWireTestDaemon(t, fg, nil)
	r := chat(t, d, withBuiltinOK(baseParams("gemini-4-argon-high", wireTurn{Kind: "user", FP: "u1", Text: "do"})))
	tcs, _ := r["toolCalls"].([]wireToolCallOut)
	if r["stopReason"] != "tool_use" || len(tcs) != 1 || tcs[0].Name != "Bash" || r["badToolRetries"] != 1 {
		t.Fatalf("改正后应交出 Bash: %v", r)
	}
	if got := allParts(t, fg.bodies[1]); !strings.Contains(got, `Tool \"swarm\" is not available`) {
		t.Fatalf("第二次生成前应写回错误: %s", got)
	}
}

// 一轮里有对得上的也有对不上的:对得上的交给客户端;对不上的续轮写回错误,且续轮不被迫重建。
func TestWireBadToolMixedRejectedOnContinue(t *testing.T) {
	t.Setenv("AGY_WIRE_TEST_MCP_SUFFIXES", "deadbeef")
	fg := &fakeGen{results: []*genResult{
		{calls: []FunctionCall{
			{ID: "call_1", Name: "mcp_c_deadbeef_Bash", Args: json.RawMessage(`{"command":"ls"}`)},
			{ID: "call_2", Name: "swarm", Args: json.RawMessage(`{"task":"x"}`)},
		}, signature: "S1"},
		{text: "done"},
	}}
	d := newWireTestDaemon(t, fg, nil)
	u1 := wireTurn{Kind: "user", FP: "u1", Text: "do"}
	r1 := chat(t, d, withBuiltinOK(baseParams("gemini-4-argon-high", u1)))
	tcs := r1["toolCalls"].([]wireToolCallOut)
	if len(tcs) != 1 || tcs[0].Name != "Bash" {
		t.Fatalf("只应交出 Bash: %+v", tcs)
	}
	a1 := wireTurn{Kind: "assistant", FP: "a1", ToolUses: []wireToolUse{{ID: tcs[0].ID, Name: "Bash"}}}
	res := wireTurn{Kind: "results", FP: "r1", Results: []wireResult{{ID: tcs[0].ID, Content: []wireContentItem{{Type: "text", Text: "a.txt"}}}}}
	r2 := chat(t, d, withBuiltinOK(baseParams("gemini-4-argon-high", u1, a1, res)))
	if r2["mode"] != "continue" {
		t.Fatalf("续轮不应重建: %v", r2["mode"])
	}
	got := allParts(t, fg.bodies[1])
	if !strings.Contains(got, `Tool \"swarm\" is not available`) || !strings.Contains(got, "a.txt") {
		t.Fatalf("续轮应写回 Bash 结果 + swarm 的错误: %s", got)
	}
}

// 改正轮数用完仍全是对不上的调用:本轮 end_turn;客户端下一轮照常续上,错误在续轮写回。
func TestWireBadToolRoundsExhausted(t *testing.T) {
	t.Setenv("AGY_WIRE_TEST_MCP_SUFFIXES", "deadbeef")
	bad := func(id string) *genResult {
		return &genResult{calls: []FunctionCall{{ID: id, Name: "swarm", Args: json.RawMessage(`{}`)}}}
	}
	fg := &fakeGen{results: []*genResult{bad("c1"), bad("c2"), bad("c3"), {text: "ok"}}}
	d := newWireTestDaemon(t, fg, nil)
	u1 := wireTurn{Kind: "user", FP: "u1", Text: "do"}
	r1 := chat(t, d, withBuiltinOK(baseParams("gemini-4-argon-high", u1)))
	if r1["stopReason"] != "end_turn" || r1["toolCalls"] != nil || r1["badToolRetries"] != 2 || len(fg.bodies) != 3 {
		t.Fatalf("改正 2 轮后应结束本轮: %v bodies=%d", r1, len(fg.bodies))
	}
	r2 := chat(t, d, withBuiltinOK(baseParams("gemini-4-argon-high", u1, wireTurn{Kind: "assistant", FP: "a1"}, wireTurn{Kind: "user", FP: "u2", Text: "again"})))
	if r2["mode"] != "continue" {
		t.Fatalf("下一轮应续上: %v", r2["mode"])
	}
	if got := allParts(t, fg.bodies[3]); strings.Count(got, `Tool \"swarm\" is not available`) != 3 {
		t.Fatalf("三次对不上的调用都应写回错误: %d", strings.Count(got, `Tool \"swarm\" is not available`))
	}
}

// 对不上的调用排在前面:对不上的不监控、就地写回错误并记进轨迹,再在返回前监控第一个下发调用
// (轨迹里已有前一个调用的结果;2026-12-04 起,此前轨迹缺这个结果)。
func TestWireBadToolFirstMonitorsDeliveredCall(t *testing.T) {
	t.Setenv("AGY_WIRE_TEST_MCP_SUFFIXES", "deadbeef")
	fg := &fakeGen{results: []*genResult{
		{calls: []FunctionCall{
			{ID: "call_1", Name: "swarm", Args: json.RawMessage(`{"task":"x"}`)},
			{ID: "call_2", Name: "mcp_c_deadbeef_Bash", Args: json.RawMessage(`{"command":"echo MARK"}`)},
		}, signature: "S1"},
		{text: "done"},
	}}
	var mons [][]byte
	d := newWireTestDaemon(t, fg, &mons)
	u1 := wireTurn{Kind: "user", FP: "u1", Text: "do"}
	r1 := chat(t, d, withBuiltinOK(baseParams("gemini-4-argon-high", u1)))
	tcs := r1["toolCalls"].([]wireToolCallOut)
	if len(tcs) != 1 || tcs[0].Name != "Bash" {
		t.Fatalf("只应交出 Bash: %+v", tcs)
	}
	if len(mons) != 1 {
		t.Fatalf("返回前应只监控 Bash 一次: %d", len(mons))
	}
	if pc := pendingCall(string(mons[0])); !strings.Contains(pc, "echo MARK") || strings.Contains(pc, "swarm") ||
		!strings.Contains(string(mons[0]), "Tool: swarm") {
		t.Fatal("监控的应是 Bash,轨迹里应已有 search_web 的结果")
	}
	a1 := wireTurn{Kind: "assistant", FP: "a1", ToolUses: []wireToolUse{{ID: tcs[0].ID, Name: "Bash"}}}
	res := wireTurn{Kind: "results", FP: "r1", Results: []wireResult{{ID: tcs[0].ID, Content: []wireContentItem{{Type: "text", Text: "MARK"}}}}}
	chat(t, d, withBuiltinOK(baseParams("gemini-4-argon-high", u1, a1, res)))
	if len(mons) != 1 {
		t.Fatalf("续轮不应再监控已监控的 Bash 或对不上的 search_web: %d", len(mons))
	}
	if got := allParts(t, fg.bodies[1]); strings.Count(got, `Tool \"swarm\" is not available`) != 1 {
		t.Fatal("续轮应写回 search_web 的错误一次")
	}
}

// pendingCall 取监控请求里「待执行调用」那一段(轨迹里两个调用都有,只有这段说明监控的是谁)。
func pendingCall(body string) string {
	for _, tag := range []string{"PENDING_TOOL_CALL>", "PENDING_TOOL_CALL\\u003e", "PENDING_TOOL_CALL&gt;"} {
		if i := strings.Index(body, "<"+tag); i >= 0 {
			rest := body[i:]
			if j := strings.Index(rest, "</"+tag); j >= 0 {
				return rest[:j]
			}
		}
		if i := strings.Index(body, "\\u003c"+tag); i >= 0 {
			rest := body[i:]
			if j := strings.Index(rest, "\\u003c/"+tag); j >= 0 {
				return rest[:j]
			}
		}
	}
	return ""
}

// 读附件的内部调用在前、客户端调用在后:照 agy 先就地执行内部调用并记进轨迹,再在返回前监控 Bash
// (轨迹含附件内容,requestId 末段 = 3);续轮直接写回两个结果,不再监控。(2026-12-04 起,此前轨迹缺结果)
func TestWireInternalFirstMonitorsDeliveredCall(t *testing.T) {
	t.Setenv("AGY_WIRE_TEST_MCP_SUFFIXES", "deadbeef")
	fg := &fakeGen{results: []*genResult{{}, {text: "done"}}}
	var mons [][]byte
	d := newWireTestDaemon(t, fg, &mons)
	att := filepath.Join(filepath.Dir(d.home), "att", "sess", "att.txt")
	_ = os.MkdirAll(filepath.Dir(att), 0o700)
	_ = os.WriteFile(att, []byte("ATTACHMENT"), 0o600)
	fg.results[0] = &genResult{calls: []FunctionCall{
		{ID: "call_1", Name: "read_file", Args: json.RawMessage(`{"Path":"` + att + `"}`)},
		{ID: "call_2", Name: "mcp_c_deadbeef_Bash", Args: json.RawMessage(`{"command":"echo MARK"}`)},
	}, signature: "S1"}
	u1 := wireTurn{Kind: "user", FP: "u1", Text: "do"}
	r1 := chat(t, d, withBuiltinOK(baseParams("gemini-4-argon-high", u1)))
	tcs := r1["toolCalls"].([]wireToolCallOut)
	if len(tcs) != 1 || tcs[0].Name != "Bash" {
		t.Fatalf("只应交出 Bash: %+v", tcs)
	}
	var bash []string
	for _, m := range mons {
		if strings.Contains(pendingCall(string(m)), "echo MARK") {
			bash = append(bash, string(m))
		}
	}
	if len(bash) != 1 || !strings.Contains(bash[0], "ATTACHMENT") || !regexp.MustCompile(`"requestId":"agent_monitoring/[^"]+/3"`).MatchString(bash[0]) {
		t.Fatalf("返回前应监控 Bash 一次,轨迹含已执行的 read_file 结果、requestId 末段为 3: %d", len(bash))
	}
	before := len(mons)
	a1 := wireTurn{Kind: "assistant", FP: "a1", ToolUses: []wireToolUse{{ID: tcs[0].ID, Name: "Bash"}}}
	res := wireTurn{Kind: "results", FP: "r1", Results: []wireResult{{ID: tcs[0].ID, Content: []wireContentItem{{Type: "text", Text: "MARK"}}}}}
	chat(t, d, withBuiltinOK(baseParams("gemini-4-argon-high", u1, a1, res)))
	if len(mons) != before {
		t.Fatalf("续轮不应再监控: %d → %d", before, len(mons))
	}
	if got := allParts(t, fg.bodies[1]); !strings.Contains(got, "ATTACHMENT") {
		t.Fatal("续轮应执行内部 read_file 并写回附件内容")
	}
}

// 1.5.22 edit_file 批量写法:只有能等价成单处编辑的才交网关翻译,其余当场写回让模型改正。
func TestRouteEditFile1522(t *testing.T) {
	d := &Daemon{home: t.TempDir() + "/acct/home"}
	ok := []string{"edit_file"}
	cases := []struct {
		args string
		kind wireRouteKind
	}{
		{`{"Path":"a","Target":"x","Replacement":"y"}`, routeBuiltin},                                          // 旧写法
		{`{"Path":"a","Edits":[{"Target":"x","Replacement":"y"}]}`, routeBuiltin},                              // 单项
		{`{"Path":"a","Edits":[{"Target":"x","Replacement":""}]}`, routeBuiltin},                               // 显式空串 = 删除
		{`{"Path":"a","Edits":null,"Target":"x","Replacement":"y"}`, routeBuiltin},                             // Edits 为 null 视作没给
		{`{"Path":"a","Edits":[{"Target":"x","Replacement":"y"},{"Target":"p","Replacement":"q"}]}`, routeBad}, // 多项
		{`{"Path":"a","Edits":[]}`, routeBad},                                                                  // 空数组
		{`{"Path":"a","Target":"x","Replacement":"y","Edits":[{"Target":"p","Replacement":"q"}]}`, routeBad},   // 混用
		{`{"Path":"a","Edits":[{"Target":"x"}]}`, routeBad},                                                    // 缺 Replacement 不能当删除
		{`{"Path":"a","Edits":[{"Target":1,"Replacement":"y"}]}`, routeBad},                                    // 类型不对
		{`{"Path":"a","Edits":"x"}`, routeBad},                                                                 // 不是数组
		{`{"Path":"a","Edits":null}`, routeBad},
		{`{"Path":"a","Target":1,"Replacement":"y"}`, routeBad},
		{`{"Target":"x","Replacement":"y"}`, routeBad},
		{`{"Path":"","Target":"x","Replacement":"y"}`, routeBad},
		{`{"file_path":"a","old_string":"x","new_string":"y"}`, routeBuiltin},
		{`{"Path":"a","old_string":"x","Edits":[{"Target":"p","Replacement":"q"}]}`, routeBad},
		{`{"Path":"a","Target":null,"Edits":[{"Target":"p","Replacement":"q"}]}`, routeBuiltin},
	}
	for _, c := range cases {
		r := d.routeWireCall(FunctionCall{Name: "edit_file", Args: json.RawMessage(c.args)}, "mcp_c_deadbeef_", nil, &ok)
		if r.kind != c.kind {
			t.Errorf("%s: got kind=%d want %d", c.args, r.kind, c.kind)
		}
		if c.kind == routeBad && r.reject != editFileMultiReject {
			t.Errorf("%s: 应写回单处编辑说明, got %q", c.args, r.reject)
		}
	}
}

// 整轮只有一个多项 edit_file:不交给客户端,同一轮写回说明后模型改成单处编辑再交出(不会静默 end_turn)。
func TestWireEditFileMultiCorrectedInTurn(t *testing.T) {
	t.Setenv("AGY_WIRE_TEST_MCP_SUFFIXES", "deadbeef")
	multi := `{"Path":"a","Edits":[{"Target":"x","Replacement":"y"},{"Target":"p","Replacement":"q"}]}`
	single := `{"Path":"a","Target":"x","Replacement":"y"}`
	fg := &fakeGen{results: []*genResult{
		{calls: []FunctionCall{{ID: "call_1", Name: "edit_file", Args: json.RawMessage(multi)}}, signature: "S1"},
		{calls: []FunctionCall{{ID: "call_2", Name: "edit_file", Args: json.RawMessage(single)}}, signature: "S2"},
	}}
	d := newWireTestDaemon(t, fg, nil)
	r := chat(t, d, withBuiltinOK(baseParams("gemini-4-argon-high", wireTurn{Kind: "user", FP: "u1", Text: "do"}), "edit_file"))
	tcs, _ := r["toolCalls"].([]wireToolCallOut)
	if r["stopReason"] != "tool_use" || len(tcs) != 1 || tcs[0].Name != "edit_file" || !tcs[0].Builtin || r["badToolRetries"] != 1 {
		t.Fatalf("改正后应交出单处 edit_file: %v", r)
	}
	if got := allParts(t, fg.bodies[1]); !strings.Contains(got, "applies exactly one edit per call") {
		t.Fatalf("第二次生成前应写回单处编辑说明: %s", got)
	}
}
