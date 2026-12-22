use serde_json::{json, Value as JsonValue};

pub fn to_json(args: &JsonValue) -> JsonValue {
    let text = arg_text(args, "text");
    match serde_yaml::from_str::<serde_yaml::Value>(&text) {
        Ok(value) => match serde_json::to_value(value) {
            Ok(json) => json,
            Err(err) => json!({ "error": format!("yaml conversion failed: {err}") }),
        },
        Err(err) => json!({ "error": format!("yaml parse failed: {err}") }),
    }
}

pub fn stringify(args: &JsonValue) -> JsonValue {
    let value = args
        .get("value")
        .or_else(|| args.get("data"))
        .or_else(|| args.get("__input"))
        .unwrap_or(&JsonValue::Null);
    match serde_yaml::to_string(value) {
        Ok(text) => json!({ "text": text }),
        Err(err) => json!({ "error": format!("yaml stringify failed: {err}") }),
    }
}

fn arg_text(args: &JsonValue, key: &str) -> String {
    args.get(key)
        .and_then(|v| v.as_str())
        .map(ToOwned::to_owned)
        .or_else(|| {
            args.get("__input")
                .and_then(|v| v.as_str())
                .map(ToOwned::to_owned)
        })
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn stringify_roundtrips_with_to_json() {
        let input = json!({
            "service": "loki",
            "retries": 3,
            "tags": ["prod", "logs"]
        });
        let out = stringify(&json!({ "value": input }));
        assert!(out.get("error").is_none(), "{out}");
        let text = out["text"].as_str().expect("yaml text");
        let parsed = to_json(&json!({ "text": text }));
        assert_eq!(parsed, input);
    }
}
