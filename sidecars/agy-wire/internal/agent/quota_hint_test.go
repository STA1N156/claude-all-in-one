package agent

import (
	"bytes"
	"io"
	"net/http"
	"strings"
	"testing"
)

// 2026-11-19 线上原文(实验号 5 小时窗口用完):重置时刻和模型要带回网关。
const quotaExhausted429 = `{ "error": { "code": 429, "message": "Individual quota reached. Please upgrade your subscription to increase your limits. Resets in 1h17m52s.", "status": "RESOURCE_EXHAUSTED", "details": [ { "@type": "type.googleapis.com/google.rpc.ErrorInfo", "reason": "QUOTA_EXHAUSTED", "domain": "cloudcode-pa.googleapis.com", "metadata": { "uiMessage": "true", "model": "gemini-4-neon-xhigh", "quotaResetDelay": "1h17m52.007092782s", "quotaResetTimeStamp": "2026-11-19T10:57:37Z" } }, { "@type": "type.googleapis.com/google.rpc.RetryInfo", "retryDelay": "4672.007092782s" } ] } }`

func TestParseAPIErrorQuotaMetadata(t *testing.T) {
	resp := &http.Response{StatusCode: 429, Header: http.Header{}, Body: io.NopCloser(bytes.NewBufferString(quotaExhausted429))}
	e := parseAPIError(resp)
	if e.Reason != "QUOTA_EXHAUSTED" || e.QuotaResetAt != "2026-11-19T10:57:37Z" || e.QuotaModel != "gemini-4-neon-xhigh" {
		t.Fatalf("解析不对: reason=%q reset=%q model=%q", e.Reason, e.QuotaResetAt, e.QuotaModel)
	}
	if e.Retryable() {
		t.Fatal("硬额度不应重试")
	}
	if h := e.GatewayHint(); h != " [quotaResetTimeStamp=2026-11-19T10:57:37Z model=gemini-4-neon-xhigh]" {
		t.Fatalf("网关提示不对: %q", h)
	}
	if strings.Contains(e.Error(), "quotaResetTimeStamp") {
		t.Fatal("Error() 是流给客户端的原文,不能夹带网关提示")
	}
}

func TestGatewayHintEmptyWithoutQuotaMetadata(t *testing.T) {
	resp := &http.Response{StatusCode: 503, Header: http.Header{}, Body: io.NopCloser(bytes.NewBufferString(`{"error":{"code":503,"message":"x","status":"UNAVAILABLE"}}`))}
	if h := parseAPIError(resp).GatewayHint(); h != "" {
		t.Fatalf("非额度错误不应带提示: %q", h)
	}
}
