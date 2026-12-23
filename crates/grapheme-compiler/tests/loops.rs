use std::path::PathBuf;
use std::sync::Arc;

use grapheme_compiler::{
    CompileOptions, MemoryModuleResolver, mir_verify, parser,
    pipeline::compile_program,
    proofs::{self, ClauseStatus},
};

fn compile_ok(src: &str) -> grapheme_compiler::pipeline::CompilationArtifact {
    let ast = parser::parse(src).unwrap_or_else(|e| panic!("parse failed:\n{e}\n---\n{src}"));
    let artifact = compile_program(ast, CompileOptions::default())
        .unwrap_or_else(|e| panic!("compile failed:\n{e}\n---\n{src}"));
    for func in &artifact.mir.functions {
        mir_verify::verify_function(func)
            .unwrap_or_else(|e| panic!("MIR verification failed for '{}':\n{e}\n---\n{src}", func.name));
    }
    artifact
}

fn compile_err(src: &str) -> String {
    let ast = match parser::parse(src) {
        Ok(a) => a,
        Err(e) => return e.to_string(),
    };
    compile_program(ast, CompileOptions::default())
        .expect_err("expected compilation to fail")
        .to_string()
}

#[test]
fn for_loops_all_iterables_and_bindings_compile_and_verify_mir() {
    let src = r#"
query Demo(xs: [String], counts: Map<String, Int>, tags: Set<String>, text: String, raw: Bytes) -> Int {
    let mut total: Int = 0
    for item in xs {
        total += item.len()
    }
    for item, idx in xs {
        total += item.len() + idx
    }
    for ref borrowed in xs {
        total += borrowed.len()
    }
    for (k, v) in counts {
        total += k.len() + v
    }
    for t in tags {
        total += t.len()
    }
    for ch in text {
        if ch.is_ascii_alpha() {
            total += 1
        }
    }
    for b in raw {
        total += b
    }
    for i in 0..5 {
        total += i
    }
    for i in 0..=5 {
        total += i
    }
    return total
}
"#;
    compile_ok(src);
}

#[test]
fn loop_and_while_with_max_directive_and_break_continue_verify_mir() {
    let src = r#"
query BoundedLoops(limit: Int) -> Int {
    let mut acc: Int = 0
    let mut i: Int = 0
    @max(limit)
    loop {
        let step_label = "tick"
        i += 1
        if i == 2 {
            continue
        }
        acc += i + step_label.len()
        if i >= 5 {
            break
        }
    }

    let mut j: Int = 0
    @max(16)
    while j < limit {
        let local_copy = "x"
        j += 1
        if j == 1 {
            continue
        }
        acc += local_copy.len()
        if j == 4 {
            break
        }
    }
    return acc
}
"#;
    compile_ok(src);
}

#[test]
fn literal_and_or_match_patterns_type_check_and_bool_exhaustiveness() {
    let src = r#"
enum Op {
    Plus,
    Minus,
    Star,
    Slash
}

query ClassifyChar(ch: Char?) -> String {
    let res = match ch {
        None => "eof",
        ' ' | '\t' | '\n' | '\r' => "ws",
        '+' | '-' => "add",
        _ => "other"
    }
    return res
}

query ClassifyKeyword(word: String) -> Int {
    let code = match word {
        "let" | "mut" => 1,
        "loop" | "while" | "for" => 2,
        _ => 0
    }
    return code
}

query BoolExhaustive(flag: Bool) -> Int {
    return match flag {
        true => 1,
        false => 0
    }
}

query OpPrecedence(op: Op) -> Int {
    return match op {
        Op::Plus | Op::Minus => 1,
        Op::Star | Op::Slash => 2
    }
}

query SliceCheck(src: String) -> String {
    return src.slice_chars(0, 3)
}
"#;
    compile_ok(src);
}

