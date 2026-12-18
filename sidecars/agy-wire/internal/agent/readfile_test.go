package agent

import (
	"bytes"
	"encoding/base64"
	"encoding/json"
	"image"
	"image/color"
	"image/png"
	"math/rand/v2"
	"os"
	"path/filepath"
	"strconv"
	"strings"
	"testing"
)

// 12-10 官方 1.5.28 抓包(场景 C,内置 read_file 读 calculator.py)原文。
const calculatorPy = "def add(a, b):\n    return a + b\n\n\ndef divide(a, b):\n    if b == 0:\n        raise ValueError(\"division by zero\")\n    return a / b\n\n\ndef average(values):\n    if not values:\n        raise ValueError(\"empty values\")\n    return sum(values) / len(values)\n"

const calculatorOfficial = "Showing lines 1-14 of 14\n1: def add(a, b):\n2:     return a + b\n3: \n4: \n5: def divide(a, b):\n6:     if b == 0:\n7:         raise ValueError(\"division by zero\")\n8:     return a / b\n9: \n10: \n11: def average(values):\n12:     if not values:\n13:         raise ValueError(\"empty values\")\n14:     return sum(values) / len(values)"

// readFileDaemon 造一个 HOME 在临时目录下的 Daemon,返回本会话附件目录 <账号目录>/att/sess
// (read_file 只许读附件、工作区与本会话 brain 目录)。
func readFileDaemon(t *testing.T) (*Daemon, string) {
	t.Helper()
	base := t.TempDir()
	att := filepath.Join(base, "att", "sess")
	if err := os.MkdirAll(att, 0o700); err != nil {
		t.Fatal(err)
	}
	return &Daemon{home: filepath.Join(base, "home")}, att
}

// testConv 是 callReadFile 用的会话 ID。
const testConv = "conv-1"

func callReadFile(t *testing.T, d *Daemon, args map[string]any) *FunctionResponse {
	t.Helper()
	raw, _ := json.Marshal(args)
	fr := &FunctionResponse{ID: "x", Name: "read_file"}
	d.readFile(fr, FunctionCall{ID: "x", Name: "read_file", Args: raw}, testConv)
	return fr
}

func TestReadFileTextMatchesOfficial(t *testing.T) {
	d, base := readFileDaemon(t)
	p := filepath.Join(base, "calculator.py")
	if err := os.WriteFile(p, []byte(calculatorPy), 0o600); err != nil {
		t.Fatal(err)
	}
	fr := callReadFile(t, d, map[string]any{"Path": p})
	if fr.Error != nil || fr.Output == nil {
		t.Fatalf("读文本出错: %+v", fr)
	}
	if *fr.Output != calculatorOfficial {
		t.Fatalf("文本格式与官方不一致\n got: %q\nwant: %q", *fr.Output, calculatorOfficial)
	}
	if len(fr.Parts) != 0 {
		t.Fatal("文本不该带 inlineData")
	}
}

func TestReadFileTextWindowAndLimits(t *testing.T) {
	var b strings.Builder
	for i := 1; i <= 900; i++ {
		b.WriteString("line\n")
	}
	got, err := readTextWindow(b.String(), 0, 0, 0)
	if err != nil || !strings.HasPrefix(got, "Showing lines 1-800 of 900\n1: line\n") || !strings.HasSuffix(got, "\n800: line") {
		t.Fatalf("一次最多 800 行: err=%v head=%q", err, got[:40])
	}
	got, _ = readTextWindow(b.String(), 801, 0, 0)
	if !strings.HasPrefix(got, "Showing lines 801-900 of 900\n801: line") {
		t.Fatalf("StartLine 续读: %q", got[:40])
	}
	big := strings.Repeat(strings.Repeat("字", 100)+"\n", 200) // 每行 300+ 字节,200 行远超 46080
	got, _ = readTextWindow(big, 0, 0, 0)
	if !strings.HasPrefix(got, "Partial read (lines 1-200 of 200). Showing bytes 0-") {
		t.Fatalf("超字节上限应是 Partial read 头: %q", got[:80])
	}
	body := got[strings.IndexByte(got, '\n')+1:]
	if len(body) > readFileMaxBytes || !strings.HasPrefix(body, "1: 字") {
		t.Fatalf("正文 %d 字节,应不超过 %d", len(body), readFileMaxBytes)
	}
	if _, err := readTextWindow("a\nb\n", 5, 0, 0); err == nil {
		t.Fatal("StartLine 超出文件应报错")
	}
}

