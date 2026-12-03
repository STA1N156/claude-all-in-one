// Package anth 向网关(Rust gw-agy)输出 Anthropic Messages 流式事件。
//
// 事件序列:message_start → (content_block_start → content_block_delta* → content_block_stop)*
// → message_delta(stop_reason + usage) → message_stop。usage 口径与 gw-agy 现有 ACP 路径一致:
// input_tokens = prompt − cached,cache_read_input_tokens = cached,output_tokens = candidates + thoughts。
package anth

import (
	"encoding/json"
	"fmt"
	"io"
	"net/http"
)

// Usage 是 Anthropic 口径的用量。
type Usage struct {
	InputTokens              int64 `json:"input_tokens"`
	OutputTokens             int64 `json:"output_tokens"`
	CacheReadInputTokens     int64 `json:"cache_read_input_tokens"`
	CacheCreationInputTokens int64 `json:"cache_creation_input_tokens"`
}

// Emitter 逐事件写 SSE。不是并发安全的(单请求单协程写)。
type Emitter struct {
	w       io.Writer
	flusher http.Flusher
	index   int
	open    string // 当前打开的块类型:""/text/thinking
	started bool
	err     error
}

// NewEmitter 包装下游 writer。
func NewEmitter(w io.Writer) *Emitter {
	f, _ := w.(http.Flusher)
	return &Emitter{w: w, flusher: f}
}

// Err 返回第一次写失败的错误(下游断开)。
func (e *Emitter) Err() error { return e.err }

func (e *Emitter) send(event string, data any) {
	if e.err != nil {
		return
	}
	b, err := json.Marshal(data)
	if err != nil {
		e.err = err
		return
	}
	if _, err := fmt.Fprintf(e.w, "event: %s\ndata: %s\n\n", event, b); err != nil {
		e.err = err
		return
	}
	if e.flusher != nil {
		e.flusher.Flush()
	}
}

// Start 发 message_start(用量先报 0,终值在 message_delta)。
func (e *Emitter) Start(msgID, model string) {
	e.started = true
	e.send("message_start", map[string]any{
		"type": "message_start",
		"message": map[string]any{
			"id": msgID, "type": "message", "role": "assistant", "model": model,
			"content": []any{}, "stop_reason": nil, "stop_sequence": nil,
			"usage": Usage{},
		},
	})
}

func (e *Emitter) closeOpen() {
	if e.open == "" {
		return
	}
	e.send("content_block_stop", map[string]any{"type": "content_block_stop", "index": e.index})
	e.index++
	e.open = ""
}

// Thinking 追加思考文本(必要时开新块)。
func (e *Emitter) Thinking(text string) {
	if e.open != "thinking" {
		e.closeOpen()
		e.send("content_block_start", map[string]any{
			"type": "content_block_start", "index": e.index,
			"content_block": map[string]any{"type": "thinking", "thinking": "", "signature": ""},
		})
		e.open = "thinking"
	}
	if text != "" {
		e.send("content_block_delta", map[string]any{
			"type": "content_block_delta", "index": e.index,
			"delta": map[string]any{"type": "thinking_delta", "thinking": text},
		})
	}
}

// ThinkingSignature 给当前思考块补签名并收尾。
func (e *Emitter) ThinkingSignature(sig string) {
	if e.open != "thinking" {
		e.Thinking("")
	}
	e.send("content_block_delta", map[string]any{
		"type": "content_block_delta", "index": e.index,
		"delta": map[string]any{"type": "signature_delta", "signature": sig},
	})
	e.closeOpen()
}

// Text 追加正文。
func (e *Emitter) Text(text string) {
	if text == "" {
		return
	}
	if e.open != "text" {
		e.closeOpen()
		e.send("content_block_start", map[string]any{
			"type": "content_block_start", "index": e.index,
			"content_block": map[string]any{"type": "text", "text": ""},
		})
		e.open = "text"
	}
	e.send("content_block_delta", map[string]any{
		"type": "content_block_delta", "index": e.index,
		"delta": map[string]any{"type": "text_delta", "text": text},
	})
}

// ToolUse 输出一个完整的 tool_use 块(Gemini 的 functionCall 一次给全参数)。
func (e *Emitter) ToolUse(id, name string, input json.RawMessage) {
	e.closeOpen()
	if len(input) == 0 {
		input = json.RawMessage("{}")
	}
	e.send("content_block_start", map[string]any{
		"type": "content_block_start", "index": e.index,
		"content_block": map[string]any{"type": "tool_use", "id": id, "name": name, "input": map[string]any{}},
	})
	e.send("content_block_delta", map[string]any{
		"type": "content_block_delta", "index": e.index,
		"delta": map[string]any{"type": "input_json_delta", "partial_json": string(input)},
	})
	e.send("content_block_stop", map[string]any{"type": "content_block_stop", "index": e.index})
	e.index++
}

// Finish 收尾:关闭打开的块,发 message_delta + message_stop。
func (e *Emitter) Finish(stopReason string, u Usage) {
	e.closeOpen()
	e.send("message_delta", map[string]any{
		"type":  "message_delta",
		"delta": map[string]any{"stop_reason": stopReason, "stop_sequence": nil},
		"usage": u,
	})
	e.send("message_stop", map[string]any{"type": "message_stop"})
}

// Error 输出 Anthropic 风格的 error 事件(流已开始后出错时用)。
func (e *Emitter) Error(errType, msg string) {
	e.send("error", map[string]any{
		"type":  "error",
		"error": map[string]any{"type": errType, "message": msg},
	})
}

// Started 报告 message_start 是否已发出(决定出错时走 HTTP 错误还是流内 error 事件)。
func (e *Emitter) Started() bool { return e.started }
