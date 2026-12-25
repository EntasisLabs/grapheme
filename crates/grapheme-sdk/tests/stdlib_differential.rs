//! RFC-0019 Stage 3 differential tests: `std::encode`, `std::url`, and
//! `std::json` against the read-only `crates/grapheme-stdlib` reference ops.

use grapheme_compiler::compile;
use grapheme_sdk::GraphemeEngine;
use grapheme_stdlib::{encode, json as json_ops, url};
use serde_json::{json, Map, Value};

const DRIVER: &str = r#"
import { HexEncode, HexDecode, Base64Encode, Base64Decode } from "std::encode"
import { Encode, EncodeUri, Decode, DecodePlus, QueryParse, QueryStringifyMap, Parse as ParseUrl, Build, QueryParam } from "std::url"
import { Parse as ParseJson, Stringify, JsonValue } from "std::json"

query EncHex(s: String) -> String {
    return HexEncode(s: s)
}

query DecHex(s: String) -> String {
    return HexDecode(s: s).text
}

query DecHexOk(s: String) -> Bool {
    return HexDecode(s: s).ok
}

query DecHexErr(s: String) -> String {
    return HexDecode(s: s).error
}

query EncB64(s: String) -> String {
    return Base64Encode(s: s)
}

query DecB64(s: String) -> String {
    return Base64Decode(s: s).text
}

query DecB64Ok(s: String) -> Bool {
    return Base64Decode(s: s).ok
}

query DecB64Err(s: String) -> String {
    return Base64Decode(s: s).error
}

query EncUrl(s: String) -> String {
    return Encode(s: s)
}

query EncUri(s: String) -> String {
    return EncodeUri(s: s)
}

query DecUrl(s: String) -> String {
    return Decode(s: s).text
}

query DecUrlOk(s: String) -> Bool {
    return Decode(s: s).ok
}

query DecUrlErr(s: String) -> String {
    return Decode(s: s).error
}

query DecUrlPlus(s: String) -> String {
    return DecodePlus(s: s).text
}

query StringifyQuery(params: Map<String, String>) -> String {
    return QueryStringifyMap(params: params)
}

query ParseQueryKeys(query: String) -> [String] {
    let parsed = QueryParse(query: query)
    let mut keys: [String] = []
    for item in parsed.params {
        keys = keys.push(item.key)
    }
    return keys
}

query ParseQueryFirst(query: String, key: String) -> String {
    let parsed = QueryParse(query: query)
    for item in parsed.params {
        if item.key == key {
            return item.values.get(0) ?? ""
        }
    }
    return ""
}

query ParseQueryCount(query: String, key: String) -> Int {
    let parsed = QueryParse(query: query)
    for item in parsed.params {
        if item.key == key {
            return item.values.len()
        }
    }
    return 0
}

query UrlScheme(url: String) -> String {
    return ParseUrl(url: url).parsed.scheme ?? ""
}

query UrlHost(url: String) -> String {
    return ParseUrl(url: url).parsed.host ?? ""
}

query UrlPort(url: String) -> Int {
    return ParseUrl(url: url).parsed.port ?? 0
}

query UrlPath(url: String) -> String {
    return ParseUrl(url: url).parsed.path
}

query UrlQuery(url: String) -> String {
    return ParseUrl(url: url).parsed.query ?? ""
}

query UrlFragment(url: String) -> String {
    return ParseUrl(url: url).parsed.fragment ?? ""
}

query BuildUrl(base: String, path: String, params: Map<String, String>, fragment: String) -> String {
    let mut list: [QueryParam] = []
    for (k, v) in params {
        let mut values: [String] = []
        values = values.push(v)
        list = list.push(QueryParam { key: k, values: values })
    }
    return Build(base: base, path: path, params: list, fragment: fragment).text
}

query JsonRoundTrip(text: String) -> String {
    return Stringify(value: ParseJson(text: text).value)
}

query JsonOk(text: String) -> Bool {
    return ParseJson(text: text).ok
}

query JsonErr(text: String) -> String {
    return ParseJson(text: text).error
}

query JsonIsInt(text: String) -> Bool {
    return match ParseJson(text: text).value {
        JsonValue::Int(_) => true,
        _ => false
    }
}

