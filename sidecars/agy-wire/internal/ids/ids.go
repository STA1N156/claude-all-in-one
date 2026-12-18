// Package ids 复刻 agy 1.5.9 的各类标识生成规则(依据二进制分析 + golden/线上抓包)。
package ids

import (
	"crypto/rand"
	"fmt"
	"strconv"
)

// SessionID 复刻 codeassistclient.getSessionID:对稳定会话标识做 64 位 FNV-1a,
// 按**有符号** int64 十进制输出。agy 1.5.9 实际传入的是空串,所以线上恒为
// "-3750763034362895579"(golden 与线上 36 分钟抓包全部一致)。
func SessionID(stable string) string {
	h := uint64(0xcbf29ce484222325)
	for i := 0; i < len(stable); i++ {
		h ^= uint64(stable[i])
		h *= 0x100000001b3
	}
	return strconv.FormatInt(int64(h), 10)
}

// AgentSessionID 是 agy 1.5.9 生成/checkpoint 请求里实际出现的 sessionId。
var AgentSessionID = SessionID("")

// UUID 生成小写 canonical v4 UUID(与 agy 的 google/uuid 输出同形)。
func UUID() string {
	var b [16]byte
	if _, err := rand.Read(b[:]); err != nil {
		panic(err)
	}
	b[6] = (b[6] & 0x0f) | 0x40
	b[8] = (b[8] & 0x3f) | 0x80
	return fmt.Sprintf("%x-%x-%x-%x-%x", b[0:4], b[4:6], b[6:8], b[8:10], b[10:16])
}

// AgentRequestID 复刻 computeRequestID 的轨迹形态:agent/<cascade>/<UnixMilli>/<traj>/<n>。
func AgentRequestID(cascade string, unixMilli int64, traj string, n int) string {
	return fmt.Sprintf("agent/%s/%d/%s/%d", cascade, unixMilli, traj, n)
}

// MonitorRequestID:1.5.22 起监控请求也用轨迹形态 agent_monitoring/<cascade>/<UnixMilli>/<traj>/<n>,
// n = 待执行工具将占用的步号(模型步 + 1 + 本步第几个调用);1.5.11/1.5.18 是 agent_monitoring/<uuid>。
// 2026-12-03 真 1.5.22 抓包 11/11(两级监控同 n、各自取发送时刻)。
func MonitorRequestID(cascade string, unixMilli int64, traj string, n int) string {
	return fmt.Sprintf("agent_monitoring/%s/%d/%s/%d", cascade, unixMilli, traj, n)
}

// PrefixedRequestID 复刻无轨迹形态:<prefix>/<uuid>(如 checkpoint/<uuid>)。
func PrefixedRequestID(prefix string) string {
	return prefix + "/" + UUID()
}
