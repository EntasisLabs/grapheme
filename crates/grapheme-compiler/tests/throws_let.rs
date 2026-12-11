//! First slice of `let` and `throws`: statement bodies on the five op kinds.
//! 0.11 pipelines stay on `$param` and are not rewritten.

use grapheme_compiler::ast::Definition;
use grapheme_compiler::{compile, parse};

fn assert_err(source: &str, needle: &str) {
    let err = compile(source).expect_err("compile should fail");
    let message = err.to_string();
    assert!(message.contains(needle), "expected {needle} in:\n{message}");
}

#[test]
fn language_tour_example_compiles() {
    compile(
        r#"
error PayError { code: Int }

query Charge(cents: Int) on Any throws PayError -> Int {
  if cents <= 0 {
    fail PayError { code: 1, message: "empty" }
  }
  let paid = cents
  return paid
}
"#,
    )
    .expect("language tour example");
}

#[test]
fn let_binds_and_can_be_used() {
    let source = r#"
query Q() {
  let x = 1
  let y: Int = x
}
"#;
    compile(source).expect("let binding is in scope");
}

#[test]
fn let_annotation_must_match() {
    assert_err(
        r#"
query Q() {
  let x: String = 1
}
"#,
        "error[type_mismatch]",
    );
}

#[test]
fn let_cannot_shadow_a_param_or_another_let() {
    assert_err(
        r#"
query Q(x: Int) {
  let x = 2
}
"#,
        "error[shadow]",
    );
    assert_err(
        r#"
query Q() {
  let x = 1
  let x = 2
}
"#,
        "error[shadow]",
    );
    assert_err(
        r#"
struct Rec { id: Int }
query Q on Rec {
  let id = 1
}
"#,
        "error[shadow]",
    );
}

#[test]
fn let_ends_at_the_block_and_does_not_leak_to_other_ops() {
    assert_err(
        r#"
query Q() {
  if true {
    let x = 1
  }
  let y = x
}
"#,
        "error[unresolved_name]",
    );
    assert_err(
        r#"
query A() {
  let x = 1
}
query B() {
  let y = x
}
"#,
        "error[unresolved_name]",
    );
}

#[test]
fn throws_question_and_match() {
    compile(
        r#"
error E { code: Int }

query Boom() on Any throws E -> Int {
  fail E { code: 1, message: "boom" }
}

query Use(n: Int) {
  let y = n
}

query Main() throws E {
  let r = Boom()?
  let handled = match Boom() {
    E(e) => 0,
    _ => r
  }
  Use(n: handled)
}
"#,
    )
    .expect("? and match handle E");
}

#[test]
fn is_narrows_in_the_else_branch() {
    compile(
        r#"
error E { }

query Boom() on Any throws E -> Int {
  fail E { message: "boom" }
}

query Use(n: Int) {
  let y = n
}

query Main() throws E {
  let r = Boom()
  if r is E(e) {
    let kept = e
  } else {
    Use(n: r)
  }
}
"#,
    )
    .expect("else sees Int");

    assert_err(
        r#"
error E { }

query Boom() on Any throws E -> Int {
  fail E { message: "boom" }
}

query Use(n: Int) {
  let y = n
}

query Main() throws E {
  let r = Boom()
  if r is E(e) {
    Use(n: r)
  }
}
"#,
        "error[unchecked_error]",
    );
}

#[test]
fn undeclared_error_question_outside_throws_and_unchecked() {
    assert_err(
        r#"
error E { }
query Boom() throws E { fail E { message: "x" } }
query Main() throws Timeout {
  let r = Boom()?
}
"#,
        "error[undeclared_error]",
    );
    assert_err(
        r#"
error E { }
query Boom() throws E { fail E { message: "x" } }
query Main() {
  let r = Boom()?
}
"#,
        "error[question_mark]",
    );
    assert_err(
        r#"
error E { }
query Boom() on Any throws E -> Int { fail E { message: "x" } }
query Use(n: Int) { let y = n }
query Main() throws E {
  let r = Boom()
  Use(n: r)
}
"#,
        "error[unchecked_error]",
    );
    assert_err(
        r#"
error Other { }
query Main() throws Other {
  fail E { message: "no" }
}
"#,
        "error[unknown_type]",
    );
}

#[test]
fn fail_must_be_declared() {
    compile(
        r#"
error E { }
query Main() throws E {
  fail E { message: "boom" }
}
"#,
    )
    .expect("declared fail");
    assert_err(
        r#"
error E { }
query Main() throws Timeout {
  fail E { message: "boom" }
}
"#,
        "error[undeclared_error]",
    );
}

#[test]
fn each_op_kind_accepts_throws_and_let() {
    compile(
        r#"
error E { }

state App { count: Int = 0 }

query Q() throws E { let x = 1 }
mutation M() throws E { let x = 1 }
task T on App throws E { let x = 1 }
iterator I on Any throws E { let x = 1 }
subscription S() throws E { let x = 1 }
"#,
    )
    .expect("query, mutation, task, iterator, and subscription");
}

#[test]
fn throws_union_and_capability_error_and_timeout() {
    compile(
        r#"
error A { }
error B { }

query Boom() throws A | B {
  fail A { message: "a" }
}

query Main() throws A | B {
  let r = Boom()?
}

query Fetch() throws CapabilityError {
  let page = http.get(url: "https://example.com")?
}

query Slow() throws Timeout {
  fail Timeout { message: "slow" }
}
"#,
    )
    .expect("union, CapabilityError, and Timeout");

    assert_err(
        r#"
query Show(s: String) { let y = s }
query Q() throws CapabilityError {
  let page = http.get(url: "https://example.com")
  Show(s: page)
}
"#,
        "error[unchecked_error]",
    );
}

#[test]
fn pipeline_programs_keep_dollar_params() {
    compile(
        r#"
query Hello($name: String) {
  core.echo(message: $name)
}
"#,
    )
    .expect("0.11 pipeline");

    let program = parse(
        r#"
query Hello {
  core.echo(message: "hi")
}
"#,
    )
    .expect("parse");
    let Definition::Query(query) = &program.definitions[0] else {
        panic!("query");
    };
    assert!(query.statements.is_empty());
    assert!(!query.pipelines.is_empty());

    assert_err(
        r#"
query Q($x: Int) {
  let y = 1
}
"#,
        "error[dollar_param]",
    );
    assert_err(
        r#"
query Q(x: Int) {
  core.echo(message: "hi")
}
"#,
        "error[bare_param]",
    );
    assert_err(
        r#"
query Q(x: Int) {
  let y = $x
}
"#,
        "error[unknown_tag]",
    );
}

#[test]
fn throws_is_recorded_on_the_artifact() {
    let compiled = compile(
        r#"
error E { code: Int }
query Main() throws E {
  fail E { code: 2, message: "m" }
}
"#,
    )
    .expect("compile");
    let function = compiled
        .mir
        .functions
        .iter()
        .find(|function| function.name == "Main")
        .expect("Main");
    assert_eq!(function.throws, vec!["E".to_string()]);
    let error = compiled
        .mir
        .errors
        .iter()
        .find(|error| error.name == "E")
        .expect("error E");
    assert!(error.fields.iter().any(|field| field.name == "message"));
    assert!(error.fields.iter().any(|field| field.name == "code"));
}

#[test]
fn pipeline_call_to_a_throwing_op_is_unchecked() {
    assert_err(
        r#"
error E { }
query Boom() throws E { fail E { message: "x" } }
query Main($y: Int) {
  Boom()
}
"#,
        "error[unchecked_error]",
    );
}
