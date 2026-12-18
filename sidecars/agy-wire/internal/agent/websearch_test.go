package agent

import (
	"bytes"
	"encoding/json"
	"os"
	"strconv"
	"strings"
	"testing"
	"unicode/utf8"
)

type wsGolden struct {
	Samples []struct {
		Query    string          `json:"query"`
		Req      json.RawMessage `json:"req"`
		Resp     json.RawMessage `json:"resp"`
		WantBody string          `json:"want_body"`
	} `json:"samples"`
}

func loadWSGolden(t *testing.T) wsGolden {
	t.Helper()
	raw, err := os.ReadFile("testdata/websearch_1528.json")
	if err != nil {
		t.Fatal(err)
	}
	var g wsGolden
	if err := json.Unmarshal(raw, &g); err != nil {
		t.Fatal(err)
	}
	if len(g.Samples) != 6 {
		t.Fatalf("golden 应有 6 个样本,实际 %d", len(g.Samples))
	}
	return g
}

// 数据面请求体与官方逐字节一致(含各层键序)。golden 的 req 是按官方原报文的键序写出的,
// 两边都只去掉空白(json.Compact 保留键序与原样字符),所以字段、值、顺序任何一处不同都会失败。
func TestWebSearchRequestMatchesOfficial(t *testing.T) {
	for _, s := range loadWSGolden(t).Samples {
		var got, want bytes.Buffer
		if err := json.Compact(&got, renderWebSearch(s.Query)); err != nil {
			t.Fatalf("渲染结果不是合法 JSON: %v", err)
		}
		if err := json.Compact(&want, s.Req); err != nil {
			t.Fatal(err)
		}
		if got.String() != want.String() {
			t.Fatalf("查询 %q 的请求体与官方不一致\n got: %s\nwant: %s", s.Query, got.String(), want.String())
		}
	}
}

// 结果文本复原官方:正文(含按字节偏移插入的 [n] 引用标记)逐字节一致;
// 来源区按「每个 chunk 一行 `[n] [title](uri)`、顺序与 chunk 一致」比对
// (抓包脱敏把重定向 URL 连带行尾的 `)` 一起改写了,整段没法逐字节比,见 golden 的 _note)。
func TestWebSearchOutputMatchesOfficial(t *testing.T) {
	for _, s := range loadWSGolden(t).Samples {
		got, err := webSearchOutput(s.Query, s.Resp)
		if err != nil {
			t.Fatalf("查询 %q: %v", s.Query, err)
		}
		head := "The search for \"" + s.Query + "\" returned the following summary:\n"
		if !strings.HasPrefix(got, head) {
			t.Fatalf("查询 %q 的首行不对: %q", s.Query, got[:min(len(got), 120)])
		}
		i := strings.Index(got, "\n\nSources:\n")
		if i < 0 {
			t.Fatalf("查询 %q 缺 Sources 段", s.Query)
		}
		body := got[len(head):i]
		if body != s.WantBody {
			at := 0
			for at < len(body) && at < len(s.WantBody) && body[at] == s.WantBody[at] {
				at++
			}
			lo := max(0, at-60)
			t.Fatalf("查询 %q 的正文第 %d 字节起不一致\n got: %q\nwant: %q", s.Query, at,
				body[lo:min(len(body), at+60)], s.WantBody[lo:min(len(s.WantBody), at+60)])
		}
		// 来源区:逐行对应 groundingChunks
		var r webSearchResult
		if err := json.Unmarshal(s.Resp, &r); err != nil {
			t.Fatal(err)
		}
		chunks := r.Response.Candidates[0].GroundingMetadata.GroundingChunks
		var want strings.Builder
		for k, ch := range chunks {
			want.WriteString("[" + strconv.Itoa(k+1) + "] [" + ch.Web.Title + "](" + ch.Web.URI + ")\n")
		}
		if gotSrc := got[i+len("\n\nSources:\n") : len(got)-len(webSearchNote)]; gotSrc != want.String() {
			t.Fatalf("查询 %q 的来源区不对\n got: %q\nwant: %q", s.Query, gotSrc, want.String())
		}
		if !strings.HasSuffix(got, webSearchNote) {
			t.Fatalf("查询 %q 结尾说明不对", s.Query)
		}
	}
}

