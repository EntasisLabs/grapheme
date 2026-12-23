//! Evaluation of pure value expressions carried in MIR args.
//!
//! The compiler lowers `$a + 1`, `$x == done`, `if c then a else b` and friends
//! to `{"$expr": {"op": "+", "args": [..]}}`. Runtimes resolve each operand in
//! their own scope and call [`evaluate`].
//!
//! - `false` and `null` are falsy; every other value is truthy.
//! - `&&` and `||` short-circuit and return booleans.
//! - `Int op Int` stays `Int`; `/` truncates toward zero. Mixing `Int` and
//!   `Float` gives `Float`. `+` also joins two strings.
//! - `==`/`!=` compare numbers by value (`1 == 1.0`) and everything else
//!   structurally. `<`, `<=`, `>`, `>=` order two numbers or two strings.
//!
//! Integer overflow, division by zero and operand type mismatches evaluate to
//! an error value (`{"$expr_error": ".."}`) that propagates through enclosing
//! expressions. Runtimes check resolved step args with [`first_error`] and fail
//! the step.

use serde_json::{Map, Value as JsonValue};
use std::cmp::Ordering;

pub const EXPR_KEY: &str = "$expr";
pub const EXPR_ERROR_KEY: &str = "$expr_error";

fn error(message: String) -> JsonValue {
    let mut map = Map::new();
    map.insert(EXPR_ERROR_KEY.to_string(), JsonValue::String(message));
    JsonValue::Object(map)
}

fn error_message(value: &JsonValue) -> Option<&str> {
    let map = value.as_object()?;
    if map.len() != 1 {
        return None;
    }
    map.get(EXPR_ERROR_KEY)?.as_str()
}

/// Selects a dotted path. A final `count` segment on a list or string that
/// has no such key yields its length (RFC-0007 B.3).
pub fn select_path(root: &JsonValue, path: &str) -> Option<JsonValue> {
    let mut current = root;
    let mut segments = path.split('.').peekable();
    while let Some(segment) = segments.next() {
        if segment.is_empty() {
            return None;
        }
        if let Some(next) = current.as_object().and_then(|map| map.get(segment)) {
            current = next;
            continue;
        }
        if segment == "count" && segments.peek().is_none() {
            return match current {
                JsonValue::Array(items) => Some(JsonValue::from(items.len())),
                JsonValue::String(text) => Some(JsonValue::from(text.chars().count())),
                _ => None,
            };
        }
        return None;
    }
    Some(current.clone())
}

/// The first expression error inside resolved args, if any.
pub fn first_error(value: &JsonValue) -> Option<&str> {
    if let Some(message) = error_message(value) {
        return Some(message);
    }
    match value {
        JsonValue::Object(map) => map.values().find_map(first_error),
        JsonValue::Array(items) => items.iter().find_map(first_error),
        _ => None,
    }
}

fn type_name(value: &JsonValue) -> &'static str {
    match value {
        JsonValue::Null => "None",
        JsonValue::Bool(_) => "Bool",
        JsonValue::Number(n) if n.is_f64() => "Float",
        JsonValue::Number(_) => "Int",
        JsonValue::String(_) => "String",
        JsonValue::Array(_) => "List",
        JsonValue::Object(_) => "Object",
    }
}

fn mismatch(op: &str, left: &JsonValue, right: &JsonValue) -> JsonValue {
    error(format!(
        "cannot apply '{op}' to {} and {}",
        type_name(left),
        type_name(right)
    ))
}

/// The `(op, args)` of a `{"$expr": ..}` object, if `map` is one.
pub fn expr_parts(map: &Map<String, JsonValue>) -> Option<(&str, &[JsonValue])> {
    if map.len() != 1 {
        return None;
    }
    let expr = map.get(EXPR_KEY)?.as_object()?;
    let op = expr.get("op")?.as_str()?;
    let args = expr.get("args")?.as_array()?;
    Some((op, args.as_slice()))
}

