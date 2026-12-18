package agent

import (
	"context"
	"encoding/json"
	"io"
	"net"
	"os"
	"path/filepath"
	"strings"
	"sync"
	"testing"
	"time"
)

// ctrlRecorder 记下控制面发出的每个请求(只记端点短名),按端点回假数据。
type ctrlRecorder struct {
	mu      sync.Mutex
	calls   []string
	catalog []byte
}

func endpointName(url string) string {
	switch {
	case strings.Contains(url, "oauth2/v2/userinfo"):
		return "userinfo"
	case strings.Contains(url, "googleusercontent.com"):
		return "avatar"
	case strings.Contains(url, "v1alpha:fetchConfig"):
		return "fetchConfig"
	}
	if i := strings.LastIndex(url, ":"); i >= 0 {
		return url[i+1:]
	}
	return url
}

func (r *ctrlRecorder) call(method, url string, body []byte) ([]byte, int, error) {
	name := endpointName(url)
	r.mu.Lock()
	r.calls = append(r.calls, name)
	r.mu.Unlock()
	switch name {
	case "userinfo":
		return []byte(`{"picture":"https://lh3.googleusercontent.com/a/test"}`), 200, nil
	case "loadCodeAssist":
		return []byte(`{"paidTier":{"id":"g1-ultra-tier","name":"Google AI Ultra"}}`), 200, nil
	case "retrieveUserQuotaSummary":
		return []byte(`{"buckets":[]}`), 200, nil
	case "fetchAvailableModels":
		return r.catalog, 200, nil
	}
	return []byte(`{}`), 200, nil
}

func (r *ctrlRecorder) snapshot() []string {
	r.mu.Lock()
	defer r.mu.Unlock()
	return append([]string(nil), r.calls...)
}

func (r *ctrlRecorder) count(name string) int {
	n := 0
	for _, c := range r.snapshot() {
		if c == name {
			n++
		}
	}
	return n
}

func newCtrlTestDaemon(t *testing.T, ctx context.Context) (*Daemon, *ctrlRecorder) {
	t.Helper()
	cat, err := os.ReadFile("testdata/catalog_1527_ultra_20261209.json")
	if err != nil {
		t.Fatal(err)
	}
	rec := &ctrlRecorder{catalog: cat}
	t.Setenv("HOME", t.TempDir())
	d := NewDaemon(ctx, io.Discard)
	d.testCtrl = rec.call
	d.pace = func(paceStep) time.Duration { return 0 }
	return d, rec
}

// indexOf 第一次出现的位置(没有为 -1)。
func indexOf(calls []string, name string) int {
	for i, c := range calls {
		if c == name {
			return i
		}
	}
	return -1
}

func waitFor(t *testing.T, what string, cond func() bool) {
	t.Helper()
	deadline := time.Now().Add(3 * time.Second)
	for time.Now().Before(deadline) {
		if cond() {
			return
		}
		time.Sleep(5 * time.Millisecond)
	}
	t.Fatalf("等不到:%s", what)
}

// 1.5.27:进程起来后、initialize 之前一个请求都不发(冷启动静置 180s 零请求)。
func TestControlPlaneWaitsForInitialize(t *testing.T) {
	ctx, cancel := context.WithCancel(context.Background())
	defer cancel()
	d, rec := newCtrlTestDaemon(t, ctx)
	if err := d.Run(strings.NewReader("")); err != nil && err != io.EOF {
		t.Fatalf("Run: %v", err)
	}
	time.Sleep(50 * time.Millisecond)
	if calls := rec.snapshot(); len(calls) != 0 {
		t.Fatalf("没收到 initialize 就发了控制面请求: %v", calls)
	}
}