query JsonInt(text: String) -> Int {
    return match ParseJson(text: text).value {
        JsonValue::Int(n) => n,
        _ => 0
    }
}

query JsonFloat(text: String) -> Float {
    return match ParseJson(text: text).value {
        JsonValue::Float(n) => n,
        JsonValue::Int(n) => n as Float,
        _ => 0.0
    }
}

query JsonRoundTripFloat(text: String) -> Float {
    let once = Stringify(value: ParseJson(text: text).value)
    return match ParseJson(text: once).value {
        JsonValue::Float(n) => n,
        JsonValue::Int(n) => n as Float,
        _ => 0.0
    }
}
"#;

fn engine_and_compilation() -> (GraphemeEngine, grapheme_compiler::CompilationArtifact) {
    let compilation = compile(DRIVER).expect("stage 3 driver should compile");
    (GraphemeEngine::builder().build(), compilation)
}

fn eval(engine: &GraphemeEngine, compilation: &grapheme_compiler::CompilationArtifact, op: &str, args: Value) -> Value {
    engine
        .eval_statement_op(compilation, op, &args)
        .unwrap_or_else(|err| panic!("{op} failed: {err}"))
}

#[test]
fn encode_hex_and_base64_match_grapheme_stdlib() {
    let (engine, compilation) = engine_and_compilation();
    for text in ["", "grapheme", "user:p@ss+word/1", "subjects?_d=1", "café"] {
        let hex_ref = encode::hex(&json!({ "text": text }));
        let hex_got = eval(&engine, &compilation, "EncHex", json!({ "s": text }));
        assert_eq!(hex_got, hex_ref["text"], "hex encode {text:?}");

        let hex_text = hex_ref["text"].as_str().unwrap();
        let hex_dec_ref = encode::hex_decode(&json!({ "text": hex_text }));
        let hex_dec_got = eval(&engine, &compilation, "DecHex", json!({ "s": hex_text }));
        assert_eq!(hex_dec_got, hex_dec_ref["text"], "hex decode {hex_text}");

        let b64_ref = encode::base64(&json!({ "text": text }));
        let b64_got = eval(&engine, &compilation, "EncB64", json!({ "s": text }));
        assert_eq!(b64_got, b64_ref["text"], "base64 encode {text:?}");

        let b64_text = b64_ref["text"].as_str().unwrap();
        let b64_dec_ref = encode::base64_decode(&json!({ "text": b64_text }));
        let b64_dec_got = eval(&engine, &compilation, "DecB64", json!({ "s": b64_text }));
        assert_eq!(b64_dec_got, b64_dec_ref["text"], "base64 decode {b64_text}");
    }

    let upper = eval(&engine, &compilation, "DecHex", json!({ "s": "  0x6772617068656D65  " }));
    assert_eq!(upper, json!("grapheme"));
    let unpadded = encode::base64(&json!({ "text": "subjects?_d=1", "url_safe": true, "no_pad": true }));
    let unpadded_dec = eval(
        &engine,
        &compilation,
        "DecB64",
        json!({ "s": unpadded["text"] }),
    );
    assert_eq!(unpadded_dec, json!("subjects?_d=1"));
}

#[test]
fn encode_error_cases_fail_cleanly() {
    let (engine, compilation) = engine_and_compilation();
    let odd = encode::hex_decode(&json!({ "text": "abc" }));
    assert!(odd.get("error").is_some());
    assert_eq!(eval(&engine, &compilation, "DecHexOk", json!({ "s": "abc" })), json!(false));
    let odd_got = eval(&engine, &compilation, "DecHexErr", json!({ "s": "abc" }));
    assert!(odd_got.as_str().unwrap_or("").contains("even number of digits"), "{odd_got}");

    let bad_hex = encode::hex_decode(&json!({ "text": "zz" }));
    assert!(bad_hex.get("error").is_some());
    assert_eq!(eval(&engine, &compilation, "DecHexOk", json!({ "s": "zz" })), json!(false));
    let bad_hex_got = eval(&engine, &compilation, "DecHexErr", json!({ "s": "zz" }));
    assert!(bad_hex_got.as_str().unwrap_or("").contains("invalid hex digit"), "{bad_hex_got}");

    let bad_b64 = encode::base64_decode(&json!({ "text": "!!!!" }));
    assert!(bad_b64.get("error").is_some());
    assert_eq!(eval(&engine, &compilation, "DecB64Ok", json!({ "s": "!!!!" })), json!(false));
    let bad_b64_got = eval(&engine, &compilation, "DecB64Err", json!({ "s": "!!!!" }));
    assert!(bad_b64_got.as_str().unwrap_or("").contains("invalid base64"), "{bad_b64_got}");
}