/// Evaluates `op` over unresolved `args`, resolving operands lazily through
/// `resolve` so `&&`, `||`, `??` and `if` only evaluate the branches they need.
pub fn evaluate(
    op: &str,
    args: &[JsonValue],
    mut resolve: impl FnMut(&JsonValue) -> JsonValue,
) -> JsonValue {
    let mut arg = |index: usize| args.get(index).map(&mut resolve).unwrap_or(JsonValue::Null);
    macro_rules! operand {
        ($index:expr) => {{
            let value = arg($index);
            if error_message(&value).is_some() {
                return value;
            }
            value
        }};
    }
    match op {
        "if" => {
            if truthy(&operand!(0)) {
                arg(1)
            } else {
                arg(2)
            }
        }
        "??" => {
            let left = operand!(0);
            if matches!(left, JsonValue::Null) {
                arg(1)
            } else {
                left
            }
        }
        "&&" => JsonValue::Bool(truthy(&operand!(0)) && truthy(&operand!(1))),
        "||" => JsonValue::Bool(truthy(&operand!(0)) || truthy(&operand!(1))),
        "!" => JsonValue::Bool(!truthy(&operand!(0))),
        "neg" => negate(&operand!(0)),
        "map.from" => {
            let mut pairs = Vec::with_capacity(args.len() / 2);
            let mut all_strings = true;
            let mut i = 0;
            while i + 1 < args.len() {
                let k = operand!(i);
                let v = operand!(i + 1);
                if !k.is_string() {
                    all_strings = false;
                }
                pairs.push((k, v));
                i += 2;
            }
            if all_strings {
                let mut sorted: std::collections::BTreeMap<String, JsonValue> =
                    std::collections::BTreeMap::new();
                for (k, v) in pairs {
                    sorted.insert(k.as_str().unwrap_or_default().to_string(), v);
                }
                let mut map = Map::new();
                for (k, v) in sorted {
                    map.insert(k, v);
                }
                JsonValue::Object(map)
            } else {
                let mut sorted: std::collections::BTreeMap<String, (JsonValue, JsonValue)> =
                    std::collections::BTreeMap::new();
                for (k, v) in pairs {
                    sorted.insert(json_key_sort(&k), (k, v));
                }
                JsonValue::Array(
                    sorted
                        .into_values()
                        .map(|(k, v)| JsonValue::Array(vec![k, v]))
                        .collect(),
                )
            }
        }
        "set.from" => {
            let mut sorted: std::collections::BTreeMap<String, JsonValue> =
                std::collections::BTreeMap::new();
            for i in 0..args.len() {
                let item = operand!(i);
                sorted.insert(json_key_sort(&item), item);
            }
            JsonValue::Array(sorted.into_values().collect())
        }
        "tuple.from" => {
            let mut items = Vec::with_capacity(args.len());
            for i in 0..args.len() {
                items.push(operand!(i));
            }
            JsonValue::Array(items)
        }
        "tuple.get" => {
            let tup = operand!(0);
            let idx = operand!(1);
            match (tup.as_array(), idx.as_u64()) {
                (Some(items), Some(i)) => items
                    .get(i as usize)
                    .cloned()
                    .unwrap_or_else(|| {
                        error(format!(
                            "tuple index '.{i}' out of bounds (len {})",
                            items.len()
                        ))
                    }),
                _ => error("tuple.get expects (Tuple, Int)".to_string()),
            }
        }
        "variant.unit" => {
            let _enum_name = operand!(0);
            let tag = operand!(1);
            serde_json::json!({ "$variant": tag })
        }
        "variant.tuple" => {
            let _enum_name = operand!(0);
            let tag = operand!(1);
            let mut vals = Vec::with_capacity(args.len().saturating_sub(2));
            for i in 2..args.len() {
                vals.push(operand!(i));
            }
            serde_json::json!({ "$variant": tag, "$values": vals })
        }
        "variant.record" => {
            let _enum_name = operand!(0);
            let tag = operand!(1);
            let mut map = Map::new();
            map.insert("$variant".to_string(), tag);
            let mut i = 2;
            while i + 1 < args.len() {
                let k = operand!(i);
                let v = operand!(i + 1);
                if let Some(ks) = k.as_str() {
                    map.insert(ks.to_string(), v);
                }
                i += 2;
            }
            JsonValue::Object(map)
        }
        "method" => {
            let receiver = operand!(0);
            let method_val = operand!(1);
            let Some(method) = method_val.as_str() else {
                return error("method name must be a string".to_string());
            };
            let mut method_args = Vec::with_capacity(args.len().saturating_sub(2));
            for i in 2..args.len() {
                method_args.push(operand!(i));
            }
            eval_json_method(&receiver, method, &method_args)
        }
        op if is_slice3_builtin_op(op) => {
            let mut vals = Vec::with_capacity(args.len());
            for i in 0..args.len() {
                vals.push(operand!(i));
            }
            eval_builtin_op(op, &vals)
                .unwrap_or_else(|| error(format!("unknown builtin op '{op}'")))
        }
        _ => {
            let left = operand!(0);
            let right = operand!(1);
            binary(op, &left, &right)
        }
    }
}

pub fn is_slice3_builtin_op(op: &str) -> bool {
    op.starts_with("char.") || op.starts_with("bytes.") || op.starts_with("str.")
}

