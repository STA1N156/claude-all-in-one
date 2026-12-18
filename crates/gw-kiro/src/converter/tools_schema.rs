//! 1.6.42 工具 JSON Schema 的有限规范化（report13 §7.6）。

use serde_json::{Map, Value};

use super::tools_schema_legacy::root_union_fallback;

#[derive(Default, Debug, PartialEq, Eq)]
struct Stats {
    collapse_skips: usize,
    unresolved_refs: usize,
}

pub(super) fn clean_tool_schema(schema: &Value) -> Value {
    let (cleaned, stats) = clean_with_stats(schema);
    if stats.collapse_skips > 0 || stats.unresolved_refs > 0 {
        tracing::debug!(
            collapse_skips = stats.collapse_skips,
            unresolved_refs = stats.unresolved_refs,
            "工具 schema 有限规范化观察"
        );
    }
    cleaned
}

fn clean_with_stats(schema: &Value) -> (Value, Stats) {
    if !schema.is_object() || schema.as_object().is_some_and(Map::is_empty) {
        return (empty_object_schema(), Stats::default());
    }
    let had_ref = contains_ref(schema);
    let mut stats = Stats::default();
    let mut cleaned = clean_node(schema, schema, &[], 0, &mut stats);
    normalize_root(&mut cleaned, had_ref);
    let cleaned = root_union_fallback(&cleaned);
    (cleaned, stats)
}

fn empty_object_schema() -> Value {
    serde_json::json!({"type":"object","properties":{}})
}

fn contains_ref(value: &Value) -> bool {
    match value {
        Value::Object(map) => map
            .iter()
            .any(|(key, child)| key == "$ref" || contains_ref(child)),
        Value::Array(items) => items.iter().any(contains_ref),
        _ => false,
    }
}

fn normalize_root(schema: &mut Value, had_ref: bool) {
    let Value::Object(root) = schema else {
        *schema = empty_object_schema();
        return;
    };
    if root.get("type").is_none_or(js_falsy) {
        root.insert("type".into(), Value::String("object".into()));
    }
    if !matches!(root.get("required"), Some(Value::Array(_))) {
        root.remove("required");
    }
    for key in ["title", "default", "examples", "$id", "$schema"] {
        root.remove(key);
    }
    if !had_ref {
        root.remove("$defs");
        root.remove("definitions");
    }
}

fn js_falsy(value: &Value) -> bool {
    match value {
        Value::Null => true,
        Value::Bool(value) => !value,
        Value::Number(value) => value.as_f64() == Some(0.0),
        Value::String(value) => value.is_empty(),
        Value::Array(_) | Value::Object(_) => false,
    }
}

fn clean_node(
    node: &Value,
    root: &Value,
    path: &[String],
    depth: usize,
    stats: &mut Stats,
) -> Value {
    let Value::Object(object) = node else {
        return node.clone();
    };
    if depth > 64 {
        tracing::warn!("工具 schema 递归超过 64 层，保留该子树原值");
        return node.clone();
    }
    if pure_any_of_wrapper(object) {
        match fold_unique_array(object, root, path, stats) {
            Some(folded) => return clean_node(&folded, root, path, depth + 1, stats),
            None => stats.collapse_skips += 1,
        }
    }
    let mut out = Map::new();
    for (key, value) in object {
        let cleaned = match key.as_str() {
            "properties" | "$defs" | "definitions" => {
                clean_named_children(value, root, path, key, depth, stats)
            }
            "items" | "additionalProperties" => {
                let child_path = append(path, key);
                clean_node(value, root, &child_path, depth + 1, stats)
            }
            "anyOf" => match value {
                Value::Array(variants) => Value::Array(
                    variants
                        .iter()
                        .enumerate()
                        .map(|(index, variant)| {
                            let mut child_path = append(path, key);
                            child_path.push(index.to_string());
                            clean_node(variant, root, &child_path, depth + 1, stats)
                        })
                        .collect(),
                ),
                _ => value.clone(),
            },
            _ => value.clone(),
        };
        out.insert(key.clone(), cleaned);
    }
    Value::Object(out)
}

fn clean_named_children(
    value: &Value,
    root: &Value,
    path: &[String],
    key: &str,
    depth: usize,
    stats: &mut Stats,
) -> Value {
    let Value::Object(children) = value else {
        return value.clone();
    };
    let mut out = Map::new();
    for (name, child) in children {
        let mut child_path = append(path, key);
        child_path.push(name.clone());
        out.insert(
            name.clone(),
            clean_node(child, root, &child_path, depth + 1, stats),
        );
    }
    Value::Object(out)
}

