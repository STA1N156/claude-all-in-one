// Package pj 按 protojson(Go google.golang.org/protobuf/encoding/protojson)的输出规则写 JSON。
//
// agy 用 protojson 序列化发往 CCPA 的请求,和 encoding/json 有几处字节级差异(golden 实测):
//   - 不做 HTML 转义(< > & 原样),非 ASCII 原样输出,U+2028/2029 不转义;
//   - 控制字符:\b \f \n \r \t 用短形式,其余 <0x20 用 \u00xx(小写十六进制);
//   - int64/uint64 输出为带引号的字符串,int32/double 输出为数字;
//   - double 用 ES6 风格:1e-6 ≤ |x| < 1e21 时定点,否则指数形式;
//   - 单行输出;对象字段按 proto 声明顺序(由调用方保证),map 按键排序;
//   - 逗号后是否带一个空格由 protojson 的 detrand 决定:它按**二进制文件哈希**伪随机选定,同一个 agy 版本恒定、
//     换版本可能翻转(1.5.22 无空格,1.5.23 有,见 CommaSpace)。冒号后从不加空格。
package pj

import (
	"math"
	"sort"
	"strconv"
	"unicode/utf8"
)

// CommaSpace:逗号后是否加空格。对齐 agy 1.5.23(2026-12-05 真机抓包:38 条生成请求 8791/8791 个逗号后都带
// 一个 ASCII 空格)。升级对齐版本时必须按新版真机报文重新核对,不能沿用。
const CommaSpace = true

// Buf 是一个追加式 JSON 写出器。调用方负责结构正确,逗号由 Buf 自动处理。
type Buf struct {
	b        []byte
	nonEmpty []bool // 栈:当前容器是否已写过元素
	afterKey bool   // 刚写完键,下一个值前不加逗号
}

// Bytes 返回结果。
func (w *Buf) Bytes() []byte { return w.b }

// String 返回结果字符串。
func (w *Buf) String() string { return string(w.b) }

// sep 在写一个新元素(值或键)前调用:必要时补逗号。
func (w *Buf) sep() {
	if w.afterKey {
		w.afterKey = false
		return
	}
	n := len(w.nonEmpty)
	if n == 0 {
		return
	}
	if w.nonEmpty[n-1] {
		w.b = appendComma(w.b)
	}
	w.nonEmpty[n-1] = true
}

// ObjStart 开始一个对象。
func (w *Buf) ObjStart() *Buf {
	w.sep()
	w.b = append(w.b, '{')
	w.nonEmpty = append(w.nonEmpty, false)
	return w
}

// ObjEnd 结束对象。
func (w *Buf) ObjEnd() *Buf {
	w.b = append(w.b, '}')
	w.nonEmpty = w.nonEmpty[:len(w.nonEmpty)-1]
	return w
}

// ArrStart 开始一个数组。
func (w *Buf) ArrStart() *Buf {
	w.sep()
	w.b = append(w.b, '[')
	w.nonEmpty = append(w.nonEmpty, false)
	return w
}

// ArrEnd 结束数组。
func (w *Buf) ArrEnd() *Buf {
	w.b = append(w.b, ']')
	w.nonEmpty = w.nonEmpty[:len(w.nonEmpty)-1]
	return w
}

// Key 写对象键;紧随其后必须写一个值。
func (w *Buf) Key(k string) *Buf {
	w.sep()
	w.b = AppendString(w.b, k)
	w.b = append(w.b, ':')
	w.afterKey = true
	return w
}

// Str 写字符串值。
func (w *Buf) Str(s string) *Buf {
	w.sep()
	w.b = AppendString(w.b, s)
	return w
}

// Bool 写布尔值。
func (w *Buf) Bool(v bool) *Buf {
	w.sep()
	w.b = strconv.AppendBool(w.b, v)
	return w
}

// Int32 写 int32(数字)。
func (w *Buf) Int32(v int64) *Buf {
	w.sep()
	w.b = strconv.AppendInt(w.b, v, 10)
	return w
}

