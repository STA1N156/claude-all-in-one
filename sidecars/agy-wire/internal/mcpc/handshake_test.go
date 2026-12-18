package mcpc

import (
	"context"
	"encoding/json"
	"io"
	"net/http"
	"net/http/httptest"
	"strings"
	"testing"
)

type capturedRPC struct {
	method string
	header http.Header
	body   string
}

func TestHandshakeAndCallMatchOfficial160(t *testing.T) {
	var got []capturedRPC
	srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		raw, _ := io.ReadAll(r.Body)
		var req struct {
			ID     any            `json:"id"`
			Method string         `json:"method"`
			Params map[string]any `json:"params"`
		}
		if err := json.Unmarshal(raw, &req); err != nil {
			t.Error(err)
		}
		got = append(got, capturedRPC{method: req.Method, header: r.Header.Clone(), body: string(raw)})
		if req.ID == nil {
			w.WriteHeader(http.StatusAccepted)
			return
		}
		w.Header().Set("Content-Type", "application/json")
		result := map[string]any{}
		switch req.Method {
		case "server/discover":
			meta := req.Params["_meta"].(map[string]any)
			if meta["io.modelcontextprotocol/protocolVersion"] != discoverVersion {
				t.Errorf("discover 协议版本不对: %v", meta)
			}
			caps := meta["io.modelcontextprotocol/clientCapabilities"].(map[string]any)
			if caps["elicitation"].(map[string]any)["form"] == nil || caps["roots"].(map[string]any)["listChanged"] != true {
				t.Errorf("discover capabilities 不对: %v", caps)
			}
		case "initialize":
			if req.Params["protocolVersion"] != protocolVersion {
				t.Errorf("initialize 协议版本不对: %v", req.Params)
			}
			info := req.Params["clientInfo"].(map[string]any)
			if info["name"] != clientInfoName || info["version"] != clientInfoVersion {
				t.Errorf("clientInfo 不对: %v", info)
			}
		case "tools/list":
			result["tools"] = []any{}
		case "tools/call":
			meta := req.Params["_meta"].(map[string]any)
			for key, want := range map[string]string{
				"antigravity.google/artifacts_dir":        "/h/brain/c",
				"antigravity.google/conversation_id":      "c",
				"antigravity.google/root_conversation_id": "c",
				"progressToken":                           "traj:2",
			} {
				if meta[key] != want {
					t.Errorf("tools/call _meta[%q] = %v,应为 %q", key, meta[key], want)
				}
			}
			result["content"] = []any{}
			result["isError"] = false
		}
		_ = json.NewEncoder(w).Encode(map[string]any{"jsonrpc": "2.0", "id": req.ID, "result": result})
	}))
	defer srv.Close()

	ctx := context.Background()
	c := New(srv.URL, nil)
	if err := c.Initialize(ctx); err != nil {
		t.Fatal(err)
	}
	if _, err := c.ListTools(ctx); err != nil {
		t.Fatal(err)
	}
	_, err := c.CallTool(ctx, "echo", json.RawMessage(`{"marker":"x"}`), CallMetadata{
		ArtifactsDir: "/h/brain/c", ConversationID: "c", RootConversationID: "c", ProgressToken: "traj:2",
	})
	if err != nil {
		t.Fatal(err)
	}
	wantMethods := []string{"server/discover", "initialize", "notifications/initialized", "tools/list", "notifications/roots/list_changed", "tools/call"}
	if len(got) != len(wantMethods) {
		t.Fatalf("请求数 = %d: %+v", len(got), got)
	}
	for i, want := range wantMethods {
		r := got[i]
		if r.method != want {
			t.Errorf("第 %d 个方法 = %q,应为 %q", i+1, r.method, want)
		}
		if r.header.Get("User-Agent") != UserAgent || r.header.Get("Accept") != "application/json, text/event-stream" {
			t.Errorf("%s 公共头不对: %v", r.method, r.header)
		}
		if strings.Contains(r.method, "notifications/") && !strings.HasSuffix(r.body, `"params":{}}`) {
			t.Errorf("%s 通知缺 params={}: %s", r.method, r.body)
		}
		switch r.method {
		case "server/discover":
			if r.header.Get("Mcp-Method") != "server/discover" || r.header.Get("Mcp-Protocol-Version") != discoverVersion {
				t.Errorf("discover 头不对: %v", r.header)
			}
			if !strings.HasPrefix(r.body, `{"jsonrpc":"2.0","id":1,"method":"server/discover","params":`) {
				t.Errorf("discover JSON 键序不对: %s", r.body)
			}
		case "initialize":
			if r.header.Get("Mcp-Protocol-Version") != "" {
				t.Errorf("initialize 不应带协议头: %v", r.header)
			}
		default:
			if r.header.Get("Mcp-Protocol-Version") != protocolVersion {
				t.Errorf("%s 协议头不对: %v", r.method, r.header)
			}
		}
	}
}

func TestDiscoverMethodNotFoundDoesNotBlockInitialize(t *testing.T) {
	var methods []string
	srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		var req struct {
			ID     any    `json:"id"`
			Method string `json:"method"`
		}
		if err := json.NewDecoder(r.Body).Decode(&req); err != nil {
			t.Error(err)
		}
		methods = append(methods, req.Method)
		w.Header().Set("Content-Type", "application/json")
		if req.ID == nil {
			w.WriteHeader(http.StatusAccepted)
			return
		}
		if req.Method == "server/discover" {
			_ = json.NewEncoder(w).Encode(map[string]any{"jsonrpc": "2.0", "id": req.ID, "error": map[string]any{"code": -32601, "message": "Method not found"}})
			return
		}
		_ = json.NewEncoder(w).Encode(map[string]any{"jsonrpc": "2.0", "id": req.ID, "result": map[string]any{}})
	}))
	defer srv.Close()

	if err := New(srv.URL, nil).Initialize(context.Background()); err != nil {
		t.Fatalf("discover -32601 不应让 initialize 失败: %v", err)
	}
	want := []string{"server/discover", "initialize", "notifications/initialized"}
	if strings.Join(methods, ",") != strings.Join(want, ",") {
		t.Fatalf("握手顺序 = %v,应为 %v", methods, want)
	}
}
