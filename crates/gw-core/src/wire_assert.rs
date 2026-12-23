//! 共享逐字节线缆契约断言工具（纯 Rust，零 I/O，供所有伪装 provider 的黄金测试复用）。
//!
//! 为什么要单独实现词法级保序 JSON 解析器：
//! `serde_json::Value` 默认使用 `BTreeMap` 存储对象键，反序列化会**静默吞掉原始键顺序**；
//! 若测试把出站 JSON 解析成 `Value` 或对键做 `.sort()` 后比较，哪怕顶层或嵌套字段顺序与官方抓包
//! 完全颠倒，单测也会全绿。本模块直接从原始 UTF-8 字节流提取每一层 JSON 对象的精确键顺序、
//! 节点类型与数组长度骨架（带最大嵌套深度防护与 $O(N)$ 重复键拒绝），以及 HTTP/1.1 原始
//! `Vec<u8>` 报文中的精确请求行、混合大小写头名顺序与零 Cookie 约束。

use std::collections::HashSet;

/// 防恶意超深嵌套 JSON 触发栈溢出的最大递归深度上限。
pub const MAX_JSON_DEPTH: usize = 128;

/// 词法级保序 JSON 骨架节点（同时保留对象精确键序、数组长度与标量类型，消除标量/空数组混淆盲区）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OrderedJsonNode {
    Object(Vec<(String, OrderedJsonNode)>),
    Array(Vec<OrderedJsonNode>),
    String,
    Number,
    Bool,
    Null,
}

/// 词法级保序解析原始 RFC 8259 JSON 文本，拒绝同层重复键与超深嵌套，返回保序结构骨架树。
pub fn parse_ordered_json_keys(raw: &str) -> Result<OrderedJsonNode, String> {
    let mut parser = JsonKeyParser {
        bytes: raw.as_bytes(),
        pos: 0,
    };
    parser.skip_ws();
    let node = parser.parse_value(0)?;
    parser.skip_ws();
    if parser.pos != parser.bytes.len() {
        return Err(format!("JSON 末尾存在多余字节 (offset={})", parser.pos));
    }
    Ok(node)
}

/// 深度优先提取原始 JSON 中每一个对象的 `(json_path, 保序键名列表)`。
pub fn ordered_key_paths(raw: &str) -> Result<Vec<(String, Vec<String>)>, String> {
    let root = parse_ordered_json_keys(raw)?;
    let mut out = Vec::new();
    collect_paths(&root, "$", &mut out);
    Ok(out)
}

fn collect_paths(node: &OrderedJsonNode, path: &str, out: &mut Vec<(String, Vec<String>)>) {
    match node {
        OrderedJsonNode::Object(entries) => {
            let keys: Vec<String> = entries.iter().map(|(k, _)| k.clone()).collect();
            out.push((path.to_owned(), keys));
            for (k, v) in entries {
                let child_path = format!("{path}.{k}");
                collect_paths(v, &child_path, out);
            }
        }
        OrderedJsonNode::Array(items) => {
            for (idx, item) in items.iter().enumerate() {
                let child_path = format!("{path}[{idx}]");
                collect_paths(item, &child_path, out);
            }
        }
        OrderedJsonNode::String
        | OrderedJsonNode::Number
        | OrderedJsonNode::Bool
        | OrderedJsonNode::Null => {}
    }
}

fn node_kind_name(node: &OrderedJsonNode) -> &'static str {
    match node {
        OrderedJsonNode::Object(_) => "object",
        OrderedJsonNode::Array(_) => "array",
        OrderedJsonNode::String => "string",
        OrderedJsonNode::Number => "number",
        OrderedJsonNode::Bool => "bool",
        OrderedJsonNode::Null => "null",
    }
}

fn diff_ordered_nodes(
    actual: &OrderedJsonNode,
    expected: &OrderedJsonNode,
    path: &str,
    diffs: &mut Vec<String>,
) {
    match (actual, expected) {
        (OrderedJsonNode::Object(a_entries), OrderedJsonNode::Object(e_entries)) => {
            let a_keys: Vec<&str> = a_entries.iter().map(|(k, _)| k.as_str()).collect();
            let e_keys: Vec<&str> = e_entries.iter().map(|(k, _)| k.as_str()).collect();
            if a_keys != e_keys {
                diffs.push(format!(
                    "  {path} 键序/键集合不一致:\n    actual  : {a_keys:?}\n    expected: {e_keys:?}"
                ));
                return;
            }
            for ((k, av), (_, ev)) in a_entries.iter().zip(e_entries.iter()) {
                let child_path = format!("{path}.{k}");
                diff_ordered_nodes(av, ev, &child_path, diffs);
            }
        }
        (OrderedJsonNode::Array(a_items), OrderedJsonNode::Array(e_items)) => {
            if a_items.len() != e_items.len() {
                diffs.push(format!(
                    "  {path} 数组长度不一致: actual={}, expected={}",
                    a_items.len(),
                    e_items.len()
                ));
            }
            for (idx, (av, ev)) in a_items.iter().zip(e_items.iter()).enumerate() {
                let child_path = format!("{path}[{idx}]");
                diff_ordered_nodes(av, ev, &child_path, diffs);
            }
        }
        (a, e) if a == e => {}
        (a, e) => {
            diffs.push(format!(
                "  {path} 节点类型不一致: actual={}, expected={}",
                node_kind_name(a),
                node_kind_name(e)
            ));
        }
    }
}

