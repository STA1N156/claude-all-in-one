package agent

import (
	"context"
	"encoding/json"
	"strings"
	"testing"
	"time"
)

// 同一段对话上一轮卡在上游时,排队的请求被取消要立刻退出,而不是等到锁再去打上游。
func TestWireAcquireCancelWhileQueued(t *testing.T) {
	w := newWireStore(t.TempDir())
	release, err := w.acquire(context.Background(), "conv")
	if err != nil {
		t.Fatal(err)
	}
	ctx, cancel := context.WithCancel(context.Background())
	done := make(chan error, 1)
	go func() {
		_, err := w.acquire(ctx, "conv")
		done <- err
	}()
	select {
	case <-done:
		t.Fatal("锁被占用时不应拿到锁")
	case <-time.After(50 * time.Millisecond):
	}
	cancel()
	select {
	case err := <-done:
		if err == nil {
			t.Fatal("取消后应返回错误")
		}
	case <-time.After(time.Second):
		t.Fatal("取消后排队请求没有退出")
	}
	release()
	// 锁释放后别的请求照常能拿到。
	r2, err := w.acquire(context.Background(), "conv")
	if err != nil {
		t.Fatal(err)
	}
	r2()
}

// 不同对话互不阻塞。
func TestWireAcquireIndependentKeys(t *testing.T) {
	w := newWireStore(t.TempDir())
	r1, _ := w.acquire(context.Background(), "a")
	defer r1()
	ctx, cancel := context.WithTimeout(context.Background(), 200*time.Millisecond)
	defer cancel()
	r2, err := w.acquire(ctx, "b")
	if err != nil {
		t.Fatalf("不同对话不应互相等待: %v", err)
	}
	r2()
}

// 取消比 _wire/chat 的登记先到(RPC 并发分派)时,登记那一刻就生效。
func TestWireEarlyCancel(t *testing.T) {
	w := newWireStore(t.TempDir())
	w.cancel("route-1")
	ctx, cancel := context.WithCancel(context.Background())
	defer cancel()
	w.setCancel("route-1", cancel)
	if ctx.Err() == nil {
		t.Fatal("抢先到达的取消没有生效")
	}
	// 只生效一次:同名路由再登记不会被误杀。
	ctx2, cancel2 := context.WithCancel(context.Background())
	defer cancel2()
	w.setCancel("route-1", cancel2)
	if ctx2.Err() != nil {
		t.Fatal("抢先取消的记录应在用掉后清除")
	}
}

// 正常登记后的取消照旧生效,且不留下抢先记录。
func TestWireCancelRegistered(t *testing.T) {
	w := newWireStore(t.TempDir())
	ctx, cancel := context.WithCancel(context.Background())
	defer cancel()
	w.setCancel("r", cancel)
	w.cancel("r")
	if ctx.Err() == nil {
		t.Fatal("已登记的取消没有生效")
	}
	if len(w.early) != 0 {
		t.Fatal("已登记的取消不应留下抢先记录")
	}
}

// 同一段对话的上一轮占着锁(卡在上游)时,新请求排队超过 wireQueueWait 就另开通道,
// 按结构化接手发完整历史,结果照常落盘;卡住的那一轮后完成时不能覆盖更新的结果。
func TestWireQueueBusyDetaches(t *testing.T) {
	old := wireQueueWait
	wireQueueWait = 50 * time.Millisecond
	defer func() { wireQueueWait = old }()

	fg := &fakeGen{results: []*genResult{{text: "hello", signature: "SIG1"}, {text: "detached"}}}
	d := newWireTestDaemon(t, fg, nil)
	u1 := wireTurn{Kind: "user", FP: "u1", Text: "hi"}
	if r := chat(t, d, baseParams("gemini-3.8-flash-high", u1)); r["mode"] != "new" {
		t.Fatalf("首轮应为 new: %v", r["mode"])
	}

	// 模拟卡住的上一轮:先编号、占住锁。
	stuckSeq := d.wire.begin("agy-conv:test")
	release, err := d.wire.acquire(context.Background(), "agy-conv:test")
	if err != nil {
		t.Fatal(err)
	}
	stuck := d.wire.load("agy-conv:test").clone()

	a1 := wireTurn{Kind: "assistant", FP: "a1", Text: "hello"}
	u2 := wireTurn{Kind: "user", FP: "u2", Text: "next"}
	start := time.Now()
	r := chat(t, d, baseParams("gemini-3.8-flash-high", u1, a1, u2))
	if r["mode"] != "detached" {
		t.Fatalf("锁被占时应另开通道: %v", r["mode"])
	}
	if time.Since(start) > 2*time.Second {
		t.Fatal("另开通道不应长时间排队")
	}
	v0, v1 := view(t, fg.bodies[0]), view(t, fg.bodies[1])
	if strings.Split(v0.RequestID, "/")[1] == strings.Split(v1.RequestID, "/")[1] {
		t.Fatal("另开通道必须是新 cascade")
	}
	if len(v1.Request.Contents) != 3 {
		t.Fatalf("另开通道应带完整历史 user/model/user, got %d", len(v1.Request.Contents))
	}
	saved := d.wire.load("agy-conv:test")
	if len(saved.TurnFPs) != 3 {
		t.Fatalf("另开通道的结果应落盘, TurnFPs=%d", len(saved.TurnFPs))
	}

	// 卡住的上一轮后完成:不能覆盖。
	if d.wire.saveIfNewest(stuck, stuckSeq) {
		t.Fatal("早到后完的旧结果不应覆盖更新的落盘")
	}
	release()
	if got := d.wire.load("agy-conv:test"); len(got.TurnFPs) != 3 {
		t.Fatal("旧结果覆盖了新结果")
	}
}

// 排队期间客户端取消:直接退出,不打上游。
func TestWireQueueCancelledWhileWaiting(t *testing.T) {
	fg := &fakeGen{}
	d := newWireTestDaemon(t, fg, nil)
	release, _ := d.wire.acquire(context.Background(), "agy-conv:test")
	defer release()
	p := baseParams("gemini-3.8-flash-high", wireTurn{Kind: "user", FP: "u1", Text: "hi"})
	p.RouteID = "r-cancel"
	raw, _ := json.Marshal(p)
	go func() {
		time.Sleep(50 * time.Millisecond)
		d.wire.cancel("r-cancel")
	}()
	_, err := d.wireChat(raw)
	if err == nil {
		t.Fatal("取消后应返回错误")
	}
	if len(fg.bodies) != 0 {
		t.Fatal("排队中被取消不应打上游")
	}
}
