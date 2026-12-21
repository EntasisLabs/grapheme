//! URL percent-encoding, query string, and URL builder/parser helpers (`url.*`).
//!
//! Pure-Rust with zero external dependencies so `url.*` works identically on
//! native hosts and WebAssembly targets (`wasm32-wasip1`, `wasm32-unknown-unknown`).

use serde_json::{Map, Value as JsonValue, json};
use std::collections::BTreeMap;

/// Percent-encodes text according to RFC 3986.
///
/// When `component` is true (default), encodes every byte except unreserved
/// characters (`A-Z a-z 0-9 - . _ ~`). When `component` is false, preserves
/// URL structural characters (`/ : ? # [ ] @ ! $ & ' ( ) * + , ; =`).
pub fn encode(args: &JsonValue) -> JsonValue {
    let text = arg_text(args, &["text", "value"]);
    let component = args
        .get("component")
        .and_then(|v| v.as_bool())
        .unwrap_or(true);
    let encoded = if component {
        percent_encode_component(&text)
    } else {
        percent_encode_uri(&text)
    };
    json!({ "text": encoded })
}

/// Decodes a percent-encoded string (`%XX` UTF-8 sequences).
///
/// Set `plus_as_space: true` to decode `+` as a space (for form/query strings).
pub fn decode(args: &JsonValue) -> JsonValue {
    let text = arg_text(args, &["text", "value"]);
    let plus_as_space = args
        .get("plus_as_space")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    match percent_decode(&text, plus_as_space) {
        Ok(decoded) => json!({ "text": decoded }),
        Err(err) => json!({ "error": err }),
    }
}

/// Serializes an object of parameters into a deterministic RFC 3986 query string.
pub fn query_stringify(args: &JsonValue) -> JsonValue {
    let params = args
        .get("params")
        .and_then(|v| v.as_object())
        .or_else(|| args.get("__input").and_then(|v| v.as_object()));

    let Some(params) = params else {
        return json!({ "error": "url.query_stringify requires a 'params' object or piped object" });
    };

    json!({ "query": encode_query_params(params) })
}

/// Parses a URL query string (with or without a leading `?`) into a `params` object.
pub fn query_parse(args: &JsonValue) -> JsonValue {
    let raw = arg_text(args, &["query", "text", "value"]);
    match parse_query_params(&raw) {
        Ok(params) => json!({ "params": params }),
        Err(err) => json!({ "error": err }),
    }
}

/// Builds a URL from a `base` (or `url`), optional `path`, `params` object, and `fragment`.
pub fn build(args: &JsonValue) -> JsonValue {
    let mut base = arg_text(args, &["base", "url"]);
    if base.is_empty() {
        return json!({ "error": "url.build requires a 'base' or 'url' string" });
    }

    if let Some(path) = args.get("path").and_then(|v| v.as_str())
        && !path.is_empty()
    {
        base = join_url_path(&base, path);
    }

    if let Some(params) = args.get("params").and_then(|v| v.as_object()) {
        base = append_query_params(&base, params);
    }

    if let Some(fragment) = args.get("fragment").and_then(|v| v.as_str())
        && !fragment.is_empty()
    {
        let clean = fragment.strip_prefix('#').unwrap_or(fragment);
        if let Some((before_hash, _)) = base.split_once('#') {
            base = format!("{before_hash}#{clean}");
        } else {
            base.push('#');
            base.push_str(clean);
        }
    }

    json!({ "url": base })
}

/// Parses a URL string into `{ url, scheme, host, port, path, query, params, fragment }`.
pub fn parse(args: &JsonValue) -> JsonValue {
    let raw = arg_text(args, &["url", "text", "value"]);
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return json!({ "error": "url.parse requires a 'url' or 'text' string" });
    }

    let (without_frag, fragment) = match trimmed.split_once('#') {
        Some((before, frag)) => (before, Some(frag.to_string())),
        None => (trimmed, None),
    };

    let (without_query, query) = match without_frag.split_once('?') {
        Some((before, q)) => (before, Some(q.to_string())),
        None => (without_frag, None),
    };

    let (scheme, after_scheme) = match without_query.split_once("://") {
        Some((s, rest)) if !s.is_empty() => (Some(s.to_ascii_lowercase()), rest),
        _ => (None, without_query),
    };

    let (authority, path) = if scheme.is_some() {
        match after_scheme.find('/') {
            Some(idx) => (Some(&after_scheme[..idx]), &after_scheme[idx..]),
            None => (Some(after_scheme), ""),
        }
    } else {
        (None, after_scheme)
    };

    let (host, port) = match authority {
        Some(auth) if !auth.is_empty() => {
            // Strip optional userinfo (`user:pass@host:port`).
            let hostport = auth.rsplit_once('@').map(|(_, hp)| hp).unwrap_or(auth);
            if hostport.starts_with('[') {
                // IPv6 literal `[::1]:8080`.
                if let Some(end) = hostport.find(']') {
                    let h = &hostport[..=end];
                    let p = hostport[end + 1..]
                        .strip_prefix(':')
                        .and_then(|s| s.parse::<u16>().ok());
                    (Some(h.to_string()), p)
                } else {
                    (Some(hostport.to_string()), None)
                }
            } else if let Some((h, p_str)) = hostport.rsplit_once(':')
                && let Ok(p) = p_str.parse::<u16>()
            {
                (Some(h.to_string()), Some(p))
            } else {
                (Some(hostport.to_string()), None)
            }
        }
        _ => (None, None),
    };

    let params = match query.as_deref() {
        Some(q) => parse_query_params(q).unwrap_or_default(),
        None => Map::new(),
    };

    json!({
        "url": trimmed,
        "scheme": scheme,
        "host": host,
        "port": port,
        "path": path,
        "query": query,
        "params": params,
        "fragment": fragment,
    })
}

