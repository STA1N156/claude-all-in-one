package agent

import (
	"bytes"
	"compress/gzip"
	"context"
	"encoding/json"
	"fmt"
	"io"
	"math/rand"
	"net/http"
	"strconv"
	"strings"
	"time"

	"agywire/internal/transport"
	"agywire/internal/upsse"
)

// Endpoint 是 agy 默认的 Cloud Code PA 主机(--cloud_code_endpoint 缺省值)。
const Endpoint = "https://daily-cloudcode-pa.googleapis.com"

// APIError 是 Google 返回的错误(google.rpc.Status 形态)。
type APIError struct {
	HTTPStatus int
	Status     string // 如 RESOURCE_EXHAUSTED
	Message    string
	Reason     string        // ErrorInfo.reason
	RetryDelay time.Duration // RetryInfo.retryDelay
	RetryAfter time.Duration // HTTP Retry-After
	Raw        string        // 原始错误体(谷歌错误 JSON,诊断日志用)
	// 额度类 429 的 ErrorInfo.metadata:额度重置时刻(RFC3339,如 2026-11-19T10:57:37Z)与触发的模型。
	QuotaResetAt string
	QuotaModel   string
	// 重试用尽时附给网关(网关 gw-agy prompt_suspect 据此判「通用 429 撞满一轮」,2026-11-29):
	// GenericRun = 结尾连续的通用 429 次数(带 reason / 重试提示的、夹在中间的别的错误都会打断);
	// GuardHeld = 本号这个模型正处在真限流期(最近有「通用 429 后恢复」),内容判定被护栏按住。
	GenericRun int
	GuardHeld  bool
}

// GatewayHint 附在回给网关的错误文案末尾,让网关按真实重置时刻冷却、按模型判断是哪个额度池,
// 而不是把 5 小时窗口用完当成额度永久耗尽(2026-11-19 suancuanquietghynh)。
// 不进 Error():ACP 会话里流给客户端的「⚠ API error」原文要与真 agy 一致。
func (e *APIError) GatewayHint() string {
	hint := ""
	if e.QuotaResetAt != "" || e.QuotaModel != "" {
		hint = fmt.Sprintf(" [quotaResetTimeStamp=%s model=%s]", e.QuotaResetAt, e.QuotaModel)
	}
	if e.GenericRun > 0 {
		hint += fmt.Sprintf(" [generic=%d]", e.GenericRun)
	}
	if e.GuardHeld {
		hint += " [guard=recovered]"
	}
	return hint
}

func (e *APIError) Error() string {
	return fmt.Sprintf("%s (code %d): %s", e.Status, e.HTTPStatus, e.Message)
}

// Retryable 照二进制分析:429/502/503/504 与容量类可重试;硬额度 / 付费类不重试;401/403/400/500 不重试。
func (e *APIError) Retryable() bool {
	switch e.Reason {
	case "MONETIZATION_DENIED", "INSUFFICIENT_G1_CREDITS_BALANCE", "QUOTA_EXHAUSTED", PromptBlockedStatus:
		return false
	}
	if e.HTTPStatus == 429 && (strings.Contains(strings.ToLower(e.Message), "third-party quota reached") || strings.Contains(strings.ToLower(e.Raw), "third-party quota reached")) {
		return false
	}
	switch e.HTTPStatus {
	case 429, 502, 503, 504:
		return true
	}
	return false
}

func parseAPIError(resp *http.Response) *APIError {
	body, _ := io.ReadAll(io.LimitReader(resp.Body, 1<<20))
	e := &APIError{HTTPStatus: resp.StatusCode, Status: http.StatusText(resp.StatusCode), Message: strings.TrimSpace(string(body)), Raw: string(body)}
	var w struct {
		Error struct {
			Code    int    `json:"code"`
			Message string `json:"message"`
			Status  string `json:"status"`
			Details []struct {
				Type       string            `json:"@type"`
				Reason     string            `json:"reason"`
				RetryDelay string            `json:"retryDelay"`
				Metadata   map[string]string `json:"metadata"`
			} `json:"details"`
		} `json:"error"`
	}
	if json.Unmarshal(body, &w) == nil && w.Error.Status != "" {
		e.Status, e.Message = w.Error.Status, w.Error.Message
		for _, d := range w.Error.Details {
			if d.Reason != "" {
				e.Reason = d.Reason
			}
			if v := d.Metadata["quotaResetTimeStamp"]; v != "" {
				e.QuotaResetAt = v
			}
			if v := d.Metadata["model"]; v != "" {
				e.QuotaModel = v
			}
			if d.RetryDelay != "" {
				if dur, err := time.ParseDuration(d.RetryDelay); err == nil {
					e.RetryDelay = dur
				}
			}
		}
	}
	if ra := resp.Header.Get("Retry-After"); ra != "" {
		if secs, err := strconv.Atoi(ra); err == nil {
			e.RetryAfter = time.Duration(secs) * time.Second
		}
	}
	return e
}

