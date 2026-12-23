//! End-to-end runtime & SDK tests for RFC-0008 Slice 4:
//! - Payload-carrying `enum`s (unit, tuple, record variants)
//! - Recursive AST (`enum Expr`) + recursive evaluator in Grapheme
//! - Tuples `(A, B)`, destructuring `let (a, b) = ...`, `.0`/`.1` indexing, and tuple Map/Set keys
//! - Deterministic RFC-0008 JSON boundary shapes (`$variant`, `$values`, tuple arrays)

use grapheme_sdk::{GraphemeEngine, TestRunOptions};
use serde_json::json;

#[test]
fn recursive_expression_ast_evaluator_in_grapheme() {
    let src = r#"
enum BinOp {
  Add,
  Sub,
  Mul,
}

enum Expr {
  Empty,
  IntLit(Int),
  Ident(String),
  Neg(Expr),
  Binary {
    op: BinOp,
    left: Expr,
    right: Expr,
  },
}

query Eval(expr: Expr, vars: Map<String, Int>) on Any -> Int {
  return match expr {
    Expr::Empty => 0,
    Expr::IntLit(n) => n,
    Expr::Ident(name) => vars.get(name) ?? 0,
    Expr::Neg(inner) => -Eval(expr: inner, vars: vars),
    Expr::Binary { op, left: l, right } => match op {
      BinOp::Add => Eval(expr: l, vars: vars) + Eval(expr: right, vars: vars),
      BinOp::Sub => Eval(expr: l, vars: vars) - Eval(expr: right, vars: vars),
      BinOp::Mul => Eval(expr: l, vars: vars) * Eval(expr: right, vars: vars),
    },
  }
}

query BuildAndEval(x: Int) on Any -> (Expr, Int) {
  let vars: Map<String, Int> = Map { "x": x, "y": 10 }
  let lhs = Expr::Binary {
    op: BinOp::Add,
    left: Expr::IntLit(2),
    right: Expr::Ident("x"),
  }
  let rhs = Expr::Neg(Expr::Binary {
    op: BinOp::Sub,
    left: Expr::Ident("y"),
    right: Expr::IntLit(3),
  })
  let ast = Expr::Binary {
    op: BinOp::Mul,
    left: lhs,
    right: rhs,
  }
  let value = Eval(expr: ast, vars: vars)
  return (ast, value)
}

query TupleAndMapDemo(x: Int) on Any -> Int {
  let pair = BuildAndEval(x: x)
  let (ast, val) = pair
  let (_, same_val) = pair
  assert val == same_val
  assert pair.1 == val

  let grid: Map<(Int, Int), String> = Map {
    (1, 2): "hit",
    (0, 0): "origin",
  }
  let label = grid.get((1, 2)) ?? "miss"
  assert label == "hit"

  let empty_val = Eval(expr: Expr::Empty, vars: Map<String, Int> {})
  assert empty_val == 0

  let re_eval = Eval(expr: ast, vars: Map { "x": x, "y": 10 })
  return re_eval
}

test eval_recursive_ast_and_tuples on TupleAndMapDemo {
  let res = run(x: 4)
  // (2 + 4) * -(10 - 3) = 6 * -7 = -42
  assert res == -42
}

test direct_ast_construction on Eval {
  let tree = Expr::Binary {
    op: BinOp::Add,
    left: Expr::IntLit(19),
    right: Expr::IntLit(23),
  }
  let ans = run(expr: tree, vars: Map<String, Int> {})
  assert ans == 42
}

test tuple_indexing_and_variant_equality on BuildAndEval {
  let out = run(x: 4)
  assert out.1 == -42
  let empty = Expr::Empty
  assert empty == Expr::Empty
  let lit = Expr::IntLit(7)
  assert lit == Expr::IntLit(7)
}
"#;

    let report = GraphemeEngine::builder()
        .build()
        .run_tests_source(src, &TestRunOptions::all())
        .expect("Slice 4 test suite should compile and execute");
    assert!(report.passed, "failures: {report:#?}");
    assert_eq!(report.tests.as_ref().unwrap().passed_count, 3);
}

