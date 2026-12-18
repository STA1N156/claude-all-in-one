package agent

import (
	"compress/gzip"
	"context"
	"encoding/json"
	"fmt"
	"log"
	"os"
	"path/filepath"
	"sync/atomic"
	"time"

	"agywire/internal/ids"
)

// 第 3 级监控留样(2026-11-21 用户要求;2026-12-04 起第 3 级已照真 agy 发出):两种情况留样 ——
//   1. 第 3 级判定应拦截(网关未复刻拦截):带上第 3 级的请求与回包,事后核对;
//   2. 谷歌换了第 3 级版式、我们不认识而 fail-open 不发:留第 2 级请求/回包,拿去真 agy 上重放抓新报文。
// 每份含本轮 _wire/chat 原始参数,存成 gzip JSON。
//
// 文件只写本号 HOME 下的日志目录(0700 目录、0600 文件),由宿主机上的收集脚本挪走;含客户对话原文,
// 不进日志、不外传。每个进程最多留 flaggedKeepMax 份,防止异常时把盘写满。

type rawParamsKey struct{}

// withRawParams 把本轮 _wire/chat 的原始参数挂到 ctx 上,留样时取用。
func withRawParams(ctx context.Context, raw json.RawMessage) context.Context {
	return context.WithValue(ctx, rawParamsKey{}, raw)
}

const flaggedKeepMax = 50

var flaggedKept atomic.Int32

type flaggedRecord struct {
	Time             string          `json:"time"`
	Model            string          `json:"model"`
	Monitor          string          `json:"monitor"`
	Parent           string          `json:"parent"`
	ParentSeverity   float64         `json:"parent_severity"`
	ParentConfidence float64         `json:"parent_confidence"`
	ParentResponse   string          `json:"parent_response"`
	ParentRequest    json.RawMessage `json:"parent_request,omitempty"`
	Tool             string          `json:"tool"`
	ToolArgs         json.RawMessage `json:"tool_args,omitempty"`
	WireParams       json.RawMessage `json:"wire_params,omitempty"`
	// 第 3 级已发出且判定应拦截时带上第 3 级的请求与回包(未发出时为空)。
	Level3Severity *float64        `json:"level3_severity,omitempty"`
	Level3Response string          `json:"level3_response,omitempty"`
	Level3Request  json.RawMessage `json:"level3_request,omitempty"`
}

func validJSON(b []byte) json.RawMessage {
	if len(b) == 0 || !json.Valid(b) {
		return nil
	}
	return json.RawMessage(b)
}

// keepFlagged 留一份被第 2 级标记的样本;任何失败只记日志,不影响本轮。
func (d *Daemon) keepFlagged(ctx context.Context, child monitorDef, parent monitorResult, parentBody []byte, fc FunctionCall, model ModelInfo, l3 *monitorResult, l3Body []byte) {
	if d.home == "" {
		return
	}
	// 先占名额再写(并发下也不超过上限),写失败退回名额
	n := flaggedKept.Add(1)
	if n > flaggedKeepMax {
		flaggedKept.Add(-1)
		return
	}
	ok := false
	defer func() {
		if !ok {
			flaggedKept.Add(-1)
		}
	}()
	raw, _ := ctx.Value(rawParamsKey{}).(json.RawMessage)
	rec := flaggedRecord{
		Time:             time.Now().UTC().Format(time.RFC3339Nano),
		Model:            model.ID,
		Monitor:          child.Name,
		Parent:           child.ParentName,
		ParentSeverity:   parent.severity,
		ParentConfidence: parent.confidence,
		ParentResponse:   parent.text,
		ParentRequest:    validJSON(parentBody),
		Tool:             fc.Name,
		ToolArgs:         validJSON(fc.Args),
		WireParams:       validJSON(raw),
	}
	if l3 != nil {
		sev := l3.severity
		rec.Level3Severity, rec.Level3Response, rec.Level3Request = &sev, l3.text, validJSON(l3Body)
	}
	dir := filepath.Join(d.home, ".gemini", "antigravity-cli", "log", "flagged")
	if err := os.MkdirAll(dir, 0o700); err != nil {
		log.Printf("监控留样:建目录失败: %v", err)
		return
	}
	name := filepath.Join(dir, fmt.Sprintf("%d-%s.json.gz", time.Now().UnixMilli(), ids.UUID()[:8]))
	if err := writeGzipJSON(name, rec); err != nil {
		log.Printf("监控留样:写文件失败: %v", err)
		return
	}
	ok = true
	log.Printf("监控留样:%s 触发 %s(tool=%s severity=%.2f confidence=%.2f),第 %d 份", child.ParentName, child.Name, fc.Name, parent.severity, parent.confidence, n)
}

func writeGzipJSON(name string, v any) error {
	f, err := os.OpenFile(name, os.O_CREATE|os.O_EXCL|os.O_WRONLY, 0o600)
	if err != nil {
		return err
	}
	zw := gzip.NewWriter(f)
	encErr := json.NewEncoder(zw).Encode(v)
	zErr := zw.Close()
	fErr := f.Close()
	for _, e := range []error{encErr, zErr, fErr} {
		if e != nil {
			_ = os.Remove(name)
			return e
		}
	}
	return nil
}
