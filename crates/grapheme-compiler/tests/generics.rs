//! RFC-0010 Parametric Generics v1 compiler, bounds, ownership, CFG MIR, and native layout tests.

use grapheme_compiler::compile;
use grapheme_compiler::layout::{DropKind, LayoutEngine, LayoutRepr, TargetAbi};

fn assert_compile_err(source: &str, expected: &str) {
    let err = compile(source)
        .expect_err(&format!("expected compilation failure containing '{expected}'"));
    let msg = err.to_string();
    assert!(
        msg.contains(expected),
        "expected error containing '{expected}', got: {msg}"
    );
}

#[test]
fn generic_structs_enums_functions_inference_and_nested_angle_brackets() {
    let source = r#"
struct Span {
  start: Int
  end: Int
}

struct Spanned<T> {
  node: T
  span: Span
}

struct Box<T> {
  value: T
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

query UnwrapOr<T, E>(res: Result<T, E>, fallback: T) -> T {
  match res {
    Result::Ok(v) => { return v }
    Result::Err(_) => { return fallback }
  }
}

query WrapTwice<T>(x: T) -> Box<Box<T>> {
  return Box { value: Box { value: x } }
}

query Main() -> (Int, String, Int) {
  let s = Span { start: 0, end: 5 }
  let sp_int = Spanned { node: 42, span: s }
  let sp_str = Spanned<String> { node: "hi", span: s }

  // Nested `>>` type syntax + inferred generic call
  let nested: Box<Box<Int>> = WrapTwice(x: sp_int.node)
  let first_num = First(items: [10, 20]) ?? 0
  let empty_first = First<Int>(items: []) ?? 99

  // Ensure `<` comparison still parses cleanly alongside `<T>` generics!
  let cmp = if first_num < empty_first then 1 else 0

  let ok_res: Result<Int, String> = Result::Ok(nested.value.value + cmp)
  let err_res = Result<Int, String>::Err("boom")
  let a = UnwrapOr(res: ok_res, fallback: 0)
  let b = UnwrapOr(res: err_res, fallback: 7)

  // Recursive generic ADT instantiation
  let tree: Tree<Int> = Tree::Branch(Tree::Leaf(a), Tree::Leaf(b))
  match tree {
    Tree::Leaf(n) => { return (n, sp_str.node, empty_first) }
    Tree::Branch(_, _) => { return (a + b, sp_str.node, empty_first) }
  }
}
"#;

    let compiled = compile(source).expect("generic program should compile and pass MIR verification");
    // Monomorphized concrete definitions exist in HIR and MIR (no raw generic templates left).
    assert!(compiled.hir.struct_defs.iter().all(|s| s.type_params.is_empty()));
    assert!(compiled.hir.enum_defs.iter().all(|e| e.type_params.is_empty()));
    assert!(compiled.hir.executable_defs.iter().all(|f| f.type_params.is_empty()));
    assert!(compiled.hir.struct_defs.iter().any(|s| s.name == "Spanned__Int"));
    assert!(compiled.hir.struct_defs.iter().any(|s| s.name == "Spanned__String"));
    assert!(compiled.hir.enum_defs.iter().any(|e| e.name == "Result__Int__String"));
    assert!(compiled.hir.enum_defs.iter().any(|e| e.name == "Tree__Int"));
    assert!(compiled.mir.functions.iter().any(|f| f.name == "First__Int"));
    assert!(compiled.mir.functions.iter().any(|f| f.name == "UnwrapOr__Int__String"));
}

#[test]
fn builtin_structural_bounds_enforced_at_definition_and_instantiation_sites() {
    // 1. Definition-site: `==` on unbounded T rejected even when never called!
    assert_compile_err(
        r#"
query BadEq<T>(a: T, b: T) -> Bool {
  return a == b
}
"#,
        "missing_type_bound",
    );

    // 2. Definition-site: `<` on unbounded T rejected even when never called!
    assert_compile_err(
        r#"
query BadOrd<T>(a: T, b: T) -> Bool {
  return a < b
}
"#,
        "missing_type_bound",
    );

    // 3. Definition-site: `Map<T, Int>` requires `T: Key`!
    assert_compile_err(
        r#"
struct BadMap<T> {
  table: Map<T, Int>
}
"#,
        "missing_type_bound",
    );

    // 4. Definition-site: forwarding `T: Eq` into callee requiring `T: Ord` rejected!
    assert_compile_err(
        r#"
query Less<T: Ord>(a: T, b: T) -> Bool {
  return a < b
}

query Wrapper<T: Eq>(a: T, b: T) -> Bool {
  return Less(a: a, b: b)
}
"#,
        "missing_type_bound",
    );

    // 5. Unknown bound name rejected with clear diagnostic!
    assert_compile_err(
        r#"
query BadBound<T: Serializable>(x: T) -> T {
  return x
}
"#,
        "unknown_type_bound",
    );

    // 6. Duplicate type parameter rejected!
    assert_compile_err(
        r#"
struct Dup<T, T> {
  a: T
}
"#,
        "duplicate_type_param",
    );

    // 7. Instantiation-site: `[Int]` does not satisfy `Ord`!
    assert_compile_err(
        r#"
query MinOf<T: Ord>(a: T, b: T) -> T {
  if a < b { return a }
  return b
}

query Main() -> [Int] {
  return MinOf(a: [1], b: [2])
}
"#,
        "unsatisfied_type_bound",
    );

    // 8. Instantiation-site: `Float` does not satisfy `Key`!
    assert_compile_err(
        r#"
query EmptyMap<K: Key, V>() -> Map<K, V> {
  let out: Map<K, V> = Map {}
  return out
}

query Main() -> Map<Float, Int> {
  return EmptyMap<Float, Int>()
}
"#,
        "unsatisfied_type_bound",
    );

    // 9. Valid bound implications: `Key` implies `Ord` and `Eq`; `Ord` implies `Eq`!
    let valid_bounds = r#"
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
  if a == b { return a }
  if a < b { return a }
  return b
}

query UseKeyAsOrd<K: Key>(a: K, b: K) -> K {
  return MinOf(a: a, b: b)
}

query Main() -> (Bool, Int, String) {
  let has = Contains(items: [1, 2, 3], target: 2)
  let m = UseKeyAsOrd(a: 9, b: 3)
  let s = MinOf(a: "zebra", b: "apple")
  return (has, m, s)
}
"#;
    compile(valid_bounds).expect("bound implication Key => Ord => Eq should compile cleanly");
}