/// 硬断言两份原始 JSON 字节流在**每一层路径**上的对象键序、数组长度与节点类型骨架完全一致
/// （任意键序颠倒、缺键/多键、数组长度变化或类型混淆如 string vs array/null 即 panic）。
pub fn assert_ordered_json_key_tree_eq(actual_raw: &str, expected_raw: &str, context: &str) {
    let actual = parse_ordered_json_keys(actual_raw)
        .unwrap_or_else(|e| panic!("[{context}] actual JSON 解析失败: {e}\nraw={actual_raw}"));
    let expected = parse_ordered_json_keys(expected_raw)
        .unwrap_or_else(|e| panic!("[{context}] expected JSON 解析失败: {e}"));
    if actual != expected {
        let mut diffs = Vec::new();
        diff_ordered_nodes(&actual, &expected, "$", &mut diffs);
        panic!(
            "[{context}] JSON 递归键序/类型骨架与黄金基线不一致:\n{}",
            diffs.join("\n")
        );
    }
}

/// 解析后的原始 HTTP/1.1 请求报文三元组：`(request_line, 保序混合大小写 headers, body_bytes)`。
pub type ParsedHttp1Request<'a> = (String, Vec<(String, String)>, &'a [u8]);

/// 解析原始 HTTP/1.1 请求报文 `Vec<u8>`，返回 `(request_line, 保序混合大小写 headers, body_bytes)`。
pub fn parse_raw_http1_request_head(raw: &[u8]) -> Result<ParsedHttp1Request<'_>, String> {
    let sep = raw
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .ok_or_else(|| "HTTP/1.1 报文缺少 \\r\\n\\r\\n 头部终止符".to_owned())?;
    let head = std::str::from_utf8(&raw[..sep])
        .map_err(|e| format!("HTTP/1.1 请求头非 UTF-8: {e}"))?;
    let mut lines = head.split("\r\n");
    let req_line = lines
        .next()
        .ok_or_else(|| "HTTP/1.1 报文缺少请求行".to_owned())?
        .to_owned();
    let mut headers = Vec::new();
    for line in lines {
        let (name, val) = line
            .split_once(": ")
            .ok_or_else(|| format!("HTTP/1.1 请求头格式非法: {line:?}"))?;
        headers.push((name.to_owned(), val.to_owned()));
    }
    Ok((req_line, headers, &raw[sep + 4..]))
}

/// 硬断言原始 HTTP/1.1 报文的请求行、混合大小写头名精确顺序与零 Cookie 约束。
pub fn assert_http1_wire_headers_exact<'a>(
    raw: &'a [u8],
    expected_req_line: &str,
    expected_header_names: &[&str],
    context: &str,
) -> (Vec<(String, String)>, &'a [u8]) {
    let (req_line, headers, body) = parse_raw_http1_request_head(raw)
        .unwrap_or_else(|e| panic!("[{context}] 解析原始 HTTP/1.1 报文失败: {e}"));
    assert_eq!(
        req_line, expected_req_line,
        "[{context}] HTTP/1.1 请求行不一致"
    );
    let actual_names: Vec<&str> = headers.iter().map(|(k, _)| k.as_str()).collect();
    assert_eq!(
        actual_names, expected_header_names,
        "[{context}] HTTP/1.1 请求头顺序或大小写与黄金基线不一致"
    );
    assert!(
        !headers.iter().any(|(k, _)| k.eq_ignore_ascii_case("cookie")),
        "[{context}] 严禁发出 Cookie 头"
    );
    (headers, body)
}

