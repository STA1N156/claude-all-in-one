package agent

import (
	"context"
	"encoding/json"
	"errors"
	"io"
	"strings"
	"testing"
	"time"

	"agywire/internal/acp"
)

const pbModel = "gemini-4-carbon-high"

// tool schema 里带字符串值的 "model":"..."(default),验证只取顶层那个。
func pbBody(model string) []byte {
	return []byte(`{"project":"p","requestId":"agent/1","request":{"contents":[{"role":"user","parts":[{"text":"x"}]}],` +
		`"tools":[{"functionDeclarations":[{"name":"t","parameters":{"type":"object","properties":{"m":{"type":"string","default":"x"},` +
		`"model":"gemini-4-neon-low"}}}]}]},"model":"` + model + `","userAgent":"antigravity","requestType":"agent"}`)
}

func genericExhausted() *APIError {
	return &APIError{HTTPStatus: 429, Status: "RESOURCE_EXHAUSTED", Message: "Resource has been exhausted (e.g. check quota)."}
}

func pbDaemon(gen func(body []byte) (*genResult, error)) *Daemon {
	return &Daemon{ctx: context.Background(), conn: acp.NewConn(io.Discard),
		testGenRetry: gen, testBackoff: func(int) time.Duration { return 0 }}
}

func TestBodyModel(t *testing.T) {
	if got := bodyModel(pbBody(pbModel)); got != pbModel {
		t.Fatalf("bodyModel = %q", got)
	}
	if got := bodyModel([]byte(`{"request":{}}`)); got != "" {
		t.Fatalf("无 model 应为空,得 %q", got)
	}
}

func TestIsGenericExhausted(t *testing.T) {
	if !isGenericExhausted(genericExhausted()) {
		t.Fatal("不带 reason 的通用 429 应识别")
	}
	quota := genericExhausted()
	quota.Reason, quota.Message = "QUOTA_EXHAUSTED", "Individual quota reached."
	if isGenericExhausted(quota) {
		t.Fatal("真额度用完不是风控伪装")
	}
	hinted := genericExhausted()
	hinted.RetryDelay = 3 * time.Second
	if isGenericExhausted(hinted) {
		t.Fatal("带 retryDelay 是限流")
	}
	after := genericExhausted()
	after.RetryAfter = time.Second
	if isGenericExhausted(after) {
		t.Fatal("带 Retry-After 是限流")
	}
	if isGenericExhausted(&APIError{HTTPStatus: 503, Status: "UNAVAILABLE", Message: "No capacity available"}) {
		t.Fatal("503 不是")
	}
}

func TestPromptBlockedVerdict(t *testing.T) {
	now := time.Now()
	first := now.Add(-10 * time.Second)
	var h modelHealth
	if h.promptBlocked(pbModel, first, 5, now, false) {
		t.Fatal("没有任何被接受记录时不能判")
	}
	h.markAdmitted(pbModel, first.Add(-time.Second))
	if h.promptBlocked(pbModel, first, 7, now, false) {
		t.Fatal("只在第一次被拒之前被接受过:不判(可能是限流刚开始)")
	}
	h.markAdmitted(pbModel, first.Add(time.Second))
	if h.promptBlocked(pbModel, first, 2, now, false) {
		t.Fatal("连续 2 次还不判")
	}
	if !h.promptBlocked(pbModel, first, 3, now, false) {
		t.Fatal("第一次被拒后同模型别的请求被接受、连续 3 次:判")
	}
	if h.promptBlocked("gemini-4-carbon-medium", first, 9, now, false) {
		t.Fatal("别的档位被接受不算")
	}
	h.markRecovered(pbModel, now.Add(-29*time.Minute))
	if h.promptBlocked(pbModel, first, 9, now, false) {
		t.Fatal("30 分钟内见过「429 后恢复」:是限流期,不判")
	}
	var old modelHealth
	old.markAdmitted(pbModel, first.Add(time.Second))
	old.markRecovered(pbModel, now.Add(-31*time.Minute))
	if !old.promptBlocked(pbModel, first, 3, now, false) {
		t.Fatal("恢复记录超过 30 分钟就不再压制")
	}
}

