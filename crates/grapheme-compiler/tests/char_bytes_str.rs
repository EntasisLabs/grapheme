//! RFC-0008 Slice 3: `Char`, `Bytes`, and O(1) byte-indexed UTF-8 string scanning ops.

use grapheme_compiler::ast::{Definition, ScalarKind, Stmt, TypeRef, Value};
use grapheme_compiler::{compile, parse};

fn assert_err(source: &str, needle: &str) {
    let err = compile(source).expect_err("compile should fail");
    let message = err.to_string();
    assert!(
        message.contains(needle),
        "expected {needle:?} in:\n{message}"
    );
}

// ── Char Literals & Escapes ───────────────────────────────────

#[test]
fn parse_char_literals_and_escapes() {
    let src = r#"
const CH_A = 'a'
const CH_NL = '\n'
const CH_TAB = '\t'
const CH_CR = '\r'
const CH_ZERO = '\0'
const CH_SLASH = '\\'
const CH_QUOTE = '\''
const CH_EMOJI = '\u{1F600}'

query Chars() on Any -> Char {
  let c: Char = 'z'
  let nl: Char = '\n'
  let emoji: Char = '\u{1F600}'
  if c >= 'a' && c <= 'z' && nl == '\n' && emoji != 'a' {
    return emoji
  }
  return c
}
"#;
    let file = parse(src).expect("char literals should parse");
    let Definition::Const(c0) = &file.definitions[0] else {
        panic!("expected const");
    };
    assert_eq!(c0.value, Value::Char('a'));
    let Definition::Const(c1) = &file.definitions[1] else {
        panic!("expected const");
    };
    assert_eq!(c1.value, Value::Char('\n'));
    let Definition::Const(c7) = &file.definitions[7] else {
        panic!("expected const");
    };
    assert_eq!(c7.value, Value::Char('\u{1F600}'));

    compile(src).expect("char literals and comparisons should compile");
}

#[test]
fn invalid_char_literals_rejected() {
    assert!(parse("const X = ''\n").is_err(), "empty char literal rejected");
    assert!(
        parse("const X = 'ab'\n").is_err(),
        "multi-char literal rejected"
    );
    assert!(
        parse("const X = '\\u{D800}'\n").is_err(),
        "surrogate code point rejected"
    );
    assert!(
        parse("const X = '\\u{110000}'\n").is_err(),
        "out-of-range Unicode scalar rejected"
    );
    assert!(
        parse("const X = '\\q'\n").is_err(),
        "unknown escape rejected"
    );
}

// ── Char & Bytes Type Syntax & Keyability ─────────────────────

#[test]
fn char_and_bytes_types_and_keyability() {
    let src = r#"
struct LexerBuf {
  current: Char?
  raw: Bytes
  delims: Set<Char>
  counts: Map<Char, Int>
}

query Dummy() on Any -> Int { return 0 }
"#;
    let file = parse(src).expect("Char/Bytes struct should parse");
    let Definition::Struct(s) = &file.definitions[0] else {
        panic!("expected struct");
    };
    assert!(matches!(
        &s.fields[0].type_ref,
        TypeRef::Optional(inner) if matches!(inner.as_ref(), TypeRef::Scalar(ScalarKind::Char))
    ));
    assert!(matches!(
        &s.fields[1].type_ref,
        TypeRef::Scalar(ScalarKind::Bytes)
    ));
    compile(src).expect("Char is keyable in Map/Set and Bytes is a valid scalar type");

    // Bytes is not keyable
    assert_err(
        "struct Bad { m: Map<Bytes, Int> }\nquery Dummy() on Any -> Int { return 0 }\n",
        "error[non_keyable_type]",
    );
    assert_err(
        "struct Bad { s: Set<Bytes> }\nquery Dummy() on Any -> Int { return 0 }\n",
        "error[non_keyable_type]",
    );
}

// ── char.*, bytes.*, str.* Type Checking (Namespace + Method) ─

#[test]
fn char_ops_typecheck_in_namespace_and_method_forms() {
    let src = r#"
query CharOps(c: Char, n: Int) on Any -> String {
  let code1: Int = char.to_int(c)
  let code2: Int = c.to_int()
  let from_opt: Char? = char.from_int(n)
  let from_named: Char? = char.from_int(n: code1)
  let d: Bool = char.is_ascii_digit(c) && c.is_ascii_digit()
  let a: Bool = char.is_ascii_alpha(c) && c.is_ascii_alpha()
  let an: Bool = char.is_ascii_alnum(c) && c.is_ascii_alnum()
  let ws: Bool = char.is_whitespace(c) && c.is_whitespace()
  let s1: String = char.to_string(c)
  let s2: String = c.to_string()
  let resolved: Char = from_opt ?? (from_named ?? 'a')
  if d || a || an || ws || code2 > 0 {
    return resolved.to_string()
  }
  return s1 + s2
}
"#;
    compile(src).expect("all char.* and Char method forms should compile");
}

