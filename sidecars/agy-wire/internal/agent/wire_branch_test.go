package agent

import (
	"encoding/json"
	"fmt"
	"sync"
	"testing"
	"time"
)

// 同一句话开的两个会话落到同一个会话键上、交替发请求:各自续写自己的 cascade,互不覆盖
// (以前一个键只有一份记录,每切换一次就整段重建、谷歌缓存归零)。
func TestWireBranchesInterleavedConversations(t *testing.T) {
	fg := &fakeGen{results: []*genResult{{text: "answer A1"}, {text: "answer B1"}, {text: "answer A2"}, {text: "answer B2"}}}
	d := newWireTestDaemon(t, fg, nil)
	model := "gemini-3.8-flash-high"
	u0 := wireTurn{Kind: "user", FP: "u0", Text: "same first prompt"}

	if r := chat(t, d, baseParams(model, u0)); r["mode"] != "new" {
		t.Fatalf("A 首轮应新开: %v", r["mode"])
	}
	if r := chat(t, d, baseParams(model, u0)); r["mode"] != "rebuild" {
		t.Fatalf("B 首轮(与 A 同键)应另开一份分支重建,而不是覆盖 A: %v", r["mode"])
	}
	aA1 := wireTurn{Kind: "assistant", FP: "aA1", Text: "answer A1"}
	uA2 := wireTurn{Kind: "user", FP: "uA2", Text: "A second"}
	if r := chat(t, d, baseParams(model, u0, aA1, uA2)); r["mode"] != "continue" {
		t.Fatalf("A 第二轮应续写 A 的分支: %v", r["mode"])
	}
	aB1 := wireTurn{Kind: "assistant", FP: "aB1", Text: "answer B1"}
	uB2 := wireTurn{Kind: "user", FP: "uB2", Text: "B second"}
	if r := chat(t, d, baseParams(model, u0, aB1, uB2)); r["mode"] != "continue" {
		t.Fatalf("B 第二轮应续写 B 的分支: %v", r["mode"])
	}
	cA1, cB1, cA2, cB2 := cascadeOf(t, fg.bodies[0]), cascadeOf(t, fg.bodies[1]), cascadeOf(t, fg.bodies[2]), cascadeOf(t, fg.bodies[3])
	if cA1 != cA2 || cB1 != cB2 {
		t.Fatal("各自续写必须沿用各自的 cascade")
	}
	if cA1 == cB1 {
		t.Fatal("两个会话不能共用一个 cascade")
	}
	// A 第二轮的历史是 A 自己的(u0 / A1 / A second),没有混进 B 的回答
	v := view(t, fg.bodies[2])
	if len(v.Request.Contents) != 3 {
		t.Fatalf("A 第二轮历史应为 3 条, got %d", len(v.Request.Contents))
	}
}

func branchRec(fps []string, text string, updated time.Time) *wireConv {
	return &wireConv{TurnFPs: fps, ToolsFP: "tfp", Cwd: "/w", LastStop: "end_turn", LastTextFP: wireTextFP(text), Updated: updated}
}

func branchReq(turns ...wireTurn) *wireChatParams {
	p := baseParams("gemini-3.8-flash-high", turns...)
	return &p
}

