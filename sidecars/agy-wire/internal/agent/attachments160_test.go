package agent

import (
	"bytes"
	"context"
	"encoding/base64"
	"encoding/json"
	"io"
	"os"
	"path/filepath"
	"strings"
	"testing"

	"agywire/internal/acp"
)

func TestSessionPromptResourcePDFStaysInline(t *testing.T) {
	cat := familyTestCatalog(t)
	home := t.TempDir()
	s := &Session{ID: "s", Trajectory: "traj", ModelID: cat.DefaultModel}
	d := &Daemon{ctx: context.Background(), conn: acp.NewConn(io.Discard), home: home,
		sessions: map[string]*Session{"s": s}, mcpServers: map[string]int{}}
	d.ctrl.ready = make(chan struct{})
	close(d.ctrl.ready)
	d.ctrl.catalog = cat
	var generated []byte
	d.testGen = func(body []byte) (*genResult, error) {
		generated = append([]byte(nil), body...)
		return &genResult{text: "ok"}, nil
	}
	pdf := []byte("%PDF-1.4\nAGY-PDF-MARKER-160\n")
	raw, _ := json.Marshal(map[string]any{
		"sessionId": "s",
		"prompt": []any{
			map[string]any{"type": "text", "text": "read PDF"},
			map[string]any{"type": "resource", "resource": map[string]any{
				"uri": "file:///tmp/probe.pdf", "mimeType": "application/pdf", "blob": base64.StdEncoding.EncodeToString(pdf),
			}},
		},
	})
	if _, err := d.sessionPrompt(raw); err != nil {
		t.Fatal(err)
	}
	var request struct {
		Request struct {
			Contents []struct {
				Parts []struct {
					Inline *struct {
						MimeType string `json:"mimeType"`
						Data     string `json:"data"`
					} `json:"inlineData"`
				} `json:"parts"`
			} `json:"contents"`
		} `json:"request"`
	}
	if err := json.Unmarshal(generated, &request); err != nil {
		t.Fatal(err)
	}
	var inline *struct {
		MimeType string `json:"mimeType"`
		Data     string `json:"data"`
	}
	for _, content := range request.Request.Contents {
		for _, part := range content.Parts {
			if part.Inline != nil {
				inline = part.Inline
			}
		}
	}
	if inline == nil || inline.MimeType != "application/pdf" || inline.Data != base64.StdEncoding.EncodeToString(pdf) {
		t.Fatalf("PDF 未原样 inline: %+v", inline)
	}
	user := s.Contents[0].Parts[0].Text
	if strings.Contains(*user, "The user has uploaded 1 image(s)") {
		t.Fatalf("PDF 不应写进图片元数据: %s", *user)
	}
	matches, err := filepath.Glob(filepath.Join(home, ".gemini", "antigravity-cli", "brain", "s", ".user_uploaded", "uploaded_media_0_*.pdf"))
	if err != nil || len(matches) != 1 {
		t.Fatalf("PDF 落盘路径不对: %v %v", matches, err)
	}
	saved, err := os.ReadFile(matches[0])
	if err != nil || !bytes.Equal(saved, pdf) {
		t.Fatalf("PDF 落盘字节不对: %v", err)
	}
}

func TestUserMediaBudgetUsesWholeFilesAndDescriptor(t *testing.T) {
	data := strings.Repeat("A", 12_582_912) // 解码后恰好 9 MiB
	items := make([]InlineData, 3)
	parts := []Part{{Text: strp("request")}}
	for i := range items {
		items[i] = InlineData{MimeType: "application/pdf", Data: data, Name: "large-" + string(rune('0'+i)) + ".pdf",
			Path: "/h/uploaded_media.pdf", UserUpload: true}
		parts = append(parts, Part{Inline: &items[i]})
	}
	contents := []Content{{Role: "user", Parts: parts}}
	enforceUserMediaBudget(contents)
	if contents[0].Parts[1].Inline == nil || contents[0].Parts[2].Inline == nil {
		t.Fatal("前两份 9 MiB PDF 应 inline")
	}
	third := contents[0].Parts[3]
	want := `[pdf "large-2.pdf" (application/pdf, 9.0 MB) at /h/uploaded_media.pdf; omitted: unavailable]`
	if third.Inline != nil || third.Text == nil || *third.Text != want {
		t.Fatalf("第三份 PDF 降级不对: %+v", third)
	}
}

func TestCheckpointCarriesPDFAndGenericOmission(t *testing.T) {
	small := InlineData{MimeType: "application/pdf", Data: base64.StdEncoding.EncodeToString([]byte("%PDF")), UserUpload: true}
	huge := InlineData{MimeType: "application/pdf", Data: strings.Repeat("A", base64.StdEncoding.EncodedLen(userMediaBudget+1)), UserUpload: true}
	media := titleMediaWithinBudget([]InlineData{small, huge})
	body := RenderTitle("cascade", "title", media)
	text := string(body)
	if !strings.Contains(text, `"mimeType":"application/pdf"`) || !strings.Contains(text, `"data":"JVBERg=="`) {
		t.Fatalf("checkpoint 未携带 PDF: %s", text)
	}
	if !strings.Contains(text, `[pdf (application/pdf, 24.0 MB); omitted: unavailable]`) {
		t.Fatalf("checkpoint 降级描述不对: %s", text)
	}
	if strings.Contains(text, "uploaded_media") || strings.Contains(text, "large-") {
		t.Fatalf("checkpoint 降级描述不应带文件名或路径: %s", text)
	}
}
