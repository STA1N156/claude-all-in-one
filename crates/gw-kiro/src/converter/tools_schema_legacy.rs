//! 上游明确拒绝 root 联合类型时使用的旧兜底；普通 schema 不得进入这里。

use serde_json::{Map, Value};

pub(super) fn strip_union_keywords(schema: &Value) -> Value {
    strip(schema)
}

pub(super) fn normalize_json_schema(schema: Value) -> Value {
    normalize(schema)
}

pub(super) fn root_union_fallback(schema: &Value) -> Value {
    let Value::Object(root) = schema else {
        return schema.clone();
    };
    if !["anyOf", "oneOf", "allOf"]
        .iter()
        .any(|key| root.contains_key(*key))
    {
        return schema.clone();
    }
    normalize(strip(schema))
}

fn local_ref<'a>(reference: &str, root: &'a Value) -> Option<&'a Value> {
    let path = reference.strip_prefix("#/")?;
    let mut current = root;
    for segment in path.split('/') {
        current = current.get(segment)?;
    }
    Some(current)
}

fn strip(schema: &Value) -> Value {
    fn inner(node: &Value, root: &Value, depth: usize) -> Value {
        let Value::Object(object) = node else {
            return node.clone();
        };
        if depth > 16 {
            return loose_object();
        }
        if let Some(reference) = object.get("$ref").and_then(Value::as_str) {
            let target = local_ref(reference, root)
                .cloned()
                .unwrap_or_else(loose_object);
            return inner(&target, root, depth + 1);
        }
        for key in ["anyOf", "oneOf"] {
            if let Some(Value::Array(variants)) = object.get(key) {
                let mut cleaned = variants
                    .iter()
                    .find(|variant| variant.is_object())
                    .map(|first| inner(first, root, depth + 1))
                    .unwrap_or_else(loose_object);
                if let Value::Object(map) = &mut cleaned {
                    copy_annotations(object, map);
                }
                return cleaned;
            }
        }
        if let Some(Value::Array(variants)) = object.get("allOf") {
            let mut merged = Map::new();
            for variant in variants {
                let Value::Object(map) = inner(variant, root, depth + 1) else {
                    continue;
                };
                for (key, value) in map {
                    match key.as_str() {
                        "properties" => {
                            let entry = merged
                                .entry(key)
                                .or_insert_with(|| Value::Object(Map::new()));
                            if let (Value::Object(dst), Value::Object(src)) = (&mut *entry, &value)
                            {
                                for (name, schema) in src {
                                    dst.insert(name.clone(), schema.clone());
                                }
                            }
                        }
                        "required" => {
                            let entry = merged
                                .entry(key)
                                .or_insert_with(|| Value::Array(Vec::new()));
                            if let (Value::Array(dst), Value::Array(src)) = (&mut *entry, &value) {
                                for item in src {
                                    if !dst.contains(item) {
                                        dst.push(item.clone());
                                    }
                                }
                            }
                        }
                        _ => {
                            merged.insert(key, value);
                        }
                    }
                }
            }
            copy_annotations(object, &mut merged);
            return Value::Object(merged);
        }
        let mut out = Map::new();
        for (key, value) in object {
            if matches!(key.as_str(), "$defs" | "definitions") {
                continue;
            }
            out.insert(key.clone(), inner(value, root, depth + 1));
        }
        Value::Object(out)
    }
    inner(schema, schema, 0)
}

fn copy_annotations(source: &Map<String, Value>, target: &mut Map<String, Value>) {
    for key in ["description", "title", "default"] {
        if !target.contains_key(key) {
            if let Some(value) = source.get(key) {
                target.insert(key.to_string(), value.clone());
            }
        }
    }
}

fn loose_object() -> Value {
    serde_json::json!({
        "type": "object",
        "properties": {},
        "required": [],
        "additionalProperties": true
    })
}

fn normalize(schema: Value) -> Value {
    let Value::Object(mut object) = schema else {
        return loose_object();
    };
    if object
        .get("type")
        .and_then(Value::as_str)
        .is_none_or(|s| s.is_empty())
    {
        object.insert("type".into(), Value::String("object".into()));
    }
    if !matches!(object.get("properties"), Some(Value::Object(_))) {
        object.insert("properties".into(), Value::Object(Map::new()));
    }
    let required = match object.remove("required") {
        Some(Value::Array(items)) => Value::Array(
            items
                .into_iter()
                .filter_map(|item| item.as_str().map(|s| Value::String(s.to_string())))
                .collect(),
        ),
        _ => Value::Array(Vec::new()),
    };
    object.insert("required".into(), required);
    if !matches!(
        object.get("additionalProperties"),
        Some(Value::Bool(_) | Value::Object(_))
    ) {
        object.insert("additionalProperties".into(), Value::Bool(true));
    }
    Value::Object(object)
}