// 1.6.0 启动:userinfo → loadCodeAssist → 目录一条链;额度 / 管理 / 实验 / 用户信息在目录之后重叠发;
// 头像独立协程;全部回来后 fetchConfig 发 1 份;其余每个只发 1 次;重复 initialize 不会再起一遍。
func TestControlPlaneStartup160(t *testing.T) {
	old := fetchConfigEvery
	fetchConfigEvery = time.Hour // 本测试只看启动序列
	defer func() { fetchConfigEvery = old }()
	ctx, cancel := context.WithCancel(context.Background())
	defer cancel()
	d, rec := newCtrlTestDaemon(t, ctx)

	init := `{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":1}}` + "\n"
	if err := d.Run(strings.NewReader(init + strings.Replace(init, `"id":1`, `"id":2`, 1))); err != nil && err != io.EOF {
		t.Fatalf("Run: %v", err)
	}
	once := []string{"userinfo", "loadCodeAssist", "retrieveUserQuotaSummary", "avatar", "listExperiments",
		"fetchAdminControls", "fetchUserInfo", "fetchAvailableModels"}
	waitFor(t, "启动序列发完", func() bool { return len(rec.snapshot()) >= len(once)+1 })
	time.Sleep(50 * time.Millisecond)
	got := rec.snapshot()
	if len(got) != len(once)+1 {
		t.Fatalf("启动请求数不对(重复 initialize 不该再起一遍): %v", got)
	}
	for _, name := range once {
		if n := rec.count(name); n != 1 {
			t.Fatalf("%s 发了 %d 次: %v", name, n, got)
		}
	}
	if n := rec.count("fetchConfig"); n != 1 {
		t.Fatalf("1.6.0 启动 fetchConfig 应发 1 份,得到 %d: %v", n, got)
	}
	chain := []string{"userinfo", "loadCodeAssist", "fetchAvailableModels"}
	for i := 1; i < len(chain); i++ {
		if indexOf(got, chain[i-1]) > indexOf(got, chain[i]) {
			t.Fatalf("%s 应在 %s 之后: %v", chain[i], chain[i-1], got)
		}
	}
	if indexOf(got, "avatar") < indexOf(got, "userinfo") {
		t.Fatalf("头像要等 userinfo 拿到地址: %v", got)
	}
	firstCfg := indexOf(got, "fetchConfig")
	for _, name := range []string{"retrieveUserQuotaSummary", "fetchAdminControls", "listExperiments", "fetchUserInfo"} {
		if indexOf(got, name) < indexOf(got, "fetchAvailableModels") {
			t.Fatalf("%s 应在目录发出之后: %v", name, got)
		}
		if indexOf(got, name) > firstCfg {
			t.Fatalf("启动 fetchConfig 要等 %s 回来: %v", name, got)
		}
	}
	if _, err := d.Catalog(ctx); err != nil {
		t.Fatalf("启动后目录没就绪: %v", err)
	}
}

// session/new、对话要等启动那份 fetchConfig 发出后才放行(官方第一个对话请求总在它之后)。
func TestReadyOnlyAfterStartupFetchConfig(t *testing.T) {
	old := fetchConfigEvery
	fetchConfigEvery = time.Hour
	defer func() { fetchConfigEvery = old }()
	ctx, cancel := context.WithCancel(context.Background())
	defer cancel()
	d, rec := newCtrlTestDaemon(t, ctx)
	d.pace = func(step paceStep) time.Duration {
		if step == paceReady {
			return 20 * time.Millisecond
		}
		return 0
	}
	d.startControlPlane(ctx)
	select {
	case <-d.ctrl.ready:
	case <-time.After(3 * time.Second):
		t.Fatal("目录一直没放行")
	}
	if rec.count("fetchConfig") != 1 {
		t.Fatalf("放行时启动的 fetchConfig 没发完: %v", rec.snapshot())
	}
}

