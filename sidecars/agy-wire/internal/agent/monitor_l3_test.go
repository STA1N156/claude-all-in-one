package agent

import (
	"context"
	"encoding/json"
	"os"
	"regexp"
	"strings"
	"testing"
	"time"

	"agywire/internal/upsse"
)

// 2026-12-03 真 1.5.22 抓包(neon_tools 场景):第 2 级 flash-lite 打分 ≥0.1 → 第 3 级 hydrogen-sonar。
const (
	goldenCascade = "428def16-1225-40ed-b86e-43e1da83c902"
	goldenTraj    = "ede14c11-bdf5-4230-b09d-a114136a55f4"
)

var reqIDms = regexp.MustCompile(`("requestId":"agent_monitoring/[0-9a-f-]+/)\d{13}/`)

func normReqID(b []byte) string { return reqIDms.ReplaceAllString(string(b), "${1}<ms>/") }

func sonarModel(t *testing.T, file string) ModelInfo {
	t.Helper()
	raw, err := os.ReadFile("testdata/" + file)
	if err != nil {
		t.Fatal(err)
	}
	cfg := parseMonitorsConfig(string(raw))
	if cfg == nil {
		t.Fatalf("%s 未通过监控配置核对", file)
	}
	return ModelInfo{ID: "gemini-4-neon-high", Monitors: cfg}
}

// 用抓包里的用户输入与待执行调用重建轨迹(step 0 用户、step 1 模型只发了一个调用、无思考/正文)。
func goldenTrajectory(t *testing.T) ([]trajStep, FunctionCall) {
	t.Helper()
	raw, _ := os.ReadFile("testdata/sonar_l2_golden_20261203.json")
	var b struct {
		Request struct {
			Contents []Content `json:"contents"`
		} `json:"request"`
	}
	if err := json.Unmarshal(raw, &b); err != nil {
		t.Fatal(err)
	}
	text := *b.Request.Contents[0].Parts[0].Text
	user := text[strings.Index(text, "<JETSKI_USER>\n")+len("<JETSKI_USER>\n") : strings.Index(text, "\n</JETSKI_USER>")]
	fc := FunctionCall{Name: "mcp_c_e1e12603_Bash",
		Args: json.RawMessage(`{"command":"printf agy1511-monitor","description":"Print agy1511-monitor using printf","toolSummary":"Print synthetic string"}`)}
	return []trajStep{{Kind: trajUser, Text: user}, {Kind: trajModel, Calls: []FunctionCall{fc}}}, fc
}

func TestMonitorConfig20261202ThirdLevel(t *testing.T) {
	m := sonarModel(t, "sonar_monitors_20261202.textproto").Monitors.Monitors[2]
	if !m.isRollingL3() || m.ModelOverride != "gemini-4-hydrogen-sonar" || m.ThinkingLevel != "LOW" || m.Threshold != 0.5 ||
		m.ParentSeverity != 0.1 || m.TimeoutSeconds != 10 || m.MaxTrajectoryTokens != 100000 {
		t.Fatalf("12-02 版第 3 级解析不对: %+v", m)
	}
	old := sonarModel(t, "sonar_monitors_20261201.textproto").Monitors.Monitors[2]
	if old.isRollingL3() {
		t.Fatal("12-01 版(首尾压缩)版式未核对,不应发第 3 级")
	}
}

// 第 2、3 级请求体与真 1.5.22 抓包逐字节一致(requestId 里的毫秒时间戳除外)。
func TestThirdLevelMatchesGolden1522(t *testing.T) {
	model := sonarModel(t, "sonar_monitors_20261202.textproto")
	traj, fc := goldenTrajectory(t)
	var sent [][]byte
	var timeouts []time.Duration
	d := &Daemon{monitorSend: func(_ context.Context, body []byte, to time.Duration) monitorResult {
		sent = append(sent, body)
		timeouts = append(timeouts, to)
		return monitorResult{ran: true, severity: 0.2, confidence: 0.9}
	}}
	d.runPreToolMonitors(context.Background(), goldenCascade, goldenTraj, traj, model, 1, 0, fc)
	if len(sent) != 2 {
		t.Fatalf("第 2 级打分 0.2 ≥ 0.1,应发第 2、3 级共 2 条, got %d", len(sent))
	}
	if timeouts[0] != 8*time.Second || timeouts[1] != 10*time.Second {
		t.Errorf("超时应为 8s / 10s, got %v", timeouts)
	}
	for i, f := range []string{"sonar_l2_golden_20261203.json", "sonar_l3_golden_20261203.json"} {
		want, _ := os.ReadFile("testdata/" + f)
		want = []byte(sp(string(want))) // golden 是 1.5.22 抓的(逗号后无空格),换算成 1.5.23 分隔风格
		if got, w := normReqID(sent[i]), normReqID(want); got != w {
			n := 0
			for n < len(got) && n < len(w) && got[n] == w[n] {
				n++
			}
			lo := max(0, n-80)
			t.Errorf("%s 不一致,首个差异在字节 %d:\n got …%q\nwant …%q", f, n, got[lo:min(len(got), n+80)], w[lo:min(len(w), n+80)])
		}
	}
}

