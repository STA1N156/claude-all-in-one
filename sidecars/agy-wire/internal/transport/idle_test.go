package transport

import (
	"context"
	"errors"
	"io"
	"net/http"
	"net/http/httptest"
	"testing"
	"time"
)

// hangUntilGone 先读完请求体(否则 HTTP/1.1 服务端察觉不到客户端断开),再等客户端走掉;
// 5 秒兜底,测试失败时也不会把整个包挂到 go test 的 10 分钟超时。
func hangUntilGone(r *http.Request) {
	_, _ = io.Copy(io.Discard, r.Body)
	select {
	case <-r.Context().Done():
	case <-time.After(5 * time.Second):
	}
}

func streamSpec(url string) Spec {
	return Spec{Method: "POST", URL: url, Body: []byte(`{}`), Mode: BodyChunked, UserAgent: UserAgent}
}

// 首包之后上游挂住:超过空闲时长,读返回 ErrStreamIdle,而不是一直等。
func TestDoStreamIdleAfterFirstChunk(t *testing.T) {
	srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		_, _ = io.Copy(io.Discard, r.Body)
		_, _ = w.Write([]byte("data: {}\n\n"))
		w.(http.Flusher).Flush()
		hangUntilGone(r)
	}))
	defer srv.Close()
	resp, err := DoStream(context.Background(), srv.Client(), streamSpec(srv.URL), 150*time.Millisecond)
	if err != nil {
		t.Fatalf("DoStream: %v", err)
	}
	defer resp.Body.Close()
	buf := make([]byte, 64)
	if n, err := resp.Body.Read(buf); err != nil || n == 0 {
		t.Fatalf("首包应读到数据: n=%d err=%v", n, err)
	}
	start := time.Now()
	_, err = io.ReadAll(resp.Body)
	if !errors.Is(err, ErrStreamIdle) {
		t.Fatalf("应报流式空闲超时,得到 %v", err)
	}
	if el := time.Since(start); el > 2*time.Second {
		t.Fatalf("超时太慢: %v", el)
	}
}

// 响应头迟迟不来也算空闲(agy 在 Client.Do 之前就起计时)。
func TestDoStreamIdleBeforeHeaders(t *testing.T) {
	srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		hangUntilGone(r)
	}))
	defer srv.Close()
	_, err := DoStream(context.Background(), srv.Client(), streamSpec(srv.URL), 150*time.Millisecond)
	if !errors.Is(err, ErrStreamIdle) {
		t.Fatalf("应报流式空闲超时,得到 %v", err)
	}
}

// 持续有数据(间隔短于空闲时长)就不超时:每次读到数据都会重置计时。
func TestDoStreamResetsOnData(t *testing.T) {
	srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		for i := 0; i < 6; i++ {
			_, _ = w.Write([]byte("data: {}\n\n"))
			w.(http.Flusher).Flush()
			time.Sleep(60 * time.Millisecond)
		}
	}))
	defer srv.Close()
	resp, err := DoStream(context.Background(), srv.Client(), streamSpec(srv.URL), 150*time.Millisecond)
	if err != nil {
		t.Fatalf("DoStream: %v", err)
	}
	defer resp.Body.Close()
	if _, err := io.ReadAll(resp.Body); err != nil {
		t.Fatalf("总时长超过空闲时长但一直有数据,不应超时: %v", err)
	}
}

func TestStreamIdleTimeoutIs600s(t *testing.T) {
	if StreamIdleTimeout != 600*time.Second {
		t.Fatalf("1.5.10 起是 600s,当前 %v", StreamIdleTimeout)
	}
}
