//! RFC-0009 Runtime Execution Conformance Tests:
//! - COW value semantics, explicit `move`, `let mut`, reassignment, `while` loops
//! - Caller-visible `mut` parameters (including disjoint struct field mutation)
//! - Zero-copy `ref struct Lexer` + `ref struct TokenView` + `NextToken(mut lex: Lexer) -> TokenView? on lex`
//!   tokenizer written entirely in Grapheme!

use grapheme_sdk::{GraphemeEngine, TestRunOptions};

#[test]
fn move_mut_params_disjoint_fields_and_while_loop_execute_end_to_end() {
    let source = r#"
struct Pair {
  left: Int
  right: Int
}

query Swap(mut a: Int, mut b: Int) -> Int {
  let tmp = a
  a = b
  b = tmp
  return a + b
}

query SumTo(n: Int) -> Int {
  let mut i = 1
  let mut acc = 0
  while i <= n {
    acc = acc + i
    i = i + 1
  }
  return acc
}

query OwnershipShowcase(seed: String) -> (String, Int, Int, Int) {
  // COW default copy keeps original independent
  let copy = seed
  let moved = move seed
  let combined = copy + ":" + moved

  // Disjoint field mut borrows mutate caller's struct in place
  let mut pair = Pair { left: 7, right: 35 }
  let sum = Swap(a: mut pair.left, b: mut pair.right)

  // Reassigning a moved let mut binding restores Owned
  let mut s = "old"
  let _ = move s
  s = combined

  return (s, pair.left, pair.right, sum + SumTo(n: 4))
}

test OwnershipAndMutExecution {
  let res = run OwnershipShowcase(seed: "hi")
  assert res.0 == "hi:hi"
  assert res.1 == 35
  assert res.2 == 7
  assert res.3 == 52
}
"#;

    let engine = GraphemeEngine::builder().build();
    let report = engine
        .run_tests_source(source, &TestRunOptions::all())
        .expect("ownership showcase should compile and run");
    let tests = report.tests.expect("test results should be present");
    assert_eq!(
        tests.failed_count, 0,
        "unexpected test failures: {tests:#?}"
    );
    assert_eq!(tests.passed_count, 1);
}

#[test]
fn zero_copy_ref_struct_lexer_tokenizer_in_grapheme() {
    let source = r#"
ref struct Lexer {
  source: ref String
  pos: Int
}

ref struct TokenView {
  text: ref String
  start: Int
  end: Int
}

query SkipWhitespace(mut lex: Lexer) -> Int {
  let total = lex.source.len_bytes()
  while lex.pos < total {
    let ch = lex.source.char_at_byte(lex.pos)
    if ch is None {
      return lex.pos
    }
    if !ch.is_whitespace() {
      return lex.pos
    }
    let next = lex.source.next_char_offset(lex.pos)
    if next is None {
      return lex.pos
    }
    lex.pos = next
  }
  return lex.pos
}

query NextToken(mut lex: Lexer) -> TokenView? on lex {
  let _ = SkipWhitespace(lex: mut lex)
  let total = lex.source.len_bytes()
  if lex.pos >= total {
    return None
  }
  let start = lex.pos
  while lex.pos < total {
    let ch = lex.source.char_at_byte(lex.pos)
    if ch is None {
      let slice = lex.source.slice_ref(start, lex.pos)
      if slice is None {
        return None
      }
      return TokenView { text: slice, start: start, end: lex.pos }
    }
    if ch.is_whitespace() {
      let slice = lex.source.slice_ref(start, lex.pos)
      if slice is None {
        return None
      }
      return TokenView { text: slice, start: start, end: lex.pos }
    }
    let next = lex.source.next_char_offset(lex.pos)
    if next is None {
      return None
    }
    lex.pos = next
  }
  let slice = lex.source.slice_ref(start, lex.pos)
  if slice is None {
    return None
  }
  return TokenView { text: slice, start: start, end: lex.pos }
}

query Tokenize(input: String) -> [String] {
  let mut lex = Lexer { source: ref input, pos: 0 }
  let mut tokens: [String] = []
  let mut done = false
  while !done {
    let tok = NextToken(lex: mut lex)
    if tok is None {
      done = true
    } else {
      tokens = tokens.push(tok.text.to_owned())
    }
  }
  return tokens
}

test ZeroCopyLexerTokenizesSource {
  let toks = run Tokenize(input: "  let   x = 42 + 100  ")
  assert toks == ["let", "x", "=", "42", "+", "100"]

  let empty = run Tokenize(input: "   ")
  assert empty == []
}
"#;

    grapheme_runtime::cow::reset_cow_metrics();
    let engine = GraphemeEngine::builder().build();
    let report = engine
        .run_tests_source(source, &TestRunOptions::all())
        .expect("zero-copy Lexer should compile and pass ownership checks");
    let metrics = grapheme_runtime::cow::snapshot_cow_metrics();
    let tests = report.tests.expect("test results should be present");
    assert_eq!(
        tests.failed_count, 0,
        "unexpected test failures: {tests:#?}"
    );
    assert_eq!(tests.passed_count, 1);

    // Physical COW & zero-copy guarantees observed directly in the runtime:
    // - 6 tokens sliced via zero-copy `slice_ref` and materialized exactly 6 times via `.to_owned()`
    // - `mut lex` passed by move-in/move-out mutates `lex.pos` in place (`in_place_mutations > 0`, `cow_detaches == 0`)!
    assert!(
        metrics.zero_copy_slices >= 6,
        "expected >= 6 zero-copy StrSlice borrows, got {metrics:#?}"
    );
    assert_eq!(
        metrics.materialized_to_owned, 6,
        "expected exactly 6 explicit .to_owned() materializations, got {metrics:#?}"
    );
    assert!(
        metrics.in_place_mutations > 0,
        "expected unique mut lex updates to mutate in place, got {metrics:#?}"
    );
    assert_eq!(
        metrics.cow_detaches, 0,
        "unique mut lex should incur 0 COW detaches, got {metrics:#?}"
    );
}

#[test]
fn move_of_shared_struct_triggers_cow_detach_without_mutating_alias() {
    let source = r#"
struct Counter {
  value: Int
}

query SharedThenMovedDetach() -> (Int, Int) {
  let a = Counter { value: 10 }
  let alias = a
  let mut moved = move a
  // `moved` was moved, NOT unique (`alias` still shares the backing Arc!) -> must COW-detach!
  moved.value = 99
  return (alias.value, moved.value)
}

test MoveDoesNotCorruptSharedAlias {
  let res = run SharedThenMovedDetach()
  assert res.0 == 10
  assert res.1 == 99
}
"#;

    grapheme_runtime::cow::reset_cow_metrics();
    let engine = GraphemeEngine::builder().build();
    let report = engine
        .run_tests_source(source, &TestRunOptions::all())
        .expect("shared-then-moved COW detach test should compile and run");
    let metrics = grapheme_runtime::cow::snapshot_cow_metrics();
    let tests = report.tests.expect("test results should be present");
    assert_eq!(tests.failed_count, 0, "unexpected failures: {tests:#?}");
    assert_eq!(tests.passed_count, 1);
    assert!(
        metrics.moves >= 1,
        "expected explicit move counter to increment, got {metrics:#?}"
    );
    assert!(
        metrics.cow_detaches >= 1,
        "mutating a moved-but-shared struct must trigger a physical COW detach, got {metrics:#?}"
    );
}
