use crate::{encode, url as url_mod};
use serde_json::{Map, Value as JsonValue, json};
use std::time::Duration;

const DEFAULT_TIMEOUT_MS: u64 = 15_000;

/// Legacy helper kept for direct internal callers (`method`, `url`, optional JSON `body`).
pub fn request(method: &str, url: &str, body: Option<&JsonValue>) -> JsonValue {
    let mut args = Map::new();
    args.insert("url".to_string(), JsonValue::String(url.to_string()));
    if let Some(b) = body {
        args.insert("body".to_string(), b.clone());
    }
    call(method, &JsonValue::Object(args))
}

/// Full HTTP request handler for `http.{get, post, put, patch, delete, head, request}`.
///
/// Supported args:
/// - `url` (required; also falls back to piped `__input.url`)
/// - `method` (used by `http.request`, defaults to `"GET"`)
/// - `params` (object of query params; percent-encoded and appended to `url`)
/// - `headers` (object of request headers)
/// - `bearer` (string; sets `Authorization: Bearer <token>` if not set in `headers`)
/// - `basic` (object `{ user / username, password }`; sets `Authorization: Basic ...`)
/// - `body` (any JSON value; serialized as JSON unless string + non-JSON `Content-Type`)
/// - `form` (object; serialized as `application/x-www-form-urlencoded`)
/// - `timeout_ms` (number; overrides 15,000ms default)
/// - `parse_json` (bool; auto-parses JSON when Content-Type is JSON or `parse_json: true`)
pub fn call(default_method: &str, args: &JsonValue) -> JsonValue {
    let method_str = if default_method.is_empty() {
        arg_str(args, "method")
            .unwrap_or_else(|| "GET".to_string())
            .trim()
            .to_ascii_uppercase()
    } else {
        default_method.trim().to_ascii_uppercase()
    };

    let raw_url = arg_str(args, "url").unwrap_or_default();
    let final_url = match args.get("params").and_then(|v| v.as_object()) {
        Some(params) => url_mod::append_query_params(&raw_url, params),
        None => raw_url,
    };

    if !final_url.starts_with("http://") && !final_url.starts_with("https://") {
        return error_response(
            &method_str,
            &final_url,
            "host http adapter supports only http:// and https:// URLs".to_string(),
        );
    }

    let method = match ehttp::Method::parse(&method_str) {
        Ok(m) => m,
        Err(_) => {
            return error_response(
                &method_str,
                &final_url,
                format!("unsupported HTTP method '{method_str}'"),
            );
        }
    };

    let mut headers_list: Vec<(String, String)> = Vec::new();
    if let Some(hdrs) = args.get("headers").and_then(|v| v.as_object()) {
        for (k, v) in hdrs {
            if v.is_null() {
                continue;
            }
            let val = match v {
                JsonValue::String(s) => s.clone(),
                JsonValue::Number(n) => n.to_string(),
                JsonValue::Bool(b) => b.to_string(),
                other => serde_json::to_string(other).unwrap_or_default(),
            };
            upsert_header(&mut headers_list, k, val);
        }
    }

    // Convenience auth shorthands (only applied if caller did not set Authorization).
    if !has_header(&headers_list, "authorization") {
        if let Some(token) = args
            .get("bearer")
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
        {
            headers_list.push(("Authorization".to_string(), format!("Bearer {token}")));
        } else if let Some(basic) = args.get("basic").and_then(|v| v.as_object()) {
            let user = basic
                .get("user")
                .or_else(|| basic.get("username"))
                .and_then(|v| v.as_str())
                .unwrap_or("");
            let password = basic
                .get("password")
                .or_else(|| basic.get("pass"))
                .and_then(|v| v.as_str())
                .unwrap_or("");
            let creds = format!("{user}:{password}");
            let encoded = encode::base64_encode_bytes(creds.as_bytes(), false, false);
            headers_list.push(("Authorization".to_string(), format!("Basic {encoded}")));
        }
    }

    if !has_header(&headers_list, "accept") {
        headers_list.push(("Accept".to_string(), "*/*".to_string()));
    }

    // Resolve request payload (`form` or `body`).
    let body_value = args
        .get("body")
        .filter(|v| !v.is_null())
        .cloned()
        .or_else(|| {
            args.get("__input")
                .and_then(|v| v.as_object())
                .and_then(|obj| obj.get("body"))
                .filter(|v| !v.is_null())
                .cloned()
        });

    let payload = if let Some(form) = args.get("form").and_then(|v| v.as_object()) {
        if !has_header(&headers_list, "content-type") {
            headers_list.push((
                "Content-Type".to_string(),
                "application/x-www-form-urlencoded".to_string(),
            ));
        }
        url_mod::encode_form_params(form).into_bytes()
    } else if let Some(body) = body_value {
        let explicit_ct =
            header_value(&headers_list, "content-type").map(|s| s.to_ascii_lowercase());
        let send_raw_string = matches!(&body, JsonValue::String(_))
            && explicit_ct
                .as_deref()
                .is_some_and(|ct| !ct.contains("json"));
        if send_raw_string {
            body.as_str().unwrap_or_default().as_bytes().to_vec()
        } else {
            if !has_header(&headers_list, "content-type") {
                headers_list.push(("Content-Type".to_string(), "application/json".to_string()));
            }
            serde_json::to_vec(&body).unwrap_or_else(|_| b"null".to_vec())
        }
    } else {
        Vec::new()
    };

    let timeout_ms = args
        .get("timeout_ms")
        .and_then(|v| {
            v.as_u64().or_else(|| {
                v.as_f64()
                    .filter(|f| f.is_finite() && *f > 0.0)
                    .map(|f| f as u64)
            })
        })
        .unwrap_or(DEFAULT_TIMEOUT_MS)
        .max(1);

    let mut req_headers = ehttp::Headers::default();
    for (k, v) in headers_list {
        req_headers.insert(k, v);
    }

    let mut ehttp_request = ehttp::Request::new(method, &final_url, req_headers);
    ehttp_request.body = payload;
    ehttp_request.timeout = Some(Duration::from_millis(timeout_ms));

    let response = match ehttp::fetch_blocking(&ehttp_request) {
        Ok(resp) => resp,
        Err(err) => {
            return error_response(&method_str, &final_url, format!("request failed: {err}"));
        }
    };

    let response_body = String::from_utf8_lossy(&response.bytes).to_string();
    let status_line = format!("HTTP {} {}", response.status, response.status_text);
    let ok = (200..300).contains(&response.status);

    let mut resp_headers = Map::new();
    for (k, v) in &response.headers.headers {
        let key = k.to_ascii_lowercase();
        match resp_headers.get_mut(&key) {
            None => {
                resp_headers.insert(key, JsonValue::String(v.clone()));
            }
            Some(JsonValue::String(existing)) => {
                existing.push_str(", ");
                existing.push_str(v);
            }
            _ => {}
        }
    }

    let content_type_is_json = response
        .headers
        .get("content-type")
        .is_some_and(|ct| ct.to_ascii_lowercase().contains("json"));
    let parse_json_opt = args.get("parse_json").and_then(|v| v.as_bool());
    let should_parse_json = match parse_json_opt {
        Some(true) => true,
        Some(false) => false,
        None => content_type_is_json,
    };

    let parsed_json = if should_parse_json && !response_body.trim().is_empty() {
        serde_json::from_str::<JsonValue>(&response_body).unwrap_or(JsonValue::Null)
    } else {
        JsonValue::Null
    };

    json!({
        "method": method_str,
        "url": final_url,
        "status": response.status,
        "ok": ok,
        "status_line": status_line,
        "headers": resp_headers,
        "body": response_body,
        "json": parsed_json,
    })
}

