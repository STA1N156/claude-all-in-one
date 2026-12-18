package agent

import (
	"encoding/json"
	"strconv"
	"strings"
	"testing"
)

// 官方 1.5.28 补抓的 run_command 原文(R1~R4)。客户端侧输入按 Claude Code Bash 的真实形态写:
// 成功只回输出(去掉结尾换行),失败 is_error=true 且首行 `Exit code N`。
func TestRunCommandResultMatchesOfficial(t *testing.T) {
	cases := []struct {
		name    string
		client  string
		isError bool
		want    string
	}{
		// R1:`true`,没有输出
		{"R1", "", false, "Command exited with code 0.\n\nNo output from the command."},
		// R2:`echo hi; echo oops >&2; exit 3`
		{"R2", "Exit code 3\nhi\noops", true, "Command exited with code 3.\n\nCommand output:\nhi\r\noops\r\n"},
		// R4:`ls /nonexistent-dir-xyz`
		{"R4", "Exit code 2\nls: cannot access '/nonexistent-dir-xyz': No such file or directory", true,
			"Command exited with code 2.\n\nCommand output:\nls: cannot access '/nonexistent-dir-xyz': No such file or directory\r\n"},
		// 非零退出、没有输出
		{"exit-only", "Exit code 1", true, "Command exited with code 1.\n\nNo output from the command."},
		// 客户端自己带了 \r\n 或结尾换行:不重复
		{"crlf", "a\r\nb\n", false, "Command exited with code 0.\n\nCommand output:\na\r\nb\r\n"},
	}
	for _, c := range cases {
		out, errText := runCommandResult(c.client, c.isError)
		if errText != "" || out != c.want {
			t.Errorf("%s:\n got: %q (err %q)\nwant: %q", c.name, out, errText, c.want)
		}
	}
	// R7:seq 1 6000 包装后 34938 字节(官方截断前的总长),与官方逐字节同长
	var b strings.Builder
	for i := 1; i <= 6000; i++ {
		b.WriteString(strconv.Itoa(i) + "\n")
	}
	if out, _ := runCommandResult(strings.TrimSuffix(b.String(), "\n"), false); len(out) != 34938 {
		t.Errorf("R7 包装后应 34938 字节,实际 %d", len(out))
	}
}

// 不是命令退出的错误(用户拒绝、被打断、参数校验失败)照旧按工具错误写回。
func TestRunCommandNonExitErrorsStayErrors(t *testing.T) {
	for _, s := range []string{
		"The user doesn't want to proceed with this tool use.",
		"<tool_use_error>Blocked: sleep 120 followed by ...</tool_use_error>",
		"Interrupted: the response that made this call was cancelled",
		"Exit code 23files", // 多个文本块无缝拼接:首行不是整行 `Exit code N`,不还原
	} {
		if out, errText := runCommandResult(s, true); out != "" || errText != s {
			t.Errorf("%q 应保持工具错误: out=%q err=%q", s, out, errText)
		}
	}
}

