use serde_json::{json, Map, Value as JsonValue};

pub fn echo(args: &JsonValue) -> JsonValue {
    let message = core_arg_message(args, "message");
    json!({ "message": message })
}

pub fn value(args: &JsonValue) -> JsonValue {
    args.get("value").cloned().unwrap_or(JsonValue::Null)
}

pub fn assert_op(args: &JsonValue) -> JsonValue {
    let ok = args
        .get("condition")
        .and_then(JsonValue::as_bool)
        .unwrap_or(false);
    if ok {
        args.get("__input").cloned().unwrap_or(JsonValue::Null)
    } else {
        let message = args
            .get("message")
            .and_then(JsonValue::as_str)
            .unwrap_or("assertion failed");
        json!({
            "error": {
                "code": "ASSERTION_FAILED",
                "message": message,
            }
        })
    }
}

pub fn tap(args: &JsonValue) -> JsonValue {
    args.get("__input").cloned().unwrap_or_else(|| {
        let message = core_arg_message(args, "message");
        serde_json::json!({ "message": message })
    })
}

pub fn pack_state_data(args: &JsonValue) -> JsonValue {
    let state = args.get("state").cloned().unwrap_or(JsonValue::Null);
    let data = args
        .get("data")
        .cloned()
        .or_else(|| args.get("__input").cloned())
        .unwrap_or(JsonValue::Null);

    serde_json::json!({
        "state": state,
        "data": data,
    })
}

pub fn get_state(args: &JsonValue) -> JsonValue {
    args.get("input")
        .or_else(|| args.get("__input"))
        .and_then(|v| v.get("state"))
        .cloned()
        .unwrap_or(JsonValue::Null)
}

pub fn get_data(args: &JsonValue) -> JsonValue {
    args.get("input")
        .or_else(|| args.get("__input"))
        .and_then(|v| v.get("data"))
        .cloned()
        .unwrap_or(JsonValue::Null)
}

pub fn apply_lane(args: &JsonValue) -> JsonValue {
    let lane = args.get("lane").and_then(|v| v.as_str()).unwrap_or("");
    let fields = args
        .get("fields")
        .and_then(|v| v.as_object())
        .cloned()
        .unwrap_or_default();

    let input = args
        .get("input")
        .cloned()
        .or_else(|| args.get("__input").cloned())
        .unwrap_or(JsonValue::Null);

    let mut out = match input {
        JsonValue::Object(map) => map,
        other => {
            let mut map = Map::new();
            map.insert("data".to_string(), other);
            map
        }
    };

    let mut lane_obj = out
        .get(lane)
        .and_then(|v| v.as_object())
        .cloned()
        .unwrap_or_default();

    for (k, v) in fields {
        lane_obj.insert(k, v);
    }

    out.insert(lane.to_string(), JsonValue::Object(lane_obj));
    JsonValue::Object(out)
}

fn lookup_field_or_path(item: &JsonValue, field: &str) -> Option<JsonValue> {
    if let Some(direct) = item.get(field) {
        return Some(direct.clone());
    }
    json_get_path_value(item, field)
}

pub fn map(args: &JsonValue) -> JsonValue {
    let items = core_items(args);
    let field = args.get("field").and_then(|v| v.as_str());
    let op_ref = args.get("op").and_then(|v| v.as_str());

    let mapped_items: Vec<JsonValue> = match field {
        Some(path) => items
            .into_iter()
            .map(|item| lookup_field_or_path(&item, path).unwrap_or(JsonValue::Null))
            .collect(),
        None => items,
    };

    let Some(op_ref) = op_ref else {
        return JsonValue::Array(mapped_items);
    };

    let Some((module_raw, op_name)) = op_ref.split_once('.') else {
        return json!({
            "error": format!("core.map op '{op_ref}' must be in 'module.op' form (for example, 'json.parse')")
        });
    };
    let module = module_raw.to_ascii_lowercase();
    if module == "core" && op_name == "map" {
        return json!({
            "error": "core.map cannot recursively invoke 'core.map'"
        });
    }
    if !crate::registry::is_pure_mappable_op(&module, op_name) {
        return match crate::registry::dispatch_pure(&module, op_name, &JsonValue::Null) {
            Ok(_) => unreachable!(),
            Err(err) => json!({ "error": err }),
        };
    }

    let extra_args = args
        .get("args")
        .and_then(|v| v.as_object())
        .cloned()
        .unwrap_or_default();

    let mut out = Vec::with_capacity(mapped_items.len());
    for item in mapped_items {
        let mut call_map = extra_args.clone();
        call_map.insert("__input".to_string(), item);
        let call_args = JsonValue::Object(call_map);
        match crate::registry::dispatch_pure(&module, op_name, &call_args) {
            Ok(res) => out.push(res),
            Err(err) => return json!({ "error": err }),
        }
    }

    JsonValue::Array(out)
}

pub fn flat_map(args: &JsonValue) -> JsonValue {
    let items = core_items(args);
    let field = args.get("field").and_then(|v| v.as_str());
    let mut out = Vec::new();

    for item in items {
        let extracted = match field {
            Some(path) => lookup_field_or_path(&item, path).unwrap_or(JsonValue::Null),
            None => item,
        };
        match extracted {
            JsonValue::Array(arr) => out.extend(arr),
            JsonValue::Null => {}
            other => out.push(other),
        }
    }

    JsonValue::Array(out)
}

pub fn filter(args: &JsonValue) -> JsonValue {
    let items = core_items(args);
    let Some(field) = args.get("field").and_then(|v| v.as_str()) else {
        return JsonValue::Array(items);
    };
    let equals = args.get("equals").cloned().unwrap_or(JsonValue::Null);

    JsonValue::Array(
        items
            .into_iter()
            .filter(|item| {
                lookup_field_or_path(item, field)
                    .map(|v| v == equals)
                    .unwrap_or(false)
            })
            .collect(),
    )
}

pub fn find(args: &JsonValue) -> JsonValue {
    let items = core_items(args);
    let Some(field) = args.get("field").and_then(|v| v.as_str()) else {
        return JsonValue::Null;
    };
    let equals = args.get("equals").cloned().unwrap_or(JsonValue::Null);

    items
        .into_iter()
        .find(|item| {
            lookup_field_or_path(item, field)
                .map(|v| v == equals)
                .unwrap_or(false)
        })
        .unwrap_or(JsonValue::Null)
}

