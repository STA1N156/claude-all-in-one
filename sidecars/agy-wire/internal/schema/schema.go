// Package schema 把 MCP 工具(网关回环中转 tools/list 返回的 JSON Schema)转换成 agy 1.5.9
// 发往 CCPA 的 functionDeclaration,字节级对齐 golden。
//
// agy 的行为(golden 实测):
//   - 工具名 mcp_<server>_<tool>;描述前加 "This is a tool from the <server> MCP server.\n";
//   - 参数 schema 转成 Vertex Schema proto 再 protojson 输出:类型大写,字段按 proto 声明顺序,
//     properties 按键排序,int64 约束(minLength/minItems...)输出为字符串;
//   - 顶层注入 toolSummary 属性并追加到 required 末尾。
package schema

import (
	"bytes"
	"encoding/json"
	"fmt"
	"strings"

	"agywire/internal/pj"
)

// ToolSummaryDescription 是 agy 给每个 MCP 工具注入的 toolSummary 参数说明(原文)。
const ToolSummaryDescription = "Brief 2-5 word noun phrase describing the specific task. Capitalize like a sentence. Some examples: 'Directory analysis', 'Web search', 'Git status check', 'Test execution', 'Code search'."

// MCPTool 是 MCP tools/list 返回的单个工具。
type MCPTool struct {
	Name        string          `json:"name"`
	Description string          `json:"description"`
	InputSchema json.RawMessage `json:"inputSchema"`
}

// DeclName 返回 agy 给 MCP 工具起的原生工具名。
func DeclName(server, tool string) string { return "mcp_" + server + "_" + tool }

// WriteToolElement 写一个 {"functionDeclarations":[{name,description,parameters}]} 元素(1.5.11 的每工具一包装)。
func WriteToolElement(w *pj.Buf, server string, t MCPTool) error {
	w.ObjStart().Key("functionDeclarations").ArrStart()
	if err := WriteToolDecl(w, server, t); err != nil {
		return err
	}
	w.ArrEnd().ObjEnd()
	return nil
}

// WriteToolDecl 只写声明对象 {name,description,parameters}(1.5.18 所有工具共用一个包装)。
func WriteToolDecl(w *pj.Buf, server string, t MCPTool) error {
	var root map[string]any
	if len(t.InputSchema) > 0 {
		dec := json.NewDecoder(bytes.NewReader(t.InputSchema))
		dec.UseNumber()
		if err := dec.Decode(&root); err != nil {
			return fmt.Errorf("工具 %s 的 inputSchema 不是对象: %w", t.Name, err)
		}
	}
	if root == nil {
		root = map[string]any{"type": "object"}
	}
	root = withToolSummary(root)
	w.ObjStart()
	w.Key("name").Str(DeclName(server, t.Name))
	w.Key("description").Str("This is a tool from the " + server + " MCP server.\n" + t.Description)
	w.Key("parameters")
	if err := writeSchema(w, root); err != nil {
		return fmt.Errorf("工具 %s: %w", t.Name, err)
	}
	w.ObjEnd()
	return nil
}

// withToolSummary 返回注入了 toolSummary 的新顶层 schema(不改原对象)。
func withToolSummary(root map[string]any) map[string]any {
	out := make(map[string]any, len(root)+2)
	for k, v := range root {
		out[k] = v
	}
	props := map[string]any{}
	if p, ok := root["properties"].(map[string]any); ok {
		for k, v := range p {
			props[k] = v
		}
	}
	props["toolSummary"] = map[string]any{"type": "string", "description": ToolSummaryDescription}
	out["properties"] = props
	var req []any
	if r, ok := root["required"].([]any); ok {
		req = append(req, r...)
	}
	out["required"] = append(req, "toolSummary")
	if _, ok := out["type"]; !ok {
		out["type"] = "object"
	}
	return out
}

