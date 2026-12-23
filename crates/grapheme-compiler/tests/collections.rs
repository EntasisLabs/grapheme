//! RFC-0008 Slice 2: Typed Collections (`Map<K, V>`, `Set<T>`) and Collection Ops.

use grapheme_compiler::ast::{Definition, SExpr, ScalarKind, Stmt, TypeRef};
use grapheme_compiler::{compile, parse};

fn assert_err(source: &str, needle: &str) {
    let err = compile(source).expect_err("compile should fail");
    let message = err.to_string();
    assert!(
        message.contains(needle),
        "expected {needle:?} in:\n{message}"
    );
}

// ── Type Syntax & AST Parsing ─────────────────────────────────

#[test]
fn parse_map_and_set_types_including_nested_combinations() {
    let src = r#"
enum TokenKind { Ident, Number, Eof }

struct Index {
  by_name: Map<String, Int>
  by_id: Map<Int, String?>
  by_kind: Map<TokenKind, [String]>
  keywords: Set<String>
  nested: Map<String, Set<Int>>?
}

query Dummy() on Any -> Int { return 0 }
"#;
    let file = parse(src).expect("should parse nested Map/Set types");
    let Definition::Struct(s) = &file.definitions[1] else {
        panic!("expected struct");
    };
    assert!(matches!(
        &s.fields[0].type_ref,
        TypeRef::Map(k, v) if matches!(k.as_ref(), TypeRef::Scalar(ScalarKind::String))
            && matches!(v.as_ref(), TypeRef::Scalar(ScalarKind::Int))
    ));
    assert!(matches!(
        &s.fields[1].type_ref,
        TypeRef::Map(_, v) if matches!(v.as_ref(), TypeRef::Optional(_))
    ));
    assert!(matches!(
        &s.fields[2].type_ref,
        TypeRef::Map(_, v) if matches!(v.as_ref(), TypeRef::List(_))
    ));
    assert!(matches!(
        &s.fields[3].type_ref,
        TypeRef::Set(t) if matches!(t.as_ref(), TypeRef::Scalar(ScalarKind::String))
    ));
    assert!(matches!(
        &s.fields[4].type_ref,
        TypeRef::Optional(inner) if matches!(
            inner.as_ref(),
            TypeRef::Map(_, v) if matches!(v.as_ref(), TypeRef::Set(_))
        )
    ));
    compile(src).expect("nested Map/Set struct should compile");
}

#[test]
fn parse_map_set_literals_and_chained_method_calls() {
    let src = r#"
query Demo(k: String) on Any -> Int {
  let empty = Map<String, Int> {}
  let m = Map { "a": 1, k: 2, }
  let s = Set ["x", "y",]
  let v = empty.set("a", 10).get("a") ?? 0
  return v + m.len() + s.len()
}
"#;
    let file = parse(src).expect("should parse literals and chained calls");
    let Definition::Query(q) = &file.definitions[0] else {
        panic!("expected query");
    };
    let Stmt::Let { expr, .. } = &q.statements[3] else {
        panic!("expected let");
    };
    // `empty.set("a", 10).get("a") ?? 0` parses as Coalesce(MethodCall(MethodCall(..)), 0)
    assert!(matches!(expr, SExpr::Binary { .. }));
    compile(src).expect("Demo query should compile");
}

// ── Contextual Typing & Empty Literal Rules ───────────────────

#[test]
fn empty_map_and_set_contextual_typing_works() {
    let src = r#"
query Accept(m: Map<String, Int>, s: Set<Int>) on Any -> Int {
  return m.len() + s.len()
}

query MakeEmptyMap() on Any -> Map<String, Int> {
  return Map {}
}

query MakeEmptySet() on Any -> Set<String> {
  return Set []
}

query UseEmpty() on Any -> Int {
  let m: Map<String, Int> = Map {}
  let s: Set<Int> = Set []
  let m2 = Map<String, Int> {}
  let s2 = Set<Int> []
  let a = Accept(m: Map {}, s: Set [])
  return m.len() + s.len() + m2.len() + s2.len() + a
}
"#;
    compile(src).expect("contextually and explicitly typed empty collections should compile");
}

#[test]
fn empty_unannotated_map_and_set_require_type_annotation() {
    assert_err(
        "query Q() on Any -> Int { let m = Map {}\n return 0 }\n",
        "error[type_annotation_required]",
    );
    assert_err(
        "query Q() on Any -> Int { let s = Set []\n return 0 }\n",
        "error[type_annotation_required]",
    );
}

