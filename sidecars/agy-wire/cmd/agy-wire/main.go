// agy-wire:agy 1.5.11 的替身二进制。命令行与 agy 兼容(网关以 `acp --include-default-customizations=false
// --disable-telemetry` 拉起),stdio 上说 ACP,对 Google 发与 agy 逐字节一致的 CCPA 请求。
package main

import (
	"context"
	"fmt"
	"io"
	"log"
	"os"
	"os/signal"
	"path/filepath"
	"syscall"

	"agywire/internal/agent"
)

func main() {
	log.SetOutput(os.Stderr)
	log.SetFlags(log.LstdFlags | log.Lmicroseconds)
	// 另写一份本地日志到 HOME(真 agy 也在 ~/.gemini/antigravity-cli/log 下写日志);网关只按 debug 级转发 stderr。
	// 只记事件/计数/耗时,不记内容。
	if home, err := os.UserHomeDir(); err == nil {
		dir := filepath.Join(home, ".gemini", "antigravity-cli", "log")
		if os.MkdirAll(dir, 0o700) == nil {
			if f, err := os.OpenFile(filepath.Join(dir, "agy-wire.log"), os.O_CREATE|os.O_APPEND|os.O_WRONLY, 0o600); err == nil {
				log.SetOutput(io.MultiWriter(os.Stderr, f))
			}
		}
	}
	if len(os.Args) > 1 && (os.Args[1] == "--version" || os.Args[1] == "-v") {
		fmt.Println("1.5.22")
		return
	}
	if len(os.Args) < 2 || os.Args[1] != "acp" {
		fmt.Fprintln(os.Stderr, "agy-wire 只支持 acp 模式")
		os.Exit(2)
	}
	ctx, stop := signal.NotifyContext(context.Background(), syscall.SIGTERM, syscall.SIGINT)
	defer stop()
	d := agent.NewDaemon(ctx, os.Stdout)
	// 收到 SIGTERM/SIGINT 就退出(读 stdin 的循环不会因 ctx 取消而返回)
	go func() {
		<-ctx.Done()
		os.Exit(0)
	}()
	if err := d.Run(os.Stdin); err != nil && err != io.EOF {
		log.Printf("ACP 连接结束: %v", err)
	}
}
