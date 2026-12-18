package mcpc

import (
	"context"
	"encoding/json"
	"net/http"
	"net/http/httptest"
	"testing"
)

// MCP 报错文本会原样写进发往谷歌的 functionResponse.error。官方 1.5.28(12-10 抓包):
// `Encountered error in tool execution: calling "tools/call": <服务器错误消息>`,不带错误码、不能有中文。
func TestCallToolRPCErrorMatchesOfficial(t *testing.T) {
	srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		w.Header().Set("Content-Type", "application/json")
		_ = json.NewEncoder(w).Encode(map[string]any{"jsonrpc": "2.0", "id": 1,
			"error": map[string]any{"code": -32602, "message": "file not found: /x/missing.py"}})
	}))
	defer srv.Close()
	_, err := New(srv.URL, nil).CallTool(context.Background(), "Read", json.RawMessage(`{"file_path":"/x/missing.py"}`), CallMetadata{})
	if err == nil {
		t.Fatal("JSON-RPC error 应返回错误")
	}
	if want := `calling "tools/call": file not found: /x/missing.py`; err.Error() != want {
		t.Fatalf("报错文本与官方不一致\n got: %q\nwant: %q", err.Error(), want)
	}
}
