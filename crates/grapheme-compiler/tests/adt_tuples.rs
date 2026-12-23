//! RFC-0008 Slice 4: Payload `enum`s (ADTs), recursive types, tuples `(A, B)`,
//! and exhaustive `match` pattern destructuring.

use grapheme_compiler::ast::{Definition, EnumVariantKind, TypeRef};
use grapheme_compiler::{compile, parse};

fn assert_err(source: &str, needle: &str) {
    let err = compile(source).expect_err("compile should fail");
    let message = err.to_string();
    assert!(
        message.contains(needle),
        "expected {needle:?} in:\n{message}"
    );
}

// ── Payload Enums & Recursive AST ─────────────────────────────

#[test]
fn parse_and_compile_payload_enums_and_recursive_ast() {
    let src = r#"
enum BinOp {
  Add,
  Sub,
  Mul,
}

enum Expr {
  Empty,
  IntLit(Int),
  Pair(Int, String),
  Neg(Expr),
  Binary {
    op: BinOp,
    left: Expr,
    right: Expr,
  },
}

query Eval(expr: Expr) on Any -> Int {
  return match expr {
    Expr::Empty => 0,
    Expr::IntLit(n) => n,
    Expr::Pair(n, _) => n,
    Expr::Neg(inner) => -Eval(expr: inner),
    Expr::Binary { op, left: l, right } => match op {
      BinOp::Add => Eval(expr: l) + Eval(expr: right),
      BinOp::Sub => Eval(expr: l) - Eval(expr: right),
      BinOp::Mul => Eval(expr: l) * Eval(expr: right),
    },
  }
}

query Build() on Any -> Expr {
  let a = Expr::IntLit(10)
  let b = Expr::IntLit(20)
  let c = Expr::Empty
  let d = Expr::Pair(1, "x")
  let sum = Expr::Binary { op: BinOp::Add, left: a, right: b }
  if Eval(expr: c) == 0 && Eval(expr: d) == 1 {
    return Expr::Neg(sum)
  }
  return sum
}
"#;
    let ast = parse(src).expect("payload enum AST should parse");
    let Definition::Enum(binop) = &ast.definitions[0] else {
        panic!("expected BinOp enum");
    };
    assert!(binop.is_unit_only());
    assert_eq!(binop.members, vec!["Add", "Sub", "Mul"]);

    let Definition::Enum(expr) = &ast.definitions[1] else {
        panic!("expected Expr enum");
    };
    assert!(!expr.is_unit_only());
    assert_eq!(expr.variants.len(), 5);
    assert!(matches!(expr.variants[0].kind, EnumVariantKind::Unit));
    assert!(matches!(expr.variants[1].kind, EnumVariantKind::Tuple(ref ts) if ts.len() == 1));
    assert!(matches!(expr.variants[2].kind, EnumVariantKind::Tuple(ref ts) if ts.len() == 2));
    assert!(matches!(expr.variants[4].kind, EnumVariantKind::Record(ref fs) if fs.len() == 3));

    compile(src).expect("payload enum and recursive Eval should compile");
}

#[test]
fn unit_only_enum_remains_backward_compatible_with_state_machine_and_map() {
    let src = r#"
enum Status {
  Draft,
  Published,
  Archived,
}

state_machine StatusFlow on Status {
  transition Draft -> Published
  transition Published -> Archived
  terminal Archived
}

state Doc {
  status: Status = Draft
  labels: Map<Status, String> = Map { Draft: "draft", Published: "live" }
}

mutation Publish on Doc {
  transition $status -> Published
}
"#;
    compile(src).expect("unit-only enum should remain backward compatible");
}

// ── Recursive Types & Infinite Struct Cycle Detection ─────────

