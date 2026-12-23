//! Strict tool-argument validation driven by the argument model's JSON schema (the schema Pydantic
//! generated for the Python `ToolArgs` models, which is also what the model is shown).
//!
//! It reproduces Pydantic's strict mode for the shapes the tools use: no type coercion (an int is
//! not a bool, a float is not an int, a string is not a number), no unknown keys, string
//! stripping where the Python field strips, length / range / pattern / item-count limits, defaults,
//! nullable fields, nested models (`$ref`) and Pydantic's error wording (`loc: msg`).
//!
//! An `Enum` class referenced through `$defs` (e.g. `MemoryKind` in `memory_search.kinds`) is
//! validated against its enum choices, the same as an inline enum.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use regex::Regex;

use lai_contracts::{JsonMap, JsonValue};

use crate::util::{char_len, py_float_repr};

/// The message for an unknown key.
pub const EXTRA_INPUT: &str = "Extra inputs are not permitted";

/// One validation problem: dotted location (`evidence.0.excerpt`, empty for the root) and message.
#[derive(Clone, Debug, PartialEq)]
pub struct ArgError {
    pub loc: String,
    pub msg: String,
}

/// A tool's argument model: its JSON schema plus the names of the string fields that strip
/// surrounding whitespace (Pydantic `StringConstraints(strip_whitespace=True)`, which the schema
/// does not show).
#[derive(Clone, Debug)]
pub struct ArgsModel {
    schema: JsonMap,
    strip: Vec<String>,
    patterns: Arc<Mutex<HashMap<String, Option<Regex>>>>,
}

impl ArgsModel {
    /// `schema` is the Pydantic JSON schema of the model (as JSON text).
    pub fn new(schema: &str, strip: &[&str]) -> Self {
        let schema: JsonValue = serde_json::from_str(schema).expect("valid argument schema");
        let JsonValue::Object(schema) = schema else {
            panic!("an argument schema is a JSON object")
        };
        Self {
            schema,
            strip: strip.iter().map(|s| s.to_string()).collect(),
            patterns: Arc::default(),
        }
    }

    /// The model's JSON schema (`model_json_schema()`).
    pub fn json_schema(&self) -> &JsonMap {
        &self.schema
    }

    /// Validate `raw` (already known to be a JSON object) and return the model's dump
    /// (`model_dump(mode="json")`: fields in declaration order, defaults filled in).
    pub fn validate(&self, raw: &JsonMap) -> Result<JsonMap, Vec<ArgError>> {
        let mut errors = Vec::new();
        let out = self.object(&self.schema, raw, "", None, &mut errors);
        if errors.is_empty() {
            Ok(out)
        } else {
            Err(errors)
        }
    }

    fn resolve<'a>(&'a self, schema: &'a JsonMap) -> &'a JsonMap {
        if let Some(JsonValue::String(r)) = schema.get("$ref") {
            let name = r.trim_start_matches("#/$defs/");
            if let Some(JsonValue::Object(def)) = self.schema.get("$defs").and_then(|d| d.get(name))
            {
                return def;
            }
        }
        schema
    }

    fn object(
        &self,
        schema: &JsonMap,
        raw: &JsonMap,
        loc: &str,
        _field: Option<&str>,
        errors: &mut Vec<ArgError>,
    ) -> JsonMap {
        let empty = JsonMap::new();
        let properties = match schema.get("properties") {
            Some(JsonValue::Object(p)) => p,
            _ => &empty,
        };
        let required: Vec<&str> = schema
            .get("required")
            .and_then(JsonValue::as_array)
            .map(|r| r.iter().filter_map(JsonValue::as_str).collect())
            .unwrap_or_default();
        let mut out = JsonMap::new();
        for (name, prop) in properties {
            let JsonValue::Object(prop) = prop else {
                continue;
            };
            let here = join(loc, name);
            match raw.get(name) {
                Some(value) => {
                    if let Some(v) = self.value(prop, value, &here, name, errors) {
                        out.insert(name.clone(), v);
                    }
                }
                None => {
                    if required.contains(&name.as_str()) {
                        errors.push(err(&here, "Field required"));
                    } else if let Some(default) = prop.get("default") {
                        out.insert(name.clone(), default.clone());
                    } else if prop.get("type").and_then(JsonValue::as_str) == Some("array") {
                        out.insert(name.clone(), JsonValue::Array(Vec::new()));
                    } else {
                        out.insert(name.clone(), JsonValue::Null);
                    }
                }
            }
        }
        for key in raw.keys() {
            if !properties.contains_key(key) {
                errors.push(err(&join(loc, key), EXTRA_INPUT));
            }
        }
        out
    }

