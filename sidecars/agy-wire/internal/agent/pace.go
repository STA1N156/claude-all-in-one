package agent

import (
	"context"
	"math"
	"math/rand/v2"
	"time"
)

// 控制面各步之间的等待(2026-12-10)。
//
// 官方的启动请求不是死顺序串行:前几个是一条链,后面几个重叠发,头像在独立协程里,
// 所以两次启动的先后顺序都不一样(两份抓包顺序不同)。我们以前 8 个请求死顺序、首尾相接,
// 全池每个号每次启动都一模一样,这本身就是「全池一致」的指纹。这里复刻的是**机制**(哪些串行、
// 哪些并发、各步之间大约停多久),让真实网络延迟自然打乱先后,而不是凭空加噪声。
//
// 停顿的量级来自抓包(样本只有 1~4 个,只取量级):对数正态,越界重抽(不截断,免得边界堆尖峰)。
// 不用均匀分布:均匀分布有硬上下限、直方图是平的,全池数据叠起来一眼能看出边界。
//
// 官方本身精确的节拍(60s fetchConfig、每 6 拍跟一次目录刷新)**不加抖动**:抓包里是 60.000s,
// 加抖动反而成了「不是官方客户端」的特征。
type paceStep int

const (
	// initialize → 第一个启动请求(userinfo)。官方 initialize 时就建好 60s 节拍,但本地初始化要一会儿
	// 才发第一个请求:1.5.27 新进程 2.275s、静置 180s 后约 0.4s,1.5.28 新进程 0.829s。节拍相位与启动
	// 那串请求之间的这段偏移谷歌算得出来(启动 userinfo 到每拍 fetchConfig 的时间差 mod 60s),所以不能是 0。
	// 代价:冷启动的第一个请求多等约 1 秒。
	paceInit paceStep = iota
	// userinfo 回来 → 发 loadCodeAssist。实测 0.12s。
	paceLCA
	// userinfo 回来 → 独立协程拉头像。实测约 0.7s、1.56s、1.06s。
	paceAvatar
	// loadCodeAssist 回来 → 发 fetchAvailableModels(1.5.28 目录紧跟 load)。实测几乎立刻。
	paceChain
	// 目录发出 → 发额度(目录还没回来)。1.5.28 实测 0.62s。
	paceQuota
	// 额度发出 → 发 fetchAdminControls。1.5.28 实测 0.122s。
	paceFanout
	// fetchAdminControls 发出 → listExperiments / fetchUserInfo(两者几乎同时)。1.5.28 实测 0.043s。
	paceFanoutTail
	// 启动那几个都回来 → 发 fetchConfig(1.6.0 为一份)。实测 0~0.2s。
	paceConfig
	// fetchConfig 发出 → 放行 session/new(官方 session/new 的回包在 fetchConfig 发出之后,
	// 所以第一个对话请求总在启动 fetchConfig 之后)。实测 0.087s。
	paceReady
	// 第 6 拍 fetchConfig 回来 → 目录刷新的第一个请求。实测 0.29/0.56/0.57/1.37/0.33s。
	pacePair
	// 目录刷新两个请求之间:1.5.28 重叠发出,后一个在前一个发出后约 52ms 发(不等前一个回来)。
	pacePairGap
)

type paceDist struct {
	median, lo, hi time.Duration
	sigma          float64 // ln 空间标准差
}

var paceTable = map[paceStep]paceDist{
	paceInit:       {median: 1200 * time.Millisecond, sigma: 0.6, lo: 300 * time.Millisecond, hi: 3500 * time.Millisecond},
	paceLCA:        {median: 120 * time.Millisecond, sigma: 0.5, lo: 20 * time.Millisecond, hi: 600 * time.Millisecond},
	paceAvatar:     {median: time.Second, sigma: 0.45, lo: 300 * time.Millisecond, hi: 3 * time.Second},
	paceChain:      {median: 20 * time.Millisecond, sigma: 0.6, lo: 2 * time.Millisecond, hi: 150 * time.Millisecond},
	paceQuota:      {median: 600 * time.Millisecond, sigma: 0.4, lo: 200 * time.Millisecond, hi: 1500 * time.Millisecond},
	paceFanout:     {median: 120 * time.Millisecond, sigma: 0.5, lo: 20 * time.Millisecond, hi: 500 * time.Millisecond},
	paceFanoutTail: {median: 45 * time.Millisecond, sigma: 0.5, lo: 5 * time.Millisecond, hi: 200 * time.Millisecond},
	paceConfig:     {median: 50 * time.Millisecond, sigma: 0.8, lo: 5 * time.Millisecond, hi: 600 * time.Millisecond},
	paceReady:      {median: 80 * time.Millisecond, sigma: 0.5, lo: 20 * time.Millisecond, hi: 300 * time.Millisecond},
	pacePair:       {median: 600 * time.Millisecond, sigma: 0.6, lo: 150 * time.Millisecond, hi: 3 * time.Second},
	pacePairGap:    {median: 50 * time.Millisecond, sigma: 0.6, lo: 5 * time.Millisecond, hi: 300 * time.Millisecond},
}

// draw 按对数正态抽一次,落在 [lo, hi] 外就重抽(在浮点上判界,再转 Duration,免得极端值转换溢出)。
func (p paceDist) draw() time.Duration {
	for i := 0; i < 64; i++ {
		f := float64(p.median) * math.Exp(p.sigma*rand.NormFloat64())
		if f >= float64(p.lo) && f <= float64(p.hi) {
			return time.Duration(f)
		}
	}
	return p.median
}

func defaultPace(step paceStep) time.Duration {
	if p, ok := paceTable[step]; ok {
		return p.draw()
	}
	return 0
}

// sleepPace 按这一步的分布停一会儿(ctx 取消就提前返回)。
func (d *Daemon) sleepPace(ctx context.Context, step paceStep) {
	pace := d.pace
	if pace == nil {
		pace = defaultPace
	}
	dur := pace(step)
	if dur <= 0 {
		return
	}
	t := time.NewTimer(dur)
	defer t.Stop()
	select {
	case <-ctx.Done():
	case <-t.C:
	}
}

// pairLCAFirst 目录刷新那一对谁先发:官方两者都出现过(30 分钟长样本 5 次里 2 次 loadCodeAssist 先),
// 取各一半。
func pairLCAFirst() bool {
	return rand.IntN(2) == 0
}
