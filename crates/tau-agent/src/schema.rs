//! Checks tool arguments against a tool's JSON Schema before the tool runs.
//!
//! Models make small, predictable mistakes: a number sent as a string, an array sent as a JSON
//! string, `null` for an optional field. Those are fixed quietly. Everything else comes back as
//! a precise list of problems the model can act on, instead of a tool failing half way.
//!
//! This is a deliberate subset of JSON Schema: `type`, `properties`, `required`,
//! `additionalProperties`, `items`, `enum`, `const`, `anyOf`/`oneOf`, and the length, item-count
//! and numeric range keywords. Unknown keywords are ignored.

use serde_json::{Map, Value};
use tau_ai::JsonObject;

fn type_name(value: &Value) -> &'static str {
    match value {
        Value::Null => "null",
        Value::Bool(_) => "boolean",
        Value::Number(number) if number.is_i64() || number.is_u64() => "integer",
        Value::Number(_) => "number",
        Value::String(_) => "string",
        Value::Array(_) => "array",
        Value::Object(_) => "object",
    }
}

fn matches_type(value: &Value, wanted: &str) -> bool {
    match wanted {
        "number" => value.is_number(),
        "integer" => match value {
            Value::Number(number) => number.is_i64() || number.is_u64() || number.as_f64().is_some_and(|float| float.fract() == 0.0),
            _ => false,
        },
        other => type_name(value) == other,
    }
}

/// Fix the type mistakes models commonly make. Returns true when `value` now has type `wanted`.
fn coerce(value: &mut Value, wanted: &str) -> bool {
    let replacement = match (wanted, &*value) {
        ("integer", Value::Number(number)) => {
            number.as_f64().filter(|float| float.fract() == 0.0 && float.abs() < 9.0e15).map(|float| Value::from(float as i64))
        }
        ("integer", Value::String(text)) => text.trim().parse::<i64>().ok().map(Value::from),
        ("number", Value::String(text)) => {
            text.trim().parse::<f64>().ok().filter(|float| float.is_finite()).and_then(|float| serde_json::Number::from_f64(float).map(Value::Number))
        }
        ("boolean", Value::String(text)) => match text.trim() {
            "true" => Some(Value::Bool(true)),
            "false" => Some(Value::Bool(false)),
            _ => None,
        },
        ("string", Value::Number(number)) => Some(Value::String(number.to_string())),
        ("string", Value::Bool(flag)) => Some(Value::String(flag.to_string())),
        ("array" | "object", Value::String(text)) => serde_json::from_str::<Value>(text).ok().filter(|parsed| type_name(parsed) == wanted),
        // A single item where a list is expected.
        ("array", Value::Object(_) | Value::Number(_) | Value::Bool(_)) => Some(Value::Array(vec![value.clone()])),
        _ => None,
    };
    match replacement {
        Some(replacement) => {
            *value = replacement;
            true
        }
        None => false,
    }
}

fn join(path: &str, key: &str) -> String {
    if path.is_empty() { key.to_owned() } else { format!("{path}.{key}") }
}

fn shown(path: &str) -> &str {
    if path.is_empty() { "arguments" } else { path }
}

fn wanted_types(schema: &Map<String, Value>) -> Vec<&str> {
    match schema.get("type") {
        Some(Value::String(name)) => vec![name.as_str()],
        Some(Value::Array(names)) => names.iter().filter_map(Value::as_str).collect(),
        _ => Vec::new(),
    }
}