func TestWirePickBranchRules(t *testing.T) {
	t0 := time.Now()
	u := func(fp string) wireTurn { return wireTurn{Kind: "user", FP: fp, Text: fp} }
	a := func(fp, text string) wireTurn { return wireTurn{Kind: "assistant", FP: fp, Text: text} }

	// 改了最后一条用户输入(重试 / 编辑):接不上 → 另开一份(不在原位覆盖,分不清是不是另一个会话)
	recs := make([]*wireConv, wireMaxBranches)
	recs[0] = branchRec([]string{"u0", "a1", "u2", "a3", "u4"}, "x", t0)
	if slot, why := wirePickBranch(recs, nil, branchReq(u("u0"), a("a1", ""), u("u2"), a("a3", ""), u("u4b"))); slot != 1 || why != "free" {
		t.Fatalf("改末尾应另开分支: slot=%d why=%s", slot, why)
	}
	// 只有第一句相同的新会话 → 另开一份
	if slot, why := wirePickBranch(recs, nil, branchReq(u("u0"))); slot != 1 || why != "free" {
		t.Fatalf("同键新会话应另开分支: slot=%d why=%s", slot, why)
	}
	// 两份都能续写(纯文字回复)时,按客户端回传的上一轮正文挑
	recs[1] = branchRec([]string{"u0"}, "reply B", t0.Add(time.Second))
	recs[2] = branchRec([]string{"u0"}, "reply C", t0.Add(2*time.Second))
	if slot, why := wirePickBranch(recs, nil, branchReq(u("u0"), a("aB", "reply  B\n"), u("next"))); slot != 1 || why != "fits" {
		t.Fatalf("应按正文对上 B: slot=%d why=%s", slot, why)
	}
	// 多份都能接、正文却都对不上:不猜(猜错就拿别人的历史续写),另开一份重建
	if slot, why := wirePickBranch(recs, nil, branchReq(u("u0"), a("aZ", "reworded by client"), u("next"))); slot != 3 || why != "ambiguous_free" {
		t.Fatalf("分不清时应另开分支: slot=%d why=%s", slot, why)
	}
	// 只有一份能接:照旧续写(与单记录时一致),正文对不上只打标记
	one := []*wireConv{branchRec([]string{"u0"}, "reply B", t0), nil, nil, nil}
	if slot, why := wirePickBranch(one, nil, branchReq(u("u0"), a("aZ", "reworded by client"), u("next"))); slot != 0 || why != "fits_text_mismatch" {
		t.Fatalf("唯一能接的应续写并标记: slot=%d why=%s", slot, why)
	}
	// 被预留的空位不能再当空位
	if slot, why := wirePickBranch([]*wireConv{nil, nil, nil, nil}, []bool{true, false, false, false}, branchReq(u("u0"))); slot != 1 || why != "free" {
		t.Fatalf("预留位不能再分: slot=%d why=%s", slot, why)
	}
	// 都占满且都接不上 → 挤掉最久没更新的
	recs[3] = branchRec([]string{"u9"}, "", t0.Add(3*time.Second))
	if slot, why := wirePickBranch(recs, nil, branchReq(u("zz"))); slot != 0 || why != "evict_oldest" {
		t.Fatalf("满了应挤掉最旧的: slot=%d why=%s", slot, why)
	}
}

func TestWireBranchKeyKeepsSlotZero(t *testing.T) {
	if wireBranchKey("k", 0) != "k" {
		t.Fatal("第 0 份必须沿用原会话键,升级前落盘的记录才能续上")
	}
	if wireBranchKey("k", 2) == wireBranchKey("k", 1) {
		t.Fatal("各分支键要不同")
	}
}

// 两个同键的新会话并发选分支:在都还没落盘(预留未释放)时必须拿到不同的位置;释放后空位可再用。
func TestWirePickBranchReservesFreeSlot(t *testing.T) {
	w := newWireStore(t.TempDir())
	p := branchReq(wireTurn{Kind: "user", FP: "u0", Text: "same"})
	s1, why1, known1, _, rel1 := w.pickBranch("k", p)
	s2, why2, known2, _, rel2 := w.pickBranch("k", p)
	if s1 == s2 || why1 != "free" || why2 != "free" {
		t.Fatalf("并发新会话应拿到不同空位: %d(%s) %d(%s)", s1, why1, s2, why2)
	}
	if known1 || !known2 {
		t.Fatalf("第二个请求应知道这个键下已有(预留的)分支: %v %v", known1, known2)
	}
	rel1()
	rel1() // 重复释放无害
	if s3, _, _, _, rel3 := w.pickBranch("k", p); s3 != s1 {
		t.Fatalf("释放后空位应可再用: got %d want %d", s3, s1)
	} else {
		rel3()
	}
	rel2()
}

// Kimi 复审高 1:键下有多份记录时,「唯一能接」的那份正文对不上也不能续写(别的会话重试 / 改了上一轮,
// 恰好只有另一个会话的短记录结构上接得上)。
func TestWirePickBranchUniqueFitButOtherRecordsExist(t *testing.T) {
	t0 := time.Now()
	recs := []*wireConv{
		branchRec([]string{"u0", "aA1", "uA2"}, "A2 reply", t0.Add(time.Second)),
		branchRec([]string{"u0"}, "B1", t0),
		nil, nil,
	}
	p := branchReq(wireTurn{Kind: "user", FP: "u0", Text: "u0"}, wireTurn{Kind: "assistant", FP: "aA1x", Text: "A1 edited"},
		wireTurn{Kind: "user", FP: "uA2x", Text: "A2 edited"})
	if slot, why := wirePickBranch(recs, nil, p); slot != 2 || why != "ambiguous_free" {
		t.Fatalf("不能借 B 的短记录续写 A 的请求: slot=%d why=%s", slot, why)
	}
}

