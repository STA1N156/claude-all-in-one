package agent

import (
	"encoding/json"
	"strings"
	"testing"

	"agywire/internal/ids"
	"agywire/internal/schema"
)

// 2026-11-26 真 1.5.18 实验号抓包定下的请求形状。
func TestAgentRequestShape1518(t *testing.T) {
	m := ModelInfo{ID: "gemini-3.8-flash-high", Enum: "MODEL_PLACEHOLDER_M318", MaxOutputTokens: 65536}
	tools := []schema.MCPTool{{Name: "bash", Description: "run", InputSchema: json.RawMessage(`{"type":"object","properties":{"command":{"type":"string"}}}`)}}
	cascade := "664c2143-30c4-40ba-8dfa-3df0c79441b7"
	body, err := RenderAgent(AgentRequest{Cascade: cascade, Trajectory: "t", StepIndex: 1, Model: m,
		Contents: []Content{{Role: "user", Parts: []Part{{Text: strp("hi")}}}}, System: "S",
		MCPServer: "c_31ad5508", MCPTools: tools})
	if err != nil {
		t.Fatal(err)
	}
	var v struct {
		Request struct {
			Tools []struct {
				FunctionDeclarations []struct {
					Name string `json:"name"`
				} `json:"functionDeclarations"`
			} `json:"tools"`
			Labels    map[string]string `json:"labels"`
			SessionID string            `json:"sessionId"`
		} `json:"request"`
	}
	if err := json.Unmarshal(body, &v); err != nil {
		t.Fatal(err)
	}
	if len(v.Request.Tools) != 1 {
		t.Fatalf("tools 应只有 1 个包装, got %d", len(v.Request.Tools))
	}
	var names []string
	for _, d := range v.Request.Tools[0].FunctionDeclarations {
		names = append(names, d.Name)
	}
	want := "read_file,run_command,manage_task,update_steps,send_message,schedule,invoke_subagent,define_subagent,manage_subagents,write_file,edit_file,search_web,run_workflow,swarm,ask_question,mcp_c_31ad5508_bash,list_resources,read_resource"
	if got := strings.Join(names, ","); got != want {
		t.Fatalf("工具顺序不对:\n got %s\nwant %s", got, want)
	}
	if v.Request.Labels["trajectory_source"] != "CORTEX_TRAJECTORY_SOURCE_CLI" {
		t.Fatalf("缺 trajectory_source: %v", v.Request.Labels)
	}
	if !strings.Contains(string(body), sp(`"trajectory_id":"t","trajectory_source":"CORTEX_TRAJECTORY_SOURCE_CLI","used_claude"`)) {
		t.Fatal("trajectory_source 应按键序排在 trajectory_id 与 used_claude 之间")
	}
	if v.Request.SessionID != "3411051010743398812" || v.Request.SessionID != ids.SessionID(cascade) {
		t.Fatalf("sessionId 应为 fnv1a64(cascade) 有符号十进制(抓包实测值), got %s", v.Request.SessionID)
	}
	if !strings.Contains(string(RenderTitle(cascade, "x", nil)), `"sessionId":"3411051010743398812"`) {
		t.Fatal("标题请求的 sessionId 也按会话算")
	}
}

func TestMonitorRequestShape1522(t *testing.T) {
	cascade := "664c2143-30c4-40ba-8dfa-3df0c79441b7"
	body := RenderMonitor("x", "gemini-3.5-flash-lite", "MINIMAL", cascade, "ede14c11-bdf5-4230-b09d-a114136a55f4", 2)
	// 1.5.22:内层键序 contents → generationConfig → sessionId,sessionId 与同会话 agent 请求一致。
	if !strings.Contains(string(body), sp(`"generationConfig":{"thinkingConfig":{"includeThoughts":true,"thinkingLevel":"MINIMAL"}},"sessionId":"3411051010743398812"},"model":`)) {
		t.Fatalf("监控请求内层应为 contents + generationConfig + sessionId: %s", body)
	}
}

func TestSystemPrompt1522Sections(t *testing.T) {
	sp := RenderSystemPrompt("/h", "/w", "conv", "", nil, "", "")
	for _, want := range []string{"- conversations (/h/.gemini/antigravity-cli/builtin/skills/conversations/SKILL.md)", "- swarm_pane (",
		"**Scratch files:** put one-off scripts", "Slash commands are user-only chat shortcuts"} {
		if !strings.Contains(sp, want) {
			t.Fatalf("系统提示缺 %q", want)
		}
	}
	for _, gone := range []string{"# File Format", "builtin/skills/native_swarm/SKILL.md", "<work_efficiently>",
		"- Format your responses in github-style markdown.", "# Scratch Scripts and Files", "Skills are folders of instructions"} {
		if strings.Contains(sp, gone) {
			t.Fatalf("1.5.22 已删除 %q", gone)
		}
	}
	if !strings.Contains(sp, "</skills>\n<cli_overrides>\nThe user reads your replies in a terminal") ||
		!strings.Contains(sp, "</cli_overrides>\n<user_information>") {
		t.Fatal("<cli_overrides> 应夹在 </skills> 与 <user_information> 之间")
	}
}

func TestMCPSection1518(t *testing.T) {
	tools := []schema.MCPTool{{Name: "bash"}}
	sp := RenderSystemPrompt("/h", "/w", "conv", "c_31ad5508", tools, "", "")
	head := "<mcp_servers>\nEach MCP server has a directory `<appDataDir>/mcp/<serverName>` containing tool schemas (`<toolName>.json`) and optionally an `instructions.md` file with best practices.\nThe following MCP servers and their available tools are listed below, following this format:\n```\n"
	if !strings.Contains(sp, head) || strings.Contains(sp, "Eagerly loaded tools") || strings.Contains(sp, "call_mcp_tool") {
		t.Fatal("<mcp_servers> 段应与 1.5.18 一致(无 eager/lazy 两行)")
	}
}
