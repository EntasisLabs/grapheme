use serde_json::{json, Value as JsonValue};

pub fn to_list(args: &JsonValue) -> JsonValue {
    let text = arg_text(args, "text");
    let mut reader = csv::ReaderBuilder::new()
        .has_headers(true)
        .from_reader(text.as_bytes());

    let headers = match reader.headers() {
        Ok(h) => h.iter().map(|s| s.to_string()).collect::<Vec<_>>(),
        Err(err) => return json!({ "error": format!("csv header parse failed: {err}") }),
    };

    let mut rows = Vec::new();
    for record in reader.records() {
        let record = match record {
            Ok(r) => r,
            Err(err) => return json!({ "error": format!("csv row parse failed: {err}") }),
        };

        let mut obj = serde_json::Map::new();
        for (idx, value) in record.iter().enumerate() {
            let key = headers
                .get(idx)
                .cloned()
                .unwrap_or_else(|| format!("col_{idx}"));
            obj.insert(key, JsonValue::String(value.to_string()));
        }
        rows.push(JsonValue::Object(obj));
    }

    JsonValue::Array(rows)
}

pub fn stringify(args: &JsonValue) -> JsonValue {
    let rows_val = args
        .get("rows")
        .or_else(|| args.get("items"))
        .or_else(|| args.get("__input"));
    let Some(rows) = rows_val.and_then(|v| v.as_array()) else {
        return json!({ "error": "csv.stringify requires 'rows' array" });
    };

    let delimiter = match args.get("delimiter").and_then(|v| v.as_str()) {
        Some(s) if s.len() == 1 && s.is_ascii() => s.as_bytes()[0],
        Some(s) => {
            return json!({
                "error": format!("csv.stringify delimiter must be a single ASCII byte, got '{s}'")
            });
        }
        None => b',',
    };

    let include_headers = args
        .get("include_headers")
        .and_then(|v| v.as_bool())
        .unwrap_or(true);

    let explicit_headers: Option<Vec<String>> = args
        .get("headers")
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .map(|v| v.as_str().map(ToOwned::to_owned).unwrap_or_else(|| v.to_string()))
                .collect()
        });

    let mut wtr = csv::WriterBuilder::new()
        .delimiter(delimiter)
        .from_writer(Vec::new());

    let columns: Vec<String>;
    if rows.iter().any(|r| r.is_object()) {
        columns = match explicit_headers {
            Some(h) => h,
            None => {
                let mut cols: Vec<String> = Vec::new();
                for row in rows {
                    if let Some(obj) = row.as_object() {
                        for key in obj.keys() {
                            if !cols.iter().any(|existing| existing == key) {
                                cols.push(key.clone());
                            }
                        }
                    }
                }
                cols
            }
        };

        if include_headers && !columns.is_empty()
            && let Err(err) = wtr.write_record(&columns)
        {
            return json!({ "error": format!("csv header write failed: {err}") });
        }

        for row in rows {
            let record: Vec<String> = match row.as_object() {
                Some(obj) => columns
                    .iter()
                    .map(|col| obj.get(col).map(cell_to_string).unwrap_or_default())
                    .collect(),
                None => vec![cell_to_string(row)],
            };
            if let Err(err) = wtr.write_record(&record) {
                return json!({ "error": format!("csv row write failed: {err}") });
            }
        }
    } else {
        columns = explicit_headers.unwrap_or_default();
        if include_headers && !columns.is_empty()
            && let Err(err) = wtr.write_record(&columns)
        {
            return json!({ "error": format!("csv header write failed: {err}") });
        }

        for row in rows {
            let record: Vec<String> = match row.as_array() {
                Some(arr) => arr.iter().map(cell_to_string).collect(),
                None => vec![cell_to_string(row)],
            };
            if let Err(err) = wtr.write_record(&record) {
                return json!({ "error": format!("csv row write failed: {err}") });
            }
        }
    }

    let bytes = match wtr.into_inner() {
        Ok(b) => b,
        Err(err) => return json!({ "error": format!("csv flush failed: {err}") }),
    };
    let text = String::from_utf8_lossy(&bytes).into_owned();
    json!({
        "text": text,
        "rows": rows.len(),
        "columns": columns,
    })
}

fn cell_to_string(value: &JsonValue) -> String {
    match value {
        JsonValue::Null => String::new(),
        JsonValue::String(s) => s.clone(),
        JsonValue::Bool(b) => b.to_string(),
        JsonValue::Number(n) => n.to_string(),
        other => serde_json::to_string(other).unwrap_or_default(),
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
    fn stringify_objects_roundtrips_with_to_list() {
        let out = stringify(&json!({
            "rows": [
                { "name": "Alice", "note": "hello, world", "score": 95 },
                { "name": "Bob", "note": "line \"quoted\"", "score": 88 }
            ],
            "headers": ["name", "score", "note"]
        }));
        assert!(out.get("error").is_none(), "{out}");
        assert_eq!(out["rows"], 2);
        assert_eq!(out["columns"], json!(["name", "score", "note"]));
        let text = out["text"].as_str().expect("csv text");
        assert!(text.starts_with("name,score,note\n"));

        let parsed = to_list(&json!({ "text": text }));
        assert_eq!(
            parsed,
            json!([
                { "name": "Alice", "score": "95", "note": "hello, world" },
                { "name": "Bob", "score": "88", "note": "line \"quoted\"" }
            ])
        );
    }

    #[test]
    fn stringify_supports_custom_delimiter_and_arrays() {
        let out = stringify(&json!({
            "rows": [[1, 2], [3, 4]],
            "headers": ["a", "b"],
            "delimiter": "\t"
        }));
        assert_eq!(out["text"], "a\tb\n1\t2\n3\t4\n");
    }
}