#[test]
fn reject_infinite_struct_cycles_allow_indirect_recursion() {
    // Direct self-recursive struct -> rejected
    assert_err(
        r#"
struct Loop {
  next: Loop
}

query Ok() on Any -> Int {
  return 0
}
"#,
        "error[infinite_type]",
    );

    // Mutually recursive structs -> rejected
    assert_err(
        r#"
struct A {
  b: B
}

struct B {
  a: A
}

query Ok() on Any -> Int {
  return 0
}
"#,
        "error[infinite_type]",
    );

    // Tuple-wrapped direct cycle -> rejected
    assert_err(
        r#"
struct Wrap {
  pair: (Int, Wrap)
}

query Ok() on Any -> Int {
  return 0
}
"#,
        "error[infinite_type]",
    );

    // Allowed indirect recursion: optional, list, map, set, and enum
    let valid_recursive = r#"
struct LinkedNode {
  val: Int
  next: LinkedNode?
}

struct TreeNode {
  label: String
  children: [TreeNode]
  index: Map<String, TreeNode>
}

enum ListNode {
  Nil,
  Cons(Int, ListNode),
}

struct Boxed {
  head: ListNode
}

query Ok(n: LinkedNode, t: TreeNode, b: Boxed) on Any -> Int {
  return n.val
}
"#;
    compile(valid_recursive).expect("indirect recursion should compile");
}

#[test]
fn reject_payload_enum_in_state_machine_and_map_or_set_key() {
    assert_err(
        r#"
enum Expr {
  Empty,
  IntLit(Int),
}

state_machine ExprFlow on Expr {
  transition Empty -> IntLit
}

query Ok() on Any -> Int {
  return 0
}
"#,
        "unit-only enum",
    );

    assert_err(
        r#"
enum Expr {
  Empty,
  IntLit(Int),
}

query Bad(m: Map<Expr, Int>) on Any -> Int {
  return m.len()
}
"#,
        "error[non_keyable_type]",
    );

    assert_err(
        r#"
enum Expr {
  Empty,
  IntLit(Int),
}

query Bad(s: Set<Expr>) on Any -> Int {
  return s.len()
}
"#,
        "error[non_keyable_type]",
    );
}

// ── Exhaustive Match Diagnostics ──────────────────────────────

#[test]
fn exhaustive_match_accepts_full_coverage_wildcard_and_optional_enum() {
    let src = r#"
enum Color {
  Red,
  Rgb(Int, Int, Int),
  Named { name: String, alpha: Int },
}

query Full(c: Color) on Any -> Int {
  return match c {
    Color::Red => 0,
    Color::Rgb(r, g, b) => r + g + b,
    Color::Named { name: _, alpha } => alpha,
  }
}

query PartialWildcard(c: Color) on Any -> Int {
  return match c {
    Color::Red => 1,
    _ => 2,
  }
}

query OptionalColor(c: Color?) on Any -> Int {
  return match c {
    None => -1,
    Color::Red => 0,
    Color::Rgb(r, _, _) => r,
    Color::Named { alpha } => alpha,
  }
}
"#;
    compile(src).expect("exhaustive match variants should compile");
}

