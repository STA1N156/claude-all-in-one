package agent

import (
	"os"
	"path/filepath"
	"testing"
	"time"
)

func writeTokenFile(t *testing.T, home, body string) {
	t.Helper()
	dir := filepath.Join(home, ".gemini", "antigravity-cli")
	if err := os.MkdirAll(dir, 0o700); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(dir, "antigravity-oauth-token"), []byte(body), 0o600); err != nil {
		t.Fatal(err)
	}
}

// unified 令牌带 X-Aicode-Account-Track(值 = auth_method);旧登录令牌、未知 auth_method 不带。
func TestAccountTrackOnlyForUnifiedTokens(t *testing.T) {
	exp := time.Now().Add(time.Hour).UTC().Format(time.RFC3339Nano)
	cases := []struct {
		name, body, want string
	}{
		{"unified consumer", `{"token":{"access_token":"ya29.a","expiry":"` + exp + `"},"auth_method":"consumer","unified":true}`, "consumer"},
		{"unified business", `{"token":{"access_token":"ya29.a","expiry":"` + exp + `"},"auth_method":"business","unified":true}`, "business"},
		{"旧登录", `{"token":{"access_token":"ya29.a","expiry":"` + exp + `"},"auth_method":"consumer"}`, ""},
		{"未知取值", `{"token":{"access_token":"ya29.a","expiry":"` + exp + `"},"auth_method":"weird","unified":true}`, ""},
	}
	for _, tc := range cases {
		home := t.TempDir()
		writeTokenFile(t, home, tc.body)
		ts := NewTokenSource(home)
		if got := ts.AccountTrack(); got != tc.want {
			t.Fatalf("%s: AccountTrack = %q, 想要 %q", tc.name, got, tc.want)
		}
	}
	// 令牌过期 / 文件缺失:不带
	home := t.TempDir()
	writeTokenFile(t, home, `{"token":{"access_token":"ya29.a","expiry":"2000-01-01T00:00:00Z"},"auth_method":"consumer","unified":true}`)
	if got := NewTokenSource(home).AccountTrack(); got != "" {
		t.Fatalf("过期令牌 AccountTrack = %q", got)
	}
	if got := NewTokenSource(t.TempDir()).AccountTrack(); got != "" {
		t.Fatalf("无文件 AccountTrack = %q", got)
	}
	var nilTS *TokenSource
	if nilTS.AccountTrack() != "" {
		t.Fatal("nil TokenSource 应返回空")
	}
}