pub fn reduce(args: &JsonValue) -> JsonValue {
    let items = core_items(args);
    let mode = args.get("mode").and_then(|v| v.as_str()).unwrap_or("last");

    match mode {
        "sum" => {
            let sum = items
                .iter()
                .filter_map(|v| v.as_f64())
                .fold(0.0, |acc, n| acc + n);
            json!(sum)
        }
        "min" => items
            .iter()
            .filter_map(|v| v.as_f64())
            .reduce(f64::min)
            .map(|v| json!(v))
            .unwrap_or(JsonValue::Null),
        "max" => items
            .iter()
            .filter_map(|v| v.as_f64())
            .reduce(f64::max)
            .map(|v| json!(v))
            .unwrap_or(JsonValue::Null),
        "avg" => {
            let nums = items.iter().filter_map(|v| v.as_f64()).collect::<Vec<_>>();
            if nums.is_empty() {
                JsonValue::Null
            } else {
                json!(nums.iter().sum::<f64>() / nums.len() as f64)
            }
        }
        "concat" => {
            let initial = args.get("initial").and_then(|v| v.as_str()).unwrap_or("");
            let joined = items
                .iter()
                .map(core_scalar_to_key)
                .collect::<Vec<_>>()
                .join("");
            json!(format!("{initial}{joined}"))
        }
        "count" => json!(items.len()),
        "first" => items.first().cloned().unwrap_or(JsonValue::Null),
        "last" => items.last().cloned().unwrap_or(JsonValue::Null),
        _ => json!({
            "error": format!("unsupported reduce mode '{mode}'"),
            "supported_modes": ["sum", "min", "max", "avg", "concat", "count", "first", "last"]
        }),
    }
}

pub fn group_by(args: &JsonValue) -> JsonValue {
    let items = core_items(args);
    let Some(field) = args.get("field").and_then(|v| v.as_str()) else {
        return JsonValue::Object(Map::new());
    };

    let mut grouped = Map::new();
    for item in items {
        let key = lookup_field_or_path(&item, field)
            .map(|v| core_scalar_to_key(&v))
            .unwrap_or_else(|| "null".to_string());

        let entry = grouped
            .entry(key)
            .or_insert_with(|| JsonValue::Array(Vec::new()));
        if let Some(values) = entry.as_array_mut() {
            values.push(item);
        }
    }

    JsonValue::Object(grouped)
}

pub fn merge(args: &JsonValue) -> JsonValue {
    let left = args
        .get("left")
        .and_then(|v| v.as_object())
        .cloned()
        .or_else(|| args.get("__input").and_then(|v| v.as_object()).cloned())
        .unwrap_or_default();

    let right = args
        .get("right")
        .and_then(|v| v.as_object())
        .cloned()
        .unwrap_or_default();

    let mut merged = left;
    for (k, v) in right {
        merged.insert(k, v);
    }

    JsonValue::Object(merged)
}

pub fn pick(args: &JsonValue) -> JsonValue {
    let input = args
        .get("input")
        .and_then(|v| v.as_object())
        .cloned()
        .or_else(|| args.get("__input").and_then(|v| v.as_object()).cloned())
        .unwrap_or_default();

    let fields = args
        .get("fields")
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();

    let mut picked = Map::new();
    for field in fields.iter().filter_map(|v| v.as_str()) {
        if let Some(value) = input.get(field) {
            picked.insert(field.to_string(), value.clone());
        }
    }
    JsonValue::Object(picked)
}

pub fn validate_schema(args: &JsonValue) -> JsonValue {
    let required = args
        .get("required")
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();
    let data = args
        .get("data")
        .and_then(|v| v.as_object())
        .cloned()
        .unwrap_or_default();

    let missing = required
        .iter()
        .filter_map(|v| v.as_str())
        .filter(|name| !data.contains_key(*name))
        .map(|s| JsonValue::String(s.to_string()))
        .collect::<Vec<_>>();

    json!({
        "ok": missing.is_empty(),
        "missing": missing,
    })
}

pub fn add(args: &JsonValue) -> JsonValue {
    let Some(a) = core_arg_f64(args, "a") else {
        return json!({ "error": "missing numeric arg: a" });
    };
    let Some(b) = core_arg_f64(args, "b") else {
        return json!({ "error": "missing numeric arg: b" });
    };
    json!(a + b)
}

pub fn sub(args: &JsonValue) -> JsonValue {
    let Some(a) = core_arg_f64(args, "a") else {
        return json!({ "error": "missing numeric arg: a" });
    };
    let Some(b) = core_arg_f64(args, "b") else {
        return json!({ "error": "missing numeric arg: b" });
    };
    json!(a - b)
}

pub fn inc(args: &JsonValue) -> JsonValue {
    let value = core_arg_f64(args, "value")
        .or_else(|| args.get("__input").and_then(|v| v.as_f64()))
        .unwrap_or(0.0);
    json!(value + 1.0)
}

pub fn dec(args: &JsonValue) -> JsonValue {
    let value = core_arg_f64(args, "value")
        .or_else(|| args.get("__input").and_then(|v| v.as_f64()))
        .unwrap_or(0.0);
    json!(value - 1.0)
}

pub fn eq(args: &JsonValue) -> JsonValue {
    let a = args.get("a").cloned().unwrap_or(JsonValue::Null);
    let b = args.get("b").cloned().unwrap_or(JsonValue::Null);
    json!({ "value": a == b })
}

pub fn lt(args: &JsonValue) -> JsonValue {
    compare_numeric(args, |a, b| a < b)
}

pub fn gt(args: &JsonValue) -> JsonValue {
    compare_numeric(args, |a, b| a > b)
}

pub fn gte(args: &JsonValue) -> JsonValue {
    compare_numeric(args, |a, b| a >= b)
}

pub fn lte(args: &JsonValue) -> JsonValue {
    compare_numeric(args, |a, b| a <= b)
}

pub fn inc_field(args: &JsonValue) -> JsonValue {
    bump_field(args, 1)
}

pub fn dec_field(args: &JsonValue) -> JsonValue {
    bump_field(args, -1)
}

pub fn set_fields(args: &JsonValue) -> JsonValue {
    let fields = args
        .get("fields")
        .and_then(|v| v.as_object())
        .cloned()
        .unwrap_or_default();

    let mut input = args
        .get("input")
        .and_then(|v| v.as_object())
        .cloned()
        .or_else(|| args.get("__input").and_then(|v| v.as_object()).cloned())
        .unwrap_or_default();

    for (key, value) in fields {
        input.insert(key, value);
    }

    JsonValue::Object(input)
}

pub fn split(args: &JsonValue) -> JsonValue {
    let text = core_arg_text(args, "text");
    let sep = args.get("sep").and_then(|v| v.as_str()).unwrap_or(",");

    JsonValue::Array(
        text.split(sep)
            .map(|s| JsonValue::String(s.to_string()))
            .collect(),
    )
}

pub fn join(args: &JsonValue) -> JsonValue {
    let sep = args.get("sep").and_then(|v| v.as_str()).unwrap_or(",");
    let items = core_items(args);
    let joined = items
        .iter()
        .map(core_scalar_to_key)
        .collect::<Vec<_>>()
        .join(sep);
    json!({ "text": joined })
}

