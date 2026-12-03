package agent

import (
	"encoding/json"
	"errors"
	"os"
	"path/filepath"
	"sync"
	"time"
)

// ErrAuth 表示没有可用令牌;按 agy 的 -32000 "Authentication required" 回给网关(网关判 TokenInvalid)。
var ErrAuth = errors.New("Authentication required")

// TokenSource 读取网关托管的令牌文件。容器内(/.dockerenv 存在)agy 走文件存储:
// $HOME/.gemini/antigravity-cli/antigravity-oauth-token;网关的钥匙串桩负责写入与轮换。
// 第一期不自己刷新:IDE 链令牌由网关在到期前换进程(与线上 agy 进程的现状一致)。
type TokenSource struct {
	path string
	mu   sync.Mutex
	tok  string
	exp  time.Time
	mod  time.Time
}

// NewTokenSource 按 HOME 定位令牌文件。
func NewTokenSource(home string) *TokenSource {
	return &TokenSource{path: filepath.Join(home, ".gemini", "antigravity-cli", "antigravity-oauth-token")}
}

type storedToken struct {
	Token struct {
		AccessToken string `json:"access_token"`
		Expiry      string `json:"expiry"`
	} `json:"token"`
}

// AccessToken 返回当前有效的 access token(文件变动即重读)。
func (t *TokenSource) AccessToken() (string, error) {
	t.mu.Lock()
	defer t.mu.Unlock()
	st, err := os.Stat(t.path)
	if err != nil {
		return "", ErrAuth
	}
	if !st.ModTime().Equal(t.mod) || t.tok == "" {
		raw, err := os.ReadFile(t.path)
		if err != nil {
			return "", ErrAuth
		}
		var s storedToken
		if err := json.Unmarshal(raw, &s); err != nil || s.Token.AccessToken == "" {
			return "", ErrAuth
		}
		t.tok = s.Token.AccessToken
		t.exp, _ = time.Parse(time.RFC3339Nano, s.Token.Expiry)
		t.mod = st.ModTime()
	}
	if !t.exp.IsZero() && time.Now().After(t.exp) {
		return "", ErrAuth
	}
	return t.tok, nil
}

// invalidate 丢掉缓存的令牌,下次强制重读文件。
func (t *TokenSource) invalidate() {
	if t == nil {
		return
	}
	t.mu.Lock()
	t.tok, t.mod = "", time.Time{}
	t.mu.Unlock()
}