// Int64 写 int64(protojson 规则:带引号字符串)。
func (w *Buf) Int64(v int64) *Buf {
	w.sep()
	w.b = append(w.b, '"')
	w.b = strconv.AppendInt(w.b, v, 10)
	w.b = append(w.b, '"')
	return w
}

// Double 写 double(ES6 格式)。
func (w *Buf) Double(v float64) *Buf {
	w.sep()
	w.b = AppendDouble(w.b, v)
	return w
}

func appendComma(b []byte) []byte {
	if CommaSpace {
		return append(b, ',', ' ')
	}
	return append(b, ',')
}

// Raw 写一段已编码好的紧凑 JSON(内嵌资产等):字符串之外的逗号按 CommaSpace 规则改写,
// 与 Buf 自己写出的部分保持同一分隔风格;字符串内部原样不动。输入须是紧凑 JSON(结构空白会原样保留)。
func (w *Buf) Raw(raw []byte) *Buf {
	w.sep()
	w.b = AppendRawSpaced(w.b, raw)
	return w
}

// AppendRawSpaced 把紧凑 JSON 追加到 out,字符串之外的每个逗号按 CommaSpace 规则补空格。
func AppendRawSpaced(out, raw []byte) []byte {
	if !CommaSpace {
		return append(out, raw...)
	}
	inStr, esc := false, false
	for _, c := range raw {
		out = append(out, c)
		switch {
		case inStr && esc:
			esc = false
		case inStr && c == '\\':
			esc = true
		case inStr && c == '"':
			inStr = false
		case !inStr && c == '"':
			inStr = true
		case !inStr && c == ',':
			out = append(out, ' ')
		}
	}
	return out
}

// SortedKeys 返回 map 键的升序列表(protojson 对 map 字段按键排序输出)。
func SortedKeys[V any](m map[string]V) []string {
	ks := make([]string, 0, len(m))
	for k := range m {
		ks = append(ks, k)
	}
	sort.Strings(ks)
	return ks
}

// AppendString 按 protojson 规则编码字符串。非法 UTF-8 按 U+FFFD 替换(protojson 会报错拒发,
// 我们宁可替换也不让请求失败;正常客户端输入不会出现)。
func AppendString(out []byte, s string) []byte {
	out = append(out, '"')
	for i := 0; i < len(s); {
		r, n := utf8.DecodeRuneInString(s[i:])
		if r == utf8.RuneError && n == 1 {
			out = append(out, "�"...)
			i++
			continue
		}
		switch {
		case r == '"':
			out = append(out, '\\', '"')
		case r == '\\':
			out = append(out, '\\', '\\')
		case r < ' ':
			switch r {
			case '\b':
				out = append(out, '\\', 'b')
			case '\f':
				out = append(out, '\\', 'f')
			case '\n':
				out = append(out, '\\', 'n')
			case '\r':
				out = append(out, '\\', 'r')
			case '\t':
				out = append(out, '\\', 't')
			default:
				out = append(out, '\\', 'u', '0', '0')
				const hex = "0123456789abcdef"
				out = append(out, hex[r>>4], hex[r&0xf])
			}
		default:
			out = append(out, s[i:i+n]...)
		}
		i += n
	}
	return append(out, '"')
}

// AppendDouble 按 protojson(ES6)规则编码 double。
func AppendDouble(out []byte, n float64) []byte {
	switch {
	case math.IsNaN(n):
		return append(out, `"NaN"`...)
	case math.IsInf(n, 1):
		return append(out, `"Infinity"`...)
	case math.IsInf(n, -1):
		return append(out, `"-Infinity"`...)
	}
	fmtc := byte('f')
	if abs := math.Abs(n); abs != 0 && (abs < 1e-6 || abs >= 1e21) {
		fmtc = 'e'
	}
	out = strconv.AppendFloat(out, n, fmtc, -1, 64)
	if fmtc == 'e' {
		// 1e+21 → 1e+21(protojson 保留 '+',但去掉指数前导零:1e-07 → 1e-7)
		k := len(out)
		if k >= 4 && out[k-4] == 'e' && out[k-2] == '0' {
			out[k-2] = out[k-1]
			out = out[:k-1]
		}
	}
	return out
}