struct JsonKeyParser<'a> {
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> JsonKeyParser<'a> {
    fn skip_ws(&mut self) {
        while let Some(&b) = self.bytes.get(self.pos) {
            if matches!(b, b' ' | b'\t' | b'\r' | b'\n') {
                self.pos += 1;
            } else {
                break;
            }
        }
    }

    fn peek(&self) -> Option<u8> {
        self.bytes.get(self.pos).copied()
    }

    fn parse_value(&mut self, depth: usize) -> Result<OrderedJsonNode, String> {
        if depth > MAX_JSON_DEPTH {
            return Err(format!("JSON 嵌套深度超过上限 ({MAX_JSON_DEPTH})"));
        }
        self.skip_ws();
        match self.peek() {
            Some(b'{') => self.parse_object(depth + 1),
            Some(b'[') => self.parse_array(depth + 1),
            Some(b'"') => {
                let _ = self.parse_string()?;
                Ok(OrderedJsonNode::String)
            }
            Some(b't') => {
                self.expect_literal(b"true")?;
                Ok(OrderedJsonNode::Bool)
            }
            Some(b'f') => {
                self.expect_literal(b"false")?;
                Ok(OrderedJsonNode::Bool)
            }
            Some(b'n') => {
                self.expect_literal(b"null")?;
                Ok(OrderedJsonNode::Null)
            }
            Some(b'-' | b'0'..=b'9') => {
                self.skip_number()?;
                Ok(OrderedJsonNode::Number)
            }
            Some(other) => Err(format!(
                "JSON 非法字符 0x{other:02x} (offset={})",
                self.pos
            )),
            None => Err("JSON 意外结束".to_owned()),
        }
    }

    fn parse_object(&mut self, next_depth: usize) -> Result<OrderedJsonNode, String> {
        if next_depth > MAX_JSON_DEPTH {
            return Err(format!("JSON 嵌套深度超过上限 ({MAX_JSON_DEPTH})"));
        }
        self.pos += 1; // '{'
        self.skip_ws();
        let mut entries: Vec<(String, OrderedJsonNode)> = Vec::new();
        let mut seen: HashSet<String> = HashSet::new();
        if self.peek() == Some(b'}') {
            self.pos += 1;
            return Ok(OrderedJsonNode::Object(entries));
        }
        loop {
            self.skip_ws();
            if self.peek() != Some(b'"') {
                return Err(format!("JSON 对象期望字符串键 (offset={})", self.pos));
            }
            let key = self.parse_string()?;
            if !seen.insert(key.clone()) {
                return Err(format!("JSON 对象存在重复键 {key:?}"));
            }
            self.skip_ws();
            if self.peek() != Some(b':') {
                return Err(format!("JSON 对象缺少 ':' (offset={})", self.pos));
            }
            self.pos += 1;
            let val = self.parse_value(next_depth)?;
            entries.push((key, val));
            self.skip_ws();
            match self.peek() {
                Some(b',') => self.pos += 1,
                Some(b'}') => {
                    self.pos += 1;
                    return Ok(OrderedJsonNode::Object(entries));
                }
                _ => return Err(format!("JSON 对象期望 ',' 或 '}}' (offset={})", self.pos)),
            }
        }
    }

    fn parse_array(&mut self, next_depth: usize) -> Result<OrderedJsonNode, String> {
        if next_depth > MAX_JSON_DEPTH {
            return Err(format!("JSON 嵌套深度超过上限 ({MAX_JSON_DEPTH})"));
        }
        self.pos += 1; // '['
        self.skip_ws();
        let mut items = Vec::new();
        if self.peek() == Some(b']') {
            self.pos += 1;
            return Ok(OrderedJsonNode::Array(items));
        }
        loop {
            let item = self.parse_value(next_depth)?;
            items.push(item);
            self.skip_ws();
            match self.peek() {
                Some(b',') => self.pos += 1,
                Some(b']') => {
                    self.pos += 1;
                    return Ok(OrderedJsonNode::Array(items));
                }
                _ => return Err(format!("JSON 数组期望 ',' 或 ']' (offset={})", self.pos)),
            }
        }
    }

    fn parse_string(&mut self) -> Result<String, String> {
        let start = self.pos;
        self.pos += 1; // opening '"'
        while let Some(&b) = self.bytes.get(self.pos) {
            match b {
                b'"' => {
                    let end = self.pos + 1;
                    self.pos = end;
                    let slice = std::str::from_utf8(&self.bytes[start..end])
                        .map_err(|e| format!("JSON 字符串 UTF-8 非法: {e}"))?;
                    return serde_json::from_str::<String>(slice)
                        .map_err(|e| format!("JSON 字符串转义非法: {e}"));
                }
                b'\\' => {
                    self.pos += 2;
                    if self.pos > self.bytes.len() {
                        return Err("JSON 字符串转义截断".to_owned());
                    }
                }
                0x00..=0x1f => {
                    return Err(format!("JSON 字符串含未转义控制字符 (offset={})", self.pos));
                }
                _ => self.pos += 1,
            }
        }
        Err("JSON 字符串未闭合".to_owned())
    }

    fn expect_literal(&mut self, lit: &[u8]) -> Result<(), String> {
        if self.bytes.get(self.pos..self.pos + lit.len()) == Some(lit) {
            self.pos += lit.len();
            Ok(())
        } else {
            Err(format!(
                "JSON 期望字面量 {:?} (offset={})",
                String::from_utf8_lossy(lit),
                self.pos
            ))
        }
    }

    fn skip_number(&mut self) -> Result<(), String> {
        let start = self.pos;
        if self.peek() == Some(b'-') {
            self.pos += 1;
        }
        match self.peek() {
            Some(b'0') => self.pos += 1,
            Some(b'1'..=b'9') => {
                while matches!(self.peek(), Some(b'0'..=b'9')) {
                    self.pos += 1;
                }
            }
            _ => return Err(format!("JSON 数字格式非法 (offset={start})")),
        }
        if self.peek() == Some(b'.') {
            self.pos += 1;
            if !matches!(self.peek(), Some(b'0'..=b'9')) {
                return Err(format!("JSON 小数部分缺失 (offset={})", self.pos));
            }
            while matches!(self.peek(), Some(b'0'..=b'9')) {
                self.pos += 1;
            }
        }
        if matches!(self.peek(), Some(b'e' | b'E')) {
            self.pos += 1;
            if matches!(self.peek(), Some(b'+' | b'-')) {
                self.pos += 1;
            }
            if !matches!(self.peek(), Some(b'0'..=b'9')) {
                return Err(format!("JSON 指数部分缺失 (offset={})", self.pos));
            }
            while matches!(self.peek(), Some(b'0'..=b'9')) {
                self.pos += 1;
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ordered_key_paths_preserves_exact_order_and_handles_escapes() {
        let raw = r#"{"z":"a\"b\\c","a":[{"d":1,"b":{"y":true,"x":null}}],"m":1.5e-2}"#;
        let paths = ordered_key_paths(raw).unwrap();
        assert_eq!(
            paths,
            vec![
                ("$".into(), vec!["z".into(), "a".into(), "m".into()]),
                ("$.a[0]".into(), vec!["d".into(), "b".into()]),
                ("$.a[0].b".into(), vec!["y".into(), "x".into()]),
            ]
        );
    }

    #[test]
    #[should_panic(expected = "JSON 递归键序/类型骨架与黄金基线不一致")]
    fn assert_ordered_json_key_tree_eq_detects_swapped_nested_keys() {
        let actual = r#"{"a":1,"nested":{"second":2,"first":1}}"#;
        let expected = r#"{"a":1,"nested":{"first":1,"second":2}}"#;
        assert_ordered_json_key_tree_eq(actual, expected, "swap_test");
    }

    #[test]
    #[should_panic(expected = "节点类型不一致")]
    fn assert_ordered_json_key_tree_eq_detects_scalar_vs_empty_array_and_null() {
        let actual = r#"{"model":"x","content":[],"store":null}"#;
        let expected = r#"{"model":"x","content":"You are Kilo.","store":false}"#;
        assert_ordered_json_key_tree_eq(actual, expected, "shape_test");
    }

    #[test]
    #[should_panic(expected = "数组长度不一致")]
    fn assert_ordered_json_key_tree_eq_detects_array_length_mismatch() {
        let actual = r#"{"include":[]}"#;
        let expected = r#"{"include":["reasoning.encrypted_content"]}"#;
        assert_ordered_json_key_tree_eq(actual, expected, "array_len_test");
    }

    #[test]
    fn excessive_nesting_returns_err_instead_of_stack_overflow() {
        let deep = format!("{}{}", "[".repeat(300), "]".repeat(300));
        let err = parse_ordered_json_keys(&deep).unwrap_err();
        assert!(err.contains("嵌套深度超过上限"));
    }

    #[test]
    fn duplicate_keys_are_rejected() {
        let err = parse_ordered_json_keys(r#"{"a":1,"a":2}"#).unwrap_err();
        assert!(err.contains("重复键"));
    }

    #[test]
    fn http1_wire_parser_checks_exact_mixed_case_order() {
        let raw = b"POST /api/v1/responses HTTP/1.1\r\nAuthorization: Bearer tok\r\nX-KILOCODE-FEATURE: cli\r\nhttp-referer: https://kilocode.ai\r\n\r\n{}";
        let (hdrs, body) = assert_http1_wire_headers_exact(
            raw,
            "POST /api/v1/responses HTTP/1.1",
            &["Authorization", "X-KILOCODE-FEATURE", "http-referer"],
            "http1_exact",
        );
        assert_eq!(hdrs[1].1, "cli");
        assert_eq!(body, b"{}");
    }
}
