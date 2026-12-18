package agent

import (
	"context"
	"net/http/httptrace"
	"sync"
	"time"
)

// controlCallTimeout:单个控制面请求的时限。以前没有任何时限,一个请求在上游挂住,整个控制面协程
// (60s 节拍、目录刷新、启动放行)就跟着卡死。
const controlCallTimeout = 30 * time.Second

// sentWaitMax:等「请求已写出」最多等多久(连接建不起来时也要放行,不能把 session/new 卡住)。
const sentWaitMax = 5 * time.Second

type sentKey struct{}

// withSentSignal 返回一个带「请求已写出」信号的 ctx:用它发的控制面请求把请求头写到连接上之后,
// 返回的通道就会关闭。用来保证「A 已经发到上游,再做 B」这种先后,而不是只保证协程开始跑
// (控制面要连 aicode.googleapis.com 等另一个域名,新建 TLS 连接要几百毫秒,不等写出就可能被
// 后面的请求抢先)。
func withSentSignal(ctx context.Context) (context.Context, <-chan struct{}) {
	ch := make(chan struct{})
	var once sync.Once
	mark := func() { once.Do(func() { close(ch) }) }
	return context.WithValue(ctx, sentKey{}, mark), ch
}

// markSent 标记这个 ctx 上的请求已写出(没有信号就什么都不做)。
func markSent(ctx context.Context) {
	if f, ok := ctx.Value(sentKey{}).(func()); ok {
		f()
	}
}

// withSentTrace 把「请求已写出」接到 httptrace 上。
func withSentTrace(ctx context.Context) context.Context {
	if _, ok := ctx.Value(sentKey{}).(func()); !ok {
		return ctx
	}
	return httptrace.WithClientTrace(ctx, &httptrace.ClientTrace{
		WroteRequest: func(httptrace.WroteRequestInfo) { markSent(ctx) },
	})
}

// waitSent 等请求写出,最多 sentWaitMax;ctx 取消也返回。
func waitSent(ctx context.Context, sent <-chan struct{}) {
	t := time.NewTimer(sentWaitMax)
	defer t.Stop()
	select {
	case <-sent:
	case <-t.C:
	case <-ctx.Done():
	}
}