pub fn encode_bytes_base64(input: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    let mut i = 0;
    while i + 3 <= input.len() {
        let n = ((input[i] as u32) << 16) | ((input[i + 1] as u32) << 8) | (input[i + 2] as u32);
        out.push(TABLE[((n >> 18) & 0x3f) as usize] as char);
        out.push(TABLE[((n >> 12) & 0x3f) as usize] as char);
        out.push(TABLE[((n >> 6) & 0x3f) as usize] as char);
        out.push(TABLE[(n & 0x3f) as usize] as char);
        i += 3;
    }
    let rem = input.len() - i;
    if rem == 1 {
        let n = (input[i] as u32) << 16;
        out.push(TABLE[((n >> 18) & 0x3f) as usize] as char);
        out.push(TABLE[((n >> 12) & 0x3f) as usize] as char);
        out.push('=');
        out.push('=');
    } else if rem == 2 {
        let n = ((input[i] as u32) << 16) | ((input[i + 1] as u32) << 8);
        out.push(TABLE[((n >> 18) & 0x3f) as usize] as char);
        out.push(TABLE[((n >> 12) & 0x3f) as usize] as char);
        out.push(TABLE[((n >> 6) & 0x3f) as usize] as char);
        out.push('=');
    }
    out
}

pub fn decode_bytes_base64(input: &str) -> Result<Vec<u8>, String> {
    let cleaned: Vec<u8> = input.bytes().filter(|b| !b.is_ascii_whitespace()).collect();
    if cleaned.is_empty() {
        return Ok(Vec::new());
    }
    let stripped = cleaned
        .strip_suffix(b"==")
        .or_else(|| cleaned.strip_suffix(b"="))
        .unwrap_or(&cleaned);
    if stripped.len() % 4 == 1 {
        return Err("invalid base64 length".to_string());
    }
    let mut out = Vec::with_capacity((stripped.len() * 3) / 4);
    let mut buf: u32 = 0;
    let mut bits: u32 = 0;
    for &b in stripped {
        let val = match b {
            b'A'..=b'Z' => (b - b'A') as u32,
            b'a'..=b'z' => (b - b'a' + 26) as u32,
            b'0'..=b'9' => (b - b'0' + 52) as u32,
            b'+' | b'-' => 62,
            b'/' | b'_' => 63,
            other => return Err(format!("invalid base64 character '{}'", other as char)),
        };
        buf = (buf << 6) | val;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push(((buf >> bits) & 0xff) as u8);
        }
    }
    Ok(out)
}

pub fn bytes_to_json(bytes: &[u8]) -> JsonValue {
    let mut map = Map::new();
    map.insert("$bytes".to_string(), JsonValue::String(encode_bytes_base64(bytes)));
    JsonValue::Object(map)
}

pub fn json_to_bytes(val: &JsonValue) -> Option<Vec<u8>> {
    let obj = val.as_object()?;
    if obj.len() != 1 {
        return None;
    }
    let b64 = obj.get("$bytes")?.as_str()?;
    decode_bytes_base64(b64).ok()
}

fn json_as_char(val: &JsonValue) -> Option<char> {
    let s = val.as_str()?;
    let mut chars = s.chars();
    let ch = chars.next()?;
    if chars.next().is_some() {
        None
    } else {
        Some(ch)
    }
}