fn append(path: &[String], segment: &str) -> Vec<String> {
    let mut out = path.to_vec();
    out.push(segment.to_string());
    out
}

fn pure_any_of_wrapper(object: &Map<String, Value>) -> bool {
    object.contains_key("anyOf")
        && object
            .keys()
            .all(|key| matches!(key.as_str(), "anyOf" | "description" | "title"))
}

fn fold_unique_array(
    wrapper: &Map<String, Value>,
    root: &Value,
    destination: &[String],
    stats: &mut Stats,
) -> Option<Value> {
    let mut branches = Vec::new();
    flatten_branches(
        wrapper.get("anyOf")?,
        &append(destination, "anyOf"),
        &mut branches,
    )?;
    let mut array = None;
    let mut nullable = false;
    for (branch, branch_path) in branches {
        if let Some(candidate) = array_branch(&branch, &branch_path, root) {
            if array.is_some() {
                return None;
            }
            array = Some(candidate);
        } else if optional_marker(&branch) {
            nullable = true;
        } else {
            return None;
        }
    }
    let (mut folded, source) = array?;
    rewrite_references(&mut folded, root, &source, destination, stats);
    let folded_object = folded.as_object_mut()?;
    if nullable {
        make_nullable(folded_object);
    }
    for key in ["description", "title"] {
        if !folded_object.contains_key(key) {
            if let Some(value) = wrapper.get(key) {
                folded_object.insert(key.to_string(), value.clone());
            }
        }
    }
    Some(folded)
}

fn flatten_branches(
    value: &Value,
    path: &[String],
    out: &mut Vec<(Value, Vec<String>)>,
) -> Option<()> {
    let Value::Array(variants) = value else {
        return None;
    };
    for (index, variant) in variants.iter().enumerate() {
        let mut variant_path = path.to_vec();
        variant_path.push(index.to_string());
        if let Value::Object(object) = variant {
            if pure_any_of_wrapper(object) {
                flatten_branches(object.get("anyOf")?, &variant_path, out)?;
                continue;
            }
        }
        out.push((variant.clone(), variant_path));
    }
    Some(())
}

fn array_branch(
    branch: &Value,
    branch_path: &[String],
    root: &Value,
) -> Option<(Value, Vec<String>)> {
    let Value::Object(object) = branch else {
        return None;
    };
    let (resolved, source) = if let Some(reference) = object.get("$ref").and_then(Value::as_str) {
        if object.len() != 1 {
            return None;
        }
        let source = local_segments(reference)?;
        (resolve_pointer(root, &source)?.clone(), source)
    } else {
        (branch.clone(), branch_path.to_vec())
    };
    let type_value = resolved.get("type")?;
    let is_array = type_value.as_str() == Some("array")
        || type_value
            .as_array()
            .is_some_and(|types| types.iter().any(|kind| kind.as_str() == Some("array")));
    is_array.then_some((resolved, source))
}

fn optional_marker(branch: &Value) -> bool {
    let Value::Object(object) = branch else {
        return false;
    };
    object.get("type").and_then(Value::as_str) == Some("null")
        || (object.len() == 1
            && object
                .get("not")
                .and_then(Value::as_object)
                .is_some_and(Map::is_empty))
}

fn make_nullable(object: &mut Map<String, Value>) {
    match object.get_mut("type") {
        Some(Value::String(kind)) if kind == "array" => {
            object.insert(
                "type".into(),
                Value::Array(vec![
                    Value::String("array".into()),
                    Value::String("null".into()),
                ]),
            );
        }
        Some(Value::Array(types)) => {
            let mut deduplicated = Vec::with_capacity(types.len() + 1);
            for kind in types.drain(..) {
                if !deduplicated.contains(&kind) {
                    deduplicated.push(kind);
                }
            }
            if !deduplicated
                .iter()
                .any(|kind| kind.as_str() == Some("null"))
            {
                deduplicated.push(Value::String("null".into()));
            }
            *types = deduplicated;
        }
        _ => {}
    }
}