pub fn replace(args: &JsonValue) -> JsonValue {
    let text = core_arg_text(args, "text");
    let from = args.get("from").and_then(|v| v.as_str()).unwrap_or("");
    let to = args.get("to").and_then(|v| v.as_str()).unwrap_or("");
    json!({ "text": text.replace(from, to) })
}

pub fn trim(args: &JsonValue) -> JsonValue {
    let text = core_arg_text(args, "text");
    json!({ "text": text.trim() })
}

pub fn lower(args: &JsonValue) -> JsonValue {
    let text = core_arg_text(args, "text");
    json!({ "text": text.to_lowercase() })
}

pub fn upper(args: &JsonValue) -> JsonValue {
    let text = core_arg_text(args, "text");
    json!({ "text": text.to_uppercase() })
}

pub fn contains(args: &JsonValue) -> JsonValue {
    let haystack = args
        .get("haystack")
        .cloned()
        .or_else(|| args.get("__input").cloned())
        .unwrap_or(JsonValue::Null);
    let needle = args.get("needle").cloned().unwrap_or(JsonValue::Null);

    let contains = match &haystack {
        JsonValue::String(s) => needle.as_str().map(|n| s.contains(n)).unwrap_or(false),
        JsonValue::Array(items) => items.iter().any(|item| item == &needle),
        JsonValue::Object(map) => needle
            .as_str()
            .map(|k| map.contains_key(k))
            .unwrap_or(false),
        _ => false,
    };

    json!({ "contains": contains })
}

pub fn get_path(args: &JsonValue) -> JsonValue {
    let path = args.get("path").and_then(|v| v.as_str()).unwrap_or("");
    let input = args
        .get("input")
        .cloned()
        .or_else(|| args.get("__input").cloned())
        .unwrap_or(JsonValue::Null);

    json_get_path_value(&input, path).unwrap_or(JsonValue::Null)
}

pub fn set_path(args: &JsonValue) -> JsonValue {
    let path = args.get("path").and_then(|v| v.as_str()).unwrap_or("");
    let value = args.get("value").cloned().unwrap_or(JsonValue::Null);
    let input = args
        .get("input")
        .cloned()
        .or_else(|| args.get("__input").cloned())
        .unwrap_or_else(|| JsonValue::Object(Map::new()));

    json_set_path_value(&input, path, value)
}

pub fn has_path(args: &JsonValue) -> JsonValue {
    let path = args.get("path").and_then(|v| v.as_str()).unwrap_or("");
    let input = args
        .get("input")
        .cloned()
        .or_else(|| args.get("__input").cloned())
        .unwrap_or(JsonValue::Null);

    json!({ "has_path": json_get_path_value(&input, path).is_some() })
}

fn core_items(args: &JsonValue) -> Vec<JsonValue> {
    args.get("items")
        .and_then(|v| v.as_array())
        .cloned()
        .or_else(|| args.get("__input").and_then(|v| v.as_array()).cloned())
        .unwrap_or_default()
}

fn core_scalar_to_key(value: &JsonValue) -> String {
    match value {
        JsonValue::String(s) => s.clone(),
        JsonValue::Number(n) => n.to_string(),
        JsonValue::Bool(b) => b.to_string(),
        JsonValue::Null => "null".to_string(),
        _ => serde_json::to_string(value).unwrap_or_else(|_| "<value>".to_string()),
    }
}

fn json_get_path_value(input: &JsonValue, path: &str) -> Option<JsonValue> {
    let segments = path
        .split('.')
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>();
    if segments.is_empty() {
        return Some(input.clone());
    }

    let mut current = input;
    for segment in segments {
        current = match current {
            JsonValue::Object(map) => map.get(segment)?,
            JsonValue::Array(items) => {
                let idx = segment.parse::<usize>().ok()?;
                items.get(idx)?
            }
            _ => return None,
        };
    }

    Some(current.clone())
}

fn json_set_path_value(input: &JsonValue, path: &str, value: JsonValue) -> JsonValue {
    let segments = path
        .split('.')
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>();
    if segments.is_empty() {
        return input.clone();
    }

    let mut output = if input.is_object() {
        input.clone()
    } else {
        JsonValue::Object(Map::new())
    };

    set_path_recursive(&mut output, &segments, value);
    output
}

fn set_path_recursive(node: &mut JsonValue, segments: &[&str], value: JsonValue) {
    if segments.is_empty() {
        return;
    }

    if segments.len() == 1 {
        if !node.is_object() {
            *node = JsonValue::Object(Map::new());
        }
        if let Some(map) = node.as_object_mut() {
            map.insert(segments[0].to_string(), value);
        }
        return;
    }

    if !node.is_object() {
        *node = JsonValue::Object(Map::new());
    }

    if let Some(map) = node.as_object_mut() {
        let child = map
            .entry(segments[0].to_string())
            .or_insert_with(|| JsonValue::Object(Map::new()));
        set_path_recursive(child, &segments[1..], value);
    }
}

