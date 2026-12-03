// sysprompt:离线核对工具。stdin 每行一个 JSON {home,cwd,conv,server,tools,guidelines},
// stdout 每行输出 agy-wire 渲染的系统提示(JSON 字符串,不含网关追加段)。
package main

import (
	"bufio"
	"encoding/json"
	"os"

	"agywire/internal/agent"
	"agywire/internal/schema"
)

func main() {
	in := bufio.NewScanner(os.Stdin)
	in.Buffer(make([]byte, 64<<20), 64<<20)
	out := json.NewEncoder(os.Stdout)
	for in.Scan() {
		var q struct {
			Home, Cwd, Conv, Server string
			Tools                   []string
			Guidelines              bool
		}
		if err := json.Unmarshal(in.Bytes(), &q); err != nil {
			panic(err)
		}
		var tools []schema.MCPTool
		for _, n := range q.Tools {
			tools = append(tools, schema.MCPTool{Name: n})
		}
		g := ""
		if q.Guidelines {
			g = agent.HydrogenGuidelines()
		}
		_ = out.Encode(agent.RenderSystemPrompt(q.Home, q.Cwd, q.Conv, q.Server, tools, "", g))
	}
	if err := in.Err(); err != nil {
		panic(err)
	}
}