pub fn eval_builtin_op(op: &str, args: &[JsonValue]) -> Option<JsonValue> {
    match op {
        "char.lit" => {
            let s = args.first().and_then(JsonValue::as_str)?;
            Some(JsonValue::String(s.to_string()))
        }
        "char.to_int" => {
            let Some(c) = args.first().and_then(json_as_char) else {
                return Some(error("char.to_int expects a Char".to_string()));
            };
            Some(JsonValue::from(c as u32))
        }
        "char.from_int" => {
            let Some(n) = args.first().and_then(JsonValue::as_i64) else {
                return Some(error("char.from_int expects an Int".to_string()));
            };
            if n < 0 {
                return Some(JsonValue::Null);
            }
            let Ok(code) = u32::try_from(n) else {
                return Some(JsonValue::Null);
            };
            Some(match char::from_u32(code) {
                Some(c) => JsonValue::String(c.to_string()),
                None => JsonValue::Null,
            })
        }
        "char.is_ascii_digit" => {
            let Some(c) = args.first().and_then(json_as_char) else {
                return Some(error("char.is_ascii_digit expects a Char".to_string()));
            };
            Some(JsonValue::Bool(c.is_ascii_digit()))
        }
        "char.is_ascii_alpha" => {
            let Some(c) = args.first().and_then(json_as_char) else {
                return Some(error("char.is_ascii_alpha expects a Char".to_string()));
            };
            Some(JsonValue::Bool(c.is_ascii_alphabetic()))
        }
        "char.is_ascii_alnum" => {
            let Some(c) = args.first().and_then(json_as_char) else {
                return Some(error("char.is_ascii_alnum expects a Char".to_string()));
            };
            Some(JsonValue::Bool(c.is_ascii_alphanumeric()))
        }
        "char.is_whitespace" => {
            let Some(c) = args.first().and_then(json_as_char) else {
                return Some(error("char.is_whitespace expects a Char".to_string()));
            };
            Some(JsonValue::Bool(c.is_whitespace()))
        }
        "char.to_string" => {
            let Some(c) = args.first().and_then(json_as_char) else {
                return Some(error("char.to_string expects a Char".to_string()));
            };
            Some(JsonValue::String(c.to_string()))
        }
        "bytes.empty" => Some(bytes_to_json(&[])),
        "bytes.from_utf8" => {
            let Some(s) = args.first().and_then(JsonValue::as_str) else {
                return Some(error("bytes.from_utf8 expects a String".to_string()));
            };
            Some(bytes_to_json(s.as_bytes()))
        }
        "bytes.to_utf8" => {
            let Some(b) = args.first().and_then(json_to_bytes) else {
                return Some(error("bytes.to_utf8 expects Bytes".to_string()));
            };
            Some(match String::from_utf8(b) {
                Ok(s) => JsonValue::String(s),
                Err(_) => JsonValue::Null,
            })
        }
        "bytes.from_list" => {
            let Some(items) = args.first().and_then(JsonValue::as_array) else {
                return Some(error("bytes.from_list expects [Int]".to_string()));
            };
            let mut out = Vec::with_capacity(items.len());
            for item in items {
                let Some(n) = item.as_i64() else {
                    return Some(JsonValue::Null);
                };
                if !(0..=255).contains(&n) {
                    return Some(JsonValue::Null);
                }
                out.push(n as u8);
            }
            Some(bytes_to_json(&out))
        }
        "bytes.len" => {
            let Some(b) = args.first().and_then(json_to_bytes) else {
                return Some(error("bytes.len expects Bytes".to_string()));
            };
            Some(JsonValue::from(b.len()))
        }
        "bytes.is_empty" => {
            let Some(b) = args.first().and_then(json_to_bytes) else {
                return Some(error("bytes.is_empty expects Bytes".to_string()));
            };
            Some(JsonValue::Bool(b.is_empty()))
        }
        "bytes.get" => {
            let Some(b) = args.first().and_then(json_to_bytes) else {
                return Some(error("bytes.get expects Bytes".to_string()));
            };
            let Some(idx) = args.get(1).and_then(JsonValue::as_i64) else {
                return Some(error("bytes.get expects Int index".to_string()));
            };
            if idx < 0 {
                return Some(JsonValue::Null);
            }
            Some(
                b.get(idx as usize)
                    .map(|byte| JsonValue::from(*byte))
                    .unwrap_or(JsonValue::Null),
            )
        }
        "bytes.slice" => {
            let Some(b) = args.first().and_then(json_to_bytes) else {
                return Some(error("bytes.slice expects Bytes".to_string()));
            };
            let Some(start) = args.get(1).and_then(JsonValue::as_i64) else {
                return Some(error("bytes.slice expects Int start".to_string()));
            };
            let Some(end) = args.get(2).and_then(JsonValue::as_i64) else {
                return Some(error("bytes.slice expects Int end".to_string()));
            };
            let len = b.len();
            let s = start.max(0).min(len as i64) as usize;
            let e = end.max(0).min(len as i64) as usize;
            if s >= e {
                Some(bytes_to_json(&[]))
            } else {
                Some(bytes_to_json(&b[s..e]))
            }
        }
        "bytes.concat" => {
            let Some(mut a) = args.first().and_then(json_to_bytes) else {
                return Some(error("bytes.concat expects Bytes".to_string()));
            };
            let Some(b) = args.get(1).and_then(json_to_bytes) else {
                return Some(error("bytes.concat expects Bytes".to_string()));
            };
            a.extend_from_slice(&b);
            Some(bytes_to_json(&a))
        }
        "str.len_bytes" => {
            let Some(s) = args.first().and_then(JsonValue::as_str) else {
                return Some(error("str.len_bytes expects String".to_string()));
            };
            Some(JsonValue::from(s.len()))
        }
        "str.byte_at" => {
            let Some(s) = args.first().and_then(JsonValue::as_str) else {
                return Some(error("str.byte_at expects String".to_string()));
            };
            let Some(offset) = args.get(1).and_then(JsonValue::as_i64) else {
                return Some(error("str.byte_at expects Int offset".to_string()));
            };
            if offset < 0 {
                return Some(JsonValue::Null);
            }
            Some(
                s.as_bytes()
                    .get(offset as usize)
                    .map(|byte| JsonValue::from(*byte))
                    .unwrap_or(JsonValue::Null),
            )
        }
        "str.char_at_byte" => {
            let Some(s) = args.first().and_then(JsonValue::as_str) else {
                return Some(error("str.char_at_byte expects String".to_string()));
            };
            let Some(offset) = args.get(1).and_then(JsonValue::as_i64) else {
                return Some(error("str.char_at_byte expects Int offset".to_string()));
            };
            if offset < 0 {
                return Some(JsonValue::Null);
            }
            let off = offset as usize;
            if off >= s.len() || !s.is_char_boundary(off) {
                return Some(JsonValue::Null);
            }
            Some(match s[off..].chars().next() {
                Some(c) => JsonValue::String(c.to_string()),
                None => JsonValue::Null,
            })
        }
        "str.next_char_offset" => {
            let Some(s) = args.first().and_then(JsonValue::as_str) else {
                return Some(error("str.next_char_offset expects String".to_string()));
            };
            let Some(offset) = args.get(1).and_then(JsonValue::as_i64) else {
                return Some(error("str.next_char_offset expects Int offset".to_string()));
            };
            if offset < 0 {
                return Some(JsonValue::Null);
            }
            let off = offset as usize;
            if off >= s.len() || !s.is_char_boundary(off) {
                return Some(JsonValue::Null);
            }
            Some(match s[off..].chars().next() {
                Some(c) => JsonValue::from(off + c.len_utf8()),
                None => JsonValue::Null,
            })
        }
        "str.slice_bytes" => {
            let Some(s) = args.first().and_then(JsonValue::as_str) else {
                return Some(error("str.slice_bytes expects String".to_string()));
            };
            let Some(start) = args.get(1).and_then(JsonValue::as_i64) else {
                return Some(error("str.slice_bytes expects Int start".to_string()));
            };
            let Some(end) = args.get(2).and_then(JsonValue::as_i64) else {
                return Some(error("str.slice_bytes expects Int end".to_string()));
            };
            if start < 0 || end < start {
                return Some(JsonValue::Null);
            }
            let (st, en) = (start as usize, end as usize);
            if en > s.len() || !s.is_char_boundary(st) || !s.is_char_boundary(en) {
                return Some(JsonValue::Null);
            }
            Some(JsonValue::String(s[st..en].to_string()))
        }
        "str.starts_with_at" => {
            let Some(s) = args.first().and_then(JsonValue::as_str) else {
                return Some(error("str.starts_with_at expects String".to_string()));
            };
            let Some(offset) = args.get(1).and_then(JsonValue::as_i64) else {
                return Some(error("str.starts_with_at expects Int offset".to_string()));
            };
            let Some(prefix) = args.get(2).and_then(JsonValue::as_str) else {
                return Some(error("str.starts_with_at expects String prefix".to_string()));
            };
            if offset < 0 {
                return Some(JsonValue::Bool(false));
            }
            let off = offset as usize;
            Some(JsonValue::Bool(
                s.as_bytes()
                    .get(off..)
                    .is_some_and(|tail| tail.starts_with(prefix.as_bytes())),
            ))
        }
        _ => None,
    }
}