// 重试期间同号同模型别的请求被接受:第 3 次通用 429 判内容拦截,不再重试到第 7 次。
func TestRetryLoopBlocksWhenOthersAdmittedMeanwhile(t *testing.T) {
	calls := 0
	var d *Daemon
	d = pbDaemon(func([]byte) (*genResult, error) {
		calls++
		d.health.markAdmitted(pbModel, time.Now()) // 模拟同号另一会话此刻被接受
		time.Sleep(time.Millisecond)
		return nil, genericExhausted()
	})
	_, err := d.generateWithRetryHook(context.Background(), "s", pbBody(pbModel), nil)
	var ae *APIError
	if !errors.As(err, &ae) || ae.Status != PromptBlockedStatus || ae.Retryable() {
		t.Fatalf("应返回不可重试的 PROMPT_BLOCKED,得 %v", err)
	}
	if calls != promptBlockMinFails {
		t.Fatalf("应在第 %d 次判定,实际调用 %d 次", promptBlockMinFails, calls)
	}
	if !strings.HasPrefix(ae.Error(), PromptBlockedStatus) {
		t.Fatalf("错误文案要以标记开头给网关识别: %s", ae.Error())
	}
	if strings.Contains(ae.Error(), "account") {
		t.Fatalf("文案要中性(可能被当正文转给客户端): %s", ae.Error())
	}
}

// 被接受早于第一次被拒(长生成刚好跑完不算):维持原重试,用尽后交回原错误。
func TestRetryLoopKeepsRetryingWhenUnclear(t *testing.T) {
	calls := 0
	d := pbDaemon(func([]byte) (*genResult, error) { calls++; return nil, genericExhausted() })
	d.health.markAdmitted(pbModel, time.Now().Add(-time.Second))
	d.health.markAdmitted("gemini-4-neon-high", time.Now().Add(time.Hour)) // 别的模型不作数
	_, err := d.generateWithRetryHook(context.Background(), "s", pbBody(pbModel), nil)
	var ae *APIError
	if !errors.As(err, &ae) || ae.Status != "RESOURCE_EXHAUSTED" {
		t.Fatalf("应交回原错误,得 %v", err)
	}
	if calls != retryMaxRetries+1 {
		t.Fatalf("应重试满 %d 次,实际 %d", retryMaxRetries+1, calls)
	}
}

// 中间夹一次 503:连续计数重来,第 6 次(= 503 之后第 3 次)才判。
func TestRetryLoopResetsOnInterleavedError(t *testing.T) {
	calls := 0
	var d *Daemon
	d = pbDaemon(func([]byte) (*genResult, error) {
		calls++
		d.health.markAdmitted(pbModel, time.Now())
		time.Sleep(time.Millisecond)
		if calls == 3 {
			return nil, &APIError{HTTPStatus: 503, Status: "UNAVAILABLE", Message: "No capacity available"}
		}
		return nil, genericExhausted()
	})
	_, err := d.generateWithRetryHook(context.Background(), "s", pbBody(pbModel), nil)
	var ae *APIError
	if !errors.As(err, &ae) || ae.Status != PromptBlockedStatus || calls != 6 {
		t.Fatalf("calls=%d err=%v", calls, err)
	}
}

// 一条请求 429 后恢复 → 记恢复;之后同模型的请求即使别的请求被接受也不判,按原重试走完。
func TestRetryLoopRecoverySuppressesVerdict(t *testing.T) {
	n := 0
	d := pbDaemon(func([]byte) (*genResult, error) {
		n++
		if n == 1 {
			return nil, genericExhausted()
		}
		return &genResult{}, nil
	})
	if _, err := d.generateWithRetryHook(context.Background(), "s", pbBody(pbModel), nil); err != nil {
		t.Fatal(err)
	}
	calls := 0
	d.testGenRetry = func([]byte) (*genResult, error) {
		calls++
		d.health.markAdmitted(pbModel, time.Now())
		time.Sleep(time.Millisecond)
		return nil, genericExhausted()
	}
	_, err := d.generateWithRetryHook(context.Background(), "s", pbBody(pbModel), nil)
	var ae *APIError
	if !errors.As(err, &ae) || ae.Status != "RESOURCE_EXHAUSTED" || calls != retryMaxRetries+1 {
		t.Fatalf("限流期不判: calls=%d err=%v", calls, err)
	}
}

