// Package agent 是「agy 替身」的核心:一个进程对应一个账号,对网关说 ACP,对 Google 说和
// agy 1.6.0 逐字节一致的 CCPA 协议。
package agent

import (
	"context"
	_ "embed"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"log"
	"net/http"
	"os"
	"sync"
	"time"

	"agywire/internal/acp"
	"agywire/internal/transport"
)

//go:embed assets/acp_initialize_result.json
var initializeResult []byte

//go:embed assets/acp_session_templates.json
var sessionTemplatesRaw []byte

// Daemon 是一个 agy 进程的全部状态。
type Daemon struct {
	ctx    context.Context
	conn   *acp.Conn
	home   string
	proxy  string
	tokens *TokenSource

	httpOnce sync.Once
	http     *http.Client
	httpErr  error

	ctrl ctrlState

	mu         sync.Mutex
	sessions   map[string]*Session
	mcpServers map[string]int // 进程内已注册的 MCP 服务器名 → 次数(同名第二次起加哈希后缀)

	testSuffixIdx int

	// wire:协议模式 v2 的对话存储(`_wire/chat`)。
	wire *wireStore

	// health:各上游模型在本号上最近一次生成成功的时刻(识别谷歌内容风控伪装的 429,见 promptblock.go)。
	health modelHealth

	// testGen 仅供测试:替换真实生成请求(返回模型结果);设了它也不起标题。
	testGen func(body []byte) (*genResult, error)
	// testGenRetry / testBackoff 仅供测试:替换单次生成但仍走重试循环、替换退避时长(promptblock_test.go)。
	testGenRetry func(body []byte) (*genResult, error)
	testBackoff  func(attempt int) time.Duration

	// testCtrl 仅供测试:替换控制面请求(controlCall / anonGet),记录发了什么、按顺序回假数据。
	testCtrl func(method, url string, body []byte) ([]byte, int, error)
	// pace 控制面各步之间停多久(nil = defaultPace;测试换成 0 跑得快)。
	pace func(paceStep) time.Duration

	// monitorSend 仅供测试替换;nil = 走真实的 callMonitor。
	monitorSend func(ctx context.Context, body []byte, timeout time.Duration) monitorResult
}

// NewDaemon 用 agy 进程的环境构造(HOME / HTTPS_PROXY 由网关按账号设置)。
func NewDaemon(ctx context.Context, out io.Writer) *Daemon {
	home, _ := os.UserHomeDir()
	proxy := firstEnv("HTTPS_PROXY", "https_proxy", "ALL_PROXY", "all_proxy")
	return &Daemon{
		ctx:        ctx,
		conn:       acp.NewConn(out),
		home:       home,
		proxy:      proxy,
		tokens:     NewTokenSource(home),
		sessions:   map[string]*Session{},
		mcpServers: map[string]int{},
		wire:       newWireStore(home),
		ctrl:       ctrlState{ready: make(chan struct{})},
	}
}

func firstEnv(keys ...string) string {
	for _, k := range keys {
		if v := os.Getenv(k); v != "" {
			return v
		}
	}
	return ""
}

func (d *Daemon) client() (*http.Client, error) {
	d.httpOnce.Do(func() { d.http, d.httpErr = transport.ClientFor(d.proxy) })
	return d.http, d.httpErr
}

// anonGet 发不带凭据、不设 UA 的 GET(头像图片,同 agy)。
func (d *Daemon) anonGet(ctx context.Context, url string) ([]byte, int, error) {
	ctx, cancel := context.WithTimeout(ctx, controlCallTimeout)
	defer cancel()
	if d.testCtrl != nil {
		return d.testCtrl("GET", url, nil)
	}
	c, err := d.client()
	if err != nil {
		return nil, 0, err
	}
	req, err := transport.Build(ctx, transport.Spec{Method: "GET", URL: url})
	if err != nil {
		return nil, 0, err
	}
	resp, err := c.Do(req)
	if err != nil {
		return nil, 0, err
	}
	defer resp.Body.Close()
	b, err := io.ReadAll(io.LimitReader(resp.Body, 4<<20))
	return b, resp.StatusCode, err
}

// Run 读 stdin 上的 ACP 请求直到 EOF。控制面等收到 initialize 才开始(1.5.27:进程起来后、
// initialize 之前一个请求都不发;1.5.23 及以前的 agy-wire 在进程启动时就发)。
func (d *Daemon) Run(in io.Reader) error {
	return d.conn.Serve(in, d.dispatch)
}

func (d *Daemon) dispatch(req acp.Request) {
	var result any
	var err error
	switch req.Method {
	case "initialize":
		d.startControlPlane(d.ctx)
		result = json.RawMessage(initializeResult)
	case "session/new":
		result, err = d.sessionNew(req.Params)
	case "session/set_model":
		result, err = d.sessionSetModel(req.Params)
	case "session/set_config_option":
		result, err = d.sessionSetConfigOption(req.Params)
	case "session/prompt":
		result, err = d.sessionPrompt(req.Params)
	case "session/cancel":
		d.sessionCancel(req.Params)
		return // 通知,无回复
	case "session/close":
		result, err = d.sessionClose(req.Params)
	case "session/resume":
		result, err = d.sessionResume(req.Params)
	case "_wire/chat":
		result, err = d.wireChat(req.Params)
	case "_wire/quota":
		ctx, cancel := context.WithTimeout(d.ctx, quotaRPCTimeout)
		result, err = d.wireQuota(ctx)
		cancel()
	case "_wire/cancel":
		var c struct {
			RouteID string `json:"routeId"`
		}
		if json.Unmarshal(req.Params, &c) == nil && c.RouteID != "" {
			d.wire.cancel(c.RouteID)
		}
		return // 通知,无回复
	default:
		if len(req.ID) > 0 {
			_ = d.conn.ReplyError(req.ID, -32601, fmt.Sprintf("Method not found: %s", req.Method))
		}
		return
	}
	if len(req.ID) == 0 {
		return
	}
	if err != nil {
		code := -32603
		if err == ErrAuth {
			code = -32000
		}
		_ = d.conn.ReplyError(req.ID, code, gatewayErrorMessage(err))
		return
	}
	if err := d.conn.Reply(req.ID, result); err != nil {
		log.Printf("ACP 回复失败: %v", err)
	}
}

func (d *Daemon) session(id string) (*Session, error) {
	d.mu.Lock()
	defer d.mu.Unlock()
	s, ok := d.sessions[id]
	if !ok {
		return nil, fmt.Errorf("Session not found: %s", id)
	}
	return s, nil
}

func (d *Daemon) update(sessionID string, update map[string]any) {
	_ = d.conn.Notify("session/update", map[string]any{"sessionId": sessionID, "update": update})
}

// gatewayErrorMessage:回给网关的错误文案 = Error() + 能透过包装找到的 APIError 的 GatewayHint。
func gatewayErrorMessage(err error) string {
	msg := err.Error()
	var ae *APIError
	if errors.As(err, &ae) {
		msg += ae.GatewayHint()
	}
	return msg
}
