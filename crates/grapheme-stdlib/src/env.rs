//! Policy-gated environment variable access (`env.*`).
//!
//! Runtime policy enforcement (`PolicyGuard::check_env_var` / `check_env_list`)
//! runs before dispatch in `grapheme-runtime`. Compiles cleanly on native hosts
//! as well as `wasm32-wasip1` and `wasm32-unknown-unknown`.

use serde_json::{Map, Value as JsonValue, json};
use std::collections::BTreeMap;

/// Reads an environment variable by `name`, falling back to `default` (or null)
/// when unset.
pub fn get(args: &JsonValue) -> JsonValue {
    let Some(name) = arg_str(args, "name") else {
        return json!({
            "name": "",
            "value": JsonValue::Null,
            "present": false,
            "error": "env.get requires 'name'",
        });
    };

    match std::env::var(&name) {
        Ok(value) => json!({
            "name": name,
            "value": value,
            "present": true,
        }),
        Err(_) => {
            let fallback = args
                .get("default")
                .and_then(|v| v.as_str())
                .map(|s| JsonValue::String(s.to_string()))
                .unwrap_or(JsonValue::Null);
            json!({
                "name": name,
                "value": fallback,
                "present": false,
            })
        }
    }
}

/// Reads a required environment variable by `name`, returning `ok: false` and a
/// structured `error` when unset (or empty unless `allow_empty: true`).
pub fn require(args: &JsonValue) -> JsonValue {
    let Some(name) = arg_str(args, "name") else {
        return json!({
            "ok": false,
            "name": "",
            "value": JsonValue::Null,
            "error": "env.require requires 'name'",
        });
    };

    let allow_empty = args
        .get("allow_empty")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);

    match std::env::var(&name) {
        Ok(value) if allow_empty || !value.is_empty() => json!({
            "ok": true,
            "name": name,
            "value": value,
        }),
        Ok(_) => json!({
            "ok": false,
            "name": name,
            "value": JsonValue::Null,
            "error": format!("required environment variable '{name}' is empty"),
        }),
        Err(_) => json!({
            "ok": false,
            "name": name,
            "value": JsonValue::Null,
            "error": format!("missing required environment variable '{name}'"),
        }),
    }
}

/// Reports whether an environment variable `name` is currently set.
pub fn has(args: &JsonValue) -> JsonValue {
    let name = arg_str(args, "name").unwrap_or_default();
    let present = !name.is_empty() && std::env::var_os(&name).is_some();
    json!({
        "name": name,
        "present": present,
    })
}

/// Lists environment variables (optionally filtered by `prefix`) in deterministic
/// lexicographic order.
pub fn list(args: &JsonValue) -> JsonValue {
    let prefix = args.get("prefix").and_then(|v| v.as_str()).unwrap_or("");
    let mut sorted = BTreeMap::new();
    for (k, v) in std::env::vars() {
        if prefix.is_empty() || k.starts_with(prefix) {
            sorted.insert(k, v);
        }
    }

    let keys: Vec<JsonValue> = sorted
        .keys()
        .map(|k| JsonValue::String(k.clone()))
        .collect();
    let mut vars = Map::new();
    for (k, v) in sorted {
        vars.insert(k, JsonValue::String(v));
    }
    let count = keys.len();

    json!({
        "vars": JsonValue::Object(vars),
        "keys": JsonValue::Array(keys),
        "count": count,
    })
}

fn arg_str(args: &JsonValue, key: &str) -> Option<String> {
    args.get(key)
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
        .or_else(|| {
            args.get("__input")
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty())
                .map(ToOwned::to_owned)
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn get_and_has_read_existing_and_missing_vars() {
        let missing_name = "GRAPHEME_STDLIB_ENV_TEST_MISSING_9F3A";
        let out = get(&json!({ "name": missing_name, "default": "fallback" }));
        assert_eq!(out["present"], false);
        assert_eq!(out["value"], "fallback");

        let out_no_default = get(&json!({ "name": missing_name }));
        assert_eq!(out_no_default["present"], false);
        assert!(out_no_default["value"].is_null());

        let has_missing = has(&json!({ "name": missing_name }));
        assert_eq!(has_missing["present"], false);

        // PATH is present on Linux, macOS, and Windows.
        let path_out = get(&json!({ "name": "PATH" }));
        assert_eq!(path_out["present"], true);
        assert!(path_out["value"].as_str().is_some());

        let has_path = has(&json!({ "name": "PATH" }));
        assert_eq!(has_path["present"], true);
    }

    #[test]
    fn require_errors_when_missing_and_succeeds_when_present() {
        let missing = require(&json!({ "name": "GRAPHEME_STDLIB_ENV_TEST_MISSING_9F3A" }));
        assert_eq!(missing["ok"], false);
        assert!(
            missing["error"]
                .as_str()
                .unwrap_or("")
                .contains("missing required environment variable")
        );

        let present = require(&json!({ "name": "PATH" }));
        assert_eq!(present["ok"], true);
        assert!(present["value"].as_str().is_some());
    }

    #[test]
    fn list_filters_by_prefix_deterministically() {
        let out = list(&json!({ "prefix": "GRAPHEME_STDLIB_NO_SUCH_PREFIX_9F3A_" }));
        assert_eq!(out["count"], 0);
        assert_eq!(out["keys"], json!([]));
        assert_eq!(out["vars"], json!({}));

        let all = list(&json!({}));
        let keys = all["keys"].as_array().expect("keys array");
        assert_eq!(all["count"].as_u64(), Some(keys.len() as u64));
        let mut sorted_keys = keys
            .iter()
            .filter_map(|v| v.as_str())
            .map(ToOwned::to_owned)
            .collect::<Vec<_>>();
        let original = sorted_keys.clone();
        sorted_keys.sort();
        assert_eq!(original, sorted_keys);
    }
}
