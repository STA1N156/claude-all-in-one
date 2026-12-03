// Package transport 复刻 agy 1.5.11 发往 Google 的 HTTP 传输层(传输层自 1.5.9 起未变,同一 Go 提交)。
//
// 依据(见 CHANGELOG 与二进制分析报告):
//   - agy 的 codeassistclient.newCloudCodeTransport = Clone(DefaultTransport) + MaxIdleConns=100
//   - 清空 TLSNextProto + 从 ALPN 删 h2 → CCPA 通路强制 HTTP/1.1;
//   - 必须用与 agy 同一上游提交(298f53e483)编译,ClientHello 才逐字段一致(已用假代理实测比对);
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

// UserAgent 是 agy 1.5.22 在 ACP 模式下的 UA(2026-12-03 实验号双侧抓包,真 agy 原文;1.5.18 为 cl=1030252320)。
// 1.5.11 时是 `…/1.5.11 (…; cl=1024248524; …)`;升级时版本号和 cl 构建号一起换。
// 注意:服务端按 UA 版本下发实验开关(1.5.18 会打开 update_steps / conversations / swarm_pane),
// 改 UA 必须同时改工具表和系统提示,否则「UA 报新版、工具还是旧版」反而更显眼。
const UserAgent = "antigravity/cli/1.5.22 (aidev_client; os_type=linux; arch=amd64; cl=1034017464; auth_method=consumer; datacollection_opt_in=false; host_path=acp-client/1.0.0)"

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

// BodyMode 决定请求体的线上形态:agy 的生成请求是流式写出(Transfer-Encoding: chunked),
// 控制面小请求带 Content-Length。
type BodyMode int

const (
	// BodyNone 无请求体(GET)。
	BodyNone BodyMode = iota
	// BodyLength 带 Content-Length(控制面 POST)。
	BodyLength
	// BodyChunked 不给长度,Go 自动分块发送(streamGenerateContent)。
	BodyChunked
)

// Spec 描述一个要发往 Google 的请求。头部只设这几个,其余(Host、Content-Length /
// Transfer-Encoding、Accept-Encoding: gzip)由 net/http 按 agy 同样的规则补齐,
// 线上顺序自然是 Host / User-Agent / 长度或分块 / Authorization / Content-Type / Accept-Encoding。
type Spec struct {
	Method      string
	URL         string
	Body        []byte
	Mode        BodyMode
	BearerToken string // 空 = 不带 Authorization
	UserAgent   string // 空 = 不设(net/http 自动写 Go-http-client/1.1)
	ContentType string // 空 = 不设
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
	if s.ContentType != "" {
		req.Header.Set("Content-Type", s.ContentType)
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