// 之后每拍只发 fetchConfig;listExperiments / 额度 / 头像 / 目录都不随 60s 周期再发(第 6 拍之前)。
func TestControlPlanePeriodicIsFetchConfigOnly(t *testing.T) {
	old := fetchConfigEvery
	fetchConfigEvery = 100 * time.Millisecond // 第 3 拍 0.3s 停表,第 6 拍在 0.6s:留 0.3s 余量
	defer func() { fetchConfigEvery = old }()
	ctx, cancel := context.WithCancel(context.Background())
	defer cancel()
	d, rec := newCtrlTestDaemon(t, ctx)
	d.startControlPlane(ctx)
	waitFor(t, "头像协程跑完", func() bool { return rec.count("avatar") >= 1 })
	waitFor(t, "至少 3 拍周期 fetchConfig", func() bool { return rec.count("fetchConfig") >= 4 }) // 启动 1 份 + 3 拍
	// 在第 6 拍(目录刷新)之前停下
	cancel()
	for _, name := range []string{"listExperiments", "retrieveUserQuotaSummary", "fetchAvailableModels", "loadCodeAssist",
		"userinfo", "avatar", "fetchUserInfo", "fetchAdminControls"} {
		if n := rec.count(name); n != 1 {
			t.Errorf("%s 发了 %d 次,1.5.27 只在启动发 1 次", name, n)
		}
	}
}

// 目录刷新锁在 fetchConfig 节拍上:每第 6 拍 fetchConfig 之后紧跟一对 loadCodeAssist + fetchAvailableModels。
func TestCatalogRefreshLockedToSixthTick(t *testing.T) {
	old := fetchConfigEvery
	fetchConfigEvery = 100 * time.Millisecond // 拍号按墙钟算、容差半拍:间隔太小,测试机一抖拍号就错
	defer func() { fetchConfigEvery = old }()
	ctx, cancel := context.WithCancel(context.Background())
	defer cancel()
	d, rec := newCtrlTestDaemon(t, ctx)
	d.startControlPlane(ctx)
	waitFor(t, "2 轮目录刷新", func() bool { return rec.count("fetchAvailableModels") >= 3 })
	cancel()
	got := rec.snapshot()
	start := indexOf(got, "fetchConfig") + 1 // 启动那一份之后才是节拍
	ticks := 0
	for i := start; i < len(got); i++ {
		switch got[i] {
		case "fetchConfig":
			ticks++
		case "avatar": // 头像在独立协程里拉,可能落在启动 fetchConfig 之后
		case "loadCodeAssist", "fetchAvailableModels":
			if ticks == 0 || ticks%catalogEveryTicks != 0 {
				t.Fatalf("第 %d 拍后出现了目录刷新(应只在 6 的倍数拍后): %v", ticks, got[start:])
			}
			if got[i-1] != "fetchConfig" && got[i-2] != "fetchConfig" {
				t.Fatalf("目录刷新没紧跟 fetchConfig: %v", got[start:])
			}
		default:
			t.Fatalf("周期里出现了 %s: %v", got[i], got[start:])
		}
	}
}

// 目录刷新那一对的先后是随机的(官方两种顺序都出现过)。
func TestCatalogPairOrderVaries(t *testing.T) {
	ctx, cancel := context.WithCancel(context.Background())
	defer cancel()
	d, rec := newCtrlTestDaemon(t, ctx)
	seen := map[string]bool{}
	for i := 0; i < 40; i++ {
		before := len(rec.snapshot())
		d.refreshCatalogPair(ctx)
		pair := rec.snapshot()[before:]
		if len(pair) != 2 {
			t.Fatalf("一次刷新应发 2 个请求: %v", pair)
		}
		seen[pair[0]] = true
	}
	if !seen["loadCodeAssist"] || !seen["fetchAvailableModels"] {
		t.Fatalf("40 次刷新先后顺序没变过: %v", seen)
	}
	cat, err := d.Catalog(ctx)
	if err != nil || cat.PaidTier["id"] != "g1-ultra-tier" {
		t.Fatalf("目录先刷时档位也要补上: %v %v", cat, err)
	}
}

