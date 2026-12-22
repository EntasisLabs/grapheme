//! Regular expression matching, extraction, replacement, and splitting (`regex.*`).
//!
//! Backed by Rust's linear-time `regex` engine (immune to catastrophic
//! backtracking) across native and WebAssembly targets.

use regex::Regex;
use serde_json::{Map, Value as JsonValue, json};

/// Returns `{ matched: bool }` indicating whether `pattern` matches `text`.
pub fn test(args: &JsonValue) -> JsonValue {
    let re = match compile_pattern(args) {
        Ok(r) => r,
        Err(err) => return json!({ "error": err }),
    };
    let text = arg_text(args);
    json!({ "matched": re.is_match(&text) })
}

/// Finds the first match of `pattern` in `text`, returning match bounds,
/// positional capture `groups`, and `named` capture groups.
pub fn find(args: &JsonValue) -> JsonValue {
    let re = match compile_pattern(args) {
        Ok(r) => r,
        Err(err) => return json!({ "error": err }),
    };
    let text = arg_text(args);
    let Some(caps) = re.captures(&text) else {
        return json!({
            "matched": false,
            "text": JsonValue::Null,
            "start": JsonValue::Null,
            "end": JsonValue::Null,
            "groups": [],
            "named": {},
        });
    };

    let full = caps.get(0);
    let (groups, named) = extract_captures(&re, &caps);
    json!({
        "matched": true,
        "text": full.map(|m| m.as_str()),
        "start": full.map(|m| m.start()),
        "end": full.map(|m| m.end()),
        "groups": groups,
        "named": named,
    })
}

/// Finds all non-overlapping matches of `pattern` in `text` (optionally capped
/// by `limit`).
pub fn find_all(args: &JsonValue) -> JsonValue {
    let re = match compile_pattern(args) {
        Ok(r) => r,
        Err(err) => return json!({ "error": err }),
    };
    let text = arg_text(args);
    let limit = args
        .get("limit")
        .and_then(|v| v.as_u64())
        .map(|n| n as usize);

    let mut matches = Vec::new();
    for caps in re.captures_iter(&text) {
        if let Some(max) = limit
            && matches.len() >= max
        {
            break;
        }
        let full = caps.get(0);
        let (groups, named) = extract_captures(&re, &caps);
        matches.push(json!({
            "text": full.map(|m| m.as_str()),
            "start": full.map(|m| m.start()),
            "end": full.map(|m| m.end()),
            "groups": groups,
            "named": named,
        }));
    }

    json!({
        "count": matches.len(),
        "matches": matches,
    })
}

/// Replaces matches of `pattern` in `text` with `to` (supports `$1` / `$name`
/// capture expansion). Replaces all occurrences by default (`all: true`).
pub fn replace(args: &JsonValue) -> JsonValue {
    let re = match compile_pattern(args) {
        Ok(r) => r,
        Err(err) => return json!({ "error": err }),
    };
    let Some(to) = args.get("to").and_then(|v| v.as_str()) else {
        return json!({ "error": "regex.replace requires a 'to' string" });
    };
    let text = arg_text(args);
    let all = args.get("all").and_then(|v| v.as_bool()).unwrap_or(true);
    let replaced = re.is_match(&text);
    let result = if all {
        re.replace_all(&text, to).into_owned()
    } else {
        re.replace(&text, to).into_owned()
    };

    json!({
        "text": result,
        "replaced": replaced,
    })
}

/// Splits `text` by matches of `pattern` (optionally capped to `limit` pieces).
pub fn split(args: &JsonValue) -> JsonValue {
    let re = match compile_pattern(args) {
        Ok(r) => r,
        Err(err) => return json!({ "error": err }),
    };
    let text = arg_text(args);
    let parts: Vec<JsonValue> = match args.get("limit").and_then(|v| v.as_u64()) {
        Some(limit) => re
            .splitn(&text, limit as usize)
            .map(|s| JsonValue::String(s.to_string()))
            .collect(),
        None => re
            .split(&text)
            .map(|s| JsonValue::String(s.to_string()))
            .collect(),
    };
    JsonValue::Array(parts)
}