fn rewrite_references(
    node: &mut Value,
    root: &Value,
    source: &[String],
    destination: &[String],
    stats: &mut Stats,
) {
    match node {
        Value::Object(object) => {
            if let Some(reference) = object.get("$ref").and_then(Value::as_str) {
                match local_segments(reference) {
                    Some(segments) if segments.starts_with(source) => {
                        let mut relocated = destination.to_vec();
                        relocated.extend_from_slice(&segments[source.len()..]);
                        object.insert("$ref".into(), Value::String(pointer_string(&relocated)));
                    }
                    Some(segments) => {
                        if resolve_pointer(root, &segments).is_none() {
                            stats.unresolved_refs += 1;
                        }
                    }
                    None => stats.unresolved_refs += 1,
                }
            }
            for child in object.values_mut() {
                rewrite_references(child, root, source, destination, stats);
            }
        }
        Value::Array(items) => {
            for child in items {
                rewrite_references(child, root, source, destination, stats);
            }
        }
        _ => {}
    }
}

fn local_segments(reference: &str) -> Option<Vec<String>> {
    if reference == "#" {
        return Some(Vec::new());
    }
    let path = reference.strip_prefix("#/")?;
    path.split('/').map(decode_segment).collect()
}

fn decode_segment(segment: &str) -> Option<String> {
    let bytes = segment.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' {
            let high = *bytes.get(index + 1)?;
            let low = *bytes.get(index + 2)?;
            decoded.push(hex(high)? * 16 + hex(low)?);
            index += 3;
        } else {
            decoded.push(bytes[index]);
            index += 1;
        }
    }
    let decoded = String::from_utf8(decoded).ok()?;
    Some(decoded.replace("~1", "/").replace("~0", "~"))
}

fn hex(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

fn pointer_string(segments: &[String]) -> String {
    if segments.is_empty() {
        return "#".into();
    }
    let encoded: Vec<String> = segments
        .iter()
        .map(|segment| encode_segment(segment))
        .collect();
    format!("#/{}", encoded.join("/"))
}

fn encode_segment(segment: &str) -> String {
    let escaped = segment.replace('~', "~0").replace('/', "~1");
    let mut out = String::new();
    for byte in escaped.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~') {
            out.push(char::from(byte));
        } else {
            use std::fmt::Write;
            let _ = write!(out, "%{byte:02X}");
        }
    }
    out
}