fn error_response(method: &str, url: &str, error: String) -> JsonValue {
    json!({
        "error": error,
        "method": method,
        "url": url,
        "ok": false,
    })
}

fn arg_str(args: &JsonValue, key: &str) -> Option<String> {
    args.get(key)
        .and_then(|v| v.as_str())
        .map(ToOwned::to_owned)
        .or_else(|| {
            args.get("__input")
                .and_then(|v| v.as_object())
                .and_then(|obj| obj.get(key))
                .and_then(|v| v.as_str())
                .map(ToOwned::to_owned)
        })
}

fn has_header(headers: &[(String, String)], name_lower: &str) -> bool {
    headers
        .iter()
        .any(|(k, _)| k.eq_ignore_ascii_case(name_lower))
}

fn header_value<'a>(headers: &'a [(String, String)], name_lower: &str) -> Option<&'a str> {
    headers
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case(name_lower))
        .map(|(_, v)| v.as_str())
}

fn upsert_header(headers: &mut Vec<(String, String)>, key: &str, value: String) {
    if let Some(existing) = headers
        .iter_mut()
        .find(|(k, _)| k.eq_ignore_ascii_case(key))
    {
        existing.1 = value;
    } else {
        headers.push((key.to_string(), value));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::thread;

    fn spawn_once_server(
        status: &str,
        content_type: &str,
        resp_body: &str,
    ) -> (String, thread::JoinHandle<String>) {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind ephemeral port");
        let addr = listener.local_addr().expect("local addr");
        let status = status.to_string();
        let content_type = content_type.to_string();
        let resp_body = resp_body.to_string();

        let handle = thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("accept");
            let mut raw = Vec::new();
            let mut chunk = [0u8; 4096];
            let header_end = loop {
                let n = stream.read(&mut chunk).unwrap_or(0);
                if n == 0 {
                    break raw.len();
                }
                raw.extend_from_slice(&chunk[..n]);
                if let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
                    break pos + 4;
                }
            };
            let headers_str = String::from_utf8_lossy(&raw[..header_end]).to_ascii_lowercase();
            let content_len = headers_str
                .lines()
                .find_map(|line| {
                    line.strip_prefix("content-length:")
                        .and_then(|v| v.trim().parse::<usize>().ok())
                })
                .unwrap_or(0);
            while raw.len() < header_end + content_len {
                let n = stream.read(&mut chunk).unwrap_or(0);
                if n == 0 {
                    break;
                }
                raw.extend_from_slice(&chunk[..n]);
            }
            let raw_req = String::from_utf8_lossy(&raw).to_string();
            let response = format!(
                "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nX-Test: yes\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{resp_body}",
                resp_body.len()
            );
            let _ = stream.write_all(response.as_bytes());
            raw_req
        });

        (format!("http://{addr}"), handle)
    }

    #[test]
    fn get_with_encoded_params_headers_and_json_response() {
        let (base, handle) = spawn_once_server(
            "200 OK",
            "application/json",
            r#"{"status":"success","data":{"result":[{"metric":"ok"}]}}"#,
        );

        let out = call(
            "GET",
            &json!({
                "url": format!("{base}/loki/api/v1/query_range"),
                "params": {
                    "query": r#"{app="api"} |= "error""#,
                    "since": "15m",
                    "limit": 100
                },
                "headers": { "X-Scope-OrgID": "tenant-1" },
                "bearer": "tok_123",
                "timeout_ms": 5000
            }),
        );

        let raw_req = handle.join().expect("server thread");
        let req_lower = raw_req.to_ascii_lowercase();
        assert!(
            raw_req.starts_with(
                "GET /loki/api/v1/query_range?limit=100&query=%7Bapp%3D%22api%22%7D%20%7C%3D%20%22error%22&since=15m HTTP/1.1"
            ),
            "unexpected request line: {raw_req}"
        );
        assert!(req_lower.contains("authorization: bearer tok_123"));
        assert!(req_lower.contains("x-scope-orgid: tenant-1"));

        assert_eq!(out["status"], json!(200));
        assert_eq!(out["ok"], json!(true));
        assert_eq!(out["headers"]["x-test"], json!("yes"));
        assert_eq!(out["json"]["status"], json!("success"));
        assert_eq!(out["json"]["data"]["result"][0]["metric"], json!("ok"));
    }

    #[test]
    fn post_form_and_basic_auth() {
        let (base, handle) =
            spawn_once_server("201 Created", "application/json", r#"{"created":true}"#);

        let out = call(
            "POST",
            &json!({
                "url": format!("{base}/token"),
                "basic": { "user": "alice", "password": "secret" },
                "form": { "grant_type": "client_credentials", "scope": "read write" }
            }),
        );

        let raw_req = handle.join().expect("server thread");
        let req_lower = raw_req.to_ascii_lowercase();
        assert!(raw_req.starts_with("POST /token HTTP/1.1"));
        assert!(req_lower.contains("authorization: basic ywxpy2u6c2vjcmv0"));
        assert!(req_lower.contains("content-type: application/x-www-form-urlencoded"));
        assert!(raw_req.ends_with("grant_type=client_credentials&scope=read%20write"));
        assert_eq!(out["status"], json!(201));
        assert_eq!(out["ok"], json!(true));
        assert_eq!(out["json"]["created"], json!(true));
    }

    #[test]
    fn custom_method_put_and_delete() {
        let (base, handle) = spawn_once_server("200 OK", "application/json", r#"{"updated":1}"#);
        let out = call(
            "PUT",
            &json!({
                "url": format!("{base}/items/42"),
                "body": { "name": "demo" }
            }),
        );
        let raw_req = handle.join().expect("server thread");
        assert!(raw_req.starts_with("PUT /items/42 HTTP/1.1"));
        assert!(raw_req.ends_with(r#"{"name":"demo"}"#));
        assert_eq!(out["json"]["updated"], json!(1));
    }
}
