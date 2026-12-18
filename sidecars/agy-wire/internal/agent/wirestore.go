package agent

import (
	"context"
	"crypto/sha256"
	"encoding/hex"
	"encoding/json"
	"log"
	"os"
	"path/filepath"
	"sync"
	"time"

	"agywire/internal/schema"
)

// 协议模式 v2 的对话存储:每段对话(网关会话键)一份完整轨迹,原子写到号 HOME 下,
// 进程重启 / 每小时令牌轮换后照样续上(真 agy 也把对话存在 HOME 的 conversations 里)。

const (
	wireConvTTL      = 7 * 24 * time.Hour
	wireMemIdleEvict = time.Hour
)

// wirePending 是已作为 tool_use 交给客户端、等结果的一个调用。
type wirePending struct {
	ToolUseID string
	Call      FunctionCall
	Internal  bool // 内置 read_file(读网关落盘的附件):续轮时由 agy-wire 自己执行
	// Builtin:交网关翻译成客户端工具执行的内置调用(run_command 等),续轮时结果按官方内置形态包装。
	// 旧版本存下的待决调用没有这个字段,按 false 处理(结果照旧原样写回)。
	Builtin   bool `json:",omitempty"`
	IssuedAt  time.Time
	Monitored bool
	// Reject:这个调用没交给客户端(名字对不上任何工具 / 内置工具客户端翻译不了),
	// 续轮时按这段文字写回 error,让模型知道并改用正确的工具。
	Reject string `json:",omitempty"`
	// Resp:首轮已就地执行并写进轨迹的结果(排在第一个下发调用前面的内部 / 对不上的调用),续轮直接写回。
	Resp *FunctionResponse `json:",omitempty"`
}

// wireConv 是一段对话的完整状态。
type wireConv struct {
	Key                 string
	Cascade, Trajectory string
	Cwd, AppendText     string
	MCPServer, ToolsFP  string
	Tools               []schema.MCPTool

	Steps, ModelCalls, Prompts int
	LastExecID, CurLastExec    string
	AnnouncedModel             string
	Titled                     bool
	// Used:本对话用过的模型累积出的 labels used_* 标记(切过 Claude 后一直为真,与 agy 一致)。
	Used UsedLabels `json:",omitempty"`

	Contents []Content
	Traj     []trajStep

	// TurnFPs:产生当前状态的那次请求里全部客户端轮次的指纹(续用判定用)。
	TurnFPs []string
	// 上次输出:stop 原因与交给客户端的 tool_use id(续用时核对客户端回传的 assistant 轮)。
	LastStop       string
	LastToolUseIDs []string
	// LastToolUseNames 与 LastToolUseIDs 一一对应:交给客户端的工具名(MCP 短名;内置调用记空串)。
	// 2026-11-26:有的下游(转 OpenAI 格式的中转)会把 tool_use id 换成自己的 call_xxx,
	// 只比 id 会让这类会话每轮重建、上游缓存全丢;id 对不上时改按名字+位置核对。旧落盘记录没有它,按严格 id 比。
	LastToolUseNames []string `json:",omitempty"`
	// LastTextFP:我方上一步模型正文的指纹(见 wireTextFP)。同一会话键下有多份分支记录、都能续写时,
	// 用客户端回传的助手正文对它挑出真正接得上的那份。旧落盘记录没有,按空处理(不参与区分)。
	LastTextFP string `json:",omitempty"`
	// LastCallsFP:上次交给客户端的 MCP 调用(名字 + 规范化参数)的指纹(见 wireCallsFP)。下游改写了
	// tool_use id 时,靠它确认客户端回传的调用就是这份记录发出的。旧落盘记录没有,按空处理。
	LastCallsFP string `json:",omitempty"`
	// LastSigFP:上次交给客户端的思考签名(含模型标记前缀)的指纹。客户端在思考块里原样带回时是决定性证据。
	LastSigFP string `json:",omitempty"`
	Pending     []wirePending
	PendingStep int

	Updated time.Time
}

func (c *wireConv) clone() *wireConv {
	b, err := json.Marshal(c)
	if err != nil {
		return nil
	}
	var out wireConv
	if json.Unmarshal(b, &out) != nil {
		return nil
	}
	return &out
}

type wireStore struct {
	dir string

	mu      sync.Mutex
	locks   map[string]chan struct{} // 每段对话一个容量 1 的信号量:等锁时能响应取消
	cache   map[string]*wireConv
	seen    map[string]time.Time
	cancels map[string]context.CancelFunc
	// early 记录「取消比 _wire/chat 先到」的路由(RPC 并发分派,可能抢先),注册时立即生效。
	early map[string]time.Time
	// seq / savedSeq:同一段对话按到达顺序编号,只让最新的一轮落盘(另开通道的请求与
	// 卡住的上一轮可能并行,晚到先完的结果不能被早到后完的旧结果覆盖)。
	seq      map[string]uint64
	savedSeq map[string]uint64
	saveMus  map[string]*sync.Mutex
	// pickMus / reserved:同一会话键选分支的临界区与「已选作新分支、还没落盘」的预留(见 wirebranch.go)。
	pickMus  map[string]*sync.Mutex
	reserved map[string]time.Time
}

func newWireStore(home string) *wireStore {
	dir := filepath.Join(home, ".gemini", "antigravity-cli", "conversations", "wire")
	_ = os.MkdirAll(dir, 0o700)
	w := &wireStore{dir: dir, locks: map[string]chan struct{}{}, cache: map[string]*wireConv{},
		seen: map[string]time.Time{}, cancels: map[string]context.CancelFunc{}, early: map[string]time.Time{},
		seq: map[string]uint64{}, savedSeq: map[string]uint64{}, saveMus: map[string]*sync.Mutex{},
		pickMus: map[string]*sync.Mutex{}, reserved: map[string]time.Time{}}
	w.gc()
	return w
}