#[test]
fn generic_arity_inference_and_monomorphization_limit_diagnostics() {
    // Wrong arity on generic struct
    assert_compile_err(
        r#"
struct Box<T> { value: T }
query Main(b: Box<Int, String>) -> Int { return 0 }
"#,
        "wrong_type_arity",
    );

    // Bare generic struct without type args in type annotation
    assert_compile_err(
        r#"
struct Box<T> { value: T }
query Main(b: Box) -> Int { return 0 }
"#,
        "wrong_type_arity",
    );

    // Type args applied to non-generic function
    assert_compile_err(
        r#"
query Add(a: Int, b: Int) -> Int { return a + b }
query Main() -> Int { return Add<Int>(a: 1, b: 2) }
"#,
        "wrong_type_arity",
    );

    // Uninferable type argument without annotation or explicit `<...>`
    assert_compile_err(
        r#"
query MakeEmpty<T>() -> [T] {
  let xs: [T] = []
  return xs
}
query Main() -> Int {
  let _ = MakeEmpty()
  return 0
}
"#,
        "cannot_infer_type_args",
    );

    // Infinite polymorphic recursion hits monomorphization_limit!
    assert_compile_err(
        r#"
query Diverge<T>(x: T) -> Int {
  return Diverge(x: [x])
}
query Main() -> Int {
  return Diverge(x: 1)
}
"#,
        "monomorphization_limit",
    );
}