#[test]
fn store_session_variants_tuples_and_json_boundary() {
    let src = r#"
enum BinOp {
  Add,
  Sub,
}

enum Expr {
  Empty,
  IntLit(Int),
  Binary {
    op: BinOp,
    left: Expr,
    right: Expr,
  },
}

state AstStore {
  op: BinOp = BinOp::Add
  empty_node: Expr = Expr::Empty
  lit_node: Expr = Expr::IntLit(42)
  bin_node: Expr = Expr::Binary {
    op: BinOp::Add,
    left: Expr::IntLit(1),
    right: Expr::IntLit(2),
  }
  span: (Int, String) = (10, "ident")
  table: Map<(Int, Int), String> = Map {
    (2, 1): "b",
    (1, 2): "a",
  }
  seen: Set<(Int, Char)> = Set [(2, 'b'), (1, 'a'), (1, 'a')]

  derive span_offset: Int = $span.0
  derive span_kind: String = $span.1
  derive hit_a: String = $table.get((1, 2)) ?? "none"
  derive has_pair: Bool = $seen.has((1, 'a'))
}

mutation UpdateStore on AstStore {
  apply {
    op: BinOp::Sub,
    lit_node: Expr::IntLit(99),
    span: ($span.0 + 5, "number"),
    table: $table.set((0, 0), "zero"),
    seen: $seen.insert((0, 'z'))
  }
}
"#;

    let mut session = GraphemeEngine::builder()
        .build()
        .store_session(src)
        .expect("Slice 4 store session should compile");

    let snap = session.snapshot("AstStore").unwrap();
    // Unit-only enum keeps plain JSON string wire format
    assert_eq!(snap["op"], json!("Add"));
    // Payload-carrying enum uses exact RFC-0008 §D.1 JSON boundary format
    assert_eq!(snap["empty_node"], json!({ "$variant": "Empty" }));
    assert_eq!(
        snap["lit_node"],
        json!({ "$variant": "IntLit", "$values": [42] })
    );
    assert_eq!(
        snap["bin_node"],
        json!({
            "$variant": "Binary",
            "op": "Add",
            "left": { "$variant": "IntLit", "$values": [1] },
            "right": { "$variant": "IntLit", "$values": [2] }
        })
    );
    // Tuple serializes as fixed-length JSON array and supports .0/.1 indexing in derives
    assert_eq!(snap["span"], json!([10, "ident"]));
    assert_eq!(snap["span_offset"], json!(10));
    assert_eq!(snap["span_kind"], json!("ident"));
    // Tuple-keyed Map and Set serialize deterministically in sorted order
    assert_eq!(snap["table"], json!([[[1, 2], "a"], [[2, 1], "b"]]));
    assert_eq!(snap["hit_a"], json!("a"));
    assert_eq!(snap["seen"], json!([[1, "a"], [2, "b"]]));
    assert_eq!(snap["has_pair"], json!(true));

    // Apply mutation and verify updated values
    session.invoke("UpdateStore", None).unwrap();
    let snap = session.snapshot("AstStore").unwrap();
    assert_eq!(snap["op"], json!("Sub"));
    assert_eq!(
        snap["lit_node"],
        json!({ "$variant": "IntLit", "$values": [99] })
    );
    assert_eq!(snap["span"], json!([15, "number"]));
    assert_eq!(snap["span_offset"], json!(15));
    assert_eq!(snap["span_kind"], json!("number"));
    assert_eq!(
        snap["table"],
        json!([[[0, 0], "zero"], [[1, 2], "a"], [[2, 1], "b"]])
    );
    assert_eq!(snap["seen"], json!([[0, "z"], [1, "a"], [2, "b"]]));
}