    fn value(
        &self,
        schema: &JsonMap,
        value: &JsonValue,
        loc: &str,
        field: &str,
        errors: &mut Vec<ArgError>,
    ) -> Option<JsonValue> {
        if let Some(JsonValue::Array(options)) = schema.get("anyOf") {
            // `X | None`: Pydantic reports the inner type's error at the field itself.
            if value.is_null()
                && options
                    .iter()
                    .any(|o| o.get("type") == Some(&"null".into()))
            {
                return Some(JsonValue::Null);
            }
            let inner = options
                .iter()
                .filter_map(JsonValue::as_object)
                .find(|o| o.get("type") != Some(&"null".into()));
            return match inner {
                Some(inner) => self.value(inner, value, loc, field, errors),
                None => Some(value.clone()),
            };
        }
        if schema.contains_key("$ref") {
            let def = self.resolve(schema);
            let title = def.get("title").and_then(JsonValue::as_str).unwrap_or("");
            if let Some(JsonValue::Array(choices)) = def.get("enum") {
                if choices.contains(value) {
                    return Some(value.clone());
                }
                errors.push(err(
                    loc,
                    &format!("Input should be {}", literal_list(choices)),
                ));
                return None;
            }
            return match value {
                JsonValue::Object(map) => {
                    let before = errors.len();
                    let out = self.object(def, map, loc, Some(field), errors);
                    (errors.len() == before).then_some(JsonValue::Object(out))
                }
                _ => {
                    errors.push(err(
                        loc,
                        &format!("Input should be a valid dictionary or instance of {title}"),
                    ));
                    None
                }
            };
        }
        if let Some(JsonValue::Array(choices)) = schema.get("enum") {
            if choices.contains(value) {
                return Some(value.clone());
            }
            errors.push(err(
                loc,
                &format!("Input should be {}", literal_list(choices)),
            ));
            return None;
        }
        match schema.get("type").and_then(JsonValue::as_str) {
            Some("string") => self.string(schema, value, loc, field, errors),
            Some("integer") => integer(schema, value, loc, errors),
            Some("number") => number(schema, value, loc, errors),
            Some("boolean") => match value {
                JsonValue::Bool(_) => Some(value.clone()),
                _ => {
                    errors.push(err(loc, "Input should be a valid boolean"));
                    None
                }
            },
            Some("array") => self.array(schema, value, loc, field, errors),
            _ => Some(value.clone()),
        }
    }

    fn string(
        &self,
        schema: &JsonMap,
        value: &JsonValue,
        loc: &str,
        field: &str,
        errors: &mut Vec<ArgError>,
    ) -> Option<JsonValue> {
        let JsonValue::String(text) = value else {
            errors.push(err(loc, "Input should be a valid string"));
            return None;
        };
        let text = if self.strip.iter().any(|s| s == field) {
            py_strip(text)
        } else {
            text.as_str()
        };
        let n = char_len(text) as i64;
        if let Some(min) = schema.get("minLength").and_then(JsonValue::as_i64) {
            if n < min {
                errors.push(err(
                    loc,
                    &format!("String should have at least {min} character{}", plural(min)),
                ));
                return None;
            }
        }
        if let Some(max) = schema.get("maxLength").and_then(JsonValue::as_i64) {
            if n > max {
                errors.push(err(
                    loc,
                    &format!("String should have at most {max} character{}", plural(max)),
                ));
                return None;
            }
        }
        if let Some(pattern) = schema.get("pattern").and_then(JsonValue::as_str) {
            let matched = {
                let mut cache = self.patterns.lock().unwrap_or_else(|e| e.into_inner());
                let re = cache
                    .entry(pattern.to_string())
                    .or_insert_with(|| Regex::new(pattern).ok());
                re.as_ref().map_or(false, |re| re.is_match(text))
            };
            if !matched {
                errors.push(err(
                    loc,
                    &format!("String should match pattern '{pattern}'"),
                ));
                return None;
            }
        }
        Some(JsonValue::String(text.to_string()))
    }

