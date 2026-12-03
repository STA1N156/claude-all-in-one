// Package acp 实现 agy ACP stdio 服务端的 JSON-RPC 2.0 收发(换行分隔 JSON)。
//
// 输出形状照 agy 1.5.9(golden 录到的):响应 {"jsonrpc","result"|"error","id"},
// 通知 {"jsonrpc","method","params"},反向请求 {"jsonrpc","method","params","id":"<字符串序号>"}。
package acp

import (
	"bufio"
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"strconv"
	"sync"
)

// Request 是网关发来的一条请求或通知(ID 为空 = 通知)。
type Request struct {
	ID     json.RawMessage
	Method string
	Params json.RawMessage
}

type inbound struct {
	JSONRPC string          `json:"jsonrpc"`
	ID      json.RawMessage `json:"id,omitempty"`
	Method  string          `json:"method,omitempty"`
	Params  json.RawMessage `json:"params,omitempty"`
	Result  json.RawMessage `json:"result,omitempty"`
	Error   *RPCError       `json:"error,omitempty"`
}

// RPCError 是 JSON-RPC 错误对象。
type RPCError struct {
	Code    int    `json:"code"`
	Message string `json:"message"`
}

func (e *RPCError) Error() string { return fmt.Sprintf("rpc error %d: %s", e.Code, e.Message) }

// Conn 是一条 ACP 连接。写操作并发安全。
type Conn struct {
	mu      sync.Mutex
	w       *bufio.Writer
	nextID  int64
	pending map[string]chan inbound
	pmu     sync.Mutex
}

// NewConn 包装输出流(stdout)。
func NewConn(w io.Writer) *Conn {
	return &Conn{w: bufio.NewWriterSize(w, 64*1024), pending: map[string]chan inbound{}}
}

func (c *Conn) writeLine(b []byte) error {
	c.mu.Lock()
	defer c.mu.Unlock()
	if _, err := c.w.Write(b); err != nil {
		return err
	}
	if err := c.w.WriteByte('\n'); err != nil {
		return err
	}
	return c.w.Flush()
}

func marshal(v any) json.RawMessage {
	b, err := json.Marshal(v)
	if err != nil {
		return json.RawMessage("null")
	}
	return b
}

// Reply 回一个成功结果。result 可以是 json.RawMessage。
func (c *Conn) Reply(id json.RawMessage, result any) error {
	line := fmt.Sprintf(`{"jsonrpc":"2.0","result":%s,"id":%s}`, marshal(result), id)
	return c.writeLine([]byte(line))
}

// ReplyError 回一个错误。
func (c *Conn) ReplyError(id json.RawMessage, code int, msg string) error {
	line := fmt.Sprintf(`{"jsonrpc":"2.0","error":%s,"id":%s}`, marshal(RPCError{Code: code, Message: msg}), id)
	return c.writeLine([]byte(line))
}

// Notify 发通知。
func (c *Conn) Notify(method string, params any) error {
	line := fmt.Sprintf(`{"jsonrpc":"2.0","method":%s,"params":%s}`, marshal(method), marshal(params))
	return c.writeLine([]byte(line))
}

// Call 发反向请求(如 session/request_permission)并等待网关回复。id 用递增字符串(同 agy)。
func (c *Conn) Call(ctx context.Context, method string, params any) (json.RawMessage, error) {
	c.pmu.Lock()
	c.nextID++
	id := strconv.FormatInt(c.nextID, 10)
	ch := make(chan inbound, 1)
	c.pending[id] = ch
	c.pmu.Unlock()
	defer func() {
		c.pmu.Lock()
		delete(c.pending, id)
		c.pmu.Unlock()
	}()
	line := fmt.Sprintf(`{"jsonrpc":"2.0","method":%s,"params":%s,"id":%s}`, marshal(method), marshal(params), marshal(id))
	if err := c.writeLine([]byte(line)); err != nil {
		return nil, err
	}
	select {
	case <-ctx.Done():
		return nil, ctx.Err()
	case resp := <-ch:
		if resp.Error != nil {
			return nil, resp.Error
		}
		return resp.Result, nil
	}
}

// Serve 逐行读网关输入:响应路由给等待中的 Call,请求/通知交给 handle(在新协程里跑)。
// 输入 EOF 时返回 io.EOF。
func (c *Conn) Serve(r io.Reader, handle func(Request)) error {
	sc := bufio.NewScanner(r)
	sc.Buffer(make([]byte, 0, 1<<20), 256<<20) // 单条 prompt 可能很大(长历史/图片)
	for sc.Scan() {
		line := sc.Bytes()
		if len(line) == 0 {
			continue
		}
		var m inbound
		if err := json.Unmarshal(line, &m); err != nil {
			continue
		}
		if m.Method == "" && len(m.ID) > 0 {
			var sid string
			if err := json.Unmarshal(m.ID, &sid); err != nil {
				sid = string(m.ID)
			}
			c.pmu.Lock()
			ch := c.pending[sid]
			c.pmu.Unlock()
			if ch != nil {
				ch <- m
			}
			continue
		}
		req := Request{ID: m.ID, Method: m.Method, Params: m.Params}
		go handle(req)
	}
	if err := sc.Err(); err != nil {
		return err
	}
	return io.EOF
}

// ErrMethodNotFound 用于未实现的方法。
var ErrMethodNotFound = errors.New("method not found")