// 带重试提示的 429 与额度用完都不走风控判定。
func TestRetryLoopIgnoresHintedAndQuota(t *testing.T) {
	calls := 0
	var d *Daemon
	d = pbDaemon(func([]byte) (*genResult, error) {
		calls++
		d.health.markAdmitted(pbModel, time.Now())
		time.Sleep(time.Millisecond)
		e := genericExhausted()
		e.RetryAfter = time.Nanosecond
		return nil, e
	})
	_, err := d.generateWithRetryHook(context.Background(), "s", pbBody(pbModel), nil)
	var ae *APIError
	if !errors.As(err, &ae) || ae.Status != "RESOURCE_EXHAUSTED" || calls != retryMaxRetries+1 {
		t.Fatalf("带提示的 429 照常重试: calls=%d err=%v", calls, err)
	}
	calls = 0
	d.testGenRetry = func([]byte) (*genResult, error) {
		calls++
		return nil, &APIError{HTTPStatus: 429, Status: "RESOURCE_EXHAUSTED", Reason: "QUOTA_EXHAUSTED", Message: "Individual quota reached."}
	}
	_, err = d.generateWithRetryHook(context.Background(), "s", pbBody(pbModel), nil)
	if !errors.As(err, &ae) || ae.Reason != "QUOTA_EXHAUSTED" || calls != 1 {
		t.Fatalf("额度用完应原样立即交回: calls=%d err=%v", calls, err)
	}
}

// 429 → 503 → 成功:中间夹了别的错误也要记恢复。
func TestRetryLoopRecordsRecoveryAcrossInterleavedError(t *testing.T) {
	n := 0
	d := pbDaemon(func([]byte) (*genResult, error) {
		n++
		switch n {
		case 1:
			return nil, genericExhausted()
		case 2:
			return nil, &APIError{HTTPStatus: 503, Status: "UNAVAILABLE", Message: "No capacity available"}
		}
		return &genResult{}, nil
	})
	if _, err := d.generateWithRetryHook(context.Background(), "s", pbBody(pbModel), nil); err != nil {
		t.Fatal(err)
	}
	d.health.mu.Lock()
	rec := d.health.recovered[pbModel]
	d.health.mu.Unlock()
	if rec.IsZero() {
		t.Fatal("应记恢复")
	}
}

// 网关带可疑标记(上一轮已撞满):没有旁证也在第 3 次判定;没有标记仍重试满 7 次。
func TestRetryLoopSuspectBlocksWithoutWitness(t *testing.T) {
	calls := 0
	d := pbDaemon(func([]byte) (*genResult, error) { calls++; return nil, genericExhausted() })
	_, err := d.generateWithRetryHook(withSuspectBlock(context.Background()), "s", pbBody(pbModel), nil)
	var ae *APIError
	if !errors.As(err, &ae) || ae.Status != PromptBlockedStatus || calls != promptBlockMinFails {
		t.Fatalf("可疑标记应在第 %d 次判定: calls=%d err=%v", promptBlockMinFails, calls, err)
	}
	calls = 0
	_, err = d.generateWithRetryHook(context.Background(), "s", pbBody(pbModel), nil)
	if !errors.As(err, &ae) || ae.Status != "RESOURCE_EXHAUSTED" || calls != retryMaxRetries+1 {
		t.Fatalf("无标记维持原重试: calls=%d err=%v", calls, err)
	}
}

