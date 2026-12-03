// Package mcpc 是一个最小的 Streamable-HTTP MCP 客户端,只对接网关的回环 MCP 中转
// (crates/gw-agy/src/mcp_bridge.rs):initialize / tools/list / tools/call。
// 这条连接只走 127.0.0.1,Google 看不到,所以只求功能等价,不求字节一致。
package mcpc

import (
	"bytes"
	"context"
	"encoding/json"
	"fmt"
	"net/http"
	"sync/atomic"
	"time"

	"agywire/internal/schema"
)

// CallTimeout 照 agy:MCP 工具调用 3 分钟超时(golden 录到 "timed out after 3m0s")。
const CallTimeout = 3 * time.Minute

// Client 对应一个 MCP 服务器。
type Client struct {
	URL     string
	Headers map[string]string
	hc      *http.Client
	id      atomic.Int64
}

// New 创建客户端。回环连接不走任何代理。
func New(url string, headers map[string]string) *Client {
	return &Client{URL: url, Headers: headers, hc: &http.Client{Transport: &http.Transport{Proxy: nil}}}
}

type rpcResp struct {
	Result json.RawMessage `json:"result"`
	Error  *struct {
		Code    int    `json:"code"`
		Message string `json:"message"`
	} `json:"error"`
}

func (c *Client) call(ctx context.Context, method string, params any) (json.RawMessage, error) {
	id := c.id.Add(1)
	body, _ := json.Marshal(map[string]any{"jsonrpc": "2.0", "id": id, "method": method, "params": params})
	req, err := http.NewRequestWithContext(ctx, "POST", c.URL, bytes.NewReader(body))
	if err != nil {
		return nil, err
	}
	req.Header.Set("Content-Type", "application/json")
	req.Header.Set("Accept", "application/json, text/event-stream")
	for k, v := range c.Headers {
		req.Header.Set(k, v)
	}
	resp, err := c.hc.Do(req)
	if err != nil {
		return nil, err
	}
	defer resp.Body.Close()
	var r rpcResp
	if err := json.NewDecoder(resp.Body).Decode(&r); err != nil {
		return nil, fmt.Errorf("MCP %s 回包解析失败(HTTP %d): %w", method, resp.StatusCode, err)
	}
	if r.Error != nil {
		return nil, fmt.Errorf("MCP %s 错误 %d: %s", method, r.Error.Code, r.Error.Message)
	}
	return r.Result, nil
}

func (c *Client) notify(ctx context.Context, method string) {
	body, _ := json.Marshal(map[string]any{"jsonrpc": "2.0", "method": method})
	req, err := http.NewRequestWithContext(ctx, "POST", c.URL, bytes.NewReader(body))
	if err != nil {
		return
	}
	req.Header.Set("Content-Type", "application/json")
	if resp, err := c.hc.Do(req); err == nil {
		resp.Body.Close()
	}
}

// Initialize 完成 MCP 握手。
func (c *Client) Initialize(ctx context.Context) error {
	_, err := c.call(ctx, "initialize", map[string]any{
		"protocolVersion": "2024-11-05",
		"capabilities":    map[string]any{},
		"clientInfo":      map[string]any{"name": "antigravity", "version": "1.5.22"},
	})
	if err != nil {
		return err
	}
	c.notify(ctx, "notifications/initialized")
	return nil
}

// ListTools 取工具清单。
func (c *Client) ListTools(ctx context.Context) ([]schema.MCPTool, error) {
	raw, err := c.call(ctx, "tools/list", map[string]any{})
	if err != nil {
		return nil, err
	}
	var r struct {
		Tools []schema.MCPTool `json:"tools"`
	}
	if err := json.Unmarshal(raw, &r); err != nil {
		return nil, err
	}
	return r.Tools, nil
}

// Content 是 tools/call 结果中的一个内容块。
type Content struct {
	Type     string `json:"type"`
	Text     string `json:"text,omitempty"`
	Data     string `json:"data,omitempty"`
	MimeType string `json:"mimeType,omitempty"`
}

// CallResult 是 tools/call 的结果。
type CallResult struct {
	Content []Content `json:"content"`
	IsError bool      `json:"isError"`
}

// CallTool 调用工具(3 分钟超时,同 agy)。超时返回 ctx 错误,由调用方按 agy 文案写入 functionResponse。
func (c *Client) CallTool(ctx context.Context, name string, args json.RawMessage) (*CallResult, error) {
	ctx, cancel := context.WithTimeout(ctx, CallTimeout)
	defer cancel()
	if len(args) == 0 {
		args = json.RawMessage("{}")
	}
	raw, err := c.call(ctx, "tools/call", map[string]any{"name": name, "arguments": args})
	if err != nil {
		return nil, err
	}
	var r CallResult
	if err := json.Unmarshal(raw, &r); err != nil {
		return nil, err
	}
	return &r, nil
}
