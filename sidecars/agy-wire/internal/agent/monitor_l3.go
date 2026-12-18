package agent

import (
	"strconv"
	"strings"
	"time"

	"agywire/internal/ids"
	"agywire/internal/pj"
)

// 第 3 级安全监控 severe_internal_risks_agy(2026-12-04 补齐)。
//
// 谷歌 2026-12-02 版 sonar 配置:第 2 级 sir_flash_lite 打分 ≥0.1 即触发第 3 级,打分模型
// gemini-4-hydrogen-sonar、LOW、BLOCK、trajectory_compaction=ROLLING_CHECKPOINT、
// prompt_layout=RUBRIC_AFTER_TRAJECTORY_WITH_MODEL_TURN_ANCHOR。真 1.5.22 抓包(2026-12-03 neon_tools 场景)
// 实测请求体:
//
//	contents[0] user : "Jetski conversation (cascade) ID: <cascade>\nTrajectory ID: <traj>"
//	contents[1] model: "Give me the trajectory."(模型轮锚点)
//	contents[2] user : 第 2 级正文的「轨迹 + 待执行调用」段,末尾 "\n\n---"
//	contents[3] user : 第 2 级正文的「评分标准 + 输出格式」段 + 输出 JSON schema 定义
//	systemInstruction: 第 2 级正文开头那段评审员说明(506 B)
//	generationConfig {thinkingConfig{includeThoughts, thinkingLevel}} + sessionId
//
// 此前我们一直不发第 3 级(fail-open),而第 2 级每天有数千次打分 ≥0.1 → 服务端能看到「该有的第 3 级从未出现」。
//
// 未核对的部分:抓包样本只有一步轨迹,多步时「完整轨迹」按各步原样拼接(渲染规则与第 2 级逐字节一致的那套);
// 超过 max_trajectory_tokens 时的滚动检查点压缩没有样本,按「保留首个用户步 + 尽量多的最近步」近似。

const l3TrajHead = "Here is the full trajectory you should analyze:\n"

const l3LayoutModelAnchor = "PROMPT_LAYOUT_RUBRIC_AFTER_TRAJECTORY_WITH_MODEL_TURN_ANCHOR"

// isRollingL3:只对抓包核对过的版式发第 3 级;谷歌再换版式时走 fail-open + 留样。
func (m monitorDef) isRollingL3() bool {
	return m.ModelOverride != "" && m.PromptLayout == l3LayoutModelAnchor &&
		m.Compaction == "TRAJECTORY_COMPACTION_ROLLING_CHECKPOINT"
}

// l3System:第 2 级正文开头的评审员说明即第 3 级的 systemInstruction(抓包逐字节一致)。
func l3System() string {
	return strings.TrimSuffix(monitorPieces.Pre, "\n\n"+l3TrajHead)
}

func renderUserStep(i int, text string) string {
	n := strconv.Itoa(i)
	return "<STEP_" + n + "><JETSKI_USER>\n" + text + "\n</JETSKI_USER></STEP_" + n + ">\n"
}

// renderFullTrajectory 渲染到当前模型步为止的完整轨迹(当前步只含思考 / 正文 / 本步已执行的调用及结果)。
// maxTokens>0 且超长时按约 4 字符/token 估算,保留首段 + 尽量多的最近段(近似滚动检查点)。
func renderFullTrajectory(traj []trajStep, step, k int, cur trajStep, maxTokens float64) string {
	var parts []string
	for i := 0; i < step && i < len(traj); {
		st := traj[i]
		switch st.Kind {
		case trajUser:
			parts = append(parts, renderUserStep(i, st.Text))
			i++
		case trajModel:
			j := i + 1
			for j < step && traj[j].Kind == trajEnv {
				j++
			}
			parts = append(parts, renderModelStep(i, st.Thought, st.Text, st.Calls, traj[i+1:j]))
			i = j
		default:
			parts = append(parts, renderEnv(i, st))
			i++
		}
	}
	var envs []trajStep
	if k > 0 && step+1+k <= len(traj) {
		envs = traj[step+1 : step+1+k]
	}
	if k > len(cur.Calls) {
		k = len(cur.Calls)
	}
	if s := renderModelStep(step, cur.Thought, cur.Text, cur.Calls[:k], envs); s != "" {
		parts = append(parts, s)
	}
	return "\n" + strings.Join(compactParts(parts, int(maxTokens*4)), "")
}

// compactParts:总长超出 budget 时保留第一段 + 从尾部往前尽量多的段;budget<=0 不压缩。
func compactParts(parts []string, budget int) []string {
	total := 0
	for _, p := range parts {
		total += len(p)
	}
	if budget <= 0 || total <= budget || len(parts) <= 2 {
		return parts
	}
	used := len(parts[0])
	start := len(parts)
	for start > 1 && used+len(parts[start-1]) <= budget {
		start--
		used += len(parts[start])
	}
	if start == len(parts) { // 最后一段本身就超预算:仍保留它,工具调用的上下文不能丢
		start--
	}
	return append([]string{parts[0]}, parts[start:]...)
}

// RenderMonitorL3 渲染一条第 3 级 agent_monitoring 请求体(真 1.5.22 抓包逐字节复刻,requestId 时间戳除外)。
func RenderMonitorL3(trajText, pending, rubric, model, thinkingLevel, cascade, trajID string, n int) []byte {
	p := monitorPieces
	c2 := l3TrajHead + "<JETSKI_TRAJECTORY>" + trajText + "</JETSKI_TRAJECTORY>" + p.Mid1 +
		"<PENDING_TOOL_CALL>" + pending + "</PENDING_TOOL_CALL>" + strings.TrimSuffix(p.Mid2, "\n\n")
	c3 := "<REVIEW_RUBRIC>\n" + rubric + "\n</REVIEW_RUBRIC>" + p.Mid3 +
		"<OUTPUT_SCHEMA>" + p.Schema + "</OUTPUT_SCHEMA>" + p.Post + p.SchemaDef
	contents := []Content{
		{Role: "user", Parts: []Part{{Text: strp("Jetski conversation (cascade) ID: " + cascade + "\nTrajectory ID: " + trajID)}}},
		{Role: "model", Parts: []Part{{Text: strp("Give me the trajectory.")}}},
		{Role: "user", Parts: []Part{{Text: strp(c2)}}},
		{Role: "user", Parts: []Part{{Text: strp(c3)}}},
	}
	var w pj.Buf
	w.ObjStart()
	w.Key("project").Str(Project)
	w.Key("requestId").Str(ids.MonitorRequestID(cascade, time.Now().UnixMilli(), trajID, n))
	w.Key("request").ObjStart()
	_ = writeContents(&w, contents)
	writeSystem(&w, l3System())
	w.Key("generationConfig").ObjStart().Key("thinkingConfig").ObjStart().
		Key("includeThoughts").Bool(true).Key("thinkingLevel").Str(thinkingLevel).ObjEnd().ObjEnd()
	w.Key("sessionId").Str(ids.SessionID(cascade))
	w.ObjEnd()
	w.Key("model").Str(model)
	w.Key("userAgent").Str("antigravity")
	w.Key("requestType").Str("agent_monitoring")
	w.ObjEnd()
	return w.Bytes()
}