// 重试参数:二进制里 max_sleep_duration_ms 缺省 60s,RandExpBackoff 带抖动;线上观测首轮约 4s、
// 之后约 7s、14s…… 整体约 2.5 分钟放弃。
const (
	retryInitial    = 4 * time.Second
	retryMultiplier = 1.8
	retryMax        = 60 * time.Second
	retryMaxRetries = 6
)

func backoff(attempt int) time.Duration {
	d := float64(retryInitial)
	for i := 1; i < attempt; i++ {
		d *= retryMultiplier
	}
	if d > float64(retryMax) {
		d = float64(retryMax)
	}
	// ±15% 抖动
	d *= 0.85 + 0.3*rand.Float64()
	return time.Duration(d)
}

func gzipGenerateBody(body []byte) ([]byte, error) {
	var out bytes.Buffer
	zw := gzip.NewWriter(&out)
	if _, err := zw.Write(body); err != nil {
		return nil, err
	}
	if err := zw.Close(); err != nil {
		return nil, err
	}
	return out.Bytes(), nil
}

// streamGenerate 发一次 streamGenerateContent,返回上游 SSE 读取器(调用方负责关闭 body)。
func (d *Daemon) streamGenerate(ctx context.Context, body []byte) (*upsse.Reader, io.Closer, error) {
	compressed, err := gzipGenerateBody(body)
	if err != nil {
		return nil, nil, err
	}
	token, err := d.tokens.AccessToken()
	if err != nil {
		return nil, nil, err
	}
	client, err := d.client()
	if err != nil {
		return nil, nil, err
	}
	// 照 agy 1.5.10 起的 sendStreamRequestWithIdleTimeout:发请求前起 600s 空闲计时,读到数据就重置。
	resp, err := transport.DoStream(ctx, client, transport.Spec{
		Method: "POST", URL: Endpoint + "/v1internal:streamGenerateContent?alt=sse",
		// 1.6.0:生成请求统一 gzip,Content-Length 是压缩后的字节数。
		Body: compressed, Mode: transport.BodyLength, BearerToken: token,
		UserAgent: transport.UserAgent, ContentType: "application/json", ContentEncoding: "gzip",
		AccountTrack: d.tokens.AccountTrack(),
	}, transport.StreamIdleTimeout)
	if err != nil {
		return nil, nil, err
	}
	if resp.StatusCode != http.StatusOK {
		defer resp.Body.Close()
		return nil, nil, parseAPIError(resp)
	}
	return upsse.NewReader(resp.Body), resp.Body, nil
}

// controlCall 发一个控制面请求(Content-Length 形态),返回响应体。
func (d *Daemon) controlCall(ctx context.Context, method, url string, body []byte, withUA bool) ([]byte, int, error) {
	ctx, cancel := context.WithTimeout(ctx, controlCallTimeout)
	defer cancel()
	// 请求结束(成功、出错、连不上)也算「已写出」:连接建不起来时 WroteRequest 永远不触发,
	// 等这个信号的一方(启动序列、目录刷新)不能每步白等满 sentWaitMax。真正写出的信号先到就先放行。
	defer markSent(ctx)
	if d.testCtrl != nil {
		return d.testCtrl(method, url, body)
	}
	token, err := d.tokens.AccessToken()
	if err != nil {
		return nil, 0, err
	}
	client, err := d.client()
	if err != nil {
		return nil, 0, err
	}
	spec := transport.Spec{Method: method, URL: url, BearerToken: token}
	if withUA {
		// 官方 1.5.30:带 antigravity UA 的请求(daily-cloudcode-pa、aicode fetchConfig)对 unified 令牌
		// 加 X-Aicode-Account-Track;userinfo 等 Go 默认 UA 的请求不带
		spec.UserAgent = transport.UserAgent
		spec.AccountTrack = d.tokens.AccountTrack()
	}
	if body != nil {
		spec.Body, spec.Mode, spec.ContentType = body, transport.BodyLength, "application/json"
	}
	req, err := transport.Build(withSentTrace(ctx), spec)
	if err != nil {
		return nil, 0, err
	}
	resp, err := client.Do(req)
	if err != nil {
		return nil, 0, err
	}
	defer resp.Body.Close()
	b, err := io.ReadAll(io.LimitReader(resp.Body, 32<<20))
	return b, resp.StatusCode, err
}
