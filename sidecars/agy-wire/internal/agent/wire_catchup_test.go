package agent

import (
	"bytes"
	"encoding/json"
	"strings"
	"testing"
)

// 发往上游的 systemInstruction 原文(接续时必须逐字节不变,否则谷歌那边的前缀缓存作废)。
func sysRaw(t *testing.T, b []byte) []byte {
	t.Helper()
	var v struct {
		Request struct {
			SystemInstruction json.RawMessage `json:"systemInstruction"`
		} `json:"request"`
	}
	if err := json.Unmarshal(b, &v); err != nil {
		t.Fatal(err)
	}
	if len(v.Request.SystemInstruction) == 0 {
		t.Fatal("请求里没有 systemInstruction")
	}
	return v.Request.SystemInstruction
}

func cascadeOf(t *testing.T, b []byte) string {
	return strings.Split(view(t, b).RequestID, "/")[1]
}

// 会话在 A 号答了一轮,之后在 B 号答了几轮,又回到 A:应接续(catchup)原 cascade,
// 系统提示与 A 号已发过的内容逐字节不变,别处的轮次按顺序追加,不重复。
func TestWireCatchUpAfterForeignTurns(t *testing.T) {
	fg := &fakeGen{results: []*genResult{{text: "hello", signature: "SIG1"}, {text: "back on A"}}}
	d := newWireTestDaemon(t, fg, nil)
	u1 := wireTurn{Kind: "user", FP: "u1", Text: "hi"}
	chat(t, d, baseParams("gemini-3.8-flash-high", u1))

	a1 := wireTurn{Kind: "assistant", FP: "a1", Text: "hello"}
	u2 := wireTurn{Kind: "user", FP: "u2", Text: "second"}
	a2 := wireTurn{Kind: "assistant", FP: "a2", Text: "answered elsewhere"} // B 号答的
	u3 := wireTurn{Kind: "user", FP: "u3", Text: "third"}
	r := chat(t, d, baseParams("gemini-3.8-flash-high", u1, a1, u2, a2, u3))
	if r["mode"] != "catchup" {
		t.Fatalf("回到原号应接续: %v", r["mode"])
	}
	b1, b2 := fg.bodies[0], fg.bodies[1]
	if cascadeOf(t, b1) != cascadeOf(t, b2) {
		t.Fatal("接续必须沿用原 cascade")
	}
	if !bytes.Equal(sysRaw(t, b1), sysRaw(t, b2)) {
		t.Fatal("接续时系统提示必须逐字节不变")
	}
	v1, v2 := view(t, b1), view(t, b2)
	if len(v2.Request.Contents) != 5 {
		t.Fatalf("历史应为 u1/a1/u2/a2/u3 共 5 条, got %d", len(v2.Request.Contents))
	}
	if !bytes.Equal(v1.Request.Contents[0].Parts[0], v2.Request.Contents[0].Parts[0]) {
		t.Fatal("A 号已发过的首条用户输入必须逐字节不变(含当时的时间戳)")
	}
	roles := ""
	for _, c := range v2.Request.Contents {
		roles += c.Role[:1]
	}
	if roles != "umumu" {
		t.Fatalf("角色顺序不对: %s", roles)
	}
	if !strings.Contains(string(v2.Request.Contents[1].Parts[0]), "SIG1") {
		t.Fatal("A 号自己的上一步应保留签名")
	}
	if !strings.Contains(string(v2.Request.Contents[2].Parts[0]), "second") ||
		!strings.Contains(string(v2.Request.Contents[3].Parts[0]), "answered elsewhere") ||
		!strings.Contains(string(v2.Request.Contents[4].Parts[0]), "third") {
		t.Fatal("别处的轮次应按顺序追加")
	}
	// 接续后的记录可以继续正常续写
	a3 := wireTurn{Kind: "assistant", FP: "a3", Text: "back on A"}
	u4 := wireTurn{Kind: "user", FP: "u4", Text: "fourth"}
	fg.results = append(fg.results, &genResult{text: "ok"})
	if r := chat(t, d, baseParams("gemini-3.8-flash-high", u1, a1, u2, a2, u3, a3, u4)); r["mode"] != "continue" {
		t.Fatalf("接续之后应能正常续写: %v", r["mode"])
	}
	if cascadeOf(t, fg.bodies[2]) != cascadeOf(t, b1) {
		t.Fatal("后续续写仍是同一 cascade")
	}
}

