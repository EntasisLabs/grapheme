//! RFC-0010 Generics v1 end-to-end runtime execution tests through `GraphemeEngine`.

use grapheme_sdk::{GraphemeEngine, TestRunOptions};

#[test]
fn generic_structs_recursive_adts_bounds_and_inference_execute_end_to_end() {
    let source = r#"
struct Span {
  start: Int
  end: Int
}

struct Spanned<T> {
  node: T
  span: Span
}

enum Result<T, E> {
  Ok(T),
  Err(E)
}

enum Tree<T> {
  Leaf(T),
  Branch(Tree<T>, Tree<T>)
}

query First<T>(items: [T]) -> T? {
  if items.len() == 0 {
    return None
  }
  return items.get(0)
}

query Contains<T: Eq>(items: [T], target: T) -> Bool {
  let mut i = 0
  while i < items.len() {
    if items.get(i) == target {
      return true
    }
    i = i + 1
  }
  return false
}

query MinOf<T: Ord>(a: T, b: T) -> T {
  if a < b {
    return a
  }
  return b
}

query IndexBy<K: Key, V>(pairs: [(K, V)]) -> Map<K, V> {
  let mut out: Map<K, V> = Map {}
  let mut i = 0
  while i < pairs.len() {
    let p = pairs.get(i)
    if p is None {
      return out
    }
    out = out.set(p.0, p.1)
    i = i + 1
  }
  return out
}

query Swap<T>(mut a: T, mut b: T) -> None {
  let tmp = move a
  a = move b
  b = move tmp
  return None
}

query Peek<T>(x: ref T) -> ref T on x {
  return x
}

query SumTree(t: Tree<Int>) -> Int {
  match t {
    Tree::Leaf(n) => { return n }
    Tree::Branch(l, r) => { return SumTree(t: l) + SumTree(t: r) }
  }
}

query UnwrapOr<T, E>(res: Result<T, E>, fallback: T) -> T {
  match res {
    Result::Ok(v) => { return v }
    Result::Err(_) => { return fallback }
  }
}

query RunShowcase() -> (Int, String, Bool, String, Int, String, Int) {
  let span = Span { start: 1, end: 4 }
  let sp = Spanned { node: "ident", span: span }

  let tree: Tree<Int> = Tree::Branch(
    Tree::Branch(Tree::Leaf(10), Tree::Leaf(20)),
    Tree::Leaf(12)
  )
  let sum = SumTree(t: tree)

  let ok: Result<Int, String> = Result::Ok(sum)
  let err = Result<Int, String>::Err("missing")
  let unwrapped = UnwrapOr(res: ok, fallback: 0) + UnwrapOr(res: err, fallback: 8)

  let found = Contains(items: ["alpha", "beta", "gamma"], target: "beta")
  let smallest_str = MinOf(a: "pear", b: "apple")
  let smallest_pair = MinOf(a: (2, "b"), b: (2, "a"))

  let idx = IndexBy(pairs: [("x", 100), ("y", 200)])
  let y_val = idx.get("y") ?? 0

  let mut left = "L"
  let mut right = "R"
  let _ = Swap(a: mut left, b: mut right)
  let peeked = Peek(x: ref left)

  return (unwrapped, sp.node, found, smallest_str, y_val, peeked.to_owned() + smallest_pair.1, span.end)
}

test GenericsShowcasePasses {
  let res = run RunShowcase()
  assert res.0 == 50
  assert res.1 == "ident"
  assert res.2 == true
  assert res.3 == "apple"
  assert res.4 == 200
  assert res.5 == "Ra"
  assert res.6 == 4

  // Direct generic calls from test blocks (both inferred and explicit type args!)
  let f1 = run First(items: [7, 8, 9])
  assert f1 == 7

  let f2 = run First<Int>(items: [])
  assert f2 == None

  let m = run MinOf(a: "cat", b: "ant")
  assert m == "ant"
}
"#;

    let engine = GraphemeEngine::builder().build();
    let report = engine
        .run_tests_source(source, &TestRunOptions::all())
        .expect("generics showcase should compile and execute cleanly");
    let tests = report.tests.expect("test results should be present");
    assert_eq!(tests.failed_count, 0, "unexpected failures: {tests:#?}");
    assert_eq!(tests.passed_count, 1);
}
