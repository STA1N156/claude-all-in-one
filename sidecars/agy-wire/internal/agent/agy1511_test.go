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

func TestUserAgentIs160(t *testing.T) {
	ua := transport.UserAgent
	for _, want := range []string{"antigravity/cli/1.6.0 (", "cl=1046865824;", "host_path=acp-client/1.0.0)"} {
		if !strings.Contains(ua, want) {
			t.Fatalf("UA 缺 %q: %s", want, ua)
		}
	}
	var init struct {
		AgentInfo struct {
			Version string `json:"version"`
		} `json:"agentInfo"`
	}
	if err := json.Unmarshal(initializeResult, &init); err != nil {
		t.Fatal(err)
	}
	if init.AgentInfo.Version != "1.6.0" {
		t.Fatalf("ACP initialize 版本 = %q", init.AgentInfo.Version)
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
	m := res.(map[string]any)
	lca, _ := m["loadCodeAssist"].(json.RawMessage)
	sum, _ := m["summary"].(json.RawMessage)
	if string(lca) != `{"paidTier":{"id":"g1-pro-tier"}}` || string(sum) != `{"groups":[]}` {
		t.Fatalf("回包不对: %s / %s", lca, sum)
	}
	if at, _ := m["fetchedAtUnixMs"].(int64); at != d.ctrl.quotaAt.UnixMilli() {
		t.Fatalf("fetchedAtUnixMs = %v,应为快照获取时刻 %d", m["fetchedAtUnixMs"], d.ctrl.quotaAt.UnixMilli())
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

// 官方无追加段时系统提示以 </user_information> 收尾、不带换行;有追加段时用一个换行接上。
func TestSystemPromptTailMatchesOfficial(t *testing.T) {
	bare := RenderSystemPrompt("/h", "/w", "c", "", nil, "", "")
	if !strings.HasSuffix(bare, "\n</user_information>") {
		t.Fatalf("无追加段应以 </user_information> 收尾,实际结尾 %q", bare[len(bare)-30:])
	}
	withAppend := RenderSystemPrompt("/h", "/w", "c", "", nil, "APPEND", "")
	if !strings.HasSuffix(withAppend, "</user_information>\nAPPEND") {
		t.Fatalf("追加段应以一个换行接在 </user_information> 后,实际结尾 %q", withAppend[len(withAppend)-30:])
	}
}

// 1.5.28 的两处内置文本变化(官方 12-10 抓包原文):image-generator 描述加了 Nano Banana,
// read_file 描述写明单次读取上限。工具表其余部分与官方逐字节一致(抓包比对)。
func TestAssetsTextAt1528(t *testing.T) {
	sys := RenderSystemPrompt("/h", "/w", "c", "", nil, "", "")
	if !strings.Contains(sys, "- image-generator: Generates or edits images from a brief (powered by Nano Banana) and replies with the saved file paths.") {
		t.Fatal("系统提示缺 1.5.28 的 image-generator 原文")
	}
	if !strings.Contains(string(builtinToolsRaw), `"Read the contents of a text, image, pdf, video, or audio file. Each read returns at most 800 lines or 46080 bytes.`) {
		t.Fatal("read_file 描述不是 1.5.28 原文")
	}
}
