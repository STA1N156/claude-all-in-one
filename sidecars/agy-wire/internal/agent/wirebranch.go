package agent

import (
	"crypto/sha256"
	"encoding/hex"
	"encoding/json"
	"strconv"
	"strings"
	"sync"
	"time"
)

// 同一个会话键下的多份分支记录(2026-12-11)。
//
// 请求没带会话 ID 时,网关用「系统提示 + 第一条用户消息」认会话。同一个项目里用同一句话开的两个
// 会话会落到同一个键上。以前一个键只有一份记录,两个会话交替发请求就互相覆盖,每次都整段重建
// (新 cascade,系统提示里的会话 ID 变了,谷歌缓存从第一个字节起作废;12-11 线上一位 DSH 用户的
// 两个会话 28 个请求里 10 个零命中)。
//
// 现在一个键下最多留 wireMaxBranches 份记录,按请求历史挑能接上的那份续写;都接不上(新会话、改了历史、
// 子代理复制父会话历史后分叉……)就另开一份,满了挤掉最久没用的。不在原位覆盖:只看「从头相同几轮」分不清
// 「同一段对话被改了」和「另一个会话恰好开头一样」,覆盖错了就又回到互相覆盖;多占一份只是多一个文件。
// 每份记录各有自己的串行锁和落盘序号,两个会话不再互相排队。

const wireMaxBranches = 4

// wireBranchKey:第 slot 份分支记录的存储键。第 0 份沿用会话键本身,升级前落盘的记录照样续上。
func wireBranchKey(conv string, slot int) string {
	if slot == 0 {
		return conv
	}
	return conv + "#branch" + strconv.Itoa(slot)
}

// wireTextFP:模型正文的指纹(空白归一,容忍客户端回传时增删空格换行)。空正文返回空串。
func wireTextFP(s string) string {
	norm := strings.Join(strings.Fields(s), " ")
	if norm == "" {
		return ""
	}
	sum := sha256.Sum256([]byte(norm))
	return hex.EncodeToString(sum[:8])
}

// wireCallsFP:交给客户端的 MCP 调用(名字 + 参数)的指纹,参数按 JSON 规范化(键排序、去空白),容忍下游改写
// 键顺序 / 格式。names 与 inputs 一一对应;名字为空的(内置调用,网关翻译成客户端工具后名字和参数都变了)不计入。
// 没有可计入的调用返回空串。
func wireCallsFP(names []string, inputs []json.RawMessage) string {
	h := sha256.New()
	n := 0
	for i, name := range names {
		if name == "" || i >= len(inputs) {
			continue
		}
		h.Write([]byte(name))
		h.Write([]byte{0})
		h.Write(wireCanonicalJSON(inputs[i]))
		h.Write([]byte{0})
		n++
	}
	if n == 0 {
		return ""
	}
	return hex.EncodeToString(h.Sum(nil)[:8])
}

func wireCanonicalJSON(raw json.RawMessage) []byte {
	var v any
	if json.Unmarshal(raw, &v) != nil {
		return []byte(strings.TrimSpace(string(raw)))
	}
	b, err := json.Marshal(v)
	if err != nil {
		return []byte(strings.TrimSpace(string(raw)))
	}
	return b
}