fn core_arg_text(args: &JsonValue, key: &str) -> String {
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

fn core_arg_message(args: &JsonValue, key: &str) -> String {
    args.get(key).map(core_scalar_to_key).unwrap_or_default()
}

fn core_arg_f64(args: &JsonValue, key: &str) -> Option<f64> {
    args.get(key).and_then(|v| {
        v.as_f64()
            .or_else(|| v.as_str().and_then(|s| s.parse::<f64>().ok()))
    })
}

fn compare_numeric(args: &JsonValue, pred: fn(f64, f64) -> bool) -> JsonValue {
    let Some(a) = core_arg_f64(args, "a") else {
        return json!({ "error": "missing numeric arg: a" });
    };
    let Some(b) = core_arg_f64(args, "b") else {
        return json!({ "error": "missing numeric arg: b" });
    };
    json!({ "value": pred(a, b) })
}

fn bump_field(args: &JsonValue, delta: i64) -> JsonValue {
    let field = args.get("field").and_then(|v| v.as_str()).unwrap_or("");
    if field.is_empty() {
        return json!({ "error": "missing arg: field" });
    }

    let mut input = args
        .get("input")
        .and_then(|v| v.as_object())
        .cloned()
        .or_else(|| args.get("__input").and_then(|v| v.as_object()).cloned())
        .unwrap_or_default();

    let current = input.get(field);
    let bumped = current
        .and_then(|v| v.as_i64())
        .and_then(|int| int.checked_add(delta))
        .map(|int| json!(int))
        .unwrap_or_else(|| {
            let float = current.and_then(|v| v.as_f64()).unwrap_or(0.0);
            json!(float + delta as f64)
        });
    input.insert(field.to_string(), bumped);
    JsonValue::Object(input)
}

// --- Batch 2 math operations ---

pub fn mul(args: &JsonValue) -> JsonValue {
    if let (Some(a), Some(b)) = (core_arg_i64(args, "a"), core_arg_i64(args, "b"))
        && let Some(prod) = a.checked_mul(b)
    {
        return json!(prod);
    }
    let Some(a) = core_arg_f64(args, "a") else {
        return json!({ "error": "missing numeric arg: a" });
    };
    let Some(b) = core_arg_f64(args, "b") else {
        return json!({ "error": "missing numeric arg: b" });
    };
    json!(a * b)
}

pub fn div(args: &JsonValue) -> JsonValue {
    let Some(a) = core_arg_f64(args, "a") else {
        return json!({ "error": "missing numeric arg: a" });
    };
    let Some(b) = core_arg_f64(args, "b") else {
        return json!({ "error": "missing numeric arg: b" });
    };
    if b == 0.0 {
        return json!({ "error": "division by zero" });
    }
    json!(a / b)
}

pub fn modulo(args: &JsonValue) -> JsonValue {
    if let (Some(a), Some(b)) = (core_arg_i64(args, "a"), core_arg_i64(args, "b")) {
        if b == 0 {
            return json!({ "error": "modulo by zero" });
        }
        return json!(a % b);
    }
    let Some(a) = core_arg_f64(args, "a") else {
        return json!({ "error": "missing numeric arg: a" });
    };
    let Some(b) = core_arg_f64(args, "b") else {
        return json!({ "error": "missing numeric arg: b" });
    };
    if b == 0.0 {
        return json!({ "error": "modulo by zero" });
    }
    json!(a % b)
}

pub fn abs(args: &JsonValue) -> JsonValue {
    if let Some(i) = core_value_i64(args)
        && let Some(v) = i.checked_abs()
    {
        return json!(v);
    }
    let Some(v) = core_value_f64(args) else {
        return json!({ "error": "missing numeric value" });
    };
    json!(v.abs())
}

pub fn round(args: &JsonValue) -> JsonValue {
    let Some(v) = core_value_f64(args) else {
        return json!({ "error": "missing numeric value" });
    };
    let precision = args
        .get("precision")
        .and_then(|p| p.as_u64())
        .unwrap_or(0) as i32;
    if precision == 0 {
        let rounded = v.round();
        if rounded.is_finite() && rounded >= i64::MIN as f64 && rounded <= i64::MAX as f64 {
            return json!(rounded as i64);
        }
        return json!(rounded);
    }
    let factor = 10f64.powi(precision.min(12));
    json!((v * factor).round() / factor)
}

pub fn floor(args: &JsonValue) -> JsonValue {
    let Some(v) = core_value_f64(args) else {
        return json!({ "error": "missing numeric value" });
    };
    let f = v.floor();
    if f.is_finite() && f >= i64::MIN as f64 && f <= i64::MAX as f64 {
        json!(f as i64)
    } else {
        json!(f)
    }
}

pub fn ceil(args: &JsonValue) -> JsonValue {
    let Some(v) = core_value_f64(args) else {
        return json!({ "error": "missing numeric value" });
    };
    let c = v.ceil();
    if c.is_finite() && c >= i64::MIN as f64 && c <= i64::MAX as f64 {
        json!(c as i64)
    } else {
        json!(c)
    }
}

pub fn min(args: &JsonValue) -> JsonValue {
    if let (Some(a), Some(b)) = (core_arg_i64(args, "a"), core_arg_i64(args, "b")) {
        return json!(a.min(b));
    }
    let Some(a) = core_arg_f64(args, "a") else {
        return json!({ "error": "missing numeric arg: a" });
    };
    let Some(b) = core_arg_f64(args, "b") else {
        return json!({ "error": "missing numeric arg: b" });
    };
    json!(a.min(b))
}

pub fn max(args: &JsonValue) -> JsonValue {
    if let (Some(a), Some(b)) = (core_arg_i64(args, "a"), core_arg_i64(args, "b")) {
        return json!(a.max(b));
    }
    let Some(a) = core_arg_f64(args, "a") else {
        return json!({ "error": "missing numeric arg: a" });
    };
    let Some(b) = core_arg_f64(args, "b") else {
        return json!({ "error": "missing numeric arg: b" });
    };
    json!(a.max(b))
}

pub fn clamp(args: &JsonValue) -> JsonValue {
    let Some(lo) = core_arg_f64(args, "min") else {
        return json!({ "error": "missing numeric arg: min" });
    };
    let Some(hi) = core_arg_f64(args, "max") else {
        return json!({ "error": "missing numeric arg: max" });
    };
    if lo > hi {
        return json!({ "error": "clamp min must be <= max" });
    }
    if let (Some(v), Some(lo_i), Some(hi_i)) = (
        core_value_i64(args),
        core_arg_i64(args, "min"),
        core_arg_i64(args, "max"),
    ) {
        return json!(v.clamp(lo_i, hi_i));
    }
    let Some(v) = core_value_f64(args) else {
        return json!({ "error": "missing numeric value" });
    };
    json!(v.clamp(lo, hi))
}

pub fn neq(args: &JsonValue) -> JsonValue {
    let a = args.get("a").cloned().unwrap_or(JsonValue::Null);
    let b = args.get("b").cloned().unwrap_or(JsonValue::Null);
    json!({ "value": a != b })
}

// --- Batch 2 collection & object operations ---

pub fn len(args: &JsonValue) -> JsonValue {
    let target = args
        .get("input")
        .or_else(|| args.get("items"))
        .or_else(|| args.get("text"))
        .or_else(|| args.get("value"))
        .or_else(|| args.get("__input"))
        .unwrap_or(&JsonValue::Null);

    let count = match target {
        JsonValue::Array(items) => items.len(),
        JsonValue::Object(map) => map.len(),
        JsonValue::String(s) => s.chars().count(),
        JsonValue::Null => 0,
        _ => 1,
    };
    json!({ "len": count })
}

pub fn first(args: &JsonValue) -> JsonValue {
    core_items(args).into_iter().next().unwrap_or(JsonValue::Null)
}

pub fn last(args: &JsonValue) -> JsonValue {
    core_items(args).into_iter().last().unwrap_or(JsonValue::Null)
}

pub fn slice(args: &JsonValue) -> JsonValue {
    let target = args
        .get("items")
        .or_else(|| args.get("text"))
        .or_else(|| args.get("input"))
        .or_else(|| args.get("__input"));

    let resolve_idx = |idx: i64, total: usize| -> usize {
        if idx < 0 {
            let abs = idx.unsigned_abs() as usize;
            total.saturating_sub(abs)
        } else {
            (idx as usize).min(total)
        }
    };

    match target {
        Some(JsonValue::String(s)) => {
            let chars: Vec<char> = s.chars().collect();
            let total = chars.len();
            let start = args
                .get("start")
                .and_then(|v| v.as_i64())
                .map(|i| resolve_idx(i, total))
                .unwrap_or(0);
            let end = args
                .get("end")
                .and_then(|v| v.as_i64())
                .map(|i| resolve_idx(i, total))
                .unwrap_or(total);
            let out: String = if start < end {
                chars[start..end].iter().collect()
            } else {
                String::new()
            };
            json!({ "text": out })
        }
        Some(JsonValue::Array(items)) => {
            let total = items.len();
            let start = args
                .get("start")
                .and_then(|v| v.as_i64())
                .map(|i| resolve_idx(i, total))
                .unwrap_or(0);
            let end = args
                .get("end")
                .and_then(|v| v.as_i64())
                .map(|i| resolve_idx(i, total))
                .unwrap_or(total);
            if start < end {
                JsonValue::Array(items[start..end].to_vec())
            } else {
                JsonValue::Array(Vec::new())
            }
        }
        _ => JsonValue::Array(Vec::new()),
    }
}

pub fn take(args: &JsonValue) -> JsonValue {
    let items = core_items(args);
    let count = args.get("count").and_then(|v| v.as_u64()).unwrap_or(0) as usize;
    JsonValue::Array(items.into_iter().take(count).collect())
}

pub fn skip(args: &JsonValue) -> JsonValue {
    let items = core_items(args);
    let count = args.get("count").and_then(|v| v.as_u64()).unwrap_or(0) as usize;
    JsonValue::Array(items.into_iter().skip(count).collect())
}

pub fn reverse(args: &JsonValue) -> JsonValue {
    let mut items = core_items(args);
    items.reverse();
    JsonValue::Array(items)
}

pub fn sort_by(args: &JsonValue) -> JsonValue {
    let mut items = core_items(args);
    let field = args.get("field").and_then(|v| v.as_str());
    let desc = args.get("desc").and_then(|v| v.as_bool()).unwrap_or(false);

    items.sort_by(|a, b| {
        let va = match field {
            Some(path) => json_get_path_value(a, path).unwrap_or(JsonValue::Null),
            None => a.clone(),
        };
        let vb = match field {
            Some(path) => json_get_path_value(b, path).unwrap_or(JsonValue::Null),
            None => b.clone(),
        };
        let ord = compare_json_values(&va, &vb);
        if desc { ord.reverse() } else { ord }
    });

    JsonValue::Array(items)
}

pub fn unique(args: &JsonValue) -> JsonValue {
    let items = core_items(args);
    let field = args.get("field").and_then(|v| v.as_str());
    let mut seen = Vec::new();
    let mut out = Vec::new();

    for item in items {
        let key = match field {
            Some(path) => json_get_path_value(&item, path).unwrap_or(JsonValue::Null),
            None => item.clone(),
        };
        if !seen.contains(&key) {
            seen.push(key);
            out.push(item);
        }
    }

    JsonValue::Array(out)
}

pub fn flatten(args: &JsonValue) -> JsonValue {
    let items = core_items(args);
    let depth = args.get("depth").and_then(|v| v.as_i64()).unwrap_or(1);
    let mut out = Vec::new();
    flatten_into(&items, depth, &mut out);
    JsonValue::Array(out)
}

pub fn concat(args: &JsonValue) -> JsonValue {
    let left = args
        .get("left")
        .or_else(|| args.get("__input"))
        .cloned()
        .unwrap_or(JsonValue::Null);
    let right = args
        .get("right")
        .or_else(|| args.get("items"))
        .cloned()
        .unwrap_or(JsonValue::Null);

    match (left, right) {
        (JsonValue::Array(mut l), JsonValue::Array(r)) => {
            l.extend(r);
            JsonValue::Array(l)
        }
        (JsonValue::Array(mut l), other) if !other.is_null() => {
            l.push(other);
            JsonValue::Array(l)
        }
        (JsonValue::String(l), JsonValue::String(r)) => json!({ "text": format!("{l}{r}") }),
        (JsonValue::String(l), other) => {
            json!({ "text": format!("{l}{}", core_scalar_to_key(&other)) })
        }
        (JsonValue::Null, JsonValue::Array(r)) => JsonValue::Array(r),
        (l, r) => JsonValue::Array(vec![l, r]),
    }
}

pub fn keys(args: &JsonValue) -> JsonValue {
    let obj = args
        .get("input")
        .and_then(|v| v.as_object())
        .or_else(|| args.get("__input").and_then(|v| v.as_object()));
    match obj {
        Some(map) => JsonValue::Array(map.keys().map(|k| JsonValue::String(k.clone())).collect()),
        None => JsonValue::Array(Vec::new()),
    }
}

pub fn values(args: &JsonValue) -> JsonValue {
    let obj = args
        .get("input")
        .and_then(|v| v.as_object())
        .or_else(|| args.get("__input").and_then(|v| v.as_object()));
    match obj {
        Some(map) => JsonValue::Array(map.values().cloned().collect()),
        None => JsonValue::Array(Vec::new()),
    }
}

pub fn entries(args: &JsonValue) -> JsonValue {
    let obj = args
        .get("input")
        .and_then(|v| v.as_object())
        .or_else(|| args.get("__input").and_then(|v| v.as_object()));
    match obj {
        Some(map) => JsonValue::Array(
            map.iter()
                .map(|(k, v)| json!({ "key": k, "value": v }))
                .collect(),
        ),
        None => JsonValue::Array(Vec::new()),
    }
}

pub fn omit(args: &JsonValue) -> JsonValue {
    let mut input = args
        .get("input")
        .and_then(|v| v.as_object())
        .cloned()
        .or_else(|| args.get("__input").and_then(|v| v.as_object()).cloned())
        .unwrap_or_default();

    let fields = args
        .get("fields")
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();

    for field in fields.iter().filter_map(|v| v.as_str()) {
        input.remove(field);
    }
    JsonValue::Object(input)
}

pub fn coalesce(args: &JsonValue) -> JsonValue {
    if let Some(arr) = args.get("values").and_then(|v| v.as_array()) {
        for item in arr {
            if !item.is_null() {
                return item.clone();
            }
        }
        return args.get("default").cloned().unwrap_or(JsonValue::Null);
    }

    if let Some(v) = args.get("value")
        && !v.is_null()
    {
        return v.clone();
    }
    if let Some(v) = args.get("__input")
        && !v.is_null()
    {
        return v.clone();
    }
    args.get("default").cloned().unwrap_or(JsonValue::Null)
}

// --- Batch 2 string operations ---

pub fn starts_with(args: &JsonValue) -> JsonValue {
    let text = core_arg_text(args, "text");
    let prefix = args.get("prefix").and_then(|v| v.as_str()).unwrap_or("");
    json!({ "value": text.starts_with(prefix) })
}

pub fn ends_with(args: &JsonValue) -> JsonValue {
    let text = core_arg_text(args, "text");
    let suffix = args.get("suffix").and_then(|v| v.as_str()).unwrap_or("");
    json!({ "value": text.ends_with(suffix) })
}

pub fn lines(args: &JsonValue) -> JsonValue {
    let text = core_arg_text(args, "text");
    JsonValue::Array(
        text.lines()
            .map(|line| JsonValue::String(line.to_string()))
            .collect(),
    )
}

pub fn pad_start(args: &JsonValue) -> JsonValue {
    let text = core_arg_text(args, "text");
    let width = args.get("width").and_then(|v| v.as_u64()).unwrap_or(0) as usize;
    let fill = args
        .get("fill")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .unwrap_or(" ");
    let current_len = text.chars().count();
    if current_len >= width {
        return json!({ "text": text });
    }
    let needed = width - current_len;
    let pad: String = fill.chars().cycle().take(needed).collect();
    json!({ "text": format!("{pad}{text}") })
}

pub fn pad_end(args: &JsonValue) -> JsonValue {
    let text = core_arg_text(args, "text");
    let width = args.get("width").and_then(|v| v.as_u64()).unwrap_or(0) as usize;
    let fill = args
        .get("fill")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .unwrap_or(" ");
    let current_len = text.chars().count();
    if current_len >= width {
        return json!({ "text": text });
    }
    let needed = width - current_len;
    let pad: String = fill.chars().cycle().take(needed).collect();
    json!({ "text": format!("{text}{pad}") })
}

// --- Batch 2 type conversions & inspection ---

pub fn to_string(args: &JsonValue) -> JsonValue {
    let val = args
        .get("value")
        .or_else(|| args.get("__input"))
        .unwrap_or(&JsonValue::Null);
    json!({ "text": core_scalar_to_key(val) })
}

pub fn to_number(args: &JsonValue) -> JsonValue {
    let val = args
        .get("value")
        .or_else(|| args.get("__input"))
        .unwrap_or(&JsonValue::Null);
    match val {
        JsonValue::Number(n) => JsonValue::Number(n.clone()),
        JsonValue::Bool(b) => json!(if *b { 1 } else { 0 }),
        JsonValue::String(s) => {
            let trimmed = s.trim();
            if let Ok(i) = trimmed.parse::<i64>() {
                json!(i)
            } else if let Ok(f) = trimmed.parse::<f64>()
                && f.is_finite()
            {
                json!(f)
            } else {
                json!({ "error": format!("cannot convert '{s}' to number") })
            }
        }
        other => json!({ "error": format!("cannot convert {} to number", json_type_name(other)) }),
    }
}

pub fn to_int(args: &JsonValue) -> JsonValue {
    let val = args
        .get("value")
        .or_else(|| args.get("__input"))
        .unwrap_or(&JsonValue::Null);
    match val {
        JsonValue::Number(n) => {
            if let Some(i) = n.as_i64() {
                json!(i)
            } else if let Some(f) = n.as_f64()
                && f.is_finite()
            {
                json!(f.trunc() as i64)
            } else {
                json!({ "error": "cannot convert number to integer" })
            }
        }
        JsonValue::Bool(b) => json!(if *b { 1 } else { 0 }),
        JsonValue::String(s) => {
            let trimmed = s.trim();
            if let Ok(i) = trimmed.parse::<i64>() {
                json!(i)
            } else if let Ok(f) = trimmed.parse::<f64>()
                && f.is_finite()
            {
                json!(f.trunc() as i64)
            } else {
                json!({ "error": format!("cannot convert '{s}' to integer") })
            }
        }
        other => json!({ "error": format!("cannot convert {} to integer", json_type_name(other)) }),
    }
}

pub fn to_bool(args: &JsonValue) -> JsonValue {
    let val = args
        .get("value")
        .or_else(|| args.get("__input"))
        .unwrap_or(&JsonValue::Null);
    let b = match val {
        JsonValue::Bool(b) => *b,
        JsonValue::Null => false,
        JsonValue::Number(n) => n.as_f64().is_some_and(|f| f != 0.0),
        JsonValue::String(s) => !matches!(
            s.trim().to_ascii_lowercase().as_str(),
            "" | "false" | "0" | "no" | "off" | "null"
        ),
        JsonValue::Array(a) => !a.is_empty(),
        JsonValue::Object(o) => !o.is_empty(),
    };
    json!({ "value": b })
}

pub fn type_of(args: &JsonValue) -> JsonValue {
    let val = args
        .get("value")
        .or_else(|| args.get("__input"))
        .unwrap_or(&JsonValue::Null);
    json!({ "type": json_type_name(val) })
}

/// Generates an RFC 9562 UUID (`version`: `"v4"` default, or `"v7"` time-ordered).
pub fn uuid(args: &JsonValue) -> JsonValue {
    let version = args
        .get("version")
        .and_then(|v| v.as_str())
        .unwrap_or("v4")
        .trim()
        .to_ascii_lowercase();

    let mut bytes = random_uuid_bytes();
    match version.as_str() {
        "v4" | "4" => {
            bytes[6] = (bytes[6] & 0x0f) | 0x40;
            bytes[8] = (bytes[8] & 0x3f) | 0x80;
            let formatted = format_uuid(&bytes);
            json!({
                "uuid": formatted,
                "value": formatted,
                "version": "v4",
            })
        }
        "v7" | "7" => {
            let ms = current_unix_ms_for_uuid();
            bytes[0] = ((ms >> 40) & 0xff) as u8;
            bytes[1] = ((ms >> 32) & 0xff) as u8;
            bytes[2] = ((ms >> 24) & 0xff) as u8;
            bytes[3] = ((ms >> 16) & 0xff) as u8;
            bytes[4] = ((ms >> 8) & 0xff) as u8;
            bytes[5] = (ms & 0xff) as u8;
            bytes[6] = (bytes[6] & 0x0f) | 0x70;
            bytes[8] = (bytes[8] & 0x3f) | 0x80;
            let formatted = format_uuid(&bytes);
            json!({
                "uuid": formatted,
                "value": formatted,
                "version": "v7",
            })
        }
        other => json!({
            "error": format!("unsupported uuid version '{other}' (expected 'v4' or 'v7')")
        }),
    }
}

fn random_uuid_bytes() -> [u8; 16] {
    use std::collections::hash_map::RandomState;
    use std::hash::{BuildHasher, Hasher};
    use std::sync::atomic::{AtomicU64, Ordering};

    static COUNTER: AtomicU64 = AtomicU64::new(1);
    let seq = COUNTER.fetch_add(1, Ordering::Relaxed);

    let mut seed = Vec::with_capacity(64);
    seed.extend_from_slice(&seq.to_le_bytes());
    seed.extend_from_slice(&current_unix_nanos_for_uuid().to_le_bytes());

    // RandomState::new() draws OS CSPRNG entropy on Linux, macOS, Windows, and WASI.
    for i in 0..4u64 {
        let state = RandomState::new();
        let mut h = state.build_hasher();
        h.write_u64(seq.wrapping_add(i));
        seed.extend_from_slice(&h.finish().to_le_bytes());
    }

    let digest = crate::encode::sha256_bytes(&seed);
    let mut out = [0u8; 16];
    out.copy_from_slice(&digest[..16]);
    out
}

fn current_unix_ms_for_uuid() -> u64 {
    #[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
    {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0)
    }
    #[cfg(all(target_arch = "wasm32", target_os = "unknown"))]
    {
        use std::sync::atomic::{AtomicU64, Ordering};
        static FALLBACK_MS: AtomicU64 = AtomicU64::new(1_700_000_000_000);
        FALLBACK_MS.fetch_add(1, Ordering::Relaxed)
    }
}

