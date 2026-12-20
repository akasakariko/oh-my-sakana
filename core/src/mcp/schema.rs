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
            | "deprecated" | "readOnly" | "writeOnly" => continue,
            "$defs" | "definitions" => {
                // Unused definitions are not exposed or followed. A definition
                // entry must still have the outer shape of a schema.
                if !v
                    .as_object()?
                    .values()
                    .all(|entry| entry.is_object() || entry.is_boolean())
                {
                    return None;
                }
                continue;
            }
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
                    && !v.as_array().is_some_and(|ts| {
                        !ts.is_empty()
                            && ts.len() <= 7
                            && ts.iter().all(is_type)
                            && unique_literals(ts)
                    })
                {
                    return None;
                }
                v.clone()
            }
            "properties" => properties(root, v, depth, budget)?,
            "required" => {
                let names = v.as_array()?;
                if names.len() > 64
                    || !names.iter().all(|v| v.as_str().is_some_and(identifier))
                    || !unique_literals(names)
                {
                    return None;
                }
                v.clone()
            }
            "items" | "additionalProperties" | "not" => node(root, v, depth + 1, budget)?,
            "allOf" | "anyOf" | "oneOf" | "prefixItems" => {
                let values = v.as_array()?;
                if values.is_empty()
                    || values.len() > 32
                    || (k == "allOf" && input.get("$ref").is_some())
                {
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
                // 2020-12 recommends nonempty, unique enum values. Require
                // both in this bounded scalar-only subset.
                if values.is_empty()
                    || values.len() > 64
                    || !values.iter().all(literal)
                    || !unique_literals(values)
                {
                    return None;
                }
                v.clone()
            }
            "const" if literal(v) => v.clone(),
            "minLength" | "maxLength" | "minItems" | "maxItems" | "minProperties"
            | "maxProperties" => Value::from(u64::try_from(integer_value(v)?).ok()?),
            "minimum" | "maximum" | "exclusiveMinimum" | "exclusiveMaximum" if v.is_number() => {
                v.clone()
            }
            "multipleOf" if v.as_f64().is_some_and(|n| n > 0.0) => v.clone(),
            "uniqueItems" if v.is_boolean() => v.clone(),
            "format" if v.as_str().is_some_and(identifier) => v.clone(),
            _ => return None,
        };
        out.insert(k.clone(), part);
    }
    Some(Value::Object(out))
}

fn properties(root: &Value, value: &Value, depth: usize, budget: &mut usize) -> Option<Value> {
    let object = value.as_object()?;
    if object.len() > 64 {
        return None;
    }
    let mut out = Map::new();
    for (name, schema) in object {
        if !identifier(name) {
            return None;
        }
        out.insert(name.clone(), node(root, schema, depth + 1, budget)?);
    }
    Some(Value::Object(out))
}

fn is_type(v: &Value) -> bool {
    matches!(
        v.as_str(),
        Some("object" | "array" | "integer" | "number" | "string" | "boolean" | "null")
    )
}

// JSON Schema compares numbers by value. Compare integral decimals with
// i64/u64 without rounding large integer literals through f64.
fn integer_value(v: &Value) -> Option<i128> {
    if let Some(integer) = v.as_i64() {
        return Some(i128::from(integer));
    }
    if let Some(integer) = v.as_u64() {
        return Some(i128::from(integer));
    }
    let n = v.as_f64()?;
    // An exactly represented power of two: casts only inside the range
    // that could equal an i64/u64 literal or serve as a u64 bound.
    const U64_LIMIT: f64 = (1u128 << 64) as f64;
    (n.abs() < U64_LIMIT && n.fract() == 0.0).then_some(n as i128)
}