// A 号交出工具调用后会话跑去 B:B 号拿着结果答了一轮(还调了自己的工具),再回到 A。
// 我方挂起的调用按结果写回,B 号的工具调用与结果按谷歌 id 还原并配对。
func TestWireCatchUpResolvesPendingThenAppendsForeignTools(t *testing.T) {
	t.Setenv("AGY_WIRE_TEST_MCP_SUFFIXES", "deadbeef")
	calls := []FunctionCall{{ID: "call_1", Name: "mcp_c_deadbeef_Bash", Args: json.RawMessage(`{"command":"ls","toolSummary":"List"}`)}}
	fg := &fakeGen{results: []*genResult{{thought: "plan", calls: calls, signature: "SIGA"}, {text: "done"}}}
	d := newWireTestDaemon(t, fg, nil)
	u1 := wireTurn{Kind: "user", FP: "u1", Text: "do it"}
	r1 := chat(t, d, baseParams("gemini-3.8-flash-high", u1))
	tcs := r1["toolCalls"].([]wireToolCallOut)

	a1 := wireTurn{Kind: "assistant", FP: "a1", ToolUses: []wireToolUse{{ID: tcs[0].ID, Name: "Bash"}}}
	res1 := wireTurn{Kind: "results", FP: "r1", Results: []wireResult{{ID: tcs[0].ID, Content: []wireContentItem{{Type: "text", Text: "a.txt"}}}}}
	// B 号:带它自己签名的工具步
	a2 := wireTurn{Kind: "assistant", FP: "a2", Signature: "SIGB", ToolUses: []wireToolUse{{ID: "toolu_b", Name: "Bash", Input: json.RawMessage(`{"command":"pwd"}`)}},
		CallMeta: map[string]wireCallMeta{"toolu_b": {Summary: "Dir", GemID: "call_b"}}}
	res2 := wireTurn{Kind: "results", FP: "r2", Results: []wireResult{{ID: "toolu_b", Content: []wireContentItem{{Type: "text", Text: "/w"}}}}}
	a3 := wireTurn{Kind: "assistant", FP: "a3", Text: "B says hi"}
	u2 := wireTurn{Kind: "user", FP: "u2", Text: "next"}
	r := chat(t, d, baseParams("gemini-3.8-flash-high", u1, a1, res1, a2, res2, a3, u2))
	if r["mode"] != "catchup" {
		t.Fatalf("应接续: %v", r["mode"])
	}
	if cascadeOf(t, fg.bodies[0]) != cascadeOf(t, fg.bodies[1]) {
		t.Fatal("接续必须沿用原 cascade")
	}
	all := ""
	for _, c := range view(t, fg.bodies[1]).Request.Contents {
		for _, p := range c.Parts {
			all += string(p)
		}
	}
	for _, want := range []string{
		`"id":"call_1"`, `"output":"a.txt"`, // 我方挂起调用的结果写回
		`"id":"call_b"`, `"toolSummary":"Dir"`, `"thoughtSignature":"SIGB"`, `"output":"/w"`, // B 号工具步还原
		"B says hi", "next",
	} {
		if !strings.Contains(all, want) {
			t.Fatalf("接续后的历史缺 %s", want)
		}
	}
	if strings.Count(all, `"output":"a.txt"`) != 1 {
		t.Fatal("我方调用的结果只能写回一次")
	}
}

// 其它阻断原因(历史改写)不走接续,照旧新开 cascade。
func TestWireCatchUpOnlyForForeignTurns(t *testing.T) {
	st := &wireConv{TurnFPs: []string{"u1"}, LastStop: "end_turn"}
	p := &wireChatParams{Turns: []wireTurn{{Kind: "user", FP: "u1"}, {Kind: "assistant", FP: "a1"}, {Kind: "user", FP: "u2"}, {Kind: "assistant", FP: "a2"}, {Kind: "user", FP: "u3"}}}
	if k, ok := wireCatchUpFrom(st, p, wireContinueBlocker(st, p)); !ok || k != 3 {
		t.Fatalf("别处多出的助手轮应从下标 3 接续: k=%d ok=%v", k, ok)
	}
	for _, why := range []string{"", "turn_changed(at=0/1,kind=user)", "history_shorter(record=1,req=2)", "tools_changed"} {
		if _, ok := wireCatchUpFrom(st, p, why); ok {
			t.Fatalf("阻断原因 %q 不应接续", why)
		}
	}
	if _, ok := wireCatchUpFrom(nil, p, "extra_assistant_turn"); ok {
		t.Fatal("没有记录不能接续")
	}
}