    fn array(
        &self,
        schema: &JsonMap,
        value: &JsonValue,
        loc: &str,
        field: &str,
        errors: &mut Vec<ArgError>,
    ) -> Option<JsonValue> {
        let JsonValue::Array(items) = value else {
            errors.push(err(loc, "Input should be a valid list"));
            return None;
        };
        let n = items.len() as i64;
        if let Some(max) = schema.get("maxItems").and_then(JsonValue::as_i64) {
            if n > max {
                errors.push(err(
                    loc,
                    &format!(
                        "List should have at most {max} item{} after validation, not {n}",
                        plural(max)
                    ),
                ));
                return None;
            }
        }
        let item_schema = schema.get("items").and_then(JsonValue::as_object);
        let before = errors.len();
        let mut out = Vec::with_capacity(items.len());
        for (i, item) in items.iter().enumerate() {
            match item_schema {
                Some(s) => {
                    if let Some(v) = self.value(s, item, &join(loc, &i.to_string()), field, errors)
                    {
                        out.push(v);
                    }
                }
                None => out.push(item.clone()),
            }
        }
        if errors.len() != before {
            return None;
        }
        if let Some(min) = schema.get("minItems").and_then(JsonValue::as_i64) {
            if n < min {
                errors.push(err(
                    loc,
                    &format!(
                        "List should have at least {min} item{} after validation, not {n}",
                        plural(min)
                    ),
                ));
                return None;
            }
        }
        Some(JsonValue::Array(out))
    }
}

fn integer(
    schema: &JsonMap,
    value: &JsonValue,
    loc: &str,
    errors: &mut Vec<ArgError>,
) -> Option<JsonValue> {
    let JsonValue::Number(n) = value else {
        errors.push(err(loc, "Input should be a valid integer"));
        return None;
    };
    if n.is_f64() {
        errors.push(err(loc, "Input should be a valid integer"));
        return None;
    }
    // i64 or u64: compare as i128 so values past i64 still get the range message.
    let v: i128 = n
        .as_i64()
        .map(i128::from)
        .or_else(|| n.as_u64().map(i128::from))
        .unwrap_or(0);
    if let Some(min) = schema.get("minimum").and_then(JsonValue::as_f64) {
        if (v as f64) < min {
            errors.push(err(
                loc,
                &format!("Input should be greater than or equal to {}", bound(min)),
            ));
            return None;
        }
    }
    if let Some(max) = schema.get("maximum").and_then(JsonValue::as_f64) {
        if (v as f64) > max {
            errors.push(err(
                loc,
                &format!("Input should be less than or equal to {}", bound(max)),
            ));
            return None;
        }
    }
    Some(value.clone())
}

fn number(
    schema: &JsonMap,
    value: &JsonValue,
    loc: &str,
    errors: &mut Vec<ArgError>,
) -> Option<JsonValue> {
    let Some(v) = value.as_number().and_then(|n| n.as_f64()) else {
        errors.push(err(loc, "Input should be a valid number"));
        return None;
    };
    if let Some(min) = schema.get("minimum").and_then(JsonValue::as_f64) {
        if !(v >= min) {
            errors.push(err(
                loc,
                &format!("Input should be greater than or equal to {}", bound(min)),
            ));
            return None;
        }
    }
    if let Some(max) = schema.get("maximum").and_then(JsonValue::as_f64) {
        if !(v <= max) {
            errors.push(err(
                loc,
                &format!("Input should be less than or equal to {}", bound(max)),
            ));
            return None;
        }
    }
    // A float field dumps as a float even when given an int (`1` -> `1.0`).
    serde_json::Number::from_f64(v).map(JsonValue::Number)
}

