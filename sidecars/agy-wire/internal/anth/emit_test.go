package anth

import (
	"bytes"
	"encoding/json"
	"strings"
	"testing"
)

type ev struct {
	Event string
	Data  map[string]any
}

func parse(t *testing.T, s string) []ev {
	t.Helper()
	var out []ev
	for _, frame := range strings.Split(strings.TrimSpace(s), "\n\n") {
		lines := strings.SplitN(frame, "\n", 2)
		var d map[string]any
		if err := json.Unmarshal([]byte(strings.TrimPrefix(lines[1], "data: ")), &d); err != nil {
			t.Fatal(err)
		}
		out = append(out, ev{strings.TrimPrefix(lines[0], "event: "), d})
	}
	return out
}

func TestEmitSequenceThinkingTextTool(t *testing.T) {
	var buf bytes.Buffer
	e := NewEmitter(&buf)
	e.Start("msg_1", "gemini-3.8-flash-high")
	e.Thinking("hmm")
	e.ThinkingSignature("SIG")
	e.Text("hello ")
	e.Text("world")
	e.ToolUse("toolu_1", "Bash", json.RawMessage(`{"command":"ls"}`))
	e.Finish("tool_use", Usage{InputTokens: 10, OutputTokens: 5, CacheReadInputTokens: 90})
	evs := parse(t, buf.String())
	var names []string
	for _, x := range evs {
		names = append(names, x.Event)
	}
	want := "message_start,content_block_start,content_block_delta,content_block_delta,content_block_stop," +
		"content_block_start,content_block_delta,content_block_delta,content_block_stop," +
		"content_block_start,content_block_delta,content_block_stop,message_delta,message_stop"
	if strings.Join(names, ",") != want {
		t.Fatalf("事件序列\n got %s\nwant %s", strings.Join(names, ","), want)
	}
	// 块下标递增 0/1/2
	if evs[9].Data["index"].(float64) != 2 {
		t.Fatal("tool_use 块下标应为 2")
	}
	md := evs[12].Data
	if md["delta"].(map[string]any)["stop_reason"] != "tool_use" {
		t.Fatal("stop_reason 错")
	}
	if md["usage"].(map[string]any)["cache_read_input_tokens"].(float64) != 90 {
		t.Fatal("usage 错")
	}
}