// 协议模式:内置 run_command 交给客户端执行,续轮时结果按官方形态写回;客户端自己声明的同名工具不包装。
func TestWireRunCommandResultWrapped(t *testing.T) {
	t.Setenv("AGY_WIRE_TEST_MCP_SUFFIXES", "deadbeef")
	fg := &fakeGen{results: []*genResult{
		{calls: []FunctionCall{
			{ID: "call_1", Name: "run_command", Args: json.RawMessage(`{"CommandLine":"ls /nope","toolSummary":"x"}`)},
			{ID: "call_2", Name: "mcp_c_deadbeef_Bash", Args: json.RawMessage(`{"command":"ls /nope"}`)},
		}, signature: "S1"},
		{text: "done"},
	}}
	d := newWireTestDaemon(t, fg, nil)
	u1 := wireTurn{Kind: "user", FP: "u1", Text: "do"}
	r1 := chat(t, d, withBuiltinOK(baseParams("gemini-4-argon-high", u1), "run_command"))
	tcs := r1["toolCalls"].([]wireToolCallOut)
	if len(tcs) != 2 {
		t.Fatalf("两个调用都应交给客户端: %+v", tcs)
	}
	a1 := wireTurn{Kind: "assistant", FP: "a1", ToolUses: []wireToolUse{
		{ID: tcs[0].ID, Name: "Bash", Input: json.RawMessage(`{"command":"ls /nope"}`)},
		{ID: tcs[1].ID, Name: "Bash", Input: json.RawMessage(`{"command":"ls /nope"}`)},
	}}
	msg := "Exit code 2\nls: cannot access '/nope': No such file or directory"
	res := wireTurn{Kind: "results", FP: "r1", Results: []wireResult{
		{ID: tcs[0].ID, Content: []wireContentItem{{Type: "text", Text: msg}}, IsError: true},
		{ID: tcs[1].ID, Content: []wireContentItem{{Type: "text", Text: msg}}, IsError: true},
	}}
	r2 := chat(t, d, withBuiltinOK(baseParams("gemini-4-argon-high", u1, a1, res), "run_command"))
	if r2["stopReason"] != "end_turn" {
		t.Fatalf("续轮应正常结束: %v", r2)
	}
	hist := allParts(t, fg.bodies[1])
	if !strings.Contains(hist, `Command exited with code 2.\n\nCommand output:\nls: cannot access '/nope': No such file or directory\r\n`) {
		t.Fatalf("内置 run_command 的结果应包成官方形态: %s", hist)
	}
	// 客户端的 Bash(MCP)失败照旧是工具错误
	if !strings.Contains(hist, `Encountered error in tool execution: Exit code 2`) {
		t.Fatalf("客户端 MCP 工具的失败不该被包装: %s", hist)
	}
}

// 官方 R7(`seq 1 6000`)截断后的上行 output 逐项复原:HOME 含中文时链接按 URL 编码,
// 说明文字 357 字节、头尾各 4909 字节、标记写 25120 of 34938,总长 10239。
func TestRunCommandLongOutputTruncatedLikeOfficial(t *testing.T) {
	const (
		home    = "/home/iiap/桌面/self-work/.claude-work/agy-1528-agentic/work-runcmd/home"
		cascade = "46ffb5c4-bdcd-48f7-9f02-81b78c5e704d"
		wantURL = "file:///home/iiap/%E6%A1%8C%E9%9D%A2/self-work/.claude-work/agy-1528-agentic/work-runcmd/home/.gemini/antigravity-cli/brain/46ffb5c4-bdcd-48f7-9f02-81b78c5e704d/.system_generated/steps/15/output.txt"
	)
	if got := toolOutputURL(home, cascade, 15); got != wantURL {
		t.Fatalf("落盘链接应 URL 编码\n got: %s\nwant: %s", got, wantURL)
	}
	var b strings.Builder
	for i := 1; i <= 6000; i++ {
		b.WriteString(strconv.Itoa(i) + "\n")
	}
	full, _ := runCommandResult(strings.TrimSuffix(b.String(), "\n"), false)
	out, truncated := truncateToolOutput(full, wantURL)
	pre := "The tool's output was truncated due to being too long. You can find the full output in a file at " + wantURL +
		".\n\nHere is a preview with the middle of the output truncated:\n"
	want := pre + full[:4909] + "\n<truncated 25120 of 34938 bytes from the middle of the output>\n" + full[len(full)-4909:]
	if !truncated || len(pre) != 357 || len(out) != 10239 || out != want {
		t.Fatalf("R7 截断应与官方一致: truncated=%v 说明 %d 字节(官方 357) 总长 %d(官方 10239)", truncated, len(pre), len(out))
	}
	if !strings.HasSuffix(out, "5999\r\n6000\r\n") {
		t.Fatal("尾部应保留 CRLF 原样")
	}
}