// 可阻塞的假上游:每次调用先报到再等放行,按调用顺序编号回复。并发安全。
type gateGen struct {
	mu      sync.Mutex
	n       int
	entered chan int
	release chan struct{}
}

func installGateGen(d *Daemon) *gateGen {
	g := &gateGen{entered: make(chan int, 8), release: make(chan struct{})}
	d.testGen = func([]byte) (*genResult, error) {
		g.mu.Lock()
		g.n++
		k := g.n
		g.mu.Unlock()
		g.entered <- k
		<-g.release
		return &genResult{text: fmt.Sprintf("reply %d", k)}, nil
	}
	return g
}

func (g *gateGen) waitEntered(t *testing.T) {
	t.Helper()
	select {
	case <-g.entered:
	case <-time.After(5 * time.Second):
		t.Fatal("等不到请求进入上游(可能被别的请求的分支锁挡住了)")
	}
}

func asyncChat(t *testing.T, d *Daemon, p wireChatParams, route string, wg *sync.WaitGroup, out *map[string]any) {
	p.RouteID = route
	wg.Add(1)
	go func() {
		defer wg.Done()
		raw, _ := json.Marshal(p)
		r, err := d.wireChat(raw)
		if err != nil {
			t.Error(err)
			return
		}
		*out = r.(map[string]any)
	}()
}

// 两个同开头的新会话同时到达:各拿一份分支、同时打上游(不是一个排队等另一个),两份记录都保留。
func TestWireBranchConcurrentNewSessions(t *testing.T) {
	d := newWireTestDaemon(t, &fakeGen{}, nil)
	g := installGateGen(d)
	u0 := wireTurn{Kind: "user", FP: "u0", Text: "same first prompt"}
	var wg sync.WaitGroup
	var r1, r2 map[string]any
	asyncChat(t, d, baseParams("gemini-3.8-flash-high", u0), "ra", &wg, &r1)
	asyncChat(t, d, baseParams("gemini-3.8-flash-high", u0), "rb", &wg, &r2)
	g.waitEntered(t)
	g.waitEntered(t)
	close(g.release)
	wg.Wait()
	recs := d.wire.loadBranches("agy-conv:test")
	if recs[0] == nil || recs[1] == nil || recs[0].Cascade == recs[1].Cascade {
		t.Fatalf("应有两份独立分支: %v %v", recs[0] != nil, recs[1] != nil)
	}
	if r1["mode"] == "detached" || r2["mode"] == "detached" {
		t.Fatalf("不应有人排队超时: %v %v", r1["mode"], r2["mode"])
	}
}

// 重复请求在等锁期间,所选分支被前一个请求推进:拿锁后发现版本变了要重选,另开一份,不覆盖原分支。
func TestWireBranchAdvancedWhileWaitingRepicks(t *testing.T) {
	d := newWireTestDaemon(t, &fakeGen{}, nil)
	g := installGateGen(d)
	model := "gemini-3.8-flash-high"
	u0 := wireTurn{Kind: "user", FP: "u0", Text: "hi"}
	var wg sync.WaitGroup
	var r0, r1, r2 map[string]any
	asyncChat(t, d, baseParams(model, u0), "r0", &wg, &r0)
	g.waitEntered(t)
	g.release <- struct{}{}
	wg.Wait()
	c0 := d.wire.load("agy-conv:test").Cascade

	turns := []wireTurn{u0, {Kind: "assistant", FP: "a1", Text: "reply 1"}, {Kind: "user", FP: "u1", Text: "next"}}
	asyncChat(t, d, baseParams(model, turns...), "r1", &wg, &r1)
	g.waitEntered(t) // r1 持有第 0 份的锁,卡在上游
	asyncChat(t, d, baseParams(model, turns...), "r2", &wg, &r2)
	deadline := time.Now().Add(5 * time.Second)
	for { // 等 r2 也选中第 0 份、排上锁(第 0 份的序号到 3)
		d.wire.mu.Lock()
		n := d.wire.seq["agy-conv:test"]
		d.wire.mu.Unlock()
		if n >= 3 {
			break
		}
		if time.Now().After(deadline) {
			t.Fatal("r2 没有排到第 0 份的锁上")
		}
		time.Sleep(10 * time.Millisecond)
	}
	g.release <- struct{}{} // 放 r1:第 0 份被推进
	g.waitEntered(t)        // r2 重选后进入上游
	g.release <- struct{}{}
	wg.Wait()
	if r1["mode"] != "continue" || r2["mode"] != "rebuild" {
		t.Fatalf("r1 应续写、r2 应重选后另开分支重建: %v %v", r1["mode"], r2["mode"])
	}
	recs := d.wire.loadBranches("agy-conv:test")
	if recs[0] == nil || recs[0].Cascade != c0 || len(recs[0].TurnFPs) != 3 {
		t.Fatal("第 0 份必须保留 r1 推进后的原 cascade,不能被 r2 覆盖")
	}
	if recs[1] == nil || recs[1].Cascade == c0 {
		t.Fatal("r2 应落在另一份分支上")
	}
}

