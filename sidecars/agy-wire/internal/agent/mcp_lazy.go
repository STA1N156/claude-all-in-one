package agent

import (
	"bytes"
	"encoding/json"
	"fmt"
	"os"
	"path/filepath"

	"agywire/internal/schema"
)

func parseLazyMCPCall(raw json.RawMessage, server string, tools []schema.MCPTool) (string, json.RawMessage, error) {
	var args struct {
		ServerName string          `json:"ServerName"`
		ToolName   string          `json:"ToolName"`
		Arguments  json.RawMessage `json:"Arguments"`
	}
	if err := json.Unmarshal(raw, &args); err != nil {
		return "", nil, err
	}
	if args.ServerName != server || !toolDeclared(args.ToolName, tools) {
		return "", nil, fmt.Errorf("MCP tool %s/%s is not available", args.ServerName, args.ToolName)
	}
	if len(args.Arguments) == 0 {
		args.Arguments = json.RawMessage("{}")
	}
	if trimmed := bytes.TrimSpace(args.Arguments); len(trimmed) == 0 || trimmed[0] != '{' {
		return "", nil, fmt.Errorf("MCP tool Arguments must be an object")
	}
	return args.ToolName, args.Arguments, nil
}

func mcpServerEager(eager []string, original, registered string) bool {
	for _, name := range eager {
		if name == original || name == registered {
			return true
		}
	}
	return false
}

func (d *Daemon) writeLazyMCPToolSchemas(server string, tools []schema.MCPTool) error {
	if !validPathComponent(server) {
		return fmt.Errorf("MCP 服务器名含非法路径字符")
	}
	for _, tool := range tools {
		if !validPathComponent(tool.Name) {
			return fmt.Errorf("MCP 工具名 %q 含非法路径字符", tool.Name)
		}
	}
	dir := filepath.Join(d.home, ".gemini", "antigravity-cli", "mcp", server)
	if err := os.MkdirAll(dir, 0o700); err != nil {
		return err
	}
	for _, tool := range tools {
		raw := tool.InputSchema
		if len(raw) == 0 {
			raw = json.RawMessage(`{"type":"object"}`)
		}
		if err := os.WriteFile(filepath.Join(dir, tool.Name+".json"), raw, 0o600); err != nil {
			return err
		}
	}
	return nil
}
