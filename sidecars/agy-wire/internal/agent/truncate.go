package agent

import (
	"log"
	"net/url"
	"os"
	"path/filepath"
	"strconv"
)

// 工具输出截断(golden run3 9/9 逐字节验证,线上 324 条截断样本形状一致):
//   - 整串超过 10240 字节才截,恰好 10240 不截。当年整串 = 「Created At / Completed At + 正文」;
//     1.5.28 起官方工具结果不再带时间戳(12-10 抓包),整串就是正文。1.5.28 样本里没有超过阈值的结果,
//     阈值与截断形状沿用旧 golden,待有长输出样本再复核;
//   - 截后 = 说明文字(含完整输出的落盘路径) + 头 + "\n<truncated X of Y bytes …>\n" + 尾;
//   - 头、尾各保留 (10240 - len(说明文字) - 64) / 2 字节(下取整),与标记实际长度无关;
//   - 切点落在多字节字符中间时向内退到字符边界(头往前退、尾往后进);
//   - 完整输出写到 brain/<会话>/.system_generated/steps/<步骤号>/output.txt,步骤号=该工具结果的轨迹序号。
const (
	toolOutputLimit    = 10240
	toolOutputOverhead = 64
)

func toolOutputPath(home, conv string, step int) string {
	return filepath.Join(home, ".gemini", "antigravity-cli", "brain", conv,
		".system_generated", "steps", strconv.Itoa(step), "output.txt")
}

// toolOutputURL:落盘路径的 file URI。官方对路径做 URL 编码(12-10 补抓 R7:HOME 里的「桌面」写成
// %E6%A1%8C%E9%9D%A2),说明文字长度随之变化,头尾保留字节数也跟着变。线上账号目录是纯 ASCII,编码前后相同。
func toolOutputURL(home, conv string, step int) string {
	return (&url.URL{Scheme: "file", Path: toolOutputPath(home, conv, step)}).String()
}

// truncateToolOutput 返回写进 functionResponse.output 的文本;未超限原样返回。
func truncateToolOutput(full, uri string) (string, bool) {
	if len(full) <= toolOutputLimit {
		return full, false
	}
	pre := "The tool's output was truncated due to being too long. You can find the full output in a file at " +
		uri + ".\n\nHere is a preview with the middle of the output truncated:\n"
	half := (toolOutputLimit - len(pre) - toolOutputOverhead) / 2
	if half < 0 {
		half = 0
	}
	h := half
	for h > 0 && isContinuation(full[h]) {
		h--
	}
	t := len(full) - half
	for t < len(full) && isContinuation(full[t]) {
		t++
	}
	cut := t - h
	return pre + full[:h] + "\n<truncated " + strconv.Itoa(cut) + " of " + strconv.Itoa(len(full)) +
		" bytes from the middle of the output>\n" + full[t:], true
}

func isContinuation(b byte) bool { return b&0xC0 == 0x80 }

// finishToolOutput 截断并(必要时)把完整输出落盘,返回写进历史的文本。
func (d *Daemon) finishToolOutput(conv string, step int, full string) string {
	if !validConversationID(conv) {
		log.Printf("拒绝用非法会话 ID 落盘工具输出")
		return full
	}
	out, truncated := truncateToolOutput(full, toolOutputURL(d.home, conv, step))
	if truncated {
		p := toolOutputPath(d.home, conv, step)
		if err := os.MkdirAll(filepath.Dir(p), 0o700); err == nil {
			_ = os.WriteFile(p, []byte(full), 0o600)
		}
	}
	return out
}
