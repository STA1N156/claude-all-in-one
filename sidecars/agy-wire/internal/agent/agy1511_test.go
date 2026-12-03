package agent

import (
	"bytes"
	"context"
	"encoding/json"
	"regexp"
	"strings"
	"testing"
	"time"

	"agywire/internal/transport"
)

// 1.5.11 swarm 工具 `name` 参数说明(2026-11-19 实验号真 agy 抓包原文)。比 1.5.9 长 127 字节,
// 漏改时 wire 每个带工具的生成请求固定比真 agy 少 127 字节。
const swarmNameDesc1511 = "Roster name of the worker, for add, model and kill (or base name when n > 1 or tasks is set). " +
	"Worker names: lowercase, starting with a letter or digit, up to 24 of a-z, 0-9, - and _ (including any -<k> suffix); " +
	"not all, coordinator or coordinator-*."

func TestSwarmNameDescriptionMatches1511(t *testing.T) {
	var tools []struct {
		FunctionDeclarations []struct {
			Name       string `json:"name"`
			Parameters struct {
				Properties map[string]struct {
					Description string `json:"description"`
				} `json:"properties"`
			} `json:"parameters"`
		} `json:"functionDeclarations"`
	}
	if err := json.Unmarshal(builtinToolsRaw, &tools); err != nil {
		t.Fatalf("builtin_tools.json 解析失败: %v", err)
	}
	found := false
	for _, tl := range tools {
		for _, fd := range tl.FunctionDeclarations {
			if fd.Name == "swarm" {
				found = true
				if got := fd.Parameters.Properties["name"].Description; got != swarmNameDesc1511 {
					t.Fatalf("swarm name 说明与 1.5.11 不一致:\n%q", got)
				}
			}
		}
	}
	if !found {
		t.Fatal("没有找到 swarm 工具")
	}
	// 资产是原样拼进请求体的:尖括号必须是原文字节(与真 agy 一致),不能是 < 转义。
	if !bytes.Contains(builtinToolsRaw, []byte("(including any -<k> suffix)")) {
		t.Fatal("swarm 说明里的 <k> 必须以原始字节出现")
	}
}

func TestUserAgentIs1518(t *testing.T) {
	ua := transport.UserAgent
	for _, want := range []string{"antigravity/cli/1.5.22 (", "cl=1034017464;", "host_path=acp-client/1.0.0)"} {
		if !strings.Contains(ua, want) {
			t.Fatalf("UA 缺 %q: %s", want, ua)
		}
	}
}

// 协议模式的 MCP 服务名永远带 8 位十六进制后缀,即使它是进程里第一次注册。
func TestWireMCPServerNameAlwaysHashed(t *testing.T) {
	d := &Daemon{mcpServers: map[string]int{}}
	re := regexp.MustCompile(`^c_[0-9a-f]{8}$`)
	for i := 0; i < 3; i++ {
		if n := d.wireMCPServerName("c"); !re.MatchString(n) {
			t.Fatalf("第 %d 次 wire 注册名 %q 不带哈希", i+1, n)
		}
	}
	// ACP 会话照旧:原名已被占用,也带哈希。
	if n := d.mcpServerName("c"); !re.MatchString(n) {
		t.Fatalf("后续 ACP 注册名 %q 不带哈希", n)
	}
}

func TestUntilIdleRefreshTargetsExactly360s(t *testing.T) {
	now := time.Now()
	cs := &ctrlState{lastRefresh: now.Add(-100 * time.Second)}
	if got := cs.untilIdleRefresh(now); got != 260*time.Second {
		t.Fatalf("上次刷新 100s 前,应再等 260s,得到 %v", got)
	}
	cs.lastRefresh = now.Add(-time.Hour)
	if got := cs.untilIdleRefresh(now); got != minRefreshWait {
		t.Fatalf("早已到期时应立即(最短 %v)刷新,得到 %v", minRefreshWait, got)
	}
}

// 额度缓存新鲜时直接回缓存,不打上游(测试 daemon 没有任何网络能力,打上游必然报错)。
func TestWireQuotaServesFreshCache(t *testing.T) {
	d := &Daemon{ctx: context.Background()}
	d.ctrl.ready = make(chan struct{})
	close(d.ctrl.ready)
	d.ctrl.lcaRaw = []byte(`{"paidTier":{"id":"g1-pro-tier"}}`)
	d.ctrl.quotaRaw = []byte(`{"groups":[]}`)
	d.ctrl.quotaAt = time.Now()
	res, err := d.wireQuota(context.Background())
	if err != nil {
		t.Fatalf("wireQuota: %v", err)
	}
	m := res.(map[string]json.RawMessage)
	if string(m["loadCodeAssist"]) != `{"paidTier":{"id":"g1-pro-tier"}}` || string(m["summary"]) != `{"groups":[]}` {
		t.Fatalf("回包不对: %s / %s", m["loadCodeAssist"], m["summary"])
	}
}

func TestWireQuotaNeedsLoadCodeAssist(t *testing.T) {
	d := &Daemon{ctx: context.Background()}
	d.ctrl.ready = make(chan struct{})
	close(d.ctrl.ready)
	d.ctrl.quotaRaw = []byte(`{}`)
	d.ctrl.quotaAt = time.Now()
	if _, err := d.wireQuota(context.Background()); err == nil {
		t.Fatal("还没有 loadCodeAssist 时应报错,而不是回半份数据")
	}
}
