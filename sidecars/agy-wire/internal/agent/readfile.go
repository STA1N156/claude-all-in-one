package agent

import (
	"encoding/base64"
	"encoding/json"
	"fmt"
	"mime"
	"os"
	"path/filepath"
	"strconv"
	"strings"

	"agywire/internal/media"
)

// 内置 read_file 单次读取上限(1.5.28 工具描述原文:at most 800 lines or 46080 bytes)。
const (
	readFileMaxLines = 800
	readFileMaxBytes = 46080
)

// readFile 照官方 1.5.28 执行 agy-wire 自己处理的内置工具(2026-12-10 真实 agent 场景抓包):
//   - update_steps 回 "OK"(固定流程里几乎每轮都有;以前回 "Steps updated." 是没抓到时的占位);
//   - 文本文件:"Showing lines a-b of N" + 每行 "行号: 内容",不带 Created/Completed 时间戳;
//   - 二进制(PDF / 图片):"Showing binary file of type <源文件类型>" + inlineData;图片走与官方
//     逐字节一致的压缩(PNG 大图转 JPEG,inlineData 写压缩后的类型),PDF 原样。
//
// 线上网关只把 PDF 附件落盘让模型用 read_file 读(图片走 image 块),所以生产上实际走到的是 PDF 分支。
// 能读哪些路径见 [`Daemon.readablePath`],其余一律按越界拒绝。conv = 本轮所属会话(cascade)ID。
func (d *Daemon) readFile(fr *FunctionResponse, fc FunctionCall, conv string) {
	if fc.Name == "update_steps" {
		out := "OK"
		fr.Output = &out
		return
	}
	var a struct {
		Path       string `json:"Path"`
		StartLine  int    `json:"StartLine"`
		EndLine    int    `json:"EndLine"`
		ByteOffset int    `json:"ByteOffset"`
	}
	_ = json.Unmarshal(fc.Args, &a)
	clean, ok := d.readablePath(a.Path, conv)
	if !ok {
		fr.Error = strp("Encountered error in tool execution: file " + a.Path + " is outside the allowed workspace")
		return
	}
	raw, err := os.ReadFile(clean)
	if err != nil {
		fr.Error = strp("Encountered error in tool execution: " + err.Error())
		return
	}
	mt := mime.TypeByExtension(filepath.Ext(clean))
	if i := strings.IndexByte(mt, ';'); i > 0 {
		mt = mt[:i]
	}
	if mt == "" || strings.HasPrefix(mt, "text/") {
		out, err := readTextWindow(string(raw), a.StartLine, a.EndLine, a.ByteOffset)
		if err != nil {
			fr.Error = strp("Encountered error in tool execution: " + err.Error())
			return
		}
		fr.Output = &out
		return
	}
	out := "Showing binary file of type " + mt
	fr.Output = &out
	data, upMime := raw, mt
	if strings.HasPrefix(mt, "image/") {
		data, upMime = media.Compress(mt, raw, media.Default)
	}
	fr.Parts = []InlineData{{MimeType: upMime, Data: base64.StdEncoding.EncodeToString(data)}}
}