/// Appends percent-encoded `params` to `url`, preserving any existing query
/// string and `#fragment`.
pub(crate) fn append_query_params(url: &str, params: &Map<String, JsonValue>) -> String {
    let encoded = encode_query_params(params);
    if encoded.is_empty() {
        return url.to_string();
    }

    let (before_frag, frag) = match url.split_once('#') {
        Some((before, f)) => (before, Some(f)),
        None => (url, None),
    };

    let mut out = String::with_capacity(url.len() + encoded.len() + 1);
    out.push_str(before_frag);
    if before_frag.contains('?') {
        if !before_frag.ends_with('?') && !before_frag.ends_with('&') {
            out.push('&');
        }
    } else {
        out.push('?');
    }
    out.push_str(&encoded);
    if let Some(f) = frag {
        out.push('#');
        out.push_str(f);
    }
    out
}

/// Encodes an object of parameters using RFC 3986 percent-encoding (sorted keys,
/// `null` skipped, arrays expanded as repeated keys).
pub(crate) fn encode_query_params(params: &Map<String, JsonValue>) -> String {
    let sorted: BTreeMap<&str, &JsonValue> = params.iter().map(|(k, v)| (k.as_str(), v)).collect();

    let mut pairs = Vec::new();
    for (key, value) in sorted {
        let enc_key = percent_encode_component(key);
        match value {
            JsonValue::Null => {}
            JsonValue::Array(items) => {
                for item in items {
                    if item.is_null() {
                        continue;
                    }
                    let enc_val = percent_encode_component(&scalar_to_param_str(item));
                    pairs.push(format!("{enc_key}={enc_val}"));
                }
            }
            other => {
                let enc_val = percent_encode_component(&scalar_to_param_str(other));
                pairs.push(format!("{enc_key}={enc_val}"));
            }
        }
    }
    pairs.join("&")
}

/// Encodes form parameters (`application/x-www-form-urlencoded`).
#[cfg(feature = "http")]
pub(crate) fn encode_form_params(params: &Map<String, JsonValue>) -> String {
    encode_query_params(params)
}

fn scalar_to_param_str(value: &JsonValue) -> String {
    match value {
        JsonValue::String(s) => s.clone(),
        JsonValue::Number(n) => n.to_string(),
        JsonValue::Bool(b) => b.to_string(),
        JsonValue::Null => String::new(),
        other => serde_json::to_string(other).unwrap_or_default(),
    }
}

fn join_url_path(base: &str, path: &str) -> String {
    let (before_query, suffix) = match base.find(['?', '#']) {
        Some(idx) => (&base[..idx], &base[idx..]),
        None => (base, ""),
    };
    let clean_base = before_query.trim_end_matches('/');
    let clean_path = path.trim_start_matches('/');
    format!("{clean_base}/{clean_path}{suffix}")
}

fn is_unreserved(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~')
}

fn is_uri_reserved(b: u8) -> bool {
    matches!(
        b,
        b':' | b'/'
            | b'?'
            | b'#'
            | b'['
            | b']'
            | b'@'
            | b'!'
            | b'$'
            | b'&'
            | b'\''
            | b'('
            | b')'
            | b'*'
            | b'+'
            | b','
            | b';'
            | b'='
    )
}

pub(crate) fn percent_encode_component(input: &str) -> String {
    percent_encode_with(input, is_unreserved)
}

fn percent_encode_uri(input: &str) -> String {
    percent_encode_with(input, |b| is_unreserved(b) || is_uri_reserved(b))
}

fn percent_encode_with(input: &str, keep: fn(u8) -> bool) -> String {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let mut out = String::with_capacity(input.len());
    for &b in input.as_bytes() {
        if keep(b) {
            out.push(b as char);
        } else {
            out.push('%');
            out.push(HEX[(b >> 4) as usize] as char);
            out.push(HEX[(b & 0x0f) as usize] as char);
        }
    }
    out
}

