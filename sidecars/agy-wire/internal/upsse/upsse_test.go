package upsse

import (
	"io"
	"strings"
	"testing"
)

// 结构取自线上抓包报告 C 节的样例(字符串值已替换)。
const sample = `data: {"response":{"candidates":[{"content":{"role":"model","parts":[{"thought":true,"text":"thinking..."}]}}],"usageMetadata":{"promptTokenCount":162116,"totalTokenCount":162280,"cachedContentTokenCount":161241,"thoughtsTokenCount":164},"modelVersion":"gemini-3.8-flash","responseId":"r1"},"traceId":"t1","metadata":{}}

data: {"response":{"candidates":[{"content":{"role":"model","parts":[{"thoughtSignature":"SIG","functionCall":{"name":"run_command","args":{"command":"ls","toolSummary":"list"},"id":"call_1"}}]}}],"usageMetadata":{"promptTokenCount":162116,"candidatesTokenCount":488,"totalTokenCount":162768,"cachedContentTokenCount":161241,"thoughtsTokenCount":164},"modelVersion":"gemini-3.8-flash","responseId":"r1"},"traceId":"t1","metadata":{}}

data: {"response":{"candidates":[{"content":{"role":"model","parts":[{"text":""}]},"finishReason":"STOP"}],"usageMetadata":{"promptTokenCount":166075,"candidatesTokenCount":494,"totalTokenCount":166733,"cachedContentTokenCount":161241,"thoughtsTokenCount":164},"modelVersion":"gemini-3.8-flash","responseId":"r1"},"traceId":"t1","metadata":{}}

`

func TestReaderUnwrapsResponseEnvelope(t *testing.T) {
	r := NewReader(strings.NewReader(sample))
	var chunks []*Chunk
	for {
		c, err := r.Next()
		if err == io.EOF {
			break
		}
		if err != nil {
			t.Fatal(err)
		}
		chunks = append(chunks, c)
	}
	if len(chunks) != 3 {
		t.Fatalf("帧数 %d", len(chunks))
	}
	if !chunks[0].Parts[0].Thought || chunks[0].Parts[0].Text != "thinking..." {
		t.Fatal("思考帧解析错误")
	}
	fc := chunks[1].Parts[0].FunctionCall
	if fc == nil || fc.Name != "run_command" || fc.ID != "call_1" || chunks[1].Parts[0].ThoughtSignature != "SIG" {
		t.Fatal("工具调用帧解析错误")
	}
	last := chunks[2]
	if last.FinishReason != "STOP" || last.Usage.PromptTokenCount != 166075 || last.Usage.CachedContentTokenCount != 161241 {
		t.Fatalf("收尾帧解析错误 %+v", last)
	}
	if last.TraceID != "t1" {
		t.Fatal("traceId 丢失")
	}
}

func TestParseChunkBareGemini(t *testing.T) {
	c, err := ParseChunk([]byte(`{"candidates":[{"content":{"role":"model","parts":[{"text":"hi"}]}}]}`))
	if err != nil || c.Parts[0].Text != "hi" {
		t.Fatalf("裸 Gemini 兜底失败: %v", err)
	}
}