fn check(schema: &Value, value: &mut Value, path: &str, errors: &mut Vec<String>) {
    let Some(schema) = schema.as_object() else { return };

    for keyword in ["anyOf", "oneOf"] {
        if let Some(branches) = schema.get(keyword).and_then(Value::as_array) {
            let matched = branches.iter().find_map(|branch| {
                let mut candidate = value.clone();
                let mut branch_errors = Vec::new();
                check(branch, &mut candidate, path, &mut branch_errors);
                branch_errors.is_empty().then_some(candidate)
            });
            match matched {
                Some(candidate) => *value = candidate,
                None => errors.push(format!("{}: does not match any allowed form", shown(path))),
            }
            return;
        }
    }

    let wanted = wanted_types(schema);
    if !wanted.is_empty() && !wanted.iter().any(|name| matches_type(value, name)) {
        let coerced = wanted.iter().any(|name| coerce(value, name));
        if !coerced {
            errors.push(format!("{}: expected {}, got {}", shown(path), wanted.join(" or "), type_name(value)));
            return;
        }
    }
    if wanted.contains(&"integer") && !wanted.contains(&"number") {
        coerce(value, "integer");
    }

    if let Some(allowed) = schema.get("enum").and_then(Value::as_array)
        && !allowed.contains(value)
    {
        let options: Vec<String> = allowed.iter().map(Value::to_string).collect();
        errors.push(format!("{}: must be one of {}", shown(path), options.join(", ")));
    }
    if let Some(constant) = schema.get("const")
        && constant != value
    {
        errors.push(format!("{}: must be {constant}", shown(path)));
    }

    let limit = |keyword: &str| schema.get(keyword).and_then(Value::as_f64);
    match value {
        Value::String(text) => {
            let length = text.chars().count() as f64;
            if limit("minLength").is_some_and(|min| length < min) {
                let min = limit("minLength").unwrap_or_default();
                errors.push(if min == 1.0 {
                    format!("{}: must not be empty", shown(path))
                } else {
                    format!("{}: must have at least {min} characters", shown(path))
                });
            }
            if let Some(max) = limit("maxLength").filter(|max| length > *max) {
                errors.push(format!("{}: must have at most {max} characters", shown(path)));
            }
        }
        Value::Number(number) => {
            let number = number.as_f64().unwrap_or_default();
            if let Some(min) = limit("minimum").filter(|min| number < *min) {
                errors.push(format!("{}: must be at least {min}", shown(path)));
            }
            if let Some(max) = limit("maximum").filter(|max| number > *max) {
                errors.push(format!("{}: must be at most {max}", shown(path)));
            }
            if let Some(min) = limit("exclusiveMinimum").filter(|min| number <= *min) {
                errors.push(format!("{}: must be greater than {min}", shown(path)));
            }
            if let Some(max) = limit("exclusiveMaximum").filter(|max| number >= *max) {
                errors.push(format!("{}: must be less than {max}", shown(path)));
            }
        }
        Value::Array(items) => {
            if let Some(min) = limit("minItems").filter(|min| (items.len() as f64) < *min) {
                errors.push(format!("{}: must have at least {min} item(s)", shown(path)));
            }
            if let Some(max) = limit("maxItems").filter(|max| (items.len() as f64) > *max) {
                errors.push(format!("{}: must have at most {max} item(s)", shown(path)));
            }
            if let Some(item_schema) = schema.get("items") {
                for (index, item) in items.iter_mut().enumerate() {
                    check(item_schema, item, &format!("{}[{index}]", path), errors);
                }
            }
        }
        Value::Object(object) => check_object(schema, object, path, errors),
        Value::Null | Value::Bool(_) => {}
    }
}

fn check_object(schema: &Map<String, Value>, object: &mut Map<String, Value>, path: &str, errors: &mut Vec<String>) {
    let properties = schema.get("properties").and_then(Value::as_object);
    let required: Vec<&str> =
        schema.get("required").and_then(Value::as_array).map(|names| names.iter().filter_map(Value::as_str).collect()).unwrap_or_default();

    // `null` for an optional property means "not given".
    let optional_nulls: Vec<String> = object
        .iter()
        .filter(|(key, value)| {
            value.is_null()
                && !required.contains(&key.as_str())
                && properties.and_then(|properties| properties.get(key.as_str())).and_then(Value::as_object).is_some_and(|property| {
                    let wanted = wanted_types(property);
                    !wanted.is_empty() && !wanted.contains(&"null")
                })
        })
        .map(|(key, _)| key.clone())
        .collect();
    for key in optional_nulls {
        object.remove(&key);
    }

    for name in &required {
        if !object.contains_key(*name) {
            errors.push(format!("{}: missing required property", join(path, name)));
        }
    }
    if let Some(properties) = properties {
        for (key, property_schema) in properties {
            if let Some(value) = object.get_mut(key) {
                check(property_schema, value, &join(path, key), errors);
            }
        }
    }
    match schema.get("additionalProperties") {
        Some(Value::Bool(false)) => {
            let known: Vec<&str> = properties.map(|p| p.keys().map(String::as_str).collect()).unwrap_or_default();
            for key in object.keys().filter(|key| !known.contains(&key.as_str())) {
                errors.push(format!(
                    "{}: unknown property (allowed: {})",
                    join(path, key),
                    if known.is_empty() { "none".to_owned() } else { known.join(", ") }
                ));
            }
        }
        Some(extra_schema @ Value::Object(_)) => {
            let known: Vec<String> = properties.map(|p| p.keys().cloned().collect()).unwrap_or_default();
            for (key, value) in object.iter_mut().filter(|(key, _)| !known.contains(key)) {
                check(extra_schema, value, &join(path, key), errors);
            }
        }
        _ => {}
    }
}