fn compile_pattern(args: &JsonValue) -> Result<Regex, String> {
    let Some(pattern) = args.get("pattern").and_then(|v| v.as_str()) else {
        return Err("missing required 'pattern' string".to_string());
    };
    Regex::new(pattern).map_err(|err| format!("invalid regex pattern '{pattern}': {err}"))
}

fn arg_text(args: &JsonValue) -> String {
    args.get("text")
        .and_then(|v| v.as_str())
        .map(ToOwned::to_owned)
        .or_else(|| {
            args.get("__input").and_then(|v| {
                v.as_str().map(ToOwned::to_owned).or_else(|| {
                    v.as_object()
                        .and_then(|obj| {
                            obj.get("text")
                                .or_else(|| obj.get("body"))
                                .or_else(|| obj.get("value"))
                        })
                        .and_then(|s| s.as_str())
                        .map(ToOwned::to_owned)
                })
            })
        })
        .unwrap_or_default()
}

fn extract_captures(
    re: &Regex,
    caps: &regex::Captures<'_>,
) -> (Vec<JsonValue>, Map<String, JsonValue>) {
    let mut groups = Vec::new();
    for i in 1..caps.len() {
        match caps.get(i) {
            Some(m) => groups.push(JsonValue::String(m.as_str().to_string())),
            None => groups.push(JsonValue::Null),
        }
    }

    let mut named = Map::new();
    for name in re.capture_names().flatten() {
        match caps.name(name) {
            Some(m) => {
                named.insert(name.to_string(), JsonValue::String(m.as_str().to_string()));
            }
            None => {
                named.insert(name.to_string(), JsonValue::Null);
            }
        }
    }

    (groups, named)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_and_find_extract_positional_and_named_groups() {
        let line = "2026-12-21 level=error service=billing status=503 msg=timeout";
        assert_eq!(
            test(&json!({ "text": line, "pattern": r"level=error" })),
            json!({ "matched": true })
        );

        let found = find(&json!({
            "text": line,
            "pattern": r"service=(?P<svc>\w+)\s+status=(?P<code>\d+)"
        }));
        assert_eq!(found["matched"], json!(true));
        assert_eq!(found["groups"], json!(["billing", "503"]));
        assert_eq!(found["named"]["svc"], json!("billing"));
        assert_eq!(found["named"]["code"], json!("503"));
    }

    #[test]
    fn find_all_replace_and_split_work_on_log_text() {
        let all = find_all(&json!({
            "text": "ids: #12, #345, #6789",
            "pattern": r"#(\d+)",
            "limit": 2
        }));
        assert_eq!(all["count"], json!(2));
        assert_eq!(all["matches"][0]["groups"], json!(["12"]));
        assert_eq!(all["matches"][1]["groups"], json!(["345"]));

        let replaced = replace(&json!({
            "text": "token=abc123 token=xyz789",
            "pattern": r"token=\w+",
            "to": "token=REDACTED"
        }));
        assert_eq!(replaced["text"], json!("token=REDACTED token=REDACTED"));
        assert_eq!(replaced["replaced"], json!(true));

        let first_only = replace(&json!({
            "text": "a1 b2 c3",
            "pattern": r"\d",
            "to": "X",
            "all": false
        }));
        assert_eq!(first_only["text"], json!("aX b2 c3"));

        let parts = split(&json!({
            "text": "alpha   beta\tgamma",
            "pattern": r"\s+"
        }));
        assert_eq!(parts, json!(["alpha", "beta", "gamma"]));
    }

    #[test]
    fn invalid_pattern_returns_structured_error() {
        let out = test(&json!({ "text": "hello", "pattern": "[unclosed" }));
        assert!(out["error"].as_str().unwrap().contains("invalid regex"));
    }
}