// readablePath 判断 read_file 能不能读这个路径，能读时返回实际要打开的路径。
//
// 只放行网关本来就落盘给模型读的位置:
//   - <账号目录>/att/        PDF 附件(子目录是进程密钥 + 会话 ID 的哈希，别的会话猜不到);
//   - <账号目录>/workspace/  会话工作目录;
//   - HOME/.gemini/antigravity-cli/brain/<本会话>/  本会话的截断输出与用户上传图片。
//
// 账号目录里的令牌文件(antigravity-oauth-token*,含 refresh token)、keyring 套接字、日志、
// 其它会话的 brain 目录一律拒绝。2026-12-16 修：原先放行整个账号目录(HOME 的上一级),
// 提示注入可以让模型把本号 AT/RT 读出来。
//
// 必须是绝对路径;符号链接解析后再判一次，防止允许目录里的链接指到外面。
func (d *Daemon) readablePath(p, conv string) (string, bool) {
	if p == "" || d.home == "" || !filepath.IsAbs(p) {
		return "", false
	}
	clean := filepath.Clean(p)
	acct := filepath.Dir(d.home)
	roots := []string{filepath.Join(acct, "att"), filepath.Join(acct, "workspace")}
	if conv != "" && conv != "." && conv != ".." && !strings.ContainsAny(conv, `/\`) {
		roots = append(roots, filepath.Join(d.home, ".gemini", "antigravity-cli", "brain", conv))
	}
	if !underAny(clean, roots) {
		return "", false
	}
	resolved, err := filepath.EvalSymlinks(clean)
	if err != nil {
		// 不存在等情况：路径本身在允许范围内，交给 ReadFile 报原来的错误。
		return clean, true
	}
	realRoots := make([]string, 0, len(roots))
	for _, r := range roots {
		if rr, err := filepath.EvalSymlinks(r); err == nil {
			realRoots = append(realRoots, rr)
		} else {
			realRoots = append(realRoots, r)
		}
	}
	if !underAny(resolved, realRoots) {
		return "", false
	}
	return resolved, true
}

// underAny:p 是否严格位于某个 root 目录之内(不含 root 本身)。
func underAny(p string, roots []string) bool {
	for _, r := range roots {
		if strings.HasPrefix(p, r+string(os.PathSeparator)) {
			return true
		}
	}
	return false
}

// readTextWindow 按官方格式取一段文本:行号从 1 起,文件末尾的换行不算一行;
// 一次最多 800 行。超过 46080 字节时用官方的「Partial read」头,按 ByteOffset 续读。
// TODO(待抓包):超限续读时正文是否仍带行号前缀、头后面是否还有续读提示,样本里没有,先按带行号的切片输出;
// 线上只读 PDF,走不到这里。
func readTextWindow(text string, start, end, byteOffset int) (string, error) {
	lines := strings.Split(text, "\n")
	if len(lines) > 0 && lines[len(lines)-1] == "" {
		lines = lines[:len(lines)-1]
	}
	n := len(lines)
	if start < 1 {
		start = 1
	}
	if end < 1 || end > n {
		end = n
	}
	if n > 0 && start > n {
		return "", fmt.Errorf("StartLine %d is beyond the end of the file (%d lines)", start, n)
	}
	if end-start+1 > readFileMaxLines {
		end = start + readFileMaxLines - 1
	}
	var b strings.Builder
	for i := start; i <= end; i++ {
		b.WriteString(strconv.Itoa(i))
		b.WriteString(": ")
		b.WriteString(lines[i-1])
		if i < end {
			b.WriteByte('\n')
		}
	}
	body := b.String()
	if len(body) <= readFileMaxBytes && byteOffset <= 0 {
		return fmt.Sprintf("Showing lines %d-%d of %d\n", start, end, n) + body, nil
	}
	off := min(max(byteOffset, 0), len(body))
	for off > 0 && off < len(body) && isContinuation(body[off]) {
		off--
	}
	stop := min(off+readFileMaxBytes, len(body))
	for stop > off && stop < len(body) && isContinuation(body[stop]) {
		stop--
	}
	// 官方 1.5.28 抓包(F2/F3):没读完时提示下次的 ByteOffset,读到末尾时只有一句号。
	head := fmt.Sprintf("Partial read (lines %d-%d of %d). Showing bytes %d-%d of %d in this line range",
		start, end, n, off, stop, len(body))
	if stop < len(body) {
		head += fmt.Sprintf(", truncated at the %d-byte limit. To read the rest of this line range, "+
			"call this tool again with the same StartLine and EndLine and ByteOffset=%d.\n", readFileMaxBytes, stop)
	} else {
		head += ".\n"
	}
	return head + body[off:stop], nil
}
