package agent

import (
	"bytes"
	"context"
	"strings"
	"sync"
	"time"
)

// 谷歌内容风控伪装成 429 的识别(2026-11-27)。
//
// 谷歌拦截请求内容时不回明确的拒绝,而是回一个**不带 reason** 的通用 429:
// `RESOURCE_EXHAUSTED: Resource has been exhausted (e.g. check quota).`
// (真额度用完带 reason=QUOTA_EXHAUSTED 与重置时刻,不是这一种)。
//
// 线上 2026-11-26~27 约 26 小时:这种通用 429 共 6327 次,按请求串起来的 269 个请求**没有一个**
// 靠重试恢复,失败次数都是 7 的倍数(本进程 1+6 次 × 客户端原样重发,最多 38 轮);同号同模型的
// 其他会话同期照常成功(gemini-ultra-us-20261121-1:14 个会话 53 次成功,只有 1 个单轮会话 6 次全拒)。
//
// 但同一形态的 429 也可能是真限流:11-23 线上 617 次里 276 次在同号 14 秒内自己恢复。所以判定很保守,
// 判不清就维持原重试:
//   - 同一请求**连续**收到 ≥ promptBlockMinFails 次通用 429(中间夹别的错误就重新计数);
//   - 且这条请求第一次被拒之后,本号**同一上游模型**(含档位后缀)有别的请求被谷歌**接受**了
//     (拿到 200 的时刻,不是生成结束的时刻 —— 早就开始、刚好这时跑完的长生成不算);
//   - 且最近 promptBlockRecoveryQuiet 内本号这个模型没有出现过「通用 429 后重试成功」
//     (出现过说明这段时间是真限流,不做内容判定);
//   - 带 retryDelay / Retry-After 的 429 不算(上游明说了稍后再来)。
//
// 判定成立时返回 PROMPT_BLOCKED,网关按「内容被上游风控拒绝」处理:对外 400 + 明确文案、不换号、
// 不扣号健康,并进入拒答记忆(原样重发直接拦)。
const (
	// PromptBlockedStatus 是判定成立时错误的 status/reason,网关按这个串识别(改动要同步网关)。
	PromptBlockedStatus = "PROMPT_BLOCKED"

	promptBlockMinFails      = 3
	promptBlockRecoveryQuiet = 30 * time.Minute
)

// isGenericExhausted:不带 reason、也不带重试时间提示的通用 429(谷歌风控的伪装形态)。
func isGenericExhausted(ae *APIError) bool {
	return ae != nil && ae.HTTPStatus == 429 && ae.Reason == "" &&
		ae.RetryDelay == 0 && ae.RetryAfter == 0 &&
		strings.Contains(strings.ToLower(ae.Message), "resource has been exhausted")
}

// modelHealth 按上游模型记本号(本进程 = 一个号)最近一次请求被接受、最近一次「通用 429 后恢复」的时刻。
type modelHealth struct {
	mu        sync.Mutex
	admitted  map[string]time.Time
	recovered map[string]time.Time
}

func setLatest(m *map[string]time.Time, model string, at time.Time) {
	if *m == nil {
		*m = map[string]time.Time{}
	}
	if at.After((*m)[model]) {
		(*m)[model] = at
	}
}

// markAdmitted:谷歌接受了一次该模型的生成请求(HTTP 200)。
func (h *modelHealth) markAdmitted(model string, at time.Time) {
	if model == "" {
		return
	}
	h.mu.Lock()
	defer h.mu.Unlock()
	setLatest(&h.admitted, model, at)
}

// markRecovered:一条收到过通用 429 的请求随后重试成功 —— 这段时间是真限流。
func (h *modelHealth) markRecovered(model string, at time.Time) {
	if model == "" {
		return
	}
	h.mu.Lock()
	defer h.mu.Unlock()
	setLatest(&h.recovered, model, at)
}

// recoveryActive:本号这个模型是否处在真限流期(最近 promptBlockRecoveryQuiet 内有「通用 429 后恢复」)。
func (h *modelHealth) recoveryActive(model string, now time.Time) bool {
	h.mu.Lock()
	defer h.mu.Unlock()
	rec := h.recovered[model]
	return !rec.IsZero() && now.Sub(rec) < promptBlockRecoveryQuiet
}

func (h *modelHealth) lastAdmitted(model string) time.Time {
	h.mu.Lock()
	defer h.mu.Unlock()
	return h.admitted[model]
}

type suspectBlockKey struct{}

// withSuspectBlock:网关标记「这段对话上一轮已在本号把通用 429 重试撞满」(2026-11-29)。
//
// 线上 11-29:被拦的会话粘在一个只服务它自己的号上,同号同模型没有别人的请求被接受,
// 下面的「旁证」条件永远不成立,于是每轮都撞满 7 次(约 2.5 分钟)再回 529,客户端原样重发又是一轮。
// 网关按会话记住第一轮,第二轮带上这个标记:连续 promptBlockMinFails 次通用 429 即判定,不等旁证。
// 第一轮仍然完整重试 —— 单独一轮撞满也可能是真限流,只凭一轮不判。
func withSuspectBlock(ctx context.Context) context.Context {
	return context.WithValue(ctx, suspectBlockKey{}, true)
}

func suspectBlock(ctx context.Context) bool {
	v, _ := ctx.Value(suspectBlockKey{}).(bool)
	return v
}

// promptBlocked:fails = 本请求连续收到的通用 429 次数,firstFail = 这一串第一次被拒的时刻;
// suspect = 网关标记这段对话上一轮已经撞满过(见 withSuspectBlock),此时不需要旁证。
func (h *modelHealth) promptBlocked(model string, firstFail time.Time, fails int, now time.Time, suspect bool) bool {
	if model == "" || fails < promptBlockMinFails {
		return false
	}
	h.mu.Lock()
	defer h.mu.Unlock()
	// 真限流期(本号这个模型最近有「通用 429 后重试成功」)一律不判,带可疑标记也一样。
	if rec := h.recovered[model]; !rec.IsZero() && now.Sub(rec) < promptBlockRecoveryQuiet {
		return false
	}
	return suspect || h.admitted[model].After(firstFail)
}

// promptBlockedError 把判定结果包成不可重试的错误。文案保持中性(ACP 路径中途的行内错误可能被
// 当正文转给客户端);Raw 留谷歌原文便于排障。
func promptBlockedError(orig *APIError) *APIError {
	return &APIError{
		HTTPStatus: 429,
		Status:     PromptBlockedStatus,
		Reason:     PromptBlockedStatus,
		Message:    "the request content was rejected by upstream risk control; modify the content or start a new session",
		Raw:        orig.Raw,
	}
}

var modelKey = []byte(`"model":"`)

// bodyModel 取生成请求体顶层的上游模型 id。只有 RenderAgent 的请求体会走重试循环,其中 `model`
// 写在 `request` 对象之后、只跟着 userAgent / requestType(见 render.go),所以取最后一次出现;
// JSON 字符串里的引号都被转义,正文里不会凑出这个字面量。取不到时返回空串(= 不做判定)。
func bodyModel(body []byte) string {
	i := bytes.LastIndex(body, modelKey)
	if i < 0 {
		return ""
	}
	rest := body[i+len(modelKey):]
	j := bytes.IndexByte(rest, '"')
	if j <= 0 || j > 128 {
		return ""
	}
	return string(rest[:j])
}