#[test]
fn mismatched_entry_types_in_map_and_set_literals_rejected() {
    assert_err(
        r#"
query Q() on Any -> Int {
  let m = Map { "a": 1, "b": "two" }
  return m.len()
}
"#,
        "error[type_mismatch]",
    );
    assert_err(
        r#"
query Q() on Any -> Int {
  let m = Map { "a": 1, 2: 3 }
  return m.len()
}
"#,
        "error[type_mismatch]",
    );
    assert_err(
        r#"
query Q() on Any -> Int {
  let s = Set [1, "two"]
  return s.len()
}
"#,
        "error[type_mismatch]",
    );
    assert_err(
        r#"
query Q() on Any -> Int {
  let m = Map<String, Int> { "a": "wrong" }
  return m.len()
}
"#,
        "error[type_mismatch]",
    );
    assert_err(
        r#"
query Q() on Any -> Int {
  let s = Set<Int> ["wrong"]
  return s.len()
}
"#,
        "error[type_mismatch]",
    );
}

// ── Keyability Enforcement (`error[non_keyable_type]`) ────────

#[test]
fn keyable_types_accepted_for_map_keys_and_set_elements() {
    let src = r#"
enum Color { Red, Green, Blue }

struct Allowed {
  s_map: Map<String, Int>
  i_map: Map<Int, String>
  b_map: Map<Bool, String>
  e_map: Map<Color, Int>
  s_set: Set<String>
  i_set: Set<Int>
  b_set: Set<Bool>
  e_set: Set<Color>
}

state S {
  ports: Map<String, Int> = Map {}
  ids: Set<Int> = Set []
  flags: Map<Bool, String> = Map { true: "on", false: "off" }
  colors: Set<Color> = Set []
}

query Dummy() on Any -> Int { return 0 }
"#;
    compile(src).expect("String, Int, Bool, and unit enum are valid keys");
}

#[test]
fn non_keyable_types_rejected_in_structs_errors_states_views_and_queries() {
    let dummy = "query Dummy() on Any -> Int { return 0 }\n";

    // Float
    assert_err(
        &format!("struct S {{ m: Map<Float, Int> }}\n{dummy}"),
        "error[non_keyable_type]",
    );
    assert_err(
        &format!("struct S {{ s: Set<Float> }}\n{dummy}"),
        "error[non_keyable_type]",
    );

    // Any / Json / None
    assert_err(
        &format!("struct S {{ m: Map<Any, Int> }}\n{dummy}"),
        "error[non_keyable_type]",
    );
    assert_err(
        &format!("struct S {{ m: Map<Json, Int> }}\n{dummy}"),
        "error[non_keyable_type]",
    );
    assert_err(
        &format!("struct S {{ s: Set<None> }}\n{dummy}"),
        "error[non_keyable_type]",
    );

    // Optional T?
    assert_err(
        &format!("struct S {{ m: Map<String?, Int> }}\n{dummy}"),
        "error[non_keyable_type]",
    );
    assert_err(
        &format!("struct S {{ s: Set<Int?> }}\n{dummy}"),
        "error[non_keyable_type]",
    );

    // List, Map, Set as keys
    assert_err(
        &format!("struct S {{ m: Map<[Int], String> }}\n{dummy}"),
        "error[non_keyable_type]",
    );
    assert_err(
        &format!("struct S {{ m: Map<Map<String, Int>, Int> }}\n{dummy}"),
        "error[non_keyable_type]",
    );
    assert_err(
        &format!("struct S {{ s: Set<Set<String>> }}\n{dummy}"),
        "error[non_keyable_type]",
    );

    // Struct as key
    assert_err(
        &format!("struct User {{ name: String }}\nstruct Bad {{ m: Map<User, Int> }}\n{dummy}"),
        "error[non_keyable_type]",
    );
    assert_err(
        r#"
struct User { name: String }
query Q(s: Set<User>) on Any -> Int { return s.len() }
"#,
        "error[non_keyable_type]",
    );

    // State field
    assert_err(
        &format!("state S {{ bad: Map<Float, Int> = Map {{}} }}\n{dummy}"),
        "error[non_keyable_type]",
    );

    // Error field
    assert_err(
        &format!("error E {{ bad: Set<[String]> }}\n{dummy}"),
        "error[non_keyable_type]",
    );

    // Query return type
    assert_err(
        "query Q() on Any -> Map<Float, String> { return Map {} }\n",
        "error[non_keyable_type]",
    );

    // Inferred literal with non-keyable key / element
    assert_err(
        r#"
query Q() on Any -> Int {
  let m = Map { 1.5: "bad" }
  return m.len()
}
"#,
        "error[non_keyable_type]",
    );
    assert_err(
        r#"
query Q() on Any -> Int {
  let s = Set [1.5, 2.5]
  return s.len()
}
"#,
        "error[non_keyable_type]",
    );

    // View param
    assert_err(
        r#"
state App { x: Int = 0 }
view V(bad: Map<Float, Int>) on App {
  Text("hi")
}
"#,
        "error[non_keyable_type]",
    );
}

// ── Complete Collection Method Type-Checking Matrix ───────────

