//! The contract as data: `spec/openapi.yaml`, and a validator for the part of
//! JSON Schema it uses. A keyword the validator does not know is an error when
//! the file is loaded, so no rule in it can go unchecked.

use serde_json::{Map, Value};

/// A copy of `spec/openapi.yaml` (tests/contract.rs holds them equal): image
/// builds see only `crates/`.
pub const OPENAPI: &str = include_str!("../openapi.yaml");

/// Keywords that say something to a reader and nothing to a validator.
const NOTES: &[&str] = &["description", "default"];

pub struct Contract {
    doc: Value,
}

impl Contract {
    pub fn load() -> Result<Contract, String> {
        Contract::parse(OPENAPI)
    }

    pub fn parse(yaml: &str) -> Result<Contract, String> {
        let doc: Value = serde_yaml_ng::from_str(yaml).map_err(|e| e.to_string())?;
        let contract = Contract { doc };
        let schemas = contract.doc["components"]["schemas"]
            .as_object()
            .ok_or("no components.schemas")?;
        for (name, schema) in schemas {
            contract.supported(schema, name)?;
        }
        Ok(contract)
    }

    pub fn version(&self) -> &str {
        self.doc["info"]["version"].as_str().unwrap_or("?")
    }

    /// Every operation, as (METHOD, path template).
    pub fn operations(&self) -> Vec<(String, String)> {
        let mut out = Vec::new();
        for (path, item) in self.doc["paths"].as_object().into_iter().flatten() {
            for method in item.as_object().into_iter().flatten().map(|(m, _)| m) {
                out.push((method.to_uppercase(), path.clone()));
            }
        }
        out
    }

    pub fn schema(&self, name: &str) -> Option<&Value> {
        self.doc["components"]["schemas"].get(name)
    }

    /// The JSON schema of one answer. Err when the contract does not list the
    /// operation or the status; Ok(None) when the body is not JSON.
    pub fn answer(&self, method: &str, path: &str, status: u16) -> Result<Option<&Value>, String> {
        let operation = self.doc["paths"]
            .get(path)
            .and_then(|p| p.get(method.to_lowercase()))
            .ok_or_else(|| format!("{method} {path} is not in the contract"))?;
        let answer = operation["responses"]
            .get(status.to_string())
            .ok_or_else(|| format!("status {status} is not one the contract lists"))?;
        Ok(self
            .resolve(answer)?
            .pointer("/content/application~1json/schema"))
    }

    /// Follow `$ref` until there is none.
    pub fn resolve<'a>(&'a self, mut node: &'a Value) -> Result<&'a Value, String> {
        while let Some(to) = node.get("$ref").and_then(Value::as_str) {
            node = to
                .strip_prefix('#')
                .and_then(|p| self.doc.pointer(p))
                .ok_or_else(|| format!("{to} leads nowhere"))?;
        }
        Ok(node)
    }

    /// Whether the validator below understands all of `schema`.
    fn supported(&self, schema: &Value, at: &str) -> Result<(), String> {
        self.resolve(schema)?;
        let schema = schema.as_object().ok_or(format!("{at}: not a schema"))?;
        for (key, value) in schema {
            match key.as_str() {
                "$ref" | "type" | "const" | "enum" | "required" | "minimum" | "minLength" => {}
                "items" => self.supported(value, &format!("{at}.items"))?,
                "properties" => {
                    for (name, s) in value.as_object().into_iter().flatten() {
                        self.supported(s, &format!("{at}.{name}"))?;
                    }
                }
                "oneOf" | "allOf" => {
                    for s in value.as_array().into_iter().flatten() {
                        self.supported(s, at)?;
                    }
                }
                note if NOTES.contains(&note) => {}
                other => return Err(format!("{at}: the validator does not know {other}")),
            }
        }
        Ok(())
    }

    /// What is wrong with `value`, first fault only. Says where and what was
    /// expected, never the value: an answer can hold a token.
    pub fn validate(&self, schema: &Value, value: &Value) -> Result<(), String> {
        self.check(schema, value, "")
    }