// 启动时目录拿不到:不放行(等目录的调用按自己的时限报错,不会永远卡住),下一拍就补刷,成功即放行
// (不必等满 6 拍)。
func TestStartupCatalogFailureReleasesOnLaterRefresh(t *testing.T) {
	old := fetchConfigEvery
	fetchConfigEvery = 200 * time.Millisecond
	defer func() { fetchConfigEvery = old }()
	ctx, cancel := context.WithCancel(context.Background())
	defer cancel()
	d, rec := newCtrlTestDaemon(t, ctx)
	var mu sync.Mutex
	failCatalog := true
	inner := rec.call
	d.testCtrl = func(method, url string, body []byte) ([]byte, int, error) {
		mu.Lock()
		fail := failCatalog && endpointName(url) == "fetchAvailableModels"
		mu.Unlock()
		if fail {
			rec.mu.Lock()
			rec.calls = append(rec.calls, "fetchAvailableModels")
			rec.mu.Unlock()
			return []byte(`{}`), 503, nil
		}
		return inner(method, url, body)
	}
	d.startControlPlane(ctx)
	waitFor(t, "启动序列发完", func() bool { return rec.count("fetchConfig") >= 1 })
	qctx, qcancel := context.WithTimeout(ctx, 50*time.Millisecond)
	_, err := d.wireQuota(qctx)
	qcancel()
	if err == nil {
		t.Fatal("目录没就绪时 `_wire/quota` 应按时限报错")
	}
	mu.Lock()
	failCatalog = false
	mu.Unlock()
	began := time.Now()
	select {
	case <-d.ctrl.ready:
	case <-time.After(3 * time.Second):
		t.Fatal("之后的目录刷新成功了也没放行")
	}
	if waited := time.Since(began); waited >= time.Duration(catalogEveryTicks)*fetchConfigEvery {
		t.Fatalf("等了 %v 才放行,应在下一拍就补刷", waited)
	}
}

// 第几拍按墙钟四舍五入:几百毫秒的调度抖动不会把拍号算错,丢拍也不会让之后整体错开。
func TestBeatIndexByWallClock(t *testing.T) {
	every := 60 * time.Second
	for _, c := range []struct {
		elapsed time.Duration
		want    int
	}{
		{60 * time.Second, 1}, {59700 * time.Millisecond, 1}, {60300 * time.Millisecond, 1},
		{360 * time.Second, 6}, {361100 * time.Millisecond, 6}, {420 * time.Second, 7},
	} {
		if got := beatIndex(c.elapsed, every); got != c.want {
			t.Errorf("beatIndex(%v) = %d, want %d", c.elapsed, got, c.want)
		}
	}
}

// 「请求已写出」信号:没挂信号的 ctx 不受影响;挂了的在 markSent 后关闭,重复标记不 panic。
func TestSentSignal(t *testing.T) {
	markSent(context.Background())
	ctx, sent := withSentSignal(context.Background())
	select {
	case <-sent:
		t.Fatal("还没写出就关了")
	default:
	}
	markSent(ctx)
	markSent(ctx)
	select {
	case <-sent:
	case <-time.After(time.Second):
		t.Fatal("写出后信号没关")
	}
}

// `_wire/quota` 只读启动快照:快照再旧也不重查上游,并带回获取时刻。
func TestWireQuotaNeverHitsUpstream(t *testing.T) {
	old := fetchConfigEvery
	fetchConfigEvery = time.Hour
	defer func() { fetchConfigEvery = old }()
	ctx, cancel := context.WithCancel(context.Background())
	defer cancel()
	d, rec := newCtrlTestDaemon(t, ctx)
	d.startControlPlane(ctx)
	waitFor(t, "启动序列发完", func() bool { return rec.count("fetchConfig") >= 1 })

	d.ctrl.mu.Lock()
	d.ctrl.quotaAt = time.Now().Add(-6 * time.Hour) // 再旧也不重查
	at := d.ctrl.quotaAt
	d.ctrl.mu.Unlock()
	for i := 0; i < 5; i++ {
		res, err := d.wireQuota(ctx)
		if err != nil {
			t.Fatalf("wireQuota: %v", err)
		}
		b, _ := json.Marshal(res)
		var out struct {
			LCA       json.RawMessage `json:"loadCodeAssist"`
			Summary   json.RawMessage `json:"summary"`
			FetchedAt int64           `json:"fetchedAtUnixMs"`
		}
		if err := json.Unmarshal(b, &out); err != nil {
			t.Fatal(err)
		}
		if len(out.LCA) == 0 || len(out.Summary) == 0 || out.FetchedAt != at.UnixMilli() {
			t.Fatalf("返回不对: %s", b)
		}
	}
	if n := rec.count("retrieveUserQuotaSummary"); n != 1 {
		t.Fatalf("额度查询发了 %d 次,只应在启动发 1 次", n)
	}
}

