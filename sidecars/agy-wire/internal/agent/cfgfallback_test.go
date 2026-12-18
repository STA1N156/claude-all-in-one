package agent

import (
	"context"
	"os"
	"path/filepath"
	"testing"
	"time"
)

// cfgStatus 让 fetchConfig 回指定状态码,其余端点照 ctrlRecorder 的假数据。
func cfgStatus(rec *ctrlRecorder, code func() int) func(method, url string, body []byte) ([]byte, int, error) {
	return func(method, url string, body []byte) ([]byte, int, error) {
		b, c, err := rec.call(method, url, body)
		if endpointName(url) == "fetchConfig" {
			return []byte(`{"error":{"code":403,"status":"PERMISSION_DENIED"}}`), code(), nil
		}
		return b, c, err
	}
}

// 周期段(启动 fetchConfig 之后)只数节拍请求,目录刷新与头像不算。
func beatsAfterStartup(calls []string, startupCfg int) []string {
	seen, i := 0, 0
	for ; i < len(calls) && seen < startupCfg; i++ {
		if calls[i] == "fetchConfig" {
			seen++
		}
	}
	var out []string
	for _, c := range calls[i:] {
		if c == "fetchConfig" || c == "listExperiments" {
			out = append(out, c)
		}
	}
	return out
}

// 首次遇到 403:启动那一份照发(此时还不知道),之后节拍全部改发 listExperiments,并留下标记。
func TestCfg403SwitchesBeatToListExperiments(t *testing.T) {
	old := fetchConfigEvery
	fetchConfigEvery = 50 * time.Millisecond
	defer func() { fetchConfigEvery = old }()
	ctx, cancel := context.WithCancel(context.Background())
	defer cancel()
	d, rec := newCtrlTestDaemon(t, ctx)
	d.testCtrl = cfgStatus(rec, func() int { return 403 })
	d.startControlPlane(ctx)
	waitFor(t, "3 拍 listExperiments", func() bool { return rec.count("listExperiments") >= 4 }) // 启动 1 + 3 拍
	cancel()
	if n := rec.count("fetchConfig"); n != 1 {
		t.Fatalf("403 之后不应再周期发 fetchConfig,共 %d 次", n)
	}
	for _, c := range beatsAfterStartup(rec.snapshot(), 1) {
		if c != "listExperiments" {
			t.Fatalf("403 退路的节拍出现了 %s: %v", c, rec.snapshot())
		}
	}
	if _, err := os.Stat(d.cfgMarkerPath()); err != nil {
		t.Fatalf("403 后应留标记: %v", err)
	}
}

// 上次留了 403 标记:启动只发 1 份 fetchConfig(官方 PRO 号抓包),节拍直接是 listExperiments。
func TestCfg403MarkerStartsWithSingleFetchConfig(t *testing.T) {
	old := fetchConfigEvery
	fetchConfigEvery = 50 * time.Millisecond
	defer func() { fetchConfigEvery = old }()
	ctx, cancel := context.WithCancel(context.Background())
	defer cancel()
	d, rec := newCtrlTestDaemon(t, ctx)
	if err := os.MkdirAll(filepath.Dir(d.cfgMarkerPath()), 0o700); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(d.cfgMarkerPath(), []byte("403\n"), 0o600); err != nil {
		t.Fatal(err)
	}
	d.testCtrl = cfgStatus(rec, func() int { return 403 })
	d.startControlPlane(ctx)
	waitFor(t, "2 拍 listExperiments", func() bool { return rec.count("listExperiments") >= 3 })
	cancel()
	if n := rec.count("fetchConfig"); n != 1 {
		t.Fatalf("已知 403 的号启动应只发 1 份 fetchConfig,得到 %d: %v", n, rec.snapshot())
	}
	select {
	case <-d.ctrl.ready:
	default:
		t.Fatal("403 退路下启动序列发完也要放行")
	}
}

// 标记还在但 fetchConfig 回了 200(换了带 aicode 授权的令牌):清标记,节拍改回 fetchConfig。
func TestCfg200ClearsMarker(t *testing.T) {
	old := fetchConfigEvery
	fetchConfigEvery = 50 * time.Millisecond
	defer func() { fetchConfigEvery = old }()
	ctx, cancel := context.WithCancel(context.Background())
	defer cancel()
	d, rec := newCtrlTestDaemon(t, ctx)
	if err := os.MkdirAll(filepath.Dir(d.cfgMarkerPath()), 0o700); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(d.cfgMarkerPath(), []byte("403\n"), 0o600); err != nil {
		t.Fatal(err)
	}
	d.startControlPlane(ctx) // ctrlRecorder 默认全回 200
	waitFor(t, "2 拍周期 fetchConfig", func() bool { return rec.count("fetchConfig") >= 3 })
	cancel()
	if _, err := os.Stat(d.cfgMarkerPath()); !os.IsNotExist(err) {
		t.Fatalf("fetchConfig 200 后标记应清掉: %v", err)
	}
	if n := rec.count("listExperiments"); n != 1 {
		t.Fatalf("恢复 200 后 listExperiments 只在启动发 1 次,得到 %d", n)
	}
}