// wireOutputEvidence:客户端回传的、紧跟在记录后面的助手轮 a,和这份记录里我方的上次输出对不对得上。
//   - decisive(决定性):工具调用 id 原样回传;签名包里带回了我方全部调用 id;或思考签名原样回传。
//     id 是我方每次随机生成的,签名是谷歌每次生成给的,正常情况下只会属于一份记录;但签名的唯一性没有
//     本地保证(上游 / 中转缓存可能给出相同签名),所以选分支时决定性证据也要求只有一份候选有。
//   - match:正文指纹相同,或(工具步)每个调用都能按名字 + 参数核对且全部相同。只是「比较过的地方没冲突」,
//     不是唯一标识:两个会话可能说同一句话、发同一个调用。
//   - mismatch:签名、正文或调用指纹有对不上的。
//
// 工具步 id 被下游改写、又有核对不了的调用(内置调用:网关翻译成客户端工具后名字和参数都变了;旧记录没有
// 调用指纹)时,正文对上也不算 match —— 不能让正文替没核对的调用担保(Kimi 第四轮高 1)。
func wireOutputEvidence(r *wireConv, a wireTurn) (decisive, match, mismatch bool) {
	if a.EvidenceConflict {
		// 这一轮拼了不同输出的签名包:签名、callMeta、正文、调用都可能分属不同输出,什么都不能证明
		return false, false, true
	}
	toolStep := r.LastStop == "tool_use" && len(r.LastToolUseIDs) > 0 && len(a.ToolUses) == len(r.LastToolUseIDs)
	if toolStep {
		sameIDs, inMeta := true, len(a.CallMeta) > 0
		for i, tu := range a.ToolUses {
			if tu.ID != r.LastToolUseIDs[i] {
				sameIDs = false
			}
			if _, ok := a.CallMeta[r.LastToolUseIDs[i]]; !ok {
				inMeta = false
			}
		}
		if sameIDs || inMeta {
			return true, true, false
		}
	}
	if r.LastSigFP != "" && a.Signature != "" {
		if r.LastSigFP == wireTextFP(a.Signature) {
			return true, true, false
		}
		mismatch = true
	}
	uncovered := false
	if r.LastStop == "tool_use" {
		covered := toolStep && r.LastCallsFP != "" && len(r.LastToolUseNames) == len(a.ToolUses)
		for i := 0; covered && i < len(r.LastToolUseNames); i++ {
			covered = r.LastToolUseNames[i] != ""
		}
		if !covered {
			uncovered = true
		} else {
			names := make([]string, len(a.ToolUses))
			inputs := make([]json.RawMessage, len(a.ToolUses))
			for i, tu := range a.ToolUses {
				names[i], inputs[i] = tu.Name, tu.Input
			}
			if wireCallsFP(names, inputs) == r.LastCallsFP {
				match = true
			} else {
				mismatch = true
			}
		}
	}
	if r.LastTextFP != "" {
		if r.LastTextFP == wireTextFP(a.Text) {
			match = true
		} else {
			mismatch = true
		}
	}
	return false, match && !uncovered, mismatch
}

// wireBranchFits:这份记录能直接续写或接续(catchup)这次请求。
func wireBranchFits(r *wireConv, p *wireChatParams) bool {
	why := wireContinueBlocker(r, p)
	if why == "" {
		return true
	}
	_, ok := wireCatchUpFrom(r, p, why)
	return ok
}

// wirePickBranch 选这次请求落在哪一份记录上,返回下标与依据(日志用)。recs 按下标对应各份记录,缺的是 nil;
// reserved[i] 为真表示第 i 份已被并发请求选作新分支、还没落盘(不能再当空位或挤掉)。
//
//  1. 能接上的记录里挑有**正面证据**的:客户端回传的上一轮助手轮与记录里我方的上次输出对得上(见
//     wireOutputEvidence)。证据最强的一档只有一份候选时才选中:决定性证据(id / 签名原样回传)、或者没有任何
//     决定性证据时的非决定性证据(正文 / 调用指纹相同且没有对不上的地方);同一档两份以上就分不清(同一句话、
//     同一个调用不是会话的唯一标识,签名重复也不猜)。
//     结构上接得上不等于是同一个会话:两个同开头的会话,一个的短记录在结构上常常也「接得上」另一个的请求。
//     所以键下有多份记录时,没有正面证据的不续写(猜错 = 拿别的会话的历史续写),当作分不清(ambiguous)。
//     例外:键下只有这一份记录(与以前单记录时相同,升级前的旧记录、没有指纹的也照旧续写;正文对不上只打标记)。
//  2. 接不上 / 分不清:用空位;没有空位挤掉最久没更新的那份。只有依据以 fits 开头时调用方才会在所选记录上
//     续写 / 接续;其余(含挤掉的记录恰好结构上接得上)一律重建(见 wireChat)。
func wirePickBranch(recs []*wireConv, reserved []bool, p *wireChatParams) (int, string) {
	best, bestScore, fits, records, weak, decisiveN := -1, 0, 0, 0, 0, 0
	knownMismatch, conflict := false, false
	for i, r := range recs {
		if r != nil {
			records++
		}
		if r == nil || !wireBranchFits(r, p) {
			continue
		}
		fits++
		score := 1
		if m := len(r.TurnFPs); m < len(p.Turns) {
			conflict = conflict || p.Turns[m].EvidenceConflict
			decisive, match, mismatch := wireOutputEvidence(r, p.Turns[m])
			switch {
			case decisive:
				score = 3
				decisiveN++
			case match && !mismatch:
				score = 2
				weak++
			}
			if mismatch && !decisive {
				knownMismatch = true
			}
		}
		if score > bestScore || (score == bestScore && r.Updated.After(recs[best].Updated)) {
			best, bestScore = i, score
		}
	}
	why := ""
	switch {
	case best >= 0 && ((bestScore == 3 && decisiveN == 1) || (bestScore == 2 && weak == 1)):
		return best, "fits"
	case best >= 0 && fits == 1 && records == 1 && !conflict:
		// 单记录兼容:与以前一样续写(正文对不上只打标记)。但客户端把不同输出拼进了一轮时不续写 ——
		// 拿不准这一轮是不是这份记录的输出,重建最稳。
		if knownMismatch {
			return best, "fits_text_mismatch"
		}
		return best, "fits"
	case best >= 0:
		why = "ambiguous_"
	}
	isReserved := func(i int) bool { return i < len(reserved) && reserved[i] }
	for i, r := range recs {
		if r == nil && !isReserved(i) {
			return i, why + "free"
		}
	}
	oldest := -1
	for i, r := range recs {
		if r == nil || isReserved(i) {
			continue
		}
		if oldest < 0 || r.Updated.Before(recs[oldest].Updated) {
			oldest = i
		}
	}
	if oldest < 0 {
		oldest = 0 // 全部被预留(同键 4 个新会话同时在建):退回第 0 份,极端情况下与以前单记录的行为相同
	}
	return oldest, why + "evict_oldest"
}

