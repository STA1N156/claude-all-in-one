package agent

import (
	"strings"
	"testing"
)

// 目录暂缺的报错:保留 "unknown model" 前缀(网关判换号),并带上网关认的短停标记。
func TestCatalogMissErrorKeepsPrefixAndMark(t *testing.T) {
	msg := catalogMissError("gemini-4-neon-high").Error()
	if !strings.HasPrefix(msg, "unknown model: gemini-4-neon-high") {
		t.Fatalf("必须保留 unknown model 前缀: %s", msg)
	}
	if !strings.Contains(msg, catalogMissMark) {
		t.Fatalf("必须带目录暂缺标记(网关 gw-agy CATALOG_MISS_MARK 认它): %s", msg)
	}
	if strings.Contains(unsupportedError("x", ModelInfo{}).Error(), catalogMissMark) {
		t.Fatalf("不支持的模型不能带目录暂缺标记(那是正式标记)")
	}
}
