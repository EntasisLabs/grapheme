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

    let engine = GraphemeEngine::builder().build();
    let report = engine
        .run_tests_source(source, &TestRunOptions::all())
        .expect("zero-copy Lexer should compile and pass ownership checks");
    let tests = report.tests.expect("test results should be present");
    assert_eq!(
        tests.failed_count, 0,
        "unexpected test failures: {tests:#?}"
    );
    assert_eq!(tests.passed_count, 1);
}
