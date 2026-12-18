// Package mcpc 实现 agy 1.6.0 的 Streamable-HTTP MCP 客户端握手与工具调用。
package mcpc

import (
	"bytes"
	"context"
	"encoding/json"
	"fmt"
	"log"
	"net/http"
	"sync/atomic"
	"time"

	"agywire/internal/schema"
)

// CallTimeout 照 agy:MCP 工具调用 3 分钟超时(golden 录到 "timed out after 3m0s")。
const CallTimeout = 3 * time.Minute

const (
	UserAgent         = "antigravity-client/1.6.0"
	protocolVersion   = "2025-11-25"
	discoverVersion   = "2026-07-28"
	clientInfoName    = "antigravity-client"
	clientInfoVersion = "v1.0.0"
)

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

type rpcRequest struct {
	JSONRPC string `json:"jsonrpc"`
	ID      int64  `json:"id"`
	Method  string `json:"method"`
	Params  any    `json:"params"`
}

type rpcNotification struct {
	JSONRPC string `json:"jsonrpc"`
	Method  string `json:"method"`
	Params  any    `json:"params"`
}

func (c *Client) request(ctx context.Context, body []byte, method string) (*http.Request, error) {
	req, err := http.NewRequestWithContext(ctx, "POST", c.URL, bytes.NewReader(body))
	if err != nil {
		return nil, err
	}
	req.Header.Set("User-Agent", UserAgent)
	req.Header.Set("Accept", "application/json, text/event-stream")
	req.Header.Set("Content-Type", "application/json")
	switch method {
	case "server/discover":
		req.Header.Set("Mcp-Method", method)
		req.Header.Set("Mcp-Protocol-Version", discoverVersion)
	case "initialize":
	default:
		req.Header.Set("Mcp-Protocol-Version", protocolVersion)
	}
	for k, v := range c.Headers {
		req.Header.Set(k, v)
	}
	return req, nil
}

func (c *Client) call(ctx context.Context, method string, params any) (json.RawMessage, error) {
	id := c.id.Add(1)
	body, _ := json.Marshal(rpcRequest{JSONRPC: "2.0", ID: id, Method: method, Params: params})
	req, err := c.request(ctx, body, method)
	if err != nil {
		return nil, err
	}
	resp, err := c.hc.Do(req)
	if err != nil {
		return nil, fmt.Errorf("calling %q: %w", method, err)
	}
	defer resp.Body.Close()
	var r rpcResp
	// 错误文本会原样写进发往谷歌的 functionResponse.error,必须与官方一致,不带错误码。
	if err := json.NewDecoder(resp.Body).Decode(&r); err != nil {
		return nil, fmt.Errorf("calling %q: %w", method, err)
	}
	if r.Error != nil {
		return nil, fmt.Errorf("calling %q: %s", method, r.Error.Message)
	}
	return r.Result, nil
}

func (c *Client) notify(ctx context.Context, method string) {
	body, _ := json.Marshal(rpcNotification{JSONRPC: "2.0", Method: method, Params: map[string]any{}})
	req, err := c.request(ctx, body, method)
	if err != nil {
		return
	}
	if resp, err := c.hc.Do(req); err == nil {
		resp.Body.Close()
	}
}

type clientInfo struct {
	Name    string `json:"name"`
	Version string `json:"version"`
}

type clientCapabilities struct {
	Elicitation struct {
		Form map[string]any `json:"form"`
		URL  map[string]any `json:"url"`
	} `json:"elicitation"`
	Roots struct {
		ListChanged bool `json:"listChanged"`
	} `json:"roots"`
}

func capabilities() clientCapabilities {
	var c clientCapabilities
	c.Elicitation.Form = map[string]any{}
	c.Elicitation.URL = map[string]any{}
	c.Roots.ListChanged = true
	return c
}

// Initialize 完成 discover → initialize → notifications/initialized 握手。
func (c *Client) Initialize(ctx context.Context) error {
	_, err := c.call(ctx, "server/discover", struct {
		Meta struct {
			Capabilities    clientCapabilities `json:"io.modelcontextprotocol/clientCapabilities"`
			ClientInfo      clientInfo         `json:"io.modelcontextprotocol/clientInfo"`
			ProtocolVersion string             `json:"io.modelcontextprotocol/protocolVersion"`
		} `json:"_meta"`
	}{
		Meta: struct {
			Capabilities    clientCapabilities `json:"io.modelcontextprotocol/clientCapabilities"`
			ClientInfo      clientInfo         `json:"io.modelcontextprotocol/clientInfo"`
			ProtocolVersion string             `json:"io.modelcontextprotocol/protocolVersion"`
		}{
			Capabilities: capabilities(), ClientInfo: clientInfo{Name: clientInfoName, Version: clientInfoVersion}, ProtocolVersion: discoverVersion,
		},
	})
	if err != nil {
		log.Printf("MCP server/discover 失败,继续 initialize: %v", err)
	}
	_, err = c.call(ctx, "initialize", struct {
		ClientInfo      clientInfo         `json:"clientInfo"`
		ProtocolVersion string             `json:"protocolVersion"`
		Capabilities    clientCapabilities `json:"capabilities"`
	}{
		ClientInfo: clientInfo{Name: clientInfoName, Version: clientInfoVersion}, ProtocolVersion: protocolVersion, Capabilities: capabilities(),
	})
	if err != nil {
		return err
	}
	c.notify(ctx, "notifications/initialized")
	return nil
}

// ListTools 取工具清单,成功后发出 roots/list_changed。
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
	c.notify(ctx, "notifications/roots/list_changed")
	return r.Tools, nil
}

// Content 是 tools/call 结果中的一个内容块。
type Content struct {
	Type     string `json:"type"`
	Text     string `json:"text,omitempty"`
	Data     string `json:"data,omitempty"`
	MimeType string `json:"mimeType,omitempty"`
}

// CallResult 是 tools/call 的结果。结果 _meta 不透传。
type CallResult struct {
	Content []Content `json:"content"`
	IsError bool      `json:"isError"`
}

// CallMetadata 是 agy 在 tools/call 的 _meta 中附带的本会话信息。
type CallMetadata struct {
	ArtifactsDir       string
	ConversationID     string
	RootConversationID string
	ProgressToken      string
}

// CallTool 调用工具(3 分钟超时,同 agy)。
func (c *Client) CallTool(ctx context.Context, name string, args json.RawMessage, meta CallMetadata) (*CallResult, error) {
	ctx, cancel := context.WithTimeout(ctx, CallTimeout)
	defer cancel()
	if len(args) == 0 {
		args = json.RawMessage("{}")
	}
	params := struct {
		Meta struct {
			ArtifactsDir       string `json:"antigravity.google/artifacts_dir"`
			ConversationID     string `json:"antigravity.google/conversation_id"`
			RootConversationID string `json:"antigravity.google/root_conversation_id"`
			ProgressToken      string `json:"progressToken"`
		} `json:"_meta"`
		Name      string          `json:"name"`
		Arguments json.RawMessage `json:"arguments"`
	}{Name: name, Arguments: args}
	params.Meta.ArtifactsDir = meta.ArtifactsDir
	params.Meta.ConversationID = meta.ConversationID
	params.Meta.RootConversationID = meta.RootConversationID
	params.Meta.ProgressToken = meta.ProgressToken
	raw, err := c.call(ctx, "tools/call", params)
	if err != nil {
		return nil, err
	}
	var r CallResult
	if err := json.Unmarshal(raw, &r); err != nil {
		return nil, err
	}
	return &r, nil
}