// Kimi 第三轮高 1:旧落盘记录 / 空正文没有指纹,不能当「没有对不上的证据」放行。键下有多份记录时,
// 唯一能接的那份没有正面证据也不续写;只有一份记录时照旧续写(与以前单记录行为一致)。
func TestWirePickBranchNoEvidenceWithOtherRecords(t *testing.T) {
	t0 := time.Now()
	legacyB := branchRec([]string{"u0"}, "", t0) // 升级前的记录:LastTextFP 为空
	recs := []*wireConv{
		branchRec([]string{"u0", "aA1", "uA2"}, "A2 reply", t0.Add(time.Second)),
		legacyB,
		nil, nil,
	}
	p := branchReq(wireTurn{Kind: "user", FP: "u0", Text: "u0"}, wireTurn{Kind: "assistant", FP: "aA1x", Text: "A1 edited"},
		wireTurn{Kind: "user", FP: "uA2x", Text: "A2 edited"})
	if slot, why := wirePickBranch(recs, nil, p); slot != 2 || why != "ambiguous_free" {
		t.Fatalf("多份记录时不能借没有指纹的短记录续写: slot=%d why=%s", slot, why)
	}
	// 空正文回复(纯文字为空)同理
	emptyReply := branchRec([]string{"u0"}, "", t0)
	recs[1] = emptyReply
	pe := branchReq(wireTurn{Kind: "user", FP: "u0", Text: "u0"}, wireTurn{Kind: "assistant", FP: "ae", Text: ""},
		wireTurn{Kind: "user", FP: "u2", Text: "next"})
	if slot, why := wirePickBranch(recs, nil, pe); slot != 2 || why != "ambiguous_free" {
		t.Fatalf("空正文没有证据,多份记录时不续写: slot=%d why=%s", slot, why)
	}
	// 只有这一份记录:照旧续写
	if slot, why := wirePickBranch([]*wireConv{legacyB, nil, nil, nil}, nil, p); slot != 0 || why != "fits" {
		t.Fatalf("单记录的旧记录应照旧续写: slot=%d why=%s", slot, why)
	}
}

func toolRec(fps []string, ids, names []string, inputs []string, updated time.Time) *wireConv {
	raw := make([]json.RawMessage, len(inputs))
	for i, s := range inputs {
		raw[i] = json.RawMessage(s)
	}
	return &wireConv{TurnFPs: fps, ToolsFP: "tfp", Cwd: "/w", LastStop: "tool_use", LastToolUseIDs: ids,
		LastToolUseNames: names, LastCallsFP: wireCallsFP(names, raw), Pending: []wirePending{{ToolUseID: ids[0]}}, Updated: updated}
}

