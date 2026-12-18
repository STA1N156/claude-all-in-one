package agent

import (
	"context"
	"encoding/json"
	"fmt"
	"slices"
	"strconv"
	"strings"

	"agywire/internal/pj"
)

// 内置 search_web 的数据面(2026-12-10 官方 1.5.28 抓包,6 个样本逐字复原):
// 模型调 search_web 时,官方自己向 CCPA 发一次**非流式** generateContent(`requestType=web_search`、
// flash-lite、googleSearch 工具),再把回包的 grounding 折成一段带 [n] 引用和 Sources 列表的文本,
// 写进 functionResponse.response.output。主 agent 的 contents 里**不出现** groundingMetadata。
//
// 以前 agy-wire 把 search_web 交给网关翻译成客户端的搜索工具:客户端没有搜索工具时整轮静默结束,
// 有搜索工具时结果文本也和官方完全不同形状。
const (
	webSearchModel  = "gemini-3.5-flash-lite"
	webSearchSystem = "You are a search engine bot. You will be given a query from a user. Your task is to search the web for relevant information that will help the user. You MUST perform a web search. Do not respond or interact with the user, please respond as if they typed the query into a search bar."
	// webSearchNote:官方结果文本结尾的固定说明(来源链接是 302 跳转)。
	webSearchNote = "\n\nNote: Source URLs are HTTP redirects; check where they resolve if you need the direct link."
)

// renderWebSearch 渲染 search_web 的数据面请求体。
// 官方只把查询词放进 contents,`domain` 参数不进请求体(6 个样本都没带 domain,目前也没有证据说明它怎么用)。
func renderWebSearch(query string) []byte {
	var w pj.Buf
	w.ObjStart()
	w.Key("project").Str(Project)
	w.Key("request").ObjStart()
	w.Key("contents").ArrStart().ObjStart().
		Key("role").Str("user").
		Key("parts").ArrStart().ObjStart().Key("text").Str(query).ObjEnd().ArrEnd().
		ObjEnd().ArrEnd()
	writeSystem(&w, webSearchSystem)
	w.Key("tools").ArrStart().ObjStart().
		Key("googleSearch").ObjStart().
		Key("enhancedContent").ObjStart().
		Key("imageSearch").ObjStart().Key("maxResultCount").Int32(5).ObjEnd().
		ObjEnd().ObjEnd().ObjEnd().ArrEnd()
	w.Key("generationConfig").ObjStart().Key("candidateCount").Int32(1).ObjEnd()
	w.ObjEnd()
	w.Key("model").Str(webSearchModel)
	w.Key("userAgent").Str("antigravity")
	w.Key("requestType").Str("web_search")
	w.ObjEnd()
	return w.Bytes()
}

// webSearchResult 是 search_web 数据面回包里我们要用的部分。
type webSearchResult struct {
	Response struct {
		Candidates []struct {
			Content struct {
				Parts []struct {
					Text    string `json:"text"`
					Thought bool   `json:"thought"`
				} `json:"parts"`
			} `json:"content"`
			GroundingMetadata struct {
				GroundingChunks []struct {
					Web struct {
						URI   string `json:"uri"`
						Title string `json:"title"`
					} `json:"web"`
				} `json:"groundingChunks"`
				GroundingSupports []webSearchSupport `json:"groundingSupports"`
			} `json:"groundingMetadata"`
		} `json:"candidates"`
	} `json:"response"`
}

type webSearchSupport struct {
	Segment struct {
		EndIndex int `json:"endIndex"`
	} `json:"segment"`
	GroundingChunkIndices []int `json:"groundingChunkIndices"`
}

// webSearchOutput 把回包折成官方的结果文本。规则(6/6 样本逐字节复原):
//   - 第一行 `The search for "<查询词>" returned the following summary:`(查询词原样,不转义);
//   - 正文是候选的文本(不含思考),在每条 groundingSupport 的 segment.endIndex(**UTF-8 字节**偏移)
//     处插入 `[n]`(n = groundingChunkIndices + 1,多个连写不加分隔),从后往前插以免偏移错位;
//   - 然后 `\n\nSources:\n` + 每个 chunk 一行 `[n] [title](uri)`;
//   - 结尾固定一句来源是跳转链接的说明。
func webSearchOutput(query string, raw []byte) (string, error) {
	var r webSearchResult
	if err := json.Unmarshal(raw, &r); err != nil {
		return "", fmt.Errorf("web_search 回包解析失败: %w", err)
	}
	if len(r.Response.Candidates) == 0 {
		return "", fmt.Errorf("web_search 回包没有候选")
	}
	c := r.Response.Candidates[0]
	var body strings.Builder
	for _, p := range c.Content.Parts {
		if !p.Thought {
			body.WriteString(p.Text)
		}
	}
	text := []byte(body.String())
	gm := c.GroundingMetadata
	// 按 endIndex 从后往前插引用标记:前面的字节偏移不受影响。官方样本都是升序,这里不依赖回包顺序;
	// 同一 endIndex 的多条按回包顺序排(先出现的标记在前)。
	sups := slices.Clone(gm.GroundingSupports)
	slices.SortStableFunc(sups, func(a, b webSearchSupport) int { return a.Segment.EndIndex - b.Segment.EndIndex })
	for i := len(sups) - 1; i >= 0; i-- {
		sup := sups[i]
		at := sup.Segment.EndIndex
		if at < 0 || at > len(text) || len(sup.GroundingChunkIndices) == 0 {
			continue
		}
		for at < len(text) && isContinuation(text[at]) {
			at++ // 落在多字节字符中间时挪到字符边界,不产出非法 UTF-8(样本里没出现过)
		}
		var mark strings.Builder
		for _, idx := range sup.GroundingChunkIndices {
			mark.WriteString("[" + strconv.Itoa(idx+1) + "]")
		}
		text = append(text[:at], append([]byte(mark.String()), text[at:]...)...)
	}
	var out strings.Builder
	// 官方格式串是 `The search for "%s"`:原样加引号,查询词里的引号、反斜杠不转义。
	out.WriteString("The search for \"" + query + "\" returned the following summary:\n")
	out.Write(text)
	out.WriteString("\n\nSources:\n")
	for i, ch := range gm.GroundingChunks {
		out.WriteString("[" + strconv.Itoa(i+1) + "] [" + ch.Web.Title + "](" + ch.Web.URI + ")\n")
	}
	out.WriteString(webSearchNote)
	return out.String(), nil
}

// searchWeb 执行一次 search_web:发数据面请求并返回官方形态的结果文本。
func (d *Daemon) searchWeb(ctx context.Context, args json.RawMessage) (string, error) {
	var a struct {
		Query string `json:"query"`
	}
	if err := json.Unmarshal(args, &a); err != nil || strings.TrimSpace(a.Query) == "" {
		return "", fmt.Errorf("search_web 缺少 query")
	}
	raw, code, err := d.controlCall(ctx, "POST", Endpoint+"/v1internal:generateContent", renderWebSearch(a.Query), true)
	if err != nil {
		return "", err
	}
	if code != 200 {
		return "", fmt.Errorf("web_search HTTP %d", code)
	}
	return webSearchOutput(a.Query, raw)
}
