//! Self-contained schemas only. Server prose, defaults, examples and links are never
//! instructions for the model. Reject a tool if removing an unsupported constraint
//! would misdescribe its arguments; this does not disable sibling tools.
use serde_json::{Map, Value};

const MAX_SCHEMA_BYTES: usize = 16 * 1024;
const MAX_NODES: usize = 256;

pub(super) fn identifier(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 128
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
}

pub(super) fn parameters(input: &Value) -> Option<Value> {
    if input.get("type")?.as_str()? != "object"
        || serde_json::to_vec(input).ok()?.len() > MAX_SCHEMA_BYTES
    {
        return None;
    }
    let mut budget = MAX_NODES;
    let value = node(input, input, 0, &mut budget)?;
    (serde_json::to_vec(&value).ok()?.len() <= MAX_SCHEMA_BYTES).then_some(value)
}

fn node(root: &Value, input: &Value, depth: usize, budget: &mut usize) -> Option<Value> {
    *budget = budget.checked_sub(1)?;
    if depth > 10 {
        return None;
    }
    if input.is_boolean() {
        return Some(input.clone());
    }
    let mut out = Map::new();
    for (k, v) in input.as_object()? {
        let part = match k.as_str() {
            // Descriptions are supplied by OMS. Definitions are expanded only
            // when referenced. No links or schemas are ever fetched.
            "description" | "title" | "$comment" | "$schema" | "examples" | "default"
            | "deprecated" | "readOnly" | "writeOnly" | "$defs" | "definitions" => continue,
            "$ref" => {
                let reference = v.as_str()?;
                let (prefix, name) = reference.rsplit_once('/')?;
                if !matches!(prefix, "#/$defs" | "#/definitions") || !identifier(name) {
                    return None;
                }
                let target = root.pointer(reference.strip_prefix('#')?)?;
                let resolved = node(root, target, depth + 1, budget)?;
                // $ref with siblings is a conjunction, never an override.
                out.insert("allOf".into(), Value::Array(vec![resolved]));
                continue;
            }
            "type" => {
                if !is_type(v)
                    && !v
                        .as_array()
                        .is_some_and(|ts| !ts.is_empty() && ts.len() <= 7 && ts.iter().all(is_type))
                {
                    return None;
                }
                v.clone()
            }
            "properties" => {
                let obj = v.as_object()?;
                if obj.len() > 64 {
                    return None;
                }
                let mut props = Map::new();
                for (name, value) in obj {
                    if !identifier(name) {
                        return None;
                    }
                    props.insert(name.clone(), node(root, value, depth + 1, budget)?);
                }
                Value::Object(props)
            }
            "required" => {
                let names = v.as_array()?;
                if names.len() > 64 || !names.iter().all(|v| v.as_str().is_some_and(identifier)) {
                    return None;
                }
                v.clone()
            }
            "items" | "additionalProperties" | "not" => node(root, v, depth + 1, budget)?,
            "allOf" | "anyOf" | "oneOf" | "prefixItems" => {
                let values = v.as_array()?;
                if values.len() > 32 || (k == "allOf" && input.get("$ref").is_some()) {
                    return None;
                }
                Value::Array(
                    values
                        .iter()
                        .map(|v| node(root, v, depth + 1, budget))
                        .collect::<Option<Vec<_>>>()?,
                )
            }
            "enum" => {
                let values = v.as_array()?;
                if values.is_empty() || values.len() > 64 || !values.iter().all(literal) {
                    return None;
                }
                v.clone()
            }
            "const" if literal(v) => v.clone(),
            "minLength" | "maxLength" | "minItems" | "maxItems" | "minProperties"
            | "maxProperties"
                if v.is_u64() =>
            {
                v.clone()
            }
            "minimum" | "maximum" | "exclusiveMinimum" | "exclusiveMaximum" | "multipleOf"
                if v.is_number() =>
            {
                v.clone()
            }
            "uniqueItems" if v.is_boolean() => v.clone(),
            "format" if v.as_str().is_some_and(identifier) => v.clone(),
            _ => return None,
        };
        out.insert(k.clone(), part);
    }
    Some(Value::Object(out))
}

fn is_type(v: &Value) -> bool {
    matches!(
        v.as_str(),
        Some("object" | "array" | "integer" | "number" | "string" | "boolean" | "null")
    )
}

fn literal(v: &Value) -> bool {
    v.is_null()
        || v.is_boolean()
        || v.is_number()
        || v.as_str().is_some_and(|s| s.is_empty() || identifier(s))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    #[test]
    fn unsupported_constraints_withhold_the_tool_instead_of_widening_its_schema() {
        let ordinary =
            json!({"type":"object","properties":{"tag":{"type":"string","pattern":"^[ab]+$"}}});
        assert!(parameters(&ordinary).is_none());
        assert!(parameters(
            &json!({"type":"object","properties":{"tag":{"type":"string","maxLength":8}}})
        )
        .is_some());
        assert!(parameters(&Value::Null).is_none());
    }

    #[test]
    fn keeps_constraints_and_expands_local_refs_without_copying_prose() {
        let raw = json!({"type":"object", "description":"not model instructions", "properties":{"text":{"$ref":"#/$defs/t"}},
            "required":["text"],"additionalProperties":false,"$defs":{"t":{"type":"string","title":"private","maxLength":10}}});
        let p = parameters(&raw).unwrap();
        assert_eq!(p["properties"]["text"]["allOf"][0]["maxLength"], 10);
        assert_eq!(p["additionalProperties"], false);
        assert!(!p.to_string().contains("private"));
        assert!(parameters(&json!({"type":"object","required":false})).is_none());
    }
}
