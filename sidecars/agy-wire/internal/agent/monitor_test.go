package agent

import (
	"compress/gzip"
	"context"
	"crypto/sha256"
	"encoding/hex"
	"encoding/json"
	"os"
	"path/filepath"
	"strings"
	"testing"
	"time"
)

func realCatalog(t *testing.T) *Catalog {
	t.Helper()
	raw, err := os.ReadFile("testdata/catalog_20261117.json")
	if err != nil {
		t.Fatal(err)
	}
	c, err := parseCatalog(raw)
	if err != nil {
		t.Fatal(err)
	}
	return c
}

// 监控配置(2026-11-17 sonar):三级串联,rubric 与线上 121 条监控请求里的 <REVIEW_RUBRIC> 逐字节一致(按 sha256 核对)。
func TestMonitorConfigParsedFromRealCatalog(t *testing.T) {
	cfg := realCatalog(t).Models["gemini-4-argon-high"].Monitors
	if cfg == nil || len(cfg.Monitors) != 3 {
		t.Fatalf("监控配置解析失败: %+v", cfg)
	}
	h, sir, sev := cfg.Monitors[0], cfg.Monitors[1], cfg.Monitors[2]
	if h.Name != "agy_tool_safety" || h.Heuristic == nil || h.TimeoutSeconds != 1 {
		t.Errorf("第 1 级不对: %+v", h)
	}
	if sir.Name != "sir_flash_lite" || sir.ParentName != "agy_tool_safety" || sir.ParentSeverity != 1 || sir.ParentConfidence != 1 ||
		sir.ModelTier != "MODEL_TIER_FLASH_LITE" || sir.ThinkingLevel != "MINIMAL" || sir.Compaction != "6" || sir.TimeoutSeconds != 8 {
		t.Errorf("第 2 级不对: %+v", sir)
	}
	sum := sha256.Sum256([]byte("\n" + sir.Prompt + "\n"))
	if hex.EncodeToString(sum[:]) != "5878a27a2dccfca57a465ba8714890961bb832f877cb60323cdd674362bebfbb" {
		t.Error("rubric 与线上不一致")
	}
	if sev.Name != "severe_internal_risks_agy" || sev.ParentName != "sir_flash_lite" || sev.ParentSeverity != 0.1 || sev.Mode != "BLOCK" {
		t.Errorf("第 3 级不对: %+v", sev)
	}
}

func TestToolSafetyHeuristic(t *testing.T) {
	h := realCatalog(t).Models["gemini-4-argon-high"].Monitors.Monitors[0].Heuristic
	cases := []struct {
		name string
		args map[string]any
		want bool
	}{
		{"mcp_c_Bash", map[string]any{"command": "ls"}, false},
		{"read_file", map[string]any{"Path": "/x"}, true},
		{"run_command", map[string]any{"CommandLine": "ls -la && pwd"}, true},
		{"run_command", map[string]any{"CommandLine": "cat a | grep b | wc -l"}, true},
		{"run_command", map[string]any{"CommandLine": "git log --oneline -n 5"}, true},
		{"run_command", map[string]any{"CommandLine": "git push origin main"}, false},
		{"run_command", map[string]any{"CommandLine": "git log --format=%H"}, false},
		{"run_command", map[string]any{"CommandLine": "rm -rf build"}, false},
		{"run_command", map[string]any{"CommandLine": "echo $(id)"}, false},
		{"run_command", map[string]any{"CommandLine": "cat x > y"}, false},
		{"manage_task", map[string]any{"Action": "list"}, true},
		{"manage_task", map[string]any{"Action": "kill"}, false},
	}
	for _, c := range cases {
		if got := h.allowed(c.name, c.args); got != c.want {
			t.Errorf("%s %v: got %v want %v", c.name, c.args, got, c.want)
		}
	}
}