fn unique_literals(values: &[Value]) -> bool {
    // Each caller caps its list at no more than 64 scalar values.
    values.iter().enumerate().all(|(i, value)| {
        values[..i].iter().all(|other| {
            value != other
                && !integer_value(value)
                    .zip(integer_value(other))
                    .is_some_and(|(a, b)| a == b)
        })
    })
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
    fn applicators_require_nonempty_lists_of_schemas() {
        for keyword in ["allOf", "anyOf", "oneOf", "prefixItems"] {
            let schema = |value| json!({"type":"object","properties":{"v":{(keyword):value}}});
            for value in [json!([]), json!(false), json!([{}, "string"])] {
                assert!(parameters(&schema(value)).is_none(), "{keyword}");
            }
            // Boolean and empty-object subschemas are valid. This is syntax
            // checking, not a restriction on which instances can pass.
            let positive = schema(json!([false, {}]));
            assert_eq!(parameters(&positive), Some(positive.clone()), "{keyword}");
        }
    }

    #[test]
    fn type_required_and_scalar_enum_have_distinct_entries() {
        for input in [
            json!({"type":"object","properties":{"v":{"type":[]}}}),
            json!({"type":"object","properties":{"v":{"type":["string","string"]}}}),
            json!({"type":"object","properties":{"v":{"type":["string",true]}}}),
            json!({"type":"object","required":["x","x"]}),
            json!({"type":"object","required":[1]}),
            json!({"type":"object","properties":{"v":{"enum":[]}}}),
            json!({"type":"object","properties":{"v":{"enum":["same","same"]}}}),
            json!({"type":"object","properties":{"v":{"enum":[1,1.0]}}}),
            json!({"type":"object","properties":{"v":{"enum":[null,null]}}}),
        ] {
            assert!(parameters(&input).is_none(), "{input}");
        }
        let good = json!({"type":"object","required":[],"properties":{
            "value":{"type":["number","null"],"enum":[null,1,2.5,-1]},
            "large":{"enum":[9007199254740992.0,9007199254740993u64]}
        }});
        assert_eq!(parameters(&good), Some(good.clone()));
    }

    #[test]
    fn numeric_constraints_check_shape_not_satisfiability() {
        let field = |value| json!({"type":"object","properties":{"n":value}});
        for value in [
            json!({"multipleOf":0}),
            json!({"multipleOf":-0.0}),
            json!({"multipleOf":-0.5}),
            json!({"multipleOf":"2"}),
            json!({"maximum":"2"}),
            json!({"exclusiveMinimum":true}),
            json!({"maxLength":-1}),
            json!({"minItems":0.5}),
            json!({"minProperties":false}),
        ] {
            assert!(parameters(&field(value.clone())).is_none(), "{value}");
        }
        let valid = field(json!({"type":"number","minimum":3,"maximum":0,"multipleOf":0.5}));
        assert_eq!(parameters(&valid), Some(valid.clone()));
        let length = parameters(&field(json!({"minLength":0.0,"maxLength":2.0}))).unwrap();
        assert_eq!(length["properties"]["n"]["minLength"], 0);
        assert_eq!(length["properties"]["n"]["maxLength"], 2);
    }

    #[test]
    fn malformed_supported_shapes_leave_a_healthy_sibling_usable() {
        let catalog = [
            (
                "broken-definition",
                json!({"type":"object","$defs":{"local":[]}}),
            ),
            ("broken-items", json!({"type":"object","items":[]})),
            (
                "broken-properties",
                json!({"type":"object","properties":{"tag":1}}),
            ),
            (
                "broken-additional",
                json!({"type":"object","additionalProperties":4}),
            ),
            ("broken-not", json!({"type":"object","not":null})),
            ("broken-const", json!({"type":"object","const":{"a":1}})),
            ("broken-format", json!({"type":"object","format":true})),
            (
                "broken-unique",
                json!({"type":"object","uniqueItems":"false"}),
            ),
            (
                "healthy",
                json!({"type":"object","properties":{"tags":{
                    "type":"array","prefixItems":[{"type":"string"}],
                    "items":false,"uniqueItems":true,"minItems":0
                }}}),
            ),
        ];
        let names: Vec<_> = catalog
            .iter()
            .filter_map(|(name, schema)| parameters(schema).map(|_| *name))
            .collect();
        assert_eq!(names, ["healthy"]);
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
