package agent

import (
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"log"
	"strconv"
	"time"
)

// quotaRPCTimeout:`_wire/quota` 整体时限(含等首次目录就绪与一次额度查询)。
const quotaRPCTimeout = 45 * time.Second

// fetchQuotaSummary 发一次 retrieveUserQuotaSummary(与 agy 启动时同形),200 时缓存原文。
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

// wireQuota 回 `_wire/quota`:网关查额度改走这里,与 agy 同一套 Go 传输、UA 和头顺序,
// 不再由网关用自己的 HTTP 客户端直连(1.5.11 对照报告「应该改 #3」)。
//   - loadCodeAssist 取目录刷新时缓存的原文(本来每 300/360s 随目录刷新一次),不额外打;
//   - 额度汇总复用缓存(启动时那次做初值),超过 quotaCacheFresh 才重新查;重查失败但有旧值时回旧值。
func (d *Daemon) wireQuota(ctx context.Context) (any, error) {
	if _, err := d.Catalog(ctx); err != nil {
		return nil, err
	}
	cs := &d.ctrl
	cs.quotaFetch.Lock()
	defer cs.quotaFetch.Unlock()
	cs.mu.Lock()
	lca, summary, at := cs.lcaRaw, cs.quotaRaw, cs.quotaAt
	cs.mu.Unlock()
	if summary == nil || time.Since(at) >= quotaCacheFresh {
		b, err := d.fetchQuotaSummary(ctx)
		switch {
		case err == nil:
			summary = b
			cs.mu.Lock()
			at = cs.quotaAt
			cs.mu.Unlock()
		case summary == nil:
			return nil, err
		default:
			log.Printf("额度汇总重查失败,沿用 %s 前的缓存: %v", time.Since(at).Round(time.Second), err)
		}
	}
	if lca == nil {
		return nil, errors.New("loadCodeAssist 还没有成功过,暂时拿不到档位")
	}
	return map[string]json.RawMessage{
		"loadCodeAssist":  lca,
		"summary":         summary,
		"fetchedAtUnixMs": []byte(strconv.FormatInt(at.UnixMilli(), 10)),
	}, nil
}
