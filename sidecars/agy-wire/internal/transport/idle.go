package transport

import (
	"context"
	"errors"
	"io"
	"net/http"
	"sync/atomic"
	"time"
)

// StreamIdleTimeout 照 agy 1.5.10 起的流式空闲超时:600s(1.5.9 是 300s)。
// 依据:1.5.11 `sendStreamRequestWithIdleTimeout`(如 0x92a36c0)在 `net/http.Client.do` 之前起
// `time.AfterFunc`,`idleTimeoutReadCloser.Read` 每次读到数据重置;常量 1.5.9 0xd4230d8=300s,
// 1.5.10 0xd5aa108 / 1.5.11 0xd713358=600s(2026-11-19 Kimi 静态分析)。
const StreamIdleTimeout = 600 * time.Second

// ErrStreamIdle 表示上游在空闲超时内没有任何数据(含等响应头的阶段)。
var ErrStreamIdle = errors.New("上游流式空闲超时:长时间没有任何数据")

// DoStream 发一个流式请求并挂上空闲超时:请求发出前开始计时(等响应头也算在内),
// 之后每读到数据重置;超时则取消请求,读/发返回 ErrStreamIdle。调用方必须 Close resp.Body。
func DoStream(ctx context.Context, client *http.Client, s Spec, idle time.Duration) (*http.Response, error) {
	ctx, cancel := context.WithCancel(ctx)
	fired := &atomic.Bool{}
	timer := time.AfterFunc(idle, func() {
		fired.Store(true)
		cancel()
	})
	req, err := Build(ctx, s)
	if err != nil {
		timer.Stop()
		cancel()
		return nil, err
	}
	resp, err := client.Do(req)
	if err != nil {
		timer.Stop()
		cancel()
		if fired.Load() {
			return nil, ErrStreamIdle
		}
		return nil, err
	}
	resp.Body = &idleBody{rc: resp.Body, timer: timer, idle: idle, cancel: cancel, fired: fired}
	return resp, nil
}

// idleBody 每次读到数据就重置空闲计时;计时器触发后的读错误统一报 ErrStreamIdle。
type idleBody struct {
	rc     io.ReadCloser
	timer  *time.Timer
	idle   time.Duration
	cancel context.CancelFunc
	fired  *atomic.Bool
}

func (b *idleBody) Read(p []byte) (int, error) {
	n, err := b.rc.Read(p)
	if n > 0 && !b.fired.Load() {
		b.timer.Reset(b.idle)
	}
	if err != nil && !errors.Is(err, io.EOF) && b.fired.Load() {
		return n, ErrStreamIdle
	}
	return n, err
}

func (b *idleBody) Close() error {
	b.timer.Stop()
	err := b.rc.Close()
	b.cancel()
	return err
}