    fn check(&self, schema: &Value, value: &Value, at: &str) -> Result<(), String> {
        let schema = self.resolve(schema)?;
        let fault = |what: String| {
            let at = if at.is_empty() { "the body" } else { at };
            Err(format!("{at} {what}"))
        };
        if let Some(t) = schema.get("type") {
            let allowed: Vec<&str> = match t {
                Value::Array(a) => a.iter().filter_map(Value::as_str).collect(),
                one => one.as_str().into_iter().collect(),
            };
            if !allowed.iter().any(|t| is(t, value)) {
                return fault(format!(
                    "must be {}, is {}",
                    allowed.join(" or "),
                    kind(value)
                ));
            }
        }
        if schema.get("const").is_some_and(|c| c != value) {
            return fault(format!("must be {}", schema["const"]));
        }
        if let Some(options) = schema.get("enum").and_then(Value::as_array)
            && !options.contains(value)
        {
            return fault(format!("must be one of {}", schema["enum"]));
        }
        if let (Some(min), Some(n)) = (
            schema.get("minimum").and_then(Value::as_f64),
            value.as_f64(),
        ) && n < min
        {
            return fault(format!("must be at least {min}"));
        }
        if let (Some(min), Some(s)) = (
            schema.get("minLength").and_then(Value::as_u64),
            value.as_str(),
        ) && (s.chars().count() as u64) < min
        {
            return fault(format!("must be at least {min} characters"));
        }
        if let Some(object) = value.as_object() {
            self.members(schema, object, at)?;
        }
        if let (Some(items), Some(list)) = (schema.get("items"), value.as_array()) {
            for (i, v) in list.iter().enumerate() {
                self.check(items, v, &format!("{at}[{i}]"))?;
            }
        }
        for s in schema
            .get("allOf")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            self.check(s, value, at)?;
        }
        if let Some(options) = schema.get("oneOf").and_then(Value::as_array) {
            let mut faults = Vec::new();
            for s in options {
                if let Err(e) = self.check(s, value, at) {
                    faults.push(e);
                }
            }
            if options.len() - faults.len() != 1 {
                return fault(format!("fits none or several forms: {}", faults.join("; ")));
            }
        }
        Ok(())
    }

    fn members(&self, schema: &Value, object: &Map<String, Value>, at: &str) -> Result<(), String> {
        let required = schema.get("required").and_then(Value::as_array);
        for name in required.into_iter().flatten().filter_map(Value::as_str) {
            if !object.contains_key(name) {
                return Err(format!("{at}.{name} is missing"));
            }
        }
        let properties = schema.get("properties").and_then(Value::as_object);
        for (name, s) in properties.into_iter().flatten() {
            if let Some(v) = object.get(name) {
                self.check(s, v, &format!("{at}.{name}"))?;
            }
        }
        Ok(())
    }
}

fn is(t: &str, v: &Value) -> bool {
    match t {
        "integer" => v.is_i64() || v.is_u64(),
        "number" => v.is_number(),
        other => kind(v) == other,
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

    fn faults(schema: &str, value: Value) -> Option<String> {
        let c = Contract::load().unwrap();
        c.validate(c.schema(schema).unwrap(), &value).err()
    }

    #[test]
    fn a_body_is_held_to_its_schema() {
        assert_eq!(faults("Ok", json!({"ok": true, "new": 1})), None);
        assert_eq!(
            faults("Ok", json!({"ok": false})).unwrap(),
            ".ok must be true"
        );
        assert_eq!(faults("Ok", json!({})).unwrap(), ".ok is missing");
        assert_eq!(
            faults("MoviePage", json!({"items": [], "total": "1"})).unwrap(),
            ".total must be integer, is string"
        );
        assert_eq!(
            faults("MoviePage", json!({"items": [], "total": -1})).unwrap(),
            ".total must be at least 0"
        );
        assert!(faults("Role", json!("owner")).is_some());
        assert_eq!(faults("LinkPoll", json!({"status": "pending"})), None);
        // A denial must say why.
        assert!(faults("LinkPoll", json!({"status": "denied"})).is_some());
        // allOf: an episode of a show also carries its file's facts.
        let episode = json!({"id": 1, "show_id": 1, "season": 1, "episode": 1, "title": null,
            "air_date": null, "file_id": 1});
        assert_eq!(
            faults("ShowEpisodes", json!({"items": [episode]})).unwrap(),
            ".items[0].file_info is missing"
        );
    }

    #[test]
    fn a_fault_never_quotes_the_value() {
        let fault = faults(
            "LinkPoll",
            json!({"status": "authorized", "token": ["hush"]}),
        );
        assert!(!fault.unwrap().contains("hush"));
    }

    #[test]
    fn a_keyword_the_validator_does_not_know_is_refused() {
        let yaml = "components: {schemas: {X: {type: string, pattern: a}}}";
        let refused = Contract::parse(yaml).err().unwrap();
        assert!(refused.contains("pattern"), "{refused}");
    }

    #[test]
    fn an_answer_outside_the_contract_is_an_error() {
        let c = Contract::load().unwrap();
        assert!(c.answer("GET", "/api/me", 200).unwrap().is_some());
        assert!(c.answer("GET", "/api/me", 418).is_err());
        assert!(c.answer("GET", "/api/nope", 200).is_err());
    }
}
