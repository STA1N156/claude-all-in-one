// Package transport 复刻 agy 发往 Google 的 HTTP 传输层(Transport 构造自 1.5.9 起未变,变的只是 Go 提交)。
//
// 依据(见 CHANGELOG 与二进制分析报告):
//   - agy 的 codeassistclient.newCloudCodeTransport = Clone(DefaultTransport) + MaxIdleConns=100
//   - 清空 TLSNextProto + 从 ALPN 删 h2 → CCPA 通路强制 HTTP/1.1;
//   - 必须用与 agy 同一上游 Go 提交编译,ClientHello 才逐字段一致:1.5.9~1.5.27 是 298f53e483,
//     1.5.28 起是 747bcf6f41(2026-12-10 假代理实测逐字段一致,golden 见 testdata/clienthello_agy_1528.json,
//     由 TestClientHelloMatchesAgy1528 把关);
//   - 每个账号走自己的出口代理,失败即关闭,绝不退回直连。
package transport

import (
	"bytes"
	"context"
	"crypto/tls"
	"errors"
	"fmt"
	"io"
	"net/http"
	"net/url"
	"slices"
	"sync"
)

// UserAgent 是 agy 1.6.0 在 ACP 模式下的 UA(2026-12-18 Ultra 5x 号官方抓包原文)。
// 升级时版本号和 cl 构建号一起换,并同步工具表和系统提示。
const UserAgent = "antigravity/cli/1.6.0 (aidev_client; os_type=linux; arch=amd64; cl=1046865824; auth_method=consumer; datacollection_opt_in=false; host_path=acp-client/1.0.0)"

// ErrNoProxy 表示账号没有配置出口代理(fail-closed,绝不直连)。
var ErrNoProxy = errors.New("账号没有出口代理,拒绝直连")

// newCloudCodeTransport 与 agy 的同名函数同构。proxy 为该账号出口。
func newCloudCodeTransport(proxy *url.URL) *http.Transport {
	t := http.DefaultTransport.(*http.Transport).Clone()
	t.MaxIdleConns = 100
	t.TLSNextProto = map[string]func(string, *tls.Conn) http.RoundTripper{}
	if t.TLSClientConfig == nil {
		t.TLSClientConfig = &tls.Config{}
	}
	t.TLSClientConfig.NextProtos = slices.DeleteFunc(slices.Clone(t.TLSClientConfig.NextProtos),
		func(p string) bool { return p == "h2" })
	if proxy != nil {
		t.Proxy = http.ProxyURL(proxy)
	} else {
		t.Proxy = nil
	}
	return t
}

// Pool 按代理地址缓存 http.Client,同一出口复用连接(与 agy 单进程复用连接池一致)。
type Pool struct {
	mu      sync.Mutex
	clients map[string]*http.Client
}

// NewPool 创建空连接池。
func NewPool() *Pool { return &Pool{clients: map[string]*http.Client{}} }

// Client 返回某出口代理对应的 client。proxyURL 为空时报错(fail-closed)。
func (p *Pool) Client(proxyURL string) (*http.Client, error) {
	if proxyURL == "" {
		return nil, ErrNoProxy
	}
	p.mu.Lock()
	defer p.mu.Unlock()
	if c, ok := p.clients[proxyURL]; ok {
		return c, nil
	}
	u, err := url.Parse(proxyURL)
	if err != nil || u.Host == "" {
		return nil, fmt.Errorf("出口代理地址无效: %w", err)
	}
	if u.Scheme != "http" && u.Scheme != "https" && u.Scheme != "socks5" && u.Scheme != "socks5h" {
		return nil, fmt.Errorf("不支持的代理协议 %q", u.Scheme)
	}
	c := &http.Client{Transport: newCloudCodeTransport(u)}
	p.clients[proxyURL] = c
	return c, nil
}

// BodyMode 决定请求体是否带 Content-Length。agy 1.6.0 的生成请求和控制面小请求都带长度。
type BodyMode int

const (
	// BodyNone 无请求体(GET)。
	BodyNone BodyMode = iota
	// BodyLength 带 Content-Length(控制面 POST)。
	BodyLength
	// BodyChunked 不给长度,Go 自动分块发送。
	BodyChunked
)

// Spec 描述一个要发往 Google 的请求。头部只设这几个,其余(Host、Content-Length /
// Transfer-Encoding、Accept-Encoding: gzip)由 net/http 按 agy 同样的规则补齐,
// 线上顺序自然是 Host / User-Agent / 长度或分块 / Authorization / Content-Encoding / Content-Type / Accept-Encoding。
type Spec struct {
	Method          string
	URL             string
	Body            []byte
	Mode            BodyMode
	BearerToken     string // 空 = 不带 Authorization
	UserAgent       string // 空 = 不设(net/http 自动写 Go-http-client/1.1)
	ContentType     string // 空 = 不设
	ContentEncoding string // 空 = 不设;1.6.0 的 streamGenerateContent 固定为 gzip
	// AccountTrack 是 `X-Aicode-Account-Track` 头的值,空 = 不带。官方 1.5.30 只对 unified 登录
	// (1.5.30+ 个人登录新客户端)的令牌在带 antigravity UA 的请求上发,值就是令牌存储的 auth_method
	// (`consumer` / `business`);旧登录令牌不发(12-13 抓包)。net/http 按头名排序写出,
	// 自然落在 Content-Type 之后、Accept-Encoding 之前,与官方顺序一致。
	AccountTrack string
}

// Build 按 Spec 构造请求。
func Build(ctx context.Context, s Spec) (*http.Request, error) {
	var body io.Reader
	switch s.Mode {
	case BodyLength:
		body = bytes.NewReader(s.Body)
	case BodyChunked:
		// 包一层 NopCloser:net/http 认不出具体类型 → ContentLength 未知 → chunked。
		body = io.NopCloser(bytes.NewReader(s.Body))
	}
	req, err := http.NewRequestWithContext(ctx, s.Method, s.URL, body)
	if err != nil {
		return nil, err
	}
	if s.Mode == BodyChunked {
		req.ContentLength = -1
	}
	if s.UserAgent != "" {
		req.Header.Set("User-Agent", s.UserAgent)
	}
	if s.BearerToken != "" {
		req.Header.Set("Authorization", "Bearer "+s.BearerToken)
	}
	if s.ContentEncoding != "" {
		req.Header.Set("Content-Encoding", s.ContentEncoding)
	}
	if s.ContentType != "" {
		req.Header.Set("Content-Type", s.ContentType)
	}
	if s.AccountTrack != "" {
		req.Header.Set("X-Aicode-Account-Track", s.AccountTrack)
	}
	return req, nil
}

// ClientFor 返回 agy 进程按环境变量代理(网关给每个账号进程设的 HTTPS_PROXY)对应的 client;
// proxyURL 为空时与 agy 一样直连(是否允许直连由网关决定,网关对配置了代理的号 fail-closed)。
func ClientFor(proxyURL string) (*http.Client, error) {
	if proxyURL == "" {
		return &http.Client{Transport: newCloudCodeTransport(nil)}, nil
	}
	return NewPool().Client(proxyURL)
}
