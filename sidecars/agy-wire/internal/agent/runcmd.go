package agent

import (
	"regexp"
	"strconv"
	"strings"
)

// 内置 run_command 结果的官方形态(2026-12-10 官方 1.5.28 补抓 R1~R4、R7):
//
//	Command exited with code 0.\n\nCommand output:\nhi\r\noops\r\n   (stdout/stderr 合在一起,换行是 PTY 的 \r\n)
//	Command exited with code 3.\n\nCommand output:\n...             (非零退出码也是正常输出,不是工具错误)
//	Command exited with code 0.\n\nNo output from the command.      (没有输出)
//
// 超过 10240 字节时对**包装后的整段**做中间截断(R7:34938 字节 = 包装头 45 + seq 输出,截断规则与 truncate.go 一致)。
//
// 协议模式下 run_command 由网关翻译成客户端的 shell 工具执行,客户端只回文本和 is_error,没有退出码。
// Claude Code 的 Bash 失败时 is_error=true 且首行是 `Exit code N`(本机会话记录 676 次,无例外),
// 据此还原退出码;成功时按 0。其他 is_error(用户拒绝、被打断、参数校验失败等)不是命令退出,照旧按工具错误写回。
//
// 已知差异(客户端拿不到的信息,无法还原):
//   - stdout/stderr 的交错顺序(客户端是先 stdout 后 stderr);
//   - 末尾是否有换行:Claude Code 会去掉结尾换行,绝大多数命令输出以换行结尾,所以统一补一个 \r\n;
//   - 转后台(WaitMsBeforeAsync / IsDaemon)的 `Tool is running as a background task ...` 形态与之后插进
//     下一个工具结果的 `<SYSTEM_MESSAGE>` 完成通知:网关翻译时没有映射后台参数,客户端总在前台跑完。
//
// 首行必须整行就是 `Exit code N`(之后换行或结束),避免多个文本块无缝拼接时把后续数字吞进退出码。
var exitCodeLine = regexp.MustCompile(`^Exit code:? (-?\d+)(?:\r?\n|$)`)

// runCommandResult 把客户端 shell 工具的结果包成官方 run_command 的形态。
// 返回 errText 非空时表示不是命令退出(被拒、被打断等),调用方照旧按工具错误写回。
func runCommandResult(text string, isError bool) (output, errText string) {
	code := 0
	if isError {
		m := exitCodeLine.FindStringSubmatch(text)
		if m == nil {
			return "", text
		}
		n, err := strconv.Atoi(m[1])
		if err != nil {
			return "", text
		}
		code, text = n, text[len(m[0]):]
	}
	head := "Command exited with code " + strconv.Itoa(code) + ".\n\n"
	if text == "" {
		return head + "No output from the command.", ""
	}
	return head + "Command output:\n" + ptyNewlines(text), ""
}

// ptyNewlines 把换行统一成 PTY 的 \r\n,并补上结尾换行(见上方「已知差异」)。
func ptyNewlines(s string) string {
	s = strings.ReplaceAll(s, "\r\n", "\n")
	if !strings.HasSuffix(s, "\n") {
		s += "\n"
	}
	return strings.ReplaceAll(s, "\n", "\r\n")
}
