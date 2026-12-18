package agent

import (
	"encoding/base64"
	"os"
	"path/filepath"
	"strings"
	"testing"
	"time"
)

func TestConversationIDTraversalIsRejectedBeforeBrainWrites(t *testing.T) {
	d := &Daemon{home: t.TempDir()}
	data := base64.StdEncoding.EncodeToString([]byte("x"))
	for _, conv := range []string{"../escape", "a/b", `a\b`, "a..b"} {
		if validConversationID(conv) {
			t.Errorf("会话 ID %q 应判为非法", conv)
		}
		if _, err := d.saveUploads(conv, []InlineData{{MimeType: "image/png", Data: data}}, time.Unix(1, 0)); err == nil {
			t.Errorf("saveUploads 应拒绝会话 ID %q", conv)
		}
		if _, _, err := d.offloadMCPMedia(conv, 1, 0, "image/png", data); err == nil {
			t.Errorf("offloadMCPMedia 应拒绝会话 ID %q", conv)
		}
		full := strings.Repeat("x", toolOutputLimit+1)
		if got := d.finishToolOutput(conv, 1, full); got != full {
			t.Errorf("非法会话 ID 不应生成指向落盘文件的截断结果: %q", conv)
		}
	}
	if _, err := os.Stat(filepath.Join(d.home, ".gemini", "antigravity-cli", "brain")); !os.IsNotExist(err) {
		t.Fatalf("非法会话 ID 不应创建 brain 目录: %v", err)
	}
}