func TestReadFilePDFUnchanged(t *testing.T) {
	d, base := readFileDaemon(t)
	pdf := []byte("%PDF-1.7\n%\xe2\xe3\xcf\xd3\nfake body\n%%EOF\n")
	p := filepath.Join(base, "doc.pdf")
	if err := os.WriteFile(p, pdf, 0o600); err != nil {
		t.Fatal(err)
	}
	fr := callReadFile(t, d, map[string]any{"Path": p})
	if fr.Output == nil || *fr.Output != "Showing binary file of type application/pdf" {
		t.Fatalf("PDF 输出应只有一行类型说明(不带时间戳): %+v", fr.Output)
	}
	if len(fr.Parts) != 1 || fr.Parts[0].MimeType != "application/pdf" || fr.Parts[0].Data != base64.StdEncoding.EncodeToString(pdf) {
		t.Fatalf("PDF 应原样上传: %+v", fr.Parts)
	}
}

// 官方读 PNG:output 写源类型 image/png,inlineData 是压缩后的 JPEG(固定流程 362KB PNG → 219KB JPEG,
// 与 media.Compress(media.Default) 逐字节一致)。
func TestReadFileLargePNGTranscodedLikeOfficial(t *testing.T) {
	d, base := readFileDaemon(t)
	img := image.NewRGBA(image.Rect(0, 0, 600, 600))
	r := rand.New(rand.NewPCG(1, 2))
	for y := 0; y < 600; y++ {
		for x := 0; x < 600; x++ {
			img.Set(x, y, color.RGBA{uint8(r.IntN(256)), uint8(r.IntN(256)), uint8(r.IntN(256)), 255})
		}
	}
	var buf bytes.Buffer
	if err := png.Encode(&buf, img); err != nil {
		t.Fatal(err)
	}
	p := filepath.Join(base, "shot.png")
	if err := os.WriteFile(p, buf.Bytes(), 0o600); err != nil {
		t.Fatal(err)
	}
	fr := callReadFile(t, d, map[string]any{"Path": p})
	if fr.Output == nil || *fr.Output != "Showing binary file of type image/png" {
		t.Fatalf("output 应写源文件类型: %+v", fr.Output)
	}
	if len(fr.Parts) != 1 || fr.Parts[0].MimeType != "image/jpeg" {
		t.Fatalf("大 PNG 应转 JPEG 上传: %+v", fr.Parts)
	}
}

func TestUpdateStepsRepliesOK(t *testing.T) {
	d, _ := readFileDaemon(t)
	fr := &FunctionResponse{ID: "s", Name: "update_steps"}
	d.readFile(fr, FunctionCall{ID: "s", Name: "update_steps", Args: json.RawMessage(`{"steps":[]}`)}, testConv)
	if fr.Output == nil || *fr.Output != "OK" {
		t.Fatalf("update_steps 官方回 OK: %+v", fr.Output)
	}
}

func TestReadFileOutsideHomeRejected(t *testing.T) {
	d, _ := readFileDaemon(t)
	fr := callReadFile(t, d, map[string]any{"Path": "/etc/passwd"})
	if fr.Error == nil {
		t.Fatal("HOME 所在目录之外的路径应拒绝")
	}
}

// 官方抓包的权限请求记录里只有 call_mcp_tool / run_command / write_file:
// read_file、search_web、update_steps 这三个内置工具不向客户端请权限。
func TestReadOnlyBuiltinsMatchOfficialPermissions(t *testing.T) {
	for _, n := range []string{"read_file", "search_web", "update_steps"} {
		if !isReadOnlyBuiltin(n) {
			t.Errorf("%s 不该请权限(官方没请过)", n)
		}
	}
	for _, n := range []string{"run_command", "write_file", "edit_file", "swarm"} {
		if isReadOnlyBuiltin(n) {
			t.Errorf("%s 应照常请权限", n)
		}
	}
}

