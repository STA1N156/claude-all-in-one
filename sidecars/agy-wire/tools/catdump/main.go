// catdump:只读拉一次模型目录(fetchAvailableModels),把 sonar 安全监控配置原文落盘,供与已核对版本逐行 diff。
//
// 用法(在宿主机上以 root 跑、容器须是 host 网络;借某个号正在跑的 agy-wire 进程的 HOME 与代理,令牌与代理都不打印):
//
//	catdump <agy-wire 进程 pid> <输出目录>
//
// 走与 agy-wire 完全相同的 transport(同一 Go 工具链 → 同一 TLS 指纹)、号自己的出口与令牌文件,
// 只发 fetchAvailableModels 一个请求(真 agy 每 300~360s 本来就会发)。输出目录里写:
//   - catalog.json(原始目录,600);
//   - sonar-<sha256 前 16 位>.textproto(监控配置原文,600)。
package main

import (
	"bytes"
	"context"
	"crypto/sha256"
	"encoding/hex"
	"encoding/json"
	"fmt"
	"io"
	"os"
	"path/filepath"
	"strings"
	"time"

	"agywire/internal/agent"
	"agywire/internal/transport"
)

const sonarKey = "default-sonar-monitors-config"

func main() {
	if len(os.Args) != 3 {
		fmt.Fprintln(os.Stderr, "用法: catdump <agy-wire pid> <输出目录>")
		os.Exit(2)
	}
	home, proxy, err := procEnv(os.Args[1])
	if err != nil {
		fail("读进程环境", err)
	}
	outDir := os.Args[2]
	if err := os.MkdirAll(outDir, 0o700); err != nil {
		fail("建输出目录", err)
	}
	raw, err := fetchCatalog(home, proxy)
	if err != nil {
		fail("拉目录", err)
	}
	if err := os.WriteFile(filepath.Join(outDir, "catalog.json"), raw, 0o600); err != nil {
		fail("写目录", err)
	}
	configs := map[string]string{}
	collectSonar(raw, configs)
	if len(configs) == 0 {
		fmt.Println("目录里没找到", sonarKey)
		return
	}
	for sum, text := range configs {
		name := filepath.Join(outDir, "sonar-"+sum[:16]+".textproto")
		if err := os.WriteFile(name, []byte(text), 0o600); err != nil {
			fail("写监控配置", err)
		}
		fmt.Printf("sha256=%s len=%d → %s\n", sum, len(text), name)
	}
}

// procEnv 从 /proc/<pid>/environ 取 HOME 与 HTTPS_PROXY(与 agy-wire 进程看到的完全一致)。
func procEnv(pid string) (home, proxy string, err error) {
	raw, err := os.ReadFile("/proc/" + pid + "/environ")
	if err != nil {
		return "", "", err
	}
	for _, kv := range bytes.Split(raw, []byte{0}) {
		k, v, ok := strings.Cut(string(kv), "=")
		if !ok {
			continue
		}
		switch k {
		case "HOME":
			home = v
		case "HTTPS_PROXY", "https_proxy":
			if proxy == "" {
				proxy = v
			}
		}
	}
	if home == "" {
		return "", "", fmt.Errorf("进程 %s 没有 HOME", pid)
	}
	// 经 /proc/<pid>/root 访问进程自己的文件系统:在宿主机上对容器内进程也能用(容器内缺 ptrace 权限读不了 environ)。
	return "/proc/" + pid + "/root" + home, proxy, nil
}

func fetchCatalog(home, proxy string) ([]byte, error) {
	token, err := agent.NewTokenSource(home).AccessToken()
	if err != nil {
		return nil, err
	}
	client, err := transport.ClientFor(proxy)
	if err != nil {
		return nil, err
	}
	ctx, cancel := context.WithTimeout(context.Background(), 60*time.Second)
	defer cancel()
	req, err := transport.Build(ctx, transport.Spec{
		Method: "POST", URL: agent.Endpoint + "/v1internal:fetchAvailableModels",
		BearerToken: token, UserAgent: transport.UserAgent, ContentType: "application/json",
		Body: []byte(`{"project":"` + agent.Project + `"}`), Mode: transport.BodyLength,
	})
	if err != nil {
		return nil, err
	}
	resp, err := client.Do(req)
	if err != nil {
		return nil, err
	}
	defer resp.Body.Close()
	body, err := io.ReadAll(io.LimitReader(resp.Body, 32<<20))
	if err != nil {
		return nil, err
	}
	if resp.StatusCode != 200 {
		return nil, fmt.Errorf("HTTP %d", resp.StatusCode)
	}
	return body, nil
}

// collectSonar 递归找所有 default-sonar-monitors-config 的 stringValue,按 sha256 去重。
func collectSonar(raw []byte, out map[string]string) {
	var root any
	if json.Unmarshal(raw, &root) != nil {
		return
	}
	var walk func(v any)
	walk = func(v any) {
		switch x := v.(type) {
		case map[string]any:
			if entry, ok := x[sonarKey].(map[string]any); ok {
				if text, ok := entry["stringValue"].(string); ok {
					sum := sha256.Sum256([]byte(text))
					out[hex.EncodeToString(sum[:])] = text
				}
			}
			for _, child := range x {
				walk(child)
			}
		case []any:
			for _, child := range x {
				walk(child)
			}
		}
	}
	walk(root)
}

func fail(step string, err error) {
	fmt.Fprintf(os.Stderr, "%s失败: %v\n", step, err)
	os.Exit(1)
}
