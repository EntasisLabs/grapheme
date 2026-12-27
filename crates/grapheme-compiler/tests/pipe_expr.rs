//! Expression-level value-threading `|>`.

use grapheme_compiler::ast::{Definition, SExpr, Stmt};
use grapheme_compiler::{compile, parse};

fn assert_err(source: &str, needle: &str) {
    let err = compile(source).expect_err("compile should fail");
    let message = err.to_string();
    assert!(message.contains(needle), "expected {needle} in:\n{message}");
}

#[test]
fn pipe_in_let_and_return_compiles() {
    compile(
        r#"
query Add(a: Int, b: Int) -> Int {
    return a + b
}

query Inc(n: Int) -> Int {
    return n + 1
}

query Main() -> Int {
    let x = 1 |> Inc()
    return x |> Add(b: 2)
}
"#,
    )
    .expect("pipe in let/return should compile");
}

#[test]
fn pipe_query_body_and_zero_extra_args() {
    compile(
        r#"
query TrimLike(s: String) -> String {
    return s
}

query Main(s: String) -> String {
    s |> TrimLike()
}
"#,
    )
    .expect("query body pipe should compile");
}

#[test]
fn pipe_rejects_duplicate_first_parameter() {
    assert_err(
        r#"
query Add(a: Int, b: Int) -> Int {
    return a + b
}

query Main() -> Int {
    return 1 |> Add(a: 9, b: 2)
}
"#,
        "duplicate_pipe_arg",
    );
}

#[test]
fn workflow_pipeline_still_parses() {
    let source = r#"
query Main {
    set { message: "hi" }
    |> core.echo(message: $state.message)
}
"#;
    let ast = parse(source).expect("workflow pipeline should parse");
    match &ast.definitions[0] {
        Definition::Query(q) => {
            assert!(
                q.statements.is_empty(),
                "workflow body must stay a pipeline"
            );
            assert!(!q.pipelines.is_empty());
        }
        other => panic!("expected query, got {other:?}"),
    }
}

#[test]
fn parsed_let_pipe_is_a_pipe_node() {
    let ast = parse(
        r#"
query Inc(n: Int) -> Int { return n + 1 }
query Main() -> Int {
    let x = 1 |> Inc()
    return x
}
"#,
    )
    .expect("parse");
    let Definition::Query(q) = &ast.definitions[1] else {
        panic!("expected Main");
    };
    match &q.statements[0] {
        Stmt::Let { expr, .. } => {
            assert!(
                matches!(expr, SExpr::Pipe { .. }),
                "let initializer should keep |> in the AST"
            );
        }
        other => panic!("expected let, got {other:?}"),
    }
}
