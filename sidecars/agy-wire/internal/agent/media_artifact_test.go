package agent

import (
	"bytes"
	"encoding/base64"
	"os"
	"path/filepath"
	"strings"
	"testing"
)

func TestMCPMediaAliasAndArtifactOffload(t *testing.T) {
	d := &Daemon{home: filepath.Join(t.TempDir(), "桌面")}
	raw := []byte{0xff, 0xd8, 0xff, 0x00, 0x01}
	inline, uri, err := d.offloadMCPMedia("conv", 2, 0, "image/jpg", base64.StdEncoding.EncodeToString(raw))
	if err != nil {
		t.Fatal(err)
	}
	if inline.MimeType != "image/jpeg" || inline.Data != base64.StdEncoding.EncodeToString(raw) {
		t.Fatalf("inlineData 被改变: %+v", inline)
	}
	path := filepath.Join(d.home, ".gemini", "antigravity-cli", "brain", "conv", ".system_generated", "steps", "2", "media_0.jpg")
	got, err := os.ReadFile(path)
	if err != nil || !bytes.Equal(got, raw) {
		t.Fatalf("artifact 字节不对: %v %x", err, got)
	}
	if !strings.HasPrefix(uri, "file://") || !strings.Contains(uri, "%E6%A1%8C%E9%9D%A2") || !strings.HasSuffix(uri, "/media_0.jpg") {
		t.Fatalf("artifact URI 不对: %s", uri)
	}
	output := appendOffloadedOutput("MCP-UA-160-OK", uri)
	want := "MCP-UA-160-OK\n[Resource offloaded to " + uri + "]"
	if output != want {
		t.Fatalf("output = %q,应为 %q", output, want)
	}
}
