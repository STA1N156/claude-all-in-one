package agent

import (
	"encoding/json"
	"log"
)

// MonitorCheckInput 供离线核对工具(tools/monitorcheck)用:按线上抓包重建的轨迹,渲染监控请求体。
type MonitorCheckInput struct {
	Traj []struct {
		Kind    string // user / model / env
		Text    string
		Thought string
		Calls   []struct {
			Name string
			Args json.RawMessage
		}
		Output *string
		Error  *string
	}
	Step, K       int
	Prompt, Model string
	Level         string
	Cascade       string // 所属会话 id(1.5.22 起监控请求带 sessionId)
	Trajectory    string // 轨迹 id(1.5.22 起 requestId 带它)
}

// RenderMonitorForCheck 走与线上完全相同的渲染路径。
func RenderMonitorForCheck(in MonitorCheckInput) []byte {
	traj := make([]trajStep, len(in.Traj))
	for i, t := range in.Traj {
		var calls []FunctionCall
		for _, c := range t.Calls {
			calls = append(calls, FunctionCall{Name: c.Name, Args: c.Args})
		}
		switch t.Kind {
		case "user":
			traj[i] = trajStep{Kind: trajUser, Text: t.Text}
		case "model":
			traj[i] = trajStep{Kind: trajModel, Text: t.Text, Thought: t.Thought, Calls: calls}
		default:
			st := trajStep{Kind: trajEnv, Output: t.Output, Error: t.Error}
			if len(calls) > 0 {
				st.Call = calls[0]
			}
			traj[i] = st
		}
	}
	if in.Cascade == "" {
		log.Printf("monitorcheck: 未给 Cascade,sessionId 会按空会话 id 计算,与线上 agent 请求对不上")
	}
	if in.Trajectory == "" {
		log.Printf("monitorcheck: 未给 Trajectory,requestId 会是 agent_monitoring/<cascade>/<ms>//<n>,与 1.5.22 线上对不上")
	}
	cur := traj[in.Step]
	text := renderMonitorText(renderLatestStepTrajectory(traj, in.Step, in.K, cur), renderPending(cur.Calls[in.K]), in.Prompt)
	return RenderMonitor(text, in.Model, in.Level, in.Cascade, in.Trajectory, in.Step+1+in.K)
}
