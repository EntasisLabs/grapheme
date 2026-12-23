//! RFC-0008 Slice 1: `None`, `T?`, `??`, `is None`, `match None`, and removal of `null` / `T!`.

use grapheme_compiler::ast::{BinaryOp, Definition, SExpr, ScalarKind, Stmt, TypeRef};
use grapheme_compiler::{compile, parse};

fn assert_err(source: &str, needle: &str) {
    let err = compile(source).expect_err("compile should fail");
    let message = err.to_string();
    assert!(
        message.contains(needle),
        "expected {needle:?} in:\n{message}"
    );
}

// ── Removal of `null` and `T!` ────────────────────────────────

#[test]
fn removed_null_rejected_across_contexts() {
    assert_err("const X = null\n", "error[removed_null]");
    assert_err("state S { x: Int? = null }\n", "error[removed_null]");
    assert_err(
        "query Q() on Any -> Int? { return null }\n",
        "error[removed_null]",
    );
    assert_err(
        "query Q { set { x: null } }\n",
        "error[removed_null]",
    );
    assert_err(
        "query Q(x: Int? = null) on Any -> Int? { return x }\n",
        "error[removed_null]",
    );
    assert_err(
        r#"
query Q() on Any -> Int? { return None }
test T on Q {
  let out = run()
  assert out == null
}
"#,
        "error[removed_null]",
    );
    assert_err(
        r#"
query Q() on Any -> Int? { return None }
proof P on Q {
  ensures result != null
}
"#,
        "error[removed_null]",
    );
}

#[test]
fn removed_non_null_bang_rejected() {
    assert_err("struct User { name: String! }\n", "error[removed_non_null]");
    assert_err(
        "query Q(x: Int!) on Any -> Int { return x }\n",
        "error[removed_non_null]",
    );
    assert_err(
        "state S { items: [Int]! = [] }\n",
        "error[removed_non_null]",
    );
    assert_err(
        "state S { items: [Int!] = [] }\n",
        "error[removed_non_null]",
    );
}

#[test]
fn lowercase_none_still_works_in_styles_and_directives() {
    compile(
        r#"
style Plain {
  decoration: none
  transform: none
}

state App {
  label: String = "hi"
}

mutation Nop on App {
  apply { label: $label }
}

view Main on App {
  Column {
    Text($label) { style Plain }
  }
}
"#,
    )
    .expect("lowercase none in styles remains valid");
}

// ── `None` type & `T?` optionality ────────────────────────────

#[test]
fn none_rejected_for_non_optional_types_and_accepted_for_optional() {
    // Non-optional locals, returns, struct fields, state fields, params reject None
    assert_err(
        "query Q() { let x: Int = None }\n",
        "error[type_mismatch]",
    );
    assert_err(
        "query Q() on Any -> String { return None }\n",
        "error[type_mismatch]",
    );
    assert_err(
        r#"
struct User { name: String }
query Q() on Any -> User { return User { name: None } }
"#,
        "error[type_mismatch]",
    );
    assert_err(
        r#"
state S { name: String = None }
mutation Nop on S { apply { name: $name } }
"#,
        "error[type_mismatch]",
    );
    assert_err(
        "query Q(x: Int = None) on Any -> Int { return x }\n",
        "error[type_mismatch]",
    );

    // Optional types, None, Any, Json accept None
    compile(
        r#"
struct User {
  name: String
  bio?: String
  nickname: String?
}

state S {
  selected: String? = None
  empty: None = None
  raw: Any = None
  payload: Json = None
}

query Q(opt: Int? = None) on Any -> User? {
  let n: None = None
  let a: Any = n
  let j: Json = n
  let maybe: Int? = n
  if opt is None {
    return None
  }
  return User { name: "Ada", nickname: None }
}
"#,
    )
    .expect("None accepted for T?, None, Any, Json");
}

#[test]
fn optional_auto_lifts_t_to_t_opt_and_rejects_unwrapped_t_opt_as_t() {
    compile(
        r#"
query AcceptOpt(x: String?) on Any -> String? {
  let lifted: String? = "direct"
  if x is None {
    return lifted
  }
  return x
}

query Caller() on Any -> String? {
  let a = AcceptOpt(x: "hello")
  let b = AcceptOpt(x: None)
  return a ?? b
}
"#,
    )
    .expect("T auto-lifts to T?");

    assert_err(
        r#"
query Bad(x: String?) on Any -> String {
  return x
}
"#,
        "error[type_mismatch]",
    );

    assert_err(
        r#"
query BadLet(x: Int?) {
  let y: Int = x
}
"#,
        "error[type_mismatch]",
    );
}