// 只有工具调用、没有正文时的正面证据:id 原样回传最强;下游改写 id 时按 MCP 调用的名字 + 规范化参数对。
func TestWirePickBranchToolEvidence(t *testing.T) {
	t0 := time.Now()
	u0 := wireTurn{Kind: "user", FP: "u0", Text: "u0"}
	recs := []*wireConv{
		toolRec([]string{"u0"}, []string{"toolu_A"}, []string{"Bash"}, []string{`{"command":"ls","cwd":"/a"}`}, t0),
		toolRec([]string{"u0"}, []string{"toolu_B"}, []string{"Bash"}, []string{`{"command":"pwd"}`}, t0.Add(time.Second)),
		nil, nil,
	}
	res := func(id string) wireTurn {
		return wireTurn{Kind: "results", FP: "r-" + id, Results: []wireResult{{ID: id}}}
	}
	call := func(id, input string) wireTurn {
		return wireTurn{Kind: "assistant", FP: "a-" + id, ToolUses: []wireToolUse{{ID: id, Name: "Bash", Input: json.RawMessage(input)}}}
	}
	// id 原样回传:就是 A(即使 B 更新、结构上也接得上)
	if slot, why := wirePickBranch(recs, nil, branchReq(u0, call("toolu_A", `{}`), res("toolu_A"))); slot != 0 || why != "fits" {
		t.Fatalf("id 原样回传应选 A: slot=%d why=%s", slot, why)
	}
	// id 被下游改写,参数键顺序 / 空白也变了:按名字 + 规范化参数认出 A
	if slot, why := wirePickBranch(recs, nil, branchReq(u0, call("call_x", `{ "cwd": "/a", "command": "ls" }`), res("call_x"))); slot != 0 || why != "fits" {
		t.Fatalf("改写 id 后应按调用指纹认出 A: slot=%d why=%s", slot, why)
	}
	// id 被改写、参数也对不上任何一份:分不清,另开
	if slot, why := wirePickBranch(recs, nil, branchReq(u0, call("call_y", `{"command":"rm"}`), res("call_y"))); slot != 2 || why != "ambiguous_free" {
		t.Fatalf("调用对不上任何一份时应另开: slot=%d why=%s", slot, why)
	}
	// 内置调用(名字记空串)不进调用指纹:id 改写后没有证据,多份记录时另开
	bi := []*wireConv{
		toolRec([]string{"u0"}, []string{"toolu_A"}, []string{""}, []string{`{"x":1}`}, t0),
		branchRec([]string{"u9"}, "z", t0),
		nil, nil,
	}
	if bi[0].LastCallsFP != "" {
		t.Fatal("只有内置调用时不应有调用指纹")
	}
	if slot, why := wirePickBranch(bi, nil, branchReq(u0, call("call_z", `{"x":1}`), res("call_z"))); slot != 2 || why != "ambiguous_free" {
		t.Fatalf("内置调用 id 被改写、多份记录时应另开: slot=%d why=%s", slot, why)
	}
}

// 真实链路:两个同开头的会话都停在工具调用上(没有正文),客户端经改写 id 的下游回传结果,各自续写自己的分支。
func TestWireBranchToolOnlyRenamedIDsContinue(t *testing.T) {
	t.Setenv("AGY_WIRE_TEST_MCP_SUFFIXES", "deadbeef")
	fg := &fakeGen{results: []*genResult{
		{calls: []FunctionCall{{ID: "c1", Name: "mcp_c_deadbeef_Bash", Args: json.RawMessage(`{"command":"ls"}`)}}, signature: "S1"},
		{calls: []FunctionCall{{ID: "c2", Name: "mcp_c_deadbeef_Bash", Args: json.RawMessage(`{"command":"pwd"}`)}}, signature: "S2"},
		{text: "A done"},
		{text: "B done"},
	}}
	d := newWireTestDaemon(t, fg, nil)
	model := "gemini-4-argon-high"
	u0 := wireTurn{Kind: "user", FP: "u0", Text: "same"}
	rA := chat(t, d, withBuiltinOK(baseParams(model, u0)))
	rB := chat(t, d, withBuiltinOK(baseParams(model, u0)))
	tA, tB := rA["toolCalls"].([]wireToolCallOut), rB["toolCalls"].([]wireToolCallOut)
	if len(tA) != 1 || len(tB) != 1 {
		t.Fatalf("两个会话都应交出一个调用: %v %v", rA, rB)
	}
	turn := func(tc wireToolCallOut, id string) []wireTurn {
		return []wireTurn{u0,
			{Kind: "assistant", FP: "a-" + id, ToolUses: []wireToolUse{{ID: id, Name: tc.Name, Input: tc.Input}}},
			{Kind: "results", FP: "r-" + id, Results: []wireResult{{ID: id, Content: []wireContentItem{{Type: "text", Text: "out " + id}}}}}}
	}
	// B 先回(改写成 call_b),再 A(call_a):都应续写,不重建
	r2 := chat(t, d, withBuiltinOK(baseParams(model, turn(tB[0], "call_b")...)))
	r3 := chat(t, d, withBuiltinOK(baseParams(model, turn(tA[0], "call_a")...)))
	if r2["mode"] != "continue" || r3["mode"] != "continue" {
		t.Fatalf("改写 id 的工具结果应各自续写: B=%v A=%v", r2["mode"], r3["mode"])
	}
	if len(fg.bodies) != 4 {
		t.Fatalf("应恰好 4 次生成: %d", len(fg.bodies))
	}
	// 生成顺序:A 首轮、B 首轮、B 续写、A 续写
	if cascadeOf(t, fg.bodies[1]) != cascadeOf(t, fg.bodies[2]) || cascadeOf(t, fg.bodies[0]) != cascadeOf(t, fg.bodies[3]) ||
		cascadeOf(t, fg.bodies[0]) == cascadeOf(t, fg.bodies[1]) {
		t.Fatal("各自续写必须沿用各自的 cascade(不能把 A 的结果接到 B 上)")
	}
}

