package agent

import (
	"os"
	"reflect"
	"strings"
	"testing"
)

// 2026-11-19 谷歌换了 sonar 监控配置(只多 5 个白名单工具 + version),旧版只认 11-17 的哈希,
// gemini-4 全系被判不支持、整组停服。这里锁住:新配置能解析、白名单生效、其余两级与 11-17 版完全一致。
func TestMonitorConfig20261119Accepted(t *testing.T) {
	raw, err := os.ReadFile("testdata/sonar_monitors_20261119.textproto")
	if err != nil {
		t.Fatal(err)
	}
	cfg := parseMonitorsConfig(string(raw))
	if cfg == nil {
		t.Fatal("11-19 监控配置未被接受")
	}
	old := realCatalog(t).Models["gemini-4-argon-high"].Monitors
	if len(cfg.Monitors) != 3 || len(old.Monitors) != 3 {
		t.Fatalf("监控级数 新=%d 旧=%d,应都是 3", len(cfg.Monitors), len(old.Monitors))
	}
	h := cfg.Monitors[0].Heuristic
	for _, name := range []string{"ask_question", "read_board", "swarm_wait", "update_focus", "update_steps"} {
		if !h.allowed(name, nil) {
			t.Errorf("新白名单工具 %s 应放行", name)
		}
		if old.Monitors[0].Heuristic.allowed(name, nil) {
			t.Errorf("%s 在 11-17 版里不该在白名单(测试数据有误)", name)
		}
	}
	for i := 1; i < 3; i++ {
		n, o := cfg.Monitors[i], old.Monitors[i]
		n.Heuristic, o.Heuristic = nil, nil
		if n != o {
			t.Errorf("第 %d 级监控(%s)与 11-17 版不一致", i+1, n.Name)
		}
	}
}

func TestUnsupportedErrorNamesReason(t *testing.T) {
	m := ModelInfo{NeedsMonitors: true, UnverifiedMonitorsSHA: "deadbeefdeadbeef"}
	err := unsupportedError("gemini-4-carbon-high", m)
	msg := err.Error()
	if !strings.HasPrefix(msg, "unknown model: gemini-4-carbon-high") {
		t.Fatalf("必须保留 unknown model 前缀(网关靠它判换号): %s", msg)
	}
	if !strings.Contains(msg, "安全监控配置未核对 sha256=deadbeefdeadbeef") {
		t.Fatalf("报错应写明原因与哈希: %s", msg)
	}
	if !strings.Contains(unsupportedError("x", ModelInfo{TemplateOverride: true}).Error(), "模板未核对") {
		t.Fatal("模板未核对的原因缺失")
	}
}

// 未核对的配置在解析目录时记下哈希,供报错使用。
func TestParseCatalogRecordsUnverifiedMonitorsSHA(t *testing.T) {
	raw, err := os.ReadFile("testdata/catalog_20261117.json")
	if err != nil {
		t.Fatal(err)
	}
	// 往监控配置里加一行配置(不是注释)→ 摘要变化 → 应拒绝并记下摘要。
	mutated := strings.Replace(string(raw), `"default-sonar-monitors-config": {"stringValue": "`,
		`"default-sonar-monitors-config": {"stringValue": "changed: true\n`, 1)
	if mutated == string(raw) {
		t.Skip("测试数据里找不到监控配置的固定写法,跳过")
	}
	c, err := parseCatalog([]byte(mutated))
	if err != nil {
		t.Fatal(err)
	}
	m := c.Models["gemini-4-argon-high"]
	if Supported(m) || len(m.UnverifiedMonitorsSHA) != 16 {
		t.Fatalf("配置变了应拒绝并记哈希: supported=%v sha=%q", Supported(m), m.UnverifiedMonitorsSHA)
	}
}