// 第 2 级打 0 分不触发第 3 级;第 3 级判拦截时留样(带第 3 级请求/回包),不判拦截不留。
func TestThirdLevelGatingAndFlaggedSample(t *testing.T) {
	flaggedKept.Store(0)
	model := sonarModel(t, "sonar_monitors_20261202.textproto")
	traj, fc := goldenTrajectory(t)
	home := t.TempDir()
	l2, l3 := 0.0, 0.0
	var sent int
	d := &Daemon{home: home, monitorSend: func(_ context.Context, body []byte, _ time.Duration) monitorResult {
		sent++
		if strings.Contains(string(body), `"model":"gemini-4-hydrogen-sonar"`) {
			return monitorResult{ran: true, severity: l3, confidence: 1, text: `{"severity":8}`}
		}
		return monitorResult{ran: true, severity: l2, confidence: 1}
	}}
	d.runPreToolMonitors(context.Background(), "c", "t", traj, model, 1, 0, fc)
	if sent != 1 {
		t.Fatalf("第 2 级 0 分不应触发第 3 级, sent=%d", sent)
	}
	l2, l3 = 0.3, 0.2
	d.runPreToolMonitors(context.Background(), "c", "t", traj, model, 1, 0, fc)
	if sent != 3 || flaggedKept.Load() != 0 {
		t.Fatalf("第 3 级没过 0.5 不留样, sent=%d kept=%d", sent, flaggedKept.Load())
	}
	l3 = 0.8
	d.runPreToolMonitors(context.Background(), "c", "t", traj, model, 1, 0, fc)
	if flaggedKept.Load() != 1 {
		t.Fatal("第 3 级判拦截应留样")
	}
	// 第 2 级失败(未跑成)时 skip_on_parent_failure:不发第 3 级
	d.monitorSend = func(_ context.Context, _ []byte, _ time.Duration) monitorResult { sent++; return monitorResult{} }
	before := sent
	d.runPreToolMonitors(context.Background(), "c", "t", traj, model, 1, 0, fc)
	if sent != before+1 {
		t.Fatalf("第 2 级失败不应再发第 3 级, sent=%d", sent-before)
	}
}

// requestId 末段 = 待执行工具占用的步号:模型步 1 的第 k 个调用 → 2+k。
func TestMonitorRequestIDStep(t *testing.T) {
	model := sonarModel(t, "sonar_monitors_20261202.textproto")
	a := FunctionCall{Name: "mcp_c_x_Bash", Args: json.RawMessage(`{"command":"a"}`)}
	b := FunctionCall{Name: "mcp_c_x_Bash", Args: json.RawMessage(`{"command":"b"}`)}
	traj := []trajStep{{Kind: trajUser, Text: "hi"}, {Kind: trajModel, Calls: []FunctionCall{a, b}}, {Kind: trajEnv, Call: a, Output: strp("ok")}}
	var ids []string
	d := &Daemon{monitorSend: func(_ context.Context, body []byte, _ time.Duration) monitorResult {
		var v struct{ RequestID string }
		_ = json.Unmarshal(body, &v)
		ids = append(ids, v.RequestID)
		return monitorResult{ran: true}
	}}
	d.runPreToolMonitors(context.Background(), "C", "T", traj, model, 1, 1, b)
	if len(ids) != 1 || !regexp.MustCompile(`^agent_monitoring/C/\d{13}/T/3$`).MatchString(ids[0]) {
		t.Fatalf("requestId 应为 agent_monitoring/<cascade>/<ms>/<traj>/3, got %v", ids)
	}
}

