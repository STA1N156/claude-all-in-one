package agent

import (
	"encoding/base64"
	"fmt"
	"net/url"
	"path"
	"strings"

	"agywire/internal/media"
)

const userMediaBudget = 24 << 20

// uploadMedia 返回用户附件上行前的版本:图片按既有规则压缩,PDF 等其他媒体保留 MIME 和原始字节。
func uploadMedia(in []InlineData) []InlineData {
	if len(in) == 0 {
		return nil
	}
	out := make([]InlineData, len(in))
	for i, item := range in {
		out[i] = item
		if strings.HasPrefix(item.MimeType, "image/") {
			out[i].MimeType, out[i].Data = media.CompressBase64(item.MimeType, item.Data)
		}
	}
	return out
}

func uploadImages(in []InlineData) []InlineData { return uploadMedia(in) }

func attachmentName(uri string) string {
	if parsed, err := url.Parse(uri); err == nil && parsed.Path != "" {
		if name := path.Base(parsed.Path); name != "." && name != "/" {
			return name
		}
	}
	if uri == "" {
		return "resource"
	}
	return path.Base(uri)
}

func decodedBase64Len(data string) int {
	n := base64.StdEncoding.DecodedLen(len(data))
	if len(data) > 0 && data[len(data)-1] == '=' {
		n--
	}
	if len(data) > 1 && data[len(data)-2] == '=' {
		n--
	}
	if n < 0 {
		return 0
	}
	return n
}

func mediaKind(mimeType string) string {
	if mimeType == "application/pdf" {
		return "pdf"
	}
	if strings.HasPrefix(mimeType, "image/") {
		return "image"
	}
	return "file"
}

func omittedMediaDescriptor(item InlineData, withNameAndPath bool) string {
	size := float64(decodedBase64Len(item.Data)) / (1024 * 1024)
	kind := mediaKind(item.MimeType)
	if withNameAndPath && item.Name != "" && item.Path != "" {
		return fmt.Sprintf("[%s %q (%s, %.1f MB) at %s; omitted: unavailable]", kind, item.Name, item.MimeType, size, item.Path)
	}
	return fmt.Sprintf("[%s (%s, %.1f MB); omitted: unavailable]", kind, item.MimeType, size)
}

func enforceUserMediaBudget(contents []Content) {
	used := 0
	for i := range contents {
		for j, part := range contents[i].Parts {
			if part.Inline == nil || !part.Inline.UserUpload {
				continue
			}
			size := decodedBase64Len(part.Inline.Data)
			if used+size <= userMediaBudget {
				used += size
				continue
			}
			descriptor := omittedMediaDescriptor(*part.Inline, true)
			contents[i].Parts[j] = Part{Text: &descriptor}
		}
	}
}

func titleMediaWithinBudget(in []InlineData) []InlineData {
	out := append([]InlineData(nil), in...)
	used := 0
	for i := range out {
		size := decodedBase64Len(out[i].Data)
		if used+size <= userMediaBudget {
			used += size
			continue
		}
		out[i].Omitted = true
	}
	return out
}

// 签名经网关封装后由客户端原样带回;重建对话时要知道它是哪类模型生成的(见 contentsForTarget)。
// 非 Google 模型生成的签名交出去时加前缀,带回时剥掉;Gemini 签名与旧版交出去的签名不带前缀(按 Gemini/来源不明处理)。
// Claude 生成的另用 sigClaudePrefix(12-06 起):重建时要分出 Claude,才能还原工具步思考(见 Content.ToolThought)。
// 之前交出去的 Claude 签名是 sigNonGeminiPrefix,按「非 Gemini、来源不确定」处理,不还原工具步思考。
const (
	sigNonGeminiPrefix = "agyw-ng:"
	sigClaudePrefix    = "agyw-cl:"
)

func tagSignature(sig string, m ModelInfo) string {
	if sig == "" || !m.IsNonGemini() {
		return sig
	}
	if m.IsClaude() {
		return sigClaudePrefix + sig
	}
	return sigNonGeminiPrefix + sig
}

func untagSignature(s string) (sig string, nonGemini bool) {
	for _, p := range []string{sigClaudePrefix, sigNonGeminiPrefix} {
		if rest, ok := strings.CutPrefix(s, p); ok {
			return rest, true
		}
	}
	return s, false
}

// sigFromClaude:客户端带回的签名是否确定由 Claude 生成。
func sigFromClaude(s string) bool { return strings.HasPrefix(s, sigClaudePrefix) }