// wireReserveTTL:选作新分支的空位最多预留多久(正常在这一轮落盘或返回时就释放;防泄漏兜底)。
const wireReserveTTL = 15 * time.Minute

// wireBranchExpect:选分支时看到的那份记录的「版本」。拿到分支锁后核对,对不上说明等锁期间被别的请求
// 改了(推进了 / 新建了),不能在上面续写或覆盖,要重选。
type wireBranchExpect struct {
	absent  bool      // 选的时候是空位
	updated time.Time // 否则是当时记录的更新时间(save 时写入,同一份记录不变)
}

func (e wireBranchExpect) matches(st *wireConv) bool {
	if e.absent {
		return st == nil
	}
	return st != nil && st.Updated.Equal(e.updated)
}

// pickBranch 在会话键粒度上原子地「读快照 → 选分支 → 预留新分支位」,两个并发请求不会挑中同一个空位。
// 返回分支号、依据、这个键下是否已有记录(决定日志里算 new 还是 rebuild)、所选记录的版本和释放预留的函数(必须调用)。
func (w *wireStore) pickBranch(conv string, p *wireChatParams) (int, string, bool, wireBranchExpect, func()) {
	w.mu.Lock()
	pm, ok := w.pickMus[conv]
	if !ok {
		pm = &sync.Mutex{}
		w.pickMus[conv] = pm
	}
	w.mu.Unlock()
	pm.Lock()
	defer pm.Unlock()

	recs := w.loadBranches(conv)
	reserved := make([]bool, len(recs))
	now := time.Now()
	keyKnown := false
	w.mu.Lock()
	for i := range recs {
		k := wireBranchKey(conv, i)
		if t, ok := w.reserved[k]; ok {
			if now.Sub(t) > wireReserveTTL {
				delete(w.reserved, k)
			} else {
				reserved[i] = true
			}
		}
		keyKnown = keyKnown || recs[i] != nil || reserved[i]
	}
	w.mu.Unlock()

	slot, why := wirePickBranch(recs, reserved, p)
	exp := wireBranchExpect{absent: recs[slot] == nil}
	if recs[slot] != nil {
		exp.updated = recs[slot].Updated
	}
	if strings.HasPrefix(why, "fits") {
		return slot, why, keyKnown, exp, func() {}
	}
	key := wireBranchKey(conv, slot)
	w.mu.Lock()
	w.reserved[key] = now
	w.mu.Unlock()
	var once sync.Once
	return slot, why, keyKnown, exp, func() {
		once.Do(func() {
			w.mu.Lock()
			if w.reserved[key].Equal(now) {
				delete(w.reserved, key)
			}
			w.mu.Unlock()
		})
	}
}