// protoOrder 是 Vertex AI Schema proto 的字段声明顺序(protojson 按此顺序输出)。
var protoOrder = []string{
	"type", "format", "title", "description", "nullable", "default", "items",
	"minItems", "maxItems", "enum", "properties", "propertyOrdering", "required",
	"minProperties", "maxProperties", "minimum", "maximum", "minLength", "maxLength",
	"pattern", "example", "anyOf", "additionalProperties", "ref", "defs",
}

var int64Fields = map[string]bool{
	"minItems": true, "maxItems": true, "minProperties": true, "maxProperties": true,
	"minLength": true, "maxLength": true,
}

func writeSchema(w *pj.Buf, s map[string]any) error {
	w.ObjStart()
	for _, k := range protoOrder {
		v, ok := s[k]
		if !ok || v == nil {
			continue
		}
		switch k {
		case "type":
			t, ok := v.(string)
			if !ok {
				return fmt.Errorf("type 不是字符串: %v", v)
			}
			w.Key("type").Str(strings.ToUpper(t))
		case "format", "title", "description", "pattern", "ref":
			if str, ok := v.(string); ok && str != "" {
				w.Key(k).Str(str)
			}
		case "nullable":
			if b, ok := v.(bool); ok && b {
				w.Key(k).Bool(true)
			}
		case "default", "example":
			w.Key(k)
			WriteValue(w, v)
		case "items":
			if m, ok := v.(map[string]any); ok {
				w.Key(k)
				if err := writeSchema(w, m); err != nil {
					return err
				}
			}
		case "properties", "defs":
			m, ok := v.(map[string]any)
			if !ok {
				continue
			}
			w.Key(k).ObjStart()
			for _, pk := range pj.SortedKeys(m) {
				sub, ok := m[pk].(map[string]any)
				if !ok {
					continue
				}
				w.Key(pk)
				if err := writeSchema(w, sub); err != nil {
					return err
				}
			}
			w.ObjEnd()
		case "anyOf":
			arr, ok := v.([]any)
			if !ok {
				continue
			}
			w.Key(k).ArrStart()
			for _, it := range arr {
				if m, ok := it.(map[string]any); ok {
					if err := writeSchema(w, m); err != nil {
						return err
					}
				}
			}
			w.ArrEnd()
		case "enum", "required", "propertyOrdering":
			arr, ok := v.([]any)
			if !ok {
				continue
			}
			w.Key(k).ArrStart()
			for _, it := range arr {
				w.Str(fmt.Sprint(it))
			}
			w.ArrEnd()
		case "minimum", "maximum":
			// proto3 无 presence 的 double:0 值不输出(golden:minimum 0 被省略)
			if f, ok := toFloat(v); ok && f != 0 {
				w.Key(k).Double(f)
			}
		case "additionalProperties":
			// Vertex 的 additionalProperties 是 google.protobuf.Value
			w.Key(k)
			WriteValue(w, v)
		default:
			if int64Fields[k] {
				if f, ok := toFloat(v); ok && f != 0 {
					w.Key(k).Int64(int64(f))
				}
			}
		}
	}
	w.ObjEnd()
	return nil
}

func toFloat(v any) (float64, bool) {
	switch n := v.(type) {
	case json.Number:
		f, err := n.Float64()
		return f, err == nil
	case float64:
		return n, true
	}
	return 0, false
}

// WriteValue 按 google.protobuf.Value 的 protojson 规则写任意 JSON 值(数字一律 double)。
func WriteValue(w *pj.Buf, v any) {
	switch x := v.(type) {
	case nil:
		w.Raw([]byte("null"))
	case bool:
		w.Bool(x)
	case string:
		w.Str(x)
	case json.Number:
		f, _ := x.Float64()
		w.Double(f)
	case float64:
		w.Double(x)
	case []any:
		w.ArrStart()
		for _, it := range x {
			WriteValue(w, it)
		}
		w.ArrEnd()
	case map[string]any:
		w.ObjStart()
		for _, k := range pj.SortedKeys(x) {
			w.Key(k)
			WriteValue(w, x[k])
		}
		w.ObjEnd()
	}
}