fn percent_decode(input: &str, plus_as_space: bool) -> Result<String, String> {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'+' if plus_as_space => {
                out.push(b' ');
                i += 1;
            }
            b'%' => {
                if i + 2 >= bytes.len() {
                    return Err(format!("truncated percent-escape at byte {i}"));
                }
                let hi = hex_nibble(bytes[i + 1])
                    .ok_or_else(|| format!("invalid percent-escape at byte {i}"))?;
                let lo = hex_nibble(bytes[i + 2])
                    .ok_or_else(|| format!("invalid percent-escape at byte {i}"))?;
                out.push((hi << 4) | lo);
                i += 3;
            }
            b => {
                out.push(b);
                i += 1;
            }
        }
    }
    String::from_utf8(out).map_err(|e| format!("decoded bytes are not valid UTF-8: {e}"))
}

fn hex_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

fn parse_query_params(raw: &str) -> Result<Map<String, JsonValue>, String> {
    let trimmed = raw.trim().strip_prefix('?').unwrap_or(raw.trim());
    let mut out = Map::new();
    if trimmed.is_empty() {
        return Ok(out);
    }

    for part in trimmed.split('&') {
        if part.is_empty() {
            continue;
        }
        let (raw_k, raw_v) = match part.split_once('=') {
            Some((k, v)) => (k, v),
            None => (part, ""),
        };
        let key = percent_decode(raw_k, true)?;
        let val = percent_decode(raw_v, true)?;

        match out.get_mut(&key) {
            None => {
                out.insert(key, JsonValue::String(val));
            }
            Some(JsonValue::Array(arr)) => {
                arr.push(JsonValue::String(val));
            }
            Some(existing) => {
                let prev = existing.take();
                *existing = JsonValue::Array(vec![prev, JsonValue::String(val)]);
            }
        }
    }
    Ok(out)
}

fn arg_text(args: &JsonValue, keys: &[&str]) -> String {
    for key in keys {
        if let Some(s) = args.get(*key).and_then(|v| v.as_str()) {
            return s.to_string();
        }
    }
    if let Some(piped) = args.get("__input") {
        if let Some(s) = piped.as_str() {
            return s.to_string();
        }
        if let Some(obj) = piped.as_object() {
            for key in ["url", "query", "text", "value"] {
                if let Some(s) = obj.get(key).and_then(|v| v.as_str()) {
                    return s.to_string();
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
    fn encode_and_decode_round_trip_logql() {
        let logql = r#"{app="api", env=~"prod.*"} |= "error""#;
        let encoded = encode(&json!({ "text": logql }));
        let enc_str = encoded["text"].as_str().expect("encoded string");
        assert!(!enc_str.contains(' '));
        assert!(!enc_str.contains('{'));
        assert!(!enc_str.contains('"'));

        let decoded = decode(&json!({ "text": enc_str }));
        assert_eq!(decoded["text"], json!(logql));
    }

    #[test]
    fn query_stringify_and_parse_handle_scalars_arrays_and_nulls() {
        let qs = query_stringify(&json!({
            "params": {
                "query": r#"{app="api"}"#,
                "limit": 100,
                "since": "15m",
                "ignored": null,
                "tag": ["a", "b"]
            }
        }));
        assert_eq!(
            qs["query"],
            json!("limit=100&query=%7Bapp%3D%22api%22%7D&since=15m&tag=a&tag=b")
        );

        let parsed = query_parse(&json!({ "query": qs["query"] }));
        assert_eq!(parsed["params"]["limit"], json!("100"));
        assert_eq!(parsed["params"]["query"], json!(r#"{app="api"}"#));
        assert_eq!(parsed["params"]["tag"], json!(["a", "b"]));
    }

    #[test]
    fn build_and_parse_preserve_existing_query_and_fragment() {
        let built = build(&json!({
            "base": "https://loki.internal:3100/",
            "path": "/loki/api/v1/query_range",
            "params": {
                "query": "{job=\"varlogs\"}",
                "limit": 50
            },
            "fragment": "top"
        }));
        assert_eq!(
            built["url"],
            json!(
                "https://loki.internal:3100/loki/api/v1/query_range?limit=50&query=%7Bjob%3D%22varlogs%22%7D#top"
            )
        );

        let parsed = parse(&json!({ "url": built["url"] }));
        assert_eq!(parsed["scheme"], json!("https"));
        assert_eq!(parsed["host"], json!("loki.internal"));
        assert_eq!(parsed["port"], json!(3100));
        assert_eq!(parsed["path"], json!("/loki/api/v1/query_range"));
        assert_eq!(parsed["params"]["limit"], json!("50"));
        assert_eq!(parsed["params"]["query"], json!("{job=\"varlogs\"}"));
        assert_eq!(parsed["fragment"], json!("top"));
    }
}
