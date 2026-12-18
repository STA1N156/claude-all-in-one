package agent

import (
	"encoding/json"
	"fmt"
	"strings"

	"agywire/internal/schema"
)

// 协议模式下模型返回的工具调用怎么处理(见 wireLoop)。
//
// 2026-11-23 线上:模型常把工具名写错——裸名(`run_code`、`read`,客户端工具没带 MCP 前缀)、
// 前缀漏了随机后缀(`mcp_c_read`,真名是 `mcp_c_<hex>_read`)、或调客户端没有对应工具的内置工具
// (`search_web`)。旧逻辑一律标成内置工具交给网关,网关翻译不了就丢掉,整轮没有调用时变成静默的
// end_turn,客户端 agent 就停住了;客户端下一轮的历史也和记录对不上,被迫重建 cascade。

type wireRouteKind int

const (
	routeInternal wireRouteKind = iota // 内置 read_file 读网关落盘的附件,agy-wire 自己执行
	routeMCP                           // 客户端工具(MCP),name = 短名
	routeBuiltin                       // agy 内置工具,网关能翻译成客户端工具
	routeBad                           // 对不上任何工具:不交给客户端,写回 reject 让模型改正
)

type wireCallRoute struct {
	kind   wireRouteKind
	name   string          // 交给网关的名字(MCP 短名 / 内置工具名)
	args   json.RawMessage // 非空时覆盖 fc.Args
	reject string          // routeBad 时写回给模型的错误说明
}

// routeWireCall 判定一个调用的去向。顺序:
//  1. 读附件的内置 read_file → 自己执行;
//  2. 旧网关没传 builtinOK → 与改动前完全一致:带前缀的给客户端,其余一律交网关;
//  3. 带本对话 MCP 前缀且短名确实声明过 → 客户端工具(前缀对、短名写错的继续往下纠正);
//  4. 网关说这一轮能翻译的内置工具 → 交给网关翻译(参数按内置工具的格式,翻译器认得);
//  5. 名字能对上某个客户端工具(裸短名,或 `mcp_<任意>_<短名>`)→ 按该客户端工具处理;
//  6. 其余 → 对不上。
func (d *Daemon) routeWireCall(fc FunctionCall, prefix string, tools []schema.MCPTool, builtinOK *[]string) wireCallRoute {
	if d.wireInternal(fc) {
		return wireCallRoute{kind: routeInternal}
	}
	hasPrefix := prefix != "" && strings.HasPrefix(fc.Name, prefix)
	if builtinOK == nil {
		if hasPrefix {
			return wireCallRoute{kind: routeMCP, name: strings.TrimPrefix(fc.Name, prefix)}
		}
		return wireCallRoute{kind: routeBuiltin, name: fc.Name}
	}
	if hasPrefix {
		if short := strings.TrimPrefix(fc.Name, prefix); toolDeclared(short, tools) {
			return wireCallRoute{kind: routeMCP, name: short}
		}
	}
	if containsStr(*builtinOK, fc.Name) {
		if fc.Name == "edit_file" && !editFileTranslatable(fc.Args) {
			return wireCallRoute{kind: routeBad, reject: editFileMultiReject}
		}
		return wireCallRoute{kind: routeBuiltin, name: fc.Name}
	}
	if short := matchMCPShortName(fc.Name, tools); short != "" {
		return wireCallRoute{kind: routeMCP, name: short}
	}
	return wireCallRoute{kind: routeBad, reject: badToolReject(fc.Name, prefix, tools)}
}

func toolDeclared(short string, tools []schema.MCPTool) bool {
	for _, t := range tools {
		if t.Name != "" && t.Name == short {
			return true
		}
	}
	return false
}

// matchMCPShortName:名字本身是某个客户端工具短名,或形如 `mcp_<任意>_<短名>`
// (漏了 / 写错服务器后缀)时返回该短名;多个短名都能对上取最长的(`read_file` 优先于 `file`)。
func matchMCPShortName(name string, tools []schema.MCPTool) string {
	best := ""
	for _, t := range tools {
		if t.Name == "" {
			continue
		}
		hit := name == t.Name ||
			(strings.HasPrefix(name, "mcp_") && strings.HasSuffix(name, "_"+t.Name))
		if hit && len(t.Name) > len(best) {
			best = t.Name
		}
	}
	return best
}