#[test]
fn url_encode_decode_query_parse_and_build_match_grapheme_stdlib() {
    let (engine, compilation) = engine_and_compilation();
    let logql = r#"{app="api", env=~"prod.*"} |= "error""#;
    let enc_ref = url::encode(&json!({ "text": logql }));
    let enc_got = eval(&engine, &compilation, "EncUrl", json!({ "s": logql }));
    assert_eq!(enc_got, enc_ref["text"]);

    let uri_ref = url::encode(&json!({ "text": "https://example.com/a b", "component": false }));
    let uri_got = eval(
        &engine,
        &compilation,
        "EncUri",
        json!({ "s": "https://example.com/a b" }),
    );
    assert_eq!(uri_got, uri_ref["text"]);

    let dec_ref = url::decode(&json!({ "text": enc_ref["text"] }));
    let dec_got = eval(
        &engine,
        &compilation,
        "DecUrl",
        json!({ "s": enc_ref["text"] }),
    );
    assert_eq!(dec_got, dec_ref["text"]);

    let plus_ref = url::decode(&json!({ "text": "a+b", "plus_as_space": true }));
    let plus_got = eval(&engine, &compilation, "DecUrlPlus", json!({ "s": "a+b" }));
    assert_eq!(plus_got, plus_ref["text"]);

    let mut params = Map::new();
    params.insert("query".into(), json!(r#"{app="api"}"#));
    params.insert("limit".into(), json!("100"));
    params.insert("since".into(), json!("15m"));
    let qs_ref = url::query_stringify(&json!({ "params": params }));
    let qs_got = eval(
        &engine,
        &compilation,
        "StringifyQuery",
        json!({ "params": { "query": r#"{app="api"}"#, "limit": "100", "since": "15m" } }),
    );
    assert_eq!(qs_got, qs_ref["query"]);

    let parsed_ref = url::query_parse(&json!({ "query": qs_ref["query"] }));
    let keys = eval(
        &engine,
        &compilation,
        "ParseQueryKeys",
        json!({ "query": qs_ref["query"] }),
    );
    let mut expected_keys: Vec<String> = parsed_ref["params"]
        .as_object()
        .unwrap()
        .keys()
        .cloned()
        .collect();
    expected_keys.sort();
    assert_eq!(keys, json!(expected_keys));
    let limit = eval(
        &engine,
        &compilation,
        "ParseQueryFirst",
        json!({ "query": qs_ref["query"], "key": "limit" }),
    );
    assert_eq!(limit, parsed_ref["params"]["limit"]);

    let repeated = url::query_parse(&json!({ "query": "tag=a&tag=b" }));
    assert_eq!(repeated["params"]["tag"], json!(["a", "b"]));
    let count = eval(
        &engine,
        &compilation,
        "ParseQueryCount",
        json!({ "query": "tag=a&tag=b", "key": "tag" }),
    );
    assert_eq!(count, json!(2));

    let built_ref = url::build(&json!({
        "base": "https://loki.internal:3100/",
        "path": "/loki/api/v1/query_range",
        "params": { "query": "{job=\"varlogs\"}", "limit": "50" },
        "fragment": "top"
    }));
    let built_got = eval(
        &engine,
        &compilation,
        "BuildUrl",
        json!({
            "base": "https://loki.internal:3100/",
            "path": "/loki/api/v1/query_range",
            "params": { "query": "{job=\"varlogs\"}", "limit": "50" },
            "fragment": "top"
        }),
    );
    assert_eq!(built_got, built_ref["url"]);

    let parsed_url = url::parse(&json!({ "url": built_ref["url"] }));
    let url_text = built_ref["url"].as_str().unwrap();
    assert_eq!(
        eval(&engine, &compilation, "UrlScheme", json!({ "url": url_text })),
        parsed_url["scheme"]
    );
    assert_eq!(
        eval(&engine, &compilation, "UrlHost", json!({ "url": url_text })),
        parsed_url["host"]
    );
    assert_eq!(
        eval(&engine, &compilation, "UrlPort", json!({ "url": url_text })),
        parsed_url["port"]
    );
    assert_eq!(
        eval(&engine, &compilation, "UrlPath", json!({ "url": url_text })),
        parsed_url["path"]
    );
    assert_eq!(
        eval(&engine, &compilation, "UrlQuery", json!({ "url": url_text })),
        parsed_url["query"]
    );
    assert_eq!(
        eval(&engine, &compilation, "UrlFragment", json!({ "url": url_text })),
        parsed_url["fragment"]
    );
}

#[test]
fn url_error_cases_fail_cleanly() {
    let (engine, compilation) = engine_and_compilation();
    let truncated = url::decode(&json!({ "text": "%2" }));
    assert!(truncated.get("error").is_some());
    assert_eq!(eval(&engine, &compilation, "DecUrlOk", json!({ "s": "%2" })), json!(false));
    let truncated_got = eval(&engine, &compilation, "DecUrlErr", json!({ "s": "%2" }));
    assert!(truncated_got.as_str().unwrap_or("").contains("percent-escape"), "{truncated_got}");

    let bad = url::decode(&json!({ "text": "%ZZ" }));
    assert!(bad.get("error").is_some());
    assert_eq!(eval(&engine, &compilation, "DecUrlOk", json!({ "s": "%ZZ" })), json!(false));
    let bad_got = eval(&engine, &compilation, "DecUrlErr", json!({ "s": "%ZZ" }));
    assert!(bad_got.as_str().unwrap_or("").contains("percent-escape"), "{bad_got}");
}

#[test]
fn json_parse_and_stringify_match_grapheme_stdlib() {
    let (engine, compilation) = engine_and_compilation();
    for text in [
        "null",
        "true",
        "false",
        "0",
        "-12",
        "\"hi\"",
        "[1,2,3]",
        "{\"a\":1,\"b\":true}",
        " { \"b\": [1, true, null, \"x\"], \"a\": { \"k\": 2 } } ",
        "\"\\\"\\\\\\/\\b\\f\\n\\r\\t\\u0041\"",
        "\"café\"",
        "\"\\u00e9\"",
        "\"\\u4e2d\"",
        "\"\\uD83D\\uDE00\"",
        "-9223372036854775808",
    ] {
        let parsed = json_ops::parse(&json!({ "text": text }));
        assert!(parsed.get("error").is_none(), "reference parse failed for {text}: {parsed}");
        let compact = json_ops::stringify(&json!({ "value": parsed }));
        let got = eval(&engine, &compilation, "JsonRoundTrip", json!({ "text": text }));
        assert_eq!(got, compact["text"], "json round trip {text}");
    }
}

#[test]
fn json_error_cases_fail_cleanly() {
    let (engine, compilation) = engine_and_compilation();
    for text in ["", "{", "[1,]", "{\"a\":}", "tru", "01", "\"unterminated"] {
        let parsed = json_ops::parse(&json!({ "text": text }));
        assert!(
            parsed.get("error").is_some(),
            "reference should reject {text:?}: {parsed}"
        );
        assert_eq!(eval(&engine, &compilation, "JsonOk", json!({ "text": text })), json!(false));
        let got = eval(&engine, &compilation, "JsonErr", json!({ "text": text }));
        let msg = got.as_str().unwrap_or("");
        assert!(
            msg.contains("JSON") || msg.contains("json") || !msg.is_empty(),
            "unexpected error for {text:?}: {got}"
        );
    }
}

#[test]
fn hardened_stage3_cases_match_or_fail_cleanly() {
    let (engine, compilation) = engine_and_compilation();

    let utf8_hex = encode::hex_decode(&json!({ "text": "c3a9f09f9880" }));
    assert_eq!(
        eval(&engine, &compilation, "DecHex", json!({ "s": "c3a9f09f9880" })),
        utf8_hex["text"]
    );
    let utf8_b64 = encode::base64_decode(&json!({ "text": "w6nwn5iA" }));
    assert_eq!(
        eval(&engine, &compilation, "DecB64", json!({ "s": "w6nwn5iA" })),
        utf8_b64["text"]
    );
    assert_eq!(
        eval(&engine, &compilation, "DecHex", json!({ "s": "0X6772617068656D65" })),
        json!("grapheme")
    );

    for pad in ["=", "==", "AB=", "AAA=="] {
        let reference = encode::base64_decode(&json!({ "text": pad }));
        let ok = eval(&engine, &compilation, "DecB64Ok", json!({ "s": pad }));
        if reference.get("error").is_some() {
            assert_eq!(ok, json!(false), "base64 {pad:?} should fail");
        } else {
            assert_eq!(ok, json!(true), "base64 {pad:?} should match crate");
            assert_eq!(
                eval(&engine, &compilation, "DecB64", json!({ "s": pad })),
                reference["text"]
            );
        }
    }

    let pct = url::decode(&json!({ "text": "%C3%A9%F0%9F%98%80" }));
    assert_eq!(
        eval(&engine, &compilation, "DecUrl", json!({ "s": "%C3%A9%F0%9F%98%80" })),
        pct["text"]
    );
    let bad_utf8 = url::decode(&json!({ "text": "%FF" }));
    assert!(bad_utf8.get("error").is_some());
    assert_eq!(eval(&engine, &compilation, "DecUrlOk", json!({ "s": "%FF" })), json!(false));
    let overlong = url::decode(&json!({ "text": "%C0%80" }));
    assert!(overlong.get("error").is_some());
    assert_eq!(eval(&engine, &compilation, "DecUrlOk", json!({ "s": "%C0%80" })), json!(false));

    assert_eq!(
        eval(&engine, &compilation, "JsonOk", json!({ "text": "\"\\uD800\"" })),
        json!(false)
    );
    let huge = json_ops::parse(&json!({ "text": "1e999999999" }));
    assert!(huge.get("error").is_some());
    assert_eq!(
        eval(&engine, &compilation, "JsonOk", json!({ "text": "1e999999999" })),
        json!(false)
    );
    let overflow = json_ops::parse(&json!({ "text": "9223372036854775808" }));
    assert!(overflow.get("error").is_none());
    assert_eq!(
        eval(&engine, &compilation, "JsonOk", json!({ "text": "9223372036854775808" })),
        json!(true)
    );
    assert_eq!(
        eval(&engine, &compilation, "JsonIsInt", json!({ "text": "-9223372036854775808" })),
        json!(true)
    );
    assert_eq!(
        eval(&engine, &compilation, "JsonInt", json!({ "text": "-9223372036854775808" })),
        json!(i64::MIN)
    );

    for text in [
        "-9223372036854775808.0",
        "-9223372036854775808e0",
        "9223372036854775808",
        "12345678901234567890",
        "12345678901234567890e2",
        "12345678901234567890.5e-2",
        "-12345678901234567890e-20",
    ] {
        let parsed = json_ops::parse(&json!({ "text": text }));
        assert!(parsed.get("error").is_none(), "reference parse failed for {text}: {parsed}");
        let expected = text.parse::<f64>().expect("correctly rounded reference");
        let serde_f = parsed.as_f64().expect("serde number");
        assert!(
            serde_f.to_bits().abs_diff(expected.to_bits()) <= 1,
            "serde drifted more than 1 ulp for {text}: serde {serde_f} rust {expected}"
        );
        assert_eq!(
            eval(&engine, &compilation, "JsonIsInt", json!({ "text": text })),
            json!(false),
            "{text} should parse as Float"
        );
        let got = eval(&engine, &compilation, "JsonFloat", json!({ "text": text }));
        let got_f = got.as_f64().expect("parsed float");
        assert_eq!(got_f.to_bits(), expected.to_bits(), "json float {text}: got {got_f} expected {expected}");
        let round = eval(&engine, &compilation, "JsonRoundTripFloat", json!({ "text": text }));
        let round_f = round.as_f64().expect("round-trip float");
        assert_eq!(round_f.to_bits(), expected.to_bits(), "json round trip float {text}: got {round_f} expected {expected}");
    }

    let mut deep = String::new();
    for _ in 0..130 {
        deep.push('[');
    }
    for _ in 0..130 {
        deep.push(']');
    }
    assert_eq!(eval(&engine, &compilation, "JsonOk", json!({ "text": deep })), json!(false));
}
