//! A validator for the JSON Schema subset the contract emits (2020-12:
//! `$ref` into components, `type`, `properties`, `required`,
//! `additionalProperties`, `items`, `prefixItems`, `enum`, `const`,
//! `anyOf`/`oneOf`/`allOf`, `minimum`/`maximum`). Unknown keywords are
//! ignored, as the specification requires. The Node runner validates the same
//! schemas with Ajv; this one exists so `cargo test` needs no extra
//! dependency in the service crates' graphs.

use std::collections::BTreeMap;

use serde_json::Value;

pub type Components = BTreeMap<String, Value>;

/// Every violation of `schema` by `value`, as `path: message` lines.
pub fn validate(value: &Value, schema: &Value, components: &Components) -> Vec<String> {
    let mut errors = Vec::new();
    check(value, schema, components, "$", &mut errors, 0);
    errors
}

fn type_matches(value: &Value, ty: &str) -> bool {
    match ty {
        "null" => value.is_null(),
        "boolean" => value.is_boolean(),
        "string" => value.is_string(),
        "array" => value.is_array(),
        "object" => value.is_object(),
        "number" => value.is_number(),
        "integer" => value
            .as_f64()
            .is_some_and(|f| f.fract() == 0.0 && f.is_finite()),
        _ => false,
    }
}

fn check(
    value: &Value,
    schema: &Value,
    components: &Components,
    at: &str,
    errors: &mut Vec<String>,
    depth: usize,
) {
    if depth > 64 {
        errors.push(format!("{at}: schema recursion too deep"));
        return;
    }
    let schema = match schema {
        Value::Bool(true) => return,
        Value::Bool(false) => {
            errors.push(format!("{at}: no value is allowed here"));
            return;
        }
        Value::Object(o) => o,
        _ => {
            errors.push(format!("{at}: schema is not an object"));
            return;
        }
    };
    if let Some(Value::String(r)) = schema.get("$ref") {
        match r
            .strip_prefix("#/components/schemas/")
            .and_then(|name| components.get(name))
        {
            Some(target) => check(value, target, components, at, errors, depth + 1),
            None => errors.push(format!("{at}: unresolved $ref {r}")),
        }
    }
    match schema.get("type") {
        Some(Value::String(ty)) if !type_matches(value, ty) => {
            errors.push(format!("{at}: expected {ty}, got {}", kind(value)));
            return;
        }
        Some(Value::Array(types))
            if !types
                .iter()
                .filter_map(Value::as_str)
                .any(|ty| type_matches(value, ty)) =>
        {
            errors.push(format!(
                "{at}: expected one of {types:?}, got {}",
                kind(value)
            ));
            return;
        }
        _ => {}
    }
    if let Some(Value::Array(allowed)) = schema.get("enum")
        && !allowed.contains(value)
    {
        errors.push(format!("{at}: {value} is not one of {allowed:?}"));
    }
    if let Some(c) = schema.get("const")
        && c != value
    {
        errors.push(format!("{at}: expected const {c}, got {value}"));
    }
    if let Some(n) = value.as_f64() {
        if let Some(min) = schema.get("minimum").and_then(Value::as_f64)
            && n < min
        {
            errors.push(format!("{at}: {n} is below minimum {min}"));
        }
        if let Some(max) = schema.get("maximum").and_then(Value::as_f64)
            && n > max
        {
            errors.push(format!("{at}: {n} is above maximum {max}"));
        }
    }
    for key in ["anyOf", "oneOf"] {
        if let Some(Value::Array(options)) = schema.get(key) {
            let passing = options
                .iter()
                .filter(|o| {
                    let mut sub = Vec::new();
                    check(value, o, components, at, &mut sub, depth + 1);
                    sub.is_empty()
                })
                .count();
            if passing == 0 || (key == "oneOf" && passing != 1) {
                errors.push(format!(
                    "{at}: matches {passing} of {} {key} alternatives",
                    options.len()
                ));
            }
        }
    }
    if let Some(Value::Array(all)) = schema.get("allOf") {
        for s in all {
            check(value, s, components, at, errors, depth + 1);
        }
    }
    if let Value::Object(map) = value {
        if let Some(Value::Array(required)) = schema.get("required") {
            for name in required.iter().filter_map(Value::as_str) {
                if !map.contains_key(name) {
                    errors.push(format!("{at}: missing required property `{name}`"));
                }
            }
        }
        let props = schema.get("properties").and_then(Value::as_object);
        for (name, v) in map {
            let here = format!("{at}.{name}");
            if let Some(s) = props.and_then(|p| p.get(name)) {
                check(v, s, components, &here, errors, depth + 1);
            } else if let Some(extra) = schema.get("additionalProperties") {
                check(v, extra, components, &here, errors, depth + 1);
            }
        }
    }
    if let Value::Array(items) = value {
        let prefix = schema
            .get("prefixItems")
            .and_then(Value::as_array)
            .map(Vec::as_slice)
            .unwrap_or_default();
        for (i, v) in items.iter().enumerate() {
            let here = format!("{at}[{i}]");
            if let Some(s) = prefix.get(i) {
                check(v, s, components, &here, errors, depth + 1);
            } else if let Some(s) = schema.get("items") {
                check(v, s, components, &here, errors, depth + 1);
            }
        }
    }
}

fn kind(v: &Value) -> &'static str {
    match v {
        Value::Null => "null",
        Value::Bool(_) => "boolean",
        Value::Number(_) => "number",
        Value::String(_) => "string",
        Value::Array(_) => "array",
        Value::Object(_) => "object",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn validates_the_emitted_subset() {
        let mut c = Components::new();
        c.insert(
            "Row".into(),
            json!({"type":"object","required":["id"],"properties":{
                "id":{"type":"integer","minimum":0},
                "title":{"type":["string","null"]},
                "kind":{"type":"string","enum":["movie","tv"]}}}),
        );
        let page = json!({"type":"object","required":["items"],"properties":{
            "items":{"type":"array","items":{"$ref":"#/components/schemas/Row"}},
            "next":{"anyOf":[{"type":"string"},{"type":"null"}]}},
            "additionalProperties": false});
        let good = json!({"items":[{"id":1,"title":null,"kind":"tv"}],"next":null});
        assert!(validate(&good, &page, &c).is_empty());

        let bad = json!({"items":[{"id":-1,"kind":"x"},{"title":3}],"next":4,"more":1});
        let errs = validate(&bad, &page, &c);
        let has = |needle: &str| errs.iter().any(|e| e.contains(needle));
        assert!(has("$.items[0].id: -1 is below minimum 0"), "{errs:?}");
        assert!(has("$.items[0].kind"), "{errs:?}");
        assert!(
            has("$.items[1]: missing required property `id`"),
            "{errs:?}"
        );
        assert!(has("$.items[1].title: expected one of"), "{errs:?}");
        assert!(has("$.next: matches 0 of 2 anyOf"), "{errs:?}");
        assert!(has("$.more: no value is allowed here"), "{errs:?}");
        assert!(validate(&json!(1.5), &json!({"type":"integer"}), &c).len() == 1);
        assert!(validate(&json!(2.0), &json!({"type":"integer"}), &c).is_empty());
        assert!(
            validate(&json!({}), &json!({"$ref":"#/components/schemas/Nope"}), &c)[0]
                .contains("unresolved")
        );
    }
}