fn current_unix_nanos_for_uuid() -> u128 {
    #[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
    {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    }
    #[cfg(all(target_arch = "wasm32", target_os = "unknown"))]
    {
        current_unix_ms_for_uuid() as u128 * 1_000_000
    }
}

fn format_uuid(b: &[u8; 16]) -> String {
    format!(
        "{:02x}{:02x}{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
        b[0], b[1], b[2], b[3],
        b[4], b[5],
        b[6], b[7],
        b[8], b[9],
        b[10], b[11], b[12], b[13], b[14], b[15],
    )
}

fn core_arg_i64(args: &JsonValue, key: &str) -> Option<i64> {
    args.get(key)
        .and_then(|v| v.as_i64().or_else(|| v.as_str().and_then(|s| s.trim().parse::<i64>().ok())))
}

fn core_value_i64(args: &JsonValue) -> Option<i64> {
    core_arg_i64(args, "value").or_else(|| {
        args.get("__input")
            .and_then(|v| v.as_i64().or_else(|| v.as_str().and_then(|s| s.trim().parse::<i64>().ok())))
    })
}

fn core_value_f64(args: &JsonValue) -> Option<f64> {
    core_arg_f64(args, "value").or_else(|| {
        args.get("__input")
            .and_then(|v| v.as_f64().or_else(|| v.as_str().and_then(|s| s.trim().parse::<f64>().ok())))
    })
}