fn json_key_sort(value: &JsonValue) -> String {
    match value {
        JsonValue::Bool(b) => format!("0:{}", u8::from(*b)),
        JsonValue::Number(n) => {
            if let Some(i) = n.as_i64() {
                format!("1:{:020}", (i as i128) - (i64::MIN as i128))
            } else {
                format!("1:{n}")
            }
        }
        JsonValue::String(s) => format!("2:{s}"),
        other => format!("3:{other}"),
    }
}

pub fn eval_json_method(receiver: &JsonValue, method: &str, args: &[JsonValue]) -> JsonValue {
    if json_to_bytes(receiver).is_some() {
        let mut full = Vec::with_capacity(args.len() + 1);
        full.push(receiver.clone());
        full.extend(args.iter().cloned());
        if let Some(out) = eval_builtin_op(&format!("bytes.{method}"), &full) {
            return out;
        }
        return error(format!("Bytes has no method '{method}'"));
    }
    if receiver.is_string() {
        let mut full = Vec::with_capacity(args.len() + 1);
        full.push(receiver.clone());
        full.extend(args.iter().cloned());
        if matches!(
            method,
            "len_bytes"
                | "byte_at"
                | "char_at_byte"
                | "next_char_offset"
                | "slice_bytes"
                | "starts_with_at"
        ) && let Some(out) = eval_builtin_op(&format!("str.{method}"), &full)
        {
            return out;
        }
        if matches!(
            method,
            "to_int"
                | "is_ascii_digit"
                | "is_ascii_alpha"
                | "is_ascii_alnum"
                | "is_whitespace"
                | "to_string"
        ) && let Some(out) = eval_builtin_op(&format!("char.{method}"), &full)
        {
            return out;
        }
    }
    match receiver {
        JsonValue::Object(map) => match method {
            "get" => match args.first().and_then(JsonValue::as_str) {
                Some(k) => map.get(k).cloned().unwrap_or(JsonValue::Null),
                None => JsonValue::Null,
            },
            "has" => match args.first().and_then(JsonValue::as_str) {
                Some(k) => JsonValue::Bool(map.contains_key(k)),
                None => JsonValue::Bool(false),
            },
            "set" => {
                let Some(k) = args.first().and_then(JsonValue::as_str) else {
                    return error("Map.set requires a key".to_string());
                };
                let Some(v) = args.get(1) else {
                    return error("Map.set requires a value".to_string());
                };
                let mut sorted: std::collections::BTreeMap<String, JsonValue> = map
                    .iter()
                    .map(|(mk, mv)| (mk.clone(), mv.clone()))
                    .collect();
                sorted.insert(k.to_string(), v.clone());
                let mut out = Map::new();
                for (mk, mv) in sorted {
                    out.insert(mk, mv);
                }
                JsonValue::Object(out)
            }
            "remove" => {
                let Some(k) = args.first().and_then(JsonValue::as_str) else {
                    return error("Map.remove requires a key".to_string());
                };
                let mut out = map.clone();
                out.remove(k);
                JsonValue::Object(out)
            }
            "keys" => {
                let mut keys: Vec<String> = map.keys().cloned().collect();
                keys.sort();
                JsonValue::Array(keys.into_iter().map(JsonValue::String).collect())
            }
            "values" => {
                let mut entries: Vec<(&String, &JsonValue)> = map.iter().collect();
                entries.sort_by_key(|(a, _)| *a);
                JsonValue::Array(entries.into_iter().map(|(_, v)| v.clone()).collect())
            }
            "len" => JsonValue::from(map.len()),
            "is_empty" => JsonValue::Bool(map.is_empty()),
            _ => error(format!("Map has no method '{method}'")),
        },
        JsonValue::Array(items) => match method {
            // Works for both List and Set (and non-string-keyed Map pair arrays where applicable)
            "get" => {
                let Some(idx) = args.first().and_then(JsonValue::as_i64) else {
                    // Non-string-keyed Map stored as [[k, v], ...]
                    if let Some(k) = args.first() {
                        for item in items {
                            if let Some(pair) = item.as_array()
                                && pair.len() == 2
                                && values_equal(&pair[0], k)
                            {
                                return pair[1].clone();
                            }
                        }
                    }
                    return JsonValue::Null;
                };
                // Check if this is an Int-keyed map pair array (`[[k, v], ...]`) vs plain List
                if !items.is_empty()
                    && items
                        .iter()
                        .all(|it| it.as_array().is_some_and(|p| p.len() == 2))
                    && let Some(k) = args.first()
                {
                    // Plain List of 2-element arrays vs Int-keyed map: for List.get(idx)
                    // we index directly when `0 <= idx < items.len()` UNLESS pair lookup matches
                    // when idx is out of bounds? Better: plain List uses direct indexing!
                    let _ = k;
                }
                if idx < 0 {
                    JsonValue::Null
                } else {
                    items
                        .get(idx as usize)
                        .cloned()
                        .unwrap_or(JsonValue::Null)
                }
            }
            "first" => items.first().cloned().unwrap_or(JsonValue::Null),
            "last" => items.last().cloned().unwrap_or(JsonValue::Null),
            "push" => {
                let Some(v) = args.first() else {
                    return error("List.push requires an item".to_string());
                };
                let mut next = items.clone();
                next.push(v.clone());
                JsonValue::Array(next)
            }
            "set" => {
                let Some(idx) = args.first().and_then(JsonValue::as_i64) else {
                    return error("List.set requires an Int index".to_string());
                };
                let Some(v) = args.get(1) else {
                    return error("List.set requires a value".to_string());
                };
                if idx < 0 || (idx as usize) >= items.len() {
                    return error(format!("List.set index {idx} out of bounds (len {})", items.len()));
                }
                let mut next = items.clone();
                next[idx as usize] = v.clone();
                JsonValue::Array(next)
            }
            "has" => {
                let Some(x) = args.first() else {
                    return JsonValue::Bool(false);
                };
                JsonValue::Bool(items.iter().any(|it| values_equal(it, x)))
            }
            "insert" => {
                let Some(x) = args.first() else {
                    return error("Set.insert requires an item".to_string());
                };
                let mut sorted: std::collections::BTreeMap<String, JsonValue> =
                    std::collections::BTreeMap::new();
                for it in items {
                    sorted.insert(json_key_sort(it), it.clone());
                }
                sorted.insert(json_key_sort(x), x.clone());
                JsonValue::Array(sorted.into_values().collect())
            }
            "remove" => {
                let Some(x) = args.first() else {
                    return error("Set.remove requires an item".to_string());
                };
                let next: Vec<JsonValue> = items
                    .iter()
                    .filter(|it| !values_equal(it, x))
                    .cloned()
                    .collect();
                JsonValue::Array(next)
            }
            "union" => {
                let Some(other) = args.first().and_then(JsonValue::as_array) else {
                    return error("Set.union requires a Set".to_string());
                };
                let mut sorted: std::collections::BTreeMap<String, JsonValue> =
                    std::collections::BTreeMap::new();
                for it in items.iter().chain(other.iter()) {
                    sorted.insert(json_key_sort(it), it.clone());
                }
                JsonValue::Array(sorted.into_values().collect())
            }
            "intersect" => {
                let Some(other) = args.first().and_then(JsonValue::as_array) else {
                    return error("Set.intersect requires a Set".to_string());
                };
                let mut sorted: std::collections::BTreeMap<String, JsonValue> =
                    std::collections::BTreeMap::new();
                for it in items {
                    if other.iter().any(|o| values_equal(it, o)) {
                        sorted.insert(json_key_sort(it), it.clone());
                    }
                }
                JsonValue::Array(sorted.into_values().collect())
            }
            "diff" => {
                let Some(other) = args.first().and_then(JsonValue::as_array) else {
                    return error("Set.diff requires a Set".to_string());
                };
                let mut sorted: std::collections::BTreeMap<String, JsonValue> =
                    std::collections::BTreeMap::new();
                for it in items {
                    if !other.iter().any(|o| values_equal(it, o)) {
                        sorted.insert(json_key_sort(it), it.clone());
                    }
                }
                JsonValue::Array(sorted.into_values().collect())
            }
            "to_list" => JsonValue::Array(items.clone()),
            "len" => JsonValue::from(items.len()),
            "is_empty" => JsonValue::Bool(items.is_empty()),
            _ => error(format!("List/Set has no method '{method}'")),
        },
        other => error(format!(
            "cannot call '.{method}(...)' on {}",
            type_name(other)
        )),
    }
}

