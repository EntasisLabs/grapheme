//! End-to-end runtime, SDK, stdlib, and linear-time scanning tests for RFC-0008 Slice 3:
//! `Char`, `Bytes`, and O(1) byte-indexed UTF-8 string scanning ops.

use grapheme_sdk::{GraphemeEngine, TestRunOptions};
use serde_json::json;

#[test]
fn store_session_char_bytes_and_str_ops_end_to_end() {
    let src = r#"
state Scanner {
  source: String = "café 🚀"
  pos: Int = 0
  cursor: Char = 'c'
  buf: Bytes = bytes.from_utf8("abc")
  char_counts: Map<Char, Int> = Map { 'z': 2, 'a': 1 }
  seen_chars: Set<Char> = Set ['b', 'a', 'b']

  derive total_bytes: Int = str.len_bytes($source)
  derive current_char: Char? = str.char_at_byte($source, $pos)
  derive next_pos: Int? = str.next_char_offset($source, $pos)
  derive starts_cafe: Bool = str.starts_with_at($source, 0, "café")
  derive slice_word: String = str.slice_bytes($source, 0, 5) ?? "invalid"
  derive bad_boundary: String = str.slice_bytes($source, 0, 4) ?? "invalid"
  derive buf_len: Int = bytes.len($buf)
  derive buf_first: Int = $buf.get(0) ?? -1
  derive buf_text: String = bytes.to_utf8($buf) ?? ""
  derive cursor_code: Int = char.to_int($cursor)
  derive cursor_alpha: Bool = $cursor.is_ascii_alpha()
}

mutation Step on Scanner {
  apply {
    pos: str.next_char_offset($source, $pos) ?? $pos,
    cursor: str.char_at_byte($source, str.next_char_offset($source, $pos) ?? 0) ?? ' ',
    buf: $buf.concat(bytes.from_utf8("!")),
    char_counts: $char_counts.set('m', 5),
    seen_chars: $seen_chars.insert('c')
  }
}

view ScannerView on Scanner {
  Column {
    Text($slice_word)
    Text($cursor)
  }
}
"#;

    let mut session = GraphemeEngine::builder()
        .build()
        .store_session(src)
        .expect("Slice 3 store session should compile");

    let snap = session.snapshot("Scanner").unwrap();
    // "café 🚀" = c(1) + a(1) + f(1) + é(2) + ' '(1) + 🚀(4) = 10 bytes
    assert_eq!(snap["total_bytes"], json!(10));
    assert_eq!(snap["current_char"], json!("c"));
    assert_eq!(snap["next_pos"], json!(1));
    assert_eq!(snap["starts_cafe"], json!(true));
    assert_eq!(snap["slice_word"], json!("café"));
    // Byte 4 is in the middle of 2-byte 'é' (bytes 3..5) -> None -> "invalid"
    assert_eq!(snap["bad_boundary"], json!("invalid"));
    // Char serializes to 1-char JSON string
    assert_eq!(snap["cursor"], json!("c"));
    assert_eq!(snap["cursor_code"], json!(99));
    assert_eq!(snap["cursor_alpha"], json!(true));
    // Bytes serializes to tagged base64 envelope ("abc" -> "YWJj")
    assert_eq!(snap["buf"], json!({ "$bytes": "YWJj" }));
    assert_eq!(snap["buf_len"], json!(3));
    assert_eq!(snap["buf_first"], json!(97));
    assert_eq!(snap["buf_text"], json!("abc"));
    // Map<Char, Int> -> sorted [[char, val], ...]; Set<Char> -> sorted deduplicated array
    assert_eq!(snap["char_counts"], json!([["a", 1], ["z", 2]]));
    assert_eq!(snap["seen_chars"], json!(["a", "b"]));

    // View renders slice_word and Char cursor
    let view = session.render("ScannerView").unwrap();
    assert_eq!(
        view.ir["root"]["children"][0]["props"]["content"],
        json!("café")
    );
    assert_eq!(
        view.ir["root"]["children"][1]["props"]["content"],
        json!("c")
    );

    // Step mutation advances pos, updates cursor, concats Bytes, updates Char collections
    session.invoke("Step", None).unwrap();
    let snap = session.snapshot("Scanner").unwrap();
    assert_eq!(snap["pos"], json!(1));
    assert_eq!(snap["cursor"], json!("a"));
    assert_eq!(snap["buf_len"], json!(4));
    assert_eq!(snap["buf_text"], json!("abc!"));
    assert_eq!(snap["char_counts"], json!([["a", 1], ["m", 5], ["z", 2]]));
    assert_eq!(snap["seen_chars"], json!(["a", "b", "c"]));
}