fn bound(value: f64) -> String {
    if value.fract() == 0.0 && value.abs() < 1e16 {
        format!("{}", value as i64)
    } else {
        py_float_repr(value)
    }
}

fn literal_list(choices: &[JsonValue]) -> String {
    let quoted: Vec<String> = choices
        .iter()
        .map(|c| match c {
            JsonValue::String(s) => lai_contracts::browser_policy::py_repr(s),
            other => other.to_string(),
        })
        .collect();
    match quoted.len() {
        0 => String::new(),
        1 => quoted[0].clone(),
        n => format!("{} or {}", quoted[..n - 1].join(", "), quoted[n - 1]),
    }
}

fn plural(n: i64) -> &'static str {
    if n == 1 {
        ""
    } else {
        "s"
    }
}

fn join(loc: &str, part: &str) -> String {
    if loc.is_empty() {
        part.to_string()
    } else {
        format!("{loc}.{part}")
    }
}

fn err(loc: &str, msg: &str) -> ArgError {
    ArgError {
        loc: loc.to_string(),
        msg: msg.to_string(),
    }
}

/// Python `str.strip()` (Unicode whitespace).
pub(crate) fn py_strip(text: &str) -> &str {
    text.trim_matches(|c: char| lai_contracts::text_search::py_isspace(c))
}