#[test]
fn optional_normalization_flattens_double_optional_and_none_opt() {
    let program = parse(
        r#"
query Norm(a: String??, b: None?) on Any -> [Int?]? {
  return None
}
"#,
    )
    .expect("double optional and None? parse");

    let Definition::Query(exec) = &program.definitions[0] else {
        panic!("expected query");
    };
    assert_eq!(
        exec.variables[0].type_ref,
        TypeRef::Optional(Box::new(TypeRef::Scalar(ScalarKind::String)))
    );
    assert_eq!(
        exec.variables[1].type_ref,
        TypeRef::Scalar(ScalarKind::None)
    );
    assert_eq!(
        exec.signature.as_ref().unwrap().output,
        Some(TypeRef::Optional(Box::new(TypeRef::List(Box::new(
            TypeRef::Optional(Box::new(TypeRef::Scalar(ScalarKind::Int)))
        )))))
    );
}

#[test]
fn no_implicit_truthiness_for_optional_types() {
    assert_err(
        r#"
query Q(flag: Bool?) on Any -> Int {
  if flag {
    return 1
  }
  return 0
}
"#,
        "error[type_mismatch]",
    );

    assert_err(
        r#"
query Q(name: String?) on Any -> Int {
  return if name then 1 else 0
}
"#,
        "error[type_mismatch]",
    );
}

// ── Struct optional fields & `error[optional_access]` ─────────

#[test]
fn optional_struct_fields_and_optional_access_guard() {
    // bio?: String is omittable and reads as String?; bio: String? requires explicit field
    compile(
        r#"
struct User {
  name: String
  bio?: String
  nick: String?
}

query Describe() on Any -> String {
  let u = User { name: "Ada", nick: None }
  let b: String? = u.bio
  let n: String? = u.nick
  return b ?? n ?? u.name
}
"#,
    )
    .expect("bio?: String and nick: String? type check");

    // Omitting `nick: String?` (no `?:`) is still missing_field
    assert_err(
        r#"
struct User {
  name: String
  nick: String?
}

query Bad() on Any -> User {
  return User { name: "Ada" }
}
"#,
        "error[missing_field]",
    );

    // Direct field access on User? fails with error[optional_access]
    assert_err(
        r#"
struct User { name: String }
query Bad(u: User?) on Any -> String {
  return u.name
}
"#,
        "error[optional_access]",
    );
}

// ── Coalesce `??` precedence, associativity, and typing ───────

#[test]
fn coalesce_is_right_associative_with_expected_precedence() {
    let program = parse(
        r#"
query Prec(a: Int?, b: Int?, c: Int, f: Bool?, x: Bool, y: Bool) on Any -> Int {
  let v = a ?? b ?? c
  let p = f ?? x || y
  let t = if p then a ?? c else b ?? c
  return t + v
}
"#,
    )
    .expect("precedence sample parses");

    let Definition::Query(exec) = &program.definitions[0] else {
        panic!("expected query");
    };

    // a ?? b ?? c => Binary(Coalesce, a, Binary(Coalesce, b, c))
    let Stmt::Let { expr, .. } = &exec.statements[0] else {
        panic!("expected let");
    };
    match expr {
        SExpr::Binary(BinaryOp::Coalesce, left, right) => {
            assert!(matches!(left.as_ref(), SExpr::Name(n) if n == "a"));
            assert!(matches!(
                right.as_ref(),
                SExpr::Binary(BinaryOp::Coalesce, _, _)
            ));
        }
        other => panic!("expected right-associative coalesce, got {other:?}"),
    }

    // f ?? x || y => Binary(Coalesce, f, Binary(Or, x, y))
    let Stmt::Let { expr, .. } = &exec.statements[1] else {
        panic!("expected let");
    };
    match expr {
        SExpr::Binary(BinaryOp::Coalesce, left, right) => {
            assert!(matches!(left.as_ref(), SExpr::Name(n) if n == "f"));
            assert!(matches!(right.as_ref(), SExpr::Binary(BinaryOp::Or, _, _)));
        }
        other => panic!("expected coalesce looser than ||, got {other:?}"),
    }

    compile(
        r#"
query Prec(a: Int?, b: Int?, c: Int, f: Bool?, x: Bool, y: Bool) on Any -> Int {
  let v: Int = a ?? b ?? c
  let p: Bool = f ?? x || y
  let t: Int = if p then a ?? c else b ?? c
  return t + v
}
"#,
    )
    .expect("precedence sample compiles");
}