#[test]
fn grapheme_test_runner_executes_char_bytes_and_str_ops() {
    let src = r#"
query CharSuite() on Any -> Bool {
  let a = 'a'
  let z = 'z'
  let d = '7'
  let sp = '\t'
  let rocket = '\u{1F600}'
  let ordered = a < z && !('a' <= d) && '0' <= d && d <= '9'
  let checks = d.is_ascii_digit()
    && a.is_ascii_alpha()
    && d.is_ascii_alnum()
    && sp.is_whitespace()
    && !a.is_whitespace()
  let roundtrip = char.from_int(char.to_int(rocket)) == rocket
  let invalid_neg = char.from_int(-1) == None
  let invalid_surr = char.from_int(55296) == None
  let invalid_hi = char.from_int(1114112) == None
  let as_str = char.to_string(a) == "a" && rocket.to_string() == "😀"
  return ordered && checks && roundtrip && invalid_neg && invalid_surr && invalid_hi && as_str
}

query BytesSuite() on Any -> Bool {
  let empty = bytes.empty()
  let b1 = bytes.from_utf8("hello")
  let b2 = bytes.from_utf8(" world")
  let both = bytes.concat(b1, b2)
  let sl = both.slice(6, 11)
  let from_valid = bytes.from_list([71, 114])
  let from_invalid_utf8 = bytes.from_list([255, 254])
  let from_oob = bytes.from_list([256])
  let from_neg = bytes.from_list([-1])

  let ok_basic = empty.is_empty()
    && bytes.len(both) == 11
    && (both.get(0) ?? -1) == 104
    && both.get(-1) == None
    && both.get(99) == None
    && (sl.to_utf8() ?? "") == "world"
  let ok_list = ((from_valid ?? empty).to_utf8() ?? "") == "Gr"
    && (from_invalid_utf8 ?? empty).to_utf8() == None
    && from_oob == None
    && from_neg == None
  return ok_basic && ok_list
}

query StrUtf8Suite() on Any -> Bool {
  // "aé🚀": 'a'(0..1), 'é'(1..3), '🚀'(3..7) -> 7 bytes total
  let s = "aé🚀"
  let len_ok = str.len_bytes(s) == 7 && s.len_bytes() == 7
  let bytes_ok = (s.byte_at(0) ?? -1) == 97
    && (s.byte_at(1) ?? -1) == 195
    && (s.byte_at(2) ?? -1) == 169
    && s.byte_at(7) == None
    && s.byte_at(-1) == None
  let chars_ok = s.char_at_byte(0) == 'a'
    && s.char_at_byte(1) == 'é'
    && s.char_at_byte(2) == None
    && s.char_at_byte(3) == '\u{1F680}'
    && s.char_at_byte(4) == None
    && s.char_at_byte(7) == None
  let next_ok = (s.next_char_offset(0) ?? -1) == 1
    && (s.next_char_offset(1) ?? -1) == 3
    && s.next_char_offset(2) == None
    && (s.next_char_offset(3) ?? -1) == 7
    && s.next_char_offset(7) == None
  let slice_ok = (s.slice_bytes(1, 3) ?? "") == "é"
    && (s.slice_bytes(3, 7) ?? "") == "🚀"
    && s.slice_bytes(0, 2) == None
    && s.slice_bytes(4, 7) == None
    && s.slice_bytes(5, 3) == None
    && s.slice_bytes(-1, 1) == None
  let starts_ok = s.starts_with_at(0, "aé")
    && s.starts_with_at(1, "é")
    && s.starts_with_at(3, "🚀")
    && !s.starts_with_at(2, "é")
    && !s.starts_with_at(-1, "a")
  return len_ok && bytes_ok && chars_ok && next_ok && slice_ok && starts_ok
}

query CharMapAndSetSuite() on Any -> Int {
  let m: Map<Char, Int> = Map { 'b': 2, 'a': 1 }
  let m2 = m.set('c', 3)
  let s: Set<Char> = Set ['x', 'a', 'x']
  if s.has('a') && !s.has('z') && m2.keys() == ['a', 'b', 'c'] {
    return (m2.get('a') ?? 0) + (m2.get('b') ?? 0) + (m2.get('c') ?? 0)
  }
  return -1
}

test CharWorks on CharSuite {
  let out = run()
  assert out == true
}

test BytesWorks on BytesSuite {
  let out = run()
  assert out == true
}

test StrUtf8Works on StrUtf8Suite {
  let out = run()
  assert out == true
}

test CharCollectionsWork on CharMapAndSetSuite {
  let out = run()
  assert out == 6
}
"#;

    let engine = GraphemeEngine::builder().build();
    let report = engine
        .run_tests_source(src, &TestRunOptions::all())
        .expect("run_tests_source should succeed");
    assert!(
        report.passed,
        "expected all Slice 3 tests to pass, got: {report:#?}"
    );
    assert_eq!(report.tests.as_ref().unwrap().passed_count, 4);
}