#[test]
fn diagnostics_invalid_loop_control_not_iterable_and_bad_max() {
    let err_break = compile_err(
        r#"
query BadBreak() -> Int {
    break
    return 0
}
"#,
    );
    assert!(
        err_break.contains("invalid_loop_control"),
        "expected invalid_loop_control, got: {err_break}"
    );

    let err_continue = compile_err(
        r#"
query BadContinue() -> Int {
    continue
    return 0
}
"#,
    );
    assert!(
        err_continue.contains("invalid_loop_control"),
        "expected invalid_loop_control, got: {err_continue}"
    );

    let err_iter = compile_err(
        r#"
query BadFor() -> Int {
    for x in 42 {
        let _y = x
    }
    return 0
}
"#,
    );
    assert!(
        err_iter.contains("not_iterable"),
        "expected not_iterable, got: {err_iter}"
    );

    let err_max = compile_err(
        r#"
query BadMax() -> Int {
    @max("ten")
    loop {
        break
    }
    return 0
}
"#,
    );
    assert!(
        err_max.contains("type_mismatch"),
        "expected type_mismatch on @max, got: {err_max}"
    );

    let err_ref_range = compile_err(
        r#"
query BadRefRange() -> Int {
    for ref i in 0..5 {
        let _x = i
    }
    return 0
}
"#,
    );
    assert!(
        err_ref_range.contains("borrow_of_temporary"),
        "expected borrow_of_temporary on `for ref i in 0..5`, got: {err_ref_range}"
    );
}

#[test]
fn diagnostics_match_patterns_errors() {
    let err_non_exhaustive = compile_err(
        r#"
query MissingWildcard(ch: Char) -> Int {
    return match ch {
        'a' => 1,
        'b' => 2
    }
}
"#,
    );
    assert!(
        err_non_exhaustive.contains("non_exhaustive"),
        "expected non_exhaustive, got: {err_non_exhaustive}"
    );

    let err_dup = compile_err(
        r#"
query DupLit(ch: Char) -> Int {
    return match ch {
        'a' | 'a' => 1,
        _ => 0
    }
}
"#,
    );
    assert!(
        err_dup.contains("duplicate_arm"),
        "expected duplicate_arm, got: {err_dup}"
    );

    let err_mismatch = compile_err(
        r#"
query WrongLit(n: Int) -> Int {
    return match n {
        'a' => 1,
        _ => 0
    }
}
"#,
    );
    assert!(
        err_mismatch.contains("type_mismatch"),
        "expected type_mismatch, got: {err_mismatch}"
    );

    let err_or_bind = compile_err(
        r#"
enum Val {
    Num(Int),
    Str(String)
}

query OrBind(v: Val) -> Int {
    return match v {
        Val::Num(x) | Val::Str(x) => 1
    }
}
"#,
    );
    assert!(
        err_or_bind.contains("or_pattern_binding"),
        "expected or_pattern_binding, got: {err_or_bind}"
    );
}

#[test]
fn ownership_forbids_mutating_iterated_collection_and_move_across_continue() {
    let err_mutate = compile_err(
        r#"
query MutateDuringFor() -> Int {
    let mut xs: [Int] = [1, 2, 3]
    for x in xs {
        xs = xs.push(x)
    }
    return xs.len()
}
"#,
    );
    assert!(
        err_mutate.contains("mutate_while_borrowed"),
        "expected mutate_while_borrowed, got: {err_mutate}"
    );

    let err_move_continue = compile_err(
        r#"
query MoveBeforeContinue(s: String) -> Int {
    let mut i: Int = 0
    @max(5)
    loop {
        i += 1
        if i == 1 {
            let _taken = move s
            continue
        }
        break
    }
    return i
}
"#,
    );
    assert!(
        err_move_continue.contains("move_in_loop"),
        "expected move_in_loop across continue, got: {err_move_continue}"
    );

    let err_escape = compile_err(
        r#"
query EscapeForRef(anchor: String) -> ref String on anchor {
    let local: [String] = ["hello"]
    for ref item in local {
        return item
    }
    return ref anchor
}
"#,
    );
    assert!(
        err_escape.contains("ref_escape"),
        "expected ref_escape for returning ref element of local list, got: {err_escape}"
    );
}