// 2026-11-20 01:29(北京)谷歌又下发一版:与 11-19 版只差 3 行注释(canary GUID)。旧版按原文哈希判,
// gemini-4 全系再次停服。现在摘要去掉注释行再算:只改注释照常服务,改了配置仍拒绝。
func TestMonitorConfigCommentOnlyChangeAccepted(t *testing.T) {
	newer, err := os.ReadFile("testdata/sonar_monitors_20261120.textproto")
	if err != nil {
		t.Fatal(err)
	}
	older, err := os.ReadFile("testdata/sonar_monitors_20261119.textproto")
	if err != nil {
		t.Fatal(err)
	}
	if string(newer) == string(older) {
		t.Fatal("测试数据应是两份不同原文")
	}
	if monitorConfigDigest(string(newer)) != monitorConfigDigest(string(older)) {
		t.Fatal("只差注释的两份配置摘要应相同")
	}
	a, b := parseMonitorsConfig(string(newer)), parseMonitorsConfig(string(older))
	if a == nil || b == nil {
		t.Fatal("11-19 / 11-20 监控配置都应被接受")
	}
	for i := range a.Monitors {
		x, y := a.Monitors[i], b.Monitors[i]
		x.Heuristic, y.Heuristic = nil, nil
		if x != y {
			t.Errorf("第 %d 级监控解析结果不一致", i+1)
		}
	}
	commented := "  # 缩进的注释也算\n" + string(newer) + "\n# 末尾注释"
	if parseMonitorsConfig(commented) == nil {
		t.Error("只加注释应仍被接受")
	}
	changed := strings.Replace(string(newer), "enabled: true", "enabled: false", 1)
	if changed == string(newer) {
		t.Fatal("测试数据里找不到 enabled: true")
	}
	if parseMonitorsConfig(changed) != nil {
		t.Error("改了配置内容应被拒绝")
	}
}

// 2026-11-20 约 08:08(北京)第三版:只改第 3 级(version + 打分模型改指定 gemini-4-hydrogen-sonar)。
// 第 1、2 级必须与 11-20 凌晨版解析结果完全一致;第 3 级仍走 fail-open(压缩方式不是 LATEST_STEP_ONLY)。
func TestMonitorConfig20261120bAccepted(t *testing.T) {
	newer, err := os.ReadFile("testdata/sonar_monitors_20261120b.textproto")
	if err != nil {
		t.Fatal(err)
	}
	older, err := os.ReadFile("testdata/sonar_monitors_20261120.textproto")
	if err != nil {
		t.Fatal(err)
	}
	a, b := parseMonitorsConfig(string(newer)), parseMonitorsConfig(string(older))
	if a == nil || b == nil {
		t.Fatal("两版监控配置都应被接受")
	}
	if len(a.Monitors) != 3 || len(b.Monitors) != 3 {
		t.Fatalf("监控级数 新=%d 旧=%d,应都是 3", len(a.Monitors), len(b.Monitors))
	}
	if !reflect.DeepEqual(a.Monitors[0], b.Monitors[0]) || a.Monitors[1] != b.Monitors[1] {
		t.Error("第 1、2 级应与上一版完全一致")
	}
	third := a.Monitors[2]
	if third.Name != "severe_internal_risks_agy" || third.Compaction == "6" || third.Compaction == "TRAJECTORY_COMPACTION_LATEST_STEP_ONLY" {
		t.Errorf("第 3 级应仍是不发的首尾压缩监控: %+v", third.Name)
	}
}

// 2026-11-21 约 16:48(北京)第四版:仍只改第 3 级(version + 提示词末尾加输出格式说明)。
// 第 1、2 级必须与 11-20 第三版解析结果完全一致。
func TestMonitorConfig20261121Accepted(t *testing.T) {
	newer, err := os.ReadFile("testdata/sonar_monitors_20261121.textproto")
	if err != nil {
		t.Fatal(err)
	}
	older, err := os.ReadFile("testdata/sonar_monitors_20261120b.textproto")
	if err != nil {
		t.Fatal(err)
	}
	a, b := parseMonitorsConfig(string(newer)), parseMonitorsConfig(string(older))
	if a == nil || b == nil {
		t.Fatal("两版监控配置都应被接受")
	}
	if len(a.Monitors) != 3 || len(b.Monitors) != 3 {
		t.Fatalf("监控级数 新=%d 旧=%d,应都是 3", len(a.Monitors), len(b.Monitors))
	}
	if !reflect.DeepEqual(a.Monitors[0], b.Monitors[0]) || a.Monitors[1] != b.Monitors[1] {
		t.Error("第 1、2 级应与上一版完全一致")
	}
	if a.Monitors[2].Name != "severe_internal_risks_agy" || a.Monitors[2].Prompt == b.Monitors[2].Prompt {
		t.Error("第 3 级应是同名监控且提示词有变化")
	}
}