/// Pydantic's error summary as the registry reports it: `loc: msg` for the first five, joined by
/// `"; "` (`(root)` for the model itself).
pub fn summarize(errors: &[ArgError]) -> String {
    errors
        .iter()
        .take(5)
        .map(|e| {
            let loc = if e.loc.is_empty() {
                "(root)"
            } else {
                e.loc.as_str()
            };
            format!("{loc}: {}", e.msg)
        })
        .collect::<Vec<_>>()
        .join("; ")
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const REMEMBER: &str = r##"{"$defs": {"Evidence": {"additionalProperties": false, "properties": {"event_id": {"minimum": 1, "title": "Event Id", "type": "integer"}, "excerpt": {"maxLength": 1000, "minLength": 2, "title": "Excerpt", "type": "string"}}, "required": ["event_id", "excerpt"], "title": "Evidence", "type": "object"}}, "additionalProperties": false, "properties": {"kind": {"enum": ["semantic", "episodic", "procedural", "relational"], "title": "Kind", "type": "string"}, "subject": {"maxLength": 200, "minLength": 1, "title": "Subject", "type": "string"}, "predicate": {"anyOf": [{"maxLength": 200, "minLength": 1, "type": "string"}, {"type": "null"}], "default": null, "title": "Predicate"}, "object": {"anyOf": [{"maxLength": 500, "minLength": 1, "type": "string"}, {"type": "null"}], "default": null, "title": "Object"}, "content": {"maxLength": 1000, "minLength": 2, "title": "Content", "type": "string"}, "evidence": {"items": {"$ref": "#/$defs/Evidence"}, "maxItems": 3, "minItems": 1, "title": "Evidence", "type": "array"}, "importance": {"default": 0.5, "maximum": 1.0, "minimum": 0.0, "title": "Importance", "type": "number"}, "tags": {"items": {"pattern": "^[\\w\\-가-힣]{1,32}$", "type": "string"}, "maxItems": 5, "title": "Tags", "type": "array"}}, "required": ["kind", "subject", "content", "evidence"], "title": "MemoryRememberArgs", "type": "object"}"##;

    fn check(raw: JsonValue) -> Result<JsonMap, String> {
        let model = ArgsModel::new(
            REMEMBER,
            &["subject", "predicate", "object", "content", "excerpt"],
        );
        model
            .validate(raw.as_object().unwrap())
            .map_err(|e| summarize(&e))
    }

    #[test]
    fn messages_follow_pydantic() {
        assert_eq!(
            check(json!({"kind": "semantic"})).unwrap_err(),
            "subject: Field required; content: Field required; evidence: Field required"
        );
        assert_eq!(
            check(json!({"kind": "x", "subject": "", "content": "a", "evidence": [], "importance": 2, "tags": ["a b"]})).unwrap_err(),
            "kind: Input should be 'semantic', 'episodic', 'procedural' or 'relational'; subject: String should have at least 1 character; content: String should have at least 2 characters; evidence: List should have at least 1 item after validation, not 0; importance: Input should be less than or equal to 1"
        );
        assert_eq!(
            check(json!({"kind": "semantic", "subject": "u", "content": "ab", "evidence": [{"event_id": 0, "excerpt": "a", "x": 1}, 5], "importance": 1, "tags": ["가나"]})).unwrap_err(),
            "evidence.0.event_id: Input should be greater than or equal to 1; evidence.0.excerpt: String should have at least 2 characters; evidence.0.x: Extra inputs are not permitted; evidence.1: Input should be a valid dictionary or instance of Evidence"
        );
        assert_eq!(
            check(json!({"kind": "semantic", "subject": "u", "content": "ab", "evidence": [5, 5, 5, 5]})).unwrap_err(),
            "evidence: List should have at most 3 items after validation, not 4"
        );
        assert_eq!(
            check(json!({"kind": "semantic", "subject": "u", "content": "ab", "evidence": [{"event_id": 1, "excerpt": "ab"}], "predicate": "  ", "object": 5})).unwrap_err(),
            "predicate: String should have at least 1 character; object: Input should be a valid string"
        );
        assert_eq!(
            check(json!({"kind": "semantic", "subject": "u", "content": "ab", "evidence": [{"event_id": 1, "excerpt": "ab"}], "importance": true})).unwrap_err(),
            "importance: Input should be a valid number"
        );
        assert_eq!(
            check(json!({"kind": "semantic", "subject": "u", "content": "ab", "evidence": [{"event_id": 1, "excerpt": "ab"}], "tags": ["x".repeat(33), 5]})).unwrap_err(),
            "tags.0: String should match pattern '^[\\w\\-가-힣]{1,32}$'; tags.1: Input should be a valid string"
        );
    }

    #[test]
    fn a_ref_to_an_enum_accepts_its_choices() {
        const SEARCH: &str = r##"{"$defs": {"MemoryKind": {"enum": ["semantic", "episodic", "procedural", "relational", "working"], "title": "MemoryKind", "type": "string"}}, "additionalProperties": false, "properties": {"query": {"maxLength": 500, "minLength": 1, "title": "Query", "type": "string"}, "kinds": {"items": {"$ref": "#/$defs/MemoryKind"}, "maxItems": 5, "title": "Kinds", "type": "array"}, "limit": {"default": 5, "maximum": 10, "minimum": 1, "title": "Limit", "type": "integer"}}, "required": ["query"], "title": "MemorySearchArgs", "type": "object"}"##;
        let model = ArgsModel::new(SEARCH, &["query"]);
        let out = model
            .validate(
                json!({"query": "q", "kinds": ["working", "episodic"]})
                    .as_object()
                    .unwrap(),
            )
            .unwrap();
        assert_eq!(out.get("kinds"), Some(&json!(["working", "episodic"])));
        let err = model
            .validate(
                json!({"query": "q", "kinds": ["bogus"]})
                    .as_object()
                    .unwrap(),
            )
            .unwrap_err();
        assert_eq!(
            summarize(&err),
            "kinds.0: Input should be 'semantic', 'episodic', 'procedural', 'relational' or 'working'"
        );
    }

    #[test]
    fn dump_fills_defaults_in_declaration_order() {
        let out = check(json!({"evidence": [{"excerpt": " ab ", "event_id": 1}], "content": "ab", "subject": " u ", "kind": "semantic", "importance": 1})).unwrap();
        assert_eq!(
            JsonValue::Object(out).to_string(),
            r#"{"kind":"semantic","subject":"u","predicate":null,"object":null,"content":"ab","evidence":[{"event_id":1,"excerpt":"ab"}],"importance":1.0,"tags":[]}"#
        );
    }
}