#[test]
fn bytes_ops_typecheck_in_namespace_and_method_forms() {
    let src = r#"
query BytesOps(s: String, xs: [Int]) on Any -> String {
  let empty: Bytes = bytes.empty()
  let raw: Bytes = bytes.from_utf8(s)
  let from_xs: Bytes? = bytes.from_list(xs)
  let joined: Bytes = bytes.concat(raw, from_xs ?? empty)
  let joined2: Bytes = raw.concat(empty)
  let sliced: Bytes = bytes.slice(joined, 0, 4)
  let sliced2: Bytes = joined2.slice(0, 2)
  let n1: Int = bytes.len(sliced)
  let n2: Int = sliced2.len()
  let is_e: Bool = bytes.is_empty(empty) && empty.is_empty()
  let b0: Int? = bytes.get(joined, 0)
  let b1: Int? = joined.get(1)
  let utf8_a: String? = bytes.to_utf8(sliced)
  let utf8_b: String? = sliced2.to_utf8()
  if is_e && (b0 ?? 0) >= 0 && (b1 ?? 0) >= 0 && n1 + n2 >= 0 {
    return utf8_a ?? (utf8_b ?? "")
  }
  return ""
}
"#;
    compile(src).expect("all bytes.* and Bytes method forms should compile");
}

#[test]
fn str_scanning_ops_typecheck_in_namespace_and_method_forms() {
    let src = r#"
query ScanOps(src: String, pos: Int) on Any -> String {
  let n1: Int = str.len_bytes(src)
  let n2: Int = src.len_bytes()
  let b1: Int? = str.byte_at(src, pos)
  let b2: Int? = src.byte_at(pos)
  let c1: Char? = str.char_at_byte(src, pos)
  let c2: Char? = src.char_at_byte(pos)
  let next1: Int? = str.next_char_offset(src, pos)
  let next2: Int? = src.next_char_offset(pos)
  let sl1: String? = str.slice_bytes(src, pos, next1 ?? n1)
  let sl2: String? = src.slice_bytes(pos, next2 ?? n2)
  let sw1: Bool = str.starts_with_at(src, pos, "query")
  let sw2: Bool = src.starts_with_at(pos, "let")
  let ch: Char = c1 ?? (c2 ?? ' ')
  if sw1 || sw2 || (b1 ?? 0) == (b2 ?? 0) || ch == 'a' {
    return sl1 ?? (sl2 ?? "")
  }
  return ""
}
"#;
    compile(src).expect("all str.* and String method forms should compile");
}

#[test]
fn slice3_type_arity_and_optional_errors_caught() {
    // char.to_int rejects String
    assert_err(
        "query Q(s: String) on Any -> Int { return char.to_int(s) }\n",
        "error[type_mismatch]",
    );
    // char.from_int returns Char?, not Char
    assert_err(
        "query Q(n: Int) on Any -> Char { return char.from_int(n) }\n",
        "error[type_mismatch]",
    );
    // bytes.from_utf8 rejects Int
    assert_err(
        "query Q(n: Int) on Any -> Bytes { return bytes.from_utf8(n) }\n",
        "error[type_mismatch]",
    );
    // bytes.to_utf8 returns String?, not String
    assert_err(
        "query Q(b: Bytes) on Any -> String { return bytes.to_utf8(b) }\n",
        "error[type_mismatch]",
    );
    // str.byte_at rejects String offset
    assert_err(
        "query Q(s: String) on Any -> Int? { return str.byte_at(s, \"0\") }\n",
        "error[type_mismatch]",
    );
    // str.starts_with_at wrong arity
    assert_err(
        "query Q(s: String) on Any -> Bool { return str.starts_with_at(s, 0) }\n",
        "error[wrong_arity]",
    );
    // unknown op in str namespace
    assert_err(
        "query Q(s: String) on Any -> Int { return str.nonexistent(s) }\n",
        "error[unknown_method]",
    );
    // calling method on Char? fails with optional_access
    assert_err(
        "query Q(c: Char?) on Any -> Int { return c.to_int() }\n",
        "error[optional_access]",
    );
    // calling method on Bytes? fails with optional_access
    assert_err(
        "query Q(b: Bytes?) on Any -> Int { return b.len() }\n",
        "error[optional_access]",
    );
    // Char literal cannot assign to String without to_string()
    assert_err(
        "query Q() on Any -> String { return 'a' }\n",
        "error[type_mismatch]",
    );
}

#[test]
fn state_derive_apply_and_view_support_char_bytes_and_str_ops() {
    let src = r#"
state Scanner {
  source: String = "query Main"
  pos: Int = 0
  cursor: Char = 'q'
  buf: Bytes = bytes.from_utf8("hello")
  derive total_bytes: Int = str.len_bytes($source)
  derive current_char: Char? = str.char_at_byte($source, $pos)
  derive is_query: Bool = str.starts_with_at($source, $pos, "query")
  derive buf_len: Int = bytes.len($buf)
  derive cursor_code: Int = char.to_int($cursor)
}

mutation Advance on Scanner {
  apply {
    pos: str.next_char_offset($source, $pos) ?? $pos,
    cursor: str.char_at_byte($source, $pos) ?? ' ',
    buf: $buf.concat(bytes.from_utf8("!"))
  }
}

view ScannerView on Scanner {
  Column {
    Text(str.slice_bytes($source, 0, 5) ?? "")
    Text($cursor)
  }
}
"#;
    let file = parse(src).expect("state/derive/apply/view with Slice 3 ops should parse");
    assert!(matches!(file.definitions[0], Definition::Store(_)));
    compile(src).expect("state/derive/apply/view with Slice 3 ops should compile");
    // Ensure stmt parse produced Let for quick AST check
    let q = parse("query Q() on Any -> Char { let c = 'x'\n return c }\n").unwrap();
    let Definition::Query(q) = &q.definitions[0] else {
        panic!("expected query");
    };
    assert!(matches!(q.statements[0], Stmt::Let { .. }));
}