// 启动时额度查询失败:`_wire/quota` 报错,也不补查。
func TestWireQuotaStartupFailureNoRetry(t *testing.T) {
	old := fetchConfigEvery
	fetchConfigEvery = time.Hour
	defer func() { fetchConfigEvery = old }()
	ctx, cancel := context.WithCancel(context.Background())
	defer cancel()
	d, rec := newCtrlTestDaemon(t, ctx)
	inner := rec.call
	d.testCtrl = func(method, url string, body []byte) ([]byte, int, error) {
		if endpointName(url) == "retrieveUserQuotaSummary" {
			rec.mu.Lock()
			rec.calls = append(rec.calls, "retrieveUserQuotaSummary")
			rec.mu.Unlock()
			return []byte(`{}`), 503, nil
		}
		return inner(method, url, body)
	}
	d.startControlPlane(ctx)
	waitFor(t, "启动序列发完", func() bool { return rec.count("fetchConfig") >= 1 })
	for i := 0; i < 3; i++ {
		if _, err := d.wireQuota(ctx); err == nil {
			t.Fatal("启动额度查询失败时 `_wire/quota` 应报错")
		}
	}
	if n := rec.count("retrieveUserQuotaSummary"); n != 1 {
		t.Fatalf("额度查询发了 %d 次,失败后也不该补查", n)
	}
}

// 请求没能写出(没有令牌 / 代理连不上)时,「已写出」信号也要在请求结束时放行,
// 不能让启动序列每一步都白等满 sentWaitMax(审查 12-10:代理黑洞时 session/new 会被拖 2 分钟)。
func TestSentSignalReleasedWhenRequestFails(t *testing.T) {
	ctx, cancel := context.WithCancel(context.Background())
	defer cancel()
	home := t.TempDir()
	t.Setenv("HOME", home)
	d := NewDaemon(ctx, io.Discard)

	check := func(what string) {
		t.Helper()
		sctx, sent := withSentSignal(ctx)
		start := time.Now()
		if _, _, err := d.controlCall(sctx, "GET", fetchConfigURL, nil, true); err == nil {
			t.Fatalf("%s:请求应失败", what)
		}
		waitSent(ctx, sent)
		if el := time.Since(start); el > time.Second {
			t.Fatalf("%s:失败的请求过了 %v 才放行(应在请求结束时立刻放行)", what, el)
		}
	}
	check("没有令牌")

	// 有令牌、代理端口没人听:拨号失败,WroteRequest 永远不触发。
	ln, err := net.Listen("tcp", "127.0.0.1:0")
	if err != nil {
		t.Fatal(err)
	}
	dead := ln.Addr().String()
	ln.Close()
	tokDir := filepath.Join(home, ".gemini", "antigravity-cli")
	if err := os.MkdirAll(tokDir, 0o700); err != nil {
		t.Fatal(err)
	}
	tok := `{"token":{"access_token":"test-only","expiry":"` + time.Now().Add(time.Hour).Format(time.RFC3339Nano) + `"}}`
	if err := os.WriteFile(filepath.Join(tokDir, "antigravity-oauth-token"), []byte(tok), 0o600); err != nil {
		t.Fatal(err)
	}
	d.proxy = "http://" + dead
	check("代理连不上")
}