fn json_type_name(val: &JsonValue) -> &'static str {
    match val {
        JsonValue::Null => "null",
        JsonValue::Bool(_) => "boolean",
        JsonValue::Number(_) => "number",
        JsonValue::String(_) => "string",
        JsonValue::Array(_) => "array",
        JsonValue::Object(_) => "object",
    }
}

fn compare_json_values(a: &JsonValue, b: &JsonValue) -> std::cmp::Ordering {
    use std::cmp::Ordering;
    match (a, b) {
        (JsonValue::Null, JsonValue::Null) => Ordering::Equal,
        (JsonValue::Null, _) => Ordering::Less,
        (_, JsonValue::Null) => Ordering::Greater,
        (JsonValue::Bool(x), JsonValue::Bool(y)) => x.cmp(y),
        (JsonValue::Number(x), JsonValue::Number(y)) => {
            if let (Some(xi), Some(yi)) = (x.as_i64(), y.as_i64()) {
                xi.cmp(&yi)
            } else {
                x.as_f64()
                    .unwrap_or(0.0)
                    .total_cmp(&y.as_f64().unwrap_or(0.0))
            }
        }
        (JsonValue::String(x), JsonValue::String(y)) => x.cmp(y),
        _ => core_scalar_to_key(a).cmp(&core_scalar_to_key(b)),
    }
}

