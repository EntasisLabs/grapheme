use serde_json::{Value as JsonValue, json};

pub fn parse(args: &JsonValue) -> JsonValue {
    let text = arg_text(args, "text");
    match serde_json::from_str::<JsonValue>(&text) {
        Ok(value) => value,
        Err(err) => json!({ "error": format!("json parse failed: {err}") }),
    }
}

/// Serializes a JSON value (explicit `value` or piped `__input`) to a JSON string.
///
/// Set `pretty: true` for indented output.
pub fn stringify(args: &JsonValue) -> JsonValue {
    let value = args
        .get("value")
        .or_else(|| args.get("__input"))
        .unwrap_or(&JsonValue::Null);
    let pretty = args
        .get("pretty")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);

    let serialized = if pretty {
        serde_json::to_string_pretty(value)
    } else {
        serde_json::to_string(value)
    };

    match serialized {
        Ok(text) => json!({ "text": text }),
        Err(err) => json!({ "error": format!("json stringify failed: {err}") }),
    }
}

fn arg_text(args: &JsonValue, key: &str) -> String {
    if let Some(s) = args.get(key).and_then(|v| v.as_str()) {
        return s.to_owned();
    }
    if let Some(piped) = args.get("__input") {
        if let Some(s) = piped.as_str() {
            return s.to_owned();
        }
        if let Some(obj) = piped.as_object() {
            for field in ["text", "body", "message"] {
                if let Some(s) = obj.get(field).and_then(|v| v.as_str()) {
                    return s.to_owned();
                }
            }
        }
    }
    String::new()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stringify_compact_and_pretty() {
        let compact = stringify(&json!({ "value": { "a": 1, "b": true } }));
        assert_eq!(compact["text"], json!("{\"a\":1,\"b\":true}"));

        let piped = stringify(&json!({ "__input": [1, 2, 3] }));
        assert_eq!(piped["text"], json!("[1,2,3]"));

        let pretty = stringify(&json!({ "value": { "ok": true }, "pretty": true }));
        assert_eq!(pretty["text"], json!("{\n  \"ok\": true\n}"));
    }

    #[test]
    fn parse_accepts_direct_string_and_piped_text_or_body_object() {
        assert_eq!(parse(&json!({ "__input": "{\"ok\":true}" })), json!({ "ok": true }));
        assert_eq!(
            parse(&json!({ "__input": { "body": "{\"count\":3}", "status": 200 } })),
            json!({ "count": 3 })
        );
        assert_eq!(
            parse(&json!({ "__input": { "text": "[1,2]" } })),
            json!([1, 2])
        );
    }
}