// 5xx / 网络错误不改状态(只有明确的 403 才切退路)。
func TestCfgTransientErrorKeepsState(t *testing.T) {
	ctx, cancel := context.WithCancel(context.Background())
	defer cancel()
	d, rec := newCtrlTestDaemon(t, ctx)
	d.testCtrl = cfgStatus(rec, func() int { return 503 })
	d.fetchConfig(ctx)
	if d.ctrl.cfgForbidden.Load() {
		t.Fatal("503 不应切到 403 退路")
	}
	if _, err := os.Stat(d.cfgMarkerPath()); !os.IsNotExist(err) {
		t.Fatalf("503 不应留标记: %v", err)
	}
}

// 节拍上的目录刷新按年龄判:超过 5 拍才刷;按拍的名义时刻算。
func TestCatalogStaleAt(t *testing.T) {
	ctx, cancel := context.WithCancel(context.Background())
	defer cancel()
	d, _ := newCtrlTestDaemon(t, ctx)
	every := 60 * time.Second
	start := time.Now()
	if !d.catalogStaleAt(start, every) {
		t.Fatal("从没刷过目录应判过期")
	}
	d.ctrl.lastRefresh = start.Add(1500 * time.Millisecond) // 启动目录在起点后 1.5s 发
	for beat, want := range map[int]bool{5: false, 6: true} {
		if got := d.catalogStaleAt(start.Add(time.Duration(beat)*every), every); got != want {
			t.Fatalf("启动目录后第 %d 拍:得到 %v,应为 %v", beat, got, want)
		}
	}
	d.ctrl.lastRefresh = start.Add(6*every + 300*time.Millisecond) // 第 6 拍后 0.3s 刷新
	for beat, want := range map[int]bool{11: false, 12: true} {
		if got := d.catalogStaleAt(start.Add(time.Duration(beat)*every), every); got != want {
			t.Fatalf("第 6 拍刷新后第 %d 拍:得到 %v,应为 %v", beat, got, want)
		}
	}
	d.ctrl.lastRefresh = start.Add(5*every + 12*time.Second) // 使用中 312s 按过期刷过
	if d.catalogStaleAt(start.Add(6*every), every) {
		t.Fatal("使用中刚刷过,第 6 拍不应再刷(1.5.30 抓包)")
	}
	// 第 12 拍的刷新失败了(lastRefresh 不动):第 13 拍不能马上重试,隔满 5 拍(第 18 拍)再试。
	d.ctrl.lastRefresh = start.Add(6*every + 300*time.Millisecond)
	d.ctrl.lastPairTry = start.Add(12*every + 300*time.Millisecond)
	for beat, want := range map[int]bool{13: false, 17: false, 18: true} {
		if got := d.catalogStaleAt(start.Add(time.Duration(beat)*every), every); got != want {
			t.Fatalf("第 12 拍刷新失败后第 %d 拍:得到 %v,应为 %v", beat, got, want)
		}
	}
}

// 使用中在第 5、6 拍之间刷过目录:第 6 拍不再成对刷新。
func TestBeatSkipsCatalogAfterInUseRefresh(t *testing.T) {
	old := fetchConfigEvery
	fetchConfigEvery = 100 * time.Millisecond
	defer func() { fetchConfigEvery = old }()
	ctx, cancel := context.WithCancel(context.Background())
	defer cancel()
	d, rec := newCtrlTestDaemon(t, ctx)
	d.startControlPlane(ctx)
	waitFor(t, "第 5 拍", func() bool { return rec.count("fetchConfig") >= 1+5 })
	time.Sleep(30 * time.Millisecond)
	d.refreshCatalogPair(ctx) // 模拟使用中按 300s 过期触发的刷新
	waitFor(t, "第 8 拍", func() bool { return rec.count("fetchConfig") >= 1+8 })
	cancel()
	if n := rec.count("fetchAvailableModels"); n != 2 {
		t.Fatalf("启动 1 次 + 使用中 1 次,第 6~8 拍不应再刷,实际 %d 次: %v", n, rec.snapshot())
	}
}