fn resolve_pointer<'a>(root: &'a Value, segments: &[String]) -> Option<&'a Value> {
    let mut current = root;
    for segment in segments {
        current = match current {
            Value::Object(object) => object.get(segment)?,
            Value::Array(items) => items.get(segment.parse::<usize>().ok()?)?,
            _ => return None,
        };
    }
    Some(current)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn clean(schema: Value) -> Value {
        clean_with_stats(&schema).0
    }

    #[test]
    fn 规则1_空schema与root缺失falsy_type() {
        assert_eq!(clean(Value::Null), empty_object_schema());
        assert_eq!(clean(serde_json::json!({})), empty_object_schema());
        assert_eq!(
            clean(serde_json::json!({"type":"","properties":{"x":{"type":"string"}}})),
            serde_json::json!({"type":"object","properties":{"x":{"type":"string"}}})
        );
        assert_eq!(
            clean(serde_json::json!({"type":["string","null"]}))["type"],
            serde_json::json!(["string", "null"])
        );
    }

    #[test]
    fn 规则2_root_required与元数据及无引用defs() {
        let schema = serde_json::json!({
            "type":"object", "required":null, "title":"t", "default":1,
            "examples":[], "$id":"id", "$schema":"schema", "$defs":{"x":{"type":"string"}}
        });
        assert_eq!(clean(schema), serde_json::json!({"type":"object"}));
        let required = clean(serde_json::json!({"required":["x",1]}));
        assert_eq!(required["required"], serde_json::json!(["x", 1]));
    }

    #[test]
    fn 规则3_递归处理指定容器且保留其他union() {
        let schema = serde_json::json!({
            "type":"object",
            "properties":{
                "x":{"anyOf":[{"type":"array"},{"type":"null"}]},
                "union":{"oneOf":[{"type":"string"},{"type":"number"}],"allOf":[{"type":"object"}]}
            },
            "additionalProperties":{"anyOf":[{"type":"array"},{"type":"null"}]}
        });
        let out = clean(schema);
        assert_eq!(
            out["properties"]["x"]["type"],
            serde_json::json!(["array", "null"])
        );
        assert_eq!(
            out["additionalProperties"]["type"],
            serde_json::json!(["array", "null"])
        );
        assert!(out["properties"]["union"].get("oneOf").is_some());
        assert!(out["properties"]["union"].get("allOf").is_some());
    }

    #[test]
    fn 规则4_只有纯wrapper唯一array才折叠() {
        let direct = clean(serde_json::json!({
            "type":"object",
            "properties":{"x":{"description":"数组","anyOf":[
                {"anyOf":[{"type":"array","items":{"type":"string"}}]},
                {"type":"null"}, {"not":{}}
            ]}}
        }));
        assert_eq!(
            direct["properties"]["x"]["type"],
            serde_json::json!(["array", "null"])
        );
        assert_eq!(direct["properties"]["x"]["description"], "数组");
        assert!(direct["properties"]["x"].get("anyOf").is_none());

        let (multiple, stats) = clean_with_stats(&serde_json::json!({
            "type":"object", "properties":{"x":{"anyOf":[{"type":"array"},{"type":"array"}]}}
        }));
        assert!(multiple["properties"]["x"].get("anyOf").is_some());
        assert_eq!(stats.collapse_skips, 1);
        let with_extra = clean(serde_json::json!({
            "type":"object", "properties":{"x":{"default":[],"anyOf":[{"type":"array"}]}}
        }));
        assert!(with_extra["properties"]["x"].get("anyOf").is_some());
    }

    #[test]
    fn 规则5_nullable保留数组type形态并去重() {
        let out = clean(serde_json::json!({
            "type":"object", "properties":{
                "x":{"anyOf":[{"type":["array","null","array"]},{"not":{}}]},
                "y":{"anyOf":[{"type":"string"},{"type":"null"}]}
            }
        }));
        assert_eq!(
            out["properties"]["x"]["type"],
            serde_json::json!(["array", "null"])
        );
        assert!(
            out["properties"]["y"].get("anyOf").is_some(),
            "非 array union 不折叠"
        );
    }

    #[test]
    fn 规则6_引用最长前缀重定位及无法解析保留() {
        let schema = serde_json::json!({
            "type":"object",
            "$defs":{
                "a/b":{
                    "type":"array",
                    "items":{"$ref":"#/$defs/a~1b/items"},
                    "description":{"$ref":"https://example.invalid/schema"}
                },
                "c~d":{"type":"string"}
            },
            "properties":{
                "x/y":{"anyOf":[{"$ref":"#/$defs/a~1b"},{"type":"null"}]}
            }
        });
        let (out, stats) = clean_with_stats(&schema);
        let folded = &out["properties"]["x/y"];
        assert_eq!(folded["type"], serde_json::json!(["array", "null"]));
        assert_eq!(folded["items"]["$ref"], "#/properties/x~1y/items");
        assert_eq!(
            folded["description"]["$ref"],
            "https://example.invalid/schema"
        );
        assert_eq!(stats.unresolved_refs, 1);
        assert_eq!(out["$defs"]["c~d"]["type"], "string");
    }

    #[test]
    fn 静态_递归ref不展开不死循环且原样保留() {
        let schema = serde_json::json!({
            "$defs":{"node":{"type":"object","properties":{"child":{"$ref":"#/$defs/node"}}}},
            "$ref":"#/$defs/node"
        });
        let out = clean(schema.clone());
        assert_eq!(out["$ref"], "#/$defs/node");
        assert_eq!(
            out["$defs"]["node"]["properties"]["child"]["$ref"],
            "#/$defs/node"
        );
        assert_eq!(out["type"], "object");
    }

    #[test]
    fn 硬限制_仅root联合走旧首支与allOf兜底() {
        let any_of = clean(serde_json::json!({
            "$defs":{"ById":{"type":"object","properties":{"id":{"type":"string"}}}},
            "anyOf":[{"$ref":"#/$defs/ById"},{"type":"object","properties":{"name":{"type":"string"}}}]
        }));
        assert_eq!(any_of["properties"]["id"]["type"], "string");
        assert!(any_of.get("anyOf").is_none());
        let all_of = clean(serde_json::json!({
            "allOf":[
                {"type":"object","properties":{"a":{"type":"string"}},"required":["a"]},
                {"properties":{"b":{"type":"integer"}},"required":["b"]}
            ]
        }));
        assert_eq!(all_of["required"], serde_json::json!(["a", "b"]));
        assert_eq!(all_of["properties"]["b"]["type"], "integer");
    }
}