fn flatten_into(items: &[JsonValue], depth: i64, out: &mut Vec<JsonValue>) {
    for item in items {
        if let JsonValue::Array(nested) = item
            && depth != 0
        {
            let next_depth = if depth < 0 { -1 } else { depth - 1 };
            flatten_into(nested, next_depth, out);
        } else {
            out.push(item.clone());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn echo_accepts_numeric_message_values() {
        let out = echo(&json!({ "message": 42 }));
        assert_eq!(out, json!({ "message": "42" }));
    }

    #[test]
    fn echo_accepts_object_message_values() {
        let out = echo(&json!({ "message": { "a": 1, "b": true } }));
        assert_eq!(out, json!({ "message": "{\"a\":1,\"b\":true}" }));
    }

    #[test]
    fn inc_and_dec_field_preserve_integer_values() {
        let inc = inc_field(&json!({ "__input": { "n": 5 }, "field": "n" }));
        assert_eq!(inc, json!({ "n": 6 }));
        assert!(inc["n"].is_i64());

        let dec = dec_field(&json!({ "__input": { "n": 5 }, "field": "n" }));
        assert_eq!(dec, json!({ "n": 4 }));
        assert!(dec["n"].is_i64());
    }

    #[test]
    fn inc_field_keeps_float_values_and_missing_field_default() {
        let float = inc_field(&json!({ "__input": { "n": 1.5 }, "field": "n" }));
        assert_eq!(float, json!({ "n": 2.5 }));

        let missing = inc_field(&json!({ "__input": {}, "field": "n" }));
        assert_eq!(missing, json!({ "n": 1.0 }));
    }

    #[test]
    fn tap_preserves_input_when_present() {
        let out = tap(&json!({ "__input": { "value": 1 }, "message": "ignored" }));
        assert_eq!(out, json!({ "value": 1 }));
    }

    #[test]
    fn math_ops_cover_mul_div_mod_round_clamp_and_neq() {
        assert_eq!(mul(&json!({ "a": 1_797_873_523_000i64, "b": 1_000_000 })), json!(1_797_873_523_000_000_000i64));
        assert_eq!(div(&json!({ "a": 10, "b": 4 })), json!(2.5));
        assert!(div(&json!({ "a": 1, "b": 0 }))["error"].is_string());
        assert_eq!(modulo(&json!({ "a": 17, "b": 5 })), json!(2));
        assert_eq!(abs(&json!({ "value": -42 })), json!(42));
        assert_eq!(round(&json!({ "value": 12.3456, "precision": 2 })), json!(12.35));
        assert_eq!(floor(&json!({ "value": 3.9 })), json!(3));
        assert_eq!(ceil(&json!({ "value": 3.1 })), json!(4));
        assert_eq!(min(&json!({ "a": 5, "b": 2 })), json!(2));
        assert_eq!(max(&json!({ "a": 5, "b": 2 })), json!(5));
        assert_eq!(clamp(&json!({ "value": 150, "min": 0, "max": 100 })), json!(100));
        assert_eq!(neq(&json!({ "a": 1, "b": 2 })), json!({ "value": true }));
    }

    #[test]
    fn collection_object_string_and_cast_ops_work() {
        assert_eq!(len(&json!({ "__input": [1, 2, 3] })), json!({ "len": 3 }));
        assert_eq!(first(&json!({ "__input": ["a", "b"] })), json!("a"));
        assert_eq!(last(&json!({ "__input": ["a", "b"] })), json!("b"));
        assert_eq!(slice(&json!({ "__input": [10, 20, 30, 40], "start": 1, "end": -1 })), json!([20, 30]));
        assert_eq!(slice(&json!({ "text": "grapheme", "start": 0, "end": 4 })), json!({ "text": "grap" }));
        assert_eq!(take(&json!({ "__input": [1, 2, 3, 4], "count": 2 })), json!([1, 2]));
        assert_eq!(skip(&json!({ "__input": [1, 2, 3, 4], "count": 2 })), json!([3, 4]));
        assert_eq!(reverse(&json!({ "__input": [1, 2, 3] })), json!([3, 2, 1]));

        let sorted = sort_by(&json!({
            "__input": [{ "n": 3 }, { "n": 1 }, { "n": 2 }],
            "field": "n",
            "desc": true
        }));
        assert_eq!(sorted, json!([{ "n": 3 }, { "n": 2 }, { "n": 1 }]));

        let uniq = unique(&json!({
            "__input": [{ "id": 1, "v": "a" }, { "id": 1, "v": "b" }, { "id": 2, "v": "c" }],
            "field": "id"
        }));
        assert_eq!(uniq.as_array().unwrap().len(), 2);

        assert_eq!(flatten(&json!({ "__input": [[1, 2], [3, [4]]] })), json!([1, 2, 3, [4]]));
        assert_eq!(flatten(&json!({ "__input": [[1, 2], [3, [4]]], "depth": -1 })), json!([1, 2, 3, 4]));
        assert_eq!(concat(&json!({ "__input": [1, 2], "right": [3, 4] })), json!([1, 2, 3, 4]));
        assert_eq!(omit(&json!({ "__input": { "a": 1, "secret": "x" }, "fields": ["secret"] })), json!({ "a": 1 }));
        assert_eq!(coalesce(&json!({ "values": [null, null, "fallback"] })), json!("fallback"));
        assert_eq!(starts_with(&json!({ "text": "loki-api", "prefix": "loki" })), json!({ "value": true }));
        assert_eq!(ends_with(&json!({ "text": "loki-api", "suffix": "api" })), json!({ "value": true }));
        assert_eq!(lines(&json!({ "text": "a\nb\r\nc" })), json!(["a", "b", "c"]));
        assert_eq!(pad_start(&json!({ "text": "7", "width": 3, "fill": "0" })), json!({ "text": "007" }));
        assert_eq!(pad_end(&json!({ "text": "ok", "width": 5, "fill": "." })), json!({ "text": "ok..." }));
        assert_eq!(to_string(&json!({ "value": 42 })), json!({ "text": "42" }));
        assert_eq!(to_number(&json!({ "value": "3.5" })), json!(3.5));
        assert_eq!(to_int(&json!({ "value": "1734790000" })), json!(1734790000i64));
        assert_eq!(to_bool(&json!({ "value": "false" })), json!({ "value": false }));
        assert_eq!(type_of(&json!({ "value": [1, 2] })), json!({ "type": "array" }));
    }

    #[test]
    fn uuid_v4_and_v7_format_and_uniqueness() {
        let a = uuid(&json!({}));
        let b = uuid(&json!({ "version": "v4" }));
        let ua = a["uuid"].as_str().expect("uuid a");
        let ub = b["uuid"].as_str().expect("uuid b");
        assert_eq!(ua.len(), 36);
        assert_eq!(&ua[14..15], "4");
        assert!(matches!(&ua[19..20], "8" | "9" | "a" | "b"));
        assert_ne!(ua, ub);
        assert_eq!(a["value"], a["uuid"]);
        assert_eq!(a["version"], "v4");

        let v7 = uuid(&json!({ "version": "v7" }));
        let u7 = v7["uuid"].as_str().expect("uuid v7");
        assert_eq!(u7.len(), 36);
        assert_eq!(&u7[14..15], "7");
        assert!(matches!(&u7[19..20], "8" | "9" | "a" | "b"));
        assert_eq!(v7["version"], "v7");

        let bad = uuid(&json!({ "version": "v9" }));
        assert!(bad.get("error").is_some());
    }

    #[test]
    fn loki_nested_logs_flat_map_index_and_pure_op_map() {
        // Real-world Loki `data.result` shape: streams containing `values: [[ts, json_line], ...]`.
        let loki_result = json!([
            {
                "stream": { "service": "billing", "level": "error" },
                "values": [
                    ["1734790001", "{\"msg\":\"card declined\",\"code\":402}"],
                    ["1734790002", "{\"msg\":\"timeout\",\"code\":504}"]
                ]
            },
            {
                "stream": { "service": "auth", "level": "info" },
                "values": [
                    ["1734790003", "{\"msg\":\"login ok\",\"code\":200}"]
                ]
            }
        ]);

        // 1. Nested path filter + group_by work on `stream.service` / `stream.level`.
        let only_errors = filter(&json!({
            "__input": loki_result,
            "field": "stream.level",
            "equals": "error"
        }));
        assert_eq!(only_errors.as_array().unwrap().len(), 1);
        assert_eq!(only_errors[0]["stream"]["service"], "billing");

        let by_service = group_by(&json!({
            "__input": loki_result,
            "field": "stream.service"
        }));
        assert_eq!(by_service["billing"].as_array().unwrap().len(), 1);
        assert_eq!(by_service["auth"].as_array().unwrap().len(), 1);

        // 2. flat_map extracts and flattens all `[ts, line]` pairs across streams.
        let rows = flat_map(&json!({ "__input": loki_result, "field": "values" }));
        assert_eq!(rows.as_array().unwrap().len(), 3);

        // 3. map(field: "1", op: "json.parse") extracts tuple index 1 and parses each JSON string!
        let parsed = map(&json!({
            "__input": rows,
            "field": "1",
            "op": "json.parse"
        }));
        assert_eq!(
            parsed,
            json!([
                { "msg": "card declined", "code": 402 },
                { "msg": "timeout", "code": 504 },
                { "msg": "login ok", "code": 200 }
            ])
        );

        // 4. Pure op mapping with extra args (e.g. core.replace) works too.
        let cleaned = map(&json!({
            "items": ["a-1", "b-2"],
            "op": "core.replace",
            "args": { "from": "-", "to": "_" }
        }));
        assert_eq!(cleaned, json!([{ "text": "a_1" }, { "text": "b_2" }]));

        // 5. Effectful ops (http.get, io.read_text) are refused by core.map(op:).
        let refused = map(&json!({
            "items": ["https://example.com"],
            "op": "http.get"
        }));
        assert!(
            refused["error"].as_str().unwrap_or("").contains("not pure"),
            "expected pure-only refusal, got: {refused}"
        );
    }

    #[test]
    fn core_text_ops_compose_over_piped_text_objects() {
        let trimmed = trim(&json!({ "text": "  hello  " }));
        assert_eq!(trimmed, json!({ "text": "hello" }));
        let loud = upper(&json!({ "__input": trimmed }));
        assert_eq!(loud, json!({ "text": "HELLO" }));
    }
}