#[test]
fn map_methods_typecheck_and_compose_with_optionals() {
    let src = r#"
query MapOps(ports: Map<String, Int>) on Any -> Int {
  let http: Int? = ports.get("http")
  let resolved: Int = ports.get("http") ?? 80
  let present: Bool = ports.has("https")
  let updated: Map<String, Int> = ports.set("ssh", 22).remove("http")
  let ks: [String] = updated.keys()
  let vs: [Int] = updated.values()
  let n: Int = updated.len()
  let empty: Bool = updated.is_empty()
  if http is None {
    if present && !empty {
      return resolved + ks.len() + vs.len() + n
    }
    return resolved
  }
  return http + n
}
"#;
    compile(src).expect("all Map methods should typecheck cleanly");
}

#[test]
fn set_methods_typecheck() {
    let src = r#"
query SetOps(a: Set<String>, b: Set<String>) on Any -> [String] {
  let has_if: Bool = a.has("if")
  let c: Set<String> = a.insert("let").remove("var")
  let u: Set<String> = c.union(b)
  let i: Set<String> = u.intersect(a)
  let d: Set<String> = u.diff(b)
  let n: Int = d.len()
  let empty: Bool = i.is_empty()
  if has_if && !empty && n >= 0 {
    return d.to_list()
  }
  return u.to_list()
}
"#;
    compile(src).expect("all Set methods should typecheck cleanly");
}

#[test]
fn list_methods_typecheck_and_compose_with_optionals() {
    let src = r#"
query ListOps(xs: [Int]) on Any -> Int {
  let first_opt: Int? = xs.first()
  let last_opt: Int? = xs.last()
  let at_one: Int? = xs.get(1)
  let extended: [Int] = xs.push(42).set(0, 99)
  let n: Int = extended.len()
  let empty: Bool = extended.is_empty()
  if empty {
    return 0
  }
  return (first_opt ?? 0) + (last_opt ?? 0) + (at_one ?? 0) + n
}
"#;
    compile(src).expect("all List methods should typecheck cleanly");
}

#[test]
fn collection_method_type_arity_and_optional_errors_caught() {
    // Wrong key type on Map.get
    assert_err(
        r#"
query Q(m: Map<String, Int>) on Any -> Int? {
  return m.get(123)
}
"#,
        "error[type_mismatch]",
    );

    // Wrong value type on Map.set
    assert_err(
        r#"
query Q(m: Map<String, Int>) on Any -> Map<String, Int> {
  return m.set("a", "not-an-int")
}
"#,
        "error[type_mismatch]",
    );

    // Wrong element type on Set.insert
    assert_err(
        r#"
query Q(s: Set<String>) on Any -> Set<String> {
  return s.insert(42)
}
"#,
        "error[type_mismatch]",
    );

    // Mismatched Set type on Set.union
    assert_err(
        r#"
query Q(a: Set<String>, b: Set<Int>) on Any -> Set<String> {
  return a.union(b)
}
"#,
        "error[type_mismatch]",
    );

    // Wrong index type on List.get
    assert_err(
        r#"
query Q(xs: [Int]) on Any -> Int? {
  return xs.get("zero")
}
"#,
        "error[type_mismatch]",
    );

    // Wrong arity
    assert_err(
        r#"
query Q(m: Map<String, Int>) on Any -> Int {
  return m.len(1)
}
"#,
        "error[wrong_arity]",
    );
    assert_err(
        r#"
query Q(m: Map<String, Int>) on Any -> Map<String, Int> {
  return m.set("only_key")
}
"#,
        "error[wrong_arity]",
    );

    // Unknown method
    assert_err(
        r#"
query Q(m: Map<String, Int>) on Any -> Int {
  return m.bogus()
}
"#,
        "error[unknown_method]",
    );

    // Calling method directly on Optional Map<K, V>?
    assert_err(
        r#"
query Q(m: Map<String, Int>?) on Any -> Int {
  return m.len()
}
"#,
        "error[optional_access]",
    );

    // Map.get returns V?, not V
    assert_err(
        r#"
query Q(m: Map<String, Int>) on Any -> Int {
  return m.get("a")
}
"#,
        "error[type_mismatch]",
    );
}

#[test]
fn state_derive_apply_and_view_support_map_set_and_list_methods() {
    let src = r#"
state Registry {
  ports: Map<String, Int> = Map { "http": 80, "https": 443 }
  tags: Set<String> = Set ["core", "net"]
  history: [Int] = [80, 443]
  derive http_port: Int = $ports.get("http") ?? 8080
  derive tag_count: Int = $tags.len()
  derive has_core: Bool = $tags.has("core")
  derive latest_port: Int = $history.last() ?? 0
}

mutation Register($name: String, $port: Int) on Registry {
  apply {
    ports: $ports.set($name, $port),
    tags: $tags.insert($name),
    history: $history.push($port)
  }
}

view RegistryView on Registry {
  Column {
    Text("ok")
  }
}
"#;
    compile(src).expect("state/derive/apply/view with Map, Set, and List methods should compile");
}