#[test]
fn proof_terminates_proves_for_and_max_and_refutes_unbounded_loops() {
    let src = r#"
query SumRange(n: Int) -> Int {
    let mut acc: Int = 0
    for i in 0..n {
        acc += i
    }
    return acc
}

query BoundedLoop(n: Int) -> Int {
    let mut i: Int = 0
    @max(n)
    loop {
        i += 1
        if i == n {
            break
        }
    }
    return i
}

query BoundedWhile(n: Int) -> Int {
    let mut i: Int = 0
    @max(n)
    while i < n {
        i += 1
    }
    return i
}

query UnboundedLoop() -> Int {
    loop {
        break
    }
    return 0
}

query UnboundedWhile(n: Int) -> Int {
    let mut i: Int = 0
    while i < n {
        i += 1
    }
    return i
}

proof ForTerminates on SumRange {
    terminates
}

proof MaxLoopTerminates on BoundedLoop {
    terminates
}

proof MaxWhileTerminates on BoundedWhile {
    terminates
}

proof UnboundedLoopCheck on UnboundedLoop {
    terminates
}

proof UnboundedWhileCheck on UnboundedWhile {
    terminates
}
"#;
    let artifact = compile_ok(src);
    let report = proofs::verify_program(&artifact, None);

    let status_of = |name: &str| -> &ClauseStatus {
        &report
            .proofs
            .iter()
            .find(|p| p.name == name)
            .unwrap_or_else(|| panic!("missing proof '{name}'"))
            .clauses[0]
            .status
    };

    assert!(
        matches!(status_of("ForTerminates"), ClauseStatus::Proved { .. }),
        "expected ForTerminates proved, got: {:?}",
        status_of("ForTerminates")
    );
    assert!(
        matches!(status_of("MaxLoopTerminates"), ClauseStatus::Proved { .. }),
        "expected MaxLoopTerminates proved, got: {:?}",
        status_of("MaxLoopTerminates")
    );
    assert!(
        matches!(status_of("MaxWhileTerminates"), ClauseStatus::Proved { .. }),
        "expected MaxWhileTerminates proved, got: {:?}",
        status_of("MaxWhileTerminates")
    );
    assert!(
        matches!(
            status_of("UnboundedLoopCheck"),
            ClauseStatus::Refuted { .. }
        ),
        "expected UnboundedLoopCheck refuted, got: {:?}",
        status_of("UnboundedLoopCheck")
    );
    assert!(
        matches!(
            status_of("UnboundedWhileCheck"),
            ClauseStatus::Refuted { .. }
        ),
        "expected UnboundedWhileCheck refuted, got: {:?}",
        status_of("UnboundedWhileCheck")
    );
}

#[test]
fn multi_file_generics_contracts_and_loops_link_and_compile() {
    let lexer_gr = r#"
struct Spanned<T> {
    value: T
    start: Int
    end: Int
}

contract Cursor {
    query Peek() on ref Self -> Char?
    query Advance() on mut Self -> Char?

    proof {
        pure Peek
        forbids net, fs
    }
}

struct Lexer {
    source: String
    pos: Int
}

sign Cursor for Lexer {
    query Peek() on ref Self -> Char? {
        return self.source.char_at(self.pos)
    }

    query Advance() on mut Self -> Char? {
        let ch = self.source.char_at(self.pos)
        self.pos += 1
        return ch
    }
}
"#;

    let main_gr = r#"
import { Spanned, Cursor, Lexer } from "./lexer.gr"

query CountWords(src: String) -> Int {
    let mut lex = Lexer { source: src, pos: 0 }
    let mut words: [Spanned<String>] = []
    let limit = lex.source.len() + 1

    @max(limit)
    loop {
        match lex.Peek() {
            None => { break },
            ' ' | '\t' | '\n' => {
                lex.Advance()
                continue
            },
            _ => {
                let start = lex.pos
                @max(limit)
                loop {
                    match lex.Peek() {
                        None | ' ' | '\t' | '\n' => { break },
                        _ => { lex.Advance() }
                    }
                }
                let text = lex.source.slice_chars(start, lex.pos)
                words = words.push(Spanned { value: text, start: start, end: lex.pos })
            }
        }
    }

    let mut total_chars: Int = 0
    for w, idx in words {
        total_chars += w.value.len() + idx
    }
    return total_chars
}

proof LexerTerminates on CountWords {
    terminates
}
"#;

    let mut resolver = MemoryModuleResolver::new().with_project_root("/proj");
    resolver.insert("/proj/lexer.gr", lexer_gr);
    resolver.insert("/proj/main.gr", main_gr);

    let ast = parser::parse(main_gr).unwrap_or_else(|e| panic!("main.gr parse failed:\n{e}"));
    let opts = CompileOptions {
        source_path: Some(PathBuf::from("/proj/main.gr")),
        module_resolver: Some(Arc::new(resolver)),
        ..CompileOptions::default()
    };

    let artifact = compile_program(ast, opts)
        .unwrap_or_else(|e| panic!("multi-file compilation failed:\n{e}"));
    for func in &artifact.mir.functions {
        mir_verify::verify_function(func)
            .unwrap_or_else(|e| panic!("multi-file MIR verification failed for '{}':\n{e}", func.name));
    }

    let report = proofs::verify_program(&artifact, None);
    assert!(
        report.passed,
        "expected multi-file proofs (contract Cursor + LexerTerminates) to pass, got:\n{report:#?}"
    );
}
