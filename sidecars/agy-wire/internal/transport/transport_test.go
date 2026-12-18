package transport

import (
	"bufio"
	"context"
	"net"
	"net/http"
	"strings"
	"testing"
)

// 起一个裸 TCP 服务,把收到的原始请求头按行返回,用来核对线上头顺序。
func rawHeaderServer(t *testing.T) (addr string, got chan []string) {
	t.Helper()
	ln, err := net.Listen("tcp", "127.0.0.1:0")
	if err != nil {
		t.Fatal(err)
	}
	got = make(chan []string, 1)
	go func() {
		c, err := ln.Accept()
		if err != nil {
			return
		}
		defer c.Close()
		r := bufio.NewReader(c)
		var lines []string
		for {
			l, err := r.ReadString('\n')
			if err != nil {
				break
			}
			l = strings.TrimRight(l, "\r\n")
			if l == "" {
				break
			}
			lines = append(lines, l)
		}
		got <- lines
		_, _ = c.Write([]byte("HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n"))
	}()
	t.Cleanup(func() { ln.Close() })
	return ln.Addr().String(), got
}

func headerNames(lines []string) []string {
	var names []string
	for _, l := range lines[1:] {
		names = append(names, strings.SplitN(l, ":", 2)[0])
	}
	return names
}

func TestGenerateRequestHeaderOrderMatchesAgy(t *testing.T) {
	addr, got := rawHeaderServer(t)
	c := &http.Client{Transport: newCloudCodeTransport(nil)}
	req, err := Build(context.Background(), Spec{
		Method: "POST", URL: "http://" + addr + "/v1internal:streamGenerateContent?alt=sse",
		Body: []byte("compressed"), Mode: BodyLength, BearerToken: "x",
		UserAgent: UserAgent, ContentType: "application/json", ContentEncoding: "gzip",
	})
	if err != nil {
		t.Fatal(err)
	}
	resp, err := c.Do(req)
	if err != nil {
		t.Fatal(err)
	}
	resp.Body.Close()
	lines := <-got
	want := []string{"Host", "User-Agent", "Content-Length", "Authorization", "Content-Encoding", "Content-Type", "Accept-Encoding"}
	if g := headerNames(lines); strings.Join(g, ",") != strings.Join(want, ",") {
		t.Fatalf("头顺序 = %v, 想要 %v", g, want)
	}
	if !strings.HasSuffix(lines[0], "HTTP/1.1") {
		t.Fatalf("请求行 %q 不是 HTTP/1.1", lines[0])
	}
}

func TestControlPlaneRequestUsesContentLength(t *testing.T) {
	addr, got := rawHeaderServer(t)
	c := &http.Client{Transport: newCloudCodeTransport(nil)}
	req, _ := Build(context.Background(), Spec{
		Method: "POST", URL: "http://" + addr + "/v1internal:loadCodeAssist",
		Body: []byte(`{"project":"aicode-consumers"}`), Mode: BodyLength, BearerToken: "x",
		UserAgent: UserAgent, ContentType: "application/json",
	})
	resp, err := c.Do(req)
	if err != nil {
		t.Fatal(err)
	}
	resp.Body.Close()
	want := []string{"Host", "User-Agent", "Content-Length", "Authorization", "Content-Type", "Accept-Encoding"}
	if g := headerNames(<-got); strings.Join(g, ",") != strings.Join(want, ",") {
		t.Fatalf("头顺序 = %v, 想要 %v", g, want)
	}
}

func TestPoolRefusesDirect(t *testing.T) {
	if _, err := NewPool().Client(""); err != ErrNoProxy {
		t.Fatalf("空代理应拒绝, got %v", err)
	}
}

func TestALPNHasNoH2(t *testing.T) {
	tr := newCloudCodeTransport(nil)
	for _, p := range tr.TLSClientConfig.NextProtos {
		if p == "h2" {
			t.Fatal("ALPN 里不应有 h2")
		}
	}
	if len(tr.TLSNextProto) != 0 {
		t.Fatal("TLSNextProto 应为空 map(禁用 HTTP/2)")
	}
}

// unified 令牌:X-Aicode-Account-Track 落在 Content-Type 之后、Accept-Encoding 之前(官方 1.5.30 抓包顺序)。
func TestAccountTrackHeaderOrderMatchesAgyUnified(t *testing.T) {
	cases := []struct {
		name string
		spec Spec
		want []string
	}{
		{"控制面", Spec{Method: "POST", Body: []byte(`{"project":"aicode-consumers"}`), Mode: BodyLength,
			BearerToken: "x", UserAgent: UserAgent, ContentType: "application/json", AccountTrack: "consumer"},
			[]string{"Host", "User-Agent", "Content-Length", "Authorization", "Content-Type", "X-Aicode-Account-Track", "Accept-Encoding"}},
		{"fetchConfig GET", Spec{Method: "GET", BearerToken: "x", UserAgent: UserAgent, AccountTrack: "consumer"},
			[]string{"Host", "User-Agent", "Authorization", "X-Aicode-Account-Track", "Accept-Encoding"}},
	}
	for _, tc := range cases {
		addr, got := rawHeaderServer(t)
		c := &http.Client{Transport: newCloudCodeTransport(nil)}
		tc.spec.URL = "http://" + addr + "/v1internal:loadCodeAssist"
		req, err := Build(context.Background(), tc.spec)
		if err != nil {
			t.Fatal(err)
		}
		resp, err := c.Do(req)
		if err != nil {
			t.Fatal(err)
		}
		resp.Body.Close()
		lines := <-got
		if g := headerNames(lines); strings.Join(g, ",") != strings.Join(tc.want, ",") {
			t.Fatalf("%s 头顺序 = %v, 想要 %v", tc.name, g, tc.want)
		}
		found := false
		for _, l := range lines {
			if l == "X-Aicode-Account-Track: consumer" {
				found = true
			}
		}
		if !found {
			t.Fatalf("%s 没有 X-Aicode-Account-Track: consumer: %v", tc.name, lines)
		}
	}
}