// Kimi 第三轮中 1:读盘拿到的旧快照不能盖掉读盘期间别的请求保存进缓存的新版本。
func TestWireStoreAdoptLoadedKeepsNewerCache(t *testing.T) {
	w := newWireStore(t.TempDir())
	newer := &wireConv{Key: "k", Cascade: "v1"}
	w.mu.Lock()
	w.cache["k"] = newer
	w.mu.Unlock()
	if got := w.adoptLoaded("k", &wireConv{Key: "k", Cascade: "v0"}); got != newer {
		t.Fatalf("应返回缓存里的新版本: %v", got.Cascade)
	}
	if w.load("k") != newer {
		t.Fatal("缓存不能被旧快照覆盖")
	}
	fresh := &wireConv{Key: "k2", Cascade: "x"}
	if w.adoptLoaded("k2", fresh) != fresh || w.load("k2") != fresh {
		t.Fatal("缓存里没有时应采用读盘结果")
	}
}

// Kimi 第四轮高 1:非决定性证据必须覆盖整步输出、且只属于一份记录。
func TestWirePickBranchWeakEvidenceMustCoverAndBeUnique(t *testing.T) {
	t0 := time.Now()
	u0 := wireTurn{Kind: "user", FP: "u0", Text: "u0"}
	withText := func(r *wireConv, text string) *wireConv { r.LastTextFP = wireTextFP(text); return r }
	res := func(id string) wireTurn { return wireTurn{Kind: "results", FP: "r-" + id, Results: []wireResult{{ID: id}}} }
	builtin := func(id, input, text string) wireTurn {
		return wireTurn{Kind: "assistant", FP: "a-" + id, Text: text, ToolUses: []wireToolUse{{ID: id, Name: "Bash", Input: json.RawMessage(input)}}}
	}

	// 1. 正文相同、各发一个内置调用(参数不同),id 被改写:正文不能替没核对的内置调用担保 → 分不清
	recs := []*wireConv{
		withText(toolRec([]string{"u0"}, []string{"toolu_A"}, []string{""}, []string{`{"command":"ls"}`}, t0), "我来检查一下"),
		withText(toolRec([]string{"u0"}, []string{"toolu_B"}, []string{""}, []string{`{"command":"pwd"}`}, t0.Add(time.Second)), "我来检查一下"),
		nil, nil,
	}
	if slot, why := wirePickBranch(recs, nil, branchReq(u0, builtin("call_a", `{"command":"ls"}`, "我来检查一下"), res("call_a"))); slot != 2 || why != "ambiguous_free" {
		t.Fatalf("正文相同 + 内置调用无法核对时不能续写: slot=%d why=%s", slot, why)
	}
	// 只剩 A 一份结构上能接(B 换成别的开头),但键下还有别的记录:同样不续写
	recs[1] = branchRec([]string{"zz"}, "x", t0)
	if slot, why := wirePickBranch(recs, nil, branchReq(u0, builtin("call_a", `{"command":"ls"}`, "我来检查一下"), res("call_a"))); slot != 2 || why != "ambiguous_free" {
		t.Fatalf("唯一能接但证据没覆盖内置调用时不续写: slot=%d why=%s", slot, why)
	}

	// 2. MCP + 内置混合,MCP 指纹对上但内置调用 id 被改写:同样算没覆盖
	mixed := []*wireConv{
		toolRec([]string{"u0"}, []string{"toolu_A1", "toolu_A2"}, []string{"Read", ""}, []string{`{"p":"a"}`, `{"command":"ls"}`}, t0),
		branchRec([]string{"zz"}, "x", t0),
		nil, nil,
	}
	twoCalls := wireTurn{Kind: "assistant", FP: "a2", ToolUses: []wireToolUse{
		{ID: "call_1", Name: "Read", Input: json.RawMessage(`{"p":"a"}`)}, {ID: "call_2", Name: "Bash", Input: json.RawMessage(`{"command":"rm"}`)}}}
	if slot, why := wirePickBranch(mixed, nil, branchReq(u0, twoCalls, wireTurn{Kind: "results", FP: "r2", Results: []wireResult{{ID: "call_1"}, {ID: "call_2"}}})); slot != 2 || why != "ambiguous_free" {
		t.Fatalf("MCP 对上不能替内置调用担保: slot=%d why=%s", slot, why)
	}

	// 3. 两份纯文字记录正文相同(都是弱证据):分不清,不按最近更新猜
	same := []*wireConv{branchRec([]string{"u0"}, "OK", t0), branchRec([]string{"u0"}, "OK", t0.Add(time.Second)), nil, nil}
	if slot, why := wirePickBranch(same, nil, branchReq(u0, wireTurn{Kind: "assistant", FP: "a", Text: "OK"}, wireTurn{Kind: "user", FP: "u1", Text: "go"})); slot != 2 || why != "ambiguous_free" {
		t.Fatalf("两份弱证据同分时应另开: slot=%d why=%s", slot, why)
	}
	// 同样两份,但客户端带回了思考签名:签名是决定性的,选中签名对上的那份(即使它更旧)
	same[0].LastSigFP, same[1].LastSigFP = wireTextFP("SIG-A"), wireTextFP("SIG-B")
	if slot, why := wirePickBranch(same, nil, branchReq(u0, wireTurn{Kind: "assistant", FP: "a", Text: "OK", Signature: "SIG-A"}, wireTurn{Kind: "user", FP: "u1", Text: "go"})); slot != 0 || why != "fits" {
		t.Fatalf("签名原样带回应决定性选中: slot=%d why=%s", slot, why)
	}
	// 签名对不上任何一份:分不清
	if slot, why := wirePickBranch(same, nil, branchReq(u0, wireTurn{Kind: "assistant", FP: "a", Text: "OK", Signature: "SIG-X"}, wireTurn{Kind: "user", FP: "u1", Text: "go"})); slot != 2 || why != "ambiguous_free" {
		t.Fatalf("签名对不上时应另开: slot=%d why=%s", slot, why)
	}

	// 4. 内置调用 id 被改写,但签名包里带回了我方调用 id(CallMeta 的键):决定性
	recs[1] = withText(toolRec([]string{"u0"}, []string{"toolu_B"}, []string{""}, []string{`{"command":"pwd"}`}, t0.Add(time.Second)), "我来检查一下")
	bt := builtin("call_a", `{"command":"ls"}`, "我来检查一下")
	bt.CallMeta = map[string]wireCallMeta{"toolu_A": {GemID: "g1"}}
	if slot, why := wirePickBranch(recs, nil, branchReq(u0, bt, res("call_a"))); slot != 0 || why != "fits" {
		t.Fatalf("签名包带回我方调用 id 时应决定性选中 A: slot=%d why=%s", slot, why)
	}
}

