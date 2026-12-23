//! Schema construction: schemars for real serde types, small helpers for the
//! bodies a handler builds with `json!`.

use std::collections::BTreeMap;

use schemars::JsonSchema;
use schemars::generate::{SchemaGenerator, SchemaSettings};
use serde_json::{Map, Value, json};

/// Where a body schema came from.
pub mod source {
    /// The whole body is a schemars-derived serde type the handler serializes.
    pub const DERIVED: &str = "derived";
    /// A `json!` envelope declared in the contract module around derived rows.
    pub const ENVELOPE: &str = "derived-rows";
    /// Declared in the contract module beside a hand-built `json!` body.
    pub const DECLARED: &str = "declared";
    /// Opaque JSON relayed from an upstream (Radarr, Sonarr, SABnzbd, TMDB ...).
    pub const UNTYPED: &str = "untyped";
    /// JSON the handler builds itself that the contract does not type yet.
    pub const UNSPECIFIED: &str = "unspecified";
    /// Not JSON: media bytes, playlists, images, redirects, plain text.
    pub const BINARY: &str = "binary";
    /// No body.
    pub const EMPTY: &str = "empty";
}

/// The component schemas of one part.
pub struct Reg {
    generator: SchemaGenerator,
    declared: BTreeMap<String, Value>,
}

impl Default for Reg {
    fn default() -> Reg {
        let mut settings = SchemaSettings::draft2020_12();
        settings.definitions_path = "/components/schemas".into();
        settings.meta_schema = None;
        Reg {
            generator: SchemaGenerator::new(settings),
            declared: BTreeMap::new(),
        }
    }
}

impl Reg {
    /// A `$ref` (or inline schema for primitives) for a real serde type.
    pub fn r<T: JsonSchema>(&mut self) -> Value {
        self.generator.subschema_for::<T>().to_value()
    }

    /// Name a declared schema and return its `$ref`.
    pub fn def(&mut self, name: &str, schema: Value) -> Value {
        if let Some(prev) = self.declared.get(name) {
            assert_eq!(
                prev, &schema,
                "schema {name} declared twice with different bodies"
            );
        }
        self.declared.insert(name.to_string(), schema);
        json!({ "$ref": format!("#/components/schemas/{name}") })
    }

    pub fn finish(mut self) -> BTreeMap<String, Value> {
        let mut out = self.declared;
        for (name, schema) in self.generator.take_definitions(true) {
            assert!(
                !out.contains_key(&name),
                "schema {name} is both derived and declared"
            );
            out.insert(name, schema);
        }
        out
    }
}

pub fn string() -> Value {
    json!({ "type": "string" })
}
pub fn int() -> Value {
    json!({ "type": "integer" })
}
pub fn num() -> Value {
    json!({ "type": "number" })
}
pub fn boolean() -> Value {
    json!({ "type": "boolean" })
}
/// Any JSON value: the explicit "untyped" marker inside a typed envelope.
pub fn any() -> Value {
    json!({})
}
pub fn arr(items: Value) -> Value {
    json!({ "type": "array", "items": items })
}
pub fn map_of(values: Value) -> Value {
    json!({ "type": "object", "additionalProperties": values })
}
pub fn enum_str(values: &[&str]) -> Value {
    json!({ "type": "string", "enum": values })
}
pub fn constant(v: Value) -> Value {
    json!({ "const": v })
}
pub fn nullable(schema: Value) -> Value {
    json!({ "anyOf": [schema, { "type": "null" }] })
}
pub fn one_of(schemas: Vec<Value>) -> Value {
    json!({ "anyOf": schemas })
}

/// An object schema: `("name", schema)` is required, `("name?", schema)` optional.
pub fn obj(fields: &[(&str, Value)]) -> Value {
    let mut props = Map::new();
    let mut required = Vec::new();
    for (name, schema) in fields {
        match name.strip_suffix('?') {
            Some(opt) => {
                props.insert(opt.to_string(), schema.clone());
            }
            None => {
                props.insert((*name).to_string(), schema.clone());
                required.push(Value::String((*name).to_string()));
            }
        }
    }
    let mut out = Map::new();
    out.insert("type".into(), json!("object"));
    out.insert("properties".into(), Value::Object(props));
    if !required.is_empty() {
        out.insert("required".into(), Value::Array(required));
    }
    Value::Object(out)
}

/// `{"ok": true}`.
pub fn ok_true() -> Value {
    obj(&[("ok", constant(json!(true)))])
}

/// `{"error": "<code>", ...}` with the codes the handler can return.
pub fn error_body(codes: &[&str]) -> Value {
    if codes.is_empty() {
        obj(&[("error", string())])
    } else {
        obj(&[("error", enum_str(codes))])
    }
}
