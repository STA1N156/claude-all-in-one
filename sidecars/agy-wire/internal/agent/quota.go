package agent

import (
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"time"
)

// quotaRPCTimeout:`_wire/quota` 整体时限(只等首次目录就绪,不打上游)。
const quotaRPCTimeout = 45 * time.Second

// fetchQuotaSummary 发一次 retrieveUserQuotaSummary(与 agy 启动时同形),200 时缓存原文。
// 只在启动时调用:官方 1.5.27 ACP 只在 initialize 后查一次额度,之后不再查。
func (d *Daemon) fetchQuotaSummary(ctx context.Context) ([]byte, error) {
	b, code, err := d.controlCall(ctx, "POST", Endpoint+"/v1internal:retrieveUserQuotaSummary",
		[]byte(`{"project":"`+Project+`"}`), true)
	if err != nil {
		return nil, err
	}
	if code != 200 {
		return nil, fmt.Errorf("retrieveUserQuotaSummary HTTP %d", code)
	}
	cs := &d.ctrl
	cs.mu.Lock()
	cs.quotaRaw, cs.quotaAt = b, time.Now()
	cs.mu.Unlock()
	return b, nil
}

// wireQuota 回 `_wire/quota`:**只读启动时那份额度快照,绝不为它打上游**(2026-12-10)。
//
// 以前网关每 4~5 分钟要一次,这里缓存 10 分钟后就重查 —— 等于每个号全天候每 10 分钟一次额度查询,
// 闲置号也一样;官方 1.5.27 只在 initialize 后查一次。现在额度只随进程启动刷新(号被用到才会起进程),
// 网关拿到的是带获取时刻的快照,自己判断新旧。
//   - loadCodeAssist 取目录刷新时缓存的原文;
//   - fetchedAtUnixMs = 额度快照的获取时刻(网关据此判断能不能拿它解除额度冷却)。
func (d *Daemon) wireQuota(ctx context.Context) (any, error) {
	if _, err := d.Catalog(ctx); err != nil {
		return nil, err
	}
	cs := &d.ctrl
	cs.mu.Lock()
	lca, summary, at := cs.lcaRaw, cs.quotaRaw, cs.quotaAt
	cs.mu.Unlock()
	if summary == nil {
		return nil, errors.New("启动时的额度查询没有成功,不为此补查上游")
	}
	if lca == nil {
		return nil, errors.New("loadCodeAssist 还没有成功过,暂时拿不到档位")
	}
	return map[string]any{
		"loadCodeAssist":  json.RawMessage(lca),
		"summary":         json.RawMessage(summary),
		"fetchedAtUnixMs": at.UnixMilli(),
	}, nil
}