// 真实链路:模型每步都有思考签名,客户端(经网关)原样带回 → 两个同开头、同正文的会话各自续写。
func TestWireBranchSameTextSignatureRoundTrip(t *testing.T) {
	fg := &fakeGen{results: []*genResult{{text: "OK", signature: "SA"}, {text: "OK", signature: "SB"}, {text: "A2"}, {text: "B2"}}}
	d := newWireTestDaemon(t, fg, nil)
	model := "gemini-3.8-flash-high"
	u0 := wireTurn{Kind: "user", FP: "u0", Text: "same"}
	rA := chat(t, d, baseParams(model, u0))
	rB := chat(t, d, baseParams(model, u0))
	next := func(r map[string]any, fp string) []wireTurn {
		return []wireTurn{u0, {Kind: "assistant", FP: "a-" + fp, Text: "OK", Signature: r["signature"].(string)}, {Kind: "user", FP: "u-" + fp, Text: fp}}
	}
	r2 := chat(t, d, baseParams(model, next(rB, "b")...))
	r3 := chat(t, d, baseParams(model, next(rA, "a")...))
	if r2["mode"] != "continue" || r3["mode"] != "continue" {
		t.Fatalf("签名带回时同正文的两个会话都应续写: B=%v A=%v", r2["mode"], r3["mode"])
	}
	if cascadeOf(t, fg.bodies[1]) != cascadeOf(t, fg.bodies[2]) || cascadeOf(t, fg.bodies[0]) != cascadeOf(t, fg.bodies[3]) {
		t.Fatal("各自续写必须沿用各自的 cascade")
	}
}