// 可疑标记不压过真限流护栏:本号这个模型刚有过「429 后恢复」,照常重试满。
func TestRetryLoopSuspectRespectsRecovery(t *testing.T) {
	d := pbDaemon(nil)
	d.health.markRecovered(pbModel, time.Now())
	calls := 0
	d.testGenRetry = func([]byte) (*genResult, error) { calls++; return nil, genericExhausted() }
	_, err := d.generateWithRetryHook(withSuspectBlock(context.Background()), "s", pbBody(pbModel), nil)
	var ae *APIError
	if !errors.As(err, &ae) || ae.Status != "RESOURCE_EXHAUSTED" || calls != retryMaxRetries+1 {
		t.Fatalf("限流期不判: calls=%d err=%v", calls, err)
	}
}

// _wire/chat 参数里的 suspectBlock 能解析。
func TestWireChatParamsSuspectBlock(t *testing.T) {
	var p wireChatParams
	if err := json.Unmarshal([]byte(`{"routeId":"r","conv":"c","suspectBlock":true}`), &p); err != nil || !p.SuspectBlock {
		t.Fatalf("p=%+v err=%v", p, err)
	}
}

// 重试用尽时给网关的提示:结尾连续通用 429 次数,护栏按住时带 guard 标记;夹了别的错误则计数被打断。
func TestExhaustedRoundReportsGenericRun(t *testing.T) {
	d := pbDaemon(func([]byte) (*genResult, error) { return nil, genericExhausted() })
	_, err := d.generateWithRetryHook(context.Background(), "s", pbBody(pbModel), nil)
	var ae *APIError
	if !errors.As(err, &ae) || ae.GenericRun != retryMaxRetries+1 || ae.GuardHeld {
		t.Fatalf("应报告连续 %d 次且无护栏: %+v", retryMaxRetries+1, ae)
	}
	if h := ae.GatewayHint(); h != " [generic=7]" {
		t.Fatalf("hint=%q", h)
	}
	d.health.markRecovered(pbModel, time.Now())
	_, err = d.generateWithRetryHook(context.Background(), "s", pbBody(pbModel), nil)
	if !errors.As(err, &ae) || !strings.Contains(ae.GatewayHint(), "[guard=recovered]") {
		t.Fatalf("护栏期应带 guard 标记: %v", err)
	}
	calls := 0
	d2 := pbDaemon(func([]byte) (*genResult, error) {
		calls++
		if calls == 5 {
			return nil, &APIError{HTTPStatus: 503, Status: "UNAVAILABLE", Message: "No capacity available"}
		}
		return nil, genericExhausted()
	})
	_, err = d2.generateWithRetryHook(context.Background(), "s", pbBody(pbModel), nil)
	if !errors.As(err, &ae) || ae.GenericRun != 2 {
		t.Fatalf("503 之后只剩 2 次连续: %+v", ae)
	}
	hinted := pbDaemon(func([]byte) (*genResult, error) { e := genericExhausted(); e.RetryDelay = time.Nanosecond; return nil, e })
	_, err = hinted.generateWithRetryHook(context.Background(), "s", pbBody(pbModel), nil)
	if !errors.As(err, &ae) || ae.GenericRun != 0 || ae.GatewayHint() != "" {
		t.Fatalf("带重试提示的 429 不算通用: %+v", ae)
	}
}

// 端到端:协议模式真实的包装链(wireError 包 APIError)下,回给网关的文案要带上 generic 提示。
func TestGatewayMessageThroughWireError(t *testing.T) {
	d := pbDaemon(func([]byte) (*genResult, error) { return nil, genericExhausted() })
	_, err := d.generateWithRetryHook(context.Background(), "s", pbBody(pbModel), nil)
	msg := gatewayErrorMessage(&wireError{err: err, attempts: retryMaxRetries + 1})
	if !strings.HasSuffix(msg, "[attempts=7] [generic=7]") {
		t.Fatalf("网关收不到 generic 提示: %q", msg)
	}
	pb := gatewayErrorMessage(&wireError{err: promptBlockedError(genericExhausted()), attempts: 3})
	if !strings.HasPrefix(pb, PromptBlockedStatus) {
		t.Fatalf("PROMPT_BLOCKED 仍须开头: %q", pb)
	}
}
