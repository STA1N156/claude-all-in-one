package agent

import (
	"encoding/base64"
	"fmt"
	"mime"
	"net/url"
	"os"
	"path/filepath"
	"strconv"
	"strings"
)

func normalizeMCPMime(mimeType string) string {
	if strings.EqualFold(mimeType, "image/jpg") {
		return "image/jpeg"
	}
	return mimeType
}

func (d *Daemon) offloadMCPMedia(conv string, step, index int, mimeType, data string) (InlineData, string, error) {
	mimeType = normalizeMCPMime(mimeType)
	inline := InlineData{MimeType: mimeType, Data: data}
	if !validConversationID(conv) {
		return inline, "", fmt.Errorf("会话 ID 含非法路径字符")
	}
	raw, err := base64.StdEncoding.DecodeString(data)
	if err != nil {
		return inline, "", err
	}
	ext := ".bin"
	if extensions, _ := mime.ExtensionsByType(mimeType); len(extensions) > 0 {
		ext = extensions[0]
	}
	if mimeType == "image/jpeg" {
		ext = ".jpg"
	}
	path := filepath.Join(d.home, ".gemini", "antigravity-cli", "brain", conv,
		".system_generated", "steps", strconv.Itoa(step), fmt.Sprintf("media_%d%s", index, ext))
	if err := os.MkdirAll(filepath.Dir(path), 0o700); err != nil {
		return inline, "", err
	}
	if err := os.WriteFile(path, raw, 0o600); err != nil {
		return inline, "", err
	}
	return inline, (&url.URL{Scheme: "file", Path: path}).String(), nil
}

func appendOffloadedOutput(output, uri string) string {
	if output != "" && !strings.HasSuffix(output, "\n") {
		output += "\n"
	}
	return output + "[Resource offloaded to " + uri + "]"
}
