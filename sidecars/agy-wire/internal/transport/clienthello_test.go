package transport

import (
	"bufio"
	"encoding/binary"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"net"
	"os"
	"reflect"
	"testing"
	"time"
)

// helloShape 是 ClientHello 里会暴露客户端身份的字段(随机数、会话 ID、密钥本身除外)。
type helloShape struct {
	Ciphers    []uint16    `json:"ciphers"`
	Extensions []uint16    `json:"extensions"`
	Groups     []uint16    `json:"groups"`
	Sigalgs    []uint16    `json:"sigalgs"`
	ALPN       []string    `json:"alpn"`
	Versions   []uint16    `json:"versions"`
	KeyShare   [][2]uint16 `json:"key_share"` // [group, 公钥长度]
	ECHLen     int         `json:"ech_len"`
}

func u16s(b []byte) []uint16 {
	out := make([]uint16, 0, len(b)/2)
	for i := 0; i+1 < len(b); i += 2 {
		out = append(out, binary.BigEndian.Uint16(b[i:]))
	}
	return out
}

// skipLen 返回 b[off:] 开头 n 字节长度前缀之后的内容,越界返回 false。
func skipLen(b []byte, n int) ([]byte, bool) {
	if len(b) < n {
		return nil, false
	}
	l := 0
	for k := 0; k < n; k++ {
		l = l<<8 | int(b[k])
	}
	if len(b) < n+l {
		return nil, false
	}
	return b[n : n+l], true
}

var errTruncated = errors.New("ClientHello 截断或格式不对")

// parseClientHello 解析一条 TLS 握手记录体(不含 5 字节记录头)。所有长度先校验再切片。
func parseClientHello(body []byte) (helloShape, error) {
	var h helloShape
	if len(body) < 4+2+32 || body[0] != 0x01 { // 握手类型 1 = ClientHello
		return h, errTruncated
	}
	p := 4 + 2 + 32 // 握手头 + legacy_version + random
	sid, ok := skipLen(body[p:], 1)
	if !ok {
		return h, errTruncated
	}
	p += 1 + len(sid)
	cs, ok := skipLen(body[p:], 2)
	if !ok {
		return h, errTruncated
	}
	h.Ciphers = u16s(cs)
	p += 2 + len(cs)
	comp, ok := skipLen(body[p:], 1)
	if !ok {
		return h, errTruncated
	}
	p += 1 + len(comp)
	exts, ok := skipLen(body[p:], 2)
	if !ok {
		return h, errTruncated
	}
	for len(exts) > 0 {
		if len(exts) < 2 {
			return h, errTruncated
		}
		typ := binary.BigEndian.Uint16(exts)
		data, ok := skipLen(exts[2:], 2)
		if !ok {
			return h, errTruncated
		}
		exts = exts[4+len(data):]
		h.Extensions = append(h.Extensions, typ)
		if err := h.parseExt(typ, data); err != nil {
			return h, err
		}
	}
	return h, nil
}

func (h *helloShape) parseExt(typ uint16, data []byte) error {
	switch typ {
	case 10, 13: // supported_groups / signature_algorithms:2 字节长度 + u16 列表
		list, ok := skipLen(data, 2)
		if !ok {
			return errTruncated
		}
		if typ == 10 {
			h.Groups = u16s(list)
		} else {
			h.Sigalgs = u16s(list)
		}
	case 16: // ALPN:2 字节长度 + (1 字节长度 + 名字)*
		list, ok := skipLen(data, 2)
		if !ok {
			return errTruncated
		}
		for len(list) > 0 {
			name, ok := skipLen(list, 1)
			if !ok {
				return errTruncated
			}
			h.ALPN = append(h.ALPN, string(name))
			list = list[1+len(name):]
		}
	case 43: // supported_versions:1 字节长度 + u16 列表
		list, ok := skipLen(data, 1)
		if !ok {
			return errTruncated
		}
		h.Versions = u16s(list)
	case 51: // key_share:2 字节长度 + (group + 2 字节长度 + 公钥)*
		list, ok := skipLen(data, 2)
		if !ok {
			return errTruncated
		}
		for len(list) > 0 {
			if len(list) < 2 {
				return errTruncated
			}
			g := binary.BigEndian.Uint16(list)
			key, ok := skipLen(list[2:], 2)
			if !ok {
				return errTruncated
			}
			h.KeyShare = append(h.KeyShare, [2]uint16{g, uint16(len(key))})
			list = list[4+len(key):]
		}
	case 65037:
		h.ECHLen = len(data)
	}
	return nil
}