func (w *wireStore) path(key string) string {
	sum := sha256.Sum256([]byte(key))
	return filepath.Join(w.dir, hex.EncodeToString(sum[:8])+".json")
}

// acquire 取该会话键的串行锁(同一段对话的请求不能并发改状态)。等锁期间 ctx 被取消
// (客户端已走、网关发了 _wire/cancel)就放弃排队,免得客户端早走了还轮到它去打上游。
func (w *wireStore) acquire(ctx context.Context, key string) (func(), error) {
	w.mu.Lock()
	l, ok := w.locks[key]
	if !ok {
		l = make(chan struct{}, 1)
		w.locks[key] = l
	}
	w.mu.Unlock()
	select {
	case l <- struct{}{}:
		return func() { <-l }, nil
	case <-ctx.Done():
		return nil, ctx.Err()
	}
}

// begin 给这段对话的新请求编号(按到达顺序递增)。
func (w *wireStore) begin(key string) uint64 {
	w.mu.Lock()
	defer w.mu.Unlock()
	w.seq[key]++
	return w.seq[key]
}

// saveIfNewest 只在没有更晚到达的一轮已经落盘时才落盘;返回是否写入。
func (w *wireStore) saveIfNewest(c *wireConv, n uint64) bool {
	w.mu.Lock()
	sm, ok := w.saveMus[c.Key]
	if !ok {
		sm = &sync.Mutex{}
		w.saveMus[c.Key] = sm
	}
	w.mu.Unlock()
	sm.Lock()
	defer sm.Unlock()
	w.mu.Lock()
	if n < w.savedSeq[c.Key] {
		w.mu.Unlock()
		return false
	}
	w.savedSeq[c.Key] = n
	w.mu.Unlock()
	w.save(c)
	return true
}

func (w *wireStore) load(key string) *wireConv {
	w.mu.Lock()
	if c, ok := w.cache[key]; ok {
		w.seen[key] = time.Now()
		w.mu.Unlock()
		return c
	}
	w.mu.Unlock()
	b, err := os.ReadFile(w.path(key))
	if err != nil {
		return nil
	}
	var c wireConv
	if json.Unmarshal(b, &c) != nil || c.Key != key {
		return nil
	}
	if time.Since(c.Updated) > wireConvTTL {
		return nil
	}
	return w.adoptLoaded(key, &c)
}

// adoptLoaded 把读盘得到的记录放进缓存。读盘不在锁内:读的过程中别的请求可能已保存了更新的版本
// (缓存里已有),这时以缓存为准、丢掉手里的旧快照 —— 否则旧快照盖回缓存,拿锁后的版本核对
// (wireBranchExpect)会拿旧版本比旧版本而放行,接着覆盖掉刚推进的记录。
func (w *wireStore) adoptLoaded(key string, c *wireConv) *wireConv {
	w.mu.Lock()
	defer w.mu.Unlock()
	w.seen[key] = time.Now()
	if cur, ok := w.cache[key]; ok {
		return cur
	}
	w.cache[key] = c
	return c
}

// loadBranches 读出会话键下全部分支记录(下标即分支号,缺的是 nil)。
func (w *wireStore) loadBranches(conv string) []*wireConv {
	out := make([]*wireConv, wireMaxBranches)
	for i := range out {
		out[i] = w.load(wireBranchKey(conv, i))
	}
	return out
}

func (w *wireStore) save(c *wireConv) {
	c.Updated = time.Now()
	b, err := json.Marshal(c)
	if err != nil {
		log.Printf("对话状态序列化失败: %v", err)
		return
	}
	p := w.path(c.Key)
	tmp := p + ".tmp"
	if err := os.WriteFile(tmp, b, 0o600); err == nil {
		if err := os.Rename(tmp, p); err != nil {
			log.Printf("对话状态落盘失败: %v", err)
		}
	} else {
		log.Printf("对话状态落盘失败: %v", err)
	}
	w.mu.Lock()
	w.cache[c.Key] = c
	w.seen[c.Key] = time.Now()
	for k, t := range w.seen {
		if time.Since(t) > wireMemIdleEvict {
			delete(w.cache, k)
			delete(w.seen, k)
		}
	}
	w.mu.Unlock()
}

// earlyCancelTTL 抢先到达的取消保留多久(足够覆盖 _wire/chat 被分派前的空档)。
const earlyCancelTTL = 10 * time.Minute

func (w *wireStore) setCancel(route string, c context.CancelFunc) {
	w.mu.Lock()
	defer w.mu.Unlock()
	if c == nil {
		delete(w.cancels, route)
		return
	}
	if _, ok := w.early[route]; ok {
		delete(w.early, route)
		c()
	}
	w.cancels[route] = c
}

func (w *wireStore) cancel(route string) {
	w.mu.Lock()
	c := w.cancels[route]
	if c == nil {
		now := time.Now()
		for r, t := range w.early {
			if now.Sub(t) > earlyCancelTTL {
				delete(w.early, r)
			}
		}
		w.early[route] = now
	}
	w.mu.Unlock()
	if c != nil {
		c()
	}
}

// gc 删掉超期的对话文件。
func (w *wireStore) gc() {
	ents, err := os.ReadDir(w.dir)
	if err != nil {
		return
	}
	for _, e := range ents {
		if info, err := e.Info(); err == nil && time.Since(info.ModTime()) > wireConvTTL {
			_ = os.Remove(filepath.Join(w.dir, e.Name()))
		}
	}
}