#[test]
fn match_diagnostics_non_exhaustive_duplicate_unreachable_unknown_arity_field() {
    // Missing variant -> non_exhaustive
    assert_err(
        r#"
enum Shape {
  Point,
  Circle(Int),
  Rect { w: Int, h: Int },
}

query Bad(s: Shape) on Any -> Int {
  return match s {
    Shape::Point => 0,
    Shape::Circle(r) => r,
  }
}
"#,
        "error[non_exhaustive]",
    );

    // Optional enum missing None -> non_exhaustive
    assert_err(
        r#"
enum Flag {
  On,
  Off,
}

query Bad(f: Flag?) on Any -> Int {
  return match f {
    Flag::On => 1,
    Flag::Off => 0,
  }
}
"#,
        "error[non_exhaustive]",
    );

    // Duplicate variant arm -> duplicate_arm
    assert_err(
        r#"
enum Flag {
  On,
  Off,
}

query Bad(f: Flag) on Any -> Int {
  return match f {
    Flag::On => 1,
    Flag::On => 2,
    Flag::Off => 0,
  }
}
"#,
        "error[duplicate_arm]",
    );

    // Arm after wildcard `_` -> unreachable_arm
    assert_err(
        r#"
enum Flag {
  On,
  Off,
}

query Bad(f: Flag) on Any -> Int {
  return match f {
    _ => 0,
    Flag::On => 1,
  }
}
"#,
        "error[unreachable_arm]",
    );

    // Unknown variant -> unknown_variant
    assert_err(
        r#"
enum Flag {
  On,
  Off,
}

query Bad(f: Flag) on Any -> Int {
  return match f {
    Flag::Maybe => 0,
    _ => 1,
  }
}
"#,
        "error[unknown_variant]",
    );

    // Wrong tuple binding arity -> wrong_arity
    assert_err(
        r#"
enum Pair {
  Two(Int, String),
}

query Bad(p: Pair) on Any -> Int {
  return match p {
    Pair::Two(a) => a,
  }
}
"#,
        "error[wrong_arity]",
    );

    // Unknown record field -> unknown_field
    assert_err(
        r#"
enum Node {
  Leaf { val: Int },
}

query Bad(n: Node) on Any -> Int {
  return match n {
    Node::Leaf { missing } => missing,
  }
}
"#,
        "error[unknown_field]",
    );

    // Wrong construction arity -> wrong_arity
    assert_err(
        r#"
enum Pair {
  Two(Int, String),
}

query Bad() on Any -> Pair {
  return Pair::Two(1)
}
"#,
        "error[wrong_arity]",
    );

    // Wrong construction payload type -> type_mismatch
    assert_err(
        r#"
enum Pair {
  Two(Int, String),
}

query Bad() on Any -> Pair {
  return Pair::Two("not_int", "ok")
}
"#,
        "error[type_mismatch]",
    );
}

// ── Tuples ────────────────────────────────────────────────────

#[test]
fn tuples_typing_destructuring_indexing_grouping_and_keyability() {
    let src = r#"
query Swap(p: (Int, String)) on Any -> (String, Int) {
  let (n, s) = p
  let (first_only, _) = p
  let grouped: Int = (n + 1) * 2
  let idx_n: Int = p.0
  let idx_s: String = p.1
  if first_only == idx_n && grouped > 0 {
    return (idx_s, n)
  }
  return (s, idx_n)
}

query KeyableTuples() on Any -> String? {
  let grid: Map<(Int, Int), String> = Map {
    (1, 2): "origin",
    (0, 0): "zero",
  }
  let coords: Set<(Int, Char)> = Set [(1, 'a'), (2, 'b')]
  if coords.has((1, 'a')) {
    return grid.get((1, 2))
  }
  return None
}
"#;
    let ast = parse(src).expect("tuple program should parse");
    let Definition::Query(q) = &ast.definitions[0] else {
        panic!("expected query");
    };
    assert!(matches!(q.variables[0].type_ref, TypeRef::Tuple(ref ts) if ts.len() == 2));

    compile(src).expect("tuples and keyable tuple maps/sets should compile");
}

#[test]
fn tuple_error_diagnostics() {
    // Out-of-bounds tuple index
    assert_err(
        r#"
query Bad(p: (Int, String)) on Any -> Int {
  return p.2
}
"#,
        "error[tuple_index_out_of_bounds]",
    );

    // Indexing optional tuple without narrowing
    assert_err(
        r#"
query Bad(p: (Int, String)?) on Any -> Int {
  return p.0
}
"#,
        "error[optional_access]",
    );

    // Destructuring wrong arity
    assert_err(
        r#"
query Bad(p: (Int, String)) on Any -> Int {
  let (a, b, c) = p
  return a
}
"#,
        "error[wrong_arity]",
    );

    // Destructuring non-tuple
    assert_err(
        r#"
query Bad(x: Int) on Any -> Int {
  let (a, b) = x
  return a
}
"#,
        "error[type_mismatch]",
    );

    // Non-keyable tuple in Map key (contains Float)
    assert_err(
        r#"
query Bad(m: Map<(Int, Float), String>) on Any -> Int {
  return m.len()
}
"#,
        "error[non_keyable_type]",
    );
}