pub fn truthy(value: &JsonValue) -> bool {
    !matches!(value, JsonValue::Null | JsonValue::Bool(false))
}

fn binary(op: &str, left: &JsonValue, right: &JsonValue) -> JsonValue {
    let compare = |accept: fn(Ordering) -> bool| match order(left, right) {
        Some(ordering) => JsonValue::Bool(accept(ordering)),
        None => mismatch(op, left, right),
    };
    match op {
        "==" => JsonValue::Bool(values_equal(left, right)),
        "!=" => JsonValue::Bool(!values_equal(left, right)),
        "<" => compare(Ordering::is_lt),
        "<=" => compare(Ordering::is_le),
        ">" => compare(Ordering::is_gt),
        ">=" => compare(Ordering::is_ge),
        "+" => match (left, right) {
            (JsonValue::String(a), JsonValue::String(b)) => JsonValue::String(format!("{a}{b}")),
            _ => arithmetic(op, left, right, i64::checked_add, |a, b| a + b),
        },
        "-" => arithmetic(op, left, right, i64::checked_sub, |a, b| a - b),
        "*" => arithmetic(op, left, right, i64::checked_mul, |a, b| a * b),
        "/" | "%" if left.is_number() && right.as_f64() == Some(0.0) => {
            error(format!("division by zero in '{op}'"))
        }
        "/" => arithmetic(op, left, right, i64::checked_div, |a, b| a / b),
        "%" => arithmetic(op, left, right, i64::checked_rem, |a, b| a % b),
        _ => error(format!("unknown expression operator '{op}'")),
    }
}