// 官方 1.5.28 边界样本(12-10 补抓 F1~F3):输出总字节数与提示句逐字一致。
//   - F1:1000 行 `line-<n>`,一次只给前 800 行,11011 字节;
//   - F2:3 行各 30000 个 x,带行号渲染后 90011 字节,第一次给 0-46080 并提示 ByteOffset=46080,共 46313 字节;
//   - F3:ByteOffset=46080 续读到末尾,只有一句号,正文从行中间开始(不补行号),共 44017 字节。
func TestReadFileBoundariesMatchOfficial(t *testing.T) {
	var f1 strings.Builder
	for i := 1; i <= 1000; i++ {
		f1.WriteString("line-" + strconv.Itoa(i) + "\n")
	}
	got, err := readTextWindow(f1.String(), 0, 0, 0)
	if err != nil || len(got) != 11011 || !strings.HasPrefix(got, "Showing lines 1-800 of 1000\n1: line-1\n") ||
		!strings.HasSuffix(got, "\n800: line-800") {
		t.Fatalf("F1: err=%v len=%d(官方 11011)", err, len(got))
	}

	wide := strings.Repeat(strings.Repeat("x", 30000)+"\n", 3)
	f2, _ := readTextWindow(wide, 0, 0, 0)
	const f2Head = "Partial read (lines 1-3 of 3). Showing bytes 0-46080 of 90011 in this line range, truncated at the 46080-byte limit. To read the rest of this line range, call this tool again with the same StartLine and EndLine and ByteOffset=46080.\n1: xxx"
	if len(f2) != 46313 || !strings.HasPrefix(f2, f2Head) {
		t.Fatalf("F2: len=%d(官方 46313) head=%q", len(f2), f2[:min(len(f2), 260)])
	}

	f3, _ := readTextWindow(wide, 0, 0, 46080)
	const f3Head = "Partial read (lines 1-3 of 3). Showing bytes 46080-90011 of 90011 in this line range.\nxxx"
	if len(f3) != 44017 || !strings.HasPrefix(f3, f3Head) || !strings.HasSuffix(f3, "xxx") {
		t.Fatalf("F3: len=%d(官方 44017) head=%q", len(f3), f3[:min(len(f3), 120)])
	}
}

// 12-16 安全修复：账号目录里的令牌文件、其它会话的 brain、相对路径、指向外面的符号链接都不能读;
// 本会话的截断输出、上传图片和工作区可以读。
func TestReadFileRejectsTokenAndForeignPaths(t *testing.T) {
	d, att := readFileDaemon(t)
	acct := filepath.Dir(d.home)
	cli := filepath.Join(d.home, ".gemini", "antigravity-cli")
	mustWrite := func(p, body string) {
		t.Helper()
		if err := os.MkdirAll(filepath.Dir(p), 0o700); err != nil {
			t.Fatal(err)
		}
		if err := os.WriteFile(p, []byte(body), 0o600); err != nil {
			t.Fatal(err)
		}
	}
	token := filepath.Join(cli, "antigravity-oauth-token")
	mustWrite(token, `{"refresh_token":"SECRET-RT"}`)
	mustWrite(filepath.Join(cli, "antigravity-oauth-token-unified"), "SECRET-U")
	other := filepath.Join(cli, "brain", "conv-other", ".system_generated", "steps", "1", "output.txt")
	mustWrite(other, "OTHER-CONV")
	own := filepath.Join(cli, "brain", testConv, ".system_generated", "steps", "3", "output.txt")
	mustWrite(own, "OWN-OUTPUT")
	upload := filepath.Join(cli, "brain", testConv, ".user_uploaded", "note.txt")
	mustWrite(upload, "UPLOADED")
	ws := filepath.Join(acct, "workspace", "a.txt")
	mustWrite(ws, "WORKSPACE")
	rootFile := filepath.Join(acct, "loose.txt")
	mustWrite(rootFile, "LOOSE")
	link := filepath.Join(att, "evil.txt")
	if err := os.Symlink(token, link); err != nil {
		t.Fatal(err)
	}
	dotdot := filepath.Join(att, "..", "..", "home", ".gemini", "antigravity-cli", "antigravity-oauth-token")

	denied := []string{token, token + "-unified", other, rootFile, link, dotdot, "home/.gemini/antigravity-cli/antigravity-oauth-token", filepath.Join(cli, "brain", testConv)}
	for _, p := range denied {
		fr := callReadFile(t, d, map[string]any{"Path": p})
		if fr.Error == nil || !strings.Contains(*fr.Error, "outside the allowed workspace") {
			t.Fatalf("应拒绝 %s,实际 %+v", p, fr)
		}
		if fr.Output != nil && strings.Contains(*fr.Output, "SECRET") {
			t.Fatalf("读出了令牌: %s", p)
		}
	}
	for p, want := range map[string]string{own: "OWN-OUTPUT", upload: "UPLOADED", ws: "WORKSPACE"} {
		fr := callReadFile(t, d, map[string]any{"Path": p})
		if fr.Error != nil || fr.Output == nil || !strings.Contains(*fr.Output, want) {
			t.Fatalf("应能读 %s: %+v", p, fr)
		}
	}
	// 没有会话 ID 时连本会话 brain 也不放行。
	raw, _ := json.Marshal(map[string]any{"Path": own})
	fr := &FunctionResponse{ID: "x", Name: "read_file"}
	d.readFile(fr, FunctionCall{ID: "x", Name: "read_file", Args: raw}, "")
	if fr.Error == nil {
		t.Fatal("无会话 ID 不应放行 brain 目录")
	}
}
