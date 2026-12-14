//! Explain failures from the generated wire parsers in the legacy SDK's issue format.
//! This only runs after rejection. Bounds and element types come from the MCP surface.
use serde::Serialize;
use serde_json::{Value, json};

#[derive(Serialize)]
#[serde(untagged)]
enum Issue {
    Type {
        code: &'static str,
        expected: String,
        received: &'static str,
        path: Vec<Value>,
        message: String,
    },
    Limit {
        code: &'static str,
        #[serde(skip_serializing_if = "Option::is_none")]
        minimum: Option<u64>,
        #[serde(skip_serializing_if = "Option::is_none")]
        maximum: Option<u64>,
        r#type: &'static str,
        inclusive: bool,
        exact: bool,
        message: String,
        path: Vec<Value>,
    },
    Uuid {
        validation: &'static str,
        code: &'static str,
        message: &'static str,
        path: Vec<Value>,
    },
}
fn kind(value: Option<&Value>) -> &'static str {
    match value {
        None => "undefined",
        Some(Value::Bool(_)) => "boolean",
        Some(Value::Null) => "null",
        Some(Value::Number(_)) => "number",
        Some(Value::Array(_)) => "array",
        Some(Value::Object(_)) => "object",
        Some(Value::String(_)) => "string",
    }
}
fn mismatch(expected: &str, received: &'static str, path: Vec<Value>) -> Issue {
    Issue::Type {
        code: "invalid_type",
        expected: expected.into(),
        received,
        path,
        message: if received == "undefined" {
            "Required".into()
        } else {
            format!("Expected {expected}, received {received}")
        },
    }
}
fn length(schema: &Value, path: &[Value], len: usize, issues: &mut Vec<Issue>) {
    let (kind, title, unit, min, max) = if schema["type"] == "array" {
        ("array", "Array", "element", "minItems", "maxItems")
    } else {
        ("string", "String", "character", "minLength", "maxLength")
    };
    for (field, small) in [(min, true), (max, false)] {
        let Some(limit) = schema[field].as_u64() else {
            continue;
        };
        let within_bound = if small {
            len as u64 >= limit
        } else {
            len as u64 <= limit
        };
        if within_bound {
            continue;
        }
        let bound = if small { "least" } else { "most" };
        issues.push(Issue::Limit {
            code: if small { "too_small" } else { "too_big" },
            minimum: small.then_some(limit),
            maximum: (!small).then_some(limit),
            r#type: kind,
            inclusive: true,
            exact: false,
            message: format!("{title} must contain at {bound} {limit} {unit}(s)"),
            path: path.to_vec(),
        });
    }
}
fn explain(schema: &Value, value: Option<&Value>, path: Vec<Value>, issues: &mut Vec<Issue>) {
    let received = kind(value);
    let schema = if let Some(options) = schema["anyOf"].as_array() {
        if received == "null" {
            return;
        }
        &options[0]
    } else {
        schema
    };
    let expected = schema["type"].as_str().unwrap_or("string");
    if expected == "integer" {
        let Some(n) = value.and_then(Value::as_f64) else {
            issues.push(mismatch("number", received, path));
            return;
        };
        if n.fract() != 0.0 {
            issues.push(mismatch("integer", "float", path.clone()))
        }
        if let Some(limit) = schema["exclusiveMinimum"].as_u64()
            && n <= limit as f64
        {
            issues.push(Issue::Limit {
                code: "too_small",
                minimum: Some(limit),
                maximum: None,
                r#type: "number",
                inclusive: false,
                exact: false,
                message: format!("Number must be greater than {limit}"),
                path,
            })
        }
        return;
    }
    if received != expected {
        issues.push(mismatch(expected, received, path));
        return;
    }
    match value {
        Some(Value::String(s)) => {
            length(schema, &path, s.encode_utf16().count(), issues);
            // done has just one argument. A rejected string here failed its UUID check.
            if schema["format"] == "uuid" {
                issues.push(Issue::Uuid {
                    validation: "uuid",
                    code: "invalid_string",
                    message: "Invalid uuid",
                    path,
                })
            }
        }
        Some(Value::Array(items)) => {
            length(schema, &path, items.len(), issues);
            // Bound diagnostic expansion for oversized attacker-controlled arrays.
            let max = schema["maxItems"].as_u64().unwrap_or(items.len() as u64);
            for (i, item) in items.iter().take(max as usize).enumerate() {
                let mut item_path = path.clone();
                item_path.push(json!(i));
                explain(&schema["items"], Some(item), item_path, issues)
            }
        }
        _ => {}
    }
}
pub(super) fn invalid(name: &str, args: &Value) -> String {
    let schema = &super::tools().iter().find(|t| t["name"] == name).unwrap()["inputSchema"];
    let mut issues = Vec::new();
    for (key, field) in schema["properties"].as_object().unwrap() {
        let value = args.get(key);
        if value.is_some()
            || schema["required"]
                .as_array()
                .is_some_and(|keys| keys.iter().any(|k| k == key))
        {
            explain(field, value, vec![json!(key)], &mut issues)
        }
    }
    let detail = serde_json::to_string_pretty(&issues).unwrap();
    format!("MCP error -32602: Input validation error: Invalid arguments for tool {name}: {detail}")
}