fn arithmetic(
    op: &str,
    left: &JsonValue,
    right: &JsonValue,
    int_op: impl Fn(i64, i64) -> Option<i64>,
    float_op: impl Fn(f64, f64) -> f64,
) -> JsonValue {
    if let (Some(a), Some(b)) = (left.as_i64(), right.as_i64()) {
        return match int_op(a, b) {
            Some(result) => JsonValue::from(result),
            None => error(format!("integer overflow in '{op}'")),
        };
    }
    match (left, right) {
        (JsonValue::Number(a), JsonValue::Number(b)) => float_json(float_op(
            a.as_f64().unwrap_or(0.0),
            b.as_f64().unwrap_or(0.0),
        )),
        _ => mismatch(op, left, right),
    }
}

fn negate(value: &JsonValue) -> JsonValue {
    if let Some(int) = value.as_i64() {
        return int
            .checked_neg()
            .map(JsonValue::from)
            .unwrap_or_else(|| error("integer overflow in '-'".to_string()));
    }
    match value.as_f64() {
        Some(float) => float_json(-float),
        None => error(format!("cannot apply '-' to {}", type_name(value))),
    }
}

fn float_json(value: f64) -> JsonValue {
    serde_json::Number::from_f64(value)
        .map(JsonValue::Number)
        .unwrap_or_else(|| error(format!("non-finite result {value}")))
}

fn values_equal(left: &JsonValue, right: &JsonValue) -> bool {
    match (left, right) {
        (JsonValue::Number(_), JsonValue::Number(_)) => order(left, right) == Some(Ordering::Equal),
        _ => left == right,
    }
}