type helloResult struct {
	shape helloShape
	err   error
}

// helloProxy 起一个假 HTTPS 代理:应答 CONNECT,读走第一条 TLS 记录(ClientHello)就断开,绝不连上游。
// 解析结果(含错误)送回测试;协程里的 panic 也转成错误,不让整个测试二进制崩掉。
func helloProxy(t *testing.T) (proxyURL string, got chan helloResult) {
	t.Helper()
	ln, err := net.Listen("tcp", "127.0.0.1:0")
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { ln.Close() })
	got = make(chan helloResult, 1)
	go func() {
		var res helloResult
		defer func() {
			if r := recover(); r != nil {
				res = helloResult{err: fmt.Errorf("解析 ClientHello panic: %v", r)}
			}
			got <- res
		}()
		c, err := ln.Accept()
		if err != nil {
			res.err = err
			return
		}
		defer c.Close()
		_ = c.SetDeadline(time.Now().Add(5 * time.Second))
		r := bufio.NewReader(c)
		for {
			l, err := r.ReadString('\n')
			if err != nil {
				res.err = err
				return
			}
			if l == "\r\n" {
				break
			}
		}
		_, _ = c.Write([]byte("HTTP/1.1 200 Connection established\r\n\r\n"))
		hdr := make([]byte, 5)
		if _, err := io.ReadFull(r, hdr); err != nil {
			res.err = err
			return
		}
		if hdr[0] != 0x16 { // 握手记录
			res.err = fmt.Errorf("第一条 TLS 记录类型 %d 不是握手", hdr[0])
			return
		}
		body := make([]byte, binary.BigEndian.Uint16(hdr[3:]))
		if _, err := io.ReadFull(r, body); err != nil {
			res.err = err
			return
		}
		res.shape, res.err = parseClientHello(body)
	}()
	return "http://" + ln.Addr().String(), got
}

// 官方 1.5.28 换了 Go 提交(747bcf6f41),crypto/tls 默认握手跟着变(ECH GREASE、P-384 第二个 key share、
// 不发 signature_algorithms_cert、groups 里 P-384/P-521 排到 X25519 前)。UA 报 1.5.28 而握手还是旧样,
// 一眼就对不上。这里用官方抓到的 ClientHello 做 golden:用错工具链编译,这条测试当场失败。
func TestClientHelloMatchesAgy1528(t *testing.T) {
	raw, err := os.ReadFile("testdata/clienthello_agy_1528.json")
	if err != nil {
		t.Fatal(err)
	}
	var want helloShape
	if err := json.Unmarshal(raw, &want); err != nil {
		t.Fatal(err)
	}
	proxyURL, got := helloProxy(t)
	c, err := ClientFor(proxyURL)
	if err != nil {
		t.Fatal(err)
	}
	c.Timeout = 5 * time.Second
	go func() {
		req, _ := Build(t.Context(), Spec{Method: "GET", URL: "https://daily-cloudcode-pa.googleapis.com/v1internal:loadCodeAssist", UserAgent: UserAgent})
		if resp, err := c.Do(req); err == nil {
			resp.Body.Close()
		}
	}()
	select {
	case res := <-got:
		if res.err != nil {
			t.Fatalf("假代理没拿到完整的 ClientHello: %v", res.err)
		}
		if !reflect.DeepEqual(res.shape, want) {
			t.Fatalf("ClientHello 与官方 1.5.28 不一致(工具链不对?)\n got: %+v\nwant: %+v", res.shape, want)
		}
	case <-time.After(6 * time.Second):
		t.Fatal("假代理没收到 ClientHello")
	}
}
