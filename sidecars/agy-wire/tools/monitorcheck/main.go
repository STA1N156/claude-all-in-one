// monitorcheck:离线核对工具。stdin 每行一个 agent.MonitorCheckInput,stdout 每行输出渲染的请求体(JSON 字符串)。
package main

import (
	"bufio"
	"encoding/json"
	"os"

	"agywire/internal/agent"
)

func main() {
	in := bufio.NewScanner(os.Stdin)
	in.Buffer(make([]byte, 256<<20), 256<<20)
	out := json.NewEncoder(os.Stdout)
	for in.Scan() {
		var q agent.MonitorCheckInput
		if err := json.Unmarshal(in.Bytes(), &q); err != nil {
			panic(err)
		}
		_ = out.Encode(string(agent.RenderMonitorForCheck(q)))
	}
	if err := in.Err(); err != nil {
		panic(err)
	}
}