// Kimi 第五轮中 1:两份记录都有决定性证据(比如上游给了相同签名)时不猜。
func TestWirePickBranchTwoDecisiveIsAmbiguous(t *testing.T) {
	t0 := time.Now()
	u0 := wireTurn{Kind: "user", FP: "u0", Text: "u0"}
	recs := []*wireConv{branchRec([]string{"u0"}, "OK", t0), branchRec([]string{"u0"}, "OK", t0.Add(time.Second)), nil, nil}
	recs[0].LastSigFP, recs[1].LastSigFP = wireTextFP("SAME"), wireTextFP("SAME")
	if slot, why := wirePickBranch(recs, nil, branchReq(u0, wireTurn{Kind: "assistant", FP: "a", Text: "OK", Signature: "SAME"}, wireTurn{Kind: "user", FP: "u1", Text: "go"})); slot != 2 || why != "ambiguous_free" {
		t.Fatalf("两份决定性证据时应另开: slot=%d why=%s", slot, why)
	}
}

// Kimi 第五轮高 1:四份都占满、分不清时挤掉最旧的那份 —— 即使它结构上接得上,也必须重建(新 cascade),
// 不能在它上面续写。
func TestWireBranchAmbiguousEvictNeverResumes(t *testing.T) {
	fg := &fakeGen{results: []*genResult{{text: "r0"}, {text: "r1"}, {text: "r2"}, {text: "r3"}, {text: "fresh"}}}
	d := newWireTestDaemon(t, fg, nil)
	model := "gemini-3.8-flash-high"
	u0 := wireTurn{Kind: "user", FP: "u0", Text: "same"}
	for i := 0; i < wireMaxBranches; i++ {
		chat(t, d, baseParams(model, u0))
		time.Sleep(2 * time.Millisecond) // 第 0 份最旧
	}
	old := make([]string, wireMaxBranches)
	for i := range old {
		r := d.wire.load(wireBranchKey("agy-conv:test", i))
		if r == nil {
			t.Fatalf("第 %d 份应已落盘", i)
		}
		old[i] = r.Cascade
	}
	// 四份结构上都接得上,但正文都对不上 → ambiguous_evict_oldest(第 0 份)
	r := chat(t, d, baseParams(model, u0, wireTurn{Kind: "assistant", FP: "ax", Text: "someone else"}, wireTurn{Kind: "user", FP: "u1", Text: "next"}))
	if r["mode"] != "rebuild" {
		t.Fatalf("分不清时挤掉的记录必须重建: %v", r["mode"])
	}
	got := cascadeOf(t, fg.bodies[4])
	for i, c := range old {
		if got == c {
			t.Fatalf("重建必须用新 cascade,却沿用了第 %d 份的", i)
		}
	}
	if v := view(t, fg.bodies[4]); len(v.Request.Contents) != 3 {
		t.Fatalf("重建应带本次请求的完整历史(3 条), got %d", len(v.Request.Contents))
	}
	if rec := d.wire.load(wireBranchKey("agy-conv:test", 0)); rec == nil || rec.Cascade != got || len(rec.TurnFPs) != 3 {
		t.Fatal("第 0 份应被这次重建的记录取代")
	}
}

// Kimi 第六轮中 1:一轮里拼了不同输出的签名包(网关标 evidenceConflict)时,签名不能当决定性证据;
// 单记录兼容也不续写。
func TestWirePickBranchEvidenceConflict(t *testing.T) {
	t0 := time.Now()
	u0 := wireTurn{Kind: "user", FP: "u0", Text: "u0"}
	recs := []*wireConv{branchRec([]string{"u0"}, "A", t0), branchRec([]string{"u0"}, "B", t0.Add(time.Second)), nil, nil}
	recs[0].LastSigFP, recs[1].LastSigFP = wireTextFP("SIG-A"), wireTextFP("SIG-B")
	mixed := wireTurn{Kind: "assistant", FP: "am", Text: "A", Signature: "SIG-B", EvidenceConflict: true}
	next := wireTurn{Kind: "user", FP: "u1", Text: "go"}
	if slot, why := wirePickBranch(recs, nil, branchReq(u0, mixed, next)); slot != 2 || why != "ambiguous_free" {
		t.Fatalf("拼接的签名包不能选中 B: slot=%d why=%s", slot, why)
	}
	if slot, why := wirePickBranch([]*wireConv{recs[1], nil, nil, nil}, nil, branchReq(u0, mixed, next)); slot != 1 || why != "ambiguous_free" {
		t.Fatalf("单记录遇到证据冲突也应另开重建: slot=%d why=%s", slot, why)
	}
	// 没有冲突标记时同样的签名照常是决定性证据
	clean := mixed
	clean.EvidenceConflict = false
	if slot, why := wirePickBranch(recs, nil, branchReq(u0, clean, next)); slot != 1 || why != "fits" {
		t.Fatalf("无冲突时签名应决定性选中 B: slot=%d why=%s", slot, why)
	}
}