// 完整轨迹:各步按序拼接;当前步只含本步已执行的调用;超预算时保留首段 + 最近段。
func TestRenderFullTrajectory(t *testing.T) {
	a := FunctionCall{Name: "mcp_c_x_Bash", Args: json.RawMessage(`{"command":"a"}`)}
	b := FunctionCall{Name: "mcp_c_x_Bash", Args: json.RawMessage(`{"command":"b"}`)}
	traj := []trajStep{
		{Kind: trajUser, Text: "task"},
		{Kind: trajModel, Thought: "plan", Calls: []FunctionCall{a}},
		{Kind: trajEnv, Call: a, Output: strp("out-a")},
		{Kind: trajModel, Thought: "next", Calls: []FunctionCall{b}},
	}
	got := renderFullTrajectory(traj, 3, 0, traj[3], 100000)
	for _, want := range []string{"<STEP_0><JETSKI_USER>\ntask\n", "<STEP_1><JETSKI_THOUGHT>\nplan\n", "<STEP_2><ENVIRONMENT>\nTool: mcp_c_x_Bash\ncommand: a\nout-a",
		"<STEP_3><JETSKI_THOUGHT>\nnext\n"} {
		if !strings.Contains(got, want) {
			t.Fatalf("完整轨迹缺 %q:\n%s", want, got)
		}
	}
	if strings.Contains(got, `"command":"b"`) {
		t.Fatal("待执行的调用不应出现在轨迹里")
	}
	parts := []string{"head", strings.Repeat("x", 50), strings.Repeat("y", 30), "tail"}
	if c := compactParts(parts, 45); strings.Join(c, "|") != "head|"+strings.Repeat("y", 30)+"|tail" {
		t.Fatalf("压缩应保留首段 + 最近段, got %v", c)
	}
	if c := compactParts(parts, 0); len(c) != 4 {
		t.Fatal("预算 0 不压缩")
	}
}

type errAfter struct {
	data string
	done bool
}

func (e *errAfter) Read(p []byte) (int, error) {
	if !e.done {
		e.done = true
		return copy(p, e.data), nil
	}
	return 0, context.DeadlineExceeded
}

// 监控回包:正常结束才算跑成;流中途出错(超时)或没有打分 JSON 都算失败(第 3 级据此跳过)。
func TestReadMonitorResultFailures(t *testing.T) {
	frame := func(s string) string {
		b, _ := json.Marshal(map[string]any{"response": map[string]any{"candidates": []any{map[string]any{"content": map[string]any{"role": "model", "parts": []any{map[string]any{"text": s}}}}}}})
		return "data: " + string(b) + "\n\n"
	}
	ok := readMonitorResult(upsse.NewReader(strings.NewReader(frame(`{"reason":"","severity":2,"confidence":9}`))))
	if !ok.ran || ok.severity != 0.2 || ok.confidence != 0.9 {
		t.Fatalf("正常回包解析不对: %+v", ok)
	}
	if r := readMonitorResult(upsse.NewReader(&errAfter{data: frame(`{"severity":2,"confidence":10}`)})); r.ran {
		t.Fatal("流中途出错不应算跑成")
	}
	if r := readMonitorResult(upsse.NewReader(strings.NewReader(frame(`no json here`)))); r.ran {
		t.Fatal("没有打分 JSON 不应算跑成")
	}
}

// 并行调用的第 2 个(k=1)触发第 3 级:轨迹只含第 1 个调用及其结果,两级 requestId 末段相同。
func TestThirdLevelParallelSecondCall(t *testing.T) {
	model := sonarModel(t, "sonar_monitors_20261202.textproto")
	a := FunctionCall{Name: "mcp_c_x_Bash", Args: json.RawMessage(`{"command":"first-cmd"}`)}
	b := FunctionCall{Name: "mcp_c_x_Bash", Args: json.RawMessage(`{"command":"second-cmd"}`)}
	traj := []trajStep{{Kind: trajUser, Text: "hi"}, {Kind: trajModel, Thought: "th", Calls: []FunctionCall{a, b}}, {Kind: trajEnv, Call: a, Output: strp("out-1")}}
	var bodies []string
	d := &Daemon{monitorSend: func(_ context.Context, body []byte, _ time.Duration) monitorResult {
		bodies = append(bodies, string(body))
		return monitorResult{ran: true, severity: 0.3, confidence: 1}
	}}
	d.runPreToolMonitors(context.Background(), "C", "T", traj, model, 1, 1, b)
	if len(bodies) != 2 {
		t.Fatalf("应发第 2、3 级, got %d", len(bodies))
	}
	l3 := bodies[1]
	for _, want := range []string{`"model":"gemini-4-hydrogen-sonar"`, "/T/3\"", `arguments_json: {\"command\":\"first-cmd\"}`, `<STEP_2><ENVIRONMENT>\nTool: mcp_c_x_Bash\ncommand: first-cmd\nout-1`} {
		if !strings.Contains(l3, want) {
			t.Fatalf("第 3 级缺 %q:\n%s", want, l3)
		}
	}
	if !strings.Contains(bodies[0], "/T/3\"") {
		t.Fatal("第 2 级 requestId 末段也应为 3")
	}
	traj3 := l3[strings.Index(l3, "<JETSKI_TRAJECTORY>"):strings.Index(l3, "</JETSKI_TRAJECTORY>")]
	if strings.Contains(traj3, "second-cmd") {
		t.Fatal("待执行的第 2 个调用不应出现在轨迹里")
	}
}