// badToolReject 写回给模型的说明:工具不存在 / 不可用,并列出可用的完整工具名(最多 12 个)。
func badToolReject(name, prefix string, tools []schema.MCPTool) string {
	const maxListed = 12
	var names []string
	for _, t := range tools {
		if len(names) == maxListed {
			names = append(names, "...")
			break
		}
		names = append(names, prefix+t.Name)
	}
	if len(names) == 0 {
		return fmt.Sprintf("Tool %q is not available in this environment and no workspace tools were provided. Answer directly in plain text.", name)
	}
	return fmt.Sprintf("Tool %q is not available in this environment. Call tools only by their exact declared names: %s.", name, strings.Join(names, ", "))
}

// wireEmptyResult:这次生成什么都没给——没有工具调用、正文为空(只有思考也算)。
// 输出上限截断、内容安全拦截不算:前者交回 max_tokens,后者重来也一样,白耗额度。
func wireEmptyResult(res *genResult) bool {
	if len(res.calls) > 0 || strings.TrimSpace(res.text) != "" {
		return false
	}
	switch res.finish {
	case "MAX_TOKENS", "SAFETY", "PROHIBITED_CONTENT", "BLOCKLIST", "SPII", "RECITATION", "IMAGE_SAFETY":
		return false
	}
	return true
}

func badCallNames(calls []FunctionCall, routes []wireCallRoute) string {
	var names []string
	for k, r := range routes {
		if r.kind == routeBad {
			names = append(names, calls[k].Name)
		}
	}
	return strings.Join(names, ",")
}

func containsStr(xs []string, x string) bool {
	for _, v := range xs {
		if v == x {
			return true
		}
	}
	return false
}

// editFileMultiReject:edit_file 无法等价翻译成客户端单处编辑时写回给模型的说明(同一轮改正)。
const editFileMultiReject = "edit_file in this environment applies exactly one edit per call. " +
	"Pass Path with either Target and Replacement, or an Edits array containing exactly one {Target, Replacement} item. " +
	"For several changes, issue one edit_file call per change."

// editFileTranslatable:1.5.22 的 edit_file 可带批量 `Edits:[{Target,Replacement}]`,而客户端的 Edit 工具
// 一次只改一处。判定与网关 `BuiltinXlate::translate("edit_file")` 逐条一致(两边不一致就会出现「这里放行、
// 网关翻译失败 → 整轮静默 end_turn」):
//   - Path(或 file_path / path)必须是字符串;
//   - Edits 缺省或为 null:顶层 Target(或 old_string)必须是字符串,Replacement 可缺省(= 空串);
//   - Edits 非 null:顶层不能同时有字符串 Target/old_string(两种写法混用);Edits 必须恰好一项,
//     且该项 Target、Replacement 都是字符串(空串 = 删除,须显式给出)。
//
// 不满足的在 agy-wire 内写回错误让模型同一轮改正,绝不交给网关后被静默丢弃或只执行其中一部分。
func editFileTranslatable(raw json.RawMessage) bool {
	var a map[string]json.RawMessage
	if json.Unmarshal(raw, &a) != nil {
		return false
	}
	// strOf:按别名顺序找第一个字符串值(网关 str_field_allow_empty / str_field 同样按序跳过非字符串)。
	strOf := func(m map[string]json.RawMessage, nonEmpty bool, keys ...string) bool {
		for _, k := range keys {
			if v, ok := m[k]; ok {
				var s string
				if json.Unmarshal(v, &s) == nil && string(v) != "null" && (!nonEmpty || s != "") {
					return true
				}
			}
		}
		return false
	}
	if !strOf(a, true, "Path", "file_path", "path") { // 网关 str_field:Path 须非空
		return false
	}
	topTarget := strOf(a, false, "Target", "old_string")
	edits, hasEdits := a["Edits"]
	if !hasEdits || string(edits) == "null" {
		return topTarget
	}
	if topTarget {
		return false
	}
	var items []map[string]json.RawMessage
	if json.Unmarshal(edits, &items) != nil || len(items) != 1 {
		return false
	}
	return strOf(items[0], false, "Target") && strOf(items[0], false, "Replacement")
}