/// Validate `arguments` against `schema`, fixing common type mistakes.
///
/// Returns the arguments to run the tool with, or every problem found, one per line item.
pub fn validate_arguments(schema: &JsonObject, arguments: JsonObject) -> Result<JsonObject, Vec<String>> {
    let mut value = Value::Object(arguments);
    let mut errors = Vec::new();
    let mut schema = schema.clone();
    schema.entry("type").or_insert_with(|| Value::from("object"));
    check(&Value::Object(schema), &mut value, "", &mut errors);
    match (value, errors.is_empty()) {
        (Value::Object(arguments), true) => Ok(arguments),
        (_, true) => Err(vec!["arguments: expected object".to_owned()]),
        (_, false) => Err(errors),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn object(value: Value) -> JsonObject {
        value.as_object().cloned().unwrap()
    }

    fn edit_schema() -> JsonObject {
        object(json!({
            "type": "object",
            "properties": {
                "path": {"type": "string", "minLength": 1},
                "limit": {"type": "integer", "minimum": 1},
                "mode": {"type": "string", "enum": ["fast", "safe"]},
                "edits": {"type": "array", "minItems": 1, "items": {
                    "type": "object",
                    "properties": {"oldText": {"type": "string"}, "newText": {"type": "string"}},
                    "required": ["oldText", "newText"],
                    "additionalProperties": false,
                }},
            },
            "required": ["path"],
            "additionalProperties": false,
        }))
    }

    #[test]
    fn valid_arguments_pass_unchanged() {
        let arguments = object(json!({"path": "a.rs", "limit": 5, "edits": [{"oldText": "a", "newText": "b"}]}));
        assert_eq!(validate_arguments(&edit_schema(), arguments.clone()), Ok(arguments));
    }

    #[test]
    fn common_model_mistakes_are_fixed() {
        let arguments = object(json!({
            "path": "a.rs",
            "limit": "40",
            "mode": null,
            "edits": "[{\"oldText\": \"a\", \"newText\": \"b\"}]",
        }));
        let fixed = validate_arguments(&edit_schema(), arguments).unwrap();
        assert_eq!(fixed["limit"], 40);
        assert!(!fixed.contains_key("mode"));
        assert_eq!(fixed["edits"][0]["newText"], "b");

        let single = object(json!({"path": "a.rs", "limit": 3.0, "edits": {"oldText": "a", "newText": "b"}}));
        let fixed = validate_arguments(&edit_schema(), single).unwrap();
        assert_eq!(fixed["limit"], json!(3));
        assert!(fixed["edits"].is_array());
    }

    #[test]
    fn problems_are_listed_with_their_paths() {
        let arguments = object(json!({
            "limit": 0,
            "mode": "quick",
            "extra": true,
            "edits": [{"oldText": 5}, "nope"],
        }));
        let errors = validate_arguments(&edit_schema(), arguments).unwrap_err();
        assert_eq!(
            errors,
            [
                "path: missing required property",
                "limit: must be at least 1",
                "mode: must be one of \"fast\", \"safe\"",
                "edits[0].newText: missing required property",
                "edits[1]: expected object, got string",
                "extra: unknown property (allowed: path, limit, mode, edits)",
            ]
        );
    }

    #[test]
    fn any_of_accepts_the_first_matching_form() {
        let schema = object(json!({"properties": {"timeout": {"anyOf": [{"type": "number", "exclusiveMinimum": 0}, {"type": "null"}]}}}));
        assert!(validate_arguments(&schema, object(json!({"timeout": 2.5}))).is_ok());
        assert!(validate_arguments(&schema, object(json!({"timeout": null}))).is_ok());
        let errors = validate_arguments(&schema, object(json!({"timeout": -1}))).unwrap_err();
        assert_eq!(errors, ["timeout: does not match any allowed form"]);
        let errors = validate_arguments(&object(json!({"properties": {"p": {"type": "string", "minLength": 1}}})), object(json!({"p": ""}))).unwrap_err();
        assert_eq!(errors, ["p: must not be empty"]);
    }
}