#[test]
fn encode_stdlib_accepts_bytes_envelope_for_binary_payloads() {
    // Non-UTF-8 binary payload: [0xde, 0xad, 0xbe, 0xef]
    let raw = [0xdeu8, 0xad, 0xbe, 0xef];
    let bytes_val = grapheme_artifact::expr::bytes_to_json(&raw);

    let hex_out = grapheme_stdlib::encode::hex(&json!({ "bytes": bytes_val }));
    assert_eq!(hex_out["text"], json!("deadbeef"));

    let b64_out = grapheme_stdlib::encode::base64(&json!({ "bytes": bytes_val }));
    assert_eq!(b64_out["text"], json!("3q2+7w=="));

    let sha_out = grapheme_stdlib::encode::sha256(&json!({ "bytes": bytes_val }));
    // SHA-256 of 0xdeadbeef = 5f78c33274e43fa9de5659265c1d917e25c03722dcb0b8d27db8d5feaa813953
    assert_eq!(
        sha_out["hex"],
        json!("5f78c33274e43fa9de5659265c1d917e25c03722dcb0b8d27db8d5feaa813953")
    );
}

#[test]
fn linear_time_utf8_scanning_over_large_source() {
    // Build a ~4,000-line Grapheme source string (~180 KB) and scan every character
    // in O(N) using str.len_bytes / str.char_at_byte / str.next_char_offset / str.starts_with_at.
    let line = "query Token(x: Int) on Any -> Int { return x + 1 } // café\n";
    let mut big = String::with_capacity(line.len() * 4000);
    for _ in 0..4000 {
        big.push_str(line);
    }
    let mut args = [json!(big), json!(0i64), json!("query ")];
    let total_bytes = grapheme_artifact::expr::eval_builtin_op("str.len_bytes", &args[..1])
        .unwrap()
        .as_i64()
        .unwrap();
    assert_eq!(total_bytes as usize, args[0].as_str().unwrap().len());

    let started = std::time::Instant::now();
    let mut offset: i64 = 0;
    let mut char_count: usize = 0;
    let mut query_hits: usize = 0;
    while offset < total_bytes {
        args[1] = json!(offset);
        if grapheme_artifact::expr::eval_builtin_op("str.starts_with_at", &args).unwrap()
            == json!(true)
        {
            query_hits += 1;
        }
        let next = grapheme_artifact::expr::eval_builtin_op("str.next_char_offset", &args[..2])
            .unwrap()
            .as_i64()
            .expect("valid char boundary");
        assert!(next > offset);
        offset = next;
        char_count += 1;
    }
    let elapsed = started.elapsed();

    assert_eq!(query_hits, 4000);
    assert_eq!(char_count, args[0].as_str().unwrap().chars().count());
    assert!(
        elapsed.as_secs() < 2,
        "linear O(N) scanning over 4,000 lines took unexpectedly long: {elapsed:?}"
    );
}
