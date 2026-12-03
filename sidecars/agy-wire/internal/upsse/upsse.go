// Package upsse 解析 CCPA streamGenerateContent?alt=sse 的回包流。
//
// 线上与 golden 抓包:每帧一行 `data: <JSON>` 后跟空行,没有 event:/id:,结尾一般没有 [DONE];
// Gemini 负载外包一层 {"response":{...},"traceId":"...","metadata":{}}。
package upsse

import (
	"bufio"
	"encoding/json"
	"fmt"
	"io"
	"strings"
)

// Part 是 Gemini content part 中本网关关心的字段。
type Part struct {
	Text             string        `json:"text,omitempty"`
	Thought          bool          `json:"thought,omitempty"`
	ThoughtSignature string        `json:"thoughtSignature,omitempty"`
	FunctionCall     *FunctionCall `json:"functionCall,omitempty"`
}

// FunctionCall 是模型发起的工具调用。
type FunctionCall struct {
	Name string          `json:"name"`
	Args json.RawMessage `json:"args"`
	ID   string          `json:"id,omitempty"`
}

// Usage 对应 usageMetadata(可在多个帧重复出现,取最后一次即为累计值)。
type Usage struct {
	PromptTokenCount        int64 `json:"promptTokenCount"`
	CandidatesTokenCount    int64 `json:"candidatesTokenCount"`
	TotalTokenCount         int64 `json:"totalTokenCount"`
	CachedContentTokenCount int64 `json:"cachedContentTokenCount"`
	ThoughtsTokenCount      int64 `json:"thoughtsTokenCount"`
}

// Chunk 是解包后的一帧。
type Chunk struct {
	Parts        []Part
	FinishReason string
	Usage        *Usage
	ModelVersion string
	ResponseID   string
	TraceID      string
}

type wireChunk struct {
	Response *struct {
		Candidates []struct {
			Content struct {
				Role  string `json:"role"`
				Parts []Part `json:"parts"`
			} `json:"content"`
			FinishReason string `json:"finishReason"`
		} `json:"candidates"`
		UsageMetadata *Usage `json:"usageMetadata"`
		ModelVersion  string `json:"modelVersion"`
		ResponseID    string `json:"responseId"`
	} `json:"response"`
	TraceID string `json:"traceId"`
}

// Reader 逐帧读取上游 SSE。
type Reader struct {
	sc *bufio.Scanner
}

// NewReader 包装上游响应体。单帧最大 16MB(长思考签名可达数十 KB)。
func NewReader(r io.Reader) *Reader {
	sc := bufio.NewScanner(r)
	sc.Buffer(make([]byte, 0, 64*1024), 16*1024*1024)
	return &Reader{sc: sc}
}

// Next 返回下一帧;流正常结束返回 io.EOF。
func (r *Reader) Next() (*Chunk, error) {
	for r.sc.Scan() {
		line := strings.TrimRight(r.sc.Text(), "\r")
		if !strings.HasPrefix(line, "data:") {
			continue
		}
		payload := strings.TrimSpace(strings.TrimPrefix(line, "data:"))
		if payload == "" || payload == "[DONE]" {
			continue
		}
		return ParseChunk([]byte(payload))
	}
	if err := r.sc.Err(); err != nil {
		return nil, err
	}
	return nil, io.EOF
}

// ParseChunk 解析一帧 JSON(外包 response 层;兼容不带外包的裸 Gemini 响应)。
func ParseChunk(b []byte) (*Chunk, error) {
	var w wireChunk
	if err := json.Unmarshal(b, &w); err != nil {
		return nil, fmt.Errorf("上游 SSE 帧不是 JSON: %w", err)
	}
	if w.Response == nil {
		// 裸 Gemini 形态兜底
		wrapped := append(append([]byte(`{"response":`), b...), '}')
		if err := json.Unmarshal(wrapped, &w); err != nil || w.Response == nil {
			return nil, fmt.Errorf("上游 SSE 帧缺 response")
		}
	}
	c := &Chunk{
		Usage:        w.Response.UsageMetadata,
		ModelVersion: w.Response.ModelVersion,
		ResponseID:   w.Response.ResponseID,
		TraceID:      w.TraceID,
	}
	if len(w.Response.Candidates) > 0 {
		cand := w.Response.Candidates[0]
		c.Parts = cand.Content.Parts
		c.FinishReason = cand.FinishReason
	}
	return c, nil
}