#[test]
fn generics_enforce_rfc0009_ref_quarantine_and_support_ref_and_mut_params() {
    // 1. Owned generic struct CANNOT be instantiated with `ref String`!
    assert_compile_err(
        r#"
struct Box<T> {
  value: T
}

query Main(s: String) -> Int {
  let b = Box<ref String> { value: ref s }
  return 0
}
"#,
        "ref_type_arg",
    );

    // 2. Owned generic struct CANNOT be instantiated with a `ref struct`!
    assert_compile_err(
        r#"
ref struct View {
  text: ref String
}

struct Box<T> {
  value: T
}

query Main(s: String) -> Int {
  let v = View { text: ref s }
  let b = Box<View> { value: v }
  return 0
}
"#,
        "ref_type_arg",
    );

    // 3. Valid RFC-0009 + RFC-0010 composition: `ref T`, `on`, `mut T`, `move`, and generic `ref struct`!
    let valid_ownership_generics = r#"
ref struct SliceView<T> {
  items: ref [T]
  pos: Int
}

query Peek<T>(x: ref T) -> ref T on x {
  return x
}

query Swap<T>(mut a: T, mut b: T) -> None {
  let tmp = move a
  a = move b
  b = move tmp
  return None
}

query MakeView<T>(xs: [T]) -> SliceView<T> on xs {
  return SliceView { items: ref xs, pos: 0 }
}

query Main() -> (String, Int) {
  let mut a = "first"
  let mut b = "second"
  let _ = Swap(a: mut a, b: mut b)
  let r = Peek(x: ref a)
  let nums = [10, 20, 30]
  let view = MakeView(xs: nums)
  return (r.to_owned(), view.pos)
}
"#;
    compile(valid_ownership_generics)
        .expect("generics with ref T, on, mut T, move, and ref struct should pass ownership & MIR verification");
}

#[test]
fn native_layout_and_lifo_drop_glue_on_monomorphized_generics() {
    let source = r#"
struct Span {
  start: Int
  end: Int
}

struct Spanned<T> {
  node: T
  span: Span
}

enum Tree<T> {
  Leaf(T),
  Branch(Tree<T>, Tree<T>)
}

query Main() -> Int {
  let s = Span { start: 0, end: 4 }
  let a = Spanned<Int> { node: 1, span: s }
  let b = Spanned<String> { node: "tok", span: s }
  let t: Tree<Int> = Tree::Branch(Tree::Leaf(a.node), Tree::Leaf(2))
  let _b = b
  let _t = t
  return 0
}
"#;

    let compiled = compile(source).expect("monomorphized layout test program should compile");

    for abi in [TargetAbi::Native64, TargetAbi::Wasm32] {
        let engine = LayoutEngine::new(&compiled.hir, abi);
        let layouts = engine.layout_all().expect("layout_all should succeed");

        // `Spanned<Int>` -> unboxed 24-byte struct (Int 8 + Span 16), needs_drop == false!
        let sp_int = &layouts.structs["Spanned__Int"];
        assert_eq!(sp_int.size, 24);
        assert_eq!(sp_int.align, 8);
        assert!(!sp_int.needs_drop);

        // `Spanned<String>` -> CowHandle + Span, needs_drop == true, LIFO drop plan drops `node`!
        let sp_str = &layouts.structs["Spanned__String"];
        assert_eq!(sp_str.size, 24);
        assert!(sp_str.needs_drop);
        let sp_str_drop = engine.plan_drop_glue("Spanned__String").unwrap();
        assert_eq!(sp_str_drop.steps.len(), 1);
        assert_eq!(sp_str_drop.steps[0].field_name, "node");
        assert_eq!(sp_str_drop.steps[0].kind, DropKind::CowRelease);

        // Recursive generic ADT `Tree<Int>` -> automatically boxes both `Branch` recursive children!
        let tree_int = &layouts.enums["Tree__Int"];
        let LayoutRepr::TaggedEnum(el) = &tree_int.repr else {
            panic!("Tree__Int must have TaggedEnum layout");
        };
        assert_eq!(el.boxed_recursive_edges.len(), 2);
        assert_eq!(tree_int.size, if abi == TargetAbi::Native64 { 24 } else { 16 });
        assert!(tree_int.needs_drop);
        let tree_drop = engine.plan_drop_glue("Tree__Int").unwrap();
        let (_, _, branch_drops) = tree_drop
            .variant_plans
            .iter()
            .find(|(name, _, _)| name == "Branch")
            .expect("Branch variant drop plan");
        assert_eq!(branch_drops.len(), 2);
        assert_eq!(branch_drops[0].field_name, "1");
        assert_eq!(branch_drops[1].field_name, "0");
    }
}