fn order(left: &JsonValue, right: &JsonValue) -> Option<Ordering> {
    match (left, right) {
        (JsonValue::Number(_), JsonValue::Number(_)) => {
            if let (Some(a), Some(b)) = (left.as_i64(), right.as_i64()) {
                return Some(a.cmp(&b));
            }
            left.as_f64()?.partial_cmp(&right.as_f64()?)
        }
        (JsonValue::String(a), JsonValue::String(b)) => Some(a.cmp(b)),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn eval(op: &str, args: JsonValue) -> JsonValue {
        evaluate(op, args.as_array().unwrap(), |v| v.clone())
    }

    fn error_of(value: JsonValue) -> String {
        first_error(&value).expect("expected an error").to_string()
    }

    #[test]
    fn integer_arithmetic_stays_integer() {
        assert_eq!(eval("+", json!([2, 3])), json!(5));
        assert!(eval("+", json!([2, 3])).is_i64());
        assert_eq!(eval("*", json!([4, -2])), json!(-8));
        assert_eq!(eval("/", json!([7, 2])), json!(3));
        assert_eq!(eval("/", json!([-7, 2])), json!(-3));
        assert_eq!(eval("/", json!([7.0, 2])), json!(3.5));
        assert_eq!(eval("%", json!([7, 3])), json!(1));
        assert_eq!(eval("-", json!([1.5, 1])), json!(0.5));
    }

    #[test]
    fn overflow_division_by_zero_and_mismatches_are_errors() {
        assert_eq!(
            error_of(eval("+", json!([i64::MAX, 1]))),
            "integer overflow in '+'"
        );
        assert_eq!(
            error_of(eval("/", json!([1, 0]))),
            "division by zero in '/'"
        );
        assert_eq!(
            error_of(eval("%", json!([1.5, 0.0]))),
            "division by zero in '%'"
        );
        assert_eq!(
            error_of(eval("-", json!(["a", 1]))),
            "cannot apply '-' to String and Int"
        );
        assert_eq!(
            error_of(eval("<", json!(["a", 1]))),
            "cannot apply '<' to String and Int"
        );
        assert_eq!(
            error_of(eval("neg", json!(["a"]))),
            "cannot apply '-' to String"
        );
    }

    #[test]
    fn errors_propagate_through_enclosing_expressions() {
        let inner = eval("/", json!([1, 0]));
        let outer = evaluate("+", &[inner, json!(1)], |v| v.clone());
        assert_eq!(
            error_of(json!({ "count": outer })),
            "division by zero in '/'"
        );
    }

    #[test]
    fn select_path_counts_lists_and_strings() {
        let root = json!({"items": [1, 2, 3], "name": "héllo", "box": {"count": 7}});
        assert_eq!(select_path(&root, "items.count"), Some(json!(3)));
        assert_eq!(select_path(&root, "name.count"), Some(json!(5)));
        assert_eq!(select_path(&root, "box.count"), Some(json!(7)));
        assert_eq!(select_path(&root, "items.count.x"), None);
        assert_eq!(select_path(&root, "missing.count"), None);
    }

    #[test]
    fn strings_join_and_order() {
        assert_eq!(eval("+", json!(["a", "b"])), json!("ab"));
        assert_eq!(eval("<", json!(["a", "b"])), json!(true));
    }

    #[test]
    fn equality_compares_numbers_by_value() {
        assert_eq!(eval("==", json!([1, 1.0])), json!(true));
        assert_eq!(eval("!=", json!(["done", "draft"])), json!(true));
        assert_eq!(eval("==", json!([{"a": [1]}, {"a": [1]}])), json!(true));
        assert_eq!(eval(">=", json!([3, 2.5])), json!(true));
    }

    #[test]
    fn logic_short_circuits() {
        let mut seen = Vec::new();
        let args = json!([false, "boom"]);
        let result = evaluate("&&", args.as_array().unwrap(), |v| {
            seen.push(v.clone());
            v.clone()
        });
        assert_eq!(result, json!(false));
        assert_eq!(seen, vec![json!(false)]);

        assert_eq!(eval("||", json!([null, 0])), json!(true));
        assert_eq!(eval("!", json!([null])), json!(true));
        assert_eq!(eval("if", json!([true, "a", "b"])), json!("a"));
        assert_eq!(eval("if", json!([false, "a", "b"])), json!("b"));
    }

    #[test]
    fn coalesce_short_circuits_and_preserves_falsy_values() {
        let mut seen = Vec::new();
        let args = json!([false, "fallback"]);
        let result = evaluate("??", args.as_array().unwrap(), |v| {
            seen.push(v.clone());
            v.clone()
        });
        // `false` and `0` and `""` are NOT None — `??` must NOT trigger fallback!
        assert_eq!(result, json!(false));
        assert_eq!(seen, vec![json!(false)]);
        assert_eq!(eval("??", json!([0, 99])), json!(0));
        assert_eq!(eval("??", json!(["", "fallback"])), json!(""));
        assert_eq!(eval("??", json!([null, "fallback"])), json!("fallback"));
        assert_eq!(eval("??", json!([null, null])), json!(null));
    }
}
