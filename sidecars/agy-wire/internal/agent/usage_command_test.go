package agent

import (
	"bytes"
	"context"
	"encoding/json"
	"strings"
	"testing"

	"agywire/internal/acp"
)

func TestUsageCommandUsesLocalSessionUsageWithoutGeneration(t *testing.T) {
	cat := familyTestCatalog(t)
	var out bytes.Buffer
	s := &Session{ID: "s", ModelID: cat.DefaultModel, lastUsage: 12345}
	d := &Daemon{ctx: context.Background(), conn: acp.NewConn(&out), sessions: map[string]*Session{"s": s}}
	d.ctrl.ready = make(chan struct{})
	close(d.ctrl.ready)
	d.ctrl.catalog = cat
	calls := 0
	d.testGen = func([]byte) (*genResult, error) {
		calls++
		return &genResult{}, nil
	}
	raw, _ := json.Marshal(map[string]any{
		"sessionId": "s",
		"prompt":    []any{map[string]any{"type": "text", "text": "/usage"}},
	})
	result, err := d.sessionPrompt(raw)
	if err != nil {
		t.Fatal(err)
	}
	if calls != 0 || s.ModelCalls != 0 || len(s.Contents) != 0 || s.titled {
		t.Fatalf("/usage 触发了模型或写入历史: calls=%d modelCalls=%d contents=%d titled=%v", calls, s.ModelCalls, len(s.Contents), s.titled)
	}
	if result.(map[string]any)["stopReason"] != "end_turn" {
		t.Fatalf("/usage stopReason = %v", result)
	}
	text := strings.TrimSpace(out.String())
	if !strings.Contains(text, `"sessionUpdate":"usage_update"`) || !strings.Contains(text, `"used":12345`) || !strings.Contains(text, `"size":1048576`) {
		t.Fatalf("/usage 未发送当前会话额度: %s", text)
	}
}