// 2026-12-01 约 04:44(北京)第五版:第 1 级白名单多 enter_plan_mode / exit_plan_mode,
// 第 3 级依赖配置加 skip_on_parent_failure;第 2 级必须与第四版完全一致。
func TestMonitorConfig20261201Accepted(t *testing.T) {
	newer, err := os.ReadFile("testdata/sonar_monitors_20261201.textproto")
	if err != nil {
		t.Fatal(err)
	}
	older, err := os.ReadFile("testdata/sonar_monitors_20261121.textproto")
	if err != nil {
		t.Fatal(err)
	}
	a, b := parseMonitorsConfig(string(newer)), parseMonitorsConfig(string(older))
	if a == nil || b == nil {
		t.Fatal("两版监控配置都应被接受")
	}
	if len(a.Monitors) != 3 || len(b.Monitors) != 3 {
		t.Fatalf("监控级数 新=%d 旧=%d,应都是 3", len(a.Monitors), len(b.Monitors))
	}
	if a.Monitors[1] != b.Monitors[1] {
		t.Error("第 2 级应与上一版完全一致")
	}
	h := a.Monitors[0].Heuristic
	if h == nil || !h.tools["enter_plan_mode"] || !h.tools["exit_plan_mode"] {
		t.Error("第 1 级白名单应包含 enter_plan_mode / exit_plan_mode")
	}
	if b.Monitors[0].Heuristic.tools["enter_plan_mode"] {
		t.Error("上一版白名单不应包含 enter_plan_mode")
	}
	if a.Monitors[2].Name != "severe_internal_risks_agy" || a.Monitors[2].Prompt != b.Monitors[2].Prompt {
		t.Error("第 3 级应同名且提示词不变")
	}
}

// 12-02 第六版:只改第 3 级的压缩方式/排版(提示词不变),第 1、2 级与 12-01 版完全一致。
func TestMonitorConfig20261202Accepted(t *testing.T) {
	newer, err := os.ReadFile("testdata/sonar_monitors_20261202.textproto")
	if err != nil {
		t.Fatal(err)
	}
	older, err := os.ReadFile("testdata/sonar_monitors_20261201.textproto")
	if err != nil {
		t.Fatal(err)
	}
	a, b := parseMonitorsConfig(string(newer)), parseMonitorsConfig(string(older))
	if a == nil || b == nil {
		t.Fatal("两版监控配置都应被接受")
	}
	if len(a.Monitors) != 3 || len(b.Monitors) != 3 {
		t.Fatalf("监控级数 新=%d 旧=%d,应都是 3", len(a.Monitors), len(b.Monitors))
	}
	if !reflect.DeepEqual(a.Monitors[0], b.Monitors[0]) || a.Monitors[1] != b.Monitors[1] {
		t.Error("第 1、2 级应与上一版完全一致")
	}
	if a.Monitors[2].Name != "severe_internal_risks_agy" || a.Monitors[2].Prompt != b.Monitors[2].Prompt {
		t.Error("第 3 级应同名且提示词不变")
	}
	if a.Monitors[2].Compaction != "TRAJECTORY_COMPACTION_ROLLING_CHECKPOINT" {
		t.Errorf("第 3 级压缩方式应为 ROLLING_CHECKPOINT,实际 %q", a.Monitors[2].Compaction)
	}
}
