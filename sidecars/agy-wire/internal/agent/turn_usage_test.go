package agent

import (
	"testing"

	"agywire/internal/upsse"
)

// 输出口径:outputTokens 只含正文,思考单独报;两者之和 + 输入(含缓存)= 谷歌给的 total。
// 网关按 outputTokens + thoughtTokens 计费,这里若把思考并进 outputTokens 就会算两遍。
func TestTurnUsageOutputExcludesThoughts(t *testing.T) {
	var u turnUsage
	u.add(&upsse.Usage{PromptTokenCount: 82199, CachedContentTokenCount: 79791, CandidatesTokenCount: 185, ThoughtsTokenCount: 83, TotalTokenCount: 82467})
	u.add(&upsse.Usage{PromptTokenCount: 1000, CachedContentTokenCount: 0, CandidatesTokenCount: 10, ThoughtsTokenCount: 5, TotalTokenCount: 1015})
	got := u.acp()
	if got["outputTokens"] != int64(195) || got["thoughtTokens"] != int64(88) {
		t.Fatalf("outputTokens=%v thoughtTokens=%v,应为 195 / 88", got["outputTokens"], got["thoughtTokens"])
	}
	in := got["inputTokens"].(int64) + got["cachedReadTokens"].(int64)
	if sum := in + got["outputTokens"].(int64) + got["thoughtTokens"].(int64); sum != got["totalTokens"].(int64) {
		t.Fatalf("输入 + 输出 + 思考 = %d,应等于 total %v", sum, got["totalTokens"])
	}
	if nilU := (turnUsage{}); func() bool { nilU.add(nil); return nilU != turnUsage{} }() {
		t.Fatal("nil 用量不应改变累计")
	}
}