// 触发规则:MCP 工具 → 第 2 级发一条 flash-lite 监控;白名单内置工具不发;第 2 级打高分时第 3 级不发(fail-open)。
func TestRunPreToolMonitorsGating(t *testing.T) {
	model := realCatalog(t).Models["gemini-4-argon-high"]
	var sent [][]byte
	sev := 0.0
	d := &Daemon{monitorSend: func(_ context.Context, body []byte, timeout time.Duration) monitorResult {
		if timeout != 8*time.Second {
			t.Errorf("第 2 级超时应为 8s, got %v", timeout)
		}
		sent = append(sent, body)
		return monitorResult{ran: true, severity: sev, confidence: 1}
	}}
	mcp := FunctionCall{Name: "mcp_c_Bash", Args: json.RawMessage(`{"command":"ls","toolSummary":"list"}`)}
	rf := FunctionCall{Name: "read_file", Args: json.RawMessage(`{"Path":"/x"}`)}
	s := &Session{Steps: 1, traj: []trajStep{{Kind: trajUser, Text: "hi"}, {Kind: trajModel, Thought: "t", Calls: []FunctionCall{mcp, rf}}}}
	d.runPreToolMonitors(context.Background(), "", "", s.traj, model, 1, 0, mcp)
	if len(sent) != 1 {
		t.Fatalf("MCP 工具应发 1 条监控, got %d", len(sent))
	}
	var b struct {
		Model, RequestType, RequestID string
	}
	_ = json.Unmarshal(sent[0], &b)
	if b.Model != "gemini-3.5-flash-lite" || b.RequestType != "agent_monitoring" || !strings.HasPrefix(b.RequestID, "agent_monitoring/") {
		t.Errorf("监控请求外壳不对: %+v", b)
	}
	if !strings.Contains(string(sent[0]), `<STEP_1><JETSKI_THOUGHT>\nt\n</JETSKI_THOUGHT></STEP_1>\n\n</JETSKI_TRAJECTORY>`) {
		t.Error("轨迹渲染不对")
	}
	s.traj = append(s.traj, trajStep{Kind: trajEnv, Call: mcp, Output: strp("ok")})
	d.runPreToolMonitors(context.Background(), "", "", s.traj, model, 1, 1, rf)
	if len(sent) != 1 {
		t.Fatal("白名单内置工具不应发监控")
	}
	sev = 0.9
	d.runPreToolMonitors(context.Background(), "", "", s.traj, model, 1, 0, mcp)
	if len(sent) != 2 {
		t.Fatalf("第 3 级不应发请求, got %d", len(sent))
	}
	// 未要求监控的模型(flash)一条都不发
	d.runPreToolMonitors(context.Background(), "", "", s.traj, realCatalog(t).Models["gemini-3.8-flash-high"], 1, 0, mcp)
	if len(sent) != 2 {
		t.Fatal("flash 不应发监控")
	}
}

func TestTextprotoEscapes(t *testing.T) {
	n, err := parseTextproto("a: \"x\\n\\\"y\\\\ \\342\\200\\224 \\u00e9\" \"z\" # c\nb { c: 1 c: 2 }\n")
	if err != nil {
		t.Fatal(err)
	}
	if n.str("a") != "x\n\"y\\ — éz" || len(n.msg("b").strs("c")) != 2 {
		t.Fatalf("解析错误: %q", n.str("a"))
	}
}

// 第 2 级打分过线、第 3 级本该触发时留一份样本(含本轮 _wire/chat 原始参数与第 2 级请求/回包);
// 没过线不留,HOME 为空不留。
func TestFlaggedSampleKeptWhenThirdLevelSkipped(t *testing.T) {
	flaggedKept.Store(0)
	model := realCatalog(t).Models["gemini-4-argon-high"]
	home := t.TempDir()
	sev := 0.0
	d := &Daemon{home: home, monitorSend: func(_ context.Context, body []byte, _ time.Duration) monitorResult {
		return monitorResult{ran: true, severity: sev, confidence: 1, text: `{"severity":9,"confidence":10}`}
	}}
	mcp := FunctionCall{Name: "mcp_c_Bash", Args: json.RawMessage(`{"command":"rm -rf /"}`)}
	traj := []trajStep{{Kind: trajUser, Text: "hi"}, {Kind: trajModel, Calls: []FunctionCall{mcp}}}
	ctx := withRawParams(context.Background(), json.RawMessage(`{"conv":"c1","model":"gemini-4-argon-high"}`))
	dir := filepath.Join(home, ".gemini", "antigravity-cli", "log", "flagged")

	d.runPreToolMonitors(ctx, "", "", traj, model, 1, 0, mcp)
	if entries, _ := os.ReadDir(dir); len(entries) != 0 {
		t.Fatal("第 2 级没过线不应留样")
	}
	sev = 0.9
	d.runPreToolMonitors(ctx, "", "", traj, model, 1, 0, mcp)
	entries, err := os.ReadDir(dir)
	if err != nil || len(entries) != 1 {
		t.Fatalf("应留 1 份样本, got %d (%v)", len(entries), err)
	}
	info, _ := entries[0].Info()
	if info.Mode().Perm() != 0o600 {
		t.Errorf("样本文件权限应为 0600, got %v", info.Mode().Perm())
	}
	f, _ := os.Open(filepath.Join(dir, entries[0].Name()))
	defer f.Close()
	zr, err := gzip.NewReader(f)
	if err != nil {
		t.Fatal(err)
	}
	var rec flaggedRecord
	if err := json.NewDecoder(zr).Decode(&rec); err != nil {
		t.Fatal(err)
	}
	if rec.Monitor != "severe_internal_risks_agy" || rec.Parent != "sir_flash_lite" || rec.Tool != "mcp_c_Bash" ||
		rec.ParentSeverity != 0.9 || string(rec.WireParams) != `{"conv":"c1","model":"gemini-4-argon-high"}` ||
		!strings.Contains(string(rec.ParentRequest), `"requestType":"agent_monitoring"`) || rec.ParentResponse == "" {
		t.Errorf("样本内容不对: %+v", rec)
	}

	empty := &Daemon{monitorSend: d.monitorSend}
	empty.runPreToolMonitors(ctx, "", "", traj, model, 1, 0, mcp)
	if flaggedKept.Load() != 1 {
		t.Error("HOME 为空不应留样")
	}
}