#[test]
fn coalesce_typing_rules_and_errors() {
    compile(
        r#"
query CoalesceTypes(a: Int?, b: Int?, f: Float?) on Any -> Float {
  let x: Int = a ?? 0
  let y: Int? = a ?? b
  let z: Int = None ?? x
  let w: Float = f ?? z
  let u: Int? = None ?? y
  return w + (u ?? 1)
}
"#,
    )
    .expect("valid coalesce combinations compile");

    // Non-optional LHS is rejected
    assert_err(
        r#"
query Bad(x: Int) on Any -> Int {
  return x ?? 0
}
"#,
        "error[non_optional_coalesce]",
    );

    // Incompatible RHS type is rejected
    assert_err(
        r#"
query Bad(x: Int?) on Any -> Int {
  return x ?? "nope"
}
"#,
        "error[type_mismatch]",
    );
}

// ── Narrowing: `is None` and `match None` ─────────────────────

#[test]
fn is_none_narrows_in_else_and_after_early_exit() {
    compile(
        r#"
struct User { name: String }

query ElseNarrow(u: User?) on Any -> String {
  if u is None {
    return "guest"
  } else {
    return u.name
  }
}

query EarlyReturnNarrow(u: User?) on Any -> String {
  if u is None {
    return "guest"
  }
  return u.name
}

error Missing {}

query EarlyFailNarrow(u: User?) on Any throws Missing -> String {
  if u is None {
    fail Missing { message: "absent" }
  }
  return u.name
}
"#,
    )
    .expect("is None narrows in else and after early exit");

    // `is None` on non-optional type fails with error[not_in_type]
    assert_err(
        r#"
query Bad(x: Int) on Any -> Int {
  if x is None {
    return 0
  }
  return x
}
"#,
        "error[not_in_type]",
    );
}

#[test]
fn match_none_narrowing_and_exhaustiveness() {
    compile(
        r#"
struct User { name: String }

query MatchOpt(u: User?) on Any -> String {
  return match u {
    None => "guest",
    _ => u.name,
  }
}

query MatchNoneOnly(n: None) on Any -> String {
  return match n {
    None => "empty",
  }
}
"#,
    )
    .expect("match with None compiles and narrows _");

    // Duplicate None arm rejected
    assert_err(
        r#"
query Bad(x: Int?) on Any -> Int {
  return match x {
    None => 0,
    None => 1,
    _ => x,
  }
}
"#,
        "error[duplicate_type]",
    );

    // Non-exhaustive match on T? (missing _) rejected
    assert_err(
        r#"
query Bad(x: Int?) on Any -> Int {
  return match x {
    None => 0,
  }
}
"#,
        "error[non_exhaustive]",
    );
}

// ── Orthogonality with `throws` / `?` ─────────────────────────

#[test]
fn question_mark_stays_throws_only_and_composes_with_coalesce() {
    compile(
        r#"
error DbError { detail: String }
struct User { name: String }

query FindUser(id: Int) on Any throws DbError -> User? {
  if id < 0 {
    fail DbError { detail: "negative", message: "negative id" }
  }
  if id == 0 {
    return None
  }
  return User { name: "Ada" }
}

query LoadOrGuest(id: Int) on Any throws DbError -> User {
  let guest = User { name: "Guest" }
  let found = FindUser(id: id)? ?? guest
  return found
}
"#,
    )
    .expect("? and ?? compose cleanly");

    // Using `?` on optional value (no throws) gives helpful diagnostic pointing to `??` / `is None`
    assert_err(
        r#"
error DbError {}

query Bad(x: Int?) on Any throws DbError -> Int {
  let y = x?
  return y
}
"#,
        "error[question_mark]",
    );
}

// ── Views with optional state & struct fields ─────────────────

#[test]
fn views_require_coalescing_optional_props_and_accept_coalesce_expr() {
    compile(
        r#"
struct User {
  name: String
  bio?: String
}

state App {
  selected: String? = None
  user: User = { name: "Ada" }
}

mutation Nop on App {
  apply { selected: $selected }
}

view Main on App {
  Column {
    Text($selected ?? "Nothing selected")
    Text($user.bio ?? "No bio")
  }
}
"#,
    )
    .expect("views accept coalesced optional state and struct fields");

    // Passing String? directly to Text(String) fails
    assert_err(
        r#"
state App {
  selected: String? = None
}

mutation Nop on App {
  apply { selected: $selected }
}

view Bad on App {
  Column {
    Text($selected)
  }
}
"#,
        "expects String, found String?",
    );

    // Passing optional bio?: String directly to Text(String) fails
    assert_err(
        r#"
struct User {
  name: String
  bio?: String
}

state App {
  user: User = { name: "Ada" }
}

mutation Nop on App {
  apply { user: $user }
}

view Bad on App {
  Column {
    Text($user.bio)
  }
}
"#,
        "expects String, found String?",
    );
}