func TestWebSearchOutputEdgeCases(t *testing.T) {
	// 没有 grounding:正文原样 + 空 Sources 段 + 固定结尾
	resp := []byte(`{"response":{"candidates":[{"content":{"parts":[{"text":"plain"}]},"groundingMetadata":{}}]}}`)
	got, err := webSearchOutput("q", resp)
	if err != nil {
		t.Fatal(err)
	}
	if want := "The search for \"q\" returned the following summary:\nplain\n\nSources:\n" + webSearchNote; got != want {
		t.Fatalf("无 grounding 时\n got: %q\nwant: %q", got, want)
	}
	// 思考 part 不进正文
	resp = []byte(`{"response":{"candidates":[{"content":{"parts":[{"text":"THINK","thought":true},{"text":"body"}]},"groundingMetadata":{}}]}}`)
	got, _ = webSearchOutput("q", resp)
	if strings.Contains(got, "THINK") || !strings.Contains(got, "body") {
		t.Fatalf("思考 part 不该进正文: %q", got)
	}
	// 越界的 endIndex 跳过,不 panic 也不截断正文
	resp = []byte(`{"response":{"candidates":[{"content":{"parts":[{"text":"ab"}]},` +
		`"groundingMetadata":{"groundingSupports":[{"segment":{"endIndex":999},"groundingChunkIndices":[0]}]}}]}}`)
	got, err = webSearchOutput("q", resp)
	if err != nil || !strings.Contains(got, "\nab\n") {
		t.Fatalf("越界偏移应跳过: err=%v got=%q", err, got)
	}
	// 一段对应多个来源:连写不加分隔
	resp = []byte(`{"response":{"candidates":[{"content":{"parts":[{"text":"ab"}]},` +
		`"groundingMetadata":{"groundingSupports":[{"segment":{"endIndex":2},"groundingChunkIndices":[0,2]}]}}]}}`)
	got, _ = webSearchOutput("q", resp)
	if !strings.Contains(got, "ab[1][3]") {
		t.Fatalf("多来源应连写 [1][3]: %q", got)
	}
	if _, err := webSearchOutput("q", []byte(`{"response":{"candidates":[]}}`)); err == nil {
		t.Fatal("没有候选应报错")
	}
	// 官方格式串是 `The search for "%s"`:查询词里的引号、反斜杠原样保留
	got, _ = webSearchOutput(`"exact phrase" a\b`, []byte(`{"response":{"candidates":[{"content":{"parts":[{"text":"x"}]}}]}}`))
	if !strings.HasPrefix(got, `The search for ""exact phrase" a\b" returned the following summary:`+"\n") {
		t.Fatalf("查询词应原样加引号,不转义: %q", got[:min(len(got), 80)])
	}
	// 回包里 support 不按 endIndex 升序时结果不变
	asc := []byte(`{"response":{"candidates":[{"content":{"parts":[{"text":"abcd"}]},"groundingMetadata":{"groundingSupports":[` +
		`{"segment":{"endIndex":2},"groundingChunkIndices":[0]},{"segment":{"endIndex":4},"groundingChunkIndices":[1]}]}}]}}`)
	desc := []byte(`{"response":{"candidates":[{"content":{"parts":[{"text":"abcd"}]},"groundingMetadata":{"groundingSupports":[` +
		`{"segment":{"endIndex":4},"groundingChunkIndices":[1]},{"segment":{"endIndex":2},"groundingChunkIndices":[0]}]}}]}}`)
	ga, _ := webSearchOutput("q", asc)
	gd, _ := webSearchOutput("q", desc)
	if ga != gd || !strings.Contains(ga, "ab[1]cd[2]") {
		t.Fatalf("乱序 support 应得到同样结果:\n%q\n%q", ga, gd)
	}
	// endIndex 落在多字节字符中间:挪到字符边界,不产出非法 UTF-8
	mid := []byte(`{"response":{"candidates":[{"content":{"parts":[{"text":"你好"}]},"groundingMetadata":{"groundingSupports":[` +
		`{"segment":{"endIndex":4},"groundingChunkIndices":[0]}]}}]}}`)
	gm, _ := webSearchOutput("q", mid)
	if !utf8.ValidString(gm) || !strings.Contains(gm, "你好[1]") {
		t.Fatalf("切在字符中间应挪到边界: %q", gm)
	}
}

// 协议模式:模型调 search_web 时由 agy-wire 自己走数据面,不交给客户端;
// 结果按官方形态写回历史,下一次生成就能看到(1.5.28 抓包:官方总是自己搜)。
func TestWireSearchWebRunsInternally(t *testing.T) {
	g := loadWSGolden(t)
	s := g.Samples[0]
	fg := &fakeGen{results: []*genResult{
		{calls: []FunctionCall{{ID: "call_1", Name: "search_web",
			Args: json.RawMessage(`{"query":` + strconv.Quote(s.Query) + `}`)}}, signature: "S1"},
		{text: "done"},
	}}
	d := newWireTestDaemon(t, fg, nil)
	var gotURL, gotBody string
	d.testCtrl = func(method, url string, body []byte) ([]byte, int, error) {
		gotURL, gotBody = url, string(body)
		return s.Resp, 200, nil
	}
	// 网关说它能把 search_web 翻译给客户端,也不该交出去
	r := chat(t, d, withBuiltinOK(baseParams("gemini-4-argon-high",
		wireTurn{Kind: "user", FP: "u1", Text: "搜一下"}), "search_web", "run_command"))
	if r["stopReason"] != "end_turn" {
		t.Fatalf("search_web 应内部执行完直接继续,不该交给客户端: %v", r)
	}
	if !strings.HasSuffix(gotURL, "/v1internal:generateContent") {
		t.Fatalf("应打非流式 generateContent,实际 %q", gotURL)
	}
	for _, want := range []string{`"requestType":"web_search"`, `"model":"` + webSearchModel + `"`, `"googleSearch"`} {
		if !strings.Contains(strings.ReplaceAll(gotBody, " ", ""), strings.ReplaceAll(want, " ", "")) {
			t.Fatalf("数据面请求缺 %s: %s", want, gotBody[:min(len(gotBody), 200)])
		}
	}
	hist := allParts(t, fg.bodies[1])
	if !strings.Contains(hist, `returned the following summary`) || !strings.Contains(hist, `Sources:`) {
		t.Fatalf("历史里应写回官方形态的搜索结果: %s", hist[:min(len(hist), 400)])
	}
	if strings.Contains(hist, "is not available") {
		t.Fatal("不该把 search_web 当成对不上的工具")
	}
}
